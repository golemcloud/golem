// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::services::oplog::PrimaryOplogService;
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::tests::{
    default_execution_status, default_last_known_status, make_agent_metadata,
};
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use golem_common::model::InvocationId;
use golem_common::model::caller::Caller;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;

use crate::model::ExecutionStatus;
use crate::read_only_lock;
use crate::services::component::ComponentService;
use crate::services::golem_config::GolemConfig;
use crate::services::oplog::UnreadableOplog;
use crate::services::oplog::{
    CommitLevel, Oplog, OplogOps, OplogService, ScanPage, gated_ephemeral_fixture,
};
use crate::services::{HasComponentService, HasConfig, HasOplogService};
use crate::worker::snapshot_selection::names_in_use;
use crate::worker::state_actor::{
    SendOutcome, SendRefusal, SendTarget, cancel_request_starts_tracking, send_decision,
    send_starts_tracking,
};
use crate::worker::status::fields::RunningAfter;
use crate::worker::status::{
    InvocationRequests, StatusOplogReader, calculate_last_known_status,
    calculate_last_known_status_for_existing_worker,
    calculate_last_known_status_with_checkpoint_reader, calculate_latest_worker_status,
    calculate_plugin_status, calculate_status_with_reader, calculate_total_linear_memory_size,
    fold_committed_status, fold_invocation_result_entries, try_fold_status_from,
    try_fold_status_from_reader,
};
use crate::worker::status::{RegionFold, fold_regions_from};
use async_trait::async_trait;
use futures::StreamExt;
use golem_common::base_model::OplogIndex;
use golem_common::base_model::component::PluginInstallationId;
use golem_common::base_model::oplog::{CardInstallFailure, QueuedCardEvent};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentMode, OwnerKind};
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::durable_stream::{
    AttachmentId, AttemptId, LocalStreamId, PersistedStreamInvocationDescriptor, SessionStreamRole,
    StartAttemptDescriptor, StreamCancellationRequest, StreamConsumerCancelAppliedRecord,
    StreamConsumerCancelIntentRecord, StreamEndpointSide, StreamError, StreamExportFork,
    StreamExportForkAdmittedRecord, StreamExportForkCandidate, StreamForkCutRecord, StreamId,
    StreamInvocationId, StreamRecordReference, StreamRegistrationInvocation,
    StreamSessionAttachedRecord, StreamSessionExpiryPolicy, StreamSessionPreparedRecord,
    StreamSessionRecord, StreamTerminal, StreamTerminalAuthor,
};
use golem_common::model::entity::{AgentEntity, EntityCreationRecord};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::{InvocationContextStack, TraceId};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    AgentError, AgentResourceId, DurableFunctionType, FailedSnapshotAssistedUpdateDetails,
    FilesystemSnapshotName, HostRequest, HostRequestNoInput, HostResponse, OplogEntry,
    OplogErrorKind, OplogPayload, PayloadId, RawOplogPayload, SnapshotAssistedUpdateDetails,
    UpdateDescription,
};
use golem_common::model::regions::{DeletedRegions, DeletedRegionsBuilder, OplogRegion};
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, AgentInvocationPayload, AgentInvocationResult,
    AgentMetadata, AgentResourceDescription, AgentStatus, AgentStatusRecord, AuthoritativeSnapshot,
    AuthoritativeSnapshotKind, AutomaticSnapshot, FailedUpdateRecord,
    OplogProcessorCheckpointState, OwnedAgentId, PendingInvocationRef, PendingUpdateKind,
    PendingUpdateRef, ReceivedCardTransferState, RetryConfig, RetryPolicyState, ScanCursor,
    SnapshotFiles, SuccessfulUpdateRecord, Timestamp, UsableAutomaticSnapshot,
};
use golem_common::model::{
    InvocationEnd, InvocationOperation, InvocationRequestRef, InvocationResultMembership,
    InvocationResultPosition, RunningInvocation, RunningPhase,
};
use golem_common::resource_runtime::ResourceTypeId;
use golem_common::schema::IntoTypedSchemaValue;
use golem_common::schema::SchemaValue;
use golem_service_base::error::worker_executor::{OplogFailure, WorkerExecutorError};
use uuid::Uuid;

fn test_invocation_wallet_pin() -> golem_common::model::card::InvocationWalletPin {
    golem_common::model::card::InvocationWalletPin {
        wallet_token: golem_common::model::card::WalletVersionToken {
            wallet_id_hash: [0; 32],
            generation: 0,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    }
}

#[test]
async fn periodic_snapshot_rejections_replace_the_set_and_survive_revert() {
    let fingerprint = AgentFingerprint(Uuid::from_u128(12));
    let original = vec![OplogIndex::from_u64(2), OplogIndex::from_u64(5)];
    let replacement = vec![OplogIndex::from_u64(5)];
    let fixture = TestCase::builder(0)
        .snapshot()
        .add(
            OplogEntry::PeriodicSnapshotRejections {
                timestamp: Timestamp::now_utc(),
                fingerprint,
                indexes: original.clone(),
            },
            move |mut status| {
                status.rejected_periodic_snapshots = Some((fingerprint, original));
                status
            },
        )
        .add(
            OplogEntry::PeriodicSnapshotRejections {
                timestamp: Timestamp::now_utc(),
                fingerprint,
                indexes: replacement.clone(),
            },
            move |mut status| {
                status.rejected_periodic_snapshots = Some((fingerprint, replacement));
                status
            },
        )
        .revert(OplogIndex::from_u64(2));
    run_test_case(fixture.build()).await;
}

#[test]
async fn secret_stand_ins_reconstruct_through_snapshot_suffix_and_revert() {
    use golem_common::base_model::oplog::secret::{SecretStandInIdentity, SecretStandInMapping};
    let mapping = SecretStandInMapping {
        holder_environment_id: EnvironmentId(Uuid::from_u128(53)),
        holder: AgentId::from_parts(7, 19),
        identity: SecretStandInIdentity {
            environment_id: EnvironmentId(Uuid::from_u128(59)),
            owner: golem_common::schema::schema_value::SecretOwner::Environment,
            secret_id: Uuid::from_u128(61),
        },
        path: vec!["service".into(), "token".into()],
        stand_in: format!("golem_secret_{}", "a3".repeat(32)),
    };
    let cached = AgentStatusRecord {
        secret_stand_ins: vec![mapping.clone()],
        ..Default::default()
    };
    let restored: AgentStatusRecord = golem_common::serialization::decode(
        &golem_common::serialization::serialize(&cached).unwrap(),
    )
    .unwrap();
    assert_eq!(restored.secret_stand_ins, vec![mapping.clone()]);
    let mut replacement = mapping.clone();
    replacement.stand_in = format!("golem_secret_{}", "b4".repeat(32));
    for revert in [false, true] {
        let retained = mapping.clone();
        let fixture = TestCase::builder(0).snapshot().add(
            OplogEntry::secret_stand_in_created(Box::new(mapping.clone())),
            move |mut status| {
                status.secret_stand_ins.push(retained);
                status
            },
        );
        let fixture = if revert {
            let replacement = replacement.clone();
            fixture.revert(OplogIndex::from_u64(2)).add(
                OplogEntry::secret_stand_in_created(Box::new(replacement.clone())),
                move |mut status| {
                    status.secret_stand_ins.push(replacement);
                    status
                },
            )
        } else {
            fixture
        };
        run_test_case(fixture.build()).await;
    }
}

fn tool_result_contract_entry() -> (OplogEntry, [u8; 32]) {
    let contract = golem_common::model::oplog::ToolResultContract { result: None };
    let digest = contract.digest().unwrap();
    (
        OplogEntry::tool_result_contract(digest, OplogPayload::Inline(Box::new(contract))),
        digest,
    )
}

/// An entry that names `contract`; the fold must not need its payload.
fn contract_use(contract: OplogIndex) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::Custom("admission".into()),
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::External {
            payload_id: golem_common::model::oplog::PayloadId::new(),
            md5_hash: vec![7; 16],
            cached: None,
        }),
        durable_function_type: DurableFunctionType::ReadLocal,
        span_started: None,
        denial: None,
        tool_contract: Some(Box::new(contract)),
        creation_record: None,
    }
}

#[test]
async fn tool_result_contracts_and_their_uses_survive_a_revert() {
    let (entry, digest) = tool_result_contract_entry();
    let contract_index = OplogIndex::from_u64(2);
    let used_at = |last_use: Option<u64>| golem_common::model::ToolResultContractRef {
        digest,
        last_use: last_use.map(OplogIndex::from_u64),
    };
    let (unused, first, second) = (used_at(None), used_at(Some(3)), used_at(Some(5)));
    let test_case = TestCase::builder(0)
        .add(entry, move |mut status| {
            status.tool_result_contracts.insert(contract_index, unused);
            status
        })
        .add(contract_use(contract_index), move |mut status| {
            status.tool_result_contracts.insert(contract_index, first);
            status.status = AgentStatus::Running;
            status
        })
        .revert(OplogIndex::from_u64(1))
        .add(contract_use(contract_index), move |mut status| {
            status.tool_result_contracts.insert(contract_index, second);
            status.status = AgentStatus::Running;
            status
        })
        .build();
    run_test_case(test_case).await;
}

#[test]
fn a_name_without_an_earlier_tool_result_contract_is_refused() {
    let (entry, _) = tool_result_contract_entry();
    let folded = super::calculate_tool_result_contracts(
        BTreeMap::new(),
        &BTreeMap::from([
            (
                OplogIndex::from_u64(2),
                contract_use(OplogIndex::from_u64(3)),
            ),
            (OplogIndex::from_u64(3), entry),
        ]),
    );
    assert!(folded.is_err());
}

fn stream_session_payloads(record: StreamSessionRecord) -> Vec<OplogPayload<StreamSessionRecord>> {
    let cached = Arc::new(record.clone());
    vec![
        OplogPayload::Inline(Box::new(record)),
        OplogPayload::SerializedInline {
            bytes: golem_common::serialization::serialize(cached.as_ref()).unwrap(),
            cached: Some(cached.clone()),
        },
        OplogPayload::External {
            payload_id: PayloadId::new(),
            md5_hash: vec![0; 16],
            cached: Some(cached),
        },
    ]
}

#[test]
fn a_start_or_cancellation_consumes_pending_attachment_evidence_at_every_split() {
    let key = InvocationId::new();
    let case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], key)
        .build();
    let session = StreamInvocationId {
        callee_environment_id: case.owned_agent_id.environment_id,
        callee: case.owned_agent_id.agent_id(),
        callee_fingerprint: AgentFingerprint::new(),
        idempotency_key: key,
    };
    let prepared = crate::services::worker_fork::lineage::tests::prepared(&session);
    let stream = |record| OplogEntry::StreamSession {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        record: OplogPayload::Inline(Box::new(record)),
        summary: None,
        tool_contract: None,
    };
    let idx = OplogIndex::from_u64;
    for consumed in [
        case.entries[1].oplog_entry.clone(),
        OplogEntry::cancel_pending_invocation(key, None, None),
    ] {
        for prepare_first in [false, true] {
            let mut entries = BTreeMap::from([
                (idx(3), pending_invocation_entry(&key)),
                (idx(4), consumed.clone()),
                (
                    idx(5),
                    stream(StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                        format_version: 1,
                        session_key: key,
                        acceptance: prepared.acceptance(),
                        attachment_id: prepared.attempt.attachment_id,
                        attempt_id: prepared.attempt.attempt_id,
                        epoch: 1,
                        pending_invocation_oplog_index: idx(3),
                    })),
                ),
            ]);
            if prepare_first {
                entries.insert(
                    idx(2),
                    stream(StreamSessionRecord::Prepared(prepared.clone())),
                );
            }
            for split in [3, 4, 5] {
                let (prefix, suffix) = entries
                    .clone()
                    .into_iter()
                    .partition(|(at, _)| *at <= idx(split));
                let fold = |status, entries| {
                    update_status_with_new_entries(
                        AgentMode::Durable,
                        status,
                        entries,
                        &RetryConfig::default(),
                    )
                    .unwrap()
                };
                let status = fold(fold(AgentStatusRecord::default(), prefix), suffix);
                let state = status.durable_stream_sessions.get(&key).unwrap();
                assert!(state.lifecycle_error.is_some());
                assert!(state.initial_request.is_none());
            }
        }
    }
}

#[test]
fn invalid_initial_pending_evidence_rejects_attachment() {
    let test_case = TestCase::builder(0).build();
    let key = InvocationId(Uuid::new_v4());
    let session_key = StreamInvocationId {
        callee_environment_id: test_case.owned_agent_id.environment_id,
        callee: test_case.owned_agent_id.agent_id(),
        callee_fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
        idempotency_key: key,
    };
    let attempt = AttemptId::fresh();
    for pending in [
        OplogIndex::NONE,
        OplogIndex::from_u64(12),
        OplogIndex::from_u64(13),
        OplogIndex::from_u64(14),
    ] {
        let mut baseline = AgentStatusRecord::default();
        baseline.durable_stream_sessions.insert(
            key,
            golem_common::model::DurableStreamSessionStatus {
                first_prepared: Some(OplogIndex::from_u64(10)),
                prepared: Some(OplogIndex::from_u64(10)),
                session_key: Some(session_key.idempotency_key),
                prepared_attempt_id: Some(attempt),
                ..Default::default()
            },
        );
        let attached = StreamSessionRecord::Attached(StreamSessionAttachedRecord {
            format_version: 1,
            session_key: session_key.idempotency_key,
            acceptance: crate::services::worker_fork::lineage::tests::prepared(&session_key)
                .acceptance(),
            attachment_id: AttachmentId::primary(
                session_key.callee_environment_id,
                &session_key.callee,
                &key,
            )
            .unwrap(),
            attempt_id: attempt,
            epoch: 1,
            pending_invocation_oplog_index: pending,
        });
        let entries = BTreeMap::from([(
            OplogIndex::from_u64(13),
            OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                record: OplogPayload::Inline(Box::new(attached)),
                summary: None,
                tool_contract: None,
            },
        )]);
        let mut entries = entries;
        entries.insert(
            OplogIndex::from_u64(12),
            pending_invocation_entry(&InvocationId(Uuid::new_v4())),
        );
        baseline.durable_stream_sessions = super::calculate_durable_stream_sessions(
            baseline.durable_stream_sessions,
            &baseline.history,
            &baseline.deleted_regions,
            &entries,
        )
        .unwrap();
        assert!(
            baseline
                .durable_stream_sessions
                .get(&key)
                .unwrap()
                .lifecycle_error
                .is_some()
        );
    }
}
use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
use golem_service_base::model::component::Component;
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use test_r::test;

#[test]
async fn fork_regions_use_the_pinned_horizon_before_later_reverts() {
    let test_case = TestCase::builder(0)
        .add(OplogEntry::grow_memory(0), |status| status)
        .add(
            OplogEntry::revert(
                OplogRegion::from_range(2..=2),
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
            |status| status,
        )
        .add(
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(3),
                    end: OplogIndex::from_u64(3),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
            |status| status,
        )
        .build();
    let before = super::skipped_regions_at(
        &test_case,
        &test_case.owned_agent_id,
        OplogIndex::from_u64(3),
    )
    .await
    .unwrap();
    let after = super::skipped_regions_at(
        &test_case,
        &test_case.owned_agent_id,
        OplogIndex::from_u64(4),
    )
    .await
    .unwrap();
    assert!(before.is_in_deleted_region(OplogIndex::from_u64(2)));
    assert!(!before.is_in_deleted_region(OplogIndex::from_u64(3)));
    assert!(after.is_in_deleted_region(OplogIndex::from_u64(2)));
    assert!(after.is_in_deleted_region(OplogIndex::from_u64(3)));
}

fn update_status_with_new_entries(
    agent_mode: AgentMode,
    last_known: AgentStatusRecord,
    new_entries: BTreeMap<OplogIndex, OplogEntry>,
    default_retry_policy: &RetryConfig,
) -> Option<AgentStatusRecord> {
    super::update_status_with_new_entries(agent_mode, last_known, new_entries, default_retry_policy)
        .unwrap()
}

fn promise_value(value: u64) -> golem_common::schema::TypedSchemaValue {
    golem_common::schema::TypedSchemaValue::new(
        golem_common::schema::SchemaGraph::anonymous(golem_common::schema::SchemaType::u64()),
        SchemaValue::U64(value),
    )
}

#[test]
fn webhook_and_promise_records_survive_a_serialized_checkpoint() {
    use golem_common::base_model::webhook::{WebhookKind, WebhookOptions};
    use golem_common::model::agent::{FinishedTarget, PromiseState, WebhookState};

    let creator = InvocationId(Uuid::from_u128(11));
    let card = Box::new(golem_common::model::card::StoredCard::from(test_card(
        golem_common::model::card::CardId::new(),
    )));
    let entries: BTreeMap<_, _> = [
        OplogEntry::webhook_created(
            3,
            WebhookKind::OneShot,
            Box::new(WebhookOptions {
                methods: vec!["POST".into()],
                max_body_bytes: 1024,
                buffered_count: 1,
            }),
            Some(card.clone()),
        ),
        OplogEntry::promise_created(
            4,
            OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(
                    &golem_common::schema::SchemaGraph::empty(),
                )
                .unwrap(),
                cached: None,
            },
            creator,
            Some(card),
        ),
        OplogEntry::agent_invocation_settled(creator, 0),
        OplogEntry::webhook_gate(3, false),
        OplogEntry::promise_completed(4, OplogPayload::Inline(Box::new(promise_value(17)))),
        OplogEntry::promise_completed(4, OplogPayload::Inline(Box::new(promise_value(29)))),
        OplogEntry::webhook_closed(3),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    let fold = |baseline, entries| {
        update_status_with_new_entries(
            AgentMode::Durable,
            baseline,
            entries,
            &RetryConfig::default(),
        )
        .unwrap()
    };
    let whole = fold(AgentStatusRecord::default(), entries.clone());
    assert!(
        whole.webhooks.is_empty() && whole.promises.is_empty(),
        "the closing finishes the webhook, and the first send finishes the promise"
    );
    let webhook = whole.finished_targets.get(3).unwrap();
    assert_eq!(webhook.finished_at, OplogIndex::from_u64(7));
    let FinishedTarget::Webhook(webhook) = &webhook.target else {
        panic!("number 3 is a webhook");
    };
    assert_eq!(webhook.state, WebhookState::Closed);
    assert!(!webhook.gate_open);
    let promise = whole.finished_targets.get(4).unwrap();
    assert_eq!(promise.finished_at, OplogIndex::from_u64(5));
    let FinishedTarget::Promise(promise) = &promise.target else {
        panic!("number 4 is a promise");
    };
    assert_eq!(promise.state, PromiseState::Sent(OplogIndex::from_u64(5)));
    assert_eq!(promise.creating_invocation_id, creator);
    assert_eq!(promise.schema_entry, OplogIndex::from_u64(2));
    assert_eq!(whole.latest_promise_send, Some(OplogIndex::from_u64(5)));
    assert_eq!(whole.next_webhook_or_promise_number, Some(5));
    assert_eq!(
        send_decision(&whole, &SendTarget::Promise { number: 4 }),
        Some(SendOutcome::Refused(SendRefusal::PromiseAlreadySent))
    );
    assert_eq!(
        send_decision(
            &whole,
            &SendTarget::Webhook {
                number: 3,
                invocation_id: InvocationId(Uuid::from_u128(12)),
            }
        ),
        Some(SendOutcome::Refused(SendRefusal::WebhookNotOpen(
            WebhookState::Closed
        )))
    );
    assert_eq!(
        send_decision(&whole, &SendTarget::Promise { number: 3 }),
        Some(SendOutcome::Refused(SendRefusal::UnknownPromise)),
        "a webhook number names no promise"
    );

    for at in 1..=7 {
        let (prefix, tail) = entries
            .clone()
            .into_iter()
            .partition(|(index, _)| *index <= OplogIndex::from_u64(at));
        let baseline = fold(AgentStatusRecord::default(), prefix);
        if (3..5).contains(&at) {
            assert_eq!(baseline.promises[&4].state, PromiseState::Open);
            assert_eq!(baseline.promises[&4].creating_invocation_id, creator);
            assert_eq!(
                send_decision(&baseline, &SendTarget::Promise { number: 4 }),
                None,
                "the promise accepts a send after its creating invocation settled"
            );
        }
        let baseline: AgentStatusRecord = golem_common::serialization::decode(
            &golem_common::serialization::serialize(&baseline).unwrap(),
        )
        .unwrap();
        assert_eq!(fold(baseline, tail), whole, "checkpoint at {at}");
    }
}

fn webhook_delivery_entry(key: InvocationId, webhook_number: u64, body: &[u8]) -> OplogEntry {
    let request = golem_common::base_model::webhook::WebhookRequest {
        method: "POST".to_string(),
        headers: Vec::new(),
        body: body.to_vec(),
    };
    OplogEntry::pending_agent_invocation(
        None,
        key,
        Box::new(InvocationRequestOperation::WebhookDelivery {
            webhook_number,
            request_bytes: request.size_bytes(),
        }),
        OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::WebhookDelivery {
            accepted_at: Timestamp::from(1_000),
            request: Box::new(request),
            caller: Caller::anonymous(),
        })),
        TraceId::generate(),
        Vec::new(),
        Vec::new(),
        Box::default(),
        false,
        None,
    )
}

#[test]
fn webhook_records_count_pending_deliveries_and_removals_per_webhook() {
    use golem_common::base_model::webhook::{
        PendingInvocationRemovalReason, WebhookKind, WebhookOptions,
    };
    use golem_common::model::agent::WebhookState;

    let options = || {
        Box::new(WebhookOptions {
            methods: vec!["POST".into()],
            max_body_bytes: 1024,
            buffered_count: 8,
        })
    };
    let key = |n: u128| InvocationId(Uuid::from_u128(n));
    let entries: BTreeMap<_, _> = [
        OplogEntry::webhook_created(0, WebhookKind::OneShot, options(), None),
        OplogEntry::webhook_created(1, WebhookKind::Multishot, options(), None),
        webhook_delivery_entry(key(1), 0, b"one"),
        webhook_delivery_entry(key(2), 1, b"ab"),
        webhook_delivery_entry(key(3), 1, b"abcdefg"),
        webhook_delivery_entry(key(4), 1, b"abcdefghijklm"),
        webhook_delivery_entry(key(5), 1, b"abcdefghijklmnopqrstuvwxy"),
        OplogEntry::cancel_pending_invocation(key(2), None, None),
        OplogEntry::cancel_pending_invocation(
            key(3),
            None,
            Some(PendingInvocationRemovalReason::Age),
        ),
        OplogEntry::cancel_pending_invocation(
            key(3),
            None,
            Some(PendingInvocationRemovalReason::Age),
        ),
        OplogEntry::cancel_pending_invocation(
            key(4),
            None,
            Some(PendingInvocationRemovalReason::Failed),
        ),
        OplogEntry::webhook_closed(1),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    let one_shot = &status.webhooks[&0];
    assert_eq!(one_shot.state, WebhookState::Used);
    assert_eq!(one_shot.pending_count, 1);
    assert_eq!(
        one_shot.pending_bytes, 7,
        "the one-shot webhook keeps its accepted request"
    );
    let multishot = &status.webhooks[&1];
    assert_eq!(multishot.state, WebhookState::Closed);
    assert_eq!(multishot.pending_count, 1, "only the last delivery is left");
    assert_eq!(multishot.pending_bytes, 29);
    assert_eq!(
        multishot.removed_by_age, 1,
        "a repeated removal counts once"
    );
    assert_eq!(multishot.removed_after_failure, 1);
    assert_eq!(
        status
            .webhook_deliveries
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![key(1), key(5)]
    );
    assert_eq!(status.next_webhook_or_promise_number, Some(2));

    let webhook = |number, invocation_id| SendTarget::Webhook {
        number,
        invocation_id,
    };
    assert_eq!(
        send_decision(&status, &webhook(0, key(6))),
        Some(SendOutcome::Refused(SendRefusal::WebhookNotOpen(
            WebhookState::Used
        ))),
        "a used one-shot webhook refuses a second request"
    );
    assert_eq!(
        send_decision(&status, &webhook(1, key(6))),
        Some(SendOutcome::Refused(SendRefusal::WebhookNotOpen(
            WebhookState::Closed
        )))
    );
    assert_eq!(
        send_decision(&status, &webhook(2, key(6))),
        Some(SendOutcome::Refused(SendRefusal::UnknownWebhook))
    );
    assert_eq!(
        send_decision(&status, &webhook(0, key(1))),
        Some(SendOutcome::AlreadyAccepted),
        "the repeated delivery of the accepted request is not a second request"
    );
    let open = update_status_with_new_entries(
        AgentMode::Durable,
        status,
        BTreeMap::from([(
            OplogIndex::from_u64(13),
            OplogEntry::webhook_created(2, WebhookKind::Multishot, options(), None),
        )]),
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(send_decision(&open, &webhook(2, key(6))), None);
}

#[test]
fn a_revert_undoes_webhook_and_promise_records_but_keeps_their_numbers_used() {
    use golem_common::base_model::webhook::{WebhookKind, WebhookOptions};
    use golem_common::model::agent::{PromiseState, WebhookState};

    let options = || {
        Box::new(WebhookOptions {
            methods: vec!["POST".into()],
            max_body_bytes: 1024,
            buffered_count: 8,
        })
    };
    let creator = InvocationId(Uuid::from_u128(11));
    let orphan = InvocationId(Uuid::from_u128(12));
    let mut entries: BTreeMap<_, _> = [
        OplogEntry::webhook_created(0, WebhookKind::OneShot, options(), None),
        OplogEntry::promise_created(
            1,
            OplogPayload::Inline(Box::new(golem_common::schema::SchemaGraph::empty())),
            creator,
            None,
        ),
        OplogEntry::webhook_created(2, WebhookKind::Multishot, options(), None),
        webhook_delivery_entry(orphan, 2, b"late"),
        OplogEntry::promise_completed(1, OplogPayload::Inline(Box::new(promise_value(17)))),
        OplogEntry::webhook_gate(0, false),
        OplogEntry::webhook_closed(0),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    entries.insert(
        OplogIndex::from_u64(8),
        OplogEntry::revert(
            OplogRegion {
                start: OplogIndex::from_u64(3),
                end: OplogIndex::from_u64(7),
            },
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
    );

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    let webhook = &status.webhooks[&0];
    assert_eq!(
        webhook.state,
        WebhookState::Open,
        "the closing was reverted"
    );
    assert!(webhook.gate_open, "the gate change was reverted");
    assert!(
        !status.webhooks.contains_key(&2),
        "the creation of webhook 2 was reverted"
    );
    let promise = &status.promises[&1];
    assert_eq!(promise.state, PromiseState::Open, "the send was reverted");
    assert_eq!(
        send_decision(&status, &SendTarget::Promise { number: 1 }),
        None,
        "the promise takes a new send"
    );
    assert_eq!(
        status.next_webhook_or_promise_number,
        Some(3),
        "the number of the reverted webhook is not given again"
    );
    assert_eq!(
        status.webhook_deliveries[&orphan].webhook_number, 2,
        "a delivery outlives the revert of its webhook, as a pending invocation does; the \
         execution of deliveries removes it"
    );
    assert!(
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&orphan))
    );
}

#[test]
fn a_reverted_start_drops_a_delivery_and_a_reverted_finish_keeps_it() {
    use golem_common::base_model::webhook::{WebhookKind, WebhookOptions};

    let never_runs = InvocationId(Uuid::from_u128(21));
    let runs_again = InvocationId(Uuid::from_u128(22));
    let mut entries: BTreeMap<_, _> = [
        OplogEntry::webhook_created(
            0,
            WebhookKind::Multishot,
            Box::new(WebhookOptions {
                methods: vec!["POST".into()],
                max_body_bytes: 1024,
                buffered_count: 8,
            }),
            None,
        ),
        webhook_delivery_entry(never_runs, 0, b"abc"),
        webhook_delivery_entry(runs_again, 0, b"de"),
        started_invocation(&runs_again),
        finished_invocation(&runs_again),
        started_invocation(&never_runs),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    entries.insert(
        OplogIndex::from_u64(7),
        OplogEntry::revert(
            OplogRegion {
                start: OplogIndex::from_u64(5),
                end: OplogIndex::from_u64(6),
            },
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
    );

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(
        status.pending_invocations.is_empty() && !status.is_executing(&never_runs),
        "the delivery whose start was reverted never runs"
    );
    assert!(
        !status.webhook_deliveries.contains_key(&never_runs),
        "so it leaves its webhook"
    );
    assert!(
        status.is_executing(&runs_again),
        "the delivery whose finish was reverted runs again"
    );
    assert!(
        status.webhook_deliveries.contains_key(&runs_again),
        "so it still counts"
    );
    let webhook = &status.webhooks[&0];
    assert_eq!(webhook.pending_count, 1);
    assert_eq!(
        webhook.pending_bytes,
        ("POST".len() + b"de".len()) as u64,
        "only the request that runs again counts"
    );
}

#[test]
fn a_send_starts_recovery_tracking_exactly_when_the_status_after_it_is_tracked() {
    use crate::services::worker::DefaultWorkerService;
    use golem_common::base_model::webhook::{WebhookKind, WebhookOptions};

    let tracked = DefaultWorkerService::should_track_for_assignment_recovery;
    let delivery_id = InvocationId(Uuid::from_u128(32));
    let webhook = || {
        OplogEntry::webhook_created(
            0,
            WebhookKind::Multishot,
            Box::new(WebhookOptions {
                methods: vec!["POST".into()],
                max_body_bytes: 1024,
                buffered_count: 8,
            }),
            None,
        )
    };
    let promise = || {
        OplogEntry::promise_created(
            1,
            OplogPayload::Inline(Box::new(golem_common::schema::SchemaGraph::empty())),
            InvocationId(Uuid::from_u128(31)),
            None,
        )
    };
    let failure = || {
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            None,
            AgentError::DeterministicTrap("boom".to_string()),
            OplogIndex::from_u64(1),
            None,
            None,
            None,
        )
    };
    let delivery = || webhook_delivery_entry(delivery_id, 0, b"body");
    let value =
        || OplogEntry::promise_completed(1, OplogPayload::Inline(Box::new(promise_value(5))));
    let to_promise = SendTarget::Promise { number: 1 };
    let to_webhook = SendTarget::Webhook {
        number: 0,
        invocation_id: delivery_id,
    };

    let cases = [
        (
            "a suspended owner gets a promise value",
            vec![webhook(), promise(), OplogEntry::suspend()],
            value(),
            &to_promise,
            true,
        ),
        (
            "an idle owner gets a promise value",
            vec![webhook(), promise()],
            value(),
            &to_promise,
            false,
        ),
        (
            "a failed owner gets a delivery",
            vec![webhook(), promise(), failure()],
            delivery(),
            &to_webhook,
            false,
        ),
        (
            "a suspended owner gets a delivery",
            vec![webhook(), promise(), OplogEntry::suspend()],
            delivery(),
            &to_webhook,
            true,
        ),
    ];
    for (case, history, send, target, expected) in cases {
        let send_index = OplogIndex::from_u64(history.len() as u64 + 1);
        let before = update_status_with_new_entries(
            AgentMode::Durable,
            AgentStatusRecord::default(),
            history
                .into_iter()
                .zip(1..)
                .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
                .collect(),
            &RetryConfig::default(),
        )
        .unwrap();
        assert_eq!(send_decision(&before, target), None, "{case}: admitted");
        let after = update_status_with_new_entries(
            AgentMode::Durable,
            before.clone(),
            BTreeMap::from([(send_index, send)]),
            &RetryConfig::default(),
        )
        .unwrap();

        assert_eq!(send_starts_tracking(&before, target), expected, "{case}");
        assert_eq!(
            !tracked(&before) && tracked(&after),
            expected,
            "{case}: the fold after the send agrees"
        );
    }
}

#[test]
fn a_cancel_request_starts_recovery_tracking_exactly_when_the_status_after_it_is_tracked() {
    use crate::services::worker::DefaultWorkerService;

    let tracked = DefaultWorkerService::should_track_for_assignment_recovery;
    let id = InvocationId(Uuid::from_u128(33));
    let started = || {
        let payload = AgentInvocationPayload::AgentMethod {
            method_name: "wait".to_string(),
            allow_streams: false,
            input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
            caller: Caller::anonymous(),
            scope_card: None,
        };
        OplogEntry::AgentInvocationStarted {
            ancestors: Default::default(),
            timestamp: Timestamp::now_utc(),
            invocation_id: id,
            operation: Box::new(payload.request_operation()),
            payload: OplogPayload::Inline(Box::new(payload.into_stored().1)),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            wallet_pin: Box::new(test_invocation_wallet_pin()),
        }
    };
    for (case, history, expected) in [
        ("a running agent", vec![started()], false),
        (
            "a suspended agent",
            vec![started(), OplogEntry::suspend()],
            true,
        ),
    ] {
        let request_index = OplogIndex::from_u64(history.len() as u64 + 1);
        let before = update_status_with_new_entries(
            AgentMode::Durable,
            AgentStatusRecord::default(),
            history
                .into_iter()
                .zip(1..)
                .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
                .collect(),
            &RetryConfig::default(),
        )
        .unwrap();
        let after = update_status_with_new_entries(
            AgentMode::Durable,
            before.clone(),
            BTreeMap::from([(
                request_index,
                OplogEntry::invocation_cancel_requested(id, None),
            )]),
            &RetryConfig::default(),
        )
        .unwrap();

        assert_eq!(cancel_request_starts_tracking(&before), expected, "{case}");
        assert_eq!(
            !tracked(&before) && tracked(&after),
            expected,
            "{case}: the fold after the request agrees"
        );
    }
}

#[test]
fn finished_webhooks_and_promises_leave_the_status_for_a_bounded_recent_set() {
    use golem_common::base_model::webhook::{WebhookKind, WebhookOptions};
    use golem_common::model::agent::{FinishedTargets, WebhookState};

    let multishot = |number| {
        OplogEntry::webhook_created(
            number,
            WebhookKind::Multishot,
            Box::new(WebhookOptions {
                methods: vec!["POST".into()],
                max_body_bytes: 1024,
                buffered_count: 8,
            }),
            None,
        )
    };
    let promise = |number| {
        OplogEntry::promise_created(
            number,
            OplogPayload::Inline(Box::new(golem_common::schema::SchemaGraph::empty())),
            InvocationId(Uuid::from_u128(40)),
            None,
        )
    };
    let draining = InvocationId(Uuid::from_u128(41));
    // Promises 0 to 5 and webhooks 6 to 11 finish in turns at the indexes 18 to 29. Promise 12
    // and webhook 14 stay open. Webhook 13 is closed at 17 with a queued delivery, which
    // finishes at 31.
    let mut history: Vec<OplogEntry> = (0..6).map(promise).collect();
    history.extend((6..12).map(multishot));
    history.extend([
        promise(12),
        multishot(13),
        multishot(14),
        webhook_delivery_entry(draining, 13, b"late"),
        OplogEntry::webhook_closed(13),
    ]);
    for number in 0..6 {
        history.push(OplogEntry::promise_completed(
            number,
            OplogPayload::Inline(Box::new(promise_value(number))),
        ));
        history.push(OplogEntry::webhook_closed(number + 6));
    }
    history.extend([
        started_invocation(&draining),
        finished_invocation(&draining),
    ]);
    let entries: BTreeMap<_, _> = history
        .into_iter()
        .zip(1..)
        .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
        .collect();
    let fold = |agent_mode, baseline, entries| {
        update_status_with_new_entries(agent_mode, baseline, entries, &RetryConfig::default())
            .unwrap()
    };
    let start = || AgentStatusRecord {
        finished_targets: FinishedTargets::new(4),
        ..AgentStatusRecord::default()
    };
    let finished = |status: &AgentStatusRecord| {
        status
            .finished_targets
            .iter()
            .map(|record| (record.number, u64::from(record.finished_at)))
            .collect::<Vec<_>>()
    };
    let webhook = |number| SendTarget::Webhook {
        number,
        invocation_id: InvocationId(Uuid::from_u128(42)),
    };
    let closed = Some(SendOutcome::Refused(SendRefusal::WebhookNotOpen(
        WebhookState::Closed,
    )));

    let before_the_delivery = fold(
        AgentMode::Durable,
        start(),
        entries
            .range(..=OplogIndex::from_u64(29))
            .map(|(index, entry)| (*index, entry.clone()))
            .collect(),
    );
    assert_eq!(
        before_the_delivery
            .promises
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![12],
        "only the open promise stays"
    );
    assert_eq!(
        before_the_delivery
            .webhooks
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![13, 14],
        "the closed webhook with a queued delivery stays"
    );
    assert_eq!(before_the_delivery.webhooks[&13].pending_count, 1);
    assert_eq!(
        send_decision(&before_the_delivery, &webhook(13)),
        closed,
        "the draining webhook is closed"
    );
    assert_eq!(
        finished(&before_the_delivery),
        vec![(4, 26), (10, 27), (5, 28), (11, 29)],
        "the four latest finished targets, by the entry that finished them"
    );
    assert!(before_the_delivery.finished_targets.evicted());
    assert_eq!(
        before_the_delivery.latest_promise_send,
        Some(OplogIndex::from_u64(28))
    );
    assert_eq!(
        send_decision(&before_the_delivery, &SendTarget::Promise { number: 5 }),
        Some(SendOutcome::Refused(SendRefusal::PromiseAlreadySent))
    );
    assert_eq!(send_decision(&before_the_delivery, &webhook(11)), closed);

    let whole = fold(AgentMode::Durable, start(), entries.clone());
    assert_eq!(
        whole.webhooks.keys().copied().collect::<Vec<_>>(),
        vec![14],
        "the closed webhook finishes with its last delivery"
    );
    assert!(whole.webhook_deliveries.is_empty());
    assert_eq!(
        finished(&whole),
        vec![(10, 27), (5, 28), (11, 29), (13, 31)]
    );
    assert_eq!(send_decision(&whole, &webhook(13)), closed);

    // The checkpoint keeps the entry timestamps in milliseconds, so the comparison covers the
    // webhook and promise fields only.
    let records = |status: AgentStatusRecord| {
        (
            status.webhooks,
            status.promises,
            status.webhook_deliveries,
            status.finished_targets,
            status.latest_promise_send,
            status.next_webhook_or_promise_number,
        )
    };
    for at in 1..31 {
        let (prefix, tail) = entries
            .clone()
            .into_iter()
            .partition(|(index, _)| *index <= OplogIndex::from_u64(at));
        let baseline: AgentStatusRecord = golem_common::serialization::decode(
            &golem_common::serialization::serialize(&fold(AgentMode::Durable, start(), prefix))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            records(fold(AgentMode::Durable, baseline, tail)),
            records(whole.clone()),
            "checkpoint at {at}"
        );
    }

    let ephemeral = fold(AgentMode::Ephemeral, start(), entries);
    assert_eq!(
        ephemeral.finished_targets.len(),
        13,
        "no index holds the finished records of an ephemeral agent, so it keeps them all"
    );
    assert!(!ephemeral.finished_targets.evicted());
}

/// The region fold of `entries` from `baseline` and its pending updates.
fn fold_regions(
    baseline: &AgentStatusRecord,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> RegionFold {
    fold_regions_from(baseline, baseline.pending_updates.clone(), entries)
}

#[test]
fn cancellation_obligations_survive_status_checkpoint_without_local_prepared() {
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamCancellationRequest,
        StreamConsumerCancelAppliedRecord, StreamConsumerCancelIntentRecord, StreamEndpointSide,
        StreamError, StreamRecordReference, StreamRegistrationInvocation, StreamTerminal,
        StreamTerminalAuthor,
    };
    for representation in 0..3 {
        let intent = StreamConsumerCancelIntentRecord {
            format_version: 1,
            session_key: StreamRegistrationInvocation::Remote(StreamInvocationId {
                callee_environment_id: EnvironmentId::new(),
                callee: AgentId::from_parts(7, 1),
                callee_fingerprint: golem_common::model::AgentFingerprint(Uuid::new_v4()),
                idempotency_key: InvocationId(Uuid::new_v4()),
            }),
            consumer_invocation: InvocationId(Uuid::from_u128(1)),
            source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(21))),
            epoch: 7,
            cancellation: StreamCancellationRequest {
                direction: SessionStreamRole::Output,
                side: StreamEndpointSide::Consumer,
                authored_by: StreamTerminalAuthor::Host,
                terminal: StreamTerminal::Failed(StreamError::Interrupted(
                    "stream cancelled".into(),
                )),
            },
        };
        let entry = |record| OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: stream_session_payloads(record).swap_remove(representation),
            summary: None,
            tool_contract: None,
        };
        let fold = |status, index, record| {
            update_status_with_new_entries(
                AgentMode::Durable,
                status,
                BTreeMap::from([(OplogIndex::from_u64(index), entry(record))]),
                &RetryConfig::default(),
            )
            .unwrap()
        };
        let pending = fold(
            AgentStatusRecord::default(),
            2,
            StreamSessionRecord::ConsumerCancelIntent(intent.clone()),
        );
        assert!(pending.durable_stream_sessions.iter().next().is_none());
        assert_eq!(
            pending.pending_durable_stream_cancellations,
            HashMap::from([((intent.source.clone(), intent.epoch), vec![intent.clone()])])
        );
        let bytes = golem_common::serialization::serialize(&pending).unwrap();
        let pending: AgentStatusRecord = golem_common::serialization::deserialize(&bytes).unwrap();
        let mut wrong = intent.clone();
        wrong.epoch = 8;
        let pending = fold(
            pending,
            3,
            StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
                format_version: 1,
                intent: wrong,
            }),
        );
        assert_eq!(
            pending.pending_durable_stream_cancellations,
            HashMap::from([((intent.source.clone(), intent.epoch), vec![intent.clone()])])
        );
        let applied = fold(
            pending,
            4,
            StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
                format_version: 1,
                intent,
            }),
        );
        assert!(applied.pending_durable_stream_cancellations.is_empty());
        assert!(applied.durable_stream_sessions.iter().next().is_none());
    }
}

#[test]
fn stream_status_discards_reverted_sessions_and_cancellation_receipts() {
    use crate::services::worker_fork::lineage::tests::prepared;
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamCancellationRequest,
        StreamConsumerCancelAppliedRecord, StreamConsumerCancelIntentRecord, StreamEndpointSide,
        StreamError, StreamRecordReference, StreamTerminal, StreamTerminalAuthor,
    };
    let first = crate::durable_host::durable_stream::tests::identity().invocation;
    let mut second = first.clone();
    second.idempotency_key = InvocationId(Uuid::new_v4());
    let intent = StreamConsumerCancelIntentRecord {
        format_version: 1,
        session_key: golem_common::model::durable_stream::StreamRegistrationInvocation::Remote(
            first.clone(),
        ),
        consumer_invocation: InvocationId(Uuid::from_u128(1)),
        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(21))),
        epoch: 7,
        cancellation: StreamCancellationRequest {
            direction: SessionStreamRole::Output,
            side: StreamEndpointSide::Consumer,
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Interrupted("stream cancelled".into())),
        },
    };
    let mut removed_intent = intent.clone();
    removed_intent.session_key =
        golem_common::model::durable_stream::StreamRegistrationInvocation::Remote(second.clone());
    removed_intent.source = StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(22)));
    let entry = |record| OplogEntry::StreamSession {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        record: OplogPayload::Inline(Box::new(record)),
        summary: None,
        tool_contract: None,
    };
    {
        let mut entries: BTreeMap<_, _> = [
            StreamSessionRecord::Prepared(prepared(&first)),
            StreamSessionRecord::ConsumerCancelIntent(intent.clone()),
            StreamSessionRecord::Prepared(prepared(&second)),
            StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
                intent: intent.clone(),
                format_version: 1,
            }),
            StreamSessionRecord::ConsumerCancelIntent(removed_intent.clone()),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, record)| (OplogIndex::from_u64(i as u64 + 2), entry(record)))
        .collect();
        let region = OplogRegion {
            start: OplogIndex::from_u64(4),
            end: OplogIndex::from_u64(6),
        };
        entries.insert(
            OplogIndex::from_u64(7),
            OplogEntry::revert(
                region,
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        );
        let status = update_status_with_new_entries(
            AgentMode::Durable,
            AgentStatusRecord::default(),
            entries,
            &RetryConfig::default(),
        )
        .unwrap();
        assert!(
            status
                .durable_stream_sessions
                .get(&first.idempotency_key)
                .is_some()
        );
        assert!(
            status
                .durable_stream_sessions
                .get(&second.idempotency_key)
                .is_none()
        );
        let expected = intent;
        assert_eq!(
            status.pending_durable_stream_cancellations,
            HashMap::from([((expected.source.clone(), expected.epoch), vec![expected])]),
        );
    }
}

#[test]
fn memory_reconciliation_replaces_the_baseline_before_subsequent_growth() {
    for reconciled in [24, 97] {
        let entries = BTreeMap::from([
            (OplogIndex::from_u64(2), OplogEntry::grow_memory(13)),
            (
                OplogIndex::from_u64(3),
                OplogEntry::memory_size_reconciled(reconciled),
            ),
            (OplogIndex::from_u64(4), OplogEntry::grow_memory(9)),
        ]);
        assert_eq!(
            calculate_total_linear_memory_size(64, &DeletedRegions::new(), &entries),
            reconciled + 9
        );
    }
}

#[test]
fn successful_update_resets_total_linear_memory_size() {
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(2),
            OplogEntry::successful_update(
                ComponentRevision::new(2).unwrap(),
                100,
                Some(32),
                HashSet::new(),
                None,
                None,
            ),
        ),
        (OplogIndex::from_u64(3), OplogEntry::grow_memory(8)),
    ]);

    assert_eq!(
        calculate_total_linear_memory_size(64, &DeletedRegions::new(), &entries),
        40
    );
}

/// Why `commit_and_update_state` still compares the folded record against the previous one
/// instead of taking "the commit produced entries" as the answer: the comparison guards a start
/// status that another path built. Before it applies the entries, the fold removes the oplog
/// processor checkpoints that are neither active nor in flight, also when there are no entries.
/// A fold never gives such a checkpoint, but a start status that another path built can hold
/// one. So an empty fold can still change the record, and skipping it would drop that change.
#[test]
fn empty_fold_is_not_the_identity() {
    let retry = RetryConfig::default();
    let grant = PluginInstallationId::new();
    let baseline = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(10),
        active_plugins: HashSet::new(),
        oplog_processor_checkpoints: HashMap::from([(
            grant,
            OplogProcessorCheckpointState {
                target_agent_id: None,
                confirmed_up_to: OplogIndex::from_u64(5),
                sending_up_to: OplogIndex::from_u64(5),
                last_batch_start: OplogIndex::from_u64(5),
                delivery: None,
            },
        )]),
        ..AgentStatusRecord::default()
    };

    let folded = update_status_with_new_entries(
        AgentMode::Durable,
        baseline.clone(),
        BTreeMap::new(),
        &retry,
    )
    .unwrap();

    assert!(folded.oplog_processor_checkpoints.is_empty());
    assert_ne!(folded, baseline);
}

/// The other half: any entry moves `oplog_idx`, so a non-empty fold always differs.
#[test]
fn any_entry_moves_the_oplog_index() {
    let retry = RetryConfig::default();
    let baseline = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(10),
        ..AgentStatusRecord::default()
    };

    let folded = update_status_with_new_entries(
        AgentMode::Durable,
        baseline.clone(),
        BTreeMap::from([(OplogIndex::from_u64(11), OplogEntry::grow_memory(8))]),
        &retry,
    )
    .unwrap();

    assert_eq!(folded.oplog_idx, OplogIndex::from_u64(11));
    assert_ne!(folded, baseline);
}

/// Only a settlement leaves the state index: a result's validator, the index of its
/// `AgentInvocationFinished`, stays current when its background work ends, while work after the
/// result, other hints and the next invocation move the index, in one fold or incremental folds.
#[test]
fn only_a_settlement_leaves_the_state_index() {
    let retry = RetryConfig::default();
    let idx = OplogIndex::from_u64;
    let read = InvocationId(Uuid::new_v4());
    let write = InvocationId(Uuid::new_v4());
    let fold = |baseline: &AgentStatusRecord, entries: Vec<(u64, OplogEntry)>| {
        update_status_with_new_entries(
            AgentMode::Durable,
            baseline.clone(),
            entries.into_iter().map(|(i, e)| (idx(i), e)).collect(),
            &retry,
        )
        .unwrap()
    };
    let baseline = AgentStatusRecord {
        oplog_idx: idx(10),
        state_oplog_idx: idx(10),
        ..AgentStatusRecord::default()
    };
    let settled = || OplogEntry::agent_invocation_settled(read, 0);

    let finished = fold(
        &baseline,
        vec![
            (11, started_invocation(&read)),
            (12, finished_awaiting(&read)),
        ],
    );
    assert_eq!(finished.state_oplog_idx, idx(12));

    let incremental = fold(&finished, vec![(13, settled())]);
    let whole = fold(
        &baseline,
        vec![
            (11, started_invocation(&read)),
            (12, finished_awaiting(&read)),
            (13, settled()),
        ],
    );
    for status in [&incremental, &whole] {
        assert_eq!(
            (status.oplog_idx, status.state_oplog_idx),
            (idx(13), idx(12))
        );
    }

    let drained = fold(
        &finished,
        vec![(13, OplogEntry::grow_memory(8)), (14, settled())],
    );
    assert_eq!(
        (drained.oplog_idx, drained.state_oplog_idx),
        (idx(14), idx(13))
    );

    let next = fold(
        &finished,
        vec![(13, settled()), (14, started_invocation(&write))],
    );
    assert_eq!(next.state_oplog_idx, idx(14));
    let after_settled = fold(&incremental, vec![(14, OplogEntry::interrupted())]);
    assert_eq!(after_settled.state_oplog_idx, idx(14));
}

fn rpc_waiter(n: u128) -> golem_common::model::agent::RpcWaiter {
    golem_common::model::agent::RpcWaiter {
        owned_agent_id: OwnedAgentId::new(
            EnvironmentId(Uuid::from_u128(n)),
            &AgentId::from_parts(7, n),
        ),
        fingerprint: AgentFingerprint(Uuid::from_u128(n + 1000)),
    }
}

fn rpc_waiter_registered(
    key: &InvocationId,
    waiter: &golem_common::model::agent::RpcWaiter,
) -> OplogEntry {
    OplogEntry::RpcWaiterRegistered {
        timestamp: Timestamp::now_utc(),
        invocation_id: *key,
        waiter_agent_id: waiter.owned_agent_id.agent_id(),
        waiter_environment_id: waiter.owned_agent_id.environment_id,
        waiter_fingerprint: waiter.fingerprint,
    }
}

fn rpc_waiters_woken(key: &InvocationId) -> OplogEntry {
    OplogEntry::RpcWaitersWoken {
        timestamp: Timestamp::now_utc(),
        invocation_id: *key,
    }
}

/// A registration stays after the invocation's result until the agent records the wake, once per
/// waiter incarnation, in one fold and in incremental folds of these entries. Neither waiter entry
/// moves the state index.
#[test]
fn rpc_waiters_stay_registered_until_woken() {
    let retry = RetryConfig::default();
    let idx = OplogIndex::from_u64;
    let key = InvocationId(Uuid::new_v4());
    let other = InvocationId(Uuid::new_v4());
    let (first, second) = (rpc_waiter(1), rpc_waiter(2));
    let fold = |baseline: &AgentStatusRecord, entries: Vec<(u64, OplogEntry)>| {
        update_status_with_new_entries(
            AgentMode::Durable,
            baseline.clone(),
            entries.into_iter().map(|(i, e)| (idx(i), e)).collect(),
            &retry,
        )
        .unwrap()
    };
    let baseline = AgentStatusRecord {
        oplog_idx: idx(10),
        state_oplog_idx: idx(10),
        ..AgentStatusRecord::default()
    };
    let registered = vec![
        (11, started_invocation(&key)),
        (12, rpc_waiter_registered(&key, &first)),
        (13, rpc_waiter_registered(&key, &first)),
        (14, rpc_waiter_registered(&key, &second)),
        (15, rpc_waiter_registered(&other, &first)),
    ];
    let partial = fold(&baseline, registered.clone());
    assert_eq!(partial.state_oplog_idx, idx(11));
    assert_eq!(
        partial.rpc_waiters[&key],
        vec![first.clone(), second.clone()]
    );

    let finished = fold(&partial, vec![(16, finished_invocation(&key))]);
    let whole = fold(
        &baseline,
        registered
            .iter()
            .cloned()
            .chain([(16, finished_invocation(&key))])
            .collect(),
    );
    assert_eq!(finished.rpc_waiters, whole.rpc_waiters);
    assert_eq!(finished.rpc_waiters[&key], vec![first.clone(), second]);

    let woken = fold(&finished, vec![(17, rpc_waiters_woken(&key))]);
    assert_eq!(woken.rpc_waiters, HashMap::from([(other, vec![first])]));
    assert_eq!((woken.oplog_idx, woken.state_oplog_idx), (idx(17), idx(16)));
}

/// A registration recorded after the invocation's result is not added, also when the result is in
/// the same fold; a registration recorded before it is.
#[test]
fn rpc_waiter_registered_after_the_result_is_not_added() {
    let retry = RetryConfig::default();
    let idx = OplogIndex::from_u64;
    let key = InvocationId(Uuid::new_v4());
    let waiter = rpc_waiter(1);
    let fold = |baseline: &AgentStatusRecord, entries: Vec<(u64, OplogEntry)>| {
        update_status_with_new_entries(
            AgentMode::Durable,
            baseline.clone(),
            entries.into_iter().map(|(i, e)| (idx(i), e)).collect(),
            &retry,
        )
        .unwrap()
    };
    let baseline = AgentStatusRecord {
        oplog_idx: idx(10),
        ..AgentStatusRecord::default()
    };
    let finished = fold(
        &baseline,
        vec![
            (11, started_invocation(&key)),
            (12, finished_invocation(&key)),
        ],
    );

    let late = fold(&finished, vec![(13, rpc_waiter_registered(&key, &waiter))]);
    assert!(late.rpc_waiters.is_empty());

    let same_fold = fold(
        &baseline,
        vec![
            (11, started_invocation(&key)),
            (12, finished_invocation(&key)),
            (13, rpc_waiter_registered(&key, &waiter)),
        ],
    );
    assert!(same_fold.rpc_waiters.is_empty());

    let early = fold(
        &baseline,
        vec![
            (11, started_invocation(&key)),
            (12, rpc_waiter_registered(&key, &waiter)),
            (13, finished_invocation(&key)),
        ],
    );
    assert_eq!(early.rpc_waiters[&key], vec![waiter]);
}

/// A revert does not drop a registration: it is another agent's wait, not agent state.
#[test]
fn rpc_waiter_registration_survives_a_revert_of_its_region() {
    let retry = RetryConfig::default();
    let idx = OplogIndex::from_u64;
    let key = InvocationId(Uuid::new_v4());
    let waiter = rpc_waiter(1);
    let entries: BTreeMap<OplogIndex, OplogEntry> = [
        (11, started_invocation(&key)),
        (12, rpc_waiter_registered(&key, &waiter)),
        (
            13,
            OplogEntry::revert(
                OplogRegion::from_range(11..=12),
                ComponentRevision::INITIAL,
                Box::new(Caller::anonymous()),
            ),
        ),
    ]
    .into_iter()
    .map(|(i, e)| (idx(i), e))
    .collect();
    let reverted = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord {
            oplog_idx: idx(10),
            ..AgentStatusRecord::default()
        },
        entries,
        &retry,
    )
    .unwrap();

    assert_eq!(reverted.rpc_waiters[&key], vec![waiter]);
}

/// The execution-begun bit is set by a `Restart` and survives later folds without one.
#[test]
fn restart_sets_ephemeral_execution_begun_permanently() {
    let retry = RetryConfig::default();
    let baseline = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(2),
        ..AgentStatusRecord::default()
    };
    let before = update_status_with_new_entries(
        AgentMode::Ephemeral,
        baseline,
        BTreeMap::from([(OplogIndex::from_u64(3), OplogEntry::grow_memory(8))]),
        &retry,
    )
    .unwrap();
    assert!(!before.ephemeral_execution_begun);

    let begun = update_status_with_new_entries(
        AgentMode::Ephemeral,
        before,
        BTreeMap::from([(OplogIndex::from_u64(4), OplogEntry::restart())]),
        &retry,
    )
    .unwrap();
    assert!(begun.ephemeral_execution_begun);

    let later = update_status_with_new_entries(
        AgentMode::Ephemeral,
        begun,
        BTreeMap::from([(OplogIndex::from_u64(5), OplogEntry::grow_memory(8))]),
        &retry,
    )
    .unwrap();
    assert!(later.ephemeral_execution_begun);
}

fn create_with_mark(never_live: bool) -> OplogEntry {
    let component_id = ComponentId::new();
    OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
        standalone_tool: None,
        agent_id: AgentId::from_parts(7, 1),
        component_id: Some(component_id),
        agent_type_name: None,
        canonical_key: None,
        owner_kind: OwnerKind::ComponentAgent,
        agent_mode: AgentMode::Durable,
        component_revision: ComponentRevision::INITIAL,
        env: vec![],
        environment_id: EnvironmentId::new(),
        created_by: AccountId::new(),
        parent: None,
        component_size: 100,
        initial_total_linear_memory_size: 200,
        initial_active_plugins: HashSet::new(),
        local_agent_config: Vec::new(),
        constructor_parameters: None,
        instance_id: uuid::Uuid::new_v4(),
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::Fork,
            None,
            Caller::anonymous(),
            &InvocationContextStack::fresh(),
        ),
        never_live,
    }))
}

/// The fold takes the mark from `Create` and keeps it through later folds, a revert and an
/// update. A marked agent reports `Sandboxed`, while its folded `status` keeps the replayed state
/// and never holds `Sandboxed`.
#[test]
fn the_never_live_mark_survives_folds_and_reports_sandboxed_over_the_folded_status() {
    let retry = RetryConfig::default();
    let fold = |status: AgentStatusRecord, entries: Vec<(u64, OplogEntry)>| {
        update_status_with_new_entries(
            AgentMode::Durable,
            status,
            entries
                .into_iter()
                .map(|(index, entry)| (OplogIndex::from_u64(index), entry))
                .collect(),
            &retry,
        )
        .unwrap()
    };

    let unmarked = fold(
        AgentStatusRecord::default(),
        vec![(1, create_with_mark(false)), (2, OplogEntry::resumed(None))],
    );
    assert!(!unmarked.never_live);
    assert_eq!(unmarked.status, AgentStatus::Running);
    assert_eq!(unmarked.reported_status(), AgentStatus::Running);
    assert_eq!(unmarked.underlying_status(), None);

    let running = fold(
        AgentStatusRecord::default(),
        vec![(1, create_with_mark(true)), (2, OplogEntry::resumed(None))],
    );
    assert!(running.never_live);
    assert_eq!(running.status, AgentStatus::Running);
    assert_eq!(running.reported_status(), AgentStatus::Sandboxed);
    assert_eq!(running.underlying_status(), Some(AgentStatus::Running));

    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };
    let updated = fold(
        running.clone(),
        vec![
            (
                3,
                OplogEntry::pending_update(
                    update,
                    None,
                    Box::new(golem_common::model::caller::Caller::anonymous()),
                ),
            ),
            (
                4,
                OplogEntry::successful_update(
                    ComponentRevision::new(2).unwrap(),
                    100,
                    None,
                    Default::default(),
                    None,
                    None,
                ),
            ),
        ],
    );
    assert!(updated.never_live);
    assert_eq!(
        updated.component_revision,
        ComponentRevision::new(2).unwrap()
    );
    assert_eq!(updated.status, AgentStatus::Running);
    assert_eq!(updated.reported_status(), AgentStatus::Sandboxed);

    let interrupted = fold(updated, vec![(5, OplogEntry::interrupted())]);
    assert!(interrupted.never_live);
    assert_eq!(interrupted.status, AgentStatus::Interrupted);
    assert_eq!(interrupted.reported_status(), AgentStatus::Sandboxed);
    assert_eq!(
        interrupted.underlying_status(),
        Some(AgentStatus::Interrupted)
    );

    let reverted = fold(
        AgentStatusRecord::default(),
        vec![
            (1, create_with_mark(true)),
            (2, OplogEntry::resumed(None)),
            (3, OplogEntry::interrupted()),
            (
                4,
                OplogEntry::revert(
                    OplogRegion::from_range(3..=3),
                    ComponentRevision::INITIAL,
                    Box::new(golem_common::model::caller::Caller::anonymous()),
                ),
            ),
        ],
    );
    assert!(reverted.never_live);
    assert_eq!(reverted.reported_status(), AgentStatus::Sandboxed);
    assert_ne!(reverted.status, AgentStatus::Sandboxed);

    let exited = fold(running, vec![(3, OplogEntry::exited())]);
    assert!(exited.never_live);
    assert_eq!(exited.status, AgentStatus::Exited);
    assert_eq!(exited.reported_status(), AgentStatus::Sandboxed);
    assert_eq!(exited.underlying_status(), Some(AgentStatus::Exited));
}

/// A status computed from a region with a backlog of schedules, in descending order of their
/// deadlines, counts the due invocations as one that folds the same entries one at a time or in
/// small chunks.
#[test]
fn a_region_of_schedules_in_descending_order_counts_the_due_invocations() {
    let retry = RetryConfig::default();
    let scheduled = |index: u128, deadline: u64| {
        let mut entry = pending_invocation_entry(&InvocationId(Uuid::from_u128(index)));
        let OplogEntry::PendingAgentInvocation { not_before, .. } = &mut entry else {
            unreachable!()
        };
        *not_before = Some(Timestamp::from(deadline));
        entry
    };
    // Deadlines 1000, 900, ..., 100, then one invocation without a deadline.
    let mut entries = BTreeMap::from([(OplogIndex::from_u64(1), create_with_mark(false))]);
    for step in 0..10u64 {
        entries.insert(
            OplogIndex::from_u64(2 + step),
            scheduled(100 + step as u128, 1_000 - 100 * step),
        );
    }
    entries.insert(
        OplogIndex::from_u64(12),
        pending_invocation_entry(&InvocationId(Uuid::from_u128(200))),
    );

    let at_once = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries.clone(),
        &retry,
    )
    .unwrap();
    // Chunks fold the way a reconstruction reads the oplog: each chunk appends the deadlines of
    // its schedules unordered, also a chunk's only one, and only the reconstruction orders them,
    // after its last chunk. The status answers the same before and after that.
    let in_chunks = |size: usize| {
        let entries = entries.clone().into_iter().collect::<Vec<_>>();
        entries
            .chunks(size)
            .fold(AgentStatusRecord::default(), |status, chunk| {
                super::update_status_with_new_entries_internal(
                    AgentMode::Durable,
                    status,
                    chunk.iter().cloned().collect(),
                    &retry,
                    true,
                    super::DeadlineOrder::Deferred,
                )
                .unwrap()
                .unwrap()
            })
    };
    let mut folds = (1..=4).map(in_chunks).collect::<Vec<_>>();
    for (status, size) in folds.iter().zip(1..) {
        assert!(
            !status.pending_invocations.deadlines_in_order(),
            "chunks of {size} entry leave the descending deadlines to the reconstruction's sort, \
             not to an ordered insertion each"
        );
    }
    assert!(
        at_once.pending_invocations.deadlines_in_order(),
        "a commit orders the deadlines after its fold"
    );
    folds.extend(folds.clone().into_iter().map(|mut status| {
        status.pending_invocations.order_deadlines();
        status
    }));

    for (now, due) in [(50, 1), (100, 2), (550, 6), (999, 10), (1_000, 11)] {
        for status in std::iter::once(&at_once).chain(&folds) {
            let pending = &status.pending_invocations;
            assert!(
                pending.due_count_reaches(due, Timestamp::from(now)),
                "{due} invocations are due at {now}"
            );
            assert!(
                !pending.due_count_reaches(due + 1, Timestamp::from(now)),
                "only {due} invocations are due at {now}"
            );
        }
    }
}

/// A pending entry keeps only the part of its call-tree ancestry that names the agent holding it,
/// and the fold takes that agent from `Create` even when `Create` was folded earlier.
#[test]
fn a_pending_invocation_keeps_only_the_ancestors_on_its_own_agent() {
    use golem_common::base_model::{AncestorInvocation, InvocationAncestors};
    use golem_common::model::{InvocationRequestOperation, StoredAgentInvocationPayload};

    let retry = RetryConfig::default();
    let here = AgentId::from_parts(7, 1);
    let elsewhere = AgentId::from_parts(7, 2);
    let own_invocation = InvocationId(Uuid::from_u128(11));
    let other_invocation = InvocationId(Uuid::from_u128(12));
    let ancestors: InvocationAncestors = [
        (here, AncestorInvocation::Invocation(own_invocation)),
        (here, AncestorInvocation::AgentWork),
        (elsewhere, AncestorInvocation::Invocation(other_invocation)),
    ]
    .into_iter()
    .collect();
    let pending = OplogEntry::pending_agent_invocation(
        None,
        InvocationId(Uuid::from_u128(13)),
        Box::new(InvocationRequestOperation::SaveSnapshot),
        OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
            caller: Caller::anonymous(),
        })),
        TraceId::generate(),
        Vec::new(),
        Vec::new(),
        Box::new(ancestors),
        true,
        None,
    );

    let created = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        BTreeMap::from([(OplogIndex::from_u64(1), create_with_mark(false))]),
        &retry,
    )
    .unwrap();
    assert_eq!(created.agent_id, Some(here));
    let status = update_status_with_new_entries(
        AgentMode::Durable,
        created,
        BTreeMap::from([(OplogIndex::from_u64(2), pending)]),
        &retry,
    )
    .unwrap();

    assert_eq!(
        status.pending_invocations[0].ancestors_here,
        [
            AncestorInvocation::Invocation(own_invocation),
            AncestorInvocation::AgentWork,
        ]
        .into_iter()
        .collect(),
        "the entry keeps the target's own ancestors and drops the other agent's"
    );
}

/// An invocation ends only when it can never run or settle again: a retry or an agent trap
/// records a result for an invocation that keeps running, and a finish that awaits settlement
/// keeps it settling.
#[test]
fn an_invocation_ends_only_when_it_neither_runs_nor_settles() {
    let retrying = InvocationId(Uuid::from_u128(1));
    let finished = InvocationId(Uuid::from_u128(2));
    let in_function_retry = OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        Some(retrying),
        AgentError::TransientError("retried in the call".to_string()),
        OplogIndex::from_u64(2),
        Some(RetryPolicyState::Counter(1)),
        Some(Timestamp::from(2_000)),
        None,
    );
    let agent_trap = OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        Some(retrying),
        AgentError::TransientError("trapped".to_string()),
        OplogIndex::from_u64(2),
        Some(RetryPolicyState::Counter(1)),
        None,
        None,
    );
    let settled = OplogEntry::AgentInvocationSettled {
        timestamp: Timestamp::now_utc(),
        invocation_id: retrying,
        consumed_fuel: 0,
    };
    let steps = [
        (started_invocation(&retrying), false),
        (in_function_retry, false),
        (agent_trap, false),
        (finished_awaiting(&retrying), false),
        (settled, true),
    ];

    let mut status = AgentStatusRecord::default();
    for (offset, (entry, ended)) in steps.into_iter().enumerate() {
        status = update_status_with_new_entries(
            AgentMode::Durable,
            status,
            BTreeMap::from([(OplogIndex::from_u64(offset as u64 + 1), entry)]),
            &RetryConfig::default(),
        )
        .unwrap();
        assert!(
            status.invocation_results.contains_key(&retrying) || offset == 0,
            "step {offset} records a result"
        );
        assert_eq!(status.has_ended(&retrying), ended, "step {offset}");
    }

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        status,
        BTreeMap::from([
            (OplogIndex::from_u64(6), started_invocation(&finished)),
            (OplogIndex::from_u64(7), finished_invocation(&finished)),
        ]),
        &RetryConfig::default(),
    )
    .unwrap();
    assert!(status.has_ended(&finished));
}

fn fold_marked_method_failure(recovery_error: Option<OplogEntry>) -> AgentStatusRecord {
    let invocation_id = InvocationId(Uuid::new_v4());
    let mut entries = vec![create_with_mark(true), started_invocation(&invocation_id)];
    entries.extend(recovery_error);
    entries.push(OplogEntry::agent_invocation_failed(
        None,
        invocation_id,
        AgentError::InternalError("method gave up".into()),
        OplogIndex::from_u64(2),
        false,
    ));
    update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries
            .into_iter()
            .enumerate()
            .map(|(position, entry)| (OplogIndex::from_u64(position as u64 + 1), entry))
            .collect(),
        &RetryConfig::default(),
    )
    .unwrap()
}

/// A method failure stays local to its invocation and leaves the agent idle. On a marked agent
/// the reported status stays `Sandboxed`, and the idle state is only the underlying status.
#[test]
fn a_marked_agent_stays_sandboxed_after_a_method_failure() {
    let failed = fold_marked_method_failure(None);

    assert!(failed.never_live);
    assert_eq!(failed.status, AgentStatus::Idle);
    assert_eq!(failed.last_error_kind, None);
    assert_eq!(failed.reported_status(), AgentStatus::Sandboxed);
    assert_eq!(failed.underlying_status(), Some(AgentStatus::Idle));
}

/// A method failure does not hide an unresolved recovery: the folded status stays `Retrying`
/// until the recovery succeeds. On a marked agent that state is the underlying status, and the
/// reported status stays `Sandboxed`.
#[test]
fn a_marked_agent_stays_sandboxed_after_a_method_failure_during_unresolved_recovery() {
    let failed = fold_marked_method_failure(Some(OplogEntry::error(
        None,
        OplogErrorKind::Recovery,
        None,
        AgentError::InternalError("replay diverged".to_string()),
        OplogIndex::from_u64(2),
        None,
        None,
        None,
    )));

    assert!(failed.never_live);
    assert_eq!(failed.status, AgentStatus::Retrying);
    assert_eq!(failed.last_error_kind, Some(OplogErrorKind::Recovery));
    assert_eq!(failed.reported_status(), AgentStatus::Sandboxed);
    assert_eq!(failed.underlying_status(), Some(AgentStatus::Retrying));
}

fn export_owner_fingerprint() -> AgentFingerprint {
    AgentFingerprint(uuid::Uuid::from_u128(1))
}

fn export_admission_baseline() -> AgentStatusRecord {
    AgentStatusRecord {
        export_fork_admissions: golem_common::model::ExportForkAdmissions {
            owner_fingerprint: Some(export_owner_fingerprint()),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn export_fork_admission(target: AgentId, session: &str, updated_millis: u64) -> OplogEntry {
    let source = AgentId::from_parts(7, 2);
    OplogEntry::StreamSession {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        record: OplogPayload::Inline(Box::new(StreamSessionRecord::ExportForkAdmitted(
            StreamExportForkAdmittedRecord {
                format_version: 1,
                target,
                request_hash: vec![1; 32],
                candidate: StreamExportForkCandidate {
                    export: StreamExportFork {
                        source,
                        source_environment_id: EnvironmentId::new(),
                        source_fingerprint: export_owner_fingerprint(),
                        source_path: "/source".into(),
                        session: session.into(),
                        route_scope:
                            golem_common::model::durable_stream::durable_stream_route_scope(
                                "environment",
                                "1",
                                "route",
                            ),
                        slot: "output".into(),
                        expected_method: "run".into(),
                        requested_offset: None,
                        anchor: None,
                        sub_offset: 0,
                        content_type: "application/octet-stream".into(),
                        initial_content_hash: vec![2; 32],
                        closed: false,
                        target_expiry_policy: StreamSessionExpiryPolicy::None,
                    },
                    horizon: OplogIndex::from_u64(20),
                    cut: OplogIndex::from_u64(10),
                    selected: StreamId(uuid::Uuid::new_v4()),
                    source_invocation: StreamInvocationId {
                        callee_environment_id: EnvironmentId::new(),
                        callee: target,
                        callee_fingerprint: export_owner_fingerprint(),
                        idempotency_key: InvocationId(Uuid::new_v5(
                            &Uuid::NAMESPACE_OID,
                            session.as_bytes(),
                        )),
                    },
                    target_session_key: InvocationId(Uuid::from_u128(2)),
                    expiry_policy: StreamSessionExpiryPolicy::None,
                    expiry_deadline_millis: None,
                    retained_through: None,
                    initial: None,
                },
                updated_millis,
                credit_millis: updated_millis + 100,
            },
        ))),
        summary: None,
        tool_contract: None,
    }
}

#[test]
fn export_fork_admission_fold_is_incremental_and_idempotent_per_target() {
    let target = AgentId::from_parts(7, 3);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(2),
            export_fork_admission(target, "s", 10),
        ),
        (
            OplogIndex::from_u64(3),
            export_fork_admission(target, "s", 20),
        ),
    ]);
    let rebuilt = update_status_with_new_entries(
        AgentMode::Durable,
        export_admission_baseline(),
        entries.clone(),
        &RetryConfig::default(),
    )
    .unwrap();
    let first = update_status_with_new_entries(
        AgentMode::Durable,
        export_admission_baseline(),
        BTreeMap::from([(
            OplogIndex::from_u64(2),
            entries[&OplogIndex::from_u64(2)].clone(),
        )]),
        &RetryConfig::default(),
    )
    .unwrap();
    let incremental = update_status_with_new_entries(
        AgentMode::Durable,
        first,
        BTreeMap::from([(
            OplogIndex::from_u64(3),
            entries[&OplogIndex::from_u64(3)].clone(),
        )]),
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(incremental, rebuilt);
    let all = rebuilt.export_fork_admissions;
    assert_eq!(all.session_counts.get("s"), Some(&1));
    assert_eq!(
        all.reservations[&target].oplog_index,
        OplogIndex::from_u64(3)
    );
    assert_eq!(all.credit_millis, Some(120));
}

#[test]
fn export_fork_admission_fold_accepts_serialized_inline_payload() {
    let target = AgentId::from_parts(7, 4);
    let OplogEntry::StreamSession {
        timestamp,
        entity_parent_start_index,
        record: OplogPayload::Inline(record),
        ..
    } = export_fork_admission(target, "s", 10)
    else {
        unreachable!()
    };
    let bytes = golem_common::serialization::serialize(record.as_ref()).unwrap();
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(2),
        OplogEntry::StreamSession {
            timestamp,
            entity_parent_start_index,
            record: OplogPayload::SerializedInline {
                bytes,
                cached: None,
            },
            summary: None,
            tool_contract: None,
        },
    )]);

    let rebuilt = update_status_with_new_entries(
        AgentMode::Durable,
        export_admission_baseline(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(
        rebuilt
            .export_fork_admissions
            .reservations
            .contains_key(&target)
    );
    assert_eq!(
        rebuilt.export_fork_admissions.session_counts.get("s"),
        Some(&1)
    );
}

#[test]
fn export_fork_admission_fold_accepts_cached_payloads_and_rejects_missing_external() {
    let target = AgentId::from_parts(7, 5);
    let OplogEntry::StreamSession {
        record: OplogPayload::Inline(record),
        ..
    } = export_fork_admission(target, "s", 10)
    else {
        unreachable!()
    };
    let bytes = golem_common::serialization::serialize(record.as_ref()).unwrap();

    for payload in [
        OplogPayload::SerializedInline {
            bytes,
            cached: Some(Arc::new(record.as_ref().clone())),
        },
        OplogPayload::External {
            payload_id: PayloadId::new(),
            md5_hash: vec![0; 16],
            cached: Some(Arc::new(record.as_ref().clone())),
        },
    ] {
        let rebuilt = update_status_with_new_entries(
            AgentMode::Durable,
            export_admission_baseline(),
            BTreeMap::from([(
                OplogIndex::from_u64(2),
                OplogEntry::stream_session(None, payload, None, None),
            )]),
            &RetryConfig::default(),
        )
        .unwrap();
        assert!(
            rebuilt
                .export_fork_admissions
                .reservations
                .contains_key(&target)
        );
    }

    let error = super::update_status_with_new_entries(
        AgentMode::Durable,
        export_admission_baseline(),
        BTreeMap::from([(
            OplogIndex::from_u64(2),
            OplogEntry::stream_session(
                None,
                OplogPayload::External {
                    payload_id: PayloadId::new(),
                    md5_hash: vec![0; 16],
                    cached: None,
                },
                None,
                None,
            ),
        )]),
        &RetryConfig::default(),
    )
    .unwrap_err();
    assert_eq!(
        error,
        "durable stream session record payload has not been loaded"
    );
}

#[test]
fn export_fork_admission_fold_distinguishes_retained_reverted_and_new_owner() {
    let target = AgentId::from_parts(7, 6);
    let admitted = export_fork_admission(target, "s", 10);
    let region = OplogRegion::from_index_range(OplogIndex::from_u64(2)..=OplogIndex::from_u64(2));
    let retained = super::calculate_export_fork_admissions(
        export_admission_baseline().export_fork_admissions,
        &DeletedRegions::new(),
        &BTreeMap::from([(OplogIndex::from_u64(2), admitted.clone())]),
    )
    .unwrap();
    assert!(retained.reservations.contains_key(&target));

    let deleted = DeletedRegionsBuilder::from_regions(vec![region]).build();
    let reverted = super::calculate_export_fork_admissions(
        export_admission_baseline().export_fork_admissions,
        &deleted,
        &BTreeMap::from([(OplogIndex::from_u64(2), admitted)]),
    )
    .unwrap();
    assert!(reverted.reservations.is_empty());

    let cut = StreamForkCutRecord {
        format_version: 1,
        request_hash: vec![3; 32],
        creation_fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
        export: None,
        cut_index: OplogIndex::from_u64(2),
        revert: None,
        epoch_floor: 1,
        selected_stream_id: None,
        retained_through: None,
    };
    let unchanged = super::calculate_export_fork_admissions(
        retained,
        &DeletedRegions::new(),
        &BTreeMap::from([(
            OplogIndex::from_u64(4),
            OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                record: OplogPayload::Inline(Box::new(StreamSessionRecord::ForkCut(cut))),
                summary: None,
                tool_contract: None,
            },
        )]),
    )
    .unwrap();
    assert!(unchanged.reservations.contains_key(&target));
}

#[test]
fn export_fork_admission_fold_ignores_ancestor_after_reverting_before_fork_cut() {
    let target = AgentId::from_parts(7, 7);
    let cut = StreamForkCutRecord {
        format_version: 1,
        request_hash: vec![3; 32],
        creation_fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
        export: None,
        cut_index: OplogIndex::from_u64(2),
        revert: None,
        epoch_floor: 1,
        selected_stream_id: None,
        retained_through: None,
    };
    let mut create = TestCase::builder(0).build().entries[0].oplog_entry.clone();
    let child_fingerprint = AgentFingerprint(uuid::Uuid::from_u128(2));
    let OplogEntry::Create { parameters, .. } = &mut create else {
        unreachable!()
    };
    parameters.instance_id = child_fingerprint.0;
    let entries = BTreeMap::from([
        (OplogIndex::INITIAL, create),
        (
            OplogIndex::from_u64(2),
            export_fork_admission(target, "ancestor-session", 10),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::stream_session(
                None,
                OplogPayload::Inline(Box::new(StreamSessionRecord::ForkCut(cut))),
                None,
                None,
            ),
        ),
    ]);
    let deleted = DeletedRegionsBuilder::from_regions(vec![OplogRegion::from_index_range(
        OplogIndex::from_u64(3)..=OplogIndex::from_u64(3),
    )])
    .build();

    let rebuilt = super::update_status_with_precomputed_regions(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
        regions_without_updates(deleted),
        std::collections::VecDeque::new(),
    )
    .unwrap();

    assert_eq!(
        rebuilt.export_fork_admissions.owner_fingerprint,
        Some(child_fingerprint)
    );
    assert!(
        !rebuilt
            .export_fork_admissions
            .reservations
            .contains_key(&target)
    );
    assert!(rebuilt.export_fork_admissions.session_counts.is_empty());
}

#[test]
fn export_fork_admission_retry_before_publication_recovers_cut_and_budgets() {
    use crate::services::worker_fork::admission::{self, Admission};

    let target = AgentId::from_parts(7, 8);
    let OplogEntry::StreamSession {
        record: OplogPayload::Inline(template),
        ..
    } = export_fork_admission(target, "session", 1500)
    else {
        unreachable!()
    };
    let StreamSessionRecord::ExportForkAdmitted(template) = *template else {
        unreachable!()
    };
    let original = template.candidate;
    let accepted = admission::reserve(
        &Default::default(),
        target,
        vec![1; 32],
        original.clone(),
        1,
        2,
        1500,
    )
    .unwrap();
    assert_eq!(accepted.credit_millis, 1000);
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(21),
        OplogEntry::stream_session(
            None,
            OplogPayload::Inline(Box::new(StreamSessionRecord::ExportForkAdmitted(accepted))),
            None,
            None,
        ),
    )]);
    // No target exists yet; reconstruct solely from the source's committed admission.
    let rebuilt = update_status_with_new_entries(
        AgentMode::Durable,
        export_admission_baseline(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();
    let mut later = original.clone();
    later.cut = OplogIndex::from_u64(30);
    later.horizon = OplogIndex::from_u64(40);
    assert_eq!(
        admission::reserve(
            &rebuilt.export_fork_admissions,
            target,
            vec![1; 32],
            later.clone(),
            0,
            0,
            1500
        ),
        Err(Admission::Existing {
            oplog_index: OplogIndex::from_u64(21)
        })
    );
    assert_eq!(
        admission::reserve(
            &rebuilt.export_fork_admissions,
            target,
            vec![2; 32],
            later.clone(),
            10,
            10,
            1500
        ),
        Err(Admission::Conflict)
    );
    let second = crate::test_agent_id("second");
    assert_eq!(
        admission::reserve(
            &rebuilt.export_fork_admissions,
            second,
            vec![2; 32],
            later.clone(),
            1,
            2,
            1500
        ),
        Err(Admission::LimitReached)
    );
    later.export.session = "other-session".into();
    let second_record = admission::reserve(
        &rebuilt.export_fork_admissions,
        second,
        vec![2; 32],
        later.clone(),
        1,
        2,
        1500,
    )
    .unwrap();
    assert_eq!(second_record.credit_millis, 0);
    let rebuilt = update_status_with_new_entries(
        AgentMode::Durable,
        rebuilt,
        BTreeMap::from([(
            OplogIndex::from_u64(22),
            OplogEntry::stream_session(
                None,
                OplogPayload::Inline(Box::new(StreamSessionRecord::ExportForkAdmitted(
                    second_record,
                ))),
                None,
                None,
            ),
        )]),
        &RetryConfig::default(),
    )
    .unwrap();
    let third = crate::test_agent_id("third");
    later.export.session = "third-session".into();
    for now in [1400, 1999] {
        assert_eq!(
            admission::reserve(
                &rebuilt.export_fork_admissions,
                third,
                vec![3; 32],
                later.clone(),
                1,
                2,
                now
            ),
            Err(Admission::RateLimited {
                retry_after_seconds: 1
            })
        );
    }
    assert_eq!(
        admission::reserve(
            &rebuilt.export_fork_admissions,
            third,
            vec![3; 32],
            later,
            1,
            2,
            2000
        )
        .unwrap()
        .credit_millis,
        0
    );
}

#[test]
async fn empty() {
    let test_case = TestCase::builder(0).build();

    run_test_case(test_case).await;
}

#[test]
async fn the_status_reader_reads_nothing_past_its_horizon() {
    let test_case = TestCase::builder(0)
        .add(OplogEntry::recovery_succeeded(), |status| status)
        .build();
    let reader = super::StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        OplogIndex::from_u64(1),
    );
    let regions =
        super::reconstruction::read_region_entries(&reader, OplogIndex::from_u64(2), 1, false)
            .await
            .unwrap()
            .unwrap();
    assert!(regions.is_empty());
    assert!(test_case.read_starts.lock().unwrap().is_empty());
}

#[test]
async fn last_error_gives_the_error_and_the_stderr_of_the_failed_invocation() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let retry_from = OplogIndex::from_u64(2);
    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], idempotency_key)
        .add(
            OplogEntry::log(
                None,
                None,
                golem_common::model::oplog::LogLevel::Stderr,
                String::new(),
                "boom\n".to_string(),
                None,
            ),
            |status| status,
        )
        .add(
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(idempotency_key),
                AgentError::TransientError("failed".to_string()),
                retry_from,
                None,
                None,
                None,
            ),
            |mut status| {
                status.status = AgentStatus::Failed;
                status
            },
        )
        .build();
    let status = calculate_last_known_status_for_existing_worker(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
    )
    .await
    .unwrap();

    let last_error = crate::durable_host::last_error(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        &status,
    )
    .await
    .expect("the oplog reads")
    .expect("a failed agent has a last error");

    assert_eq!(
        (last_error.error, last_error.stderr, last_error.retry_from),
        (
            AgentError::TransientError("failed".to_string()),
            "boom\n".to_string(),
            retry_from
        )
    );
}

#[test]
async fn semantic_retry_state_keeps_status_retrying_after_legacy_retry_limit() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let retry_from = OplogIndex::from_u64(2);
    let retry_state = RetryPolicyState::Counter(56);
    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], idempotency_key)
        .add_at(
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(idempotency_key),
                AgentError::TransientError("transient".to_string()),
                retry_from,
                Some(retry_state.clone()),
                None,
                None,
            ),
            move |mut status, timestamp| {
                status.status = AgentStatus::Retrying;
                status.last_error_kind = Some(OplogErrorKind::Invocation);
                status.current_retry_state.insert(retry_from, retry_state);
                expect_ended(
                    &mut status,
                    idempotency_key,
                    InvocationEnd::Retrying,
                    timestamp,
                );
                status
            },
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn exhausted_semantic_retry_state_marks_status_failed() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let retry_from = OplogIndex::from_u64(2);
    let retry_state = RetryPolicyState::AndThen {
        left: Box::new(RetryPolicyState::Counter(3)),
        right: Box::new(RetryPolicyState::Terminal),
        on_right: true,
    };
    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], idempotency_key)
        .add_at(
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(idempotency_key),
                AgentError::TransientError("transient".to_string()),
                retry_from,
                Some(retry_state.clone()),
                None,
                None,
            ),
            move |mut status, timestamp| {
                status.status = AgentStatus::Failed;
                status.terminal_failure_at = Some(timestamp);
                status.terminal_failure_index = Some(status.oplog_idx);
                status.last_error_kind = Some(OplogErrorKind::Invocation);
                status.current_retry_state.insert(retry_from, retry_state);
                expect_ended(
                    &mut status,
                    idempotency_key,
                    InvocationEnd::Retrying,
                    timestamp,
                );
                status
            },
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn recovery_failure_remains_failed_until_recovery_succeeds() {
    let retry_from = OplogIndex::from_u64(1);
    let test_case = TestCase::builder(0)
        .add(
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::InternalError("replay diverged".to_string()),
                retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
            move |mut status| {
                status.status = AgentStatus::Failed;
                status.last_error_kind = Some(OplogErrorKind::Recovery);
                status
                    .current_retry_state
                    .insert(retry_from, RetryPolicyState::Terminal);
                status
            },
        )
        .add(OplogEntry::recovery_succeeded(), |mut status| {
            status.status = AgentStatus::Idle;
            status.last_error_kind = None;
            status
        })
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn infrastructure_recovery_ignores_existing_semantic_retry_count() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let retry_from = OplogIndex::from_u64(1);
    let exhausted = RetryPolicyState::Counter(100);
    let test_case = TestCase::builder(0)
        .add(
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(idempotency_key),
                AgentError::TransientError("semantic failure".to_string()),
                retry_from,
                Some(exhausted.clone()),
                None,
                None,
            ),
            {
                let exhausted = exhausted.clone();
                move |mut status| {
                    status.status = AgentStatus::Failed;
                    status.last_error_kind = Some(OplogErrorKind::Invocation);
                    status.current_retry_state.insert(retry_from, exhausted);
                    status
                }
            },
        )
        .add(
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::Unknown("payload backend unavailable".to_string()),
                retry_from,
                None,
                None,
                None,
            ),
            move |mut status| {
                status.status = AgentStatus::Retrying;
                status.last_error_kind = Some(OplogErrorKind::Recovery);
                status.current_retry_state.insert(retry_from, exhausted);
                status
            },
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn incomplete_invocation_replay_does_not_hide_recovery_failure() {
    let retry_from = OplogIndex::from_u64(1);
    let idempotency_key = InvocationId(Uuid::new_v4());
    let test_case = TestCase::builder(0)
        .add(
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::InternalError("replay diverged".to_string()),
                retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
            move |mut status| {
                status.status = AgentStatus::Failed;
                status.last_error_kind = Some(OplogErrorKind::Recovery);
                status
                    .current_retry_state
                    .insert(retry_from, RetryPolicyState::Terminal);
                status
            },
        )
        .add_at(
            OplogEntry::AgentInvocationStarted {
                ancestors: Default::default(),
                timestamp: Timestamp::now_utc(),
                invocation_id: idempotency_key,
                operation: Box::new(InvocationRequestOperation::AgentMethod {
                    method_name: "a".to_string(),
                }),
                payload: OplogPayload::Inline(Box::new(
                    StoredAgentInvocationPayload::AgentMethod {
                        input: SchemaValue::Record { fields: Vec::new() }
                            .try_into()
                            .unwrap(),
                        allow_streams: false,
                        caller: Caller::anonymous(),
                        scope_card: None,
                    },
                )),
                trace_id: TraceId::generate(),
                trace_states: Vec::new(),
                invocation_context: Vec::new(),
                wallet_pin: Box::new(test_invocation_wallet_pin()),
            },
            {
                move |mut status, timestamp| {
                    expect_started(
                        &mut status,
                        idempotency_key,
                        InvocationOperation::Method("a".to_string()),
                        timestamp,
                    );
                    status
                }
            },
        )
        .add_at(
            OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::now_utc(),
                invocation_id: idempotency_key,
                result: golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
                    Box::new(AgentInvocationResult::AgentInitialization.into()),
                )),
                method_name: None,
                consumed_fuel: 0,
                component_revision: ComponentRevision::INITIAL,
                awaits_settlement: false,
                tool_contract: None,
            },
            {
                move |mut status, timestamp| {
                    expect_ended(
                        &mut status,
                        idempotency_key,
                        InvocationEnd::Completed,
                        timestamp,
                    );
                    status.invocations_since_snapshot += 1;
                    status
                }
            },
        )
        .add(OplogEntry::recovery_succeeded(), |mut status| {
            status.status = AgentStatus::Idle;
            status.last_error_kind = None;
            status
        })
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn stale_recovery_success_must_not_clear_a_later_interrupt() {
    let retry_from = OplogIndex::from_u64(1);
    let test_case = TestCase::builder(0)
        .add(
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::InternalError("replay diverged".to_string()),
                retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
            move |mut status| {
                status.status = AgentStatus::Failed;
                status.last_error_kind = Some(OplogErrorKind::Recovery);
                status
                    .current_retry_state
                    .insert(retry_from, RetryPolicyState::Terminal);
                status
            },
        )
        .add(OplogEntry::interrupted(), |mut status| {
            status.status = AgentStatus::Interrupted;
            status
        })
        .add(OplogEntry::recovery_succeeded(), |mut status| {
            status.status = AgentStatus::Interrupted;
            status.last_error_kind = None;
            status
        })
        .build();

    run_test_case(test_case).await;
}

#[test]
fn recovery_success_in_deleted_region_must_not_clear_failure() {
    let retry_from = OplogIndex::from_u64(1);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::InternalError("replay diverged".to_string()),
                retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
        ),
        (OplogIndex::from_u64(2), OplogEntry::recovery_succeeded()),
    ]);
    let deleted_regions = DeletedRegionsBuilder::from_regions(vec![OplogRegion {
        start: OplogIndex::from_u64(2),
        end: OplogIndex::from_u64(2),
    }])
    .build();

    let (status, last_error_kind, retry_state, _, _) = calculate_latest_worker_status(
        AgentStatus::Idle,
        None,
        HashMap::new(),
        HashMap::new(),
        None,
        &running_after(&deleted_regions, &entries),
        &RetryConfig::default(),
        &DeletedRegions::default(),
        &deleted_regions,
        &entries,
        &mut None,
        &mut None,
        &mut None,
    );

    assert_eq!(status, AgentStatus::Failed);
    assert_eq!(last_error_kind, Some(OplogErrorKind::Recovery));
    assert_eq!(
        retry_state.get(&retry_from),
        Some(&RetryPolicyState::Terminal)
    );
}

#[test]
fn recovery_success_preserves_retry_state_from_skipped_region() {
    let invocation_retry_from = OplogIndex::from_u64(10);
    let recovery_retry_from = OplogIndex::from_u64(20);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(InvocationId(Uuid::new_v4())),
                AgentError::TransientError("invocation attempt failed".to_string()),
                invocation_retry_from,
                Some(RetryPolicyState::Counter(3)),
                None,
                None,
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::InternalError("replay diverged".to_string()),
                recovery_retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
        ),
        (OplogIndex::from_u64(3), OplogEntry::recovery_succeeded()),
    ]);
    let skipped_regions = DeletedRegionsBuilder::from_regions(vec![OplogRegion {
        start: OplogIndex::from_u64(1),
        end: OplogIndex::from_u64(1),
    }])
    .build();

    let (_, _, retry_state, _, _) = calculate_latest_worker_status(
        AgentStatus::Idle,
        None,
        HashMap::new(),
        HashMap::new(),
        None,
        &running_after(&DeletedRegions::default(), &entries),
        &RetryConfig::default(),
        &skipped_regions,
        &DeletedRegions::default(),
        &entries,
        &mut None,
        &mut None,
        &mut None,
    );

    assert_eq!(
        retry_state.get(&invocation_retry_from),
        Some(&RetryPolicyState::Counter(3)),
        "retry state from skipped history is needed by subsequent attempts"
    );
}

#[test]
fn retry_deadline_belongs_to_the_waiting_call_until_its_terminal() {
    // Calls of one entity body share its retry point; each deadline still belongs to the call
    // whose `Start` its error names.
    let entity_start = OplogIndex::from_u64(1);
    let (call_a, call_b, call_c) = (
        OplogIndex::from_u64(2),
        OplogIndex::from_u64(6),
        OplogIndex::from_u64(4),
    );
    let start = |name: &str| OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: Some(entity_start),
        function_name: HostFunctionName::Custom(name.to_string()),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    let retry_error = |call, retry_at| {
        OplogEntry::error(
            Some(entity_start),
            OplogErrorKind::Invocation,
            None,
            AgentError::TransientError("in-function retry".to_string()),
            entity_start,
            Some(RetryPolicyState::Counter(1)),
            Some(Timestamp::from(retry_at)),
            Some(call),
        )
    };
    let entries = BTreeMap::from([
        // A waits a 1 h backoff, then the guest cancels it.
        (call_a, start("http send A")),
        (OplogIndex::from_u64(3), retry_error(call_a, 3_600_000)),
        // A concurrent sibling C waits a 60 s backoff, then a shorter retry replaces it.
        (call_c, start("http send C")),
        (OplogIndex::from_u64(5), retry_error(call_c, 60_000)),
        (call_b, start("rpc B")),
        (OplogIndex::from_u64(7), retry_error(call_c, 5_000)),
        (
            OplogIndex::from_u64(8),
            OplogEntry::Cancelled {
                timestamp: Timestamp::now_utc(),
                start_index: call_a,
                partial: None,
                span_finished: None,
                awaited_rpc_binding: None,
            },
        ),
    ]);

    let (_, _, _, retry_at, _) = calculate_latest_worker_status(
        AgentStatus::Running,
        None,
        HashMap::new(),
        HashMap::new(),
        None,
        &running_after(&DeletedRegions::default(), &entries),
        &RetryConfig::default(),
        &DeletedRegions::default(),
        &DeletedRegions::default(),
        &entries,
        &mut None,
        &mut None,
        &mut None,
    );

    assert_eq!(
        retry_at,
        HashMap::from([(call_c, Timestamp::from(5_000))]),
        "the cancelled call's deadline ends with it, B never backed off, and C keeps only its own latest deadline"
    );
}

#[test]
fn a_call_that_waits_out_its_retry_backoff_keeps_the_agent_retrying_until_its_own_end() {
    // An HTTP send and the write of its request trailers run concurrently. The send fails and
    // waits out its backoff in the call; the trailers write ends during that wait.
    let (send, trailers) = (OplogIndex::from_u64(1), OplogIndex::from_u64(2));
    let start = |name: &str| OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::Custom(name.to_string()),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    let end = |start_index| OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index,
        response: None,
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
        tool_contract: None,
    };
    let fold = |entries: &BTreeMap<OplogIndex, OplogEntry>| {
        calculate_latest_worker_status(
            AgentStatus::Running,
            None,
            HashMap::new(),
            HashMap::new(),
            None,
            &running_after(&DeletedRegions::default(), entries),
            &RetryConfig::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            entries,
            &mut None,
            &mut None,
            &mut None,
        )
        .0
    };
    let mut entries = BTreeMap::from([
        (send, start("http send")),
        (trailers, start("trailers write")),
        (
            OplogIndex::from_u64(3),
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                None,
                AgentError::TransientError("in-function retry".to_string()),
                send,
                Some(RetryPolicyState::Counter(1)),
                Some(Timestamp::from(10_000)),
                Some(send),
            ),
        ),
        (OplogIndex::from_u64(4), end(trailers)),
        (OplogIndex::from_u64(5), start("log write")),
    ]);
    assert_eq!(
        fold(&entries),
        AgentStatus::Retrying,
        "the sibling's End and a new Start during the backoff do not end the wait"
    );

    entries.insert(OplogIndex::from_u64(6), end(send));
    assert_eq!(
        fold(&entries),
        AgentStatus::Running,
        "the End of the call that waited ends the retry"
    );
}

#[test]
fn repeated_infrastructure_recovery_failures_do_not_consume_invocation_retry_state() {
    let invocation_retry_from = OplogIndex::from_u64(10);
    let recovery_retry_from = OplogIndex::from_u64(20);
    let mut retry_state = HashMap::from([(invocation_retry_from, RetryPolicyState::Counter(2))]);

    for attempt in 0..5 {
        let entries = BTreeMap::from([(
            OplogIndex::from_u64(21 + attempt),
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::Unknown("component service unavailable".to_string()),
                recovery_retry_from,
                None,
                None,
                None,
            ),
        )]);
        let (status, kind, updated_retry_state, _, _) = calculate_latest_worker_status(
            AgentStatus::Retrying,
            Some(OplogErrorKind::Recovery),
            retry_state,
            HashMap::new(),
            None,
            &running_after(&DeletedRegions::default(), &entries),
            &RetryConfig::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            &entries,
            &mut None,
            &mut None,
            &mut None,
        );

        assert_eq!(status, AgentStatus::Retrying);
        assert_eq!(kind, Some(OplogErrorKind::Recovery));
        assert_eq!(
            updated_retry_state.get(&invocation_retry_from),
            Some(&RetryPolicyState::Counter(2))
        );
        assert!(!updated_retry_state.contains_key(&recovery_retry_from));
        retry_state = updated_retry_state;
    }
}

#[test]
async fn invocation_failure_is_classified_separately_from_recovery_failure() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let retry_from = OplogIndex::from_u64(1);
    let test_case = TestCase::builder(0)
        .add_at(
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(idempotency_key),
                AgentError::PermanentError("application failed".to_string()),
                retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
            move |mut status, timestamp| {
                status.status = AgentStatus::Failed;
                status.terminal_failure_at = Some(timestamp);
                status.terminal_failure_index = Some(status.oplog_idx);
                status.last_error_kind = Some(OplogErrorKind::Invocation);
                status
                    .current_retry_state
                    .insert(retry_from, RetryPolicyState::Terminal);
                status
            },
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn recovery_errors_are_not_treated_as_invocation_rejections() {
    let retry_from = OplogIndex::from_u64(1);
    for error in [
        AgentError::PermissionDenied("startup denied".to_string()),
        AgentError::InvalidRequest("invalid startup".to_string()),
    ] {
        let test_case = TestCase::builder(0)
            .add_at(
                OplogEntry::error(
                    None,
                    OplogErrorKind::Recovery,
                    None,
                    error,
                    retry_from,
                    Some(RetryPolicyState::Terminal),
                    None,
                    None,
                ),
                move |mut status, timestamp| {
                    status.status = AgentStatus::Failed;
                    status.terminal_failure_at = Some(timestamp);
                    status.terminal_failure_index = Some(status.oplog_idx);
                    status.last_error_kind = Some(OplogErrorKind::Recovery);
                    status
                        .current_retry_state
                        .insert(retry_from, RetryPolicyState::Terminal);
                    status
                },
            )
            .build();

        run_test_case(test_case).await;
    }
}

#[test]
async fn invocation_results() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .grow_memory(100)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .agent_invocation_started("b", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn invocation_local_failure_finishes_only_its_key_and_keeps_the_agent_idle() {
    let failed = InvocationId(Uuid::new_v4());
    let following = InvocationId(Uuid::new_v4());
    let test_case = TestCase::builder(0)
        .agent_invocation_started("fail", vec![], failed)
        .add_at(
            OplogEntry::agent_invocation_failed(
                None,
                failed,
                AgentError::InternalError("method gave up".into()),
                OplogIndex::INITIAL,
                false,
            ),
            move |mut status, timestamp| {
                expect_ended(&mut status, failed, InvocationEnd::Failed, timestamp);
                status.invocations_since_snapshot += 1;
                status.status = AgentStatus::Idle;
                status
            },
        )
        .agent_invocation_started("following", vec![], following)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            following,
            ComponentRevision::INITIAL,
        )
        .build();
    run_test_case(test_case).await;
}

#[test]
fn invocation_local_failure_does_not_hide_unresolved_recovery_or_preserve_retry_state() {
    let anchor = OplogIndex::from_u64(13);
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(29),
        OplogEntry::agent_invocation_failed(
            None,
            InvocationId(Uuid::new_v4()),
            AgentError::InternalError("method gave up".into()),
            anchor,
            false,
        ),
    )]);
    for recovery in [false, true] {
        let (status, kind, retries, _, _) = calculate_latest_worker_status(
            AgentStatus::Retrying,
            Some(if recovery {
                OplogErrorKind::Recovery
            } else {
                OplogErrorKind::Invocation
            }),
            HashMap::from([(anchor, RetryPolicyState::Counter(2))]),
            HashMap::new(),
            None,
            &running_after(&DeletedRegions::default(), &entries),
            &RetryConfig::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            &entries,
            &mut None,
            &mut None,
            &mut None,
        );
        if recovery {
            assert_eq!(status, AgentStatus::Retrying);
            assert_eq!(kind, Some(OplogErrorKind::Recovery));
            assert_eq!(retries.get(&anchor), Some(&RetryPolicyState::Counter(2)));
        } else {
            assert_eq!(status, AgentStatus::Idle);
            assert_eq!(kind, None);
            assert!(retries.is_empty());
        }
    }
}

#[test]
async fn background_work_after_invocation_result_runs_until_settled() {
    let invocation = InvocationId(Uuid::new_v4());
    let background_start = OplogIndex::from_u64(4);
    let test_case = TestCase::builder(0)
        .agent_invocation_started("spawns", vec![], invocation)
        .agent_invocation_finished_awaiting(
            AgentInvocationResult::AgentInitialization,
            invocation,
            ComponentRevision::INITIAL,
            true,
        )
        .add(
            OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::Custom("background".to_string()),
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
                    HostRequestNoInput {},
                )))),
                durable_function_type: DurableFunctionType::ReadLocal,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            },
            |mut status| {
                assert_eq!(status.oplog_idx, background_start);
                status.status = AgentStatus::Running;
                status
            },
        )
        .add(
            OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: background_start,
                response: None,
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
                tool_contract: None,
            },
            |mut status| {
                status.status = AgentStatus::Running;
                status
            },
        )
        .add(
            OplogEntry::agent_invocation_settled(invocation, 17),
            |mut status| {
                status.running.settle(&invocation);
                status.status = AgentStatus::Idle;
                status
            },
        )
        .build();

    let fold = |entries: &[TestEntry]| {
        let entries = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                (
                    OplogIndex::from_u64(idx as u64 + 1),
                    entry.oplog_entry.clone(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        calculate_latest_worker_status(
            AgentStatus::Idle,
            None,
            HashMap::new(),
            HashMap::new(),
            None,
            &running_after(&DeletedRegions::default(), &entries),
            &RetryConfig::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            &entries,
            &mut None,
            &mut None,
            &mut None,
        )
        .0
    };
    let settled = test_case.entries.len();
    assert_eq!(fold(&test_case.entries[..3]), AgentStatus::Running);
    assert_eq!(
        fold(&test_case.entries[..settled - 1]),
        AgentStatus::Running
    );
    assert_eq!(fold(&test_case.entries), AgentStatus::Idle);

    run_test_case(test_case).await;
}

#[test]
fn an_unsettled_result_keeps_the_agent_running_through_lifecycle_hints_until_it_settles() {
    let invocation = InvocationId(Uuid::new_v4());
    let fold = |entries: &[OplogEntry]| {
        let entries = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| (OplogIndex::from_u64(idx as u64 + 2), entry.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut requests = InvocationRequests::default();
        let running_after = fold_invocation_result_entries(
            &mut requests,
            &DeletedRegions::default(),
            &entries,
            |_, _| {},
        );
        let (status, _, _, _, _) = calculate_latest_worker_status(
            AgentStatus::Running,
            None,
            HashMap::new(),
            HashMap::new(),
            None,
            &running_after,
            &RetryConfig::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            &entries,
            &mut None,
            &mut None,
            &mut None,
        );
        let settling = requests
            .running
            .settling()
            .next()
            .map(|running| *running.key());
        (status, settling)
    };
    let failed = OplogEntry::agent_invocation_failed(
        None,
        invocation,
        AgentError::InternalError("method failed".to_string()),
        OplogIndex::from_u64(1),
        true,
    );
    let mut finished = finished_invocation(&invocation);
    if let OplogEntry::AgentInvocationFinished {
        awaits_settlement, ..
    } = &mut finished
    {
        *awaits_settlement = true;
    }
    for terminal in [finished, failed] {
        let mut entries = vec![terminal];
        assert_eq!(fold(&entries), (AgentStatus::Running, Some(invocation)));
        entries.push(OplogEntry::interrupted());
        assert_eq!(fold(&entries), (AgentStatus::Interrupted, Some(invocation)));
        entries.push(OplogEntry::resumed(None));
        assert_eq!(fold(&entries), (AgentStatus::Running, Some(invocation)));
        entries.push(OplogEntry::error(
            None,
            OplogErrorKind::Recovery,
            None,
            AgentError::InternalError("replay diverged".to_string()),
            OplogIndex::from_u64(1),
            None,
            None,
            None,
        ));
        assert_eq!(fold(&entries), (AgentStatus::Retrying, Some(invocation)));
        entries.push(OplogEntry::recovery_succeeded());
        assert_eq!(fold(&entries), (AgentStatus::Running, Some(invocation)));
        entries.push(OplogEntry::agent_invocation_settled(
            InvocationId(Uuid::new_v4()),
            0,
        ));
        assert_eq!(fold(&entries), (AgentStatus::Running, Some(invocation)));
        entries.push(OplogEntry::agent_invocation_settled(invocation, 0));
        assert_eq!(fold(&entries), (AgentStatus::Idle, None));
    }
    assert_eq!(
        fold(&[finished_invocation(&invocation)]),
        (AgentStatus::Idle, None)
    );
}

#[test]
fn settled_clears_an_invocation_retry_but_not_an_unresolved_recovery() {
    let anchor = OplogIndex::from_u64(13);
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(29),
        OplogEntry::agent_invocation_settled(InvocationId(Uuid::new_v4()), 3),
    )]);
    for recovery in [false, true] {
        let (status, kind, retries, _, _) = calculate_latest_worker_status(
            AgentStatus::Retrying,
            Some(if recovery {
                OplogErrorKind::Recovery
            } else {
                OplogErrorKind::Invocation
            }),
            HashMap::from([(anchor, RetryPolicyState::Counter(2))]),
            HashMap::new(),
            None,
            &running_after(&DeletedRegions::default(), &entries),
            &RetryConfig::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            &entries,
            &mut None,
            &mut None,
            &mut None,
        );
        if recovery {
            assert_eq!(status, AgentStatus::Retrying);
            assert_eq!(kind, Some(OplogErrorKind::Recovery));
            assert_eq!(retries.get(&anchor), Some(&RetryPolicyState::Counter(2)));
        } else {
            assert_eq!(status, AgentStatus::Idle);
            assert_eq!(kind, None);
            assert!(retries.is_empty());
        }
    }
}

#[test]
async fn repeated_lifecycle_hints_preserve_completed_and_suspended_invocations() {
    let completed = InvocationId(Uuid::new_v4());
    let pending = InvocationId(Uuid::new_v4());
    let test_case = TestCase::builder(0)
        .agent_invocation_started("completed", vec![], completed)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            completed,
            ComponentRevision::INITIAL,
        )
        .add(OplogEntry::suspend(), |mut status| {
            status.status = AgentStatus::Suspended;
            status.suspend_index = Some(status.oplog_idx);
            status
        })
        .add(OplogEntry::suspend(), |mut status| {
            status.suspend_index = Some(status.oplog_idx);
            status
        })
        .add(OplogEntry::interrupted(), |mut status| {
            status.status = AgentStatus::Interrupted;
            status.suspend_index = None;
            status
        })
        .agent_invocation_started("pending", vec![], pending)
        .add_at(OplogEntry::suspend(), |mut status, timestamp| {
            status.status = AgentStatus::Suspended;
            status.suspend_index = Some(status.oplog_idx);
            expect_running_changed(&mut status, timestamp);
            status
        })
        .add_at(OplogEntry::suspend(), |mut status, timestamp| {
            status.suspend_index = Some(status.oplog_idx);
            expect_running_changed(&mut status, timestamp);
            status
        })
        .build();

    run_test_case(test_case).await;
}

#[test]
fn recovery_errors_are_not_invocation_results() {
    let key = InvocationId(Uuid::new_v4());
    let retry_from = OplogIndex::from_u64(1);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::AgentInvocationStarted {
                ancestors: Default::default(),
                timestamp: Timestamp::now_utc(),
                invocation_id: key,
                operation: Box::new(InvocationRequestOperation::AgentMethod {
                    method_name: "agent:method".to_string(),
                }),
                payload: OplogPayload::Inline(Box::new(
                    StoredAgentInvocationPayload::AgentMethod {
                        input: SchemaValue::Record { fields: Vec::new() }
                            .try_into()
                            .unwrap(),
                        allow_streams: false,
                        caller: Caller::anonymous(),
                        scope_card: None,
                    },
                )),
                trace_id: TraceId::generate(),
                trace_states: Vec::new(),
                invocation_context: Vec::new(),
                wallet_pin: Box::new(test_invocation_wallet_pin()),
            },
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::InternalError("replay diverged".to_string()),
                retry_from,
                Some(RetryPolicyState::Terminal),
                None,
                None,
            ),
        ),
    ]);
    let mut requests = InvocationRequests::default();
    let mut results = Vec::new();

    fold_invocation_result_entries(
        &mut requests,
        &DeletedRegions::default(),
        &entries,
        |key, position| results.push((*key, position)),
    );

    assert!(results.is_empty());
    let running = requests
        .running
        .get(&key)
        .expect("the invocation still runs");
    assert!(running.is_executing());
    assert_eq!(running.request().index, OplogIndex::from_u64(1));
}

fn started_invocation(key: &InvocationId) -> OplogEntry {
    OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id: *key,
        operation: Box::new(InvocationRequestOperation::AgentMethod {
            method_name: "agent:method".to_string(),
        }),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::AgentMethod {
            input: SchemaValue::Record { fields: Vec::new() }
                .try_into()
                .unwrap(),
            allow_streams: false,
            caller: Caller::anonymous(),
            scope_card: None,
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(test_invocation_wallet_pin()),
    }
}

fn finished_invocation(key: &InvocationId) -> OplogEntry {
    OplogEntry::AgentInvocationFinished {
        timestamp: Timestamp::now_utc(),
        invocation_id: *key,
        result: golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
            Box::new(AgentInvocationResult::AgentInitialization.into()),
        )),
        method_name: None,
        consumed_fuel: 0,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement: false,
        tool_contract: None,
    }
}

/// The terminal and request indexes of a result.
type FoldedResult = (OplogIndex, Option<OplogIndex>);

fn fold_results(
    entries: Vec<OplogEntry>,
) -> (Vec<(InvocationId, FoldedResult)>, Option<InvocationId>) {
    let entries = entries
        .into_iter()
        .enumerate()
        .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 1), entry))
        .collect::<BTreeMap<_, _>>();
    let mut requests = InvocationRequests::default();
    let mut results = Vec::new();
    fold_invocation_result_entries(
        &mut requests,
        &DeletedRegions::default(),
        &entries,
        |key, position| results.push((*key, (position.terminal, position.request))),
    );
    (
        results,
        requests
            .running
            .executing()
            .next()
            .map(|running| *running.key()),
    )
}

fn result(terminal: u64, request: Option<u64>) -> FoldedResult {
    (
        OplogIndex::from_u64(terminal),
        request.map(OplogIndex::from_u64),
    )
}

fn pending_invocation_entry(key: &InvocationId) -> OplogEntry {
    OplogEntry::pending_agent_invocation(
        None,
        *key,
        Box::new(InvocationRequestOperation::AgentMethod {
            method_name: "agent:method".to_string(),
        }),
        OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::AgentMethod {
            input: SchemaValue::Record { fields: Vec::new() }
                .try_into()
                .unwrap(),
            allow_streams: false,
            caller: Caller::anonymous(),
            scope_card: None,
        })),
        TraceId::generate(),
        Vec::new(),
        Vec::new(),
        Default::default(),
        true,
        None,
    )
}

fn invocation_error(invocation_id: &InvocationId) -> OplogEntry {
    OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        Some(*invocation_id),
        AgentError::TransientError("failed".to_string()),
        OplogIndex::INITIAL,
        None,
        None,
        None,
    )
}

#[test]
fn invocation_error_naming_a_finished_invocation_keeps_its_result() {
    let finished = InvocationId(Uuid::new_v4());
    let running = InvocationId(Uuid::new_v4());

    // A trap in the background work of `finished` records its error while `running` runs. It
    // does not replace the finished result, and like every trap of the agent it stops `running`,
    // which retries.
    let (results, current) = fold_results(vec![
        started_invocation(&finished),
        finished_invocation(&finished),
        started_invocation(&running),
        invocation_error(&finished),
        invocation_error(&running),
    ]);

    assert_eq!(
        results,
        vec![
            (finished, result(2, Some(1))),
            (running, result(4, Some(3))),
            (running, result(5, Some(3))),
        ]
    );
    assert_eq!(current, Some(running));

    let (results, current) = fold_results(vec![
        started_invocation(&running),
        finished_invocation(&running),
    ]);
    assert_eq!(results, vec![(running, result(2, Some(1)))]);
    assert_eq!(current, None);
}

/// The ends that a fold of `entries`, numbered from `first`, gives, in order, with their
/// terminals. `requests` carries the fold state across calls.
fn fold_ends(
    requests: &mut InvocationRequests,
    first: u64,
    entries: Vec<OplogEntry>,
) -> Vec<(InvocationId, InvocationEnd, OplogIndex)> {
    let entries = entries
        .into_iter()
        .enumerate()
        .map(|(offset, entry)| (OplogIndex::from_u64(first + offset as u64), entry))
        .collect::<BTreeMap<_, _>>();
    let mut ends = Vec::new();
    fold_invocation_result_entries(
        requests,
        &DeletedRegions::default(),
        &entries,
        |key, position| ends.push((*key, position.end, position.terminal)),
    );
    ends
}

fn finished_awaiting(key: &InvocationId) -> OplogEntry {
    let mut finished = finished_invocation(key);
    if let OplogEntry::AgentInvocationFinished {
        awaits_settlement, ..
    } = &mut finished
    {
        *awaits_settlement = true;
    }
    finished
}

/// The `Error` of a trap during background work that names no invocation, with `retry`.
fn background_error(retry: RetryPolicyState) -> OplogEntry {
    OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        None,
        AgentError::InternalError("background work trapped".to_string()),
        OplogIndex::INITIAL,
        Some(retry),
        None,
        None,
    )
}

fn background_failed(failure: u64) -> InvocationEnd {
    InvocationEnd::BackgroundFailed {
        failure: OplogIndex::from_u64(failure),
    }
}

#[test]
fn a_give_up_while_a_result_settles_is_its_background_failure() {
    let key = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    for give_up in [
        background_error(RetryPolicyState::Terminal),
        OplogEntry::exited(),
    ] {
        let mut requests = InvocationRequests::default();
        // The result and the give-up in different folds.
        assert_eq!(
            fold_ends(
                &mut requests,
                1,
                vec![started_invocation(&key), finished_awaiting(&key)]
            ),
            vec![(key, InvocationEnd::Completed, index(2))]
        );
        assert_eq!(
            fold_ends(&mut requests, 3, vec![give_up]),
            vec![(key, background_failed(3), index(2))]
        );
        assert!(requests.running.get(&key).is_some_and(|running| matches!(
            running.phase(),
            RunningPhase::Settling { result, given_up: true } if result.end == background_failed(3)
        )));
        // A later settlement of the invocation keeps the background failure.
        assert_eq!(
            fold_ends(
                &mut requests,
                4,
                vec![OplogEntry::agent_invocation_settled(key, 0)]
            ),
            vec![]
        );
        assert!(requests.running.is_empty());
    }
}

#[test]
fn a_give_up_after_a_settled_result_without_a_driving_invocation_attaches_to_none() {
    let key = InvocationId(Uuid::new_v4());
    let mut requests = InvocationRequests::default();
    assert_eq!(
        fold_ends(
            &mut requests,
            1,
            vec![
                started_invocation(&key),
                finished_awaiting(&key),
                OplogEntry::agent_invocation_settled(key, 0),
                background_error(RetryPolicyState::Terminal),
                OplogEntry::exited(),
            ]
        ),
        vec![(key, InvocationEnd::Completed, OplogIndex::from_u64(2))]
    );
}

#[test]
fn a_background_retry_that_recovers_keeps_the_result() {
    let key = InvocationId(Uuid::new_v4());
    let mut requests = InvocationRequests::default();
    assert_eq!(
        fold_ends(
            &mut requests,
            1,
            vec![
                started_invocation(&key),
                finished_awaiting(&key),
                background_error(RetryPolicyState::Counter(1)),
                OplogEntry::agent_invocation_settled(key, 0),
            ]
        ),
        vec![(key, InvocationEnd::Completed, OplogIndex::from_u64(2))]
    );
    assert!(requests.running.is_empty());
}

#[test]
fn retained_work_that_a_later_invocation_drives_fails_the_driving_invocation() {
    let spawner = InvocationId(Uuid::new_v4());
    let driver = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    let prefix = || {
        vec![
            started_invocation(&spawner),
            finished_awaiting(&spawner),
            OplogEntry::agent_invocation_settled(spawner, 0),
            started_invocation(&driver),
        ]
    };

    // The driving invocation recorded its result: the give-up is its background failure.
    let mut entries = prefix();
    entries.push(finished_awaiting(&driver));
    entries.push(background_error(RetryPolicyState::Terminal));
    assert_eq!(
        fold_ends(&mut InvocationRequests::default(), 1, entries),
        vec![
            (spawner, InvocationEnd::Completed, index(2)),
            (driver, InvocationEnd::Completed, index(5)),
            (driver, background_failed(6), index(5)),
        ]
    );

    // The driving invocation still runs: the trap names it, and it fails the ordinary way.
    let mut entries = prefix();
    entries.push(OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        Some(driver),
        AgentError::InternalError("background work trapped".to_string()),
        OplogIndex::INITIAL,
        Some(RetryPolicyState::Terminal),
        None,
        None,
    ));
    assert_eq!(
        fold_ends(&mut InvocationRequests::default(), 1, entries),
        vec![
            (spawner, InvocationEnd::Completed, index(2)),
            (driver, InvocationEnd::Retrying, index(5)),
        ]
    );
}

#[test]
fn only_an_exhausted_invocation_give_up_of_the_primary_store_fails_a_settling_result() {
    let key = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    let failed = OplogEntry::agent_invocation_failed(
        None,
        key,
        AgentError::InternalError("method failed".to_string()),
        OplogIndex::INITIAL,
        true,
    );
    // A method failure recorded at the return stays the result.
    assert_eq!(
        fold_ends(
            &mut InvocationRequests::default(),
            1,
            vec![
                started_invocation(&key),
                failed,
                background_error(RetryPolicyState::Terminal),
                OplogEntry::exited(),
            ]
        ),
        vec![(key, InvocationEnd::Failed, index(2))]
    );
    for not_a_give_up in [
        OplogEntry::error(
            None,
            OplogErrorKind::Recovery,
            None,
            AgentError::InternalError("replay diverged".to_string()),
            OplogIndex::INITIAL,
            Some(RetryPolicyState::Terminal),
            None,
            None,
        ),
        OplogEntry::error(
            Some(index(3)),
            OplogErrorKind::Invocation,
            None,
            AgentError::InternalError("entity body trapped".to_string()),
            OplogIndex::INITIAL,
            Some(RetryPolicyState::Terminal),
            None,
            None,
        ),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            None,
            AgentError::InternalError("background work trapped".to_string()),
            OplogIndex::INITIAL,
            None,
            None,
            None,
        ),
        OplogEntry::interrupted(),
        OplogEntry::suspend(),
    ] {
        assert_eq!(
            fold_ends(
                &mut InvocationRequests::default(),
                1,
                vec![
                    started_invocation(&key),
                    finished_awaiting(&key),
                    not_a_give_up,
                ]
            ),
            vec![(key, InvocationEnd::Completed, index(2))]
        );
    }
}

fn started_constructor(key: &InvocationId) -> OplogEntry {
    let mut started = started_invocation(key);
    if let OplogEntry::AgentInvocationStarted {
        operation, payload, ..
    } = &mut started
    {
        **operation = InvocationRequestOperation::AgentInitialization;
        *payload = OplogPayload::Inline(Box::new(
            StoredAgentInvocationPayload::AgentInitialization {
                input: SchemaValue::Record { fields: Vec::new() },
                caller: Caller::anonymous(),
            },
        ));
    }
    started
}

#[test]
fn a_constructor_give_up_while_it_settles_is_its_background_failure() {
    let key = InvocationId(Uuid::new_v4());
    let started = started_constructor(&key);
    assert_eq!(
        fold_ends(
            &mut InvocationRequests::default(),
            1,
            vec![
                started,
                finished_awaiting(&key),
                background_error(RetryPolicyState::Terminal),
            ]
        ),
        vec![
            (key, InvocationEnd::Completed, OplogIndex::from_u64(2)),
            (key, background_failed(3), OplogIndex::from_u64(2)),
        ]
    );
}

fn failed_awaiting(key: &InvocationId, error: AgentError) -> OplogEntry {
    OplogEntry::agent_invocation_failed(None, *key, error, OplogIndex::from_u64(1), true)
}

/// Only a method failure with `AgentError::Cancelled` ends cancelled, and a give-up during its
/// background work leaves it cancelled, while a failure with any other error stays failed.
#[test]
fn a_cancelled_method_failure_ends_cancelled_and_survives_a_give_up() {
    let index = OplogIndex::from_u64;
    for (error, end) in [
        (AgentError::Cancelled, InvocationEnd::Cancelled),
        (
            AgentError::InternalError("cancelled without a request".to_string()),
            InvocationEnd::Failed,
        ),
    ] {
        let key = InvocationId(Uuid::new_v4());
        let mut requests = InvocationRequests::default();
        assert_eq!(
            fold_ends(
                &mut requests,
                1,
                vec![started_invocation(&key), failed_awaiting(&key, error)]
            ),
            vec![(key, end, index(2))]
        );
        assert_eq!(
            fold_ends(
                &mut requests,
                3,
                vec![background_error(RetryPolicyState::Terminal)]
            ),
            vec![]
        );
        assert!(requests.running.get(&key).is_some_and(|running| matches!(
            running.phase(),
            RunningPhase::Settling { result, given_up: true } if result.end == end
        )));
    }
}

/// The failure of a constructor that ended because of a cancel request reads cancelled, and ends
/// its invocation; any other constructor failure, and a `Cancelled` error that names a method,
/// leaves it retrying.
#[test]
fn a_cancelled_constructor_failure_ends_cancelled() {
    let index = OplogIndex::from_u64;
    for (start, error, end, ended) in [
        (
            started_constructor as fn(&InvocationId) -> OplogEntry,
            AgentError::Cancelled,
            InvocationEnd::Cancelled,
            true,
        ),
        (
            started_constructor,
            AgentError::InternalError("constructor failed".to_string()),
            InvocationEnd::Retrying,
            false,
        ),
        (
            started_invocation,
            AgentError::Cancelled,
            InvocationEnd::Retrying,
            false,
        ),
    ] {
        let key = InvocationId(Uuid::new_v4());
        let mut requests = InvocationRequests::default();
        let failure = OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(key),
            error,
            OplogIndex::INITIAL,
            None,
            None,
            None,
        );
        assert_eq!(
            fold_ends(&mut requests, 1, vec![start(&key), failure]),
            vec![(key, end, index(2))]
        );
        assert_eq!(requests.running.is_executing(&key), !ended);
    }
}

/// A give-up folded on top of a stored status finds the result of the invocation that settles
/// there, and no other.
#[test]
fn a_give_up_folded_on_a_stored_status_fails_the_settling_result() {
    let key = InvocationId(Uuid::new_v4());
    let other = InvocationId(Uuid::new_v4());
    let entries = [
        started_invocation(&key),
        finished_awaiting(&key),
        background_error(RetryPolicyState::Counter(1)),
        OplogEntry::agent_invocation_settled(other, 0),
        OplogEntry::agent_invocation_settled(key, 0),
        started_invocation(&other),
        finished_awaiting(&other),
        background_error(RetryPolicyState::Terminal),
    ];
    let mut status = AgentStatusRecord::default();
    for (offset, entry) in entries.into_iter().enumerate() {
        let index = OplogIndex::from_u64(offset as u64 + 1);
        status = crate::worker::status::update_status_with_new_entries(
            AgentMode::Durable,
            status,
            BTreeMap::from([(index, entry)]),
            &RetryConfig::default(),
        )
        .expect("the status folds")
        .expect("the status folds from the new entries");
    }
    assert_eq!(
        status
            .running
            .settling()
            .map(|running| *running.key())
            .collect::<Vec<_>>(),
        vec![other]
    );
    assert_eq!(
        status
            .invocation_results
            .position(&other)
            .map(|position| position.end),
        Some(background_failed(8))
    );
    assert_eq!(
        status
            .invocation_results
            .position(&key)
            .map(|position| position.end),
        Some(InvocationEnd::Completed)
    );
    assert_eq!(status.status, AgentStatus::Failed);
}

fn agent_trap(named: Option<InvocationId>, retry: RetryPolicyState) -> OplogEntry {
    OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        named,
        AgentError::InternalError("trapped".to_string()),
        OplogIndex::INITIAL,
        Some(retry),
        None,
        None,
    )
}

/// A trap of the agent stops every running invocation, whichever one its `Error` names: each
/// invocation without a result retries, and a give-up fails the background work of each one that
/// recorded its result. An in-function retry stays the retry of the invocation it names.
#[test]
fn a_trap_of_the_agent_stops_every_running_invocation() {
    let recorded = InvocationId(Uuid::new_v4());
    let trapping = InvocationId(Uuid::new_v4());
    let other = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    let mut requests = InvocationRequests::default();
    assert_eq!(
        fold_ends(
            &mut requests,
            1,
            vec![
                started_invocation(&recorded),
                started_invocation(&trapping),
                started_invocation(&other),
                finished_awaiting(&recorded),
            ]
        ),
        vec![(recorded, InvocationEnd::Completed, index(4))]
    );
    let in_function_retry = OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        Some(other),
        AgentError::TransientError("in-function retry".to_string()),
        OplogIndex::INITIAL,
        Some(RetryPolicyState::Counter(1)),
        Some(Timestamp::from(2_500)),
        Some(index(3)),
    );
    assert_eq!(
        fold_ends(&mut requests, 5, vec![in_function_retry]),
        vec![(other, InvocationEnd::Retrying, index(5))]
    );
    assert_eq!(
        fold_ends(
            &mut requests,
            6,
            vec![agent_trap(Some(trapping), RetryPolicyState::Counter(1))]
        ),
        vec![
            (trapping, InvocationEnd::Retrying, index(6)),
            (other, InvocationEnd::Retrying, index(6)),
        ]
    );
    for key in [trapping, other] {
        assert!(requests.running.get(&key).is_some_and(|running| matches!(
            running.phase(),
            RunningPhase::Executing { last_change, .. } if *last_change == index(6)
        )));
    }
    assert_eq!(
        fold_ends(
            &mut requests,
            7,
            vec![agent_trap(None, RetryPolicyState::Terminal)]
        ),
        vec![
            (trapping, InvocationEnd::Retrying, index(7)),
            (other, InvocationEnd::Retrying, index(7)),
            (recorded, background_failed(7), index(4)),
        ]
    );
}

/// Invocations that overlap stay running independently: each result is attributed to its own
/// request, and the agent runs until the last of them settles.
#[test]
fn overlapping_invocations_run_and_settle_independently() {
    let first = InvocationId(Uuid::new_v4());
    let second = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    let entries = [
        started_invocation(&first),
        started_invocation(&second),
        finished_awaiting(&second),
        OplogEntry::agent_invocation_settled(second, 0),
        finished_awaiting(&first),
        OplogEntry::agent_invocation_settled(first, 0),
    ];
    let expected = [
        (AgentStatus::Running, vec![first], vec![]),
        (AgentStatus::Running, vec![first, second], vec![]),
        (AgentStatus::Running, vec![first], vec![second]),
        (AgentStatus::Running, vec![first], vec![]),
        (AgentStatus::Running, vec![], vec![first]),
        (AgentStatus::Idle, vec![], vec![]),
    ];
    let mut status = AgentStatusRecord::default();
    for (offset, (entry, (agent_status, executing, settling))) in
        entries.into_iter().zip(expected).enumerate()
    {
        let at = index(offset as u64 + 1);
        status = crate::worker::status::update_status_with_new_entries(
            AgentMode::Durable,
            status,
            BTreeMap::from([(at, entry)]),
            &RetryConfig::default(),
        )
        .expect("the status folds")
        .expect("the status folds from the new entries");
        assert_eq!(status.status, agent_status, "after the entry at {at}");
        assert_eq!(
            status
                .running
                .executing()
                .map(|running| *running.key())
                .collect::<Vec<_>>(),
            executing,
            "executing after the entry at {at}"
        );
        assert_eq!(
            status
                .running
                .settling()
                .map(|running| *running.key())
                .collect::<Vec<_>>(),
            settling,
            "settling after the entry at {at}"
        );
    }
    for (key, terminal, request) in [(first, 5, 1), (second, 3, 2)] {
        let position = status
            .invocation_results
            .position(&key)
            .expect("the invocation has a result");
        assert_eq!(position.terminal, index(terminal));
        assert_eq!(position.request, Some(index(request)));
        assert_eq!(position.end, InvocationEnd::Completed);
    }
}

#[test]
fn rejection_error_is_attributed_to_the_cancelled_invocation_while_another_runs() {
    let running = InvocationId(Uuid::new_v4());
    let denied = InvocationId(Uuid::new_v4());

    // A hint separates the cancellation from the error, so the error is not positionally adjacent
    // to the `CancelPendingInvocation` of the invocation it names.
    for error in [
        AgentError::PermissionDenied("permission denied".to_string()),
        AgentError::InvalidRequest("method not found".to_string()),
        AgentError::ReentrantCall("calls its own caller".to_string()),
    ] {
        let (results, current) = fold_results(vec![
            pending_invocation_entry(&denied),
            started_invocation(&running),
            OplogEntry::cancel_pending_invocation(denied, None, None),
            OplogEntry::log(
                None,
                None,
                golem_common::model::oplog::LogLevel::Stderr,
                String::new(),
                "denied\n".to_string(),
                None,
            ),
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(denied),
                error,
                OplogIndex::INITIAL,
                None,
                None,
                None,
            ),
        ]);

        assert_eq!(
            results,
            vec![(denied, result(3, Some(1))), (denied, result(5, Some(1))),]
        );
        assert_eq!(current, Some(running));
    }
}

#[test]
fn invalid_request_rejection_before_start_is_a_failure_and_not_a_cancellation() {
    let rejected = InvocationId(Uuid::new_v4());

    // The rejection is raised before `AgentInvocationStarted`, so the cancellation is observed as
    // a result first. The error that follows it must replace it.
    let (results, current) = fold_results(vec![
        pending_invocation_entry(&rejected),
        OplogEntry::cancel_pending_invocation(rejected, None, None),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(rejected),
            AgentError::InvalidRequest("Agent method not found".to_string()),
            OplogIndex::INITIAL,
            None,
            None,
            None,
        ),
    ]);

    assert_eq!(results.last(), Some(&(rejected, result(3, Some(1)))));
    assert_eq!(current, None);
}

#[test]
fn invocation_results_point_at_their_request_entry() {
    let queued = InvocationId(Uuid::new_v4());
    let cancelled = InvocationId(Uuid::new_v4());
    let running = InvocationId(Uuid::new_v4());

    // `queued` waits behind `running`, so its request is its pending entry and not the started
    // entry of the invocation that ran before it. A cancelled invocation never starts, so its
    // request stays the pending entry. An `Exited` result belongs to the running invocation.
    let (results, current) = fold_results(vec![
        started_invocation(&running),
        pending_invocation_entry(&queued),
        pending_invocation_entry(&cancelled),
        finished_invocation(&running),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        started_invocation(&queued),
        OplogEntry::exited(),
    ]);

    assert_eq!(
        results,
        vec![
            (running, result(4, Some(1))),
            (cancelled, result(5, Some(3))),
            (queued, result(7, Some(6))),
        ]
    );
    assert_eq!(current, Some(queued));
}

#[test]
async fn invocation_results_with_revert() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .grow_memory(100)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .agent_invocation_started("b", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .revert(OplogIndex::from_u64(5))
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn single_auto_update_for_running() {
    let k1 = InvocationId(Uuid::new_v4());
    let update1 = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .pending_update(&update1, |_| {})
        .successful_update(update1, 2000, &HashSet::new())
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn single_manual_update() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());
    let update1 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision: ComponentRevision::new(2).unwrap(),
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update1, |status| status.total_linear_memory_size = 200)
        .successful_update(update1, 2000, &HashSet::new())
        .agent_invocation_started("c", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .build();

    let successful = test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .successful_updates
        .last()
        .unwrap();
    assert_eq!(
        successful.pending_update.as_ref().unwrap().admission_index,
        OplogIndex::from_u64(6)
    );

    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        test_case.entries.last().unwrap().expected_status.oplog_idx,
    );
    let rebuilt = super::reconstruction::fold_status_with_precomputed_regions(
        &test_case,
        &reader,
        AgentStatusRecord::default(),
        1,
    )
    .await
    .unwrap()
    .unwrap();
    let promoted = rebuilt.authoritative_snapshot.as_ref().unwrap().index;
    assert_eq!(
        rebuilt.history.snapshot_payload(promoted).unwrap().1,
        "application/octet-stream"
    );

    run_test_case(test_case).await;
}

#[test]
async fn single_manual_failed_update() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());
    let update1 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision: ComponentRevision::new(2).unwrap(),
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update1, |_| {})
        .failed_update(update1)
        .agent_invocation_started("c", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn single_manual_failed_update_during_snapshot() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());
    let update2 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision: ComponentRevision::new(2).unwrap(),
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .failed_update(update2)
        .agent_invocation_started("c", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .build();

    let failed = test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .failed_updates
        .last()
        .unwrap();
    assert_eq!(
        failed.pending_update.as_ref().unwrap().admission_index,
        OplogIndex::from_u64(6)
    );

    run_test_case(test_case).await;
}

#[test]
async fn manual_failure_before_pending_update_does_not_remove_automatic_update() {
    let target_revision = ComponentRevision::new(2).unwrap();
    let automatic = UpdateDescription::Automatic { target_revision };
    let manual = UpdateDescription::SnapshotBased {
        target_revision,
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .pending_update(&automatic, |_| {})
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .failed_update(manual)
        .build();
    let status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(status.pending_updates.len(), 1);
    assert_eq!(status.pending_updates[0].target_revision, target_revision);
    assert_eq!(
        status.failed_updates[0]
            .pending_update
            .as_ref()
            .unwrap()
            .admission_index,
        OplogIndex::from_u64(3)
    );

    run_test_case(test_case).await;
}

#[test]
async fn reverted_manual_failure_does_not_reassign_a_later_failure() {
    let target_revision = ComponentRevision::new(2).unwrap();
    let manual = || UpdateDescription::SnapshotBased {
        target_revision,
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .failed_update(manual())
        .revert(OplogIndex::from_u64(2))
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .failed_update(manual())
        .build();
    let status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(status.failed_updates.len(), 1);
    assert_eq!(
        status.failed_updates[0]
            .pending_update
            .as_ref()
            .unwrap()
            .admission_index,
        OplogIndex::from_u64(5)
    );
    assert!(status.pending_invocations.is_empty());

    run_test_case(test_case).await;
}

#[test]
fn manual_failure_identity_is_chunk_independent_across_reverted_admission() {
    let target_revision = ComponentRevision::new(2).unwrap();
    let manual = || UpdateDescription::SnapshotBased {
        target_revision,
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let test_case = TestCase::builder(1)
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .revert(OplogIndex::INITIAL)
        .failed_update(manual())
        .build();
    let entries: Vec<_> = test_case
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            (
                OplogIndex::from_u64(index as u64 + 1),
                entry.oplog_entry.clone(),
            )
        })
        .collect();

    let fold = |chunk_size: usize| {
        let mut status = AgentStatusRecord::default();
        let mut history = BTreeMap::new();
        for chunk in entries.chunks(chunk_size) {
            let chunk: BTreeMap<_, _> = chunk.iter().cloned().collect();
            history.extend(chunk.clone());
            status = update_status_with_new_entries(
                AgentMode::Durable,
                status,
                chunk,
                &RetryConfig::default(),
            )
            .unwrap_or_else(|| {
                update_status_with_new_entries(
                    AgentMode::Durable,
                    AgentStatusRecord::default(),
                    history.clone(),
                    &RetryConfig::default(),
                )
                .expect("full fold must reconstruct a reverted baseline")
            });
        }
        status
    };

    let full = fold(entries.len());
    assert_eq!(full.failed_updates.len(), 1);
    assert_eq!(
        full.failed_updates[0]
            .pending_update
            .as_ref()
            .unwrap()
            .admission_index,
        OplogIndex::from_u64(2)
    );
    assert!(full.pending_invocations.is_empty());
    for chunk_size in 1..entries.len() {
        assert_eq!(fold(chunk_size), full, "chunk size {chunk_size}");
    }
}

#[test]
async fn manual_failure_removes_only_one_same_target_admission() {
    let target_revision = ComponentRevision::new(2).unwrap();
    let manual = UpdateDescription::SnapshotBased {
        target_revision,
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .failed_update(manual)
        .build();
    let status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        status.failed_updates[0]
            .pending_update
            .as_ref()
            .unwrap()
            .admission_index,
        OplogIndex::from_u64(2)
    );
    assert_eq!(status.pending_invocations.len(), 1);
    assert_eq!(
        status.pending_invocations[0].oplog_index,
        OplogIndex::from_u64(3)
    );

    run_test_case(test_case).await;
}

#[test]
fn revert_validation_preserves_prior_revert_while_removing_crossed_snapshot_baseline() {
    let update = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(10),
            OplogEntry::revert(
                OplogRegion::from_range(4..=9),
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (
            OplogIndex::from_u64(20),
            OplogEntry::pending_update(
                update.clone(),
                None,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (
            OplogIndex::from_u64(21),
            OplogEntry::successful_update(
                *update.target_revision(),
                100,
                None,
                Default::default(),
                None,
                None,
            ),
        ),
    ]);

    let regions = super::revert_validation_regions(
        &entries,
        &OplogRegion {
            start: OplogIndex::from_u64(7),
            end: OplogIndex::from_u64(21),
        },
    );

    assert!(regions.is_in_deleted_region(OplogIndex::from_u64(7)));
    assert!(regions.is_in_deleted_region(OplogIndex::from_u64(9)));
    assert!(!regions.is_in_deleted_region(OplogIndex::from_u64(11)));
    assert!(!regions.is_in_deleted_region(OplogIndex::from_u64(20)));
}

#[test]
fn revert_validation_ignores_unapplied_snapshot_update_in_dropped_region() {
    let update = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(3),
        OplogEntry::pending_update(
            update,
            None,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
    )]);

    let regions = super::revert_validation_regions(
        &entries,
        &OplogRegion {
            start: OplogIndex::from_u64(2),
            end: OplogIndex::from_u64(3),
        },
    );

    assert!(!regions.is_in_deleted_region(OplogIndex::from_u64(2)));
}

#[test]
fn revert_validation_removes_only_crossed_assisted_promotion() {
    let details = SnapshotAssistedUpdateDetails {
        pending_update_index: OplogIndex::from_u64(3),
        source_component_revision: ComponentRevision::new(1).unwrap(),
        source_revision_start_index: OplogIndex::INITIAL,
        snapshot_index: OplogIndex::from_u64(2),
    };
    let successful_update = OplogEntry::successful_update(
        ComponentRevision::new(2).unwrap(),
        100,
        None,
        Default::default(),
        Some(details),
        None,
    );
    let dropped_update = OplogRegion::from_range(3..=4);

    let regions = super::revert_validation_regions(
        &BTreeMap::from([(OplogIndex::from_u64(4), successful_update.clone())]),
        &dropped_update,
    );
    assert!(!regions.is_in_deleted_region(OplogIndex::from_u64(2)));

    let regions_with_overlap = super::revert_validation_regions(
        &BTreeMap::from([
            (OplogIndex::from_u64(4), successful_update),
            (
                OplogIndex::from_u64(5),
                OplogEntry::revert(
                    OplogRegion::from_range(2..=4),
                    ComponentRevision::INITIAL,
                    Box::new(golem_common::model::caller::Caller::anonymous()),
                ),
            ),
        ]),
        &OplogRegion::from_range(3..=5),
    );
    assert!(regions_with_overlap.is_in_deleted_region(OplogIndex::from_u64(2)));
}

/// The creation record of each acceptance stays with its invocation while it is pending, runs and
/// ends, whatever part of the oplog a stored status already folded. A snapshot-based update skips
/// the history of the invocations and keeps their records; a revert removes the record of the tool
/// invocation that it drops.
#[test]
fn creation_records_stay_with_their_invocations() {
    use golem_common::base_model::InvocationCreationRecord;

    let record = |byte: u8| InvocationCreationRecord(vec![byte, 0, byte]);
    let accepted = |key: &InvocationId, record: InvocationCreationRecord| {
        let mut entry = pending_invocation_entry(key);
        let OplogEntry::PendingAgentInvocation {
            creation_record, ..
        } = &mut entry
        else {
            unreachable!("a pending invocation entry");
        };
        *creation_record = Some(Box::new(record));
        entry
    };
    let run = InvocationId(Uuid::from_u128(1));
    let withdrawn = InvocationId(Uuid::from_u128(2));
    let tool_start = OplogIndex::from_u64(5);
    let tool_record = EntityCreationRecord {
        entity: AgentEntity::Tool(ToolName::try_from("summarize").unwrap()),
        record: record(3),
    };
    let entries: BTreeMap<_, _> = [
        OplogEntry::restart(),
        accepted(&run, record(1)),
        accepted(&withdrawn, record(2)),
        started_invocation(&run),
        OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::Custom("tool".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::WriteLocal,
            span_started: None,
            denial: None,
            creation_record: Some(Box::new(tool_record.clone())),
            tool_contract: None,
        },
        OplogEntry::cancel_pending_invocation(withdrawn, None, None),
        finished_invocation(&run),
        OplogEntry::pending_update(
            UpdateDescription::SnapshotBased {
                target_revision: ComponentRevision::new(2).unwrap(),
                payload: OplogPayload::Inline(Box::new(vec![])),
                mime_type: "application/octet-stream".to_string(),
                filesystem_snapshot: None,
            },
            None,
            Box::new(Caller::anonymous()),
        ),
        successful_snapshot_based_update(None),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    let fold = |status, entries| {
        update_status_with_new_entries(AgentMode::Durable, status, entries, &RetryConfig::default())
            .unwrap()
    };
    let prefix = |end: u64| {
        let end = OplogIndex::from_u64(end);
        fold(
            AgentStatusRecord::default(),
            entries
                .range(..=end)
                .map(|(i, e)| (*i, e.clone()))
                .collect(),
        )
    };

    assert_eq!(
        prefix(3)
            .pending_invocations
            .iter()
            .map(|pending| pending.creation_record.clone())
            .collect::<Vec<_>>(),
        [Some(record(1)), Some(record(2))]
    );
    assert_eq!(
        prefix(5)
            .running
            .executing()
            .map(|running| running.request().creation_record.clone())
            .collect::<Vec<_>>(),
        [Some(record(1))]
    );
    // The update skips the history, so no status stored inside it folds the update.
    let after_update = [("after the update", prefix(entries.len() as u64))];
    let before_update = (1..=7).map(|end| {
        let stored: AgentStatusRecord = golem_common::serialization::decode(
            &golem_common::serialization::serialize(&prefix(end)).unwrap(),
        )
        .unwrap();
        let tail = entries
            .range(OplogIndex::from_u64(end + 1)..OplogIndex::from_u64(8))
            .map(|(i, e)| (*i, e.clone()))
            .collect();
        ("before the update", fold(stored, tail))
    });
    for (when, status) in before_update.chain(after_update) {
        for (key, expected) in [(&run, record(1)), (&withdrawn, record(2))] {
            assert_eq!(
                status
                    .invocation_results
                    .position(key)
                    .and_then(|result| result.creation_record.clone()),
                Some(expected),
                "{when}"
            );
        }
        assert_eq!(
            status.tool_creation_records.get(&tool_start),
            Some(&tool_record),
            "{when}"
        );
    }

    let mut reverted = entries.clone();
    reverted.split_off(&OplogIndex::from_u64(8));
    reverted.insert(
        OplogIndex::from_u64(8),
        OplogEntry::revert(
            OplogRegion {
                start: tool_start,
                end: OplogIndex::from_u64(7),
            },
            ComponentRevision::INITIAL,
            Box::new(Caller::anonymous()),
        ),
    );
    assert!(
        fold(AgentStatusRecord::default(), reverted)
            .tool_creation_records
            .is_empty(),
        "a revert drops the tool invocation"
    );
}

/// A snapshot-based update to revision 2 whose `PendingUpdate` entry is at 5, followed by its
/// outcome at 9.
fn snapshot_based_update_with_outcome(outcome: OplogEntry) -> BTreeMap<OplogIndex, OplogEntry> {
    let update = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    BTreeMap::from([
        (
            OplogIndex::from_u64(5),
            OplogEntry::pending_update(
                update,
                None,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (OplogIndex::from_u64(9), outcome),
    ])
}

fn successful_snapshot_based_update(bootstrap: Option<OplogRegion>) -> OplogEntry {
    OplogEntry::successful_update(
        ComponentRevision::new(2).unwrap(),
        100,
        None,
        Default::default(),
        None,
        bootstrap,
    )
}

fn failed_update_to_revision_two() -> OplogEntry {
    OplogEntry::failed_update(
        ComponentRevision::new(2).unwrap(),
        Some("details".to_string()),
        None,
        None,
        None,
        golem_common::model::oplog::UpdateFailureClass::Other,
        None,
    )
}

fn skipped_indices(regions: &DeletedRegions) -> Vec<u64> {
    (1..=10)
        .filter(|index| regions.is_in_deleted_region(OplogIndex::from_u64(*index)))
        .collect()
}

#[test]
fn a_successful_snapshot_based_update_commits_the_bootstrap_range_of_its_target() {
    let regions = super::skipped_regions(&snapshot_based_update_with_outcome(
        successful_snapshot_based_update(Some(OplogRegion::from_range(7..=8))),
    ));

    assert_eq!(skipped_indices(&regions), vec![2, 3, 4, 5, 7, 8]);
}

#[test]
fn a_successful_snapshot_based_update_without_a_bootstrap_range_commits_its_prefix() {
    let regions = super::skipped_regions(&snapshot_based_update_with_outcome(
        successful_snapshot_based_update(None),
    ));

    assert_eq!(skipped_indices(&regions), vec![2, 3, 4, 5]);
}

#[test]
fn a_failed_snapshot_based_update_commits_the_history_of_its_attempt() {
    let regions = super::skipped_regions(&snapshot_based_update_with_outcome(
        failed_update_to_revision_two(),
    ));

    assert_eq!(skipped_indices(&regions), vec![6, 7, 8]);
}

/// An automatic update queued before the snapshot-based update succeeds at 7, after the
/// snapshot-based `PendingUpdate` entry at 5. The attempts of the snapshot-based update begin only
/// after 7, so its failure keeps the automatic update's `SuccessfulUpdate` entry and the history
/// before it.
#[test]
fn a_failed_snapshot_based_update_keeps_the_outcome_of_the_update_before_it() {
    let mut entries = snapshot_based_update_with_outcome(failed_update_to_revision_two());
    entries.insert(
        OplogIndex::from_u64(3),
        OplogEntry::pending_update(
            UpdateDescription::Automatic {
                target_revision: ComponentRevision::new(3).unwrap(),
            },
            None,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
    );
    entries.insert(
        OplogIndex::from_u64(7),
        OplogEntry::successful_update(
            ComponentRevision::new(3).unwrap(),
            100,
            None,
            Default::default(),
            None,
            None,
        ),
    );

    assert_eq!(skipped_indices(&super::skipped_regions(&entries)), vec![8]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(skipped_indices(&status.skipped_regions), vec![8]);
    assert_eq!(
        status.component_revision,
        ComponentRevision::new(3).unwrap()
    );
}

/// A failure at 7 of the manual update invocation at 3, which no `PendingUpdate` paired, ends
/// no queue element, so the attempts of the snapshot-based update at 5 still begin after 5. The
/// fold of the skipped regions alone, which does not read the manual invocations, agrees with
/// the status.
#[test]
fn a_failure_that_ends_no_queue_element_does_not_move_the_start_of_the_attempts() {
    let mut entries = snapshot_based_update_with_outcome(failed_update_to_revision_two());
    entries.insert(OplogIndex::from_u64(3), region_fold::manual_invocation(9));
    entries.insert(OplogIndex::from_u64(7), region_fold::failed(9, Some(3)));

    assert_eq!(
        skipped_indices(&super::skipped_regions(&entries)),
        vec![6, 7, 8]
    );
    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(skipped_indices(&status.skipped_regions), vec![6, 7, 8]);
}

#[test]
fn a_snapshot_based_update_that_fails_right_after_its_entry_commits_nothing() {
    let update = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let regions = super::skipped_regions(&BTreeMap::from([
        (
            OplogIndex::from_u64(5),
            OplogEntry::pending_update(
                update,
                None,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (OplogIndex::from_u64(6), failed_update_to_revision_two()),
    ]));

    assert!(regions.is_empty());
}

#[test]
fn a_failed_automatic_update_commits_nothing() {
    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };
    let regions = super::skipped_regions(&BTreeMap::from([
        (
            OplogIndex::from_u64(5),
            OplogEntry::pending_update(
                update,
                None,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (OplogIndex::from_u64(9), failed_update_to_revision_two()),
    ]));

    assert!(regions.is_empty());
}

#[test]
fn revert_validation_leaves_out_the_regions_of_a_snapshot_based_update_whose_outcome_it_drops() {
    let successful = snapshot_based_update_with_outcome(successful_snapshot_based_update(Some(
        OplogRegion::from_range(7..=8),
    )));
    let failed = snapshot_based_update_with_outcome(failed_update_to_revision_two());

    let dropping_success =
        super::revert_validation_regions(&successful, &OplogRegion::from_range(9..=9));
    let keeping_success =
        super::revert_validation_regions(&successful, &OplogRegion::from_range(10..=10));
    let dropping_failure =
        super::revert_validation_regions(&failed, &OplogRegion::from_range(9..=9));
    let keeping_failure =
        super::revert_validation_regions(&failed, &OplogRegion::from_range(10..=10));

    assert!(dropping_success.is_empty());
    assert_eq!(skipped_indices(&keeping_success), vec![2, 3, 4, 5, 7, 8]);
    assert!(dropping_failure.is_empty());
    assert_eq!(skipped_indices(&keeping_failure), vec![6, 7, 8]);
}

/// A snapshot-assisted update to revision 2 from the record at 3: its admission at 4, its
/// strategy entry at 5, followed by its outcome at 9.
fn snapshot_assisted_update_with_outcome(outcome: OplogEntry) -> BTreeMap<OplogIndex, OplogEntry> {
    BTreeMap::from([
        (
            OplogIndex::from_u64(4),
            OplogEntry::pending_update(
                automatic_update(2),
                None,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (
            OplogIndex::from_u64(5),
            OplogEntry::pending_update(
                assisted_update(2, 1, 1, 3),
                Some(OplogIndex::from_u64(4)),
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
        (OplogIndex::from_u64(9), outcome),
    ])
}

/// The target of a snapshot-assisted update replays the bootstrap block of the selected record,
/// which lies inside the record prefix that the update commits.
#[test]
fn a_successful_snapshot_assisted_update_commits_its_record_prefix() {
    let regions = super::skipped_regions(&snapshot_assisted_update_with_outcome(
        successful_snapshot_based_update(Some(OplogRegion::from_range(2..=2))),
    ));

    assert_eq!(skipped_indices(&regions), vec![2, 3]);
}

/// The attempts of a snapshot-assisted update append no entry of the target, so a failed one
/// leaves the history after its strategy entry to the source.
#[test]
fn a_failed_snapshot_assisted_update_commits_no_history() {
    let regions = super::skipped_regions(&snapshot_assisted_update_with_outcome(
        failed_update_to_revision_two(),
    ));

    assert!(skipped_indices(&regions).is_empty());
}

#[test]
fn revert_validation_leaves_out_the_record_prefix_of_a_snapshot_assisted_update_whose_outcome_it_drops()
 {
    let successful = snapshot_assisted_update_with_outcome(successful_snapshot_based_update(Some(
        OplogRegion::from_range(2..=2),
    )));

    let dropping_success =
        super::revert_validation_regions(&successful, &OplogRegion::from_range(9..=9));
    let keeping_success =
        super::revert_validation_regions(&successful, &OplogRegion::from_range(10..=10));

    assert!(dropping_success.is_empty());
    assert_eq!(skipped_indices(&keeping_success), vec![2, 3]);
}

#[test]
fn prospective_revert_keeps_deletions_from_revert_records_it_drops() {
    let update_two = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let update_three = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(3).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let test_case = TestCase::builder(1)
        .pending_update(&update_two, |_| {})
        .successful_update(update_two, 200, &HashSet::new())
        .revert(OplogIndex::INITIAL)
        .pending_update(&update_three, |_| {})
        .successful_update(update_three, 300, &HashSet::new())
        .build();
    let entries = test_case
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            (
                OplogIndex::from_u64(index as u64 + 1),
                entry.oplog_entry.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let physical_prefix = entries
        .range(..=OplogIndex::from_u64(3))
        .map(|(idx, entry)| (*idx, entry.clone()))
        .collect();
    let physical_prefix_status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        physical_prefix,
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(
        physical_prefix_status.component_revision,
        ComponentRevision::new(2).unwrap()
    );

    let mut prospective_entries = entries;
    prospective_entries.insert(
        OplogIndex::from_u64(7),
        OplogEntry::revert(
            OplogRegion {
                start: OplogIndex::from_u64(4),
                end: OplogIndex::from_u64(6),
            },
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
    );
    let prospective_status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        prospective_entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(
        prospective_status.component_revision,
        ComponentRevision::new(1).unwrap()
    );
    assert!(
        prospective_status
            .deleted_regions
            .is_in_deleted_region(OplogIndex::from_u64(2))
    );
}

#[test]
async fn single_manual_update_with_revert() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());
    let update1 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision: ComponentRevision::new(2).unwrap(),
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update1, |_| {})
        .successful_update(update1, 2000, &HashSet::new())
        .agent_invocation_started("c", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .revert(OplogIndex::from_u64(4))
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn multiple_manual_updates_with_revert() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());
    let update1 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let update2 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision: ComponentRevision::new(2).unwrap(),
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update1, |_| {})
        .failed_update(update1)
        .agent_invocation_started("c", vec![], k2)
        .pending_invocation(AgentInvocation::ManualUpdate {
            target_revision: ComponentRevision::new(2).unwrap(),
            requester: golem_common::model::caller::Caller::anonymous(),
            drain: Default::default(),
            idempotency_key: golem_common::model::InvocationId::new(),
        })
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update2, |_| {})
        .successful_update(update2, 2000, &HashSet::new())
        .revert(OplogIndex::from_u64(5))
        .build();

    run_test_case(test_case).await;
}

/// Two snapshot-based updates that both succeed: the first update's region
/// has to stay folded into the skipped regions while the second one's
/// override sits on top of it.
#[test]
async fn two_successful_manual_updates() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());
    let update1 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };
    let update2 = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(3).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: None,
    };

    let test_case = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .host_call(
            "b",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(1.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update1, |_| {})
        .successful_update(update1, 1000, &HashSet::new())
        // The suffix the second update has to replay.
        .agent_invocation_started("c", vec![], k2)
        .host_call(
            "d",
            HostRequest::NoInput(HostRequestNoInput {}),
            HostResponse::Custom(2.into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadLocal,
        )
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::new(2).unwrap(),
        )
        .pending_update(&update2, |_| {})
        .successful_update(update2, 2000, &HashSet::new())
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn a_revert_across_an_update_drops_its_name_from_the_status() {
    let k1 = InvocationId(Uuid::new_v4());
    let name = FilesystemSnapshotName::update();
    let update = UpdateDescription::SnapshotBased {
        target_revision: ComponentRevision::new(2).unwrap(),
        payload: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        filesystem_snapshot: Some(name.clone()),
    };

    let updated = TestCase::builder(1)
        .agent_invocation_started("a", vec![], k1)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .pending_update(&update, |_| {})
        .successful_update(update, 2000, &HashSet::new());
    let before_revert = updated.previous_status_record.clone();
    let test_case = updated.revert(OplogIndex::from_u64(3)).build();
    let after_revert = test_case.entries.last().unwrap().expected_status.clone();

    assert_eq!(
        before_revert
            .successful_updates
            .iter()
            .map(|update| update.filesystem_snapshot.clone())
            .collect::<Vec<_>>(),
        vec![Some(name.clone())]
    );
    assert_eq!(
        (
            names_in_use(&before_revert),
            manual_update_baseline(&before_revert.authoritative_snapshot)
        ),
        (Box::from([name]), Some(OplogIndex::from_u64(4)))
    );
    assert_eq!(
        (
            names_in_use(&after_revert),
            manual_update_baseline(&after_revert.authoritative_snapshot)
        ),
        (Box::from([]), None)
    );
    run_test_case(test_case).await;
}

#[test]
fn a_successful_update_without_a_pending_update_has_no_name_and_no_baseline() {
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(2),
        OplogEntry::successful_update(
            ComponentRevision::new(2).unwrap(),
            100,
            None,
            HashSet::new(),
            None,
            None,
        ),
    )]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord {
            oplog_idx: OplogIndex::from_u64(1),
            ..AgentStatusRecord::default()
        },
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(
        status
            .successful_updates
            .iter()
            .map(|update| (update.oplog_index, update.filesystem_snapshot.clone()))
            .collect::<Vec<_>>(),
        vec![(OplogIndex::from_u64(2), None)]
    );
    assert_eq!(status.authoritative_snapshot, None);
}

#[test]
async fn multiple_reverts() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .grow_memory(100)
        .pending_invocation(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key: k2,
            method_name: "b".to_string(),
            allow_streams: false,
            input: SchemaValue::Record {
                fields: vec![SchemaValue::Bool(true)],
            }
            .try_into()
            .unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: Caller::anonymous(),
            scope_card: None,
            authority: None,
        })
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .agent_invocation_started("b", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .revert(OplogIndex::from_u64(5))
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .agent_invocation_started("b", vec![], k2)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k2,
            ComponentRevision::INITIAL,
        )
        .revert(OplogIndex::from_u64(2))
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn cancel_pending_invocation() {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .pending_invocation(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key: k1,
            method_name: "a".to_string(),
            allow_streams: false,
            input: SchemaValue::Record {
                fields: vec![SchemaValue::Bool(true)],
            }
            .try_into()
            .unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: Caller::anonymous(),
            scope_card: None,
            authority: None,
        })
        .pending_invocation(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key: k2,
            method_name: "b".to_string(),
            allow_streams: false,
            input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: Caller::anonymous(),
            scope_card: None,
            authority: None,
        })
        .cancel_pending_invocation(k1)
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn permission_denied_rejection_survives_status_reconstruction() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let test_case = TestCase::builder(0)
        .pending_invocation(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key,
            method_name: "denied".to_string(),
            allow_streams: false,
            input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: Caller::anonymous(),
            scope_card: None,
            authority: None,
        })
        .rejected_pending_invocation(
            idempotency_key,
            AgentError::PermissionDenied("permission denied".to_string()),
        )
        .build();
    let expected = test_case.entries.last().unwrap().expected_status.clone();
    let pending_baseline = test_case.entries[1].expected_status.clone();

    let from_start = calculate_last_known_status(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let from_pending_baseline = calculate_last_known_status_for_existing_worker(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        Some(pending_baseline),
    )
    .await
    .unwrap();

    assert_eq!(from_start, expected);
    assert_eq!(from_pending_baseline, expected);
    assert_eq!(expected.status, AgentStatus::Idle);
    assert_eq!(expected.invocations_since_snapshot, 1);
    assert!(expected.pending_invocations.is_empty());
    assert!(expected.running.is_empty());
    assert_eq!(
        expected.invocation_results.get(&idempotency_key),
        Some(&expected.oplog_idx)
    );
}

#[test]
async fn invalid_request_rejection_survives_status_reconstruction() {
    let idempotency_key = InvocationId(Uuid::new_v4());
    let test_case = TestCase::builder(0)
        .pending_invocation(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key,
            method_name: "removed_method".to_string(),
            allow_streams: false,
            input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
            invocation_context: InvocationContextStack::fresh(),
            caller: Caller::anonymous(),
            scope_card: None,
            authority: None,
        })
        .rejected_pending_invocation(
            idempotency_key,
            AgentError::InvalidRequest("method not found".to_string()),
        )
        .build();
    let expected = test_case.entries.last().unwrap().expected_status.clone();
    for baseline in [
        None,
        Some(test_case.entries[1].expected_status.clone()),
        Some(test_case.entries[2].expected_status.clone()),
    ] {
        let actual = calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            baseline,
        )
        .await
        .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(actual.status, AgentStatus::Idle);
        assert_eq!(actual.invocations_since_snapshot, 1);
        assert!(actual.pending_invocations.is_empty());
        assert!(actual.running.is_empty());
        assert_eq!(
            actual.invocation_results.get(&idempotency_key),
            Some(&actual.oplog_idx)
        );
    }
}

#[test]
async fn snapshot_tracking() {
    let k1 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .snapshot()
        .grow_memory(100)
        .snapshot()
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn snapshot_confirmed_with_same_name_sets_flag() {
    let name = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(name.clone()))
        .grow_memory(10)
        .snapshot_confirmed(name.clone(), true)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(2))
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .and_then(|last| last.files.name().cloned()),
        Some(name)
    );
    assert!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_confirmed_after_successful_update_is_ignored() {
    let name = FilesystemSnapshotName::periodic();
    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(name.clone()))
        .snapshot_confirmed(name.clone(), true)
        .pending_update(&update, |_| {})
        .successful_update(update, 2000, &HashSet::new())
        .snapshot_confirmed(name, false)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        None
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .and_then(|last| last.files.name().cloned()),
        None
    );
    assert!(
        !final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_confirmed_after_reverted_snapshot_is_ignored() {
    let name = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .grow_memory(10)
        .snapshot_with_filesystem(Some(name.clone()))
        .snapshot_confirmed(name.clone(), true)
        .grow_memory(20)
        .revert(OplogIndex::from_u64(2))
        .snapshot_confirmed(name, false)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        None
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .and_then(|last| last.files.name().cloned()),
        None
    );
    assert!(
        !final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_confirmed_matches_only_the_newest_snapshot() {
    let first = FilesystemSnapshotName::periodic();
    let second = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(first.clone()))
        .snapshot_with_filesystem(Some(second.clone()))
        .snapshot_confirmed(first, false)
        .snapshot_confirmed(second.clone(), true)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(3))
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .and_then(|last| last.files.name().cloned()),
        Some(second)
    );
    assert!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_after_confirmed_snapshot_starts_an_unconfirmed_candidate() {
    let first = FilesystemSnapshotName::periodic();
    let second = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(first.clone()))
        .snapshot_confirmed(first, true)
        .snapshot_with_filesystem(Some(second.clone()))
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(4))
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .and_then(|last| last.files.name().cloned()),
        Some(second)
    );
    assert!(
        !final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_confirmed_for_unknown_name_is_ignored() {
    let name = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(name))
        .snapshot_confirmed(FilesystemSnapshotName::periodic(), false)
        .snapshot()
        .snapshot_confirmed(FilesystemSnapshotName::periodic(), false)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(4))
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .and_then(|last| last.files.name().cloned()),
        None
    );
    assert!(
        !final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_new_snapshot_keeps_a_confirmed_candidate_as_the_previous_usable_snapshot() {
    let first = FilesystemSnapshotName::periodic();
    let second = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(first.clone()))
        .snapshot_confirmed(first.clone(), true)
        .snapshot_with_filesystem(Some(second))
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status.previous_usable_automatic_snapshot,
        Some(UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(2),
            component_revision: ComponentRevision::new(1).unwrap(),
            filesystem_snapshot: Some(first),
            bootstrap: None,
        })
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_new_snapshot_keeps_a_candidate_without_a_name_as_the_previous_usable_snapshot() {
    let test_case = TestCase::builder(1)
        .snapshot()
        .snapshot_with_filesystem(Some(FilesystemSnapshotName::periodic()))
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status.previous_usable_automatic_snapshot,
        Some(UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(2),
            component_revision: ComponentRevision::new(1).unwrap(),
            filesystem_snapshot: None,
            bootstrap: None,
        })
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_new_snapshot_after_an_unconfirmed_candidate_keeps_the_older_usable_snapshot() {
    let first = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(first.clone()))
        .snapshot_confirmed(first.clone(), true)
        .snapshot_with_filesystem(Some(FilesystemSnapshotName::periodic()))
        .snapshot_with_filesystem(Some(FilesystemSnapshotName::periodic()))
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .previous_usable_automatic_snapshot
            .as_ref()
            .map(|snapshot| (snapshot.index, snapshot.filesystem_snapshot.clone())),
        Some((OplogIndex::from_u64(2), Some(first)))
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(5))
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_record_that_reuses_a_confirmed_name_is_confirmed_and_moves_the_record_before_it_to_the_fallback()
 {
    let older = FilesystemSnapshotName::periodic();
    let name = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(older.clone()))
        .snapshot_confirmed(older, true)
        .snapshot_with_filesystem(Some(name.clone()))
        .snapshot_confirmed(name.clone(), true)
        .snapshot_with_filesystem(Some(name.clone()))
        .snapshot_confirmed(name.clone(), true)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(6))
    );
    assert!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    assert_eq!(
        final_status
            .previous_usable_automatic_snapshot
            .as_ref()
            .map(|snapshot| (snapshot.index, snapshot.filesystem_snapshot.clone())),
        Some((OplogIndex::from_u64(4), Some(name)))
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_record_that_reuses_the_name_of_the_candidate_keeps_that_candidate_as_the_fallback() {
    let name = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(name.clone()))
        .snapshot_confirmed(name.clone(), true)
        .snapshot_with_filesystem(Some(name.clone()))
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status.previous_usable_automatic_snapshot,
        Some(UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(2),
            component_revision: ComponentRevision::new(1).unwrap(),
            filesystem_snapshot: Some(name),
            bootstrap: None,
        })
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_successful_update_clears_the_previous_usable_snapshot() {
    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };

    let test_case = TestCase::builder(1)
        .snapshot()
        .snapshot()
        .pending_update(&update, |_| {})
        .successful_update(update, 2000, &HashSet::new())
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(final_status.previous_usable_automatic_snapshot, None);
    run_test_case(test_case).await;
}

#[test]
async fn a_failed_update_keeps_the_previous_usable_snapshot() {
    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };

    let test_case = TestCase::builder(1)
        .snapshot()
        .snapshot()
        .pending_update(&update, |_| {})
        .failed_update(update)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .previous_usable_automatic_snapshot
            .as_ref()
            .map(|snapshot| snapshot.index),
        Some(OplogIndex::from_u64(2))
    );
    run_test_case(test_case).await;
}

#[test]
async fn a_revert_of_the_newer_records_restores_the_previous_usable_snapshot() {
    let first = FilesystemSnapshotName::periodic();
    let second = FilesystemSnapshotName::periodic();

    let test_case = TestCase::builder(1)
        .snapshot_with_filesystem(Some(first.clone()))
        .snapshot_confirmed(first.clone(), true)
        .grow_memory(10)
        .snapshot_with_filesystem(Some(second.clone()))
        .snapshot_confirmed(second, true)
        .snapshot_with_filesystem(Some(FilesystemSnapshotName::periodic()))
        .revert(OplogIndex::from_u64(3))
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        Some(OplogIndex::from_u64(2))
    );
    assert!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .is_some_and(|last| matches!(last.files, SnapshotFiles::Confirmed(_)))
    );
    assert_eq!(final_status.previous_usable_automatic_snapshot, None);
    run_test_case(test_case).await;
}

#[test]
async fn successful_auto_update_invalidates_automatic_snapshot() {
    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };

    let test_case = TestCase::builder(1)
        .snapshot()
        .pending_update(&update, |_| {})
        .successful_update(update, 2000, &HashSet::new())
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.index),
        None
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.timestamp),
        None
    );
    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.component_revision),
        None
    );
    run_test_case(test_case).await;
}

#[test]
async fn failed_auto_update_keeps_automatic_snapshot() {
    let update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };

    let test_case = TestCase::builder(1)
        .snapshot()
        .pending_update(&update, |_| {})
        .failed_update(update)
        .build();
    let final_status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(
        final_status
            .last_automatic_snapshot
            .as_ref()
            .map(|last| last.component_revision),
        Some(ComponentRevision::new(1).unwrap())
    );
    run_test_case(test_case).await;
}

fn snapshot_assisted_pending_details(
    pending: &PendingUpdateRef,
) -> (ComponentRevision, OplogIndex, UsableAutomaticSnapshot) {
    match &pending.kind {
        PendingUpdateKind::SnapshotAssistedAutomatic(selection) => (
            selection.snapshot.component_revision,
            selection.source_revision_start_index,
            selection.snapshot.clone(),
        ),
        _ => panic!("expected snapshot-assisted automatic pending update"),
    }
}

fn automatic_update(target_revision: u64) -> UpdateDescription {
    UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(target_revision).unwrap(),
    }
}

fn assisted_update(
    target_revision: u64,
    source_component_revision: u64,
    source_revision_start_index: u64,
    snapshot_index: u64,
) -> UpdateDescription {
    UpdateDescription::SnapshotAssistedAutomatic {
        target_revision: ComponentRevision::new(target_revision).unwrap(),
        source_component_revision: ComponentRevision::new(source_component_revision).unwrap(),
        source_revision_start_index: OplogIndex::from_u64(source_revision_start_index),
        snapshot_index: OplogIndex::from_u64(snapshot_index),
        snapshot_revision: ComponentRevision::new(source_component_revision).unwrap(),
        filesystem_snapshot: None,
        snapshot_bootstrap: None,
    }
}

#[test]
async fn automatic_strategy_refines_admission_in_place_and_freezes_selection() {
    let admission = automatic_update(2);
    let selected = assisted_update(2, 1, 1, 3);
    let test_case = TestCase::builder(1)
        .pending_update(&admission, |_| {})
        // A snapshot committed after admission is eligible when the queue head is activated.
        .snapshot()
        .pending_update(&selected, |_| {})
        // Once persisted, later snapshots cannot change the selected strategy.
        .snapshot()
        .build();
    let status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(status.pending_updates.len(), 1);
    let pending = &status.pending_updates[0];
    assert_eq!(pending.admission_index, OplogIndex::from_u64(2));
    assert_eq!(pending.oplog_index, OplogIndex::from_u64(4));
    assert_eq!(
        snapshot_assisted_pending_details(pending),
        (
            ComponentRevision::new(1).unwrap(),
            OplogIndex::INITIAL,
            UsableAutomaticSnapshot {
                index: OplogIndex::from_u64(3),
                component_revision: ComponentRevision::new(1).unwrap(),
                filesystem_snapshot: None,
                bootstrap: None,
            },
        )
    );
    run_test_case(test_case).await;
}

#[test]
async fn automatic_full_replay_strategy_refines_admission_in_place() {
    let update = automatic_update(2);
    let test_case = TestCase::builder(1)
        .pending_update(&update, |_| {})
        .pending_update(&update, |_| {})
        .build();
    let pending = &test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .pending_updates[0];

    assert_eq!(pending.kind, PendingUpdateKind::Automatic);
    assert_eq!(pending.admission_index, OplogIndex::from_u64(2));
    assert_eq!(pending.oplog_index, OplogIndex::from_u64(3));
    run_test_case(test_case).await;
}

#[test]
async fn different_target_automatic_admissions_remain_distinct() {
    let first = automatic_update(2);
    let second = automatic_update(3);
    let test_case = TestCase::builder(1)
        .pending_update(&first, |_| {})
        .pending_update(&second, |_| {})
        .build();
    let pending = &test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .pending_updates;

    assert_eq!(pending.len(), 2);
    assert_eq!(
        pending[0].target_revision,
        ComponentRevision::new(2).unwrap()
    );
    assert_eq!(
        pending[1].target_revision,
        ComponentRevision::new(3).unwrap()
    );
    assert_eq!(pending[0].admission_index, OplogIndex::from_u64(2));
    assert_eq!(pending[1].admission_index, OplogIndex::from_u64(3));
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_assisted_selection_survives_outcome_revert_and_checkpoint_fold() {
    let admission = automatic_update(2);
    let selected = assisted_update(2, 1, 1, 2);
    let test_case = TestCase::builder(1)
        .snapshot()
        .pending_update(&admission, |_| {})
        .pending_update(&selected, |_| {})
        .failed_update(selected)
        .revert(OplogIndex::from_u64(4))
        .build();
    let expected = test_case.entries.last().unwrap().expected_status.clone();
    let expected_selection = Some(UsableAutomaticSnapshot {
        index: OplogIndex::from_u64(2),
        component_revision: ComponentRevision::new(1).unwrap(),
        filesystem_snapshot: None,
        bootstrap: None,
    });
    assert_eq!(
        Some(snapshot_assisted_pending_details(&expected.pending_updates[0]).2),
        expected_selection,
    );

    let checkpoint = test_case.entries[2].expected_status.clone();
    test_case.read_starts.lock().unwrap().clear();
    let checkpoint_fold = calculate_last_known_status_with_checkpoint_reader(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        || async { Some(checkpoint) },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(checkpoint_fold, expected);
    let read_starts = test_case.read_starts.lock().unwrap().clone();
    assert!(read_starts.contains(&OplogIndex::from_u64(4).as_u64()));
    assert!(!read_starts.contains(&OplogIndex::INITIAL.as_u64()));
    run_test_case(test_case).await;
}

#[test]
async fn reverting_strategy_selection_restores_unselected_admission() {
    let admission = automatic_update(2);
    let selected = assisted_update(2, 1, 1, 2);
    let test_case = TestCase::builder(1)
        .snapshot()
        .pending_update(&admission, |_| {})
        .pending_update(&selected, |_| {})
        .revert(OplogIndex::from_u64(3))
        .build();
    let pending = &test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .pending_updates[0];

    assert_eq!(pending.kind, PendingUpdateKind::Automatic);
    assert_eq!(pending.admission_index, OplogIndex::from_u64(3));
    assert_eq!(pending.oplog_index, pending.admission_index);
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_assisted_selection_survives_successful_outcome_revert() {
    let source_revision = ComponentRevision::new(1).unwrap();
    let admission = automatic_update(2);
    let selected = assisted_update(2, 1, 1, 2);
    let test_case = TestCase::builder(source_revision.get())
        .snapshot()
        .pending_update(&admission, |_| {})
        .pending_update(&selected, |_| {})
        .successful_snapshot_assisted_update(selected, OplogIndex::from_u64(2))
        .revert(OplogIndex::from_u64(4))
        .build();
    let status = &test_case.entries.last().unwrap().expected_status;
    let (selected_source, source_revision_start_index, selection) =
        snapshot_assisted_pending_details(&status.pending_updates[0]);

    assert_eq!(status.component_revision, source_revision);
    assert_eq!(status.component_revision_start_index, OplogIndex::INITIAL);
    assert_eq!(status.authoritative_snapshot, None);
    assert!(
        !status
            .skipped_regions
            .is_in_deleted_region(OplogIndex::from_u64(2))
    );
    assert!(
        !status
            .skipped_regions
            .is_in_deleted_region(OplogIndex::from_u64(3))
    );
    assert!(
        !status
            .skipped_regions
            .is_in_deleted_region(OplogIndex::from_u64(4))
    );
    assert!(
        status
            .skipped_regions
            .is_in_deleted_region(OplogIndex::from_u64(5))
    );
    assert_eq!(selected_source, source_revision);
    assert_eq!(source_revision_start_index, OplogIndex::INITIAL);
    assert_eq!(
        selection,
        UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(2),
            component_revision: source_revision,
            filesystem_snapshot: None,
            bootstrap: None,
        }
    );
    run_test_case(test_case).await;
}

#[test]
async fn assisted_strategy_preserves_post_aba_source_start_index() {
    let source_revision = ComponentRevision::new(1).unwrap();
    let away = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };
    let back = UpdateDescription::Automatic {
        target_revision: source_revision,
    };
    let admission = automatic_update(3);
    let test_case = TestCase::builder(source_revision.get())
        .snapshot()
        .pending_update(&away, |_| {})
        .successful_update(away, 2000, &HashSet::new())
        .pending_update(&back, |_| {})
        .successful_update(back, 1000, &HashSet::new())
        .snapshot()
        .pending_update(&admission, |_| {})
        .pending_update(&assisted_update(3, 1, 6, 7), |_| {})
        .build();
    let pending = &test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .pending_updates[0];
    assert_eq!(
        snapshot_assisted_pending_details(pending).1,
        OplogIndex::from_u64(6)
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_assisted_selection_freezes_source_revision_start_index() {
    let first_update = UpdateDescription::Automatic {
        target_revision: ComponentRevision::new(2).unwrap(),
    };
    let admission = automatic_update(3);
    let test_case = TestCase::builder(1)
        .pending_update(&first_update, |_| {})
        .successful_update(first_update, 2000, &HashSet::new())
        .snapshot()
        .pending_update(&admission, |_| {})
        .pending_update(&assisted_update(3, 2, 3, 4), |_| {})
        .build();
    let pending = test_case
        .entries
        .last()
        .unwrap()
        .expected_status
        .pending_updates[0]
        .clone();
    let (source_component_revision, source_revision_start_index, selection) =
        snapshot_assisted_pending_details(&pending);

    assert_eq!(
        source_component_revision,
        ComponentRevision::new(2).unwrap()
    );
    assert_eq!(source_revision_start_index, OplogIndex::from_u64(3));
    assert_eq!(
        selection,
        UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(4),
            component_revision: ComponentRevision::new(2).unwrap(),
            filesystem_snapshot: None,
            bootstrap: None,
        }
    );
    run_test_case(test_case).await;
}

#[test]
async fn successful_snapshot_assisted_update_promotes_only_selected_snapshot_prefix() {
    let source_revision = ComponentRevision::new(1).unwrap();
    let target_revision = ComponentRevision::new(2).unwrap();
    let admission = automatic_update(2);
    let update = assisted_update(2, 1, 1, 3);
    let before_snapshot = AgentResourceId(11);
    let after_snapshot = AgentResourceId(12);
    let snapshot_index = OplogIndex::from_u64(3);
    let mut test_case = TestCase::builder(source_revision.get())
        .create_resource(before_snapshot)
        .snapshot()
        .create_resource(after_snapshot)
        .pending_update(&admission, |_| {})
        .pending_update(&update, |_| {})
        .successful_snapshot_assisted_update(update, snapshot_index)
        .build();
    test_case
        .entries
        .last_mut()
        .unwrap()
        .expected_status
        .owned_resources
        .remove(&before_snapshot);
    let status = &test_case.entries.last().unwrap().expected_status;

    assert_eq!(status.component_revision, target_revision);
    assert_eq!(status.component_revision_for_replay, source_revision);
    assert_eq!(
        status.authoritative_snapshot,
        Some(AuthoritativeSnapshot {
            index: snapshot_index,
            kind: AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
                filesystem_snapshot: None,
            },
            bootstrap: None,
        })
    );
    assert!(status.skipped_regions.is_in_deleted_region(snapshot_index));
    for index in 4..=7 {
        assert!(
            !status
                .skipped_regions
                .is_in_deleted_region(OplogIndex::from_u64(index))
        );
    }
    assert_eq!(status.last_automatic_snapshot, None);
    assert!(!status.owned_resources.contains_key(&before_snapshot));
    assert!(status.owned_resources.contains_key(&after_snapshot));
    run_test_case(test_case).await;
}

#[test]
async fn failed_snapshot_assisted_update_does_not_promote_snapshot() {
    let source_revision = ComponentRevision::new(1).unwrap();
    let admission = automatic_update(2);
    let update = assisted_update(2, 1, 1, 2);
    let test_case = TestCase::builder(source_revision.get())
        .snapshot()
        .pending_update(&admission, |_| {})
        .pending_update(&update, |_| {})
        .failed_snapshot_assisted_update(update)
        .build();
    let status = &test_case.entries.last().unwrap().expected_status;
    let failed = status.failed_updates.last().unwrap();

    assert_eq!(status.component_revision, source_revision);
    assert_eq!(status.component_revision_for_replay, source_revision);
    assert_eq!(status.authoritative_snapshot, None);
    assert!(
        !status
            .skipped_regions
            .is_in_deleted_region(OplogIndex::from_u64(2))
    );
    assert_eq!(
        status
            .last_automatic_snapshot
            .as_ref()
            .map(|snapshot| snapshot.index),
        Some(OplogIndex::from_u64(2))
    );
    assert_eq!(
        failed.pending_update.as_ref().unwrap().oplog_index,
        OplogIndex::from_u64(4)
    );
    run_test_case(test_case).await;
}

#[test]
async fn snapshot_tracking_with_revert() {
    let k1 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .agent_invocation_started("a", vec![], k1)
        .grow_memory(10)
        .snapshot()
        .grow_memory(100)
        .snapshot()
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        )
        .revert(OplogIndex::from_u64(3))
        .build();

    run_test_case(test_case).await;
}

#[test]
async fn non_existing_oplog() {
    let environment_id = EnvironmentId::new();
    let owned_agent_id = OwnedAgentId::new(environment_id, &AgentId::from_parts(7, 9));
    let test_case = TestCase {
        owned_agent_id: owned_agent_id.clone(),
        entries: vec![],
        read_starts: Arc::new(std::sync::Mutex::new(Vec::new())),
        raw_payloads: Arc::new(std::sync::Mutex::new(Vec::new())),
        payload_unavailable: false,
        unreadable_from: None,
        unavailable_from: None,
        ends_at: None,
    };

    let result = calculate_last_known_status(&test_case, &owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
    assert2::assert!(let None = result);
}

/// Builds an oplog where a clean idle boundary (idx 3) precedes an invocation that a later revert
/// drops with the region [4, 6]. Returns the test case plus the clean-checkpoint baseline (idx 3),
/// a stale live baseline inside the deleted region (idx 6), and the expected final status.
fn revert_repair_fixture(
    agent_mode: AgentMode,
) -> (
    TestCase,
    AgentStatusRecord,
    AgentStatusRecord,
    AgentStatusRecord,
) {
    let k1 = InvocationId(Uuid::new_v4());
    let k2 = InvocationId(Uuid::new_v4());

    let test_case = TestCase::builder(0)
        .agent_mode(agent_mode)
        .agent_invocation_started("a", vec![], k1) // idx 2
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            k1,
            ComponentRevision::INITIAL,
        ) // idx 3 (clean idle boundary)
        .agent_invocation_started("b", vec![], k2) // idx 4
        .grow_memory(10) // idx 5
        .grow_memory(100) // idx 6
        .revert(OplogIndex::from_u64(3)) // idx 7, drops [4, 6]
        .grow_memory(7) // idx 8
        .build();

    let final_expected = test_case.entries.last().unwrap().expected_status.clone();
    let checkpoint = test_case.entries[2].expected_status.clone(); // idx 3, before the deleted region
    let stale_live = test_case.entries[5].expected_status.clone(); // idx 6, inside the deleted region

    (test_case, checkpoint, stale_live, final_expected)
}

#[test]
#[test_r::timeout("30s")]
async fn committed_mixed_receipt_preserves_cached_external_session_without_blob_reads() {
    let mut test_case = TestCase::builder(0).build();
    test_case.payload_unavailable = true;
    let service = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        100,
        1024,
        0,
        RetryConfig::default(),
    )
    .await;
    let owned = &test_case.owned_agent_id;
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned.agent_id).await,
            owned,
            AgentMode::Durable,
            test_case.entries[0].oplog_entry.clone(),
            make_agent_metadata(owned.agent_id, AccountId::new(), owned.environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let key = StreamInvocationId {
        callee_environment_id: owned.environment_id,
        callee: owned.agent_id(),
        callee_fingerprint: AgentFingerprint::new(),
        idempotency_key: InvocationId::new(),
    };
    let prepared =
        StreamSessionRecord::Prepared(crate::services::worker_fork::lineage::tests::prepared(&key));
    let payload = oplog.upload_payload(&prepared).await.unwrap();
    assert!(matches!(
        payload,
        OplogPayload::SerializedInline {
            cached: Some(_),
            ..
        }
    ));
    let prepared_index = oplog
        .add(OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: payload,
            summary: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    // The second buffered entry forces auto-commit, and zero retained batches erases its cache.
    oplog.add(OplogEntry::suspend()).await.unwrap();
    let intent = StreamConsumerCancelIntentRecord {
        format_version: 1,
        session_key: StreamRegistrationInvocation::Remote(key.clone()),
        consumer_invocation: key.idempotency_key,
        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(29))),
        epoch: 11,
        cancellation: StreamCancellationRequest {
            direction: SessionStreamRole::Output,
            side: StreamEndpointSide::Consumer,
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Interrupted("cancelled".repeat(256))),
        },
    };
    let payload = oplog
        .upload_payload(&StreamSessionRecord::ConsumerCancelIntent(intent.clone()))
        .await
        .unwrap();
    assert!(matches!(
        payload,
        OplogPayload::External {
            cached: Some(_),
            ..
        }
    ));
    let horizon = oplog
        .add(OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: payload,
            summary: None,
            tool_contract: None,
        })
        .await
        .unwrap();
    let receipt = oplog.commit(CommitLevel::Always).await.unwrap();
    assert!(matches!(
        receipt.get(&prepared_index),
        Some(OplogEntry::StreamSession {
            record: OplogPayload::SerializedInline { cached: None, .. },
            ..
        })
    ));
    assert!(matches!(
        receipt.get(&horizon),
        Some(OplogEntry::StreamSession {
            record: OplogPayload::External {
                cached: Some(_),
                ..
            },
            ..
        })
    ));

    let baseline = test_case.entries[0].expected_status.clone();
    assert_eq!(
        receipt.keys().copied().collect::<Vec<_>>(),
        (baseline.oplog_idx.next().as_u64()..=horizon.as_u64())
            .map(OplogIndex::from_u64)
            .collect::<Vec<_>>()
    );
    let (folded, receipt_gap, projected_through) = fold_committed_status(
        &test_case,
        owned,
        oplog.as_ref(),
        AgentMode::Durable,
        CommitLevel::Always,
        horizon,
        baseline,
        receipt,
    )
    .await;
    let folded = folded.unwrap().unwrap();
    assert!(
        !receipt_gap,
        "a complete receipt is not missing any entries"
    );
    assert_eq!(projected_through, horizon);
    assert_eq!(folded.oplog_idx, horizon);
    assert_eq!(
        folded.pending_durable_stream_cancellations,
        HashMap::from([((intent.source.clone(), intent.epoch), vec![intent])])
    );
    assert_eq!(
        folded
            .durable_stream_sessions
            .get(&key.idempotency_key)
            .unwrap()
            .prepared,
        Some(prepared_index)
    );
    assert!(test_case.read_starts.lock().unwrap().is_empty());
    oplog.retire();
    oplog.closed().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn committed_stream_session_records_match_stored_reconstruction_without_payload_reads() {
    let mut test_case = TestCase::builder(0)
        .agent_mode(AgentMode::Ephemeral)
        .build();
    // Cached external records must work even when the payload backend cannot answer.
    test_case.payload_unavailable = true;
    let fixture = gated_ephemeral_fixture(100).await;
    let key = StreamInvocationId {
        callee_environment_id: test_case.owned_agent_id.environment_id,
        callee: test_case.owned_agent_id.agent_id(),
        callee_fingerprint: AgentFingerprint::new(),
        idempotency_key: InvocationId(Uuid::new_v4()),
    };
    let prepared = crate::services::worker_fork::lineage::tests::prepared(&key);
    let attached = StreamSessionRecord::Attached(StreamSessionAttachedRecord {
        format_version: 1,
        session_key: key.idempotency_key,
        attachment_id: prepared.attempt.attachment_id,
        attempt_id: prepared.attempt.attempt_id,
        epoch: 7,
        pending_invocation_oplog_index: OplogIndex::from_u64(2),
        acceptance: prepared.acceptance(),
    });
    let intent = StreamConsumerCancelIntentRecord {
        format_version: 1,
        session_key: StreamRegistrationInvocation::Remote(key.clone()),
        consumer_invocation: key.idempotency_key,
        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(29))),
        epoch: 11,
        cancellation: StreamCancellationRequest {
            direction: SessionStreamRole::Output,
            side: StreamEndpointSide::Consumer,
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Interrupted("cancelled".repeat(256))),
        },
    };
    let remaining = StreamConsumerCancelIntentRecord {
        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(31))),
        epoch: 12,
        ..intent.clone()
    };
    fixture
        .oplog
        .add(test_case.entries[0].oplog_entry.clone())
        .await
        .unwrap();
    fixture
        .oplog
        .add(pending_invocation_entry(&key.idempotency_key).rounded())
        .await
        .unwrap();

    let records = [
        (attached, false, HashMap::new()),
        (
            StreamSessionRecord::ConsumerCancelIntent(intent.clone()),
            true,
            HashMap::from([((intent.source.clone(), intent.epoch), vec![intent.clone()])]),
        ),
        (
            StreamSessionRecord::ConsumerCancelIntent(remaining.clone()),
            true,
            HashMap::from([
                ((intent.source.clone(), intent.epoch), vec![intent.clone()]),
                (
                    (remaining.source.clone(), remaining.epoch),
                    vec![remaining.clone()],
                ),
            ]),
        ),
        (
            StreamSessionRecord::ConsumerCancelApplied(StreamConsumerCancelAppliedRecord {
                format_version: 1,
                intent: intent.clone(),
            }),
            true,
            HashMap::from([(
                (remaining.source.clone(), remaining.epoch),
                vec![remaining.clone()],
            )]),
        ),
    ];
    let mut baseline = AgentStatusRecord::default();
    let mut stored_entries = BTreeMap::new();
    for (record, external, expected) in records {
        // Exercise the real upload/append boundary, not an Inline-only receipt fixture.
        let payload = fixture.oplog.upload_payload(&record).await.unwrap();
        if external {
            assert!(matches!(
                payload,
                OplogPayload::External {
                    cached: Some(_),
                    ..
                }
            ));
        } else {
            assert!(matches!(
                payload,
                OplogPayload::SerializedInline {
                    cached: Some(_),
                    ..
                }
            ));
        }
        if let OplogPayload::External { payload_id, .. } = &payload {
            test_case.raw_payloads.lock().unwrap().push((
                payload_id.clone(),
                golem_common::serialization::serialize(&record).unwrap(),
            ));
        }
        fixture
            .oplog
            .add(OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                record: payload,
                summary: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        let receipt = fixture.oplog.commit(CommitLevel::Deferred).await.unwrap();
        stored_entries.extend(receipt.clone());
        let horizon = *receipt.last_key_value().unwrap().0;
        test_case.payload_unavailable = true;
        test_case.read_starts.lock().unwrap().clear();
        let (committed, repair, _) = fold_committed_status(
            &test_case,
            &test_case.owned_agent_id,
            fixture.oplog.as_ref(),
            AgentMode::Ephemeral,
            CommitLevel::Deferred,
            horizon,
            baseline,
            receipt,
        )
        .await;
        baseline = committed.unwrap().unwrap();
        assert!(!repair);
        assert!(test_case.read_starts.lock().unwrap().is_empty());
        assert_eq!(
            baseline
                .durable_stream_sessions
                .get(&key.idempotency_key)
                .unwrap()
                .validated_initial_pending_invocation,
            Some(OplogIndex::from_u64(2))
        );
        assert_eq!(baseline.pending_durable_stream_cancellations, expected);

        // Serialization removes decoded caches, as in a read from persisted oplog storage.
        test_case.entries = stored_entries
            .values()
            .map(|entry| TestEntry {
                oplog_entry: golem_common::serialization::decode(
                    &golem_common::serialization::serialize(entry).unwrap(),
                )
                .unwrap(),
                expected_status: AgentStatusRecord::default(),
            })
            .collect();
        test_case.payload_unavailable = false;
        let reader = StatusOplogReader::new(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Ephemeral,
            None,
            horizon,
        );
        let stored = try_fold_status_from_reader(&test_case, &reader, AgentStatusRecord::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(baseline, stored);

        let reread_receipt = test_case
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                (
                    OplogIndex::from_u64(index as u64 + 1),
                    entry.oplog_entry.clone(),
                )
            })
            .collect();
        let (repaired, receipt_gap, _) = fold_committed_status(
            &test_case,
            &test_case.owned_agent_id,
            fixture.oplog.as_ref(),
            AgentMode::Ephemeral,
            CommitLevel::Deferred,
            horizon,
            AgentStatusRecord::default(),
            reread_receipt,
        )
        .await;
        assert!(
            !receipt_gap,
            "reconstructing decoded records does not imply a receipt gap"
        );
        assert_eq!(repaired.unwrap().unwrap(), baseline);
        fixture.archive.release(1);
    }
    fixture.oplog.retire();
    fixture.oplog.closed().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn committed_fold_does_not_reconstruct_for_a_reverted_uncached_session() {
    let mut test_case = TestCase::builder(0)
        .agent_mode(AgentMode::Ephemeral)
        .build();
    test_case.payload_unavailable = true;
    let fixture = gated_ephemeral_fixture(100).await;
    let baseline = test_case.entries[0].expected_status.clone();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(2),
            OplogEntry::StreamSession {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                record: OplogPayload::External {
                    payload_id: PayloadId::new(),
                    md5_hash: vec![0; 16],
                    cached: None,
                },
                summary: None,
                tool_contract: None,
            },
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(2),
                    end: OplogIndex::from_u64(2),
                },
                ComponentRevision::INITIAL,
                Box::new(Caller::anonymous()),
            ),
        ),
    ]);
    let (folded, repair, _) = fold_committed_status(
        &test_case,
        &test_case.owned_agent_id,
        fixture.oplog.as_ref(),
        AgentMode::Ephemeral,
        CommitLevel::Deferred,
        OplogIndex::from_u64(3),
        baseline,
        entries,
    )
    .await;
    let folded = folded.unwrap().unwrap();
    assert!(!repair);
    assert_eq!(folded.oplog_idx, OplogIndex::from_u64(3));
    assert!(folded.pending_durable_stream_cancellations.is_empty());
    assert!(folded.durable_stream_sessions.iter().next().is_none());
    assert!(test_case.read_starts.lock().unwrap().is_empty());
    fixture.oplog.retire();
    fixture.oplog.closed().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn committed_acceptance_retains_attachment_authority_before_and_after_preparation() {
    use crate::services::oplog::{CommitLevel, gated_ephemeral_fixture};

    for representation in 0..3 {
        for split_pending in [false, true] {
            let test_case = TestCase::builder(0)
                .agent_mode(AgentMode::Ephemeral)
                .build();
            let fixture = gated_ephemeral_fixture(100).await;
            let key = StreamInvocationId {
                callee_environment_id: test_case.owned_agent_id.environment_id,
                callee: test_case.owned_agent_id.agent_id(),
                callee_fingerprint: AgentFingerprint::new(),
                idempotency_key: InvocationId(Uuid::new_v4()),
            };
            let prepared = crate::services::worker_fork::lineage::tests::prepared(&key);
            let attached = StreamSessionRecord::Attached(StreamSessionAttachedRecord {
                format_version: 1,
                session_key: key.idempotency_key,
                attachment_id: prepared.attempt.attachment_id,
                attempt_id: prepared.attempt.attempt_id,
                epoch: 7,
                pending_invocation_oplog_index: OplogIndex::from_u64(2),
                acceptance: prepared.acceptance(),
            });
            fixture
                .oplog
                .add(test_case.entries[0].oplog_entry.clone())
                .await
                .unwrap();
            fixture
                .oplog
                .add(pending_invocation_entry(&key.idempotency_key))
                .await
                .unwrap();
            let mut baseline = AgentStatusRecord::default();
            for record in [
                None,
                Some(attached),
                Some(StreamSessionRecord::Prepared(prepared.clone())),
            ] {
                if record.is_none() && !split_pending {
                    continue;
                }
                if let Some(record) = record {
                    fixture
                        .oplog
                        .add(OplogEntry::StreamSession {
                            timestamp: Timestamp::now_utc(),
                            entity_parent_start_index: None,
                            record: stream_session_payloads(record).swap_remove(representation),
                            summary: None,
                            tool_contract: None,
                        })
                        .await
                        .unwrap();
                }
                let receipt = fixture.oplog.commit(CommitLevel::Deferred).await.unwrap();
                let horizon = *receipt.last_key_value().unwrap().0;
                let (folded, gap, _) = fold_committed_status(
                    &test_case,
                    &test_case.owned_agent_id,
                    fixture.oplog.as_ref(),
                    AgentMode::Ephemeral,
                    CommitLevel::Deferred,
                    horizon,
                    baseline,
                    receipt,
                )
                .await;
                baseline = folded.unwrap().unwrap();
                assert!(!gap);
                if horizon.as_u64() >= 3 {
                    let status = baseline
                        .durable_stream_sessions
                        .get(&key.idempotency_key)
                        .unwrap();
                    assert_eq!(status.attachment_epoch, Some(7));
                    assert_eq!(
                        status.attachment_attempt_id,
                        Some(prepared.attempt.attempt_id)
                    );
                    assert_eq!(status.attachment_attached, Some(true));
                    assert_eq!(
                        status.validated_initial_pending_invocation,
                        Some(OplogIndex::from_u64(2))
                    );
                    assert_eq!(status.prepared.is_some(), horizon.as_u64() >= 4);
                    assert_eq!(status.lifecycle_error, None);
                }
            }
            let reader = StatusOplogReader::new(
                &test_case,
                &test_case.owned_agent_id,
                AgentMode::Ephemeral,
                Some(fixture.oplog.as_ref()),
                baseline.oplog_idx,
            );
            let rebuilt = super::reconstruction::fold_status_with_precomputed_regions(
                &test_case,
                &reader,
                AgentStatusRecord::default(),
                1,
            )
            .await
            .unwrap()
            .unwrap();
            let session = rebuilt
                .durable_stream_sessions
                .get(&key.idempotency_key)
                .unwrap();
            assert_eq!(
                session.validated_initial_pending_invocation,
                Some(OplogIndex::from_u64(2))
            );
            assert_eq!(
                session.initial_request.as_ref().unwrap().invocation_id,
                key.idempotency_key
            );
            assert_eq!(session.attachment_epoch, Some(7));
            fixture.archive.release(3);
            fixture.oplog.retire();
            fixture.oplog.closed().await.unwrap();
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn bounded_reconstruction_reads_handoff_without_flushing_newer_buffer() {
    use crate::services::oplog::{CommitLevel, OplogArchive, gated_ephemeral_fixture};

    let (test_case, checkpoint, stale_live, expected) = revert_repair_fixture(AgentMode::Ephemeral);
    let fixture = gated_ephemeral_fixture(100).await;
    for entry in &test_case.entries {
        fixture.oplog.add(entry.oplog_entry.clone()).await.unwrap();
    }
    let receipt = fixture.oplog.commit(CommitLevel::Deferred).await.unwrap();
    let horizon = *receipt.last_key_value().unwrap().0;
    fixture.archive.wait_for_appends(1).await;
    let sentinel = fixture
        .oplog
        .add(OplogEntry::grow_memory(9876))
        .await
        .unwrap();

    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Ephemeral,
        Some(fixture.oplog.as_ref()),
        horizon,
    );
    // Exercise both checkpoint fallback and full reconstruction with the writer blocked.
    for candidate in [Some(checkpoint), None] {
        let result =
            calculate_status_with_reader(&test_case, &reader, Some(stale_live.clone()), || async {
                candidate
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, expected);
        assert_eq!(result.oplog_idx, horizon);
    }
    assert!(test_case.read_starts.lock().unwrap().is_empty());
    assert_eq!(fixture.archive.length().await.unwrap(), 0);
    // The actor's fold must not mistake a DurableOnly precommit tip for acknowledged coverage.
    let sampled = fixture.oplog.current_oplog_index().await;
    let receipt = fixture
        .oplog
        .commit(CommitLevel::DurableOnly)
        .await
        .unwrap();
    let (result, gap, projected_through) = fold_committed_status(
        &test_case,
        &test_case.owned_agent_id,
        fixture.oplog.as_ref(),
        AgentMode::Ephemeral,
        CommitLevel::DurableOnly,
        sampled,
        expected.clone(),
        receipt,
    )
    .await;
    assert_eq!(projected_through, horizon);
    assert_eq!(result.unwrap(), Some(expected));
    assert!(!gap);
    fixture.archive.release(2);
    let remaining = fixture.oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        remaining.keys().copied().collect::<Vec<_>>(),
        vec![sentinel]
    );
    fixture.oplog.retire();
    fixture.oplog.closed().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn bounded_fold_covers_receipt_gap_and_unpersisted_tail() {
    use crate::services::oplog::{CommitLevel, OplogArchive, gated_ephemeral_fixture};

    let mut builder = TestCase::builder(0).agent_mode(AgentMode::Ephemeral);
    for delta in 1..80 {
        builder = builder.grow_memory(delta);
    }
    let test_case = builder.build();
    let fixture = gated_ephemeral_fixture(1).await;
    // Forty threshold batches overflow the receipt cache. The last two remain unpersisted.
    fixture.archive.release(38);
    for entry in &test_case.entries {
        fixture.oplog.add(entry.oplog_entry.clone()).await.unwrap();
    }
    let receipt = fixture.oplog.commit(CommitLevel::Deferred).await.unwrap();
    assert!(!receipt.contains_key(&OplogIndex::from_u64(3)));
    let horizon = *receipt.last_key_value().unwrap().0;
    assert_eq!(horizon, OplogIndex::from_u64(80));
    fixture.archive.wait_for_appends(39).await;
    let sentinel = fixture
        .oplog
        .add(OplogEntry::grow_memory(9876))
        .await
        .unwrap();
    // The receipt proves coverage beyond the sampled tip; an empty consumed receipt uses
    // the precommit sample instead. Both paths must stop before the buffered sentinel.
    for (sampled, receipt) in [
        (OplogIndex::from_u64(78), receipt),
        (horizon, BTreeMap::new()),
    ] {
        let (result, gap, projected_through) = fold_committed_status(
            &test_case,
            &test_case.owned_agent_id,
            fixture.oplog.as_ref(),
            AgentMode::Ephemeral,
            CommitLevel::Deferred,
            sampled,
            test_case.entries[0].expected_status.clone(),
            receipt,
        )
        .await;
        assert_eq!(projected_through, horizon);
        let result = result.unwrap().unwrap();
        assert!(gap);
        assert_eq!(result, test_case.entries[79].expected_status);
        assert_eq!(result.total_linear_memory_size, 200 + (79 * 80 / 2));
    }
    assert_eq!(fixture.archive.length().await.unwrap(), 76);
    assert!(test_case.read_starts.lock().unwrap().is_empty());
    fixture.archive.release(3);
    let remaining = fixture.oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        remaining.keys().copied().collect::<Vec<_>>(),
        vec![sentinel]
    );
    fixture.oplog.retire();
    fixture.oplog.closed().await.unwrap();
}

#[test]
async fn bounded_fold_excludes_later_revert_and_rejects_ahead_baseline() {
    let (test_case, checkpoint, stale_live, _) = revert_repair_fixture(AgentMode::Durable);
    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        OplogIndex::from_u64(6),
    );
    let result = try_fold_status_from_reader(&test_case, &reader, checkpoint)
        .await
        .unwrap();
    assert_eq!(result, Some(stale_live.clone()));
    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        OplogIndex::from_u64(5),
    );
    assert!(
        try_fold_status_from_reader(&test_case, &reader, stale_live)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
async fn invocation_prefix_repairs_revert_without_reading_persisted_checkpoint() {
    let (test_case, invocation_prefix, _, final_expected) =
        revert_repair_fixture(AgentMode::Durable);
    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        final_expected.oplog_idx,
    );
    let repaired =
        calculate_status_with_reader(&test_case, &reader, Some(invocation_prefix), || async {
            panic!("a surviving invocation prefix must avoid the storage checkpoint read")
        })
        .await
        .unwrap();
    assert_eq!(repaired, Some(final_expected));
    assert!(!test_case.read_starts.lock().unwrap().contains(&1));
}

#[test]
async fn checkpoint_repair_folds_from_checkpoint_after_revert() {
    let (test_case, checkpoint, stale_live, final_expected) =
        revert_repair_fixture(AgentMode::Durable);

    // The stale live baseline is inside the deleted region, so it cannot be folded forward.
    let direct = try_fold_status_from(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        stale_live.clone(),
    )
    .await
    .unwrap();
    assert2::assert!(let None = direct);

    test_case.read_starts.lock().unwrap().clear();

    let repaired = calculate_last_known_status_with_checkpoint_reader(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        Some(stale_live),
        || async { Some(checkpoint) },
    )
    .await
    .unwrap();

    assert_eq!(repaired, Some(final_expected));

    let read_starts = test_case.read_starts.lock().unwrap().clone();
    assert!(
        read_starts.contains(&4),
        "expected a fold from the checkpoint baseline (read starting at idx 4), got {read_starts:?}"
    );
    assert!(
        !read_starts.contains(&1),
        "expected no full recompute from idx 1, got {read_starts:?}"
    );
}

#[test]
async fn checkpoint_repair_falls_back_to_full_recompute_without_checkpoint() {
    let (test_case, _checkpoint, stale_live, final_expected) =
        revert_repair_fixture(AgentMode::Durable);

    test_case.read_starts.lock().unwrap().clear();

    let result = calculate_last_known_status_with_checkpoint_reader(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        Some(stale_live),
        || async { None },
    )
    .await
    .unwrap();

    assert_eq!(result, Some(final_expected));

    let read_starts = test_case.read_starts.lock().unwrap().clone();
    assert!(
        read_starts.contains(&1),
        "expected a full recompute from idx 1, got {read_starts:?}"
    );
}

#[test]
async fn full_recompute_reads_each_oplog_chunk_twice() {
    let (test_case, _checkpoint, _stale_live, final_expected) =
        revert_repair_fixture(AgentMode::Durable);

    let result = calculate_last_known_status(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
    )
    .await
    .unwrap();

    assert_eq!(result, Some(final_expected));
    assert_eq!(
        *test_case.read_starts.lock().unwrap(),
        vec![1, 3, 5, 7, 1, 3, 5, 7]
    );
}

#[test]
async fn checkpoint_repair_falls_back_to_full_recompute_when_checkpoint_unusable() {
    let (test_case, _checkpoint, stale_live, final_expected) =
        revert_repair_fixture(AgentMode::Durable);

    // A checkpoint that itself falls inside the deleted region (idx 5) cannot be folded forward
    // either, so we must fall back to a full recompute.
    let unusable_checkpoint = test_case.entries[4].expected_status.clone(); // idx 5

    test_case.read_starts.lock().unwrap().clear();

    let result = calculate_last_known_status_with_checkpoint_reader(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        Some(stale_live),
        || async { Some(unusable_checkpoint) },
    )
    .await
    .unwrap();

    assert_eq!(result, Some(final_expected));

    let read_starts = test_case.read_starts.lock().unwrap().clone();
    assert!(
        read_starts.contains(&1),
        "expected a full recompute from idx 1, got {read_starts:?}"
    );
}

/// A rebuild of the status reads the oplog. When a later archive chunk does not read, the rebuild
/// gives the unreadable oplog, the commit is refused with it, and the agent fails with
/// `OplogFailed`, instead of a panic that stops the executor.
#[test]
async fn a_rebuild_over_an_unreadable_oplog_refuses_the_commit() {
    use crate::services::oplog::{OplogError, OplogRefusal};
    use crate::worker::state_actor::reconstructed_status;

    let mut test_case = rebuild_fixture();
    let last = test_case.entries.len() as u64;
    test_case.unreadable_from = Some(last);
    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        OplogIndex::from_u64(last),
    );

    let rebuilt = calculate_status_with_reader(&test_case, &reader, None, || async { None }).await;
    let Err(super::StatusError::Unreadable(unreadable)) = &rebuilt else {
        panic!("the rebuild must give the unreadable oplog: {rebuilt:?}");
    };
    assert_eq!(unreadable.agent_id, test_case.owned_agent_id.agent_id);
    let unreadable = unreadable.clone();

    let refusal = reconstructed_status(rebuilt).expect_err("the commit must be refused");
    assert_eq!(refusal, OplogRefusal::Unreadable(unreadable.clone()));
    assert_eq!(
        WorkerExecutorError::from(OplogError::from(refusal)),
        WorkerExecutorError::from(unreadable)
    );
}

/// A rebuild after the failure of an invocation reads an archive whose storage does not answer.
/// The refusal is a recovery, not a terminal failure, so the invocation stays pending. When the
/// storage answers again, the same rebuild gives the status.
#[test]
async fn a_rebuild_over_an_unavailable_archive_is_a_recovery_that_passes_later() {
    use crate::durable_host::{TerminalEntryRefusal, terminal_entry_refusal};
    use crate::services::oplog::{OplogError, OplogRefusal};
    use crate::worker::state_actor::reconstructed_status;

    let mut test_case = rebuild_fixture();
    let last = test_case.entries.len() as u64;
    test_case.unavailable_from = Some(last);
    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        OplogIndex::from_u64(last),
    );

    let rebuilt = calculate_status_with_reader(&test_case, &reader, None, || async { None }).await;
    let refusal = reconstructed_status(rebuilt).expect_err("the commit must be refused");
    let OplogRefusal::Unreadable(unreadable) = &refusal else {
        panic!("the refusal must be the unreadable oplog: {refusal:?}");
    };
    assert!(unreadable.is_transient(), "{unreadable:?}");
    let refusal = terminal_entry_refusal(&OplogError::from(refusal));
    assert!(
        matches!(
            &refusal,
            TerminalEntryRefusal::RecoveryRequired(WorkerExecutorError::RecoveryRequired { details, .. })
                if details.contains("injected archive outage")
        ),
        "{refusal:?}"
    );

    test_case.unavailable_from = None;
    let reader = StatusOplogReader::new(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
        OplogIndex::from_u64(last),
    );
    let rebuilt = calculate_status_with_reader(&test_case, &reader, None, || async { None }).await;
    reconstructed_status(rebuilt).expect("the rebuild must pass when the storage answers again");
}

#[test]
async fn a_rebuild_with_regions_covering_the_empty_baseline_is_corrupt() {
    use crate::services::oplog::OplogError;
    use crate::worker::state_actor::reconstructed_status;

    let region = OplogRegion {
        start: OplogIndex::NONE,
        end: OplogIndex::INITIAL,
    };
    {
        let mut test_case = TestCase::builder(0).build();
        test_case.entries.push(TestEntry {
            oplog_entry: OplogEntry::revert(
                region,
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
            expected_status: AgentStatusRecord::default(),
        });
        let reader = StatusOplogReader::new(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            None,
            OplogIndex::from_u64(2),
        );
        let rebuilt =
            calculate_status_with_reader(&test_case, &reader, None, || async { None }).await;
        let refusal =
            reconstructed_status(rebuilt).expect_err("invalid regions must refuse the rebuild");
        let error = WorkerExecutorError::from(OplogError::from(refusal));
        assert!(matches!(
            error,
            WorkerExecutorError::OplogFailed { agent_id, failure: OplogFailure::Failed { details } }
                if agent_id == test_case.owned_agent_id.agent_id
                    && details.contains("empty status baseline")
        ));
    }
}

fn rebuild_fixture() -> TestCase {
    TestCase::builder(0)
        .grow_memory(17)
        .agent_invocation_finished(
            AgentInvocationResult::AgentInitialization,
            InvocationId(Uuid::new_v4()),
            ComponentRevision::INITIAL,
        )
        .grow_memory(5)
        .build()
}

#[test]
fn baseline_rejects_newly_exposed_snapshot_prefix() {
    let mut baseline = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(8),
        ..Default::default()
    };
    baseline
        .skipped_regions
        .set_override(DeletedRegions::from_regions([OplogRegion::from_range(
            2..=5,
        )]));
    assert!(super::baseline_is_invalidated(
        &baseline,
        &DeletedRegions::new(),
        &DeletedRegions::new()
    ));
    let mut later = baseline.skipped_regions.clone();
    later.add(OplogRegion::from_range(9..=10));
    assert!(!super::baseline_is_invalidated(
        &baseline,
        &DeletedRegions::new(),
        &later
    ));
}

struct TestCaseBuilder {
    entries: Vec<TestEntry>,
    previous_status_record: AgentStatusRecord,
    owned_agent_id: OwnedAgentId,
}

impl TestCaseBuilder {
    pub fn new(
        account_id: AccountId,
        owned_agent_id: OwnedAgentId,
        component_revision: ComponentRevision,
    ) -> Self {
        let instance_id = Uuid::new_v4();
        let status = AgentStatusRecord {
            agent_id: Some(owned_agent_id.agent_id()),
            component_revision,
            component_revision_for_replay: component_revision,
            component_revision_switches: vec![(OplogIndex::INITIAL, component_revision)],
            component_size: 100,
            total_linear_memory_size: 200,
            oplog_idx: OplogIndex::INITIAL,
            state_oplog_idx: OplogIndex::INITIAL,
            export_fork_admissions: golem_common::model::ExportForkAdmissions {
                owner_fingerprint: Some(AgentFingerprint(instance_id)),
                ..Default::default()
            },
            ..Default::default()
        };
        TestCaseBuilder {
            entries: vec![TestEntry {
                oplog_entry: OplogEntry::create(Box::new(
                    golem_common::model::oplog::CreateParameters {
                        standalone_tool: None,
                        agent_id: owned_agent_id.agent_id(),
                        component_id: Some(golem_common::model::component::ComponentId(
                            uuid::Uuid::nil(),
                        )),
                        agent_type_name: None,
                        canonical_key: None,
                        owner_kind: OwnerKind::ComponentAgent,
                        agent_mode: AgentMode::Durable,
                        component_revision,
                        env: vec![],
                        environment_id: owned_agent_id.environment_id(),
                        created_by: account_id,
                        parent: None,
                        component_size: 100,
                        initial_total_linear_memory_size: 200,
                        initial_active_plugins: HashSet::new(),
                        local_agent_config: Vec::new(),
                        constructor_parameters: None,
                        instance_id,
                        create_request: golem_common::model::oplog::CreateRequest::new(
                            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                            None,
                            golem_common::model::caller::Caller::anonymous(),
                            &golem_common::model::invocation_context::InvocationContextStack::fresh(
                            ),
                        ),
                        never_live: false,
                    },
                )),
                expected_status: status.clone(),
            }],
            previous_status_record: status,
            owned_agent_id,
        }
    }

    fn agent_mode(mut self, agent_mode: AgentMode) -> Self {
        assert_eq!(self.entries.len(), 1);
        let OplogEntry::Create { parameters, .. } = &mut self.entries[0].oplog_entry else {
            unreachable!()
        };
        parameters.agent_mode = agent_mode;
        self.entries[0].expected_status.agent_mode = agent_mode;
        self.previous_status_record.agent_mode = agent_mode;
        self
    }

    pub fn add(
        mut self,
        entry: OplogEntry,
        update: impl FnOnce(AgentStatusRecord) -> AgentStatusRecord,
    ) -> Self {
        self.previous_status_record.oplog_idx = self.previous_status_record.oplog_idx.next();
        if let Some(revision) = entry.specifies_component_revision() {
            let index = self.previous_status_record.oplog_idx;
            self.previous_status_record
                .component_revision_switches
                .push((index, revision));
        }
        if !matches!(entry, OplogEntry::AgentInvocationSettled { .. }) {
            self.previous_status_record.state_oplog_idx = self.previous_status_record.oplog_idx;
        }
        self.previous_status_record = update(self.previous_status_record);
        // Supply the same history a real checkpoint carries. The fixture specifies the
        // other fields independently, and compares every split with the cold reconstruction.
        let index = self.previous_status_record.oplog_idx;
        if matches!(entry, OplogEntry::Revert { .. }) {
            self.previous_status_record.history = Default::default();
            let prefix: BTreeMap<_, _> = self
                .entries
                .iter()
                .map(|e| (e.expected_status.oplog_idx, e.oplog_entry.clone()))
                .collect();
            for (&at, item) in &prefix {
                if !self
                    .previous_status_record
                    .deleted_regions
                    .is_in_deleted_region(at)
                {
                    super::record_stderr(&mut self.previous_status_record.history.stderr, at, item);
                }
            }
            super::fold_history(&mut self.previous_status_record, &prefix, None);
        }
        super::record_stderr(
            &mut self.previous_status_record.history.stderr,
            index,
            &entry,
        );
        super::fold_history(
            &mut self.previous_status_record,
            &[(index, entry.clone())].into(),
            None,
        );
        self.entries.push(TestEntry {
            oplog_entry: entry,
            expected_status: self.previous_status_record.clone(),
        });
        self
    }

    /// Like [`TestCaseBuilder::add`], and gives `update` the timestamp of `entry`.
    pub fn add_at(
        self,
        entry: OplogEntry,
        update: impl FnOnce(AgentStatusRecord, Timestamp) -> AgentStatusRecord,
    ) -> Self {
        // The oplog keeps timestamps at millisecond precision.
        let entry = entry.rounded();
        let timestamp = entry.timestamp();
        self.add(entry, move |status| update(status, timestamp))
    }

    pub fn agent_invocation_started(
        self,
        function_name: &str,
        request: Vec<SchemaValue>,
        idempotency_key: InvocationId,
    ) -> Self {
        let payload = AgentInvocationPayload::AgentMethod {
            method_name: function_name.to_string(),
            allow_streams: false,
            input: SchemaValue::Record { fields: request }.try_into().unwrap(),
            caller: Caller::anonymous(),
            scope_card: None,
        };
        let operation = InvocationOperation::Method(function_name.to_string());
        self.add_at(
            OplogEntry::AgentInvocationStarted {
                ancestors: Default::default(),
                timestamp: Timestamp::now_utc(),
                invocation_id: idempotency_key,
                operation: Box::new(payload.request_operation()),
                payload: OplogPayload::Inline(Box::new(payload.into_stored().1)),
                trace_id: TraceId::generate(),
                trace_states: vec![],
                invocation_context: vec![],
                wallet_pin: Box::new(test_invocation_wallet_pin()),
            },
            move |mut status, timestamp| {
                expect_started(&mut status, idempotency_key, operation, timestamp);
                status.status = AgentStatus::Running;
                if !status.pending_invocations.is_empty() {
                    status
                        .pending_invocations
                        .remove(status.pending_invocations.len() - 1);
                }
                status
            },
        )
    }

    pub fn agent_invocation_finished(
        self,
        result: AgentInvocationResult,
        idempotency_key: InvocationId,
        component_revision: ComponentRevision,
    ) -> Self {
        self.agent_invocation_finished_awaiting(result, idempotency_key, component_revision, false)
    }

    /// An `AgentInvocationFinished` whose result was recorded at the export's return when
    /// `awaits_settlement` is set: the agent keeps running until the invocation settles.
    pub fn agent_invocation_finished_awaiting(
        self,
        result: AgentInvocationResult,
        idempotency_key: InvocationId,
        component_revision: ComponentRevision,
        awaits_settlement: bool,
    ) -> Self {
        self.add_at(
            OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::now_utc(),
                invocation_id: idempotency_key,
                result: golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
                    Box::new(result.into()),
                )),
                method_name: None,
                consumed_fuel: 0,
                component_revision,
                awaits_settlement,
                tool_contract: None,
            },
            move |mut status, timestamp| {
                expect_ended(
                    &mut status,
                    idempotency_key,
                    InvocationEnd::Completed,
                    timestamp,
                );
                status.invocations_since_snapshot += 1;
                if awaits_settlement {
                    let result = status
                        .invocation_results
                        .position(&idempotency_key)
                        .expect("the result was just inserted")
                        .clone();
                    status.running.end(&idempotency_key, Some(result));
                    status.status = AgentStatus::Running;
                } else {
                    status.status = AgentStatus::Idle;
                }
                status
            },
        )
    }

    pub fn host_call(
        self,
        name: &str,
        i: HostRequest,
        o: HostResponse,
        func_type: DurableFunctionType,
    ) -> Self {
        let start_index = OplogIndex::from_u64(self.entries.len() as u64 + 1);
        self.add(
            OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::Custom(name.to_string()),
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(i))),
                durable_function_type: func_type,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            },
            |status| status,
        )
        .add(
            OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index,
                response: Some(OplogPayload::Inline(Box::new(o))),
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
                tool_contract: None,
            },
            |status| status,
        )
    }

    pub fn grow_memory(self, delta: u64) -> Self {
        self.add(
            OplogEntry::GrowMemory {
                timestamp: Timestamp::now_utc(),
                delta,
            },
            |mut status| {
                status.total_linear_memory_size += delta;
                status
            },
        )
    }

    pub fn create_resource(self, id: AgentResourceId) -> Self {
        let timestamp = Timestamp::now_utc().rounded();
        let resource_type_id = ResourceTypeId {
            name: format!("resource-{id}"),
            owner: "test:resources".to_string(),
        };
        self.add(
            OplogEntry::CreateResource {
                timestamp,
                entity_parent_start_index: None,
                id,
                resource_type_id: resource_type_id.clone(),
            },
            move |mut status| {
                status.owned_resources.insert(
                    id,
                    AgentResourceDescription {
                        created_at: timestamp,
                        resource_owner: resource_type_id.owner,
                        resource_name: resource_type_id.name,
                    },
                );
                status
            },
        )
    }

    pub fn snapshot(self) -> Self {
        self.snapshot_with_filesystem(None)
    }

    pub fn snapshot_with_filesystem(
        self,
        filesystem_snapshot: Option<FilesystemSnapshotName>,
    ) -> Self {
        let oplog_idx = OplogIndex::from_u64(self.entries.len() as u64 + 1);
        let timestamp = Timestamp::now_utc().rounded();
        self.add(
            OplogEntry::Snapshot {
                timestamp,
                data: OplogPayload::Inline(Box::new(vec![])),
                mime_type: "application/octet-stream".to_string(),
                active_cards: Vec::new(),
                wallet_generation: 0,
                filesystem_snapshot: filesystem_snapshot.clone(),
                bootstrap: None,
                parked_invocations: 0,
            },
            move |mut status| {
                if let Some(last) = &status.last_automatic_snapshot
                    && !matches!(last.files, SnapshotFiles::Unconfirmed(_))
                {
                    status.previous_usable_automatic_snapshot = Some(UsableAutomaticSnapshot {
                        index: last.index,
                        component_revision: last.component_revision,
                        filesystem_snapshot: last.files.name().cloned(),
                        bootstrap: None,
                    });
                }
                status.last_automatic_snapshot = Some(AutomaticSnapshot {
                    index: oplog_idx,
                    timestamp,
                    component_revision: status.component_revision,
                    files: SnapshotFiles::named(filesystem_snapshot.clone()),
                    bootstrap: None,
                });
                status.invocations_since_snapshot = 0;
                status
            },
        )
    }

    pub fn snapshot_confirmed(
        self,
        filesystem_snapshot: FilesystemSnapshotName,
        expect_confirmed: bool,
    ) -> Self {
        self.add(
            OplogEntry::snapshot_confirmed(filesystem_snapshot.clone()).rounded(),
            move |mut status| {
                if expect_confirmed {
                    status.last_automatic_snapshot =
                        status
                            .last_automatic_snapshot
                            .take()
                            .map(|last| AutomaticSnapshot {
                                files: last.files.confirmed(&filesystem_snapshot),
                                ..last
                            });
                }
                status
            },
        )
    }

    pub fn revert(self, target: OplogIndex) -> Self {
        // The executor drops the history after `target` up to the entry right before the
        // `Revert` entry.
        let last = OplogIndex::from_u64(self.entries.len() as u64);
        let region = OplogRegion {
            start: target.next(),
            end: last,
        };

        let old_status = self.entries[u64::from(target) as usize - 1]
            .expected_status
            .clone();
        self.add(
            OplogEntry::revert(
                region.clone(),
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
            move |mut status| {
                let revert_generation = status
                    .invocation_results
                    .revert_generation()
                    .wrapping_add(1);
                status.active_plugins = old_status.active_plugins;

                status.skipped_regions = old_status.skipped_regions;
                status.skipped_regions.add(region.clone());
                status.deleted_regions.add(region);

                status.status = old_status.status;
                status.component_revision = old_status.component_revision;
                status.running = old_status.running;
                status.total_linear_memory_size = old_status.total_linear_memory_size;
                status.component_size = old_status.component_size;
                status.owned_resources = old_status.owned_resources;
                status.successful_updates = old_status.successful_updates;
                status.failed_updates = old_status.failed_updates;
                status.pending_updates = old_status.pending_updates;
                status.invocation_results = old_status.invocation_results;
                status
                    .invocation_results
                    .set_revert_generation(revert_generation);
                status.component_revision_for_replay = old_status.component_revision_for_replay;
                status.component_revision_start_index = old_status.component_revision_start_index;
                status.authoritative_snapshot = old_status.authoritative_snapshot;
                status.last_automatic_snapshot = old_status.last_automatic_snapshot;
                status.invocations_since_snapshot = old_status.invocations_since_snapshot;
                status.previous_usable_automatic_snapshot =
                    old_status.previous_usable_automatic_snapshot;
                status.secret_stand_ins = old_status.secret_stand_ins;

                status
            },
        )
    }

    pub fn pending_invocation(self, invocation: AgentInvocation) -> Self {
        let (idempotency_key, invocation_payload, invocation_context, ancestors) =
            invocation.clone().into_parts();
        let (operation, stored) = invocation_payload.into_stored();
        let entry = OplogEntry::pending_agent_invocation(
            None,
            idempotency_key,
            Box::new(operation),
            OplogPayload::Inline(Box::new(stored)),
            invocation_context.trace_id.clone(),
            invocation_context.trace_states.clone(),
            invocation_context.to_oplog_data(),
            Box::new(ancestors),
            true,
            None,
        )
        .rounded();
        let oplog_idx = OplogIndex::from_u64(self.entries.len() as u64 + 1);
        let ref_idempotency_key = invocation.idempotency_key().cloned();
        let manual_update_target_revision = match &invocation {
            AgentInvocation::ManualUpdate {
                target_revision, ..
            } => Some(*target_revision),
            _ => None,
        };
        let operation = invocation.clone().into_parts().1.operation();
        let ancestors_here = invocation.ancestors().on(&self.owned_agent_id.agent_id());
        self.add(entry.clone(), move |mut status| {
            status.pending_invocations.push(PendingInvocationRef {
                ancestors_here,
                timestamp: entry.timestamp(),
                not_before: None,
                oplog_index: oplog_idx,
                idempotency_key: ref_idempotency_key,
                manual_update_target_revision,
                operation,
                caller_waits: true,
                creation_record: None,
                drain_deadline: None,
            });
            status
        })
    }

    pub fn cancel_pending_invocation(self, idempotency_key: InvocationId) -> Self {
        let entry = OplogEntry::cancel_pending_invocation(idempotency_key, None, None).rounded();
        self.add_at(entry, move |mut status, timestamp| {
            let request = status
                .pending_invocations
                .iter()
                .find(|ti| ti.idempotency_key() == Some(&idempotency_key))
                .cloned();
            status
                .pending_invocations
                .retain(|ti| ti.idempotency_key() != Some(&idempotency_key));
            if !status.is_executing(&idempotency_key)
                && !status.invocation_results.contains_key(&idempotency_key)
            {
                status.invocation_results.insert(
                    idempotency_key,
                    InvocationResultPosition {
                        stderr: Default::default(),
                        terminal: status.oplog_idx,
                        request: request.as_ref().map(|pending| pending.oplog_index),
                        end: InvocationEnd::Withdrawn,
                        operation: request
                            .as_ref()
                            .and_then(|pending| pending.operation.clone()),
                        accepted_at: request.as_ref().map(|pending| pending.timestamp),
                        changed_at: timestamp,
                        creation_record: None,
                    },
                );
            }
            status
        })
    }

    pub fn rejected_pending_invocation(
        self,
        idempotency_key: InvocationId,
        error: AgentError,
    ) -> Self {
        self.cancel_pending_invocation(idempotency_key).add_at(
            OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(idempotency_key),
                error,
                OplogIndex::INITIAL,
                None,
                None,
                None,
            ),
            move |mut status, timestamp| {
                let cancelled = status
                    .invocation_results
                    .position(&idempotency_key)
                    .cloned()
                    .expect("the rejection follows its cancellation");
                status.invocation_results.insert(
                    idempotency_key,
                    InvocationResultPosition {
                        terminal: status.oplog_idx,
                        end: InvocationEnd::Failed,
                        changed_at: timestamp,
                        ..cancelled
                    },
                );
                status.status = AgentStatus::Idle;
                status.current_retry_state.clear();
                status.invocations_since_snapshot += 1;
                status
            },
        )
    }

    pub fn pending_update(
        self,
        update_description: &UpdateDescription,
        extra_status_updates: impl Fn(&mut AgentStatusRecord),
    ) -> Self {
        let update_attempt_index = self.entries.last().and_then(|entry| {
            let status = &entry.expected_status;
            status
                .pending_invocations
                .iter()
                .find(|invocation| {
                    invocation.manual_update_target_revision
                        == Some(*update_description.target_revision())
                })
                .map(|invocation| invocation.oplog_index)
                .or_else(|| {
                    status.pending_updates.front().and_then(|pending| {
                        (pending.target_revision == *update_description.target_revision()
                            && pending.kind == PendingUpdateKind::Automatic
                            && pending.oplog_index == pending.admission_index)
                            .then_some(pending.admission_index)
                    })
                })
        });
        let entry = OplogEntry::pending_update(
            update_description.clone(),
            update_attempt_index,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
        .rounded();
        let oplog_idx = OplogIndex::from_u64(self.entries.len() as u64 + 1);
        self.add(entry.clone(), move |mut status| {
            let kind = PendingUpdateKind::of(update_description);
            let admission_index = update_attempt_index.unwrap_or(oplog_idx);
            let target_revision = *update_description.target_revision();
            let refines_automatic_admission = update_attempt_index.is_some()
                && !matches!(update_description, UpdateDescription::SnapshotBased { .. })
                && status.pending_updates.front().is_some_and(|pending| {
                    pending.admission_index == admission_index
                        && pending.target_revision == target_revision
                        && pending.kind == PendingUpdateKind::Automatic
                        && pending.oplog_index == pending.admission_index
                });
            if refines_automatic_admission {
                let pending = status.pending_updates.front_mut().unwrap();
                pending.oplog_index = oplog_idx;
                pending.kind = kind;
            } else {
                status.pending_updates.push_back(PendingUpdateRef {
                    timestamp: entry.timestamp(),
                    oplog_index: oplog_idx,
                    admission_index,
                    target_revision,
                    kind,
                });
            }

            if update_attempt_index.is_some()
                && let Some(position) = status
                    .pending_invocations
                    .iter()
                    .position(|invocation| invocation.oplog_index == admission_index)
            {
                status.pending_invocations.remove(position);
            }

            if let UpdateDescription::SnapshotBased { .. } = update_description {
                status
                    .skipped_regions
                    .set_override(DeletedRegions::from_regions(vec![
                        OplogRegion::from_index_range(OplogIndex::INITIAL.next()..=oplog_idx),
                    ]));
            }

            extra_status_updates(&mut status);

            status
        })
    }

    pub fn successful_update(
        self,
        update_description: UpdateDescription,
        new_component_size: u64,
        new_active_plugins: &HashSet<PluginInstallationId>,
    ) -> Self {
        let old_status = self.entries.first().unwrap().expected_status.clone();
        let entry = OplogEntry::successful_update(
            *update_description.target_revision(),
            new_component_size,
            None,
            new_active_plugins.clone(),
            None,
            None,
        )
        .rounded();
        self.add(entry.clone(), move |mut status| {
            let target_revision = *update_description.target_revision();
            let applied_update = if status
                .pending_updates
                .front()
                .is_some_and(|pending| pending.target_revision == target_revision)
            {
                status.pending_updates.pop_front()
            } else {
                status
                    .pending_invocations
                    .iter()
                    .position(|invocation| {
                        invocation.manual_update_target_revision == Some(target_revision)
                    })
                    .map(|position| status.pending_invocations.remove(position))
                    .map(|invocation| PendingUpdateRef {
                        timestamp: invocation.timestamp,
                        oplog_index: invocation.oplog_index,
                        admission_index: invocation.oplog_index,
                        target_revision,
                        kind: PendingUpdateKind::SnapshotBased {
                            filesystem_snapshot: None,
                        },
                    })
            };
            status.successful_updates.push(SuccessfulUpdateRecord {
                timestamp: entry.timestamp(),
                target_revision,
                oplog_index: status.oplog_idx,
                filesystem_snapshot: match &update_description {
                    UpdateDescription::SnapshotBased {
                        filesystem_snapshot,
                        ..
                    } => filesystem_snapshot.clone(),
                    UpdateDescription::Automatic { .. }
                    | UpdateDescription::SnapshotAssistedAutomatic { .. } => None,
                },
                pending_update: applied_update.clone(),
                snapshot_assisted_details: None,
            });
            status.component_size = new_component_size;
            status.component_revision = *update_description.target_revision();
            status.component_revision_start_index = status.oplog_idx;
            status.active_plugins = new_active_plugins.clone();
            status.last_automatic_snapshot = None;
            status.previous_usable_automatic_snapshot = None;

            if status.skipped_regions.is_overridden() {
                status.skipped_regions.merge_override();
                status.total_linear_memory_size = old_status.total_linear_memory_size;
                status.owned_resources = HashMap::new();
            }

            if let UpdateDescription::SnapshotBased {
                target_revision, ..
            } = update_description
            {
                status.component_revision_for_replay = target_revision;
                status.authoritative_snapshot = applied_update.map(|au| AuthoritativeSnapshot {
                    index: au.oplog_index,
                    kind: AuthoritativeSnapshotKind::ManualUpdate,
                    bootstrap: None,
                });
            };

            status
        })
    }

    pub fn successful_snapshot_assisted_update(
        self,
        update_description: UpdateDescription,
        snapshot_index: OplogIndex,
    ) -> Self {
        let pending = self
            .entries
            .last()
            .unwrap()
            .expected_status
            .pending_updates
            .front()
            .unwrap()
            .clone();
        let (source_component_revision, source_revision_start_index, _) =
            snapshot_assisted_pending_details(&pending);
        let details = SnapshotAssistedUpdateDetails {
            pending_update_index: pending.oplog_index,
            source_component_revision,
            source_revision_start_index,
            snapshot_index,
        };
        let target_revision = *update_description.target_revision();
        let entry = OplogEntry::successful_update(
            target_revision,
            2000,
            None,
            HashSet::new(),
            Some(details.clone()),
            None,
        )
        .rounded();
        self.add(entry.clone(), move |mut status| {
            let applied_update = status.pending_updates.pop_front();
            status.successful_updates.push(SuccessfulUpdateRecord {
                timestamp: entry.timestamp(),
                target_revision,
                oplog_index: status.oplog_idx,
                filesystem_snapshot: None,
                pending_update: applied_update,
                snapshot_assisted_details: Some(details.clone()),
            });
            status.component_size = 2000;
            status.component_revision = target_revision;
            status.component_revision_start_index = status.oplog_idx;
            status.component_revision_for_replay = source_component_revision;
            status.authoritative_snapshot = Some(AuthoritativeSnapshot {
                index: snapshot_index,
                kind: AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
                    filesystem_snapshot: None,
                },
                bootstrap: None,
            });
            status.skipped_regions.add(OplogRegion::from_index_range(
                OplogIndex::INITIAL.next()..=snapshot_index,
            ));
            status.last_automatic_snapshot = None;
            status.previous_usable_automatic_snapshot = None;
            status
        })
    }

    pub fn failed_update(self, update_description: UpdateDescription) -> Self {
        let update_attempt_index = self.entries.last().and_then(|entry| {
            let status = &entry.expected_status;
            let manual_admission =
                matches!(update_description, UpdateDescription::SnapshotBased { .. })
                    .then(|| {
                        status
                            .pending_invocations
                            .iter()
                            .find(|invocation| {
                                invocation.manual_update_target_revision
                                    == Some(*update_description.target_revision())
                            })
                            .map(|invocation| invocation.oplog_index)
                    })
                    .flatten();
            manual_admission.or_else(|| {
                status
                    .pending_updates
                    .front()
                    .filter(|pending| {
                        pending.target_revision == *update_description.target_revision()
                    })
                    .map(|pending| pending.admission_index)
                    .or_else(|| {
                        status
                            .pending_invocations
                            .iter()
                            .find(|invocation| {
                                invocation.manual_update_target_revision
                                    == Some(*update_description.target_revision())
                            })
                            .map(|invocation| invocation.oplog_index)
                    })
            })
        });
        let entry = OplogEntry::failed_update(
            *update_description.target_revision(),
            Some("details".to_string()),
            None,
            update_attempt_index,
            None,
            golem_common::model::oplog::UpdateFailureClass::Other,
            None,
        )
        .rounded();
        self.add(entry.clone(), move |mut status| {
            let target_revision = *update_description.target_revision();
            let matches_pending = status.pending_updates.front().is_some_and(|pending| {
                update_attempt_index
                    .is_some_and(|attempt_index| pending.admission_index == attempt_index)
                    || (update_attempt_index.is_none()
                        && pending.target_revision == target_revision)
            });
            let applied_update = if matches_pending {
                status.pending_updates.pop_front()
            } else {
                status
                    .pending_invocations
                    .iter()
                    .position(|invocation| {
                        update_attempt_index
                            .is_some_and(|attempt_index| invocation.oplog_index == attempt_index)
                            || (update_attempt_index.is_none()
                                && invocation.manual_update_target_revision
                                    == Some(target_revision))
                    })
                    .map(|position| status.pending_invocations.remove(position))
                    .map(|invocation| PendingUpdateRef {
                        timestamp: invocation.timestamp,
                        oplog_index: invocation.oplog_index,
                        admission_index: invocation.oplog_index,
                        target_revision,
                        kind: PendingUpdateKind::SnapshotBased {
                            filesystem_snapshot: None,
                        },
                    })
            };
            status.failed_updates.push(FailedUpdateRecord {
                timestamp: entry.timestamp(),
                target_revision,
                details: Some("details".to_string()),
                pending_update: applied_update,
                snapshot_assisted_details: None,
                snapshot_fault: None,
                failure_class: golem_common::model::oplog::UpdateFailureClass::Other,
                divergence: None,
            });

            if status.skipped_regions.is_overridden() {
                status.skipped_regions.drop_override();
            }

            status
        })
    }

    pub fn failed_snapshot_assisted_update(self, update_description: UpdateDescription) -> Self {
        let pending = self
            .entries
            .last()
            .unwrap()
            .expected_status
            .pending_updates
            .front()
            .unwrap()
            .clone();
        let (source_component_revision, source_revision_start_index, selection) =
            snapshot_assisted_pending_details(&pending);
        let snapshot_index = selection.index;
        let details = FailedSnapshotAssistedUpdateDetails {
            pending_update_index: pending.oplog_index,
            source_component_revision,
            source_revision_start_index,
            snapshot_index,
        };
        let target_revision = *update_description.target_revision();
        let entry = OplogEntry::failed_update(
            target_revision,
            Some("details".to_string()),
            Some(details.clone()),
            Some(pending.admission_index),
            None,
            golem_common::model::oplog::UpdateFailureClass::Other,
            None,
        )
        .rounded();
        self.add(entry.clone(), move |mut status| {
            let applied_update = status.pending_updates.pop_front();
            status.failed_updates.push(FailedUpdateRecord {
                timestamp: entry.timestamp(),
                target_revision,
                details: Some("details".to_string()),
                pending_update: applied_update,
                snapshot_assisted_details: Some(details.clone()),
                snapshot_fault: None,
                failure_class: golem_common::model::oplog::UpdateFailureClass::Other,
                divergence: None,
            });
            status
        })
    }

    pub fn build(self) -> TestCase {
        TestCase {
            owned_agent_id: self.owned_agent_id,
            entries: self
                .entries
                .into_iter()
                .map(|entry| entry.rounded())
                .collect(),
            read_starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            raw_payloads: Arc::new(std::sync::Mutex::new(Vec::new())),
            payload_unavailable: false,
            unreadable_from: None,
            unavailable_from: None,
            ends_at: None,
        }
    }
}

#[derive(Debug, Clone)]
struct TestEntry {
    oplog_entry: OplogEntry,
    expected_status: AgentStatusRecord,
}

impl TestEntry {
    pub fn rounded(self) -> Self {
        TestEntry {
            oplog_entry: self.oplog_entry.rounded(),
            expected_status: self.expected_status,
        }
    }
}

type RawPayloads = Vec<(PayloadId, Vec<u8>)>;

#[derive(Debug, Clone)]
struct TestCase {
    owned_agent_id: OwnedAgentId,
    entries: Vec<TestEntry>,
    /// Records the `start_idx` of every exact read so tests can assert which baseline
    /// a recompute folded from. Shared across `self.clone()`s handed out by `oplog_service()`.
    read_starts: Arc<std::sync::Mutex<Vec<u64>>>,
    raw_payloads: Arc<std::sync::Mutex<RawPayloads>>,
    payload_unavailable: bool,
    /// The first index that does not read, as an archive chunk that does not decode.
    unreadable_from: Option<u64>,
    /// The first index whose archive storage does not answer, as in an outage.
    unavailable_from: Option<u64>,
    /// The last index that a read gives. A read past it gives only the entries up to it and
    /// reports no error, as a source that loses the end of the oplog.
    ends_at: Option<u64>,
}

impl TestCase {
    pub fn builder(initial_component_version: u64) -> TestCaseBuilder {
        let environment_id = EnvironmentId::new();
        let account_id = AccountId::new();
        let owned_agent_id = OwnedAgentId::new(environment_id, &AgentId::from_parts(7, 10));
        TestCaseBuilder::new(
            account_id,
            owned_agent_id,
            initial_component_version.try_into().unwrap(),
        )
    }
}

impl HasOplogService for TestCase {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        Arc::new(self.clone())
    }
}

#[async_trait]
impl OplogService for TestCase {
    async fn staged_exists(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _stage_id: uuid::Uuid,
    ) -> Result<bool, String> {
        unimplemented!()
    }

    async fn lock_lifecycle(&self, _: &AgentId) -> crate::services::oplog::OplogLifecycleGuard {
        unreachable!()
    }

    fn set_stream_session_index(
        &self,
        _: Arc<crate::services::stream_session_index::StreamSessionIndexService>,
    ) {
        unreachable!("status-fold fixture does not open raw oplogs")
    }

    fn stream_session_index(
        &self,
    ) -> Option<Arc<crate::services::stream_session_index::StreamSessionIndexService>> {
        None
    }

    async fn create(
        &self,
        _lifecycle: &mut crate::services::oplog::OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _initial_entry: OplogEntry,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<Arc<dyn Oplog + 'static>, WorkerExecutorError> {
        unreachable!()
    }

    async fn create_fresh(
        &self,
        _lifecycle: &mut crate::services::oplog::OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _initial_entry: OplogEntry,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<Arc<dyn Oplog + 'static>, WorkerExecutorError> {
        unreachable!()
    }

    async fn open(
        &self,
        _lifecycle: &mut crate::services::oplog::OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _last_oplog_index: Option<OplogIndex>,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<Arc<dyn Oplog + 'static>, WorkerExecutorError> {
        unreachable!()
    }

    async fn get_last_index(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
        Ok(OplogIndex::from_u64(self.entries.len() as u64))
    }

    async fn assert_owning_epoch(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _expected_epoch: golem_common::model::ShardEpoch,
    ) -> Result<(), crate::services::oplog::OplogError> {
        Ok(())
    }

    async fn retention(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
    ) -> Result<OplogRetention, UnreadableOplog> {
        Ok(OplogRetention::FULL)
    }

    async fn delete(
        &self,
        _lifecycle: &mut crate::services::oplog::OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: golem_common::model::AgentFingerprint,
        _expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), crate::services::oplog::OplogError> {
        unreachable!()
    }

    async fn read_exact(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        let mut result = BTreeMap::new();
        let idx_u64: u64 = idx.into();
        self.read_starts.lock().unwrap().push(idx_u64);
        if n == 0 {
            return Ok(result);
        }
        let end = idx_u64
            .checked_add(n - 1)
            .unwrap_or_else(|| panic!("Invalid oplog range starting at {idx} with {n} entries"));
        if let Some(unavailable) = self.unavailable_from
            && unavailable <= end
        {
            return Err(UnreadableOplog {
                agent_id: self.owned_agent_id.agent_id,
                error: crate::services::oplog::OplogReadError::source_unavailable(
                    crate::services::oplog::OplogReadSource::Archive(1),
                    "injected archive outage",
                ),
            });
        }
        if let Some(unreadable) = self.unreadable_from
            && unreadable <= end
        {
            return Err(UnreadableOplog {
                agent_id: self.owned_agent_id.agent_id,
                error: crate::services::oplog::OplogReadError::Gap {
                    start: OplogIndex::from_u64(unreadable.max(idx_u64)),
                    end: OplogIndex::from_u64(end),
                },
            });
        }
        for i in idx_u64..=end.min(self.ends_at.unwrap_or(u64::MAX)) {
            let entry = i
                .checked_sub(1)
                .and_then(|offset| self.entries.get(offset as usize))
                .unwrap_or_else(|| {
                    panic!(
                        "Missing oplog entry in exact range [{idx}..={}]",
                        OplogIndex::from_u64(end)
                    )
                });
            result.insert(OplogIndex::from_u64(i), entry.oplog_entry.clone());
        }
        Ok(result)
    }

    async fn exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
    ) -> Result<bool, UnreadableOplog> {
        Ok(owned_agent_id == &self.owned_agent_id && !self.entries.is_empty())
    }

    async fn scan_for_type(
        &self,
        _environment_id: &EnvironmentId,
        _type_id: golem_common::model::type_id::TypeId,
        _modes: Option<AgentMode>,
        _cursor: ScanCursor,
        _count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        unreachable!()
    }

    async fn upload_raw_payload(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _data: Vec<u8>,
    ) -> Result<RawOplogPayload, String> {
        unreachable!()
    }

    async fn download_raw_payload(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        payload_id: PayloadId,
        _md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.raw_payloads
            .lock()
            .unwrap()
            .iter()
            .find(|(stored_id, _)| *stored_id == payload_id)
            .map(|(_, bytes)| bytes.clone())
            .ok_or_else(|| format!("missing raw payload {payload_id}"))
    }

    async fn download_raw_payload_classified(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        payload_id: PayloadId,
        _md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, crate::services::oplog::RawOplogPayloadDownloadError> {
        use crate::services::oplog::RawOplogPayloadDownloadError;
        if self.payload_unavailable {
            return Err(RawOplogPayloadDownloadError::Backend(anyhow::anyhow!(
                "injected payload outage"
            )));
        }
        self.raw_payloads
            .lock()
            .unwrap()
            .iter()
            .find(|(stored_id, _)| *stored_id == payload_id)
            .map(|(_, bytes)| bytes.clone())
            .ok_or(RawOplogPayloadDownloadError::Missing(payload_id))
    }
}

impl HasConfig for TestCase {
    fn config(&self) -> Arc<GolemConfig> {
        let mut config = GolemConfig {
            retry: RetryConfig::default(),
            ..Default::default()
        };
        config.invocation_results.physical_index_catch_up_chunk_size = 2;
        Arc::new(config)
    }
}

impl HasComponentService for TestCase {
    fn component_service(&self) -> Arc<dyn ComponentService> {
        Arc::new(self.clone())
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for TestCase {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        unreachable!()
    }

    async fn get_metadata(
        &self,
        _component_id: ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        Err(WorkerExecutorError::unknown(
            "no component metadata available in worker status tests",
        ))
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        unreachable!()
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

async fn run_test_case(test_case: TestCase) {
    let final_expected_status = test_case.entries.last().unwrap().expected_status.clone();

    for idx in 0..=test_case.entries.len() {
        let last_known_status = if idx == 0 {
            None
        } else {
            Some(test_case.entries[idx - 1].expected_status.clone())
        };
        let final_status = calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            last_known_status,
        )
        .await
        .unwrap();

        assert_eq!(
            final_status, final_expected_status,
            "Calculating the last known status from oplog index {idx}"
        )
    }
}

#[test]
async fn cold_recompute_classifies_external_stream_session_payload_failures_and_recovers() {
    let mut test_case = TestCase::builder(1).build();
    let session_key = StreamInvocationId {
        callee_environment_id: test_case.owned_agent_id.environment_id,
        callee: test_case.owned_agent_id.agent_id,
        callee_fingerprint: golem_common::model::AgentFingerprint(Uuid::new_v4()),
        idempotency_key: InvocationId(Uuid::new_v4()),
    };
    let attachment_id = AttachmentId::primary(
        session_key.callee_environment_id,
        &session_key.callee,
        &session_key.idempotency_key,
    )
    .unwrap();
    let record = StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
        format_version: 1,
        public_session_id: session_key.idempotency_key.to_string(),
        route_scope: None,
        session_key: session_key.idempotency_key,
        expiry_policy: StreamSessionExpiryPolicy::None,
        expiry_deadline_millis: None,
        attempt: StartAttemptDescriptor {
            format_version: 1,
            session_key: session_key.clone(),
            attachment_id,
            expected_callee_fingerprint: session_key.callee_fingerprint,
            attempt_id: AttemptId::fresh(),
            invocation: PersistedStreamInvocationDescriptor {
                format_version: 1,
                session_key: session_key.clone(),
                target_component_revision: ComponentRevision::INITIAL,
                target: golem_common::base_model::durable_stream::PersistedInvocationTarget::AgentMethod {
                    method_name: "large-cold-status".to_string(),
                },
                invocation_value: vec![7; 70 * 1024],
                stream_handles: Vec::new(),
                execution_config: Vec::new(),
                effective_identity: Vec::new(),
            },
            effective_identity: Vec::new(),
            live_join_buffer_events: 1,
        },
        stream_mappings: Vec::new(),
    });
    let bytes = golem_common::serialization::serialize(&record).unwrap();
    assert!(bytes.len() > 64 * 1024);
    let payload_id = PayloadId::new();
    test_case
        .raw_payloads
        .lock()
        .unwrap()
        .push((payload_id.clone(), bytes.clone()));
    test_case.entries.push(TestEntry {
        oplog_entry: OplogEntry::StreamSession {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            record: OplogPayload::External {
                payload_id: payload_id.clone(),
                md5_hash: vec![0; 16],
                cached: None,
            },
            summary: None,
            tool_contract: None,
        },
        expected_status: AgentStatusRecord::default(),
    });

    for failure in ["unavailable", "corrupt", "missing"] {
        use crate::services::oplog::OplogError;
        use crate::worker::state_actor::reconstructed_status;

        test_case.payload_unavailable = failure == "unavailable";
        if failure == "corrupt" {
            test_case.raw_payloads.lock().unwrap()[0].1 = vec![255];
        } else if failure == "missing" {
            test_case.raw_payloads.lock().unwrap().clear();
        }
        let reader = StatusOplogReader::new(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            None,
            OplogIndex::from_u64(test_case.entries.len() as u64),
        );
        let rebuilt =
            calculate_status_with_reader(&test_case, &reader, None, || async { None }).await;
        let refusal =
            reconstructed_status(rebuilt).expect_err("payload read must refuse the rebuild");
        let error = WorkerExecutorError::from(OplogError::from(refusal));
        match (&error, failure) {
            (WorkerExecutorError::RecoveryRequired { details, .. }, "unavailable") => {
                assert!(details.contains("injected payload outage"), "{details}");
            }
            (
                WorkerExecutorError::OplogFailed {
                    agent_id,
                    failure: OplogFailure::Failed { details },
                },
                "corrupt" | "missing",
            ) => {
                assert_eq!(agent_id, &test_case.owned_agent_id.agent_id);
                assert!(details.contains("stream session payload"), "{details}");
                assert!(details.contains("oplog index 2"), "{details}");
                if failure == "missing" {
                    assert!(details.contains("is missing"), "{details}");
                }
            }
            _ => panic!("unexpected {failure} outcome: {error:?}"),
        }

        use crate::durable_host::durable_stream::SessionError;
        use crate::durable_host::durable_stream::metadata::ProducerMetadataKey;
        use crate::services::stream_session_index::StreamSessionIndexService;
        use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
        use crate::storage::keyvalue::{KeyValueStorageLabelledApi, KeyValueStorageNamespace};

        let kv = Arc::new(InMemoryKeyValueStorage::new());
        let fingerprint = session_key.callee_fingerprint;
        kv.with_entity("test", "corrupt", "metadata")
            .set_raw(
                KeyValueStorageNamespace::AgentDurableStreamSessionIndex {
                    owned_agent_id: test_case.owned_agent_id.clone(),
                    fingerprint,
                },
                "coverage",
                &[255],
            )
            .await
            .unwrap();
        let oplog_service = test_case.oplog_service();
        let index = StreamSessionIndexService::new(kv, Arc::downgrade(&oplog_service));
        let error = index
            .lookup_producer_metadata(
                &test_case.owned_agent_id,
                AgentMode::Durable,
                fingerprint,
                vec![ProducerMetadataKey::Global],
            )
            .await
            .err()
            .expect("scratch refolding must preserve the authoritative failure");
        let SessionError::Unreadable(error) = error else {
            panic!("scratch refolding lost the payload failure type: {error:?}");
        };
        assert_eq!(error.agent_id, test_case.owned_agent_id.agent_id);
        assert!(error.to_string().contains("oplog index 2"), "{error}");
        if failure == "corrupt" {
            assert!(
                error
                    .to_string()
                    .contains("unknown serialization version: 255"),
                "{error}"
            );
        }
        assert_eq!(
            matches!(
                WorkerExecutorError::from(error),
                WorkerExecutorError::RecoveryRequired { .. }
            ),
            failure == "unavailable"
        );
    }
    test_case.payload_unavailable = false;
    test_case
        .raw_payloads
        .lock()
        .unwrap()
        .push((payload_id, bytes));

    let status = calculate_last_known_status_for_existing_worker(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
    )
    .await
    .unwrap();

    assert_eq!(
        status
            .durable_stream_sessions
            .get(&session_key.idempotency_key)
            .unwrap()
            .prepared,
        Some(OplogIndex::from_u64(test_case.entries.len() as u64))
    );
}

#[test]
async fn incremental_fold_does_not_download_payload_reverted_in_later_chunk() {
    let mut test_case = TestCase::builder(1).build();
    let baseline = test_case.entries[0].expected_status.clone();
    let missing_payload = || OplogEntry::StreamSession {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        record: OplogPayload::External {
            payload_id: PayloadId::new(),
            md5_hash: vec![0; 16],
            cached: None,
        },
        summary: None,
        tool_contract: None,
    };
    test_case.entries.push(TestEntry {
        oplog_entry: missing_payload(),
        expected_status: baseline.clone(),
    });
    test_case.entries.push(TestEntry {
        oplog_entry: missing_payload(),
        expected_status: baseline.clone(),
    });
    test_case.entries.push(TestEntry {
        oplog_entry: OplogEntry::revert(
            OplogRegion {
                start: OplogIndex::from_u64(2),
                end: OplogIndex::from_u64(3),
            },
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
        expected_status: baseline.clone(),
    });

    let status = calculate_last_known_status_for_existing_worker(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        Some(baseline.clone()),
    )
    .await
    .expect("reverted external payloads must not be downloaded");

    assert!(status.durable_stream_sessions.iter().next().is_none());
    test_case.entries.pop();
    assert!(
        calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            Some(baseline),
        )
        .await
        .is_err(),
        "a missing retained payload must still fail reconstruction"
    );
}

#[test]
async fn inline_dns_decode_failure_names_the_agent_and_entry_without_panicking() {
    use crate::services::oplog::{OplogReadError, OplogReadSource, OplogRefusal};
    use crate::worker::state_actor::reconstructed_status;
    use golem_common::model::oplog::HostRequestNetworkDnsResolve;
    use golem_common::model::oplog::types::SerializableDnsRecordType;

    futures::stream::iter([true, false])
        .for_each(|bad_request| async move {
            let mut test_case = TestCase::builder(1).build();
            let mut start = OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                function_name: HostFunctionName::GolemNetworkDnsResolve,
                durable_function_type: DurableFunctionType::ReadRemote,
                request: Some(OplogPayload::Inline(Box::new(HostRequest::NetworkDnsResolve(
                    HostRequestNetworkDnsResolve {
                        name: "example.test".to_string(),
                        record_type: SerializableDnsRecordType::A,
                    },
                )))),
                parent_start_index: None,
                invocation_id: None,
                observational_owner: None,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            };
            if bad_request {
                let OplogEntry::Start { request, .. } = &mut start else {
                    unreachable!()
                };
                *request = Some(OplogPayload::SerializedInline {
                    bytes: vec![255],
                    cached: None,
                });
            }
            test_case.entries.push(TestEntry {
                oplog_entry: start,
                expected_status: AgentStatusRecord::default(),
            });
            if !bad_request {
                test_case.entries.push(TestEntry {
                    oplog_entry: OplogEntry::End {
                        timestamp: Timestamp::now_utc(),
                        start_index: OplogIndex::from_u64(2),
                        response: Some(OplogPayload::SerializedInline {
                            bytes: vec![255],
                            cached: None,
                        }),
                        forced_commit: false,
                        span_finished: None,
                        span_attributes: None,
                        tool_contract: None,
                    },
                    expected_status: AgentStatusRecord::default(),
                });
            }
            let status = calculate_last_known_status(
                &test_case,
                &test_case.owned_agent_id,
                AgentMode::Durable,
                None,
            )
            .await;
            let Err(OplogRefusal::Unreadable(error)) = reconstructed_status(status) else {
                panic!("expected the actor to refuse unreadable DNS history");
            };
            assert_eq!(error.agent_id, test_case.owned_agent_id.agent_id);
            assert_eq!(
                error.error,
                OplogReadError::Corruption {
                    source: OplogReadSource::Other("address lookup payload"),
                    detail: format!(
                        "failed to load payload at oplog index {}: unknown serialization version: 255",
                        if bad_request { 2 } else { 3 },
                    ),
                }
            );
        })
        .await;
}

/// The fold of a commit through an opened, buffered oplog and the read of the entries that a
/// revert keeps both refuse the last entry of `test_case` with `expected`, and add no entry.
async fn buffered_and_revert_reads_refuse_without_new_entries(
    test_case: &TestCase,
    expected: crate::services::oplog::OplogReadError,
) {
    use crate::services::oplog::{CommitLevel, gated_ephemeral_fixture};
    use crate::worker::status::hydrate_stream_session_payloads;

    let fixture = gated_ephemeral_fixture(100).await;
    fixture.archive.release(100);
    futures::stream::iter(&test_case.entries)
        .for_each(|entry| {
            let oplog = &fixture.oplog;
            async move {
                oplog.add(entry.oplog_entry.clone()).await.unwrap();
            }
        })
        .await;
    let sampled = fixture.oplog.current_oplog_index().await;
    let receipt = fixture.oplog.commit(CommitLevel::Always).await.unwrap();
    let (result, _, _) = fold_committed_status(
        test_case,
        &test_case.owned_agent_id,
        fixture.oplog.as_ref(),
        AgentMode::Ephemeral,
        CommitLevel::Always,
        sampled,
        test_case.entries[0].expected_status.clone(),
        receipt,
    )
    .await;
    let Err(super::StatusError::Unreadable(error)) = result else {
        panic!("expected the buffered fold to refuse the entry: {result:?}");
    };
    assert_eq!(error.agent_id, test_case.owned_agent_id.agent_id);
    assert_eq!(error.error, expected);
    assert_eq!(fixture.oplog.current_oplog_index().await, sampled);
    assert!(
        fixture
            .oplog
            .commit(CommitLevel::Always)
            .await
            .unwrap()
            .is_empty()
    );

    let mut retained = test_case
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            (
                OplogIndex::from_u64(index as u64 + 1),
                entry.oplog_entry.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let before = retained.clone();
    let Err(super::StatusError::Unreadable(error)) = hydrate_stream_session_payloads(
        test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        &DeletedRegions::default(),
        &mut retained,
    )
    .await
    else {
        panic!("expected the revert read to refuse the entry");
    };
    assert_eq!(error.error, expected);
    assert_eq!(retained, before);
    fixture.oplog.retire();
    fixture.oplog.closed().await.unwrap();
}

// --------------------------------------------------------------------------
// U2: Checkpoint state tracking — calculate_plugin_status
// --------------------------------------------------------------------------

#[test]
async fn in_flight_processor_checkpoint_without_delivery_is_not_a_status_baseline() {
    use crate::services::oplog::{OplogReadError, OplogReadSource};

    let mut test_case = TestCase::builder(1).build();
    let expected = test_case.entries[0].expected_status.clone();
    let installation_id = PluginInstallationId::new();
    let mut cached = expected.clone();
    cached.oplog_processor_checkpoints.insert(
        installation_id,
        OplogProcessorCheckpointState {
            target_agent_id: Some(test_case.owned_agent_id.agent_id),
            confirmed_up_to: OplogIndex::NONE,
            sending_up_to: OplogIndex::INITIAL,
            last_batch_start: OplogIndex::INITIAL,
            delivery: None,
        },
    );
    let read = |cached| {
        calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            cached,
        )
    };
    assert_eq!(read(Some(cached)).await.unwrap(), expected);

    test_case.entries.push(TestEntry {
        oplog_entry: OplogEntry::OplogProcessorCheckpoint {
            timestamp: Timestamp::now_utc(),
            installation_id,
            target_agent_id: test_case.owned_agent_id.agent_id,
            confirmed_up_to: OplogIndex::NONE,
            sending_up_to: OplogIndex::INITIAL,
            last_batch_start: OplogIndex::INITIAL,
            source_component_revision: ComponentRevision::INITIAL,
            delivery: None,
        },
        expected_status: expected,
    });
    let Err(super::StatusError::Unreadable(error)) = calculate_last_known_status(
        &test_case,
        &test_case.owned_agent_id,
        AgentMode::Durable,
        None,
    )
    .await
    else {
        panic!("expected a retained in-flight checkpoint without a delivery snapshot to fail");
    };
    assert_eq!(error.agent_id, test_case.owned_agent_id.agent_id);
    let expected_error = OplogReadError::Corruption {
        source: OplogReadSource::Other("oplog processor delivery"),
        detail: "in-flight checkpoint at oplog index 2 has no delivery snapshot".to_string(),
    };
    assert_eq!(error.error, expected_error);
    buffered_and_revert_reads_refuse_without_new_entries(&test_case, expected_error).await;
    let OplogEntry::OplogProcessorCheckpoint {
        confirmed_up_to, ..
    } = &mut test_case.entries[1].oplog_entry
    else {
        unreachable!()
    };
    *confirmed_up_to = OplogIndex::INITIAL;
    assert_eq!(
        calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            None,
        )
        .await
        .unwrap()
        .oplog_idx,
        OplogIndex::from_u64(2),
    );
}

#[test]
async fn unreadable_delivery_snapshots_refold_caches_and_fail_authoritative_history() {
    use crate::services::oplog::{OplogReadError, OplogReadSource};

    futures::stream::iter([
        (Vec::new(), "missing serialization version"),
        (vec![255], "unknown serialization version: 255"),
        (vec![1], "serialization version 1 is no longer supported"),
        (vec![2], "serialization version 2 is no longer supported"),
        (vec![3], "invalid data for serialization version 3"),
    ])
    .for_each(|(delivery, diagnostic)| async move {
        let mut test_case = TestCase::builder(0).build();
        let expected = test_case.entries.last().unwrap().expected_status.clone();
        let installation_id = PluginInstallationId::new();
        let mut cached = expected.clone();
        cached.oplog_processor_checkpoints.insert(
            installation_id,
            OplogProcessorCheckpointState {
                target_agent_id: Some(test_case.owned_agent_id.agent_id),
                confirmed_up_to: OplogIndex::NONE,
                sending_up_to: OplogIndex::INITIAL,
                last_batch_start: OplogIndex::INITIAL,
                delivery: Some(delivery.clone()),
            },
        );
        let rebuilt = calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            Some(cached),
        )
        .await
        .unwrap();
        assert_eq!(rebuilt, expected);

        test_case.entries.push(TestEntry {
            oplog_entry: OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id,
                target_agent_id: test_case.owned_agent_id.agent_id,
                confirmed_up_to: OplogIndex::NONE,
                sending_up_to: OplogIndex::INITIAL,
                last_batch_start: OplogIndex::INITIAL,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: Some(delivery),
            },
            expected_status: expected,
        });
        let error = calculate_last_known_status_for_existing_worker(
            &test_case,
            &test_case.owned_agent_id,
            AgentMode::Durable,
            None,
        )
        .await
        .unwrap_err();
        let super::StatusError::Unreadable(error) = error else {
            panic!("expected unreadable history, got {error:?}");
        };
        assert_eq!(error.agent_id, test_case.owned_agent_id.agent_id);
        let expected_error = OplogReadError::Corruption {
            source: OplogReadSource::Other("oplog processor delivery"),
            detail: format!("failed to decode delivery at oplog index 2: {diagnostic}"),
        };
        assert_eq!(error.error, expected_error);
        buffered_and_revert_reads_refuse_without_new_entries(&test_case, expected_error).await;
    })
    .await;
}

#[test]
fn checkpoint_latest_per_grant_id_wins() {
    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 11);
    let active_plugins = HashSet::from([grant_id]);
    let deleted_regions = DeletedRegions::default();

    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                target_agent_id: target,
                confirmed_up_to: OplogIndex::from_u64(5),
                sending_up_to: OplogIndex::from_u64(10),
                last_batch_start: OplogIndex::NONE,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                target_agent_id: target,
                confirmed_up_to: OplogIndex::from_u64(10),
                sending_up_to: OplogIndex::from_u64(20),
                last_batch_start: OplogIndex::NONE,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
    ]);

    let result =
        calculate_plugin_status(active_plugins, HashMap::new(), &deleted_regions, &entries).1;

    assert_eq!(result.len(), 1);
    let state = result.get(&grant_id).unwrap();
    assert_eq!(state.confirmed_up_to, OplogIndex::from_u64(10));
    assert_eq!(state.sending_up_to, OplogIndex::from_u64(20));
    assert_eq!(state.target_agent_id, Some(target));
}

#[test]
fn checkpoint_different_plugins_tracked_independently() {
    let grant_id_a = PluginInstallationId::new();
    let grant_id_b = PluginInstallationId::new();
    let target_a = AgentId::from_parts(7, 12);
    let target_b = AgentId::from_parts(7, 13);
    let active_plugins = HashSet::from([grant_id_a, grant_id_b]);
    let deleted_regions = DeletedRegions::default();

    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id_a,
                target_agent_id: target_a,
                confirmed_up_to: OplogIndex::from_u64(5),
                sending_up_to: OplogIndex::from_u64(10),
                last_batch_start: OplogIndex::NONE,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id_b,
                target_agent_id: target_b,
                confirmed_up_to: OplogIndex::from_u64(3),
                sending_up_to: OplogIndex::from_u64(7),
                last_batch_start: OplogIndex::NONE,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
    ]);

    let result =
        calculate_plugin_status(active_plugins, HashMap::new(), &deleted_regions, &entries).1;

    assert_eq!(result.len(), 2);

    let state_a = result.get(&grant_id_a).unwrap();
    assert_eq!(state_a.confirmed_up_to, OplogIndex::from_u64(5));
    assert_eq!(state_a.target_agent_id, Some(target_a));

    let state_b = result.get(&grant_id_b).unwrap();
    assert_eq!(state_b.confirmed_up_to, OplogIndex::from_u64(3));
    assert_eq!(state_b.target_agent_id, Some(target_b));
}

#[test]
fn checkpoint_target_agent_id_preserved() {
    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 14);
    let active_plugins = HashSet::from([grant_id]);
    let deleted_regions = DeletedRegions::default();

    let entries = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::OplogProcessorCheckpoint {
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
            target_agent_id: target,
            confirmed_up_to: OplogIndex::from_u64(5),
            sending_up_to: OplogIndex::from_u64(5),
            last_batch_start: OplogIndex::NONE,
            source_component_revision: ComponentRevision::INITIAL,
            delivery: None,
        },
    )]);

    let result =
        calculate_plugin_status(active_plugins, HashMap::new(), &deleted_regions, &entries).1;

    let state = result.get(&grant_id).unwrap();
    assert_eq!(state.target_agent_id, Some(target));
}

// --------------------------------------------------------------------------
// U3: Checkpoint cleanup — deactivated plugins evicted, in-flight retained
// --------------------------------------------------------------------------

#[test]
fn deactivated_plugin_evicted_from_checkpoints() {
    let grant_id = PluginInstallationId::new();
    // Plugin is no longer active
    let active_plugins = HashSet::new();
    let deleted_regions = DeletedRegions::default();

    // Pre-seed with a checkpoint that is fully confirmed (not in-flight)
    let initial = HashMap::from([(
        grant_id,
        OplogProcessorCheckpointState {
            target_agent_id: Some(AgentId::from_parts(7, 15)),
            confirmed_up_to: OplogIndex::from_u64(10),
            sending_up_to: OplogIndex::from_u64(10),
            last_batch_start: OplogIndex::NONE,
            delivery: None,
        },
    )]);

    let entries = BTreeMap::new();
    let result = calculate_plugin_status(active_plugins, initial, &deleted_regions, &entries).1;

    assert!(
        !result.contains_key(&grant_id),
        "Deactivated plugin with no in-flight batch should be evicted"
    );
}

#[test]
fn deactivated_plugin_retained_when_in_flight() {
    let grant_id = PluginInstallationId::new();
    // Plugin is no longer active
    let active_plugins = HashSet::new();
    let deleted_regions = DeletedRegions::default();

    // Pre-seed with a checkpoint that has in-flight batch (sending_up_to > confirmed_up_to)
    let initial = HashMap::from([(
        grant_id,
        OplogProcessorCheckpointState {
            target_agent_id: Some(AgentId::from_parts(7, 16)),
            confirmed_up_to: OplogIndex::from_u64(5),
            sending_up_to: OplogIndex::from_u64(15),
            last_batch_start: OplogIndex::NONE,
            delivery: None,
        },
    )]);

    let entries = BTreeMap::new();
    let result = calculate_plugin_status(active_plugins, initial, &deleted_regions, &entries).1;

    assert!(
        result.contains_key(&grant_id),
        "Deactivated plugin with in-flight batch should be retained"
    );
    let state = result.get(&grant_id).unwrap();
    assert_eq!(state.confirmed_up_to, OplogIndex::from_u64(5));
    assert_eq!(state.sending_up_to, OplogIndex::from_u64(15));
}

#[test]
fn successful_update_drops_old_grant_retains_new() {
    let old_grant = PluginInstallationId::new();
    let new_grant = PluginInstallationId::new();
    let deleted_regions = DeletedRegions::default();
    // Before SuccessfulUpdate, only old_grant is active
    let active_plugins = HashSet::from([old_grant]);

    // Pre-seed old checkpoint
    let initial = HashMap::from([(
        old_grant,
        OplogProcessorCheckpointState {
            target_agent_id: Some(AgentId::from_parts(7, 17)),
            confirmed_up_to: OplogIndex::from_u64(10),
            sending_up_to: OplogIndex::from_u64(10),
            last_batch_start: OplogIndex::NONE,
            delivery: None,
        },
    )]);

    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(11),
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::now_utc(),
                target_revision: ComponentRevision::new(2).unwrap(),
                new_component_size: 200,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::from([new_grant]),
                snapshot_assisted_details: None,
                bootstrap: None,
            },
        ),
        (
            OplogIndex::from_u64(12),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: new_grant,
                target_agent_id: AgentId::from_parts(7, 18),
                confirmed_up_to: OplogIndex::from_u64(12),
                sending_up_to: OplogIndex::from_u64(12),
                last_batch_start: OplogIndex::NONE,
                source_component_revision: ComponentRevision::new(2).unwrap(),
                delivery: None,
            },
        ),
    ]);

    let result = calculate_plugin_status(active_plugins, initial, &deleted_regions, &entries).1;

    assert!(
        !result.contains_key(&old_grant),
        "Old grant should be dropped after SuccessfulUpdate with different active set"
    );
    assert!(
        result.contains_key(&new_grant),
        "New grant should be present"
    );
}

// --------------------------------------------------------------------------
// U4: Activation initialization — ActivatePlugin seeds checkpoint
// --------------------------------------------------------------------------

#[test]
fn activate_plugin_initializes_checkpoint() {
    let grant_id = PluginInstallationId::new();
    let active_plugins = HashSet::from([grant_id]);
    let deleted_regions = DeletedRegions::default();

    let activation_index = OplogIndex::from_u64(5);
    let entries = BTreeMap::from([(
        activation_index,
        OplogEntry::ActivatePlugin {
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
        },
    )]);

    let result =
        calculate_plugin_status(active_plugins, HashMap::new(), &deleted_regions, &entries).1;

    assert_eq!(result.len(), 1);
    let state = result.get(&grant_id).unwrap();
    assert_eq!(
        state.confirmed_up_to, activation_index,
        "confirmed_up_to should be set to the activation index"
    );
    assert_eq!(
        state.sending_up_to, activation_index,
        "sending_up_to should be set to the activation index"
    );
    assert_eq!(
        state.target_agent_id, None,
        "target_agent_id should be None for freshly activated plugin"
    );
}

#[test]
fn activate_plugin_does_not_overwrite_existing_checkpoint() {
    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 19);
    let active_plugins = HashSet::from([grant_id]);
    let deleted_regions = DeletedRegions::default();

    // Pre-seed with an existing checkpoint
    let initial = HashMap::from([(
        grant_id,
        OplogProcessorCheckpointState {
            target_agent_id: Some(target),
            confirmed_up_to: OplogIndex::from_u64(3),
            sending_up_to: OplogIndex::from_u64(8),
            last_batch_start: OplogIndex::NONE,
            delivery: None,
        },
    )]);

    let entries = BTreeMap::from([(
        OplogIndex::from_u64(10),
        OplogEntry::ActivatePlugin {
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
        },
    )]);

    let result = calculate_plugin_status(active_plugins, initial, &deleted_regions, &entries).1;

    let state = result.get(&grant_id).unwrap();
    assert_eq!(
        state.target_agent_id,
        Some(target),
        "ActivatePlugin should not overwrite existing checkpoint (or_insert semantics)"
    );
    assert_eq!(state.confirmed_up_to, OplogIndex::from_u64(3));
    assert_eq!(state.sending_up_to, OplogIndex::from_u64(8));
}

/// A fold of the oplog processor checkpoints in chunks of any size, and a fold from a status
/// baseline at any index, give the result of a fold of the whole oplog. After a deactivation, a
/// confirmation of the last entries in flight and a new activation, the state starts at the new
/// activation.
#[test]
fn oplog_processor_checkpoints_fold_to_one_result_from_every_baseline_and_in_every_chunk_size() {
    fn fold(
        baseline: AgentStatusRecord,
        entries: BTreeMap<OplogIndex, OplogEntry>,
    ) -> AgentStatusRecord {
        super::update_status_with_precomputed_regions(
            AgentMode::Durable,
            baseline,
            entries,
            &RetryConfig::default(),
            regions_without_updates(DeletedRegions::new()),
            std::collections::VecDeque::new(),
        )
        .unwrap()
    }

    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 20);
    let test_case = TestCase::builder(0).build();
    let mut create = test_case.entries[0].oplog_entry.clone();
    let OplogEntry::Create { parameters, .. } = &mut create else {
        unreachable!()
    };
    parameters.initial_active_plugins.insert(grant_id);

    let entries = BTreeMap::from([
        (OplogIndex::INITIAL, create),
        (
            OplogIndex::from_u64(2),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                target_agent_id: target,
                confirmed_up_to: OplogIndex::INITIAL,
                sending_up_to: OplogIndex::from_u64(4),
                last_batch_start: OplogIndex::INITIAL,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::DeactivatePlugin {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
        (
            OplogIndex::from_u64(4),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                target_agent_id: target,
                confirmed_up_to: OplogIndex::from_u64(4),
                sending_up_to: OplogIndex::from_u64(4),
                last_batch_start: OplogIndex::INITIAL,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
        (
            OplogIndex::from_u64(5),
            OplogEntry::ActivatePlugin {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
    ]);

    let whole = fold(AgentStatusRecord::default(), entries.clone());
    let pairs: Vec<_> = entries.clone().into_iter().collect();
    (1..=pairs.len()).for_each(|chunk_size| {
        let chunked = pairs
            .chunks(chunk_size)
            .fold(AgentStatusRecord::default(), |status, chunk| {
                fold(status, chunk.iter().cloned().collect())
            });
        assert_eq!(chunked, whole, "chunk size {chunk_size}");
    });
    entries.keys().for_each(|at| {
        let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) = entries
            .clone()
            .into_iter()
            .partition(|(index, _)| index <= at);
        let baseline = fold(AgentStatusRecord::default(), before);
        assert_eq!(fold(baseline, after), whole, "baseline at {at}");
    });
    let activation = OplogIndex::from_u64(5);
    assert_eq!(
        whole.oplog_processor_checkpoints.get(&grant_id),
        Some(&OplogProcessorCheckpointState {
            target_agent_id: None,
            confirmed_up_to: activation,
            sending_up_to: activation,
            last_batch_start: activation,
            delivery: None,
        })
    );
}

/// A checkpoint that confirms the last entries in flight of a plugin that is not active drops
/// the state of the plugin, so that a later activation starts a fresh state.
#[test]
fn a_confirmed_checkpoint_of_an_inactive_plugin_drops_its_state() {
    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 21);
    let in_flight = HashMap::from([(
        grant_id,
        OplogProcessorCheckpointState {
            target_agent_id: Some(target),
            confirmed_up_to: OplogIndex::from_u64(1),
            sending_up_to: OplogIndex::from_u64(4),
            last_batch_start: OplogIndex::from_u64(1),
            delivery: None,
        },
    )]);
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(5),
        OplogEntry::OplogProcessorCheckpoint {
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
            target_agent_id: target,
            confirmed_up_to: OplogIndex::from_u64(4),
            sending_up_to: OplogIndex::from_u64(4),
            last_batch_start: OplogIndex::from_u64(1),
            source_component_revision: ComponentRevision::INITIAL,
            delivery: None,
        },
    )]);

    let result = calculate_plugin_status(
        HashSet::new(),
        in_flight,
        &DeletedRegions::default(),
        &entries,
    )
    .1;

    assert_eq!(result, HashMap::new());
}

/// A second activation of an active plugin that has nothing in flight keeps the progress of the
/// plugin.
#[test]
fn a_second_activation_keeps_the_progress_of_an_active_plugin() {
    let grant_id = PluginInstallationId::new();
    let progress = OplogProcessorCheckpointState {
        target_agent_id: Some(AgentId::from_parts(7, 22)),
        confirmed_up_to: OplogIndex::from_u64(6),
        sending_up_to: OplogIndex::from_u64(6),
        last_batch_start: OplogIndex::from_u64(3),
        delivery: None,
    };
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(10),
        OplogEntry::ActivatePlugin {
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
        },
    )]);

    let (_, result) = calculate_plugin_status(
        HashSet::from([grant_id]),
        HashMap::from([(grant_id, progress.clone())]),
        &DeletedRegions::default(),
        &entries,
    );

    assert_eq!(result, HashMap::from([(grant_id, progress)]));
}

/// A successful update keeps the progress of a plugin that stays active in the new revision,
/// and gives a fresh state at the update to a plugin that the new revision adds.
#[test]
fn a_successful_update_keeps_the_progress_of_a_plugin_that_stays_active() {
    let staying = PluginInstallationId::new();
    let added = PluginInstallationId::new();
    let progress = OplogProcessorCheckpointState {
        target_agent_id: Some(AgentId::from_parts(7, 23)),
        confirmed_up_to: OplogIndex::from_u64(6),
        sending_up_to: OplogIndex::from_u64(6),
        last_batch_start: OplogIndex::from_u64(3),
        delivery: None,
    };
    let update = OplogIndex::from_u64(10);
    let entries = BTreeMap::from([(
        update,
        OplogEntry::successful_update(
            ComponentRevision::new(2).unwrap(),
            200,
            None,
            HashSet::from([staying, added]),
            None,
            None,
        ),
    )]);

    let (active, result) = calculate_plugin_status(
        HashSet::from([staying]),
        HashMap::from([(staying, progress.clone())]),
        &DeletedRegions::default(),
        &entries,
    );

    assert_eq!(active, HashSet::from([staying, added]));
    assert_eq!(
        result,
        HashMap::from([
            (staying, progress),
            (
                added,
                OplogProcessorCheckpointState {
                    target_agent_id: None,
                    confirmed_up_to: update,
                    sending_up_to: update,
                    last_batch_start: update,
                    delivery: None,
                },
            ),
        ])
    );
}

/// The `Create` entry of an agent whose initial active plugins are `initial_active_plugins`.
fn create_with_plugins(initial_active_plugins: HashSet<PluginInstallationId>) -> OplogEntry {
    let mut create = TestCase::builder(0).build().entries[0].oplog_entry.clone();
    let OplogEntry::Create { parameters, .. } = &mut create else {
        unreachable!()
    };
    parameters.initial_active_plugins = initial_active_plugins;
    create
}

/// A `Create` gives the initial active plugins of the agent.
#[test]
fn a_create_gives_the_initial_active_plugins() {
    let grant_id = PluginInstallationId::new();
    let entries = BTreeMap::from([(
        OplogIndex::INITIAL,
        create_with_plugins(HashSet::from([grant_id])),
    )]);

    assert_eq!(
        calculate_plugin_status(
            HashSet::new(),
            HashMap::new(),
            &DeletedRegions::default(),
            &entries
        ),
        (HashSet::from([grant_id]), HashMap::new())
    );
}

/// A deactivation of a plugin that has entries in flight keeps the checkpoint state of the
/// plugin, so that the processor can confirm the entries in flight.
#[test]
fn a_deactivation_keeps_the_checkpoint_state_of_a_plugin_with_entries_in_flight() {
    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 24);
    let entries = BTreeMap::from([
        (
            OplogIndex::INITIAL,
            create_with_plugins(HashSet::from([grant_id])),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                target_agent_id: target,
                confirmed_up_to: OplogIndex::INITIAL,
                sending_up_to: OplogIndex::from_u64(4),
                last_batch_start: OplogIndex::INITIAL,
                source_component_revision: ComponentRevision::INITIAL,
                delivery: None,
            },
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::DeactivatePlugin {
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
            },
        ),
    ]);

    assert_eq!(
        calculate_plugin_status(
            HashSet::new(),
            HashMap::new(),
            &DeletedRegions::default(),
            &entries
        ),
        (
            HashSet::new(),
            HashMap::from([(
                grant_id,
                OplogProcessorCheckpointState {
                    target_agent_id: Some(target),
                    confirmed_up_to: OplogIndex::INITIAL,
                    sending_up_to: OplogIndex::from_u64(4),
                    last_batch_start: OplogIndex::INITIAL,
                    delivery: None,
                },
            )])
        )
    );
}

/// A checkpoint entry gives every field of the checkpoint state, also the start of the last
/// batch and the pending delivery.
#[test]
fn a_checkpoint_entry_gives_every_field_of_the_checkpoint_state() {
    let grant_id = PluginInstallationId::new();
    let target = AgentId::from_parts(7, 25);
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(12),
        OplogEntry::OplogProcessorCheckpoint {
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
            target_agent_id: target,
            confirmed_up_to: OplogIndex::from_u64(10),
            sending_up_to: OplogIndex::from_u64(11),
            last_batch_start: OplogIndex::from_u64(7),
            source_component_revision: ComponentRevision::INITIAL,
            delivery: Some(vec![1, 2, 3]),
        },
    )]);

    let (_, result) = calculate_plugin_status(
        HashSet::from([grant_id]),
        HashMap::new(),
        &DeletedRegions::default(),
        &entries,
    );

    assert_eq!(
        result,
        HashMap::from([(
            grant_id,
            OplogProcessorCheckpointState {
                target_agent_id: Some(target),
                confirmed_up_to: OplogIndex::from_u64(10),
                sending_up_to: OplogIndex::from_u64(11),
                last_batch_start: OplogIndex::from_u64(7),
                delivery: Some(vec![1, 2, 3]),
            },
        )])
    );
}

/// The fold does not apply an activation in a deleted region, as replay does not. The same
/// activation outside the deleted region is applied.
#[test]
fn an_activation_in_a_deleted_region_is_not_applied() {
    let grant_id = PluginInstallationId::new();
    let activation = OplogIndex::from_u64(5);
    let entries = BTreeMap::from([(
        activation,
        OplogEntry::ActivatePlugin {
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            timestamp: Timestamp::now_utc(),
            installation_id: grant_id,
        },
    )]);
    let activated = (
        HashSet::from([grant_id]),
        HashMap::from([(
            grant_id,
            OplogProcessorCheckpointState {
                target_agent_id: None,
                confirmed_up_to: activation,
                sending_up_to: activation,
                last_batch_start: activation,
                delivery: None,
            },
        )]),
    );

    [
        (
            DeletedRegions::from_regions([OplogRegion::from_index_range(
                OplogIndex::from_u64(4)..=OplogIndex::from_u64(6),
            )]),
            (HashSet::new(), HashMap::new()),
        ),
        (
            DeletedRegions::from_regions([OplogRegion::from_index_range(
                OplogIndex::from_u64(6)..=OplogIndex::from_u64(8),
            )]),
            activated,
        ),
    ]
    .into_iter()
    .for_each(|(deleted_regions, expected)| {
        assert_eq!(
            calculate_plugin_status(HashSet::new(), HashMap::new(), &deleted_regions, &entries),
            expected,
            "deleted regions {deleted_regions:?}"
        );
    });
}

#[test]
fn deactivate_then_reactivate_seeds_new_checkpoint() {
    let grant_id = PluginInstallationId::new();
    let active_plugins = HashSet::from([grant_id]);
    let deleted_regions = DeletedRegions::default();

    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(3),
            OplogEntry::ActivatePlugin {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
        (
            OplogIndex::from_u64(7),
            OplogEntry::DeactivatePlugin {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
        (
            OplogIndex::from_u64(10),
            OplogEntry::ActivatePlugin {
                timestamp: Timestamp::now_utc(),
                installation_id: grant_id,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
    ]);

    let result =
        calculate_plugin_status(active_plugins, HashMap::new(), &deleted_regions, &entries).1;

    let state = result.get(&grant_id).unwrap();
    assert_eq!(
        state.confirmed_up_to,
        OplogIndex::from_u64(10),
        "After deactivate+reactivate, checkpoint should be seeded at new activation index"
    );
    assert_eq!(state.sending_up_to, OplogIndex::from_u64(10));
    assert_eq!(state.target_agent_id, None);
}

#[test]
fn card_revoked_entry_is_recorded_in_status() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::CardRevoked {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            queued_event_index: OplogIndex::from_u64(1),
            card_id,
            wallet_generation: 1,
        },
    )]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.revoked_cards.contains(&card_id));
}

fn test_card(card_id: golem_common::model::card::CardId) -> golem_common::model::card::Card {
    golem_common::model::card::Card {
        card_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    }
}

#[test]
fn card_event_queued_revoke_is_pending() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(card_id))),
    )]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert_eq!(
        status.pending_card_events[0].oplog_index,
        OplogIndex::from_u64(1)
    );
    assert_eq!(
        status.pending_card_events[0].event,
        QueuedCardEvent::revoke(card_id)
    );
}

#[test]
fn card_revoked_removes_pending_revoke_and_records_revoked_card() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(card_id))),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_revoked(None, OplogIndex::from_u64(1), card_id, 1),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
    assert!(status.revoked_cards.contains(&card_id));
}

#[test]
fn card_revoked_cascade_records_every_revoked_card() {
    let first_card_id = golem_common::model::card::CardId::new();
    let second_card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::CardRevokedCascade {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            revoked_card_ids: vec![first_card_id, second_card_id],
            affected_wallets: Vec::new(),
            local_wallet_generation: 1,
        },
    )]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.revoked_cards.contains(&first_card_id));
    assert!(status.revoked_cards.contains(&second_card_id));
}

#[test]
fn installing_reused_card_id_clears_prior_revocation_status() {
    let card_id = golem_common::model::card::CardId::new();
    let revoked = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::CardRevokedCascade {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            revoked_card_ids: vec![card_id],
            affected_wallets: Vec::new(),
            local_wallet_generation: 1,
        },
    )]);
    let status_after_revoke = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        revoked,
        &RetryConfig::default(),
    )
    .unwrap();
    assert!(status_after_revoke.revoked_cards.contains(&card_id));

    let installed = BTreeMap::from([(
        OplogIndex::from_u64(2),
        OplogEntry::card_installed(None, None, Box::new(test_card(card_id).into()), 2),
    )]);
    let status_after_install = update_status_with_new_entries(
        AgentMode::Durable,
        status_after_revoke,
        installed,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(
        !status_after_install.revoked_cards.contains(&card_id),
        "a successful installation of a new live card incarnation must permit a later revocation to be queued for that card ID"
    );
}

#[test]
fn card_revoked_cascade_completes_every_matching_pending_revoke() {
    let first_card_id = golem_common::model::card::CardId::new();
    let second_card_id = golem_common::model::card::CardId::new();
    let unrelated_card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(first_card_id))),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(second_card_id))),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::revoke(unrelated_card_id)),
            ),
        ),
        (
            OplogIndex::from_u64(4),
            OplogEntry::CardRevokedCascade {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                revoked_card_ids: vec![first_card_id, second_card_id],
                affected_wallets: Vec::new(),
                local_wallet_generation: 1,
            },
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert_eq!(
        status.pending_card_events[0].event,
        QueuedCardEvent::revoke(unrelated_card_id)
    );
    assert!(status.revoked_cards.contains(&first_card_id));
    assert!(status.revoked_cards.contains(&second_card_id));
}

#[test]
fn reverted_card_revoked_cascade_still_records_revoked_cards() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::CardRevokedCascade {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                revoked_card_ids: vec![card_id],
                affected_wallets: Vec::new(),
                local_wallet_generation: 1,
            },
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(1),
                    end: OplogIndex::from_u64(1),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.revoked_cards.contains(&card_id));
}

#[test]
fn card_transfer_confirmed_removes_only_the_matching_pending_transfer() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let transferred_card = test_card(golem_common::model::card::CardId::new());
    let pending_card = test_card(golem_common::model::card::CardId::new());
    let completed_transfer_id = uuid::Uuid::new_v4();
    let pending_transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 21),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started(
                    completed_transfer_id,
                    transferred_card.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started(
                    pending_transfer_id,
                    pending_card.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::card_transfer_confirmed(
                None,
                completed_transfer_id,
                transferred_card.card_id,
                transferred_card.card_id,
                target_holder.clone(),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert_eq!(
        status.pending_card_events[0].oplog_index,
        OplogIndex::from_u64(2)
    );
    assert!(matches!(
        &status.pending_card_events[0].event,
        QueuedCardEvent::TransferStarted(event)
            if event.transfer_id == pending_transfer_id
                && event.card_id == pending_card.card_id
                && event.card.as_ref() == Some(&pending_card.clone().into())
                && event.target_holder == target_holder
    ));
}

#[test]
fn polymorphic_transfer_confirmation_matches_source_and_installed_child_ids() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let source_card_id = golem_common::model::card::CardId::new();
    let installed_child = test_card(golem_common::model::card::CardId::new());
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 22),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    source_card_id,
                    installed_child.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transfer_confirmed(
                None,
                transfer_id,
                source_card_id,
                installed_child.card_id,
                target_holder,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
}

#[test]
fn source_card_transfer_records_fold_across_a_cached_baseline() {
    use golem_common::model::Timestamp;
    use golem_common::model::card::{
        AgentCardHolder, CardHolder, SourceCardTransferConfirmed, SourceCardTransferRecords,
        SourceCardTransferStarted, SourceCardTransferState, StoredCard,
    };

    let holder = |name: &str| {
        CardHolder::Agent(AgentCardHolder {
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            agent_id: crate::test_agent_id(name),
        })
    };
    let source_holder = holder("source");
    let target_holder = holder("target");
    let source_card_id = golem_common::model::card::CardId::new();
    let child = StoredCard::from(test_card(golem_common::model::card::CardId::new()));
    let unrelated = StoredCard::from(test_card(golem_common::model::card::CardId::new()));
    let transfer_id = uuid::Uuid::new_v4();
    let derived = |card: &StoredCard, transfer_id| OplogEntry::CardDerived {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        card: Box::new(card.clone()),
        wallet_generation: 0,
        transfer_id,
    };
    let queued = OplogEntry::card_event_queued(
        None,
        Box::new(QueuedCardEvent::transfer_started_with_source(
            transfer_id,
            source_card_id,
            child.clone(),
            target_holder.clone(),
        )),
    );

    // The baseline ends between the derived child and the queued retry payload, so the tail
    // fold must attach the later records to the transfer that the baseline already holds.
    let baseline = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        BTreeMap::from([
            (OplogIndex::from_u64(1), derived(&unrelated, None)),
            (OplogIndex::from_u64(2), derived(&child, Some(transfer_id))),
        ]),
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(baseline.source_card_transfers.iter().count(), 1);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        baseline,
        BTreeMap::from([
            (OplogIndex::from_u64(3), queued.clone()),
            (
                OplogIndex::from_u64(4),
                OplogEntry::card_transfer_started(
                    None,
                    transfer_id,
                    source_card_id,
                    source_holder.clone(),
                    target_holder.clone(),
                    1,
                ),
            ),
            // An equal second record of a kind is not a conflict.
            (OplogIndex::from_u64(5), queued),
            (
                OplogIndex::from_u64(6),
                OplogEntry::card_transfer_confirmed(
                    None,
                    transfer_id,
                    source_card_id,
                    child.card_id(),
                    target_holder.clone(),
                ),
            ),
        ]),
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(
        status.source_card_transfers.get(&transfer_id),
        Some(&SourceCardTransferState::Recorded(
            SourceCardTransferRecords {
                derived_card: Some(child.clone()),
                queued: Some(golem_common::base_model::oplog::QueuedCardEventTransfer {
                    transfer_id,
                    card_id: source_card_id,
                    card: Some(child.clone()),
                    target_holder: target_holder.clone(),
                }),
                started: Some(SourceCardTransferStarted {
                    card_id: source_card_id,
                    source_holder,
                    target_holder: target_holder.clone(),
                }),
                confirmed: Some(SourceCardTransferConfirmed {
                    source_card_id,
                    installed_card_id: child.card_id(),
                    target_holder,
                }),
            }
        ))
    );
    assert_eq!(status.source_card_transfers.iter().count(), 1);
    assert!(status.pending_card_events.is_empty());
}

#[test]
fn source_card_transfer_with_two_distinct_records_of_a_kind_stays_in_conflict() {
    use golem_common::model::card::{AgentCardHolder, CardHolder, SourceCardTransferState};

    let holder = |name: &str| {
        CardHolder::Agent(AgentCardHolder {
            environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
            agent_id: crate::test_agent_id(name),
        })
    };
    let target_holder = holder("target");
    let source_card_id = golem_common::model::card::CardId::new();
    let card = test_card(source_card_id);
    let transfer_id = uuid::Uuid::new_v4();
    let queued = |target_holder: &CardHolder| {
        OplogEntry::card_event_queued(
            None,
            Box::new(QueuedCardEvent::transfer_started_with_source(
                transfer_id,
                source_card_id,
                card.clone(),
                target_holder.clone(),
            )),
        )
    };

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        BTreeMap::from([
            (OplogIndex::from_u64(1), queued(&target_holder)),
            (OplogIndex::from_u64(2), queued(&holder("other-target"))),
            (
                OplogIndex::from_u64(3),
                OplogEntry::card_transfer_started(
                    None,
                    transfer_id,
                    source_card_id,
                    holder("source"),
                    target_holder,
                    1,
                ),
            ),
        ]),
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(
        status.source_card_transfers.get(&transfer_id),
        Some(&SourceCardTransferState::Conflict)
    );
}

#[test]
fn polymorphic_transfer_confirmation_with_conflicting_source_keeps_pending_intent() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let source_card_id = golem_common::model::card::CardId::new();
    let installed_child = test_card(golem_common::model::card::CardId::new());
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 23),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    source_card_id,
                    installed_child.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transfer_confirmed(
                None,
                transfer_id,
                golem_common::model::card::CardId::new(),
                installed_child.card_id,
                target_holder,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
}

#[test]
fn received_card_transfer_is_reconstructed_as_a_distinct_target_receipt() {
    let card = test_card(golem_common::model::card::CardId::new());
    let stored_card = golem_common::model::card::StoredCard::from(card.clone());
    let transfer_id = uuid::Uuid::new_v4();
    let source_card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::card_event_queued(
            None,
            Box::new(QueuedCardEvent::transfer_received(
                transfer_id,
                source_card_id,
                card.clone(),
            )),
        ),
    )]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert!(matches!(
        &status.pending_card_events[0].event,
        QueuedCardEvent::TransferReceived(receipt)
            if receipt.transfer_id == transfer_id
                && receipt.source_card_id == source_card_id
                && receipt.card_id == card.card_id
                && receipt.card.as_ref() == Some(&stored_card)
    ));
    assert!(matches!(
        status.received_card_transfers.get(&transfer_id),
        Some(ReceivedCardTransferState::Received {
            source_card_id: recorded_source_card_id,
            card: recorded_card,
        }) if *recorded_source_card_id == source_card_id && recorded_card == &stored_card
    ));
}

#[test]
fn received_card_transfer_index_is_sticky_across_skipped_and_deleted_regions() {
    let card = test_card(golem_common::model::card::CardId::new());
    let source_card_id = golem_common::model::card::CardId::new();
    let skipped_transfer_id = uuid::Uuid::new_v4();
    let deleted_transfer_id = uuid::Uuid::new_v4();
    let skipped_index = OplogIndex::from_u64(2);
    let deleted_index = OplogIndex::from_u64(10);
    let mut entries = snapshot_based_update_with_outcome(successful_snapshot_based_update(None));
    entries.extend([
        (
            skipped_index,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    skipped_transfer_id,
                    source_card_id,
                    card.clone(),
                )),
            ),
        ),
        (
            deleted_index,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    deleted_transfer_id,
                    source_card_id,
                    card.clone(),
                )),
            ),
        ),
        (
            deleted_index.next(),
            OplogEntry::revert(
                OplogRegion::from_range(10..=10),
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.skipped_regions.is_in_deleted_region(skipped_index));
    assert!(!status.deleted_regions.is_in_deleted_region(skipped_index));
    assert!(status.deleted_regions.is_in_deleted_region(deleted_index));
    for transfer_id in [skipped_transfer_id, deleted_transfer_id] {
        assert!(matches!(
            status.received_card_transfers.get(&transfer_id),
            Some(ReceivedCardTransferState::Received {
                source_card_id: recorded_source_card_id,
                card: recorded_card,
            }) if *recorded_source_card_id == source_card_id
                && recorded_card == &card.clone().into()
        ));
    }
}

#[test]
fn target_card_transferred_clears_only_its_matching_receipt() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let card = test_card(golem_common::model::card::CardId::new());
    let source_card_id = golem_common::model::card::CardId::new();
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 24),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    transfer_id,
                    source_card_id,
                    card.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transferred(
                None,
                transfer_id,
                source_card_id,
                card.card_id,
                target_holder,
                Box::new(card.into()),
                7,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
}

#[test]
fn target_card_transferred_with_conflicting_source_keeps_the_receipt() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let card = test_card(golem_common::model::card::CardId::new());
    let source_card_id = golem_common::model::card::CardId::new();
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 25),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    transfer_id,
                    source_card_id,
                    card.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transferred(
                None,
                transfer_id,
                golem_common::model::card::CardId::new(),
                card.card_id,
                target_holder,
                Box::new(card.clone().into()),
                7,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert!(matches!(
        &status.pending_card_events[0].event,
        QueuedCardEvent::TransferReceived(receipt)
            if receipt.transfer_id == transfer_id
                && receipt.source_card_id == source_card_id
                && receipt.card.as_ref() == Some(&card.into())
    ));
}

#[test]
fn card_transfer_confirmed_with_conflicting_source_card_keeps_pending_transfer() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let pending_card = test_card(golem_common::model::card::CardId::new());
    let conflicting_card = test_card(golem_common::model::card::CardId::new());
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 26),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started(
                    transfer_id,
                    pending_card.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transfer_confirmed(
                None,
                transfer_id,
                conflicting_card.card_id,
                conflicting_card.card_id,
                target_holder,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert!(matches!(
        &status.pending_card_events[0].event,
        QueuedCardEvent::TransferStarted(event)
            if event.transfer_id == transfer_id
                && event.card_id == pending_card.card_id
                && event.card.as_ref() == Some(&pending_card.clone().into())
    ));
}

#[test]
fn card_install_failure_does_not_clear_pending_transfer() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let card = test_card(golem_common::model::card::CardId::new());
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 27),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started(
                    transfer_id,
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_install_failed(
                None,
                OplogIndex::from_u64(1),
                card.card_id,
                golem_common::base_model::oplog::CardInstallFailure::NotFound,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert_eq!(
        status.pending_card_events[0].oplog_index,
        OplogIndex::from_u64(1)
    );
    assert!(matches!(
        &status.pending_card_events[0].event,
        QueuedCardEvent::TransferStarted(event)
            if event.transfer_id == transfer_id
                && event.card_id == card.card_id
                && event.card.as_ref() == Some(&card.clone().into())
                && event.target_holder == target_holder
    ));
}

#[test]
fn target_card_transferred_does_not_clear_source_pending_transfer() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let card = test_card(golem_common::model::card::CardId::new());
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 28),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started(
                    transfer_id,
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transferred(
                None,
                transfer_id,
                card.card_id,
                card.card_id,
                target_holder,
                Box::new(card.clone().into()),
                0,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert!(matches!(
        &status.pending_card_events[0].event,
        QueuedCardEvent::TransferStarted(event)
            if event.transfer_id == transfer_id
                && event.card_id == card.card_id
                && event.card.as_ref() == Some(&card.clone().into())
    ));
}

#[test]
fn reverted_card_transfer_confirmation_still_closes_pending_transfer() {
    use golem_common::model::card::{AgentCardHolder, CardHolder};

    let card = test_card(golem_common::model::card::CardId::new());
    let transfer_id = uuid::Uuid::new_v4();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: golem_common::model::AgentId::from_parts(7, 29),
    });
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started(
                    transfer_id,
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_transfer_confirmed(
                None,
                transfer_id,
                card.card_id,
                card.card_id,
                target_holder,
            ),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(2),
                    end: OplogIndex::from_u64(2),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
}

#[test]
fn card_revoked_removes_only_matching_pending_revoke_index() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(card_id))),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(card_id))),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::card_revoked(None, OplogIndex::from_u64(1), card_id, 1),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert_eq!(
        status.pending_card_events[0].oplog_index,
        OplogIndex::from_u64(2)
    );
    assert!(status.revoked_cards.contains(&card_id));
}

#[test]
fn card_event_queued_install_is_pending() {
    let card_id = golem_common::model::card::CardId::new();
    let card = test_card(card_id);
    let entries = BTreeMap::from([(
        OplogIndex::from_u64(1),
        OplogEntry::card_event_queued(
            Some(OplogIndex::from_u64(42)),
            Box::new(QueuedCardEvent::install(card.clone())),
        ),
    )]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
    assert_eq!(
        status.pending_card_events[0].entity_parent_start_index,
        Some(OplogIndex::from_u64(42))
    );
    assert_eq!(
        status.pending_card_events[0].event,
        QueuedCardEvent::install(card)
    );
}

#[test]
fn card_installed_removes_pending_install() {
    let card_id = golem_common::model::card::CardId::new();
    let card = test_card(card_id);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::install(card.clone()))),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_installed(
                None,
                Some(OplogIndex::from_u64(1)),
                Box::new(card.into()),
                1,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
}

#[test]
fn card_install_failed_removes_pending_install() {
    let card_id = golem_common::model::card::CardId::new();
    let card = test_card(card_id);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::install(card))),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_install_failed(
                None,
                OplogIndex::from_u64(1),
                card_id,
                CardInstallFailure::CardRevoked,
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
}

#[test]
fn queued_card_event_survives_deleted_region_without_terminal() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(card_id))),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(2),
                    end: OplogIndex::from_u64(2),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(status.pending_card_events.len(), 1);
}

#[test]
fn terminal_card_event_in_deleted_region_cleans_pending_event() {
    let card_id = golem_common::model::card::CardId::new();
    let card = test_card(card_id);
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(1),
            OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::install(card.clone()))),
        ),
        (
            OplogIndex::from_u64(2),
            OplogEntry::card_installed(
                None,
                Some(OplogIndex::from_u64(1)),
                Box::new(card.into()),
                1,
            ),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(2),
                    end: OplogIndex::from_u64(2),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(status.pending_card_events.is_empty());
}

#[test]
fn card_revoked_entry_is_recorded_even_in_deleted_region() {
    let card_id = golem_common::model::card::CardId::new();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(2),
            OplogEntry::CardRevoked {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                queued_event_index: OplogIndex::from_u64(1),
                card_id,
                wallet_generation: 1,
            },
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(2),
                    end: OplogIndex::from_u64(2),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ),
    ]);

    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap();

    assert!(
        status
            .deleted_regions
            .is_in_deleted_region(OplogIndex::from_u64(2))
    );
    assert!(status.revoked_cards.contains(&card_id));
}

fn update_fields_snapshot(filesystem_snapshot: Option<FilesystemSnapshotName>) -> OplogEntry {
    OplogEntry::Snapshot {
        timestamp: Timestamp::from(1_000),
        data: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        active_cards: Vec::new(),
        wallet_generation: 0,
        filesystem_snapshot,
        bootstrap: None,
        parked_invocations: 0,
    }
}

/// The index of the manual-update `PendingUpdate` entry whose snapshot is the authoritative
/// baseline, if the baseline is a manual update.
fn manual_update_baseline(authoritative: &Option<AuthoritativeSnapshot>) -> Option<OplogIndex> {
    authoritative
        .as_ref()
        .filter(|snapshot| snapshot.kind == AuthoritativeSnapshotKind::ManualUpdate)
        .map(|snapshot| snapshot.index)
}

/// A region fold with `deleted` as its deleted regions, no skipped regions and no update steps.
fn regions_without_updates(deleted: DeletedRegions) -> super::FoldedRegions<'static> {
    static NO_STEPS: BTreeMap<OplogIndex, super::update_queue::UpdateStep> = BTreeMap::new();
    super::FoldedRegions {
        unreplayed: deleted.clone(),
        deleted,
        skipped: DeletedRegions::new(),
        steps: &NO_STEPS,
        promoted: None,
        order: super::DeadlineOrder::PerRegion,
    }
}

fn empty_update_fields() -> super::UpdateFields {
    super::UpdateFields {
        failed_updates: Vec::new(),
        successful_updates: Vec::new(),
        component_revision: ComponentRevision::new(3).unwrap(),
        component_size: 10,
        component_revision_for_replay: ComponentRevision::new(1).unwrap(),
        component_revision_start_index: OplogIndex::INITIAL,
        authoritative_snapshot: None,
        last_automatic_snapshot: None,
        previous_usable_automatic_snapshot: None,
    }
}

#[test]
fn update_fields_after_snapshot_entries_keep_one_candidate_and_its_usable_predecessor() {
    let first = FilesystemSnapshotName::periodic();
    let second = FilesystemSnapshotName::periodic();

    let fields = empty_update_fields()
        .after(
            OplogIndex::from_u64(2),
            &update_fields_snapshot(Some(first.clone())),
            &super::update_queue::UpdateStep::Unchanged,
        )
        .unwrap()
        .after(
            OplogIndex::from_u64(3),
            &OplogEntry::snapshot_confirmed(first.clone()),
            &super::update_queue::UpdateStep::Unchanged,
        )
        .unwrap()
        .after(
            OplogIndex::from_u64(4),
            &update_fields_snapshot(Some(second.clone())),
            &super::update_queue::UpdateStep::Unchanged,
        )
        .unwrap()
        .after(
            OplogIndex::from_u64(5),
            &OplogEntry::snapshot_confirmed(first.clone()),
            &super::update_queue::UpdateStep::Unchanged,
        )
        .unwrap();

    assert_eq!(
        fields.last_automatic_snapshot,
        Some(AutomaticSnapshot {
            index: OplogIndex::from_u64(4),
            timestamp: Timestamp::from(1_000),
            component_revision: ComponentRevision::new(3).unwrap(),
            files: SnapshotFiles::Unconfirmed(second),
            bootstrap: None,
        })
    );
    assert_eq!(
        fields.previous_usable_automatic_snapshot,
        Some(UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(2),
            component_revision: ComponentRevision::new(3).unwrap(),
            filesystem_snapshot: Some(first),
            bootstrap: None,
        })
    );
}

#[test]
fn update_fields_after_a_successful_snapshot_based_update_clear_the_automatic_snapshots() {
    let target = ComponentRevision::new(4).unwrap();
    let entries = BTreeMap::from([
        (OplogIndex::from_u64(2), update_fields_snapshot(None)),
        (OplogIndex::from_u64(3), update_fields_snapshot(None)),
        (
            OplogIndex::from_u64(4),
            OplogEntry::PendingUpdate {
                timestamp: Timestamp::from(2_000),
                description: UpdateDescription::SnapshotBased {
                    target_revision: target,
                    payload: OplogPayload::Inline(Box::new(vec![])),
                    mime_type: "application/octet-stream".to_string(),
                    filesystem_snapshot: None,
                },
                update_attempt_index: None,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
        (
            OplogIndex::from_u64(5),
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::from(3_000),
                target_revision: target,
                new_component_size: 20,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: None,
            },
        ),
    ]);
    let regions = fold_regions(&AgentStatusRecord::default(), &entries);
    let fields = super::calculate_update_fields(
        empty_update_fields(),
        &regions.deleted,
        &regions.steps,
        &entries,
    )
    .unwrap();

    assert_eq!(fields.last_automatic_snapshot, None);
    assert_eq!(fields.previous_usable_automatic_snapshot, None);
    assert!(regions.queue.into_open().0.is_empty());
    assert_eq!(fields.component_revision, target);
    assert_eq!(fields.component_size, 20);
    assert_eq!(fields.component_revision_for_replay, target);
    assert_eq!(
        manual_update_baseline(&fields.authoritative_snapshot),
        Some(OplogIndex::from_u64(4))
    );
    assert_eq!(fields.successful_updates.len(), 1);
}

#[test]
fn update_fields_carry_the_bootstrap_ranges_of_snapshots_and_snapshot_based_updates() {
    let snapshot_bootstrap = OplogRegion {
        start: OplogIndex::from_u64(3),
        end: OplogIndex::from_u64(7),
    };
    let update_bootstrap = OplogRegion {
        start: OplogIndex::from_u64(11),
        end: OplogIndex::from_u64(12),
    };
    let snapshot_with_bootstrap = OplogEntry::Snapshot {
        timestamp: Timestamp::from(1_000),
        data: OplogPayload::Inline(Box::new(vec![])),
        mime_type: "application/octet-stream".to_string(),
        active_cards: Vec::new(),
        wallet_generation: 0,
        filesystem_snapshot: None,
        bootstrap: Some(snapshot_bootstrap.clone()),
        parked_invocations: 0,
    };

    let fields = empty_update_fields()
        .after(
            OplogIndex::from_u64(8),
            &snapshot_with_bootstrap,
            &super::update_queue::UpdateStep::Unchanged,
        )
        .unwrap();
    assert_eq!(
        fields
            .last_automatic_snapshot
            .as_ref()
            .map(|snapshot| snapshot.bootstrap.clone()),
        Some(Some(snapshot_bootstrap.clone()))
    );

    let fields = fields
        .after(
            OplogIndex::from_u64(9),
            &update_fields_snapshot(None),
            &super::update_queue::UpdateStep::Unchanged,
        )
        .unwrap();
    assert_eq!(
        fields
            .last_automatic_snapshot
            .as_ref()
            .map(|snapshot| snapshot.bootstrap.clone()),
        Some(None)
    );
    assert_eq!(
        fields.previous_usable_automatic_snapshot,
        Some(UsableAutomaticSnapshot {
            index: OplogIndex::from_u64(8),
            component_revision: ComponentRevision::new(3).unwrap(),
            filesystem_snapshot: None,
            bootstrap: Some(snapshot_bootstrap),
        })
    );

    let target = ComponentRevision::new(4).unwrap();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(10),
            OplogEntry::PendingUpdate {
                timestamp: Timestamp::from(2_000),
                description: UpdateDescription::SnapshotBased {
                    target_revision: target,
                    payload: OplogPayload::Inline(Box::new(vec![])),
                    mime_type: "application/octet-stream".to_string(),
                    filesystem_snapshot: None,
                },
                update_attempt_index: None,
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
            },
        ),
        (
            OplogIndex::from_u64(13),
            OplogEntry::SuccessfulUpdate {
                timestamp: Timestamp::from(3_000),
                target_revision: target,
                new_component_size: 20,
                new_total_linear_memory_size: None,
                new_active_plugins: HashSet::new(),
                snapshot_assisted_details: None,
                bootstrap: Some(update_bootstrap.clone()),
            },
        ),
    ]);
    let regions = fold_regions(&AgentStatusRecord::default(), &entries);
    let fields = super::calculate_update_fields(
        empty_update_fields(),
        &regions.deleted,
        &regions.steps,
        &entries,
    )
    .unwrap();

    assert_eq!(
        fields.authoritative_snapshot,
        Some(AuthoritativeSnapshot {
            index: OplogIndex::from_u64(10),
            kind: AuthoritativeSnapshotKind::ManualUpdate,
            bootstrap: Some(update_bootstrap),
        })
    );
}

#[test]
fn update_fields_skip_the_entries_in_a_deleted_region() {
    let name = FilesystemSnapshotName::periodic();
    let entries = BTreeMap::from([
        (
            OplogIndex::from_u64(2),
            update_fields_snapshot(Some(name.clone())),
        ),
        (
            OplogIndex::from_u64(3),
            OplogEntry::snapshot_confirmed(name.clone()),
        ),
    ]);
    let deleted = DeletedRegionsBuilder::from_regions(vec![OplogRegion::from_index_range(
        OplogIndex::from_u64(3)..=OplogIndex::from_u64(3),
    )])
    .build();

    let fields =
        super::calculate_update_fields(empty_update_fields(), &deleted, &BTreeMap::new(), &entries)
            .unwrap();

    assert_eq!(
        fields.last_automatic_snapshot.map(|last| last.files),
        Some(SnapshotFiles::Unconfirmed(name))
    );
}

/// The filesystem snapshot name of the pending update at `index` in `entries`, when it is a
/// snapshot-based update.
fn pending_update_name(
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    index: Option<OplogIndex>,
) -> Option<FilesystemSnapshotName> {
    match entries.get(&index?)? {
        OplogEntry::PendingUpdate {
            description:
                UpdateDescription::SnapshotBased {
                    filesystem_snapshot,
                    ..
                },
            ..
        } => filesystem_snapshot.clone(),
        _ => None,
    }
}

/// The target revision and the attempt index of each failed update in `entries`.
fn cancelled_updates(entries: &[OplogEntry]) -> Vec<(ComponentRevision, Option<OplogIndex>)> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::FailedUpdate {
                target_revision,
                update_attempt_index,
                ..
            } => Some((*target_revision, *update_attempt_index)),
            _ => None,
        })
        .collect()
}

mod region_fold {
    use super::fold_regions;
    use super::*;
    use crate::worker::status::update_queue::UpdateStep;
    use golem_common::model::AssistedSelection;
    use golem_common::model::oplog::SnapshotFault;
    use pretty_assertions::assert_eq;
    use test_r::test;

    pub(super) fn idx(value: u64) -> OplogIndex {
        OplogIndex::from_u64(value)
    }

    pub(super) fn revision(value: u64) -> ComponentRevision {
        ComponentRevision::new(value).unwrap()
    }

    pub(super) fn automatic_admission(target: u64) -> OplogEntry {
        OplogEntry::pending_update(
            UpdateDescription::Automatic {
                target_revision: revision(target),
            },
            None,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
    }

    pub(super) fn plain_strategy(target: u64, admission: u64) -> OplogEntry {
        OplogEntry::pending_update(
            UpdateDescription::Automatic {
                target_revision: revision(target),
            },
            Some(idx(admission)),
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
    }

    pub(super) fn assisted_strategy(
        target: u64,
        admission: u64,
        source: u64,
        snapshot: u64,
        filesystem_snapshot: Option<FilesystemSnapshotName>,
    ) -> OplogEntry {
        OplogEntry::pending_update(
            UpdateDescription::SnapshotAssistedAutomatic {
                target_revision: revision(target),
                source_component_revision: revision(source),
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot_index: idx(snapshot),
                snapshot_revision: revision(source),
                filesystem_snapshot,
                snapshot_bootstrap: None,
            },
            Some(idx(admission)),
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
    }

    pub(super) fn manual_invocation(target: u64) -> OplogEntry {
        OplogEntry::PendingAgentInvocation {
            ancestors: Default::default(),
            timestamp: Timestamp::from(1_000),
            not_before: None,
            invocation_id: InvocationId(Uuid::new_v4()),
            operation: Box::new(InvocationRequestOperation::ManualUpdate {
                target_revision: revision(target),
            }),
            payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
                requester: golem_common::model::caller::Caller::anonymous(),
                drain: Default::default(),
            })),
            trace_id: TraceId::generate(),
            trace_states: Vec::new(),
            invocation_context: Vec::new(),
            caller_waits: true,
            creation_record: None,
        }
    }

    pub(super) fn manual_pending_update(target: u64, admission: Option<u64>) -> OplogEntry {
        OplogEntry::pending_update(
            UpdateDescription::SnapshotBased {
                target_revision: revision(target),
                payload: OplogPayload::Inline(Box::new(vec![])),
                mime_type: "application/octet-stream".to_string(),
                filesystem_snapshot: None,
            },
            admission.map(idx),
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
    }

    pub(super) fn failed(target: u64, attempt: Option<u64>) -> OplogEntry {
        OplogEntry::failed_update(
            revision(target),
            None,
            None,
            attempt.map(idx),
            None,
            golem_common::model::oplog::UpdateFailureClass::Other,
            None,
        )
    }

    pub(super) fn succeeded(target: u64) -> OplogEntry {
        OplogEntry::successful_update(revision(target), 10, None, HashSet::new(), None, None)
    }

    pub(super) fn revert(start: u64, end: u64) -> OplogEntry {
        OplogEntry::revert(
            OplogRegion::from_index_range(idx(start)..=idx(end)),
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
    }

    pub(super) fn entries(
        list: impl IntoIterator<Item = (u64, OplogEntry)>,
    ) -> BTreeMap<OplogIndex, OplogEntry> {
        list.into_iter()
            .map(|(index, entry)| (idx(index), entry))
            .collect()
    }

    pub(super) fn fold_status(entries: BTreeMap<OplogIndex, OplogEntry>) -> AgentStatusRecord {
        update_status_with_new_entries(
            AgentMode::Durable,
            AgentStatusRecord::default(),
            entries,
            &RetryConfig::default(),
        )
        .unwrap()
    }

    /// The committed skipped regions and the override of `regions`.
    fn committed_and_override(
        regions: &DeletedRegions,
    ) -> (Vec<OplogRegion>, Option<Vec<OplogRegion>>) {
        let mut committed = regions.clone();
        if committed.is_overridden() {
            committed.drop_override();
        }
        (
            committed.into_regions().collect(),
            regions
                .get_override()
                .map(|regions| regions.into_regions().collect()),
        )
    }

    fn region(start: u64, end: u64) -> OplogRegion {
        OplogRegion::from_index_range(idx(start)..=idx(end))
    }

    #[test]
    fn a_plain_automatic_head_success_neither_commits_nor_drops_the_override_of_a_manual_update_behind_it()
     {
        let status = fold_status(entries([
            (2, automatic_admission(2)),
            (3, manual_pending_update(3, None)),
            (4, plain_strategy(2, 2)),
            (5, succeeded(2)),
        ]));
        assert_eq!(
            committed_and_override(&status.skipped_regions),
            (vec![], Some(vec![region(2, 3)]))
        );

        let after_manual = update_status_with_new_entries(
            AgentMode::Durable,
            status,
            entries([(6, succeeded(3))]),
            &RetryConfig::default(),
        )
        .unwrap();
        assert_eq!(
            committed_and_override(&after_manual.skipped_regions),
            (vec![region(2, 3)], None)
        );
        assert_eq!(
            manual_update_baseline(&after_manual.authoritative_snapshot),
            Some(idx(3))
        );
    }

    #[test]
    fn an_assisted_head_success_commits_only_its_record_and_keeps_the_override_of_a_manual_update_behind_it()
     {
        let status = fold_status(entries([
            (2, update_fields_snapshot(None)),
            (3, automatic_admission(2)),
            (4, assisted_strategy(2, 3, 1, 2, None)),
            (5, manual_pending_update(3, None)),
            (6, succeeded(2)),
        ]));

        assert_eq!(
            committed_and_override(&status.skipped_regions),
            (vec![region(2, 2)], Some(vec![region(2, 5)]))
        );
    }

    #[test]
    fn a_failed_automatic_head_keeps_the_override_of_a_manual_update_behind_it() {
        let status = fold_status(entries([
            (2, automatic_admission(2)),
            (3, manual_pending_update(3, None)),
            (4, failed(2, Some(2))),
        ]));

        assert_eq!(
            committed_and_override(&status.skipped_regions),
            (vec![], Some(vec![region(2, 3)]))
        );
        assert_eq!(status.pending_updates.len(), 1);
    }

    #[test]
    fn a_deleted_failure_of_a_manual_admission_removes_the_invocation_and_adds_no_record() {
        let list = entries([
            (2, manual_invocation(3)),
            (3, failed(3, Some(2))),
            (4, revert(3, 3)),
        ]);
        let regions = fold_regions(&AgentStatusRecord::default(), &list);
        let status = fold_status(list);

        assert_eq!(
            regions.steps.get(&idx(3)),
            Some(&UpdateStep::ConsumedInDeletedRegion(idx(2)))
        );
        assert!(status.pending_invocations.is_empty());
        assert!(status.failed_updates.is_empty());
        assert!(status.pending_updates.is_empty());
    }

    #[test]
    fn a_successful_assisted_update_promotes_its_named_record_from_the_paired_kind() {
        let name = FilesystemSnapshotName::periodic();
        let status = fold_status(entries([
            (2, update_fields_snapshot(Some(name.clone()))),
            (3, OplogEntry::snapshot_confirmed(name.clone())),
            (4, update_fields_snapshot(None)),
            (5, automatic_admission(2)),
            (6, assisted_strategy(2, 5, 1, 2, Some(name.clone()))),
            (7, succeeded(2)),
        ]));

        assert_eq!(
            status.authoritative_snapshot,
            Some(AuthoritativeSnapshot {
                index: idx(2),
                kind: AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
                    filesystem_snapshot: Some(name.clone()),
                },
                bootstrap: None,
            })
        );
        assert_eq!(status.component_revision, revision(2));
        assert_eq!(status.component_revision_for_replay, revision(1));
        assert_eq!(status.component_revision_start_index, idx(7));
        assert_eq!(status.last_automatic_snapshot, None);
        assert_eq!(status.previous_usable_automatic_snapshot, None);
        assert_eq!(
            status.successful_updates[0].filesystem_snapshot,
            Some(name.clone())
        );
        assert!(matches!(
            &status.successful_updates[0].pending_update,
            Some(PendingUpdateRef {
                kind: PendingUpdateKind::SnapshotAssistedAutomatic(selection),
                ..
            }) if selection.snapshot.filesystem_snapshot == Some(name.clone())
        ));
        assert_eq!(
            committed_and_override(&status.skipped_regions),
            (vec![region(2, 2)], None)
        );
        assert_eq!(names_in_use(&status), Box::from([name]));
    }

    #[test]
    fn an_assisted_update_keeps_the_selected_record_range_and_promotes_the_update_range() {
        let selected_range = region(21, 23);
        let update_range = region(31, 37);
        let snapshot = OplogEntry::Snapshot {
            timestamp: Timestamp::from(1_000),
            data: OplogPayload::Inline(Box::new(vec![])),
            mime_type: "application/octet-stream".to_string(),
            active_cards: Vec::new(),
            wallet_generation: 0,
            filesystem_snapshot: None,
            bootstrap: Some(selected_range.clone()),
            parked_invocations: 0,
        };
        let strategy = OplogEntry::pending_update(
            UpdateDescription::SnapshotAssistedAutomatic {
                target_revision: revision(2),
                source_component_revision: revision(1),
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot_index: idx(2),
                snapshot_revision: revision(1),
                filesystem_snapshot: None,
                snapshot_bootstrap: Some(selected_range.clone()),
            },
            Some(idx(3)),
            Box::new(golem_common::model::caller::Caller::anonymous()),
        );
        let pending = [(2, snapshot), (3, automatic_admission(2)), (4, strategy)];

        let status = fold_status(entries(pending.clone()));
        assert!(matches!(
            status.pending_updates.front(),
            Some(PendingUpdateRef {
                kind: PendingUpdateKind::SnapshotAssistedAutomatic(selection),
                ..
            }) if selection.snapshot.bootstrap == Some(selected_range.clone())
        ));

        let status = fold_status(entries(pending.into_iter().chain([(
            5,
            OplogEntry::successful_update(
                revision(2),
                10,
                None,
                HashSet::new(),
                None,
                Some(update_range.clone()),
            ),
        )])));
        assert_eq!(
            status
                .authoritative_snapshot
                .map(|snapshot| (snapshot.index, snapshot.bootstrap)),
            Some((idx(2), Some(update_range)))
        );
    }

    #[test]
    fn the_record_of_an_assisted_update_stays_in_use_while_pending_after_success_after_a_revert_of_the_success_and_after_a_later_update()
     {
        let [selected, newer, newest] = [(); 3].map(|()| FilesystemSnapshotName::periodic());
        let later = FilesystemSnapshotName::update();
        let pending = [
            (2, update_fields_snapshot(Some(selected.clone()))),
            (3, OplogEntry::snapshot_confirmed(selected.clone())),
            (4, automatic_admission(2)),
            (5, assisted_strategy(2, 4, 1, 2, Some(selected.clone()))),
            (6, update_fields_snapshot(Some(newer.clone()))),
            (7, OplogEntry::snapshot_confirmed(newer.clone())),
            (8, update_fields_snapshot(Some(newest.clone()))),
            (9, OplogEntry::snapshot_confirmed(newest.clone())),
        ];
        let succeeded_at_10 = pending
            .iter()
            .cloned()
            .chain([(10, succeeded(2))])
            .collect::<Vec<_>>();
        let reverted = succeeded_at_10
            .iter()
            .cloned()
            .chain([(11, revert(10, 10))])
            .collect::<Vec<_>>();
        let later_update = succeeded_at_10
            .iter()
            .cloned()
            .chain([
                (11, manual_invocation(3)),
                (
                    12,
                    OplogEntry::pending_update(
                        UpdateDescription::SnapshotBased {
                            target_revision: revision(3),
                            payload: OplogPayload::Inline(Box::new(vec![])),
                            mime_type: "application/octet-stream".to_string(),
                            filesystem_snapshot: Some(later.clone()),
                        },
                        Some(idx(11)),
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    ),
                ),
                (13, succeeded(3)),
            ])
            .collect::<Vec<_>>();

        let names = [
            fold_status(entries(pending)),
            fold_status(entries(succeeded_at_10)),
            fold_status(entries(reverted)),
            fold_status(entries(later_update)),
        ]
        .map(|status| names_in_use(&status));

        let by_text = |mut names: Vec<FilesystemSnapshotName>| {
            names.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
            names.into_boxed_slice()
        };
        assert_eq!(
            names,
            [
                by_text(vec![newest.clone(), newer.clone(), selected.clone()]),
                by_text(vec![selected.clone()]),
                by_text(vec![newest, newer, selected.clone()]),
                by_text(vec![selected, later]),
            ]
        );
    }

    #[test]
    fn a_success_with_assisted_entry_details_but_a_plain_paired_update_promotes_nothing() {
        let details = golem_common::model::oplog::SnapshotAssistedUpdateDetails {
            pending_update_index: idx(3),
            source_component_revision: revision(1),
            source_revision_start_index: OplogIndex::INITIAL,
            snapshot_index: idx(2),
        };
        let status = fold_status(entries([
            (2, update_fields_snapshot(None)),
            (3, automatic_admission(2)),
            (4, plain_strategy(2, 3)),
            (
                5,
                OplogEntry::successful_update(
                    revision(2),
                    10,
                    None,
                    HashSet::new(),
                    Some(details),
                    None,
                ),
            ),
        ]));

        assert_eq!(status.authoritative_snapshot, None);
        assert_eq!(
            status.component_revision_for_replay,
            AgentStatusRecord::default().component_revision_for_replay
        );
        assert_eq!(
            committed_and_override(&status.skipped_regions),
            (vec![], None)
        );
    }

    /// A failed update whose snapshot-assisted attempt lost the filesystem snapshot of its record
    /// excludes that record through the status alone. A status folded from the oplog after a
    /// restart, whole or from any checkpoint, gives the next request of the same update a plain
    /// automatic strategy without any rejection in memory; the same history without the fault
    /// selects the record again.
    #[test]
    fn a_lost_record_stays_excluded_in_a_status_folded_after_a_restart() {
        use crate::worker::snapshot_selection::{SnapshotExclusions, StartDecision, decide_start};
        let name = FilesystemSnapshotName::periodic();
        let history = |fault| {
            entries([
                (2, update_fields_snapshot(Some(name.clone()))),
                (3, OplogEntry::snapshot_confirmed(name.clone())),
                (4, automatic_admission(2)),
                (5, assisted_strategy(2, 4, 1, 2, Some(name.clone()))),
                (
                    6,
                    OplogEntry::failed_update(
                        revision(2),
                        None,
                        Some(
                            golem_common::model::oplog::FailedSnapshotAssistedUpdateDetails {
                                pending_update_index: idx(5),
                                source_component_revision: AgentStatusRecord::default()
                                    .component_revision,
                                source_revision_start_index: OplogIndex::INITIAL,
                                snapshot_index: idx(2),
                            },
                        ),
                        Some(idx(4)),
                        fault,
                        golem_common::model::oplog::UpdateFailureClass::Other,
                        None,
                    ),
                ),
                (7, automatic_admission(2)),
            ])
        };
        let folds = |list: BTreeMap<OplogIndex, OplogEntry>| {
            std::iter::once(fold_status(list.clone()))
                .chain(list.keys().filter_map(|checkpoint| {
                    let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) = list
                        .clone()
                        .into_iter()
                        .partition(|(index, _)| index <= checkpoint);
                    update_status_with_new_entries(
                        AgentMode::Durable,
                        fold_status(before),
                        after,
                        &RetryConfig::default(),
                    )
                }))
                .map(|status| decide_start(&status, &SnapshotExclusions::default(), true))
                .collect::<Vec<_>>()
        };
        let lost = folds(history(Some(SnapshotFault::Unavailable)));
        let kept = folds(history(None));

        assert!(lost.len() > 1);
        assert!(lost.iter().all(|decision| matches!(
            decision,
            StartDecision::PersistStrategy {
                description: UpdateDescription::Automatic { .. },
                admission_index,
            } if *admission_index == idx(7)
        )));
        assert!(kept.iter().all(|decision| matches!(
            decision,
            StartDecision::PersistStrategy {
                description: UpdateDescription::SnapshotAssistedAutomatic { snapshot_index, .. },
                ..
            } if *snapshot_index == idx(2)
        )));
    }

    #[test]
    fn a_failed_update_keeps_its_snapshot_fault_in_its_record() {
        let status = fold_status(entries([
            (2, update_fields_snapshot(None)),
            (3, automatic_admission(2)),
            (4, assisted_strategy(2, 3, 1, 2, None)),
            (
                5,
                OplogEntry::failed_update(
                    revision(2),
                    None,
                    None,
                    Some(idx(3)),
                    Some(SnapshotFault::Incompatible),
                    golem_common::model::oplog::UpdateFailureClass::Other,
                    None,
                ),
            ),
        ]));

        assert_eq!(
            status.failed_updates[0].snapshot_fault,
            Some(SnapshotFault::Incompatible)
        );
        assert!(matches!(
            &status.failed_updates[0].pending_update,
            Some(PendingUpdateRef {
                kind: PendingUpdateKind::SnapshotAssistedAutomatic(selection),
                ..
            }) if **selection == AssistedSelection {
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot: UsableAutomaticSnapshot {
                    index: idx(2),
                    component_revision: revision(1),
                    filesystem_snapshot: None,
                    bootstrap: None,
                },
            }
        ));
        assert_eq!(status.authoritative_snapshot, None);
    }

    #[test]
    fn a_fold_from_every_checkpoint_gives_the_regions_and_the_steps_of_one_fold() {
        let list = entries([
            (2, manual_invocation(4)),
            (3, update_fields_snapshot(None)),
            (4, automatic_admission(2)),
            (5, assisted_strategy(2, 4, 1, 3, None)),
            (6, manual_pending_update(4, Some(2))),
            (7, succeeded(2)),
            (8, manual_invocation(5)),
            (9, revert(8, 8)),
            (10, succeeded(4)),
            (11, automatic_admission(6)),
        ]);
        let whole = fold_regions(&AgentStatusRecord::default(), &list);
        let status = fold_status(list.clone());

        list.keys().for_each(|checkpoint| {
            let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) = list
                .clone()
                .into_iter()
                .partition(|(index, _)| index <= checkpoint);
            let checkpoint_status = fold_status(before);
            let rest = fold_regions(&checkpoint_status, &after);
            assert_eq!(
                (rest.deleted, rest.skipped, rest.queue.into_open().0),
                (
                    whole.deleted.clone(),
                    whole.skipped.clone(),
                    whole.queue.clone().into_open().0
                ),
                "checkpoint {checkpoint}"
            );
            assert_eq!(
                rest.steps,
                whole
                    .steps
                    .iter()
                    .filter(|(index, _)| *index > checkpoint)
                    .map(|(index, step)| (*index, step.clone()))
                    .collect::<BTreeMap<_, _>>(),
                "checkpoint {checkpoint}"
            );
        });
        assert_eq!(status.skipped_regions, whole.skipped);
    }

    #[test]
    async fn skipped_regions_at_gives_the_regions_of_the_status_fold() {
        let test_case = [
            update_fields_snapshot(None),
            automatic_admission(2),
            assisted_strategy(2, 3, 1, 2, None),
            manual_pending_update(3, None),
            succeeded(2),
            manual_invocation(4),
            revert(7, 7),
        ]
        .into_iter()
        .fold(TestCase::builder(1), |builder, entry| {
            builder.add(entry, |status| status)
        })
        .build();
        let list = test_case
            .entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (idx(position as u64 + 1), entry.oplog_entry.clone()))
            .collect::<BTreeMap<_, _>>();
        let horizon = *list.keys().next_back().unwrap();

        let regions =
            super::super::skipped_regions_at(&test_case, &test_case.owned_agent_id, horizon)
                .await
                .unwrap();

        assert_eq!(regions, fold_status(list).skipped_regions);
        assert!(regions.is_overridden());
    }

    /// The skipped regions do not depend on the manual update invocations, which the read of
    /// `skipped_regions_at` leaves out: snapshot-based updates that pair them, and one in a
    /// deleted region, give the regions of the status fold.
    #[test]
    async fn skipped_regions_at_gives_the_regions_of_the_status_fold_with_paired_manual_updates() {
        let test_case = [
            update_fields_snapshot(None),
            manual_invocation(3),
            manual_pending_update(3, Some(3)),
            succeeded(3),
            manual_invocation(4),
            manual_pending_update(4, Some(6)),
            manual_invocation(5),
            revert(8, 8),
        ]
        .into_iter()
        .fold(TestCase::builder(1), |builder, entry| {
            builder.add(entry, |status| status)
        })
        .build();
        let list = test_case
            .entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (idx(position as u64 + 1), entry.oplog_entry.clone()))
            .collect::<BTreeMap<_, _>>();
        let horizon = *list.keys().next_back().unwrap();

        let regions =
            super::super::skipped_regions_at(&test_case, &test_case.owned_agent_id, horizon)
                .await
                .unwrap();

        assert_eq!(regions, fold_status(list).skipped_regions);
        assert!(regions.is_overridden());
    }
}

mod invocation_payloads {
    use super::region_fold::{idx, manual_invocation, revision};
    use super::*;
    use pretty_assertions::assert_eq;
    use test_r::test;

    fn serialized(entry: OplogEntry) -> OplogEntry {
        with_payload(entry, |payload| OplogPayload::SerializedInline {
            bytes: golem_common::serialization::serialize(&payload).unwrap(),
            cached: None,
        })
    }

    fn with_payload(
        entry: OplogEntry,
        payload_of: impl FnOnce(
            StoredAgentInvocationPayload,
        ) -> OplogPayload<StoredAgentInvocationPayload>,
    ) -> OplogEntry {
        match entry {
            OplogEntry::PendingAgentInvocation {
                ancestors: _,
                caller_waits,
                timestamp,
                not_before,
                invocation_id,
                operation,
                payload: OplogPayload::Inline(payload),
                trace_id,
                trace_states,
                invocation_context,
                creation_record,
            } => OplogEntry::PendingAgentInvocation {
                ancestors: Default::default(),
                caller_waits,
                timestamp,
                not_before,
                invocation_id,
                operation,
                payload: payload_of(*payload),
                trace_id,
                trace_states,
                invocation_context,
                creation_record,
            },
            other => other,
        }
    }

    /// `entry` with a payload that does not decode and is not in the oplog.
    fn unreadable(entry: OplogEntry, external: bool) -> OplogEntry {
        with_payload(entry, |_| {
            if external {
                OplogPayload::External {
                    payload_id: PayloadId::new(),
                    md5_hash: vec![0; 16],
                    cached: None,
                }
            } else {
                OplogPayload::SerializedInline {
                    bytes: vec![0xff, 0xff, 0xff],
                    cached: None,
                }
            }
        })
    }

    fn method_invocation() -> OplogEntry {
        OplogEntry::PendingAgentInvocation {
            ancestors: Default::default(),
            timestamp: Timestamp::from(1_000),
            not_before: None,
            invocation_id: InvocationId(Uuid::new_v4()),
            operation: Box::new(InvocationRequestOperation::AgentMethod {
                method_name: "a".to_string(),
            }),
            payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::AgentMethod {
                allow_streams: false,
                input: SchemaValue::Record {
                    fields: vec![SchemaValue::String("input".to_string())],
                }
                .try_into()
                .unwrap(),
                caller: Caller::anonymous(),
                scope_card: None,
            })),
            trace_id: TraceId::generate(),
            trace_states: Vec::new(),
            invocation_context: Vec::new(),
            caller_waits: true,
            creation_record: None,
        }
    }

    #[test]
    fn pending_invocation_deadline_survives_serialization_and_incremental_status_fold() {
        let deadline = Timestamp::from(123_456);
        let mut scheduled = serialized(method_invocation());
        let OplogEntry::PendingAgentInvocation { not_before, .. } = &mut scheduled else {
            unreachable!()
        };
        *not_before = Some(deadline);
        assert!(scheduled.is_hint());

        let bytes = golem_common::serialization::serialize(&scheduled).unwrap();
        let scheduled: OplogEntry = golem_common::serialization::deserialize(&bytes).unwrap();
        let entries = BTreeMap::from([
            (idx(2), scheduled),
            (idx(3), serialized(method_invocation())),
        ]);
        let fold = |initial, entries| {
            super::super::update_status_with_new_entries(
                AgentMode::Durable,
                initial,
                entries,
                &RetryConfig::default(),
            )
            .unwrap()
            .unwrap()
        };
        let full = fold(AgentStatusRecord::default(), entries.clone());
        let prefix = fold(
            AgentStatusRecord::default(),
            BTreeMap::from([(idx(2), entries[&idx(2)].clone())]),
        );
        let bytes = golem_common::serialization::serialize(&prefix).unwrap();
        let restored = golem_common::serialization::deserialize(&bytes).unwrap();
        let incremental = fold(
            restored,
            BTreeMap::from([(idx(3), entries[&idx(3)].clone())]),
        );

        assert_eq!(full.pending_invocations, incremental.pending_invocations);
        assert_eq!(full.history, incremental.history);
        assert_eq!(incremental.history.requests.len(), 2);
        assert_eq!(incremental.history.pending_contexts.len(), 2);
        assert_eq!(full.pending_invocations.len(), 2);
        assert_eq!(full.pending_invocations[0].not_before, Some(deadline));
        assert_eq!(full.pending_invocations[1].not_before, None);
    }

    #[test]
    fn a_stored_drain_deadline_belongs_to_its_update_at_every_fold_split() {
        let deadline = Timestamp::from(123_456);
        let entries = BTreeMap::from([
            (idx(2), serialized(manual_invocation(2))),
            (idx(3), serialized(manual_invocation(3))),
            (idx(4), OplogEntry::update_drain_started(idx(3), deadline)),
        ]);
        let fold = |initial, entries| {
            super::super::update_status_with_new_entries(
                AgentMode::Durable,
                initial,
                entries,
                &RetryConfig::default(),
            )
            .unwrap()
            .unwrap()
        };

        for split in 2..=5 {
            let mut prefix = entries.clone();
            let suffix = prefix.split_off(&idx(split));
            let checkpoint = fold(AgentStatusRecord::default(), prefix);
            let bytes = golem_common::serialization::serialize(&checkpoint).unwrap();
            let restored = golem_common::serialization::deserialize(&bytes).unwrap();
            let status = fold(restored, suffix);

            assert_eq!(
                status
                    .pending_invocations
                    .iter()
                    .map(|update| (update.oplog_index, update.drain_deadline))
                    .collect::<Vec<_>>(),
                vec![(idx(2), None), (idx(3), Some(deadline))],
                "split at {split}"
            );
        }
    }

    #[test]
    fn a_status_fold_takes_each_operation_from_its_entry_without_reading_the_payload() {
        let history = BTreeMap::from([
            (idx(2), unreadable(method_invocation(), false)),
            (idx(3), unreadable(method_invocation(), true)),
            (idx(4), unreadable(manual_invocation(2), true)),
            (idx(5), unreadable(method_invocation(), false)),
        ]);
        let pending = super::super::update_status_with_new_entries(
            AgentMode::Durable,
            AgentStatusRecord::default(),
            history,
            &RetryConfig::default(),
        )
        .unwrap()
        .unwrap()
        .pending_invocations;

        assert_eq!(
            pending
                .iter()
                .map(|invocation| (
                    invocation.oplog_index,
                    invocation.manual_update_target_revision,
                    invocation.idempotency_key.is_some(),
                    invocation.operation.clone(),
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    idx(2),
                    None,
                    true,
                    Some(InvocationOperation::Method("a".to_string()))
                ),
                (
                    idx(3),
                    None,
                    true,
                    Some(InvocationOperation::Method("a".to_string()))
                ),
                (idx(4), Some(revision(2)), false, None),
                (
                    idx(5),
                    None,
                    true,
                    Some(InvocationOperation::Method("a".to_string()))
                ),
            ]
        );
    }
}

mod update_entry_sequences {
    use super::fold_regions;
    use super::region_fold::{
        assisted_strategy, automatic_admission, failed, fold_status, idx, manual_invocation,
        plain_strategy, revert, revision, succeeded,
    };
    use super::*;
    use crate::services::worker_fork::ForkUpdates;
    use crate::worker::cut_point::validate_snapshot_update_boundaries;
    use crate::worker::status::skipped_regions;
    use crate::worker::status::update_queue::UpdateStep;
    use proptest::prelude::*;
    use test_r::test;

    /// One generated entry. A pick selects an earlier entry of the sequence by position.
    #[derive(Clone, Debug)]
    enum Generated {
        ManualInvocation,
        AutomaticAdmission,
        /// A strategy entry of the picked automatic admission, assisted when `true`.
        Strategy(u8, bool),
        /// A manual `PendingUpdate`, paired with the picked manual invocation when `Some`, with a
        /// filesystem snapshot when `true`.
        ManualPending(Option<u8>, bool),
        Success,
        /// A failure by the picked admission or invocation, or by the picked target.
        FailedByAttempt(u8),
        FailedByTarget(u8),
        Snapshot,
        /// A revert of the history from the picked index to the entry before it.
        Revert(u8),
    }

    fn generated() -> impl Strategy<Value = Generated> {
        prop_oneof![
            Just(Generated::ManualInvocation),
            Just(Generated::AutomaticAdmission),
            (any::<u8>(), any::<bool>())
                .prop_map(|(pick, assisted)| Generated::Strategy(pick, assisted)),
            (proptest::option::of(any::<u8>()), any::<bool>())
                .prop_map(|(pick, named)| Generated::ManualPending(pick, named)),
            Just(Generated::Success),
            any::<u8>().prop_map(Generated::FailedByAttempt),
            any::<u8>().prop_map(Generated::FailedByTarget),
            Just(Generated::Snapshot),
            any::<u8>().prop_map(Generated::Revert),
        ]
    }

    /// The entries of `generated`, from oplog index 2. Each admission and invocation targets the
    /// revision `index + 1`, so the targets tell the updates apart.
    fn sequence(generated: &[Generated]) -> BTreeMap<OplogIndex, OplogEntry> {
        let pick = |candidates: &[u64], pick: u8| {
            (!candidates.is_empty()).then(|| candidates[pick as usize % candidates.len()])
        };
        let (_, _, _, entries) = generated.iter().enumerate().fold(
            (
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                BTreeMap::new(),
            ),
            |(mut automatic, mut manual, mut snapshots, mut entries), (position, generated)| {
                let index = position as u64 + 2;
                let entry = match generated {
                    Generated::ManualInvocation => {
                        manual.push(index);
                        manual_invocation(index + 1)
                    }
                    Generated::AutomaticAdmission => {
                        automatic.push(index);
                        automatic_admission(index + 1)
                    }
                    Generated::Strategy(choice, assisted) => match pick(&automatic, *choice) {
                        Some(admission) => match (assisted, pick(&snapshots, *choice)) {
                            (true, Some(snapshot)) => assisted_strategy(
                                admission + 1,
                                admission,
                                1,
                                snapshot,
                                (choice % 2 == 0).then(FilesystemSnapshotName::periodic),
                            ),
                            _ => plain_strategy(admission + 1, admission),
                        },
                        None => update_fields_snapshot(None),
                    },
                    Generated::ManualPending(choice, named) => {
                        let admission = choice.and_then(|choice| pick(&manual, choice));
                        OplogEntry::pending_update(
                            UpdateDescription::SnapshotBased {
                                target_revision: revision(admission.unwrap_or(index) + 1),
                                payload: OplogPayload::Inline(Box::new(vec![])),
                                mime_type: "application/octet-stream".to_string(),
                                filesystem_snapshot: named.then(FilesystemSnapshotName::update),
                            },
                            admission.map(idx),
                            Box::new(golem_common::model::caller::Caller::anonymous()),
                        )
                    }
                    Generated::Success => succeeded(index + 1),
                    Generated::FailedByAttempt(choice) => {
                        let candidates = [automatic.as_slice(), manual.as_slice()].concat();
                        match pick(&candidates, *choice) {
                            Some(attempt) => failed(attempt + 1, Some(attempt)),
                            None => failed(index + 1, None),
                        }
                    }
                    Generated::FailedByTarget(choice) => {
                        let candidates = [automatic.as_slice(), manual.as_slice()].concat();
                        failed(pick(&candidates, *choice).unwrap_or(index) + 1, None)
                    }
                    Generated::Snapshot => {
                        snapshots.push(index);
                        update_fields_snapshot(None)
                    }
                    Generated::Revert(start) => {
                        let start = 2 + (*start as u64) % index.saturating_sub(2).max(1);
                        let end = index - 1;
                        if index <= 2 {
                            update_fields_snapshot(None)
                        } else {
                            revert(start, end)
                        }
                    }
                };
                entries.insert(idx(index), entry.rounded());
                (automatic, manual, snapshots, entries)
            },
        );
        entries
    }

    /// The update fields of a status that a fold split at a checkpoint must reproduce.
    #[allow(clippy::type_complexity)]
    fn update_view(
        status: &AgentStatusRecord,
    ) -> (
        Vec<PendingUpdateRef>,
        Vec<FailedUpdateRecord>,
        Vec<SuccessfulUpdateRecord>,
        DeletedRegions,
        DeletedRegions,
        Vec<PendingInvocationRef>,
        Option<AuthoritativeSnapshot>,
        (ComponentRevision, ComponentRevision, OplogIndex),
    ) {
        (
            status.pending_updates.iter().cloned().collect(),
            status.failed_updates.clone(),
            status.successful_updates.clone(),
            status.skipped_regions.clone(),
            status.deleted_regions.clone(),
            status.pending_invocations.to_vec(),
            status.authoritative_snapshot.clone(),
            (
                status.component_revision,
                status.component_revision_for_replay,
                status.component_revision_start_index,
            ),
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn every_caller_of_the_update_queue_agrees_and_a_checkpoint_split_changes_nothing(
            generated in proptest::collection::vec(generated(), 1..28),
        ) {
            let list = sequence(&generated);
            let status = fold_status(list.clone());
            let regions = fold_regions(&AgentStatusRecord::default(), &list);

            // The region fold is the status's, and the fold of the skipped regions alone, which
            // keeps no manual admission and no step, gives the same skipped regions.
            prop_assert_eq!(&regions.skipped, &status.skipped_regions);
            prop_assert_eq!(&regions.deleted, &status.deleted_regions);
            prop_assert_eq!(&skipped_regions(&list), &regions.skipped);

            // A fold split at every checkpoint gives the same status, or refuses the baseline.
            list.keys().try_for_each(|checkpoint| {
                let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) = list
                    .clone()
                    .into_iter()
                    .partition(|(index, _)| index <= checkpoint);
                let split = update_status_with_new_entries(
                    AgentMode::Durable,
                    fold_status(before),
                    after,
                    &RetryConfig::default(),
                );
                if let Some(split) = split {
                    prop_assert_eq!(update_view(&split), update_view(&status), "checkpoint {}", checkpoint);
                }
                Ok(())
            })?;

            // The fork cancels the status's pending queue and then its pending manual update
            // invocations, and takes the filesystem snapshot of the authoritative baseline of
            // the status as its baseline. It folds the entries that its copy keeps.
            let (cancelled, baseline) = list
                .iter()
                .filter_map(|(index, entry)| {
                    let manual_update = match entry {
                        OplogEntry::PendingAgentInvocation { operation, .. } => {
                            operation.manual_update_target()
                        }
                        _ => None,
                    };
                    ForkUpdates::update_entry(entry.clone(), manual_update).map(|kept| (*index, kept))
                })
                .fold(ForkUpdates::default(), |updates, (index, kept)| {
                    updates.after_kept(index, kept, status.deleted_regions.is_in_deleted_region(index))
                })
                .into_parts();
            let cancelled = cancelled.collect::<Vec<_>>();
            prop_assert_eq!(
                cancelled_updates(&cancelled),
                status
                    .pending_updates
                    .iter()
                    .map(|update| (update.target_revision, Some(update.admission_index)))
                    .chain(status.pending_invocations.iter().filter_map(|invocation| {
                        invocation
                            .manual_update_target_revision
                            .map(|target| (target, Some(invocation.oplog_index)))
                    }))
                    .collect::<Vec<_>>()
            );
            prop_assert_eq!(
                &baseline,
                &status
                    .authoritative_snapshot
                    .as_ref()
                    .and_then(|baseline| match &baseline.kind {
                        AuthoritativeSnapshotKind::ManualUpdate => {
                            pending_update_name(&list, Some(baseline.index))
                        }
                        AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
                            filesystem_snapshot,
                        } => filesystem_snapshot.clone(),
                    })
            );

            // The copied prefix with the cancellations of the fork leaves no update pending.
            let last = list.keys().next_back().copied().unwrap_or(OplogIndex::INITIAL);
            let target = fold_status(
                list.clone()
                    .into_iter()
                    .chain(cancelled.iter().cloned().enumerate().map(|(offset, entry)| {
                        (OplogIndex::from_u64(u64::from(last) + offset as u64 + 1), entry)
                    }))
                    .collect(),
            );
            prop_assert!(target.pending_updates.is_empty());
            prop_assert!(target
                .pending_invocations
                .iter()
                .all(|invocation| invocation.manual_update_target_revision.is_none()));

            // The cut point refuses exactly the cuts that split a snapshot-based update as the
            // status pairs it.
            let splits = regions
                .steps
                .iter()
                .filter_map(|(index, step)| match step {
                    UpdateStep::Succeeded(Some(paired)) | UpdateStep::FailedQueued(Some(paired))
                        if matches!(paired.kind, PendingUpdateKind::SnapshotBased { .. }) =>
                    {
                        Some((paired.oplog_index, *index))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            list.keys().try_for_each(|cut| {
                let refused = validate_snapshot_update_boundaries(&list, *cut, &status.deleted_regions).is_err();
                let splits_here = splits
                    .iter()
                    .any(|(pending, outcome)| pending <= cut && cut < outcome);
                prop_assert_eq!(refused, splits_here, "cut {}", cut);
                Ok(())
            })?;
        }
    }
}

#[test]
fn rejection_after_a_user_cancellation_stays_cancelled_when_the_fold_splits_the_pair() {
    let cancelled = InvocationId(Uuid::new_v4());
    let entries = vec![
        pending_invocation_entry(&cancelled),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(cancelled),
            AgentError::InvalidRequest("Agent method 'gone' not found".to_string()),
            OplogIndex::INITIAL,
            None,
            None,
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 1), entry))
    .collect::<Vec<_>>();

    // One fold per entry, carrying the requests between them like a chunked catch-up.
    let mut requests = InvocationRequests::default();
    let mut results = Vec::new();
    for (index, entry) in entries {
        fold_invocation_result_entries(
            &mut requests,
            &DeletedRegions::default(),
            &BTreeMap::from([(index, entry)]),
            |key, position| results.push((*key, position)),
        );
    }

    assert!(
        results
            .iter()
            .all(|(_, position)| position.terminal != OplogIndex::from_u64(4)),
        "the late rejection must not become the result: {results:?}"
    );
}

#[test]
fn rejection_after_a_user_cancellation_keeps_the_cancellation_as_the_result() {
    let cancelled = InvocationId(Uuid::new_v4());

    // The invocation loop dequeued the invocation before the user cancelled it, and its lowering
    // then failed: the rejection pair follows the committed cancellation.
    let (results, _current) = fold_results(vec![
        pending_invocation_entry(&cancelled),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(cancelled),
            AgentError::InvalidRequest("Agent method 'gone' not found".to_string()),
            OplogIndex::INITIAL,
            None,
            None,
            None,
        ),
    ]);

    assert!(
        results
            .iter()
            .all(|(_, position)| position.0 != OplogIndex::from_u64(4)),
        "the late rejection must not become the result: {results:?}"
    );
    assert_eq!(results.last().map(|(key, _)| *key), Some(cancelled));
}

#[test]
fn withdrawing_a_queued_duplicate_keeps_the_finished_result() {
    let key = InvocationId(Uuid::new_v4());
    let entries = [
        pending_invocation_entry(&key),
        started_invocation(&key),
        finished_invocation(&key),
        pending_invocation_entry(&key),
        OplogEntry::cancel_pending_invocation(key, None, None),
    ]
    .into_iter()
    .enumerate()
    .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 1), entry))
    .collect::<Vec<_>>();

    // The duplicate is withdrawn in a later fold than the one that found the result.
    let mut results = InvocationResultMembership::default();
    let mut requests = InvocationRequests::default();
    for (index, entry) in entries {
        (results, requests, _) = super::fields::calculate_invocation_results(
            results,
            requests,
            &DeletedRegions::default(),
            &BTreeMap::from([(index, entry)]),
            &mut 0,
        );
    }

    assert_eq!(results.get(&key), Some(&OplogIndex::from_u64(3)));
}

// Status reconstruction folds the oplog in chunks, so a chunk boundary can split a rejection pair.
#[test]
fn a_split_status_fold_keeps_the_user_cancellation_over_a_late_rejection() {
    let cancelled = InvocationId(Uuid::new_v4());
    let entries: BTreeMap<OplogIndex, OplogEntry> = [
        pending_invocation_entry(&cancelled),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(cancelled),
            AgentError::InvalidRequest("Agent method 'gone' not found".to_string()),
            OplogIndex::INITIAL,
            None,
            None,
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 2), entry))
    .collect();
    let baseline = AgentStatusRecord {
        oplog_idx: OplogIndex::INITIAL,
        invocations_since_snapshot: 1,
        ..AgentStatusRecord::default()
    };

    let whole = update_status_with_new_entries(
        AgentMode::Durable,
        baseline.clone(),
        entries.clone(),
        &RetryConfig::default(),
    )
    .unwrap();
    assert_eq!(
        whole.invocation_results.get(&cancelled),
        Some(&OplogIndex::from_u64(3))
    );
    assert_eq!(
        whole.invocations_since_snapshot, 1,
        "a rejection after user cancellation must not count as a completion"
    );

    // The chunk boundary falls between the two entries of the rejection pair.
    let (first, second): (BTreeMap<_, _>, BTreeMap<_, _>) = entries
        .into_iter()
        .partition(|(index, _)| *index <= OplogIndex::from_u64(4));
    let split = update_status_with_new_entries(
        AgentMode::Durable,
        baseline,
        first,
        &RetryConfig::default(),
    )
    .unwrap();
    let split =
        update_status_with_new_entries(AgentMode::Durable, split, second, &RetryConfig::default())
            .unwrap();

    assert_eq!(
        split.invocation_results.get(&cancelled),
        Some(&OplogIndex::from_u64(3)),
        "the user cancellation at 3 must stay the result; the late rejection at 5 replaced it"
    );
    assert_eq!(
        split.invocations_since_snapshot, 1,
        "splitting the rejection pair must not change the completion count"
    );
}

#[test]
fn a_background_give_up_does_not_count_a_settling_invocation_twice() {
    for give_up in [
        background_error(RetryPolicyState::Terminal),
        OplogEntry::exited(),
    ] {
        let key = InvocationId(Uuid::new_v4());
        let entries: BTreeMap<OplogIndex, OplogEntry> =
            [started_invocation(&key), finished_awaiting(&key), give_up]
                .into_iter()
                .enumerate()
                .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 2), entry))
                .collect();
        let baseline = AgentStatusRecord {
            oplog_idx: OplogIndex::INITIAL,
            invocations_since_snapshot: 1,
            ..AgentStatusRecord::default()
        };

        let whole = update_status_with_new_entries(
            AgentMode::Durable,
            baseline.clone(),
            entries.clone(),
            &RetryConfig::default(),
        )
        .unwrap();
        assert_eq!(whole.invocations_since_snapshot, 2);

        let mut split = baseline;
        for (index, entry) in entries {
            split = update_status_with_new_entries(
                AgentMode::Durable,
                split,
                BTreeMap::from([(index, entry)]),
                &RetryConfig::default(),
            )
            .unwrap();
        }
        assert_eq!(split.invocations_since_snapshot, 2);
    }
}

/// The expected running invocation after its `AgentInvocationStarted` entry: it takes the
/// acceptance of its pending entry when there is one.
fn expect_started(
    status: &mut AgentStatusRecord,
    key: InvocationId,
    operation: InvocationOperation,
    timestamp: Timestamp,
) {
    let pending = status
        .pending_invocations
        .iter()
        .find(|pending| pending.has_idempotency_key(&key));
    let request = InvocationRequestRef {
        index: status.oplog_idx,
        accepted_at: pending.map_or(timestamp, |pending| pending.timestamp),
        operation: Some(
            pending
                .and_then(|pending| pending.operation.clone())
                .unwrap_or(operation),
        ),
        creation_record: None,
    };
    status.running.start(key, request, timestamp);
}

/// The expected result of the running invocation `key` at the current entry. A result other
/// than a retry marker ends the running invocation.
fn expect_ended(
    status: &mut AgentStatusRecord,
    key: InvocationId,
    end: InvocationEnd,
    timestamp: Timestamp,
) {
    let request = status
        .running
        .get(&key)
        .filter(|running| running.is_executing())
        .map(|running| running.request().clone());
    status.invocation_results.insert(
        key,
        InvocationResultPosition {
            stderr: Default::default(),
            terminal: status.oplog_idx,
            request: request.as_ref().map(|request| request.index),
            end,
            operation: request
                .as_ref()
                .and_then(|request| request.operation.clone()),
            accepted_at: request.as_ref().map(|request| request.accepted_at),
            changed_at: timestamp,
            creation_record: None,
        },
    );
    if end == InvocationEnd::Retrying {
        let index = status.oplog_idx;
        status.running.record_change(&key, index, timestamp);
    } else if request.is_some() {
        status.running.end(&key, None);
    }
}

/// The expected running invocations after an entry that changes the state of every executing
/// one without ending it.
fn expect_running_changed(status: &mut AgentStatusRecord, timestamp: Timestamp) {
    let index = status.oplog_idx;
    status.running.record_change_of_all(index, timestamp);
}

/// The full positions that one fold over `entries` gives, with the entries at their indexes.
fn fold_positions(
    entries: &[OplogEntry],
) -> (
    Vec<(InvocationId, InvocationResultPosition)>,
    Option<RunningInvocation>,
) {
    let entries = entries
        .iter()
        .cloned()
        .enumerate()
        .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 1), entry))
        .collect::<BTreeMap<_, _>>();
    let mut requests = InvocationRequests::default();
    let mut results = Vec::new();
    fold_invocation_result_entries(
        &mut requests,
        &DeletedRegions::default(),
        &entries,
        |key, position| results.push((*key, position)),
    );
    (results, requests.running.executing().next().cloned())
}

#[test]
fn a_finished_invocation_keeps_its_acceptance_operation_and_change_time() {
    let key = InvocationId(Uuid::new_v4());
    let pending = pending_invocation_entry(&key);
    let started = started_invocation(&key);
    let finished = finished_invocation(&key);
    let (results, running) = fold_positions(&[pending.clone(), started.clone(), finished.clone()]);

    assert_eq!(running, None);
    assert_eq!(
        results,
        vec![(
            key,
            InvocationResultPosition {
                stderr: Default::default(),
                terminal: OplogIndex::from_u64(3),
                request: Some(OplogIndex::from_u64(2)),
                end: InvocationEnd::Completed,
                operation: Some(InvocationOperation::Method("agent:method".to_string())),
                // The acceptance is the pending entry, not the start.
                accepted_at: Some(pending.timestamp()),
                changed_at: finished.timestamp(),
                creation_record: None,
            }
        )]
    );
}

#[test]
fn every_result_entry_gives_its_end() {
    let (cancelled, failed, exited, retried) = (
        InvocationId(Uuid::new_v4()),
        InvocationId(Uuid::new_v4()),
        InvocationId(Uuid::new_v4()),
        InvocationId(Uuid::new_v4()),
    );
    let ends = |entries: Vec<OplogEntry>| {
        fold_positions(&entries)
            .0
            .into_iter()
            .map(|(key, position)| (key, position.end))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        ends(vec![
            pending_invocation_entry(&cancelled),
            OplogEntry::cancel_pending_invocation(cancelled, None, None),
        ]),
        vec![(cancelled, InvocationEnd::Withdrawn)]
    );
    assert_eq!(
        ends(vec![
            started_invocation(&failed),
            OplogEntry::agent_invocation_failed(
                None,
                failed,
                AgentError::InternalError("gave up".into()),
                OplogIndex::INITIAL,
                false,
            ),
        ]),
        vec![(failed, InvocationEnd::Failed)]
    );
    assert_eq!(
        ends(vec![started_invocation(&exited), OplogEntry::exited()]),
        vec![(exited, InvocationEnd::Failed)]
    );
    assert_eq!(
        ends(vec![
            started_invocation(&retried),
            invocation_error(&retried)
        ]),
        vec![(retried, InvocationEnd::Retrying)]
    );
    // A rejection after its cancellation is a failure that keeps the cancelled request.
    let (results, _) = fold_positions(&[
        pending_invocation_entry(&cancelled),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(cancelled),
            AgentError::PermissionDenied("denied".to_string()),
            OplogIndex::INITIAL,
            None,
            None,
            None,
        ),
    ]);
    let rejection = &results.last().unwrap().1;
    assert_eq!(rejection.end, InvocationEnd::Failed);
    assert_eq!(rejection.request, Some(OplogIndex::INITIAL));
    assert_eq!(
        rejection.operation,
        Some(InvocationOperation::Method("agent:method".to_string()))
    );
}

#[test]
fn a_retry_marker_a_suspension_and_a_resume_change_the_running_invocation_without_ending_it() {
    let key = InvocationId(Uuid::new_v4());
    let started = started_invocation(&key);
    let suspended = OplogEntry::suspend();
    let (results, running) =
        fold_positions(&[started.clone(), invocation_error(&key), suspended.clone()]);

    let running = running.expect("the invocation still runs");
    assert_eq!(*running.key(), key);
    assert_eq!(running.request().index, OplogIndex::from_u64(1));
    // Started without a pending entry: the start is the acceptance.
    assert_eq!(running.request().accepted_at, started.timestamp());
    assert_eq!(
        running.phase(),
        &RunningPhase::Executing {
            last_change: OplogIndex::from_u64(3),
            last_change_at: suspended.timestamp(),
            returned: None,
        }
    );
    assert_eq!(results.len(), 1);

    // Startup writes `Resumed` when it resumes an interrupted invocation.
    let resumed = OplogEntry::resumed(None);
    let (_, running) = fold_positions(&[started, OplogEntry::interrupted(), resumed.clone()]);
    let running = running.expect("the invocation still runs");
    assert_eq!(
        running.phase(),
        &RunningPhase::Executing {
            last_change: OplogIndex::from_u64(3),
            last_change_at: resumed.timestamp(),
            returned: None,
        }
    );
}

#[test]
fn an_external_payload_keeps_the_operation_of_its_entry() {
    let key = InvocationId(Uuid::new_v4());
    let OplogEntry::PendingAgentInvocation {
        timestamp,
        not_before,
        invocation_id,
        operation,
        trace_id,
        trace_states,
        invocation_context,
        ..
    } = pending_invocation_entry(&key)
    else {
        unreachable!()
    };
    let external = OplogEntry::PendingAgentInvocation {
        ancestors: Default::default(),
        timestamp,
        not_before,
        invocation_id,
        operation,
        payload: OplogPayload::External {
            payload_id: golem_common::model::oplog::PayloadId(Uuid::new_v4()),
            md5_hash: Vec::new(),
            cached: None,
        },
        trace_id,
        trace_states,
        invocation_context,
        caller_waits: true,
        creation_record: None,
    };
    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        BTreeMap::from([
            (OplogIndex::from_u64(1), external),
            (
                OplogIndex::from_u64(2),
                OplogEntry::cancel_pending_invocation(key, None, None),
            ),
        ]),
        &RetryConfig::default(),
    )
    .unwrap();

    let position = status.invocation_results.position(&key).unwrap();
    assert_eq!(
        position.operation,
        Some(InvocationOperation::Method("agent:method".to_string()))
    );
    assert_eq!(position.request, Some(OplogIndex::from_u64(1)));
    assert_eq!(position.accepted_at, Some(timestamp));
}

#[test]
fn a_pending_invocation_keeps_its_operation_in_the_status() {
    let key = InvocationId(Uuid::new_v4());
    let status = update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        BTreeMap::from([(OplogIndex::from_u64(1), pending_invocation_entry(&key))]),
        &RetryConfig::default(),
    )
    .unwrap();

    assert_eq!(
        status.pending_invocations[0].operation,
        Some(InvocationOperation::Method("agent:method".to_string()))
    );
}

#[test]
fn terminal_failure_time_survives_checkpoint_reconstruction_before_invocation_start() {
    use std::time::Duration;

    let key = InvocationId(Uuid::new_v4());
    let mut pending = pending_invocation_entry(&key);
    if let OplogEntry::PendingAgentInvocation { timestamp, .. } = &mut pending {
        *timestamp = Timestamp::from(1_699_999_999_000u64);
    }
    let mut failure = OplogEntry::error(
        None,
        OplogErrorKind::Recovery,
        None,
        AgentError::InternalError("primary instantiation failed".into()),
        OplogIndex::from_u64(1),
        Some(RetryPolicyState::Terminal),
        None,
        None,
    );
    let failed_at = Timestamp::from(1_700_000_000_000u64);
    if let OplogEntry::Error { timestamp, .. } = &mut failure {
        *timestamp = failed_at;
    }
    let entries = BTreeMap::from([
        (OplogIndex::from_u64(1), pending),
        (OplogIndex::from_u64(2), failure),
        (OplogIndex::from_u64(3), OplogEntry::restart()),
    ]);
    let fold = |status, entries| {
        update_status_with_new_entries(AgentMode::Durable, status, entries, &RetryConfig::default())
            .unwrap()
    };
    let full = fold(AgentStatusRecord::default(), entries.clone());
    let prefix = fold(
        AgentStatusRecord::default(),
        entries
            .range(..OplogIndex::from_u64(3))
            .map(|(k, v)| (*k, v.clone()))
            .collect(),
    );
    let checkpoint: AgentStatusRecord = golem_common::serialization::deserialize(
        &golem_common::serialization::serialize(&prefix).unwrap(),
    )
    .unwrap();
    let incremental = fold(
        checkpoint,
        BTreeMap::from([(OplogIndex::from_u64(3), OplogEntry::restart())]),
    );
    assert_eq!(full, incremental);
    assert_eq!(full.status, AgentStatus::Failed);
    assert_eq!(full.terminal_failure_at, Some(failed_at));
    assert_eq!(full.terminal_failure_index, Some(OplogIndex::from_u64(2)));
    assert!(full.invocation_results.position(&key).is_none());
    let summary = super::super::invocations::merge_invocations(
        &full,
        HashMap::new(),
        Timestamp::from(1_700_000_001_000u64),
        Some(key),
    );
    assert_eq!(summary.len(), 1);
    assert_eq!(
        summary[0].state,
        super::super::invocations::InvocationState::Failed
    );
    assert_eq!(summary[0].changed_at, failed_at);
    assert_eq!(summary[0].last_change, OplogIndex::from_u64(2));
    assert_eq!(
        super::super::retention::deadline(Some(key), &full, Duration::from_secs(17)),
        Some(
            jiff::Timestamp::from_millisecond(failed_at.to_millis() as i64).unwrap()
                + Duration::from_secs(17)
        )
    );
    let repaired = fold(
        full,
        BTreeMap::from([(OplogIndex::from_u64(4), OplogEntry::recovery_succeeded())]),
    );
    assert_eq!(repaired.status, AgentStatus::Idle);
    assert_eq!(repaired.terminal_failure_at, None);
    assert_eq!(repaired.terminal_failure_index, None);
}

#[test]
fn retention_skips_unrepresentable_persisted_deadlines() {
    use std::time::Duration;

    let key = InvocationId(Uuid::new_v4());
    let mut status = AgentStatusRecord {
        status: AgentStatus::Failed,
        terminal_failure_at: Some(Timestamp::from(5_000u64)),
        ..Default::default()
    };
    assert_eq!(
        super::super::retention::deadline(Some(key), &status, Duration::from_secs(17)),
        jiff::Timestamp::from_millisecond(22_000).ok()
    );
    for lifetime in [Duration::MAX, Duration::from_secs(10_000_000_000_000)] {
        assert_eq!(
            super::super::retention::deadline(Some(key), &status, lifetime),
            None
        );
    }
    status.terminal_failure_at =
        Some(serde_json::from_str::<Timestamp>("\"1969-12-31T23:59:59.000Z\"").unwrap());
    assert_eq!(
        super::super::retention::deadline(Some(key), &status, Duration::ZERO),
        None
    );
}

#[test]
fn retention_after_retry_uses_recovery_give_up_at_every_checkpoint_cut() {
    let key = InvocationId(Uuid::new_v4());
    let mut retry = invocation_error(&key);
    if let OplogEntry::Error { timestamp, .. } = &mut retry {
        *timestamp = Timestamp::from(3_000u64);
    }
    let mut failure = OplogEntry::error(
        None,
        OplogErrorKind::Recovery,
        None,
        AgentError::InternalError("primary instantiation failed".into()),
        OplogIndex::from_u64(1),
        Some(RetryPolicyState::Terminal),
        None,
        None,
    );
    if let OplogEntry::Error { timestamp, .. } = &mut failure {
        *timestamp = Timestamp::from(5_000u64);
    }
    let entries = BTreeMap::from([
        (OplogIndex::from_u64(1), pending_invocation_entry(&key)),
        (OplogIndex::from_u64(2), started_invocation(&key)),
        (OplogIndex::from_u64(3), retry),
        (OplogIndex::from_u64(4), failure),
        (OplogIndex::from_u64(5), OplogEntry::restart()),
    ]);
    let fold = |status, entries| {
        update_status_with_new_entries(AgentMode::Durable, status, entries, &RetryConfig::default())
            .unwrap()
    };
    let expected = jiff::Timestamp::from_millisecond(22_000).unwrap();
    for cut in 0..=5 {
        let prefix = fold(
            AgentStatusRecord::default(),
            entries
                .range(..=OplogIndex::from_u64(cut))
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
        );
        let deadline = super::super::retention::deadline(
            Some(key),
            &prefix,
            std::time::Duration::from_secs(17),
        );
        assert_eq!(deadline, (cut >= 4).then_some(expected), "cut {cut}");
        let checkpoint: AgentStatusRecord = golem_common::serialization::deserialize(
            &golem_common::serialization::serialize(&prefix).unwrap(),
        )
        .unwrap();
        let rebuilt = fold(
            checkpoint,
            entries
                .range(OplogIndex::from_u64(cut + 1)..)
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
        );
        assert_eq!(
            super::super::retention::deadline(
                Some(key),
                &rebuilt,
                std::time::Duration::from_secs(17)
            ),
            Some(expected),
            "cut {cut}",
        );
    }
}

#[test]
fn cancelled_standalone_retention_survives_every_checkpoint_cut() {
    let key = InvocationId(Uuid::new_v4());
    let mut pending = pending_invocation_entry(&key);
    if let OplogEntry::PendingAgentInvocation { timestamp, .. } = &mut pending {
        *timestamp = Timestamp::from(1_000u64);
    }
    let mut cancelled = OplogEntry::cancel_pending_invocation(key, None, None);
    if let OplogEntry::CancelPendingInvocation { timestamp, .. } = &mut cancelled {
        *timestamp = Timestamp::from(5_000u64);
    }
    let entries = BTreeMap::from([
        (OplogIndex::from_u64(1), pending),
        (OplogIndex::from_u64(2), cancelled),
        (OplogIndex::from_u64(3), OplogEntry::restart()),
    ]);
    let fold = |status, entries| {
        update_status_with_new_entries(AgentMode::Durable, status, entries, &RetryConfig::default())
            .unwrap()
    };
    let expected = jiff::Timestamp::from_millisecond(22_000).unwrap();
    for cut in 0..=3 {
        let prefix = fold(
            AgentStatusRecord::default(),
            entries
                .range(..=OplogIndex::from_u64(cut))
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
        );
        assert_eq!(
            super::super::retention::deadline(
                Some(key),
                &prefix,
                std::time::Duration::from_secs(17)
            ),
            (cut >= 2).then_some(expected),
            "premature retention at cut {cut}",
        );
        let checkpoint: AgentStatusRecord = golem_common::serialization::deserialize(
            &golem_common::serialization::serialize(&prefix).unwrap(),
        )
        .unwrap();
        let rebuilt = fold(
            checkpoint,
            entries
                .range(OplogIndex::from_u64(cut + 1)..)
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
        );
        assert_eq!(
            super::super::retention::deadline(
                Some(key),
                &rebuilt,
                std::time::Duration::from_secs(17)
            ),
            Some(expected),
            "lost or shifted cancellation deadline at cut {cut}",
        );
    }
}

/// Whether an invocation runs after each of `entries`, folded from no running invocation.
fn running_after(
    deleted_regions: &DeletedRegions,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> RunningAfter {
    fold_invocation_result_entries(
        &mut InvocationRequests::default(),
        deleted_regions,
        entries,
        |_, _| {},
    )
}

mod status_baseline {
    use super::region_fold::{
        assisted_strategy, automatic_admission, failed, idx, manual_pending_update, revision,
    };
    use super::*;
    use golem_common::model::card::{AgentCardHolder, CardHolder, CardId, StoredCard};
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamCancellationRequest,
        StreamConsumerCancelIntentRecord, StreamEndpointSide, StreamError, StreamRecordReference,
        StreamRegistrationInvocation, StreamSessionKey, StreamTerminal, StreamTerminalAuthor,
    };
    use golem_common::model::oplog::types::SerializableIpAddresses;
    use golem_common::model::oplog::{
        HostRequest, HostRequestSocketsResolveName, HostResponse, HostResponseSocketsResolveName,
    };
    use golem_common::model::retry_policy::RetryPolicyState;
    use golem_common::model::webhook::{
        PendingInvocationRemovalReason, WebhookKind, WebhookOptions,
    };
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;
    use std::collections::VecDeque;
    use test_r::test;

    /// One generated entry. A choice selects an earlier entry or value of the sequence by
    /// position. A generated entry that has nothing to select gives a plain lifecycle entry.
    #[derive(Clone, Debug)]
    enum Generated {
        Pending,
        Started,
        Finished,
        FinishedAwaitingSettlement,
        Settled,
        Cancelled(u8),
        CancelRequested(u8, bool),
        InvocationFailed(u8),
        InFunctionRetry(u8),
        RecoveryFailed,
        TerminalRecoveryFailure(u16),
        RecoverySucceeded,
        GrowMemory(u8),
        CreateResource,
        DropResource(u8),
        Snapshot(bool),
        SnapshotConfirmed,
        Interrupted,
        Suspended,
        Exited,
        Restarted,
        ActivatePlugin(bool),
        DeactivatePlugin(bool),
        AutomaticAdmission,
        SnapshotBasedAdmission,
        AssistedStrategy(u8, u8),
        UpdateSucceeded(u8),
        UpdateFailed,
        Revert(u8),
        StreamSessionPrepared,
        StreamCancelIntent(u8),
        CardRevokeQueued,
        CardRevoked(u8),
        CardDerived,
        CardTransferQueued(u8),
        CardTransferStarted(u8),
        CardTransferConfirmed(u8),
        CardTransferReceived,
        EntityStart(u8, bool),
        EntityEnd(u8),
        EntityDelivered(u8),
        SetRetryPolicy(bool),
        RemoveRetryPolicy(bool),
        ProcessorCheckpoint(bool, u8),
        CardInstallQueued,
        CardInstalled(u8),
        CardRevokedCascade(u8),
        NameLookupStart(u8),
        NameLookupEnd(u8),
        ExportForkAdmitted(u8),
        /// A webhook with the next number, one-shot when `true`.
        WebhookCreated(bool),
        PromiseCreated,
        WebhookClosed(u8),
        WebhookGate(u8, bool),
        /// A delivery of the picked webhook, with a body of the given size.
        WebhookDelivery(u8, u8),
        /// The removal of the picked pending invocation: ordinary when the reason is `0`,
        /// by age when `1`, after failed reruns otherwise.
        DeliveryRemoved(u8, u8),
        PromiseCompleted(u8),
    }

    fn generated() -> impl Strategy<Value = Generated> {
        prop_oneof![
            Just(Generated::Pending),
            Just(Generated::Started),
            Just(Generated::Finished),
            Just(Generated::FinishedAwaitingSettlement),
            Just(Generated::Settled),
            any::<u8>().prop_map(Generated::Cancelled),
            (any::<u8>(), any::<bool>())
                .prop_map(|(choice, entity)| Generated::CancelRequested(choice, entity)),
            any::<u8>().prop_map(Generated::InvocationFailed),
            any::<u8>().prop_map(Generated::InFunctionRetry),
            Just(Generated::RecoveryFailed),
            any::<u16>().prop_map(Generated::TerminalRecoveryFailure),
            Just(Generated::RecoverySucceeded),
            any::<u8>().prop_map(Generated::GrowMemory),
            Just(Generated::CreateResource),
            any::<u8>().prop_map(Generated::DropResource),
            any::<bool>().prop_map(Generated::Snapshot),
            Just(Generated::SnapshotConfirmed),
            Just(Generated::Interrupted),
            Just(Generated::Suspended),
            Just(Generated::Exited),
            Just(Generated::Restarted),
            any::<bool>().prop_map(Generated::ActivatePlugin),
            any::<bool>().prop_map(Generated::DeactivatePlugin),
            Just(Generated::AutomaticAdmission),
            Just(Generated::SnapshotBasedAdmission),
            (any::<u8>(), any::<u8>())
                .prop_map(|(admission, snapshot)| Generated::AssistedStrategy(admission, snapshot)),
            any::<u8>().prop_map(Generated::UpdateSucceeded),
            Just(Generated::UpdateFailed),
            any::<u8>().prop_map(Generated::Revert),
            Just(Generated::StreamSessionPrepared),
            any::<u8>().prop_map(Generated::StreamCancelIntent),
            Just(Generated::CardRevokeQueued),
            any::<u8>().prop_map(Generated::CardRevoked),
            Just(Generated::CardDerived),
            any::<u8>().prop_map(Generated::CardTransferQueued),
            any::<u8>().prop_map(Generated::CardTransferStarted),
            any::<u8>().prop_map(Generated::CardTransferConfirmed),
            Just(Generated::CardTransferReceived),
            (any::<u8>(), any::<bool>())
                .prop_map(|(parent, entity)| Generated::EntityStart(parent, entity)),
            any::<u8>().prop_map(Generated::EntityEnd),
            any::<u8>().prop_map(Generated::EntityDelivered),
            any::<bool>().prop_map(Generated::SetRetryPolicy),
            any::<bool>().prop_map(Generated::RemoveRetryPolicy),
            (any::<bool>(), any::<u8>())
                .prop_map(|(second, confirmed)| Generated::ProcessorCheckpoint(second, confirmed)),
            Just(Generated::CardInstallQueued),
            any::<u8>().prop_map(Generated::CardInstalled),
            any::<u8>().prop_map(Generated::CardRevokedCascade),
            any::<u8>().prop_map(Generated::NameLookupStart),
            any::<u8>().prop_map(Generated::NameLookupEnd),
            any::<u8>().prop_map(Generated::ExportForkAdmitted),
            any::<bool>().prop_map(Generated::WebhookCreated),
            Just(Generated::PromiseCreated),
            any::<u8>().prop_map(Generated::WebhookClosed),
            (any::<u8>(), any::<bool>())
                .prop_map(|(pick, open)| Generated::WebhookGate(pick, open)),
            (any::<u8>(), any::<u8>())
                .prop_map(|(pick, size)| Generated::WebhookDelivery(pick, size)),
            (any::<u8>(), any::<u8>())
                .prop_map(|(pick, reason)| Generated::DeliveryRemoved(pick, reason)),
            any::<u8>().prop_map(Generated::PromiseCompleted),
        ]
    }

    /// The plugin grants of the generated oplog.
    const GRANTS: [PluginInstallationId; 2] = [
        PluginInstallationId(Uuid::from_u128(1)),
        PluginInstallationId(Uuid::from_u128(2)),
    ];

    /// The grants that the bits of `choice` select: bit 0 selects the first grant, bit 1 the
    /// second.
    fn grants(choice: u8) -> HashSet<PluginInstallationId> {
        GRANTS
            .iter()
            .enumerate()
            .filter(|(bit, _)| choice & (1 << bit) != 0)
            .map(|(_, grant_id)| *grant_id)
            .collect()
    }

    /// A card transfer of the generated oplog: its id, its source card and the derived child.
    #[derive(Clone)]
    struct Transfer {
        id: Uuid,
        source_card_id: CardId,
        child: StoredCard,
    }

    #[derive(Default)]
    struct State {
        keys: Vec<InvocationId>,
        current: Option<InvocationId>,
        settling: Option<InvocationId>,
        automatic_admissions: Vec<u64>,
        snapshots: Vec<u64>,
        lookups: Vec<OplogIndex>,
        resources: Vec<AgentResourceId>,
        snapshot_name: Option<FilesystemSnapshotName>,
        sessions: Vec<StreamSessionKey>,
        queued_revokes: Vec<(OplogIndex, CardId)>,
        queued_installs: Vec<(OplogIndex, CardId)>,
        installed: Vec<CardId>,
        transfers: Vec<Transfer>,
        starts: Vec<OplogIndex>,
        next_number: u64,
        webhooks: Vec<u64>,
        promises: Vec<u64>,
        entries: BTreeMap<OplogIndex, OplogEntry>,
    }

    /// The element of `values` that `choice` selects, if `values` is not empty.
    fn select<T: Clone>(values: &[T], choice: u8) -> Option<T> {
        (!values.is_empty()).then(|| values[usize::from(choice) % values.len()].clone())
    }

    /// The region from an earlier entry after `Create`, selected by `choice`, to the entry before
    /// `index`. `None` when no entry is between `Create` and `index - 1`.
    fn earlier_region(choice: u8, index: u64) -> Option<OplogRegion> {
        (index > 3).then(|| {
            OplogRegion::from_index_range(idx(2 + u64::from(choice) % (index - 3))..=idx(index - 1))
        })
    }

    /// The card holder agent of `name`. Each name of at most 11 bytes gives its own agent.
    fn holder(name: &str) -> CardHolder {
        CardHolder::Agent(AgentCardHolder {
            environment_id: EnvironmentId(Uuid::from_u128(7)),
            agent_id: AgentId::from_parts(
                7,
                name.bytes().fold(0, |h, byte| (h << 8) | u128::from(byte)),
            ),
        })
    }

    fn stream_session(record: StreamSessionRecord) -> OplogEntry {
        OplogEntry::StreamSession {
            timestamp: Timestamp::from(1_000),
            entity_parent_start_index: None,
            record: OplogPayload::Inline(Box::new(record)),
            summary: None,
            tool_contract: None,
        }
    }

    fn entity_start(parent: Option<OplogIndex>, entity: bool) -> OplogEntry {
        OplogEntry::Start {
            timestamp: Timestamp::from(1_000),
            parent_start_index: parent,
            function_name: if entity {
                HostFunctionName::GolemEntityInvoke
            } else {
                HostFunctionName::Custom("protocol".into())
            },
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        }
    }

    /// The entry of `generated` at `index`, and the state after it.
    fn entry(mut state: State, index: u64, generated: &Generated) -> (State, OplogEntry) {
        let timestamp = Timestamp::from(1_000);
        let retry_policy_names = ["first", "second"];
        let resource_type_id = || ResourceTypeId {
            name: "resource".to_string(),
            owner: "test:resources".to_string(),
        };
        let entry = match generated {
            Generated::Pending => {
                let key = InvocationId(Uuid::new_v4());
                state.keys.push(key);
                pending_invocation_entry(&key)
            }
            Generated::Started => {
                let key = state
                    .keys
                    .first()
                    .copied()
                    .unwrap_or_else(|| InvocationId(Uuid::new_v4()));
                state.current = Some(key);
                started_invocation(&key)
            }
            Generated::Finished => {
                let key = state
                    .current
                    .take()
                    .unwrap_or_else(|| InvocationId(Uuid::new_v4()));
                state.keys.retain(|pending| *pending != key);
                finished_invocation(&key)
            }
            Generated::FinishedAwaitingSettlement => {
                let key = state
                    .current
                    .take()
                    .unwrap_or_else(|| InvocationId(Uuid::new_v4()));
                state.keys.retain(|pending| *pending != key);
                state.settling = Some(key);
                let mut entry = finished_invocation(&key);
                if let OplogEntry::AgentInvocationFinished {
                    awaits_settlement, ..
                } = &mut entry
                {
                    *awaits_settlement = true;
                }
                entry
            }
            Generated::Settled => OplogEntry::AgentInvocationSettled {
                timestamp,
                invocation_id: state
                    .settling
                    .take()
                    .unwrap_or_else(|| InvocationId(Uuid::new_v4())),
                consumed_fuel: 0,
            },
            Generated::Cancelled(choice) => match select(&state.keys, *choice) {
                Some(key) => {
                    state.keys.retain(|pending| *pending != key);
                    OplogEntry::CancelPendingInvocation {
                        timestamp,
                        invocation_id: key,
                        requester: None,
                        removal_reason: None,
                    }
                }
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::CancelRequested(choice, entity) => OplogEntry::invocation_cancel_requested(
                state
                    .current
                    .or(state.settling)
                    .unwrap_or(InvocationId(Uuid::nil())),
                entity.then(|| select(&state.starts, *choice)).flatten(),
            ),
            Generated::InvocationFailed(count) => OplogEntry::error(
                None,
                OplogErrorKind::Invocation,
                Some(
                    state
                        .current
                        .unwrap_or_else(|| InvocationId(Uuid::new_v4())),
                ),
                AgentError::TransientError("failed".to_string()),
                OplogIndex::INITIAL,
                Some(RetryPolicyState::Counter(u32::from(*count))),
                None,
                None,
            ),
            Generated::InFunctionRetry(choice) => match select(&state.starts, *choice) {
                Some(start_index) => OplogEntry::error(
                    None,
                    OplogErrorKind::Invocation,
                    state.current,
                    AgentError::TransientError("retried in the call".to_string()),
                    idx(index - 1),
                    Some(RetryPolicyState::Counter(1)),
                    Some(Timestamp::from(2_000 + u64::from(*choice))),
                    Some(start_index),
                ),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::RecoveryFailed => OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                AgentError::TransientError("recovery failed".to_string()),
                OplogIndex::INITIAL,
                None,
                None,
                None,
            ),
            Generated::TerminalRecoveryFailure(offset) => OplogEntry::Error {
                timestamp: Timestamp::from(1_000 + u64::from(*offset)),
                entity_parent_start_index: None,
                kind: OplogErrorKind::Recovery,
                invocation_id: None,
                error: AgentError::InternalError("recovery failed permanently".into()),
                retry_from: OplogIndex::INITIAL,
                retry_policy_state: Some(RetryPolicyState::Terminal),
                retry_at: None,
                retrying_start_index: None,
            },
            Generated::RecoverySucceeded => OplogEntry::RecoverySucceeded { timestamp },
            Generated::GrowMemory(delta) => OplogEntry::GrowMemory {
                timestamp,
                delta: u64::from(*delta) * 65536,
            },
            Generated::CreateResource => {
                let id = AgentResourceId(index);
                state.resources.push(id);
                OplogEntry::CreateResource {
                    timestamp,
                    entity_parent_start_index: None,
                    id,
                    resource_type_id: resource_type_id(),
                }
            }
            Generated::DropResource(choice) => match select(&state.resources, *choice) {
                Some(id) => {
                    state.resources.retain(|resource| *resource != id);
                    OplogEntry::DropResource {
                        timestamp,
                        entity_parent_start_index: None,
                        id,
                        resource_type_id: resource_type_id(),
                    }
                }
                None => OplogEntry::Suspend { timestamp },
            },
            Generated::Snapshot(named) => {
                state.snapshots.push(index);
                state.snapshot_name = named.then(FilesystemSnapshotName::periodic);
                update_fields_snapshot(state.snapshot_name.clone())
            }
            Generated::SnapshotConfirmed => match state.snapshot_name.clone() {
                Some(name) => OplogEntry::snapshot_confirmed(name),
                None => OplogEntry::Exited { timestamp },
            },
            Generated::Interrupted => OplogEntry::Interrupted { timestamp },
            Generated::Suspended => OplogEntry::Suspend { timestamp },
            Generated::Exited => OplogEntry::Exited { timestamp },
            Generated::Restarted => OplogEntry::Restart { timestamp },
            Generated::ActivatePlugin(second) => OplogEntry::ActivatePlugin {
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
                timestamp,
                installation_id: GRANTS[usize::from(*second)],
            },
            Generated::DeactivatePlugin(second) => OplogEntry::DeactivatePlugin {
                requester: Box::new(golem_common::model::caller::Caller::anonymous()),
                timestamp,
                installation_id: GRANTS[usize::from(*second)],
            },
            Generated::AutomaticAdmission => {
                state.automatic_admissions.push(index);
                automatic_admission(index + 1)
            }
            Generated::SnapshotBasedAdmission => manual_pending_update(index + 1, None),
            Generated::AssistedStrategy(admission, snapshot) => match (
                select(&state.automatic_admissions, *admission),
                select(&state.snapshots, *snapshot),
            ) {
                (Some(admission), Some(snapshot)) => {
                    assisted_strategy(admission + 1, admission, 1, snapshot, None)
                }
                _ => OplogEntry::Interrupted { timestamp },
            },
            Generated::UpdateSucceeded(choice) => OplogEntry::successful_update(
                revision(index + 1),
                10,
                None,
                grants(*choice),
                None,
                None,
            ),
            Generated::UpdateFailed => failed(index + 1, None),
            Generated::Revert(choice) => earlier_region(*choice, index).map_or(
                OplogEntry::Interrupted { timestamp },
                |region| {
                    OplogEntry::revert(
                        region,
                        ComponentRevision::INITIAL,
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    )
                },
            ),
            Generated::StreamSessionPrepared => {
                let mut key = crate::durable_host::durable_stream::tests::identity().invocation;
                key.idempotency_key = InvocationId(Uuid::new_v4());
                state.sessions.push(key.clone());
                stream_session(StreamSessionRecord::Prepared(
                    crate::services::worker_fork::lineage::tests::prepared(&key),
                ))
            }
            Generated::StreamCancelIntent(choice) => match select(&state.sessions, *choice) {
                Some(key) => stream_session(StreamSessionRecord::ConsumerCancelIntent(
                    StreamConsumerCancelIntentRecord {
                        format_version: 1,
                        session_key: StreamRegistrationInvocation::Remote(key),
                        consumer_invocation: InvocationId(Uuid::new_v4()),
                        source: StreamRecordReference::Local(LocalStreamId(idx(index))),
                        epoch: u64::from(*choice),
                        cancellation: StreamCancellationRequest {
                            direction: SessionStreamRole::Output,
                            side: StreamEndpointSide::Consumer,
                            authored_by: StreamTerminalAuthor::Host,
                            terminal: StreamTerminal::Failed(StreamError::Interrupted(
                                "stream cancelled".into(),
                            )),
                        },
                    },
                )),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::CardRevokeQueued => {
                let card_id = CardId::new();
                state.queued_revokes.push((idx(index), card_id));
                OplogEntry::card_event_queued(None, Box::new(QueuedCardEvent::revoke(card_id)))
            }
            Generated::CardRevoked(choice) => {
                let (queued_event_index, card_id) = select(&state.queued_revokes, *choice)
                    .unwrap_or_else(|| (idx(index), CardId::new()));
                OplogEntry::CardRevoked {
                    timestamp,
                    entity_parent_start_index: None,
                    queued_event_index,
                    card_id,
                    wallet_generation: 1,
                }
            }
            Generated::CardDerived => {
                let transfer = Transfer {
                    id: Uuid::new_v4(),
                    source_card_id: CardId::new(),
                    child: StoredCard::from(test_card(CardId::new())),
                };
                state.transfers.push(transfer.clone());
                OplogEntry::CardDerived {
                    timestamp,
                    entity_parent_start_index: None,
                    card: Box::new(transfer.child),
                    wallet_generation: 0,
                    transfer_id: Some(transfer.id),
                }
            }
            Generated::CardTransferQueued(choice) => match select(&state.transfers, *choice) {
                Some(transfer) => OplogEntry::card_event_queued(
                    None,
                    Box::new(QueuedCardEvent::transfer_started_with_source(
                        transfer.id,
                        transfer.source_card_id,
                        transfer.child,
                        holder("target"),
                    )),
                ),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::CardTransferStarted(choice) => match select(&state.transfers, *choice) {
                Some(transfer) => OplogEntry::card_transfer_started(
                    None,
                    transfer.id,
                    transfer.source_card_id,
                    holder("source"),
                    holder("target"),
                    1,
                ),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::CardTransferConfirmed(choice) => match select(&state.transfers, *choice) {
                Some(transfer) => OplogEntry::card_transfer_confirmed(
                    None,
                    transfer.id,
                    transfer.source_card_id,
                    transfer.child.card_id(),
                    holder("target"),
                ),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::CardTransferReceived => OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    Uuid::new_v4(),
                    CardId::new(),
                    test_card(CardId::new()),
                )),
            ),
            Generated::EntityStart(choice, entity) => {
                let parent = select(&state.starts, *choice);
                state.starts.push(idx(index));
                entity_start(parent, *entity)
            }
            Generated::EntityEnd(choice) => match select(&state.starts, *choice) {
                Some(start_index) => OplogEntry::End {
                    timestamp,
                    start_index,
                    response: None,
                    forced_commit: false,
                    span_finished: None,
                    span_attributes: None,
                    tool_contract: None,
                },
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::EntityDelivered(choice) => match select(&state.starts, *choice) {
                Some(start_index) => OplogEntry::CompletionDelivered {
                    timestamp,
                    start_index,
                },
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::SetRetryPolicy(second) => OplogEntry::SetRetryPolicy {
                timestamp,
                entity_parent_start_index: None,
                invocation_id: None,
                policy: Box::new(golem_common::model::retry_policy::NamedRetryPolicy {
                    name: retry_policy_names[usize::from(*second)].to_string(),
                    priority: 1,
                    predicate: golem_common::model::retry_policy::Predicate::True,
                    policy: golem_common::model::retry_policy::RetryPolicy::Immediate,
                }),
            },
            Generated::RemoveRetryPolicy(second) => OplogEntry::RemoveRetryPolicy {
                timestamp,
                entity_parent_start_index: None,
                invocation_id: None,
                name: retry_policy_names[usize::from(*second)].to_string(),
            },
            Generated::ProcessorCheckpoint(second, confirmed) => {
                OplogEntry::OplogProcessorCheckpoint {
                    timestamp,
                    installation_id: GRANTS[usize::from(*second)],
                    target_agent_id: AgentId::from_parts(8, 1),
                    confirmed_up_to: idx((index - 1).saturating_sub(u64::from(*confirmed) % 3)),
                    sending_up_to: idx(index - 1),
                    last_batch_start: OplogIndex::NONE,
                    source_component_revision: ComponentRevision::INITIAL,
                    delivery: None,
                }
            }
            Generated::CardInstallQueued => {
                let card_id = CardId::new();
                state.queued_installs.push((idx(index), card_id));
                OplogEntry::card_event_queued(
                    None,
                    Box::new(QueuedCardEvent::install(test_card(card_id))),
                )
            }
            Generated::CardInstalled(choice) => {
                let (queued_event_index, card_id) = select(&state.queued_installs, *choice)
                    .map_or((None, CardId::new()), |(queued, card_id)| {
                        (Some(queued), card_id)
                    });
                state
                    .queued_installs
                    .retain(|(_, queued)| *queued != card_id);
                state.installed.push(card_id);
                OplogEntry::card_installed(
                    None,
                    queued_event_index,
                    Box::new(test_card(card_id).into()),
                    1,
                )
            }
            Generated::CardRevokedCascade(choice) => {
                let revoked_card_ids: Vec<CardId> = [
                    select(&state.installed, *choice),
                    select(&state.queued_revokes, *choice).map(|(_, card_id)| card_id),
                ]
                .into_iter()
                .flatten()
                .collect();
                state
                    .installed
                    .retain(|card_id| !revoked_card_ids.contains(card_id));
                OplogEntry::CardRevokedCascade {
                    timestamp,
                    entity_parent_start_index: None,
                    revoked_card_ids,
                    affected_wallets: Vec::new(),
                    local_wallet_generation: 1,
                }
            }
            Generated::NameLookupStart(choice) => {
                state.starts.push(idx(index));
                state.lookups.push(idx(index));
                OplogEntry::Start {
                    timestamp,
                    parent_start_index: None,
                    function_name: HostFunctionName::SocketsIpNameLookupResolveAddresses,
                    invocation_id: None,
                    observational_owner: None,
                    request: Some(OplogPayload::Inline(Box::new(
                        HostRequest::SocketsResolveName(HostRequestSocketsResolveName {
                            name: format!("host-{}", choice % 3),
                        }),
                    ))),
                    durable_function_type: DurableFunctionType::ReadRemote,
                    span_started: None,
                    denial: None,
                    creation_record: None,
                    tool_contract: None,
                }
            }
            Generated::NameLookupEnd(choice) => match select(&state.lookups, *choice) {
                Some(start_index) => OplogEntry::End {
                    timestamp,
                    start_index,
                    response: Some(OplogPayload::Inline(Box::new(
                        HostResponse::SocketsResolveName(HostResponseSocketsResolveName {
                            result: Ok(SerializableIpAddresses(vec![
                                std::net::IpAddr::from([10, 0, 0, *choice]).into(),
                            ])),
                        }),
                    ))),
                    forced_commit: false,
                    span_finished: None,
                    span_attributes: None,
                    tool_contract: None,
                },
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::ExportForkAdmitted(choice) => export_fork_admission(
                AgentId::from_parts(8, u128::from(choice % 4)),
                &format!("session-{}", choice % 3),
                u64::from(*choice),
            ),
            Generated::WebhookCreated(one_shot) => {
                let number = state.next_number;
                state.next_number += 1;
                state.webhooks.push(number);
                OplogEntry::webhook_created(
                    number,
                    if *one_shot {
                        WebhookKind::OneShot
                    } else {
                        WebhookKind::Multishot
                    },
                    Box::new(WebhookOptions {
                        methods: vec!["POST".into()],
                        max_body_bytes: 1024,
                        buffered_count: 4,
                    }),
                    None,
                )
            }
            Generated::PromiseCreated => {
                let number = state.next_number;
                state.next_number += 1;
                state.promises.push(number);
                OplogEntry::promise_created(
                    number,
                    OplogPayload::Inline(Box::new(golem_common::schema::SchemaGraph::anonymous(
                        golem_common::schema::SchemaType::u64(),
                    ))),
                    state
                        .current
                        .unwrap_or_else(|| InvocationId(Uuid::from_u128(u128::from(index)))),
                    None,
                )
            }
            Generated::WebhookClosed(choice) => match select(&state.webhooks, *choice) {
                Some(number) => OplogEntry::webhook_closed(number),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::WebhookGate(choice, open) => match select(&state.webhooks, *choice) {
                Some(number) => OplogEntry::webhook_gate(number, *open),
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::WebhookDelivery(choice, size) => match select(&state.webhooks, *choice) {
                Some(number) => {
                    let key = InvocationId(Uuid::new_v4());
                    state.keys.push(key);
                    webhook_delivery_entry(key, number, &vec![7; usize::from(*size)])
                }
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::DeliveryRemoved(choice, reason) => match select(&state.keys, *choice) {
                Some(key) => {
                    state.keys.retain(|pending| *pending != key);
                    OplogEntry::cancel_pending_invocation(
                        key,
                        None,
                        match reason % 3 {
                            0 => None,
                            1 => Some(PendingInvocationRemovalReason::Age),
                            _ => Some(PendingInvocationRemovalReason::Failed),
                        },
                    )
                }
                None => OplogEntry::Interrupted { timestamp },
            },
            Generated::PromiseCompleted(choice) => match select(&state.promises, *choice) {
                Some(number) => OplogEntry::promise_completed(
                    number,
                    OplogPayload::Inline(Box::new(promise_value(u64::from(*choice)))),
                ),
                None => OplogEntry::Interrupted { timestamp },
            },
        };
        (state, entry.rounded())
    }

    /// The oplog of `generated`: the `Create` of an agent at index 1, then one entry for each
    /// generated value. The bits 0 and 1 of `create` select the initial plugins ([`grants`]), and
    /// bit 2 sets `never_live`. The `Create` has the fingerprint that the generated export fork
    /// admissions name as their source.
    fn oplog(create: u8, generated: &[Generated]) -> BTreeMap<OplogIndex, OplogEntry> {
        let mut create_entry = TestCase::builder(1).build().entries[0].oplog_entry.clone();
        if let OplogEntry::Create { parameters, .. } = &mut create_entry {
            parameters.initial_active_plugins = grants(create);
            parameters.never_live = create & 0b100 != 0;
            parameters.instance_id = export_owner_fingerprint().0;
        }
        let create = create_entry;
        generated
            .iter()
            .zip(2..)
            .fold(
                State {
                    entries: BTreeMap::from([(OplogIndex::INITIAL, create)]),
                    ..State::default()
                },
                |state, (generated, index)| {
                    let (mut state, entry) = entry(state, index, generated);
                    state.entries.insert(idx(index), entry);
                    state
                },
            )
            .entries
    }

    /// The regions that `regions` skips, with its override merged.
    fn merged_override(regions: &DeletedRegions) -> DeletedRegions {
        let mut merged = regions.clone();
        if merged.is_overridden() {
            merged.merge_override();
        }
        merged
    }

    /// The status after `entries`, folded from `baseline`. `None` when the fold refuses
    /// `baseline`.
    fn fold(
        baseline: AgentStatusRecord,
        entries: BTreeMap<OplogIndex, OplogEntry>,
    ) -> Option<AgentStatusRecord> {
        update_status_with_new_entries(
            AgentMode::Durable,
            baseline,
            entries,
            &RetryConfig::default(),
        )
    }

    #[test]
    fn entity_cancel_requests_are_independent_at_every_serialized_checkpoint() {
        use golem_common::model::InvocationCancelScope;
        let key = InvocationId::new();
        let scope = |start| InvocationCancelScope {
            invocation_id: key,
            entity_parent_start_index: Some(idx(start)),
        };
        let request = |start| OplogEntry::invocation_cancel_requested(key, Some(idx(start)));
        let end = |start| OplogEntry::End {
            timestamp: Timestamp::from(1_000),
            start_index: idx(start),
            response: None,
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        };
        let mut entries = oplog(0, &[]);
        entries.extend(
            (2..)
                .zip([
                    started_invocation(&key),                           // 2
                    request(4),                                         // 3 before Start
                    entity_start(None, true),                           // 4 parent
                    entity_start(Some(idx(4)), true),                   // 5 child
                    entity_start(None, true),                           // 6 sibling
                    request(4),                                         // 7
                    request(5),                                         // 8
                    request(6),                                         // 9
                    OplogEntry::invocation_cancel_requested(key, None), // 10 enclosing
                    entity_start(Some(idx(5)), false),                  // 11 host call
                    end(11),                                            // 12 not an entity terminal
                    OplogEntry::completion_delivered(idx(11)),          // 13
                    OplogEntry::error(
                        // 14 not an entity terminal
                        Some(idx(5)),
                        OplogErrorKind::Invocation,
                        Some(key),
                        AgentError::TransientError("body retry".into()),
                        idx(2),
                        Some(RetryPolicyState::Counter(1)),
                        None,
                        None,
                    ),
                    end(4),                    // 15 child remains open
                    finished_invocation(&key), // 16 child and sibling remain
                    OplogEntry::invocation_cancel_requested(key, None), // 17 too late
                    request(4),                // 18 too late
                    request(5),                // 19 duplicate
                    OplogEntry::cancelled(idx(5), None, None, None), // 20
                    request(5),                // 21 too late
                    end(6),                    // 22
                    request(6),                // 23 too late
                ])
                .map(|(i, entry)| (idx(i), entry)),
        );
        // Compare persisted inputs with persisted checkpoints: timestamps are encoded in
        // milliseconds, while fixture constructors can use the clock's full precision.
        let entries: BTreeMap<OplogIndex, OplogEntry> = golem_common::serialization::deserialize(
            &golem_common::serialization::serialize(&entries).unwrap(),
        )
        .unwrap();

        let mut checkpoint = AgentStatusRecord::default();
        for (&at, entry) in &entries {
            let whole = fold(
                AgentStatusRecord::default(),
                entries
                    .range(..=at)
                    .map(|(&i, entry)| (i, entry.clone()))
                    .collect(),
            )
            .unwrap();
            checkpoint = fold(checkpoint, BTreeMap::from([(at, entry.clone())])).unwrap();
            checkpoint = golem_common::serialization::deserialize(
                &golem_common::serialization::serialize(&checkpoint).unwrap(),
            )
            .unwrap();
            assert_eq!(checkpoint, whole, "checkpoint at {at}");
            let expected: Vec<_> = match at.as_u64() {
                7 => vec![(scope(4), idx(7))],
                8 => vec![(scope(4), idx(7)), (scope(5), idx(8))],
                9 => vec![(scope(4), idx(7)), (scope(5), idx(8)), (scope(6), idx(9))],
                10..=14 => vec![
                    (scope(4), idx(7)),
                    (scope(5), idx(8)),
                    (scope(6), idx(9)),
                    (key.into(), idx(10)),
                ],
                15 => vec![
                    (scope(5), idx(8)),
                    (scope(6), idx(9)),
                    (key.into(), idx(10)),
                ],
                16..=19 => vec![(scope(5), idx(8)), (scope(6), idx(9))],
                20..=21 => vec![(scope(6), idx(9))],
                _ => vec![],
            };
            assert_eq!(
                checkpoint.cancel_requests,
                expected.into_iter().collect(),
                "at {at}"
            );
        }
    }

    #[test]
    fn entity_cancel_requests_follow_visible_starts_requests_and_terminals() {
        let key = InvocationId::new();
        for hide in 2..=4 {
            for skip in [false, true] {
                let entries = BTreeMap::from([
                    (idx(2), entity_start(None, true)),
                    (
                        idx(3),
                        OplogEntry::invocation_cancel_requested(key, Some(idx(2))),
                    ),
                    (
                        idx(4),
                        OplogEntry::End {
                            timestamp: Timestamp::from(1_000),
                            start_index: idx(2),
                            response: None,
                            forced_commit: false,
                            span_finished: None,
                            span_attributes: None,
                            tool_contract: None,
                        },
                    ),
                ]);
                let hidden = DeletedRegions::from_regions([OplogRegion::from_index_range(
                    idx(hide)..=idx(hide),
                )]);
                let (skipped, deleted) = if skip {
                    (hidden, DeletedRegions::new())
                } else {
                    (DeletedRegions::new(), hidden)
                };
                let fold = |baseline, entries| {
                    super::super::update_status_with_precomputed_regions(
                        AgentMode::Durable,
                        baseline,
                        entries,
                        &RetryConfig::default(),
                        super::super::FoldedRegions {
                            deleted: deleted.clone(),
                            skipped: skipped.clone(),
                            unreplayed: skipped.clone(),
                            steps: &BTreeMap::new(),
                            promoted: None,
                            order: super::super::DeadlineOrder::PerRegion,
                        },
                        VecDeque::new(),
                    )
                    .unwrap()
                };
                let whole = fold(AgentStatusRecord::default(), entries.clone());
                let mut checkpoint = AgentStatusRecord::default();
                for (at, entry) in entries {
                    checkpoint = fold(checkpoint, BTreeMap::from([(at, entry)]));
                    checkpoint = golem_common::serialization::deserialize(
                        &golem_common::serialization::serialize(&checkpoint).unwrap(),
                    )
                    .unwrap();
                }
                assert_eq!(checkpoint, whole, "hide {hide}, skip {skip}");
                assert_eq!(
                    whole.cancel_requests.len(),
                    usize::from(hide == 4),
                    "hide {hide}, skip {skip}"
                );
            }
        }
    }

    proptest! {
        /// An accepted status and suffix give the same result as a full fold. A refusal needs
        /// a deletion of the split index, changed prefix visibility, or a newly needed snapshot.
        #[test]
        fn a_fold_from_a_status_baseline_equals_a_fold_of_the_whole_oplog(
            create in any::<u8>(),
            generated in proptest::collection::vec(generated(), 1..40),
        ) {
            let entries = oplog(create, &generated);
            let whole = fold(AgentStatusRecord::default(), entries.clone()).unwrap();
            let whole_skipped = merged_override(&whole.skipped_regions);

            entries.keys().try_for_each(|at| {
                let (before, after): (BTreeMap<_, _>, BTreeMap<_, _>) = entries
                    .clone()
                    .into_iter()
                    .partition(|(index, _)| index <= at);
                let baseline = fold(AgentStatusRecord::default(), before).unwrap();
                let baseline_skipped = merged_override(&baseline.skipped_regions);
                let uncovers_a_prefix = (1..=at.as_u64()).map(OplogIndex::from_u64).any(|index| {
                    whole_skipped.is_in_deleted_region(index)
                        != baseline_skipped.is_in_deleted_region(index)
                });
                let needs_evicted_snapshot = whole.history.snapshots.keys().any(|index| {
                    index <= at && !baseline.history.snapshots.contains_key(index)
                });
                let refusable = whole.deleted_regions.is_in_deleted_region(*at)
                    || uncovers_a_prefix || needs_evicted_snapshot;
                match fold(baseline, after) {
                    Some(status) => prop_assert_eq!(&status, &whole, "baseline at {}", at),
                    None => prop_assert!(
                        refusable,
                        "the baseline at {} still covers the visible prefix and all selected snapshots",
                        at
                    ),
                }
                Ok(())
            })?;
        }
    }
}

/// A [`TestCase`] behind the retention layer, whose retained start is `start`.
struct RetainedTestCase {
    case: TestCase,
    service: Arc<dyn OplogService>,
}

impl RetainedTestCase {
    async fn new(case: TestCase, start: u64) -> Self {
        let key_value_storage =
            Arc::new(crate::storage::keyvalue::memory::InMemoryKeyValueStorage::new());
        crate::services::oplog::retention::advance_oplog_retention(
            key_value_storage.as_ref(),
            &case,
            &case.owned_agent_id,
            AgentMode::Durable,
            OplogIndex::from_u64(start),
        )
        .await
        .unwrap();
        Self {
            service: Arc::new(
                crate::services::oplog::retention::RetentionOplogService::new(
                    Arc::new(case.clone()),
                    key_value_storage,
                ),
            ),
            case,
        }
    }
}

impl HasOplogService for RetainedTestCase {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.service.clone()
    }
}

impl HasConfig for RetainedTestCase {
    fn config(&self) -> Arc<GolemConfig> {
        self.case.config()
    }
}

impl HasComponentService for RetainedTestCase {
    fn component_service(&self) -> Arc<dyn ComponentService> {
        self.case.component_service()
    }
}

fn retained_test_case() -> TestCase {
    TestCase::builder(0)
        .add(OplogEntry::grow_memory(0), |status| status)
        .add(
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(2),
                    end: OplogIndex::from_u64(2),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
            |status| status,
        )
        .add(OplogEntry::grow_memory(0), |status| status)
        .add(
            OplogEntry::revert(
                OplogRegion {
                    start: OplogIndex::from_u64(4),
                    end: OplogIndex::from_u64(4),
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
            |status| status,
        )
        .build()
}

/// A full status rebuild folds from a default baseline at index 1. With a retained start above
/// 1, the fold has no start, so the rebuild fails with the expired error that names the start.
#[test]
async fn a_full_status_rebuild_with_a_retained_start_above_1_fails_as_expired() {
    let case = retained_test_case();
    let owned_agent_id = case.owned_agent_id.clone();
    let full = RetainedTestCase::new(case.clone(), 1).await;
    assert!(
        super::calculate_last_known_status(&full, &owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap()
            .is_some()
    );

    let retained = RetainedTestCase::new(case, 3).await;
    let error =
        super::calculate_last_known_status(&retained, &owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap_err();
    assert!(
        matches!(
            &error,
            super::StatusError::Unreadable(UnreadableOplog {
                error: crate::services::oplog::OplogReadError::Expired { retained_start },
                ..
            }) if *retained_start == OplogIndex::from_u64(3)
        ),
        "{error:?}"
    );
}

/// A fold from a stored status reads the entries after it. The status that the executor stores
/// for a new agent is at the `Create` entry, so the fold from it reads from index 2: it folds with
/// a retained start of 2, and it is expired with a start of 3.
#[test]
async fn a_fold_from_the_status_at_the_create_entry_is_expired_only_with_a_start_above_2() {
    let case = retained_test_case();
    let owned_agent_id = case.owned_agent_id.clone();
    let at_create = case.entries[0].expected_status.clone();
    assert_eq!(at_create.oplog_idx, OplogIndex::INITIAL);
    let last = OplogIndex::from_u64(case.entries.len() as u64);

    let folded = RetainedTestCase::new(case.clone(), 2).await;
    let status = super::calculate_last_known_status(
        &folded,
        &owned_agent_id,
        AgentMode::Durable,
        Some(at_create.clone()),
    )
    .await
    .unwrap()
    .expect("the oplog exists");
    assert_eq!(status.oplog_idx, last);

    let expired = RetainedTestCase::new(case, 3).await;
    let error = super::calculate_last_known_status(
        &expired,
        &owned_agent_id,
        AgentMode::Durable,
        Some(at_create),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            &error,
            super::StatusError::Unreadable(UnreadableOplog {
                error: crate::services::oplog::OplogReadError::Expired { retained_start },
                ..
            }) if *retained_start == OplogIndex::from_u64(3)
        ),
        "{error:?}"
    );
}

/// A cached status at the `Create` entry folds from index 2, which is expired with a retained
/// start of 3. The rebuild then folds from the clean status checkpoint, which is at or after the
/// index before the start.
#[test]
async fn an_expired_fold_from_the_cached_status_falls_back_to_the_checkpoint() {
    let case = retained_test_case();
    let owned_agent_id = case.owned_agent_id.clone();
    let at_create = case.entries[0].expected_status.clone();
    let checkpoint = case.entries[2].expected_status.clone();
    assert_eq!(checkpoint.oplog_idx, OplogIndex::from_u64(3));
    let last = OplogIndex::from_u64(case.entries.len() as u64);
    let retained = RetainedTestCase::new(case, 3).await;

    let status = super::calculate_last_known_status_with_checkpoint_reader(
        &retained,
        &owned_agent_id,
        AgentMode::Durable,
        Some(at_create),
        || async { Some(checkpoint) },
    )
    .await
    .unwrap()
    .expect("the oplog exists");
    assert_eq!(status.oplog_idx, last);
}

/// Only an expired fold from the cached status goes on to the clean status checkpoint. A fold
/// that fails for another reason gives its error, and the rebuild does not read the checkpoint.
#[test]
async fn a_fold_from_the_cached_status_that_fails_for_another_reason_gives_its_error() {
    let mut case = retained_test_case();
    let owned_agent_id = case.owned_agent_id.clone();
    let cached = case.entries[2].expected_status.clone();
    case.unreadable_from = Some(case.entries.len() as u64);
    let retained = RetainedTestCase::new(case, 3).await;
    let checkpoint_read = std::sync::atomic::AtomicBool::new(false);

    let status = super::calculate_last_known_status_with_checkpoint_reader(
        &retained,
        &owned_agent_id,
        AgentMode::Durable,
        Some(cached),
        || async {
            checkpoint_read.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        },
    )
    .await;
    assert!(
        matches!(
            status,
            Err(super::StatusError::Unreadable(UnreadableOplog {
                error: crate::services::oplog::OplogReadError::Gap { .. },
                ..
            }))
        ),
        "{status:?}"
    );
    assert!(!checkpoint_read.load(std::sync::atomic::Ordering::SeqCst));
}

/// A source that gives fewer entries than the horizon asks for leaves the history incomplete: the
/// region read reports it as missing, and the skipped regions of a fork source fail, instead of
/// giving the regions of the part that the source gave.
#[test]
async fn a_region_read_that_ends_before_the_horizon_is_missing_history() {
    let mut case = retained_test_case();
    let owned_agent_id = case.owned_agent_id.clone();
    let horizon = OplogIndex::from_u64(case.entries.len() as u64);
    case.ends_at = Some(2);

    let reader =
        super::StatusOplogReader::new(&case, &owned_agent_id, AgentMode::Durable, None, horizon);
    assert_eq!(
        super::reconstruction::read_region_entries(&reader, OplogIndex::INITIAL, 1024, false)
            .await
            .unwrap(),
        None
    );

    let error = super::skipped_regions_at(&case, &owned_agent_id, horizon)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, super::StatusError::Other(text) if text == "Missing fork source history"),
        "{error:?}"
    );
}

/// A cached status gives the decoding revision of an entry only when it covers the entries before
/// the entry. The status ends at the `SuccessfulUpdate` to revision 2 at index 3: it gives
/// revision 2 for index 4, and no revision for index 5, because the entry at index 4, which the
/// status does not have, could switch the revision again.
#[test]
fn a_cached_status_gives_no_revision_for_an_entry_after_its_end() {
    let revision = |value: u64| ComponentRevision::new(value).unwrap();
    let create = TestCase::builder(1).build().entries[0].oplog_entry.clone();
    let entries: BTreeMap<OplogIndex, OplogEntry> = [
        (1, create),
        (
            2,
            OplogEntry::pending_update(
                UpdateDescription::Automatic {
                    target_revision: revision(2),
                },
                None,
                Box::new(Caller::anonymous()),
            ),
        ),
        (
            3,
            OplogEntry::successful_update(revision(2), 100, None, HashSet::new(), None, None),
        ),
    ]
    .into_iter()
    .map(|(index, entry)| (OplogIndex::from_u64(index), entry))
    .collect();
    let status = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries,
        &RetryConfig::default(),
    )
    .unwrap()
    .expect("a fold from the beginning");
    assert_eq!(status.oplog_idx, OplogIndex::from_u64(3));

    let at = |index: u64| {
        crate::worker::status::cached_component_revision_at(
            &status,
            revision(1),
            OplogIndex::from_u64(index),
        )
        .map(|revision| revision.get())
    };
    assert_eq!(at(3), Some(1), "the update itself decodes with revision 1");
    assert_eq!(
        at(4),
        Some(2),
        "the status covers the entries before index 4"
    );
    assert_eq!(
        at(5),
        None,
        "the status ends before the entry before index 5"
    );
}

/// A read of the oplog decodes an entry with the revision of the last revision switch before it,
/// also a switch in a region that a revert deleted, because the read returns these entries too. A
/// guest batch that starts after index 1 takes this revision from the status. The oplog holds an
/// update to revision 2 that a revert drops, an update to revision 3, and a second revert that drops
/// both updates and the first revert. Each fold gives the same switches, also the fold that starts
/// again from the beginning because the second revert deletes the index of its baseline.
#[test]
fn the_status_gives_the_decoding_revision_at_each_index_also_inside_deleted_regions() {
    let revision = |value: u64| ComponentRevision::new(value).unwrap();
    let update = |target: u64| {
        OplogEntry::pending_update(
            UpdateDescription::Automatic {
                target_revision: revision(target),
            },
            None,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        )
    };
    let successful = |target: u64| {
        OplogEntry::successful_update(revision(target), 100, None, HashSet::new(), None, None)
    };
    let create = TestCase::builder(1).build().entries[0].oplog_entry.clone();
    let entries: BTreeMap<OplogIndex, OplogEntry> = [
        (1, create),
        (2, OplogEntry::resumed(None)),
        (3, update(2)),
        (4, successful(2)),
        (5, OplogEntry::grow_memory(8)),
        (
            6,
            OplogEntry::revert(
                OplogRegion::from_range(3..=5),
                revision(1),
                Box::new(Caller::anonymous()),
            ),
        ),
        (7, OplogEntry::grow_memory(8)),
        (8, update(3)),
        (9, successful(3)),
        (10, OplogEntry::grow_memory(8)),
        (
            11,
            OplogEntry::revert(
                OplogRegion::from_range(2..=10),
                revision(1),
                Box::new(Caller::anonymous()),
            ),
        ),
        (12, OplogEntry::grow_memory(8)),
    ]
    .into_iter()
    .map(|(index, entry)| (OplogIndex::from_u64(index), entry))
    .collect();

    let at_once = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        AgentStatusRecord::default(),
        entries.clone(),
        &RetryConfig::default(),
    )
    .unwrap()
    .expect("a fold from the beginning");

    // The cached status of each index is the baseline of the next entry. A baseline that a revert
    // deletes makes the fold start again from the beginning, as the status reconstruction does.
    let mut entry_by_entry = AgentStatusRecord::default();
    let mut restarts = 0;
    for index in entries.keys() {
        let next = BTreeMap::from([(*index, entries[index].clone())]);
        entry_by_entry = match crate::worker::status::update_status_with_new_entries(
            AgentMode::Durable,
            entry_by_entry,
            next,
            &RetryConfig::default(),
        )
        .unwrap()
        {
            Some(status) => status,
            None => {
                restarts += 1;
                crate::worker::status::update_status_with_new_entries(
                    AgentMode::Durable,
                    AgentStatusRecord::default(),
                    entries
                        .range(..=*index)
                        .map(|(k, v)| (*k, v.clone()))
                        .collect(),
                    &RetryConfig::default(),
                )
                .unwrap()
                .expect("a fold from the beginning")
            }
        };
    }
    assert!(
        restarts > 0,
        "the second revert deletes the index of the baseline of its fold"
    );

    let cached: AgentStatusRecord = golem_common::serialization::deserialize(
        &golem_common::serialization::serialize(&entry_by_entry).unwrap(),
    )
    .unwrap();

    let expected_at = [
        (2, 1),
        (3, 1),
        (4, 1),
        (5, 2),
        (6, 2),
        (7, 1),
        (8, 1),
        (9, 1),
        (10, 3),
        (11, 3),
        (12, 1),
        (13, 1),
    ];
    for (name, status) in [
        ("at once", &at_once),
        ("entry by entry", &entry_by_entry),
        ("cached", &cached),
    ] {
        let decoding = expected_at
            .iter()
            .map(|(index, _)| {
                (
                    *index,
                    crate::worker::status::decoding_revision_at(
                        status,
                        OplogIndex::from_u64(*index),
                    )
                    .map(|revision| revision.get()),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            decoding,
            expected_at
                .iter()
                .map(|(index, revision)| (*index, Some(*revision)))
                .collect::<Vec<_>>(),
            "the decoding revision at each index of the {name} status"
        );
    }
    assert_eq!(
        crate::worker::status::decoding_revision_at(&at_once, OplogIndex::INITIAL),
        None,
        "no switch comes before the Create entry"
    );
}

#[test]
fn a_cancel_request_stays_with_its_invocation_until_it_settles() {
    let key = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    let mut requests = InvocationRequests::default();
    fold_ends(
        &mut requests,
        1,
        vec![
            started_invocation(&key),
            OplogEntry::invocation_cancel_requested(key, None),
            OplogEntry::invocation_cancel_requested(key, None),
        ],
    );
    assert_eq!(
        requests.cancel_requests,
        HashMap::from([(key.into(), index(2))]),
        "a repeated request keeps the first one"
    );
    // The result recorded at the export's return keeps the request while background work runs.
    fold_ends(&mut requests, 4, vec![finished_awaiting(&key)]);
    assert_eq!(
        requests.cancel_requests,
        HashMap::from([(key.into(), index(2))])
    );
    fold_ends(
        &mut requests,
        5,
        vec![
            OplogEntry::agent_invocation_settled(key, 0),
            OplogEntry::invocation_cancel_requested(key, None),
        ],
    );
    assert!(
        requests.cancel_requests.is_empty(),
        "a settled invocation has no request, and a later one changes nothing"
    );
}

#[test]
fn a_cancel_request_ends_with_a_result_that_awaits_no_settlement() {
    let key = InvocationId(Uuid::new_v4());
    let other = InvocationId(Uuid::new_v4());
    let mut requests = InvocationRequests::default();
    fold_ends(
        &mut requests,
        1,
        vec![
            started_invocation(&key),
            OplogEntry::invocation_cancel_requested(key, None),
            OplogEntry::invocation_cancel_requested(other, None),
            finished_invocation(&key),
            OplogEntry::invocation_cancel_requested(key, None),
        ],
    );
    assert!(
        requests.cancel_requests.is_empty(),
        "an ended or unknown invocation has no request"
    );
}

/// The requests are kept in the status, so a fold that starts from it carries them; a fold that
/// does not see the request entry again still knows it.
#[test]
fn a_cancel_request_is_carried_across_status_folds() {
    let retry = RetryConfig::default();
    let key = InvocationId(Uuid::new_v4());
    let withdrawn = InvocationId(Uuid::new_v4());
    let index = OplogIndex::from_u64;
    let fold = |status: AgentStatusRecord, entries: Vec<(u64, OplogEntry)>| {
        update_status_with_new_entries(
            AgentMode::Durable,
            status,
            entries
                .into_iter()
                .map(|(at, entry)| (index(at), entry))
                .collect(),
            &retry,
        )
        .unwrap()
    };
    let status = fold(
        AgentStatusRecord {
            oplog_idx: index(2),
            ..AgentStatusRecord::default()
        },
        vec![
            (3, pending_invocation_entry(&key)),
            (4, pending_invocation_entry(&withdrawn)),
        ],
    );
    let status = fold(
        status,
        vec![
            (5, OplogEntry::invocation_cancel_requested(key, None)),
            (6, OplogEntry::invocation_cancel_requested(withdrawn, None)),
        ],
    );
    // An unrelated entry in a later fold keeps both requests.
    let status = fold(status, vec![(7, OplogEntry::grow_memory(8))]);
    assert_eq!(
        status.cancel_requests,
        HashMap::from([(key.into(), index(5)), (withdrawn.into(), index(6))])
    );
    // A pending invocation that starts keeps its request; one that is withdrawn loses it.
    let status = fold(
        status,
        vec![
            (8, started_invocation(&key)),
            (
                9,
                OplogEntry::cancel_pending_invocation(withdrawn, None, None),
            ),
        ],
    );
    assert_eq!(
        status.cancel_requests,
        HashMap::from([(key.into(), index(5))])
    );
    // Once the agent gives up the background work of the result, no code of the invocation
    // runs again: the request goes, and a later one is not recorded.
    let status = fold(
        status,
        vec![
            (10, finished_awaiting(&key)),
            (11, background_error(RetryPolicyState::Terminal)),
        ],
    );
    assert!(status.running.get(&key).is_some(), "it still settles");
    assert!(status.cancel_requests.is_empty());
    let status = fold(
        status,
        vec![(12, OplogEntry::invocation_cancel_requested(key, None))],
    );
    assert!(status.cancel_requests.is_empty());
}

/// A give-up ends the background work of a failed result that awaits settlement as well: the
/// result stays failed, and no request is recorded after it.
#[test]
fn a_cancel_request_ends_when_the_agent_gives_up_a_failed_result() {
    let key = InvocationId(Uuid::new_v4());
    let mut requests = InvocationRequests::default();
    fold_ends(
        &mut requests,
        1,
        vec![
            started_invocation(&key),
            OplogEntry::invocation_cancel_requested(key, None),
            OplogEntry::agent_invocation_failed(
                None,
                key,
                AgentError::InternalError("method failed".to_string()),
                OplogIndex::from_u64(1),
                true,
            ),
        ],
    );
    assert_eq!(
        requests.cancel_requests,
        HashMap::from([(key.into(), OplogIndex::from_u64(2))]),
        "the background work of a failed result still runs"
    );
    fold_ends(
        &mut requests,
        4,
        vec![
            OplogEntry::exited(),
            OplogEntry::invocation_cancel_requested(key, None),
        ],
    );
    assert!(requests.running.get(&key).is_some_and(|running| matches!(
        running.phase(),
        RunningPhase::Settling { result, given_up: true } if result.end == InvocationEnd::Failed
    )));
    assert!(requests.cancel_requests.is_empty());
}
