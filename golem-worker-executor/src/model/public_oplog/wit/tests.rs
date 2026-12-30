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

use super::oplog;
use crate::durable_host::runtime_image::resources::PushResource;
use std::collections::BTreeMap;

use golem_common::base_model::oplog::{
    QueuedCardEvent, QueuedCardEventTransfer, QueuedCardEventTransferReceived,
};
use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller};
use golem_common::model::card::{
    AccountCardHolder, ApplicationCardHolder, Card, CardHolder, CardId, InvocationWalletPin,
    PublicInvocationWalletPin, WalletVersionToken,
};
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::{AttributeValue, SpanId, TraceId};
use golem_common::model::oplog::payload::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::{
    AgentInvocationStartedParams, CancelledParams, EndParams, PendingAgentInvocationParams,
    SnapshotParams, StartParams, SuccessfulUpdateParams,
};
use golem_common::model::oplog::{
    AgentMethodInvocationParameters, AttributeMap, DurableFunctionType, OplogEntry, OplogPayload,
    PublicAgentInvocation, PublicOplogEntry, PublicSnapshotData, RawSnapshotData,
    SaveSnapshotParameters, SpanAttributes, SpanFinished, SpanKind, SpanLink, SpanOutcome,
    SpanStarted, UpdateDescription,
};
use golem_common::model::regions::OplogRegion;
use golem_common::model::{OplogIndex, Timestamp};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use test_r::test;
use uuid::Uuid;

fn test_card(card_id: CardId) -> Card {
    Card {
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
fn pending_invocation_deadline_survives_raw_and_public_wit_conversion() {
    let agent_id = golem_common::model::AgentId::from_parts(7, 0x1234);
    for not_before in [None, Some(Timestamp::from(123_456))] {
        let raw = OplogEntry::PendingAgentInvocation {
            ancestors: Box::new(
                [(
                    agent_id,
                    golem_common::base_model::AncestorInvocation::AgentWork,
                )]
                .into_iter()
                .collect(),
            ),
            timestamp: Timestamp::from(1_000),
            not_before,
            invocation_id: uuid::Uuid::from_u128(1).into(),
            operation: Box::new(InvocationRequestOperation::SaveSnapshot),
            payload: OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(
                    &StoredAgentInvocationPayload::SaveSnapshot {
                        caller: golem_common::model::caller::Caller::anonymous(),
                    },
                )
                .unwrap(),
                cached: None,
            },
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            caller_waits: true,
        };
        let encoded = oplog::OplogEntry::try_from(raw.clone()).unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap(),
            raw.clone().into()
        );

        let public = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            ancestors: vec![golem_common::base_model::oplog::PublicAgentAncestors {
                agent_id,
                invocation_ids: vec![],
                agent_work: true,
            }],
            timestamp: raw.timestamp(),
            invocation: PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
                caller: PublicCaller::new(&Caller::anonymous(), ClaimVisibility::Hidden),
            }),
            not_before,
        });
        let encoded = oplog::PublicOplogEntry::try_from(public).unwrap();
        let oplog::PublicOplogEntry::PendingAgentInvocation(params) = encoded else {
            panic!("expected pending invocation")
        };
        assert_eq!(
            golem_component_host::agent::decode_agent_id(params.ancestors[0].agent_id),
            agent_id
        );
        assert_eq!(
            params.not_before.map(super::timestamp_from_datetime),
            not_before
        );
    }
}

#[test]
fn span_lifecycle_projections_keep_asymmetric_ids_and_timestamps() {
    let origin_trace_id = TraceId::from_string("11111111111111111111111111111111").unwrap();
    let linked_trace_id = TraceId::from_string("22222222222222222222222222222222").unwrap();
    let started_span_id = SpanId::from_string("1111111111111111").unwrap();
    let linked_span_id = SpanId::from_string("2222222222222222").unwrap();
    let finished_span_id = SpanId::from_string("3333333333333333").unwrap();
    let attributes_span_id = SpanId::from_string("4444444444444444").unwrap();
    let cancelled_span_id = SpanId::from_string("5555555555555555").unwrap();
    let started_at = Timestamp::from(1_700_000_000_123);
    let finished_at = Timestamp::from(1_700_000_001_456);
    let cancelled_at = Timestamp::from(1_700_000_002_789);
    let attributes = AttributeMap(BTreeMap::from([(
        "phase".to_string(),
        AttributeValue::String("projection".to_string()),
    )]));
    let started = SpanStarted {
        span_id: started_span_id.clone(),
        trace_id: origin_trace_id.clone(),
        trace_states: vec!["origin=1".to_string()],
        parent_span_id: None,
        links: vec![SpanLink {
            trace_id: linked_trace_id.clone(),
            span_id: linked_span_id.clone(),
            trace_states: vec!["link=1".to_string()],
        }],
        started_at,
        attributes: attributes.clone(),
        kind: SpanKind::Client,
    };
    let finished = SpanFinished {
        span_id: finished_span_id.clone(),
        finished_at,
        outcome: SpanOutcome::Failed,
    };
    let terminal_attributes = SpanAttributes {
        span_id: attributes_span_id.clone(),
        attributes,
    };
    let cancelled = SpanFinished {
        span_id: cancelled_span_id.clone(),
        finished_at: cancelled_at,
        outcome: SpanOutcome::Cancelled,
    };

    let raw_entries = [
        OplogEntry::Start {
            timestamp: started_at,
            parent_start_index: None,
            function_name: HostFunctionName::MonotonicClockNow,
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: Some(Box::new(started.clone())),
            denial: None,
        },
        OplogEntry::End {
            timestamp: finished_at,
            start_index: golem_common::base_model::OplogIndex::INITIAL,
            response: None,
            forced_commit: false,
            span_finished: Some(finished.clone()),
            span_attributes: Some(terminal_attributes.clone()),
        },
        OplogEntry::Cancelled {
            timestamp: cancelled_at,
            start_index: golem_common::base_model::OplogIndex::INITIAL,
            partial: None,
            span_finished: Some(cancelled.clone()),
            awaited_rpc_binding: Some(golem_common::base_model::OplogIndex::from_u64(2)),
        },
    ];
    for entry in raw_entries {
        let encoded = oplog::OplogEntry::try_from(entry.clone()).unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap(),
            entry.into()
        );
    }

    let public_started = super::super::public_span_started(started);
    assert_eq!(public_started.trace_id, origin_trace_id);
    assert_eq!(public_started.links[0].trace_id, linked_trace_id);
    assert_ne!(public_started.trace_id, public_started.links[0].trace_id);
    assert_eq!(public_started.started_at, started_at);
    let public_finished = super::super::public_span_finished(finished);
    let public_attributes = super::super::public_span_attributes(terminal_attributes);
    let public_cancelled = super::super::public_span_finished(cancelled);
    assert_ne!(public_finished.span_id, public_attributes.span_id);
    assert_ne!(public_finished.span_id, public_cancelled.span_id);

    let public_entries = [
        PublicOplogEntry::Start(StartParams {
            timestamp: started_at,
            parent_start_index: None,
            function_name: HostFunctionName::MonotonicClockNow.to_string(),
            invocation_id: None,
            observational_owner: None,
            request: None,
            durable_function_type: DurableFunctionType::ReadLocal.into(),
            span_started: Some(public_started),
            denial: None,
        }),
        PublicOplogEntry::End(EndParams {
            timestamp: finished_at,
            start_index: golem_common::base_model::OplogIndex::INITIAL,
            response: None,
            forced_commit: false,
            span_finished: Some(public_finished),
            span_attributes: Some(public_attributes),
        }),
        PublicOplogEntry::Cancelled(CancelledParams {
            timestamp: cancelled_at,
            start_index: golem_common::base_model::OplogIndex::INITIAL,
            partial: None,
            span_finished: Some(public_cancelled),
        }),
    ];
    let encoded: Vec<_> = public_entries
        .into_iter()
        .map(|entry| oplog::PublicOplogEntry::try_from(entry).unwrap())
        .collect();
    let oplog::PublicOplogEntry::Start(start) = &encoded[0] else {
        panic!("expected start")
    };
    let projected_start = start.span_started.as_ref().unwrap();
    assert_eq!(projected_start.trace_id, origin_trace_id.to_string());
    assert_eq!(
        projected_start.links[0].trace_id,
        linked_trace_id.to_string()
    );
    let expected_started_at: wasmtime_wasi::p3::bindings::clocks::system_clock::Instant =
        super::timestamp_to_instant(started_at);
    assert_eq!(
        projected_start.started_at.seconds,
        expected_started_at.seconds
    );
    assert_eq!(
        projected_start.started_at.nanoseconds,
        expected_started_at.nanoseconds
    );
    let oplog::PublicOplogEntry::End(end) = &encoded[1] else {
        panic!("expected end")
    };
    assert_eq!(
        end.span_finished.as_ref().unwrap().span_id,
        finished_span_id.to_string()
    );
    let expected_finished_at: wasmtime_wasi::p3::bindings::clocks::system_clock::Instant =
        super::timestamp_to_instant(finished_at);
    assert_eq!(
        end.span_finished.as_ref().unwrap().finished_at.seconds,
        expected_finished_at.seconds
    );
    assert_eq!(
        end.span_finished.as_ref().unwrap().finished_at.nanoseconds,
        expected_finished_at.nanoseconds
    );
    assert_eq!(
        end.span_attributes.as_ref().unwrap().span_id,
        attributes_span_id.to_string()
    );
    let oplog::PublicOplogEntry::Cancelled(cancelled) = &encoded[2] else {
        panic!("expected cancelled")
    };
    assert_eq!(
        cancelled.span_finished.as_ref().unwrap().span_id,
        cancelled_span_id.to_string()
    );
    let expected_cancelled_at: wasmtime_wasi::p3::bindings::clocks::system_clock::Instant =
        super::timestamp_to_instant(cancelled_at);
    assert_eq!(
        cancelled
            .span_finished
            .as_ref()
            .unwrap()
            .finished_at
            .seconds,
        expected_cancelled_at.seconds
    );
    assert_eq!(
        cancelled
            .span_finished
            .as_ref()
            .unwrap()
            .finished_at
            .nanoseconds,
        expected_cancelled_at.nanoseconds
    );
}

#[test]
fn periodic_snapshot_rejections_wit_preserves_indexes_and_keeps_fingerprint_raw() {
    use golem_common::model::AgentFingerprint;
    use golem_common::model::oplog::OplogEnrichmentEntry;
    use golem_common::model::oplog::public_oplog_entry::PeriodicSnapshotRejectionsParams;

    let timestamp = Timestamp::now_utc().rounded();
    let indexes = vec![OplogIndex::from_u64(5), OplogIndex::from_u64(19)];
    let entry = OplogEntry::PeriodicSnapshotRejections {
        timestamp,
        fingerprint: AgentFingerprint::new(),
        indexes: indexes.clone(),
    };
    let encoded = oplog::OplogEntry::try_from(entry.clone()).unwrap();
    let OplogEnrichmentEntry::Other(decoded) = OplogEnrichmentEntry::try_from(encoded).unwrap()
    else {
        panic!("expected periodic snapshot rejections");
    };
    assert_eq!(decoded, entry);

    let public = PublicOplogEntry::PeriodicSnapshotRejections(PeriodicSnapshotRejectionsParams {
        timestamp,
        indexes,
    });
    let oplog::PublicOplogEntry::PeriodicSnapshotRejections(params) =
        oplog::PublicOplogEntry::try_from(public).unwrap()
    else {
        panic!("expected public periodic snapshot rejections");
    };
    assert_eq!(params.indexes, vec![5, 19]);
}

#[test]
fn raw_snapshot_wit_roundtrip_preserves_wallet_state() {
    let card = test_card(CardId::new());
    let entry = OplogEntry::Snapshot {
        timestamp: Timestamp::now_utc().rounded(),
        state: golem_common::model::oplog::SnapshotState::Application {
            data: OplogPayload::Inline(Box::new(vec![1, 2, 3])),
            mime_type: "application/octet-stream".to_string(),
        },
        active_cards: vec![card.clone().into()],
        wallet_generation: 73,
        filesystem_snapshot: None,
        bootstrap: Some(bootstrap()),
    };

    let encoded = oplog::OplogEntry::try_from(entry).unwrap();
    let decoded = golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap();
    let golem_common::model::oplog::OplogEnrichmentEntry::Other(OplogEntry::Snapshot {
        active_cards,
        wallet_generation,
        bootstrap: decoded_bootstrap,
        ..
    }) = decoded
    else {
        panic!("expected snapshot")
    };
    assert_eq!(active_cards, vec![card.into()]);
    assert_eq!(wallet_generation, 73);
    assert_eq!(decoded_bootstrap, Some(bootstrap()));
}

#[test]
fn runtime_image_wit_conversions_keep_the_digest_apart_from_the_wasm_hash() {
    use golem_common::model::diff::Hash;
    use golem_common::model::oplog::{
        PublicRuntimeImage, PublicSnapshotState, RuntimeImageBase, RuntimeImageBinding,
        RuntimeImageLink, RuntimeImageOpenEntries, SnapshotState,
    };

    let binding = RuntimeImageBinding {
        component_revision: ComponentRevision::new(5).unwrap(),
        wasm_hash: Hash::new(blake3::hash(b"component wasm")),
        format_version: 2,
    };
    let digest = Hash::new(blake3::hash(b"image bytes"));
    let base = RuntimeImageBase::Link(RuntimeImageLink {
        base: OplogIndex::from_u64(17),
    });
    let payload = OplogPayload::External {
        payload_id: golem_common::model::oplog::PayloadId::new(),
        md5_hash: vec![5; 16],
        cached: None,
    };
    let open_entries = RuntimeImageOpenEntries {
        invocations: vec![OplogIndex::from_u64(5), OplogIndex::from_u64(9)],
        calls: vec![OplogIndex::from_u64(12)],
    };
    let entry = OplogEntry::Snapshot {
        timestamp: Timestamp::now_utc().rounded(),
        state: SnapshotState::RuntimeImage {
            payload: payload.clone(),
            size: 11,
            base: base.clone(),
            binding: Box::new(binding.clone()),
            digest: Box::new(digest),
            open_entries: Box::new(open_entries.clone()),
        },
        active_cards: Vec::new(),
        wallet_generation: 0,
        filesystem_snapshot: None,
        bootstrap: None,
    };

    let encoded = oplog::OplogEntry::try_from(entry).unwrap();
    let decoded = golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap();
    let golem_common::model::oplog::OplogEnrichmentEntry::Other(OplogEntry::Snapshot {
        state:
            SnapshotState::RuntimeImage {
                payload: decoded_payload,
                size: decoded_size,
                base: decoded_base,
                binding: decoded_binding,
                digest: decoded_digest,
                open_entries: decoded_open_entries,
            },
        ..
    }) = decoded
    else {
        panic!("expected a runtime image snapshot")
    };
    assert_eq!(decoded_payload, payload);
    assert_eq!(decoded_size, 11);
    assert_eq!(decoded_base, base);
    assert_eq!(*decoded_binding, binding);
    assert_eq!(*decoded_digest, digest);
    assert_eq!(*decoded_open_entries, open_entries);

    let public = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp: Timestamp::now_utc().rounded(),
        state: PublicSnapshotState::RuntimeImage(PublicRuntimeImage {
            binding,
            base: RuntimeImageBase::Full(golem_schema::Empty {}),
            size: 11,
            digest,
            open_entries,
        }),
        filesystem_snapshot: None,
        bootstrap: None,
    });
    let oplog::PublicOplogEntry::Snapshot(oplog::SnapshotParameters {
        state: oplog::SnapshotState::RuntimeImage(image),
        ..
    }) = oplog::PublicOplogEntry::try_from(public).unwrap()
    else {
        panic!("expected a public runtime image")
    };
    assert_eq!(
        image.digest,
        blake3::hash(b"image bytes").as_bytes().to_vec()
    );
    assert_eq!(
        image.binding.wasm_hash,
        blake3::hash(b"component wasm").as_bytes().to_vec()
    );
    assert_eq!(image.size, 11);
    assert_eq!(image.open_entries.invocations, vec![5, 9]);
    assert_eq!(image.open_entries.calls, vec![12]);
}

fn bootstrap() -> OplogRegion {
    OplogRegion {
        start: OplogIndex::from_u64(3),
        end: OplogIndex::from_u64(7),
    }
}

#[test]
fn raw_update_wit_roundtrip_preserves_bootstrap_ranges() {
    let timestamp = Timestamp::now_utc().rounded();
    let entries = [
        OplogEntry::SuccessfulUpdate {
            timestamp,
            target_revision: ComponentRevision::new(2).unwrap(),
            new_component_size: 100,
            new_total_linear_memory_size: None,
            new_active_plugins: Default::default(),
            snapshot_assisted_details: None,
            bootstrap: Some(bootstrap()),
        },
        OplogEntry::PendingUpdate {
            timestamp,
            description: UpdateDescription::SnapshotAssistedAutomatic {
                target_revision: ComponentRevision::new(2).unwrap(),
                source_component_revision: ComponentRevision::new(1).unwrap(),
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot_index: OplogIndex::from_u64(9),
                snapshot_revision: ComponentRevision::new(1).unwrap(),
                filesystem_snapshot: None,
                snapshot_bootstrap: Some(bootstrap()),
            },
            update_attempt_index: Some(OplogIndex::from_u64(10)),
            // A requester with claims: the raw WIT form keeps it whole.
            requester: Box::new(crate::test_callers::sample_caller()),
        },
    ];

    for entry in entries {
        let encoded = oplog::OplogEntry::try_from(entry.clone()).unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap(),
            entry.into()
        );
    }
}

/// The raw WIT form of a pending update carries its requester as the oplog's bytes. Bytes that do
/// not decode as a caller are refused, never read as another requester.
#[test]
fn raw_wit_pending_update_refuses_a_requester_that_does_not_decode() {
    let entry = OplogEntry::PendingUpdate {
        timestamp: Timestamp::now_utc().rounded(),
        description: UpdateDescription::Automatic {
            target_revision: ComponentRevision::new(2).unwrap(),
        },
        update_attempt_index: None,
        requester: Box::new(crate::test_callers::sample_caller()),
    };
    let oplog::OplogEntry::PendingUpdate(params) = oplog::OplogEntry::try_from(entry).unwrap()
    else {
        panic!("expected a raw WIT pending update");
    };
    assert_eq!(
        golem_common::serialization::deserialize::<golem_common::model::caller::Caller>(
            &params.requester
        )
        .unwrap(),
        crate::test_callers::sample_caller()
    );

    for bytes in [
        Vec::new(),
        vec![3],
        vec![3, 0xff, 0xff, 0xff],
        vec![99, 1, 2],
    ] {
        let mut params = params.clone();
        params.requester = bytes.clone();
        let error = golem_common::model::oplog::OplogEnrichmentEntry::try_from(
            oplog::OplogEntry::PendingUpdate(params),
        )
        .unwrap_err();
        assert!(
            error.contains("requester does not decode"),
            "{bytes:?}: {error}"
        );
    }
}

#[test]
fn public_wit_projection_preserves_bootstrap_ranges() {
    let timestamp = Timestamp::now_utc().rounded();
    let snapshot = PublicOplogEntry::Snapshot(SnapshotParams {
        timestamp,
        state: golem_common::model::oplog::PublicSnapshotState::Application(
            golem_common::model::oplog::PublicApplicationSnapshot {
                data: PublicSnapshotData::Raw(RawSnapshotData {
                    data: vec![1, 2, 3],
                    mime_type: "application/octet-stream".to_string(),
                }),
            },
        ),
        filesystem_snapshot: None,
        bootstrap: Some(bootstrap()),
    });
    let oplog::PublicOplogEntry::Snapshot(snapshot) =
        oplog::PublicOplogEntry::try_from(snapshot).unwrap()
    else {
        panic!("expected public snapshot")
    };
    let wit_bootstrap = snapshot.bootstrap.unwrap();
    assert_eq!((wit_bootstrap.start, wit_bootstrap.end), (3, 7));

    let update = PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
        timestamp,
        target_revision: ComponentRevision::new(2).unwrap(),
        new_component_size: 100,
        new_active_plugins: Default::default(),
        snapshot_assisted_details: None,
        bootstrap: Some(bootstrap()),
    });
    let oplog::PublicOplogEntry::SuccessfulUpdate(update) =
        oplog::PublicOplogEntry::try_from(update).unwrap()
    else {
        panic!("expected public successful update")
    };
    let wit_bootstrap = update.bootstrap.unwrap();
    assert_eq!((wit_bootstrap.start, wit_bootstrap.end), (3, 7));
}

#[test]
fn wit_projection_preserves_wallet_generation_outcomes() {
    let timestamp = Timestamp::now_utc().rounded();
    let card = test_card(CardId::new());
    let card_id = card.card_id;
    let entries = [
        OplogEntry::CardInstalled {
            timestamp,
            entity_parent_start_index: None,
            queued_event_index: None,
            card: Box::new(card.clone().into()),
            wallet_generation: 1,
        },
        OplogEntry::CardRevoked {
            timestamp,
            entity_parent_start_index: None,
            queued_event_index: golem_common::model::OplogIndex::NONE,
            card_id,
            wallet_generation: 3,
        },
        OplogEntry::CardExpired {
            timestamp,
            entity_parent_start_index: None,
            card_id,
            wallet_generation: 4,
        },
    ];

    for entry in entries {
        let encoded = oplog::OplogEntry::try_from(entry.clone()).unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap(),
            entry.into()
        );
    }

    assert!(
        oplog::OplogEntry::try_from(OplogEntry::CardDerived {
            timestamp,
            entity_parent_start_index: None,
            card: Box::new(card.into()),
            wallet_generation: 2,
            transfer_id: None,
        })
        .is_err()
    );
}

#[test]
fn wit_projection_preserves_invocation_wallet_pins() {
    let wallet_token = WalletVersionToken {
        wallet_id_hash: [0x42; 32],
        generation: 73,
    };
    let scope_card_id = CardId::new();
    let pinned_card_ids = vec![CardId::new(), CardId::new()];
    let raw_entry = OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: uuid::Uuid::from_u128(2).into(),
        operation: Box::new(InvocationRequestOperation::AgentMethod {
            method_name: "test".to_string(),
        }),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::AgentMethod {
            input: SchemaValue::Record { fields: Vec::new() }
                .try_into()
                .unwrap(),
            allow_streams: false,
            caller: crate::test_callers::sample_caller(),
            scope_card: None,
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: wallet_token.clone(),
            pinned_card_ids: pinned_card_ids.clone(),
            scope_card_id: Some(scope_card_id),
        }),
    };

    let encoded = oplog::OplogEntry::try_from(raw_entry).unwrap();
    match golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap() {
        golem_common::model::oplog::OplogEnrichmentEntry::Other(
            OplogEntry::AgentInvocationStarted {
                wallet_pin,
                payload,
                ..
            },
        ) => {
            assert_eq!(
                wallet_pin,
                Box::new(InvocationWalletPin {
                    wallet_token: wallet_token.clone(),
                    pinned_card_ids,
                    scope_card_id: Some(scope_card_id),
                })
            );
            // The raw payload keeps the whole recorded caller.
            let payload: StoredAgentInvocationPayload = match payload {
                OplogPayload::Inline(payload) => *payload,
                OplogPayload::SerializedInline { bytes, .. } => {
                    golem_common::serialization::deserialize(&bytes).unwrap()
                }
                other => panic!("expected an inline payload, got {other:?}"),
            };
            let StoredAgentInvocationPayload::AgentMethod { caller, .. } = payload else {
                panic!("expected a method invocation payload");
            };
            assert_eq!(caller, crate::test_callers::sample_caller());
        }
        other => panic!("expected raw invocation-started entry, got {other:?}"),
    }

    let public_entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: uuid::Uuid::from_u128(2).into(),
        invocation: PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: uuid::Uuid::from_u128(2).into(),
            method_name: "test".to_string(),
            function_input: TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(Vec::new())),
                SchemaValue::Record { fields: Vec::new() },
            ),
            trace_id: TraceId::generate(),
            trace_states: Vec::new(),
            invocation_context: Vec::new(),
            caller: PublicCaller::new(
                &crate::test_callers::sample_caller(),
                ClaimVisibility::Shown,
            ),
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: wallet_token.clone(),
            scope_card_id: Some(scope_card_id),
        },
    });
    match oplog::PublicOplogEntry::try_from(public_entry).unwrap() {
        oplog::PublicOplogEntry::AgentInvocationStarted(params) => {
            let oplog::AgentInvocation::AgentMethodInvocation(invocation) = params.invocation
            else {
                panic!("expected a method invocation");
            };
            // The WIT user record has a pair and an authentication time, and no claims.
            let oplog::PublicPrincipal::User(oplog::PublicUserPrincipal {
                pair,
                authenticated_at,
            }) = invocation.caller.original
            else {
                panic!("expected a user at the root");
            };
            assert_eq!(pair.issuer, "https://idp.example/");
            assert_eq!(pair.subject, "user-1");
            assert_eq!(
                super::timestamp_from_datetime(authenticated_at),
                "2026-01-02T03:04:05.678Z".parse::<Timestamp>().unwrap()
            );
            let oplog::PublicPrincipal::Agent(agent) = invocation.caller.immediate else {
                panic!("expected an agent as the immediate caller");
            };
            assert_eq!(agent.agent_type, "TestAgent");
            assert_eq!(
                golem_component_host::agent::decode_agent_id(agent.agent_id),
                golem_common::model::AgentId::from_parts(7, 0xc0)
            );
            assert_eq!(agent.pair.issuer, crate::test_callers::TEST_ISSUER);
            assert_eq!(
                invocation
                    .caller
                    .tokens
                    .iter()
                    .map(|token| (
                        Uuid::from_u64_pair(token.id.high_bits, token.id.low_bits),
                        token
                            .maker
                            .as_ref()
                            .map(|maker| (maker.issuer.clone(), maker.subject.clone()))
                    ))
                    .collect::<Vec<_>>(),
                vec![
                    (
                        Uuid::from_u128(0x70c1),
                        Some((
                            crate::test_callers::TEST_ISSUER.to_string(),
                            "account:1".to_string()
                        ))
                    ),
                    (Uuid::from_u128(0x70c2), None),
                ]
            );
            assert_eq!(
                params.wallet_pin.wallet_token.wallet_id_hash,
                wallet_token.wallet_id_hash
            );
            assert_eq!(
                params.wallet_pin.wallet_token.generation,
                wallet_token.generation
            );
            assert_eq!(
                params.wallet_pin.scope_card_id.map(super::card_id_from_wit),
                Some(scope_card_id)
            );
        }
        other => panic!("expected public invocation-started entry, got {other:?}"),
    }
}

#[test]
fn wit_snapshot_start_preserves_the_recorded_invocation_id() {
    let invocation_id = Uuid::from_u64_pair(0x1234, 0x5678);
    let public = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
        timestamp: Timestamp::now_utc().rounded(),
        invocation_id: invocation_id.into(),
        invocation: PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters {
            caller: PublicCaller::new(&Caller::anonymous(), ClaimVisibility::Hidden),
        }),
        wallet_pin: PublicInvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: [0x42; 32],
                generation: 73,
            },
            scope_card_id: None,
        },
        ancestors: vec![],
    });
    let oplog::PublicOplogEntry::AgentInvocationStarted(params) =
        oplog::PublicOplogEntry::try_from(public).unwrap()
    else {
        panic!("expected snapshot invocation start");
    };
    assert!(matches!(
        params.invocation,
        oplog::AgentInvocation::SaveSnapshot(_)
    ));
    assert_eq!(
        Uuid::from_u64_pair(
            params.invocation_id.high_bits,
            params.invocation_id.low_bits
        ),
        invocation_id
    );
}

#[test]
fn raw_card_transferred_encoders_reject_mismatched_card_id() {
    let payload_card_id = CardId::new();
    let entry = OplogEntry::CardTransferred {
        timestamp: Timestamp::now_utc().rounded(),
        entity_parent_start_index: None,
        transfer_id: Uuid::new_v4(),
        source_card_id: payload_card_id,
        installed_card_id: CardId::new(),
        target_holder: CardHolder::Account(AccountCardHolder {
            account_id: Uuid::new_v4(),
        }),
        card: Box::new(test_card(payload_card_id).into()),
        target_wallet_generation: 0,
    };

    let protobuf_result: Result<golem_api_grpc::proto::golem::worker::RawOplogEntry, String> =
        entry.clone().try_into();
    assert!(protobuf_result.is_err());

    let wit_result = oplog::OplogEntry::try_from(entry);
    assert!(wit_result.is_err());
}

#[test]
fn unsupported_transfer_holders_roundtrip_through_protobuf_but_not_legacy_wit() {
    let unsupported_targets = [
        CardHolder::Account(AccountCardHolder {
            account_id: Uuid::new_v4(),
        }),
        CardHolder::Application(ApplicationCardHolder {
            application_id: Uuid::new_v4(),
        }),
    ];

    for target_holder in unsupported_targets {
        let payload_card_id = CardId::new();
        let entry = OplogEntry::CardEventQueued {
            timestamp: Timestamp::now_utc().rounded(),
            entity_parent_start_index: None,
            event: Box::new(QueuedCardEvent::TransferStarted(QueuedCardEventTransfer {
                transfer_id: Uuid::new_v4(),
                card_id: CardId::new(),
                card: Some(test_card(payload_card_id).into()),
                target_holder,
            })),
        };

        let protobuf_result: Result<golem_api_grpc::proto::golem::worker::RawOplogEntry, String> =
            entry.clone().try_into();
        let protobuf = protobuf_result.expect("unsupported holder transfer intent must encode");
        assert_eq!(OplogEntry::try_from(protobuf).unwrap(), entry);

        assert!(oplog::OplogEntry::try_from(entry).is_err());
    }
}

#[test]
fn legacy_wit_rejects_received_card_transfers_without_fabricating_an_event() {
    let card_id = CardId::new();
    let source_card_id = CardId::new();
    let entry = OplogEntry::CardEventQueued {
        timestamp: Timestamp::now_utc().rounded(),
        entity_parent_start_index: None,
        event: Box::new(QueuedCardEvent::TransferReceived(
            QueuedCardEventTransferReceived {
                transfer_id: Uuid::new_v4(),
                source_card_id,
                card_id,
                card: Some(test_card(card_id).into()),
            },
        )),
    };

    assert!(oplog::OplogEntry::try_from(entry).is_err());
}

#[test]
fn log_conversions_keep_asymmetric_fields_and_the_raw_writer_anchors() {
    use golem_common::model::OplogIndex;
    use golem_common::model::oplog::public_oplog_entry::LogParams;
    use golem_common::model::oplog::{LogLevel, LogTraceContext};

    let timestamp = Timestamp::from(1_700_000_123_456);
    let trace_context = LogTraceContext {
        trace_id: TraceId::from_string("11112222333344445555666677778888").unwrap(),
        span_id: SpanId::from_string("9999aaaabbbbcccc").unwrap(),
    };
    let public_invocation = golem_common::model::InvocationId(Uuid::from_u128(
        0x7766_5544_3322_1100_fedc_ba98_7654_3210,
    ));
    let raw = OplogEntry::Log {
        timestamp,
        invocation: Some(OplogIndex::from_u64(41)),
        parent_start_index: Some(OplogIndex::from_u64(37)),
        level: LogLevel::Warn,
        context: "raw context".to_string(),
        message: "raw message".to_string(),
        trace_context: Some(trace_context.clone()),
    };
    let oplog::OplogEntry::Log(raw) = oplog::OplogEntry::try_from(raw).unwrap() else {
        panic!("expected raw log")
    };
    assert_eq!(raw.timestamp.seconds, 1_700_000_123);
    assert_eq!(raw.timestamp.nanoseconds, 456_000_000);
    assert!(matches!(raw.level, oplog::LogLevel::Warn));
    assert_eq!(raw.context, "raw context");
    assert_eq!(raw.message, "raw message");
    assert_eq!(raw.parent_start_index, Some(37));
    assert_eq!(raw.invocation, Some(41));
    assert_eq!(
        raw.trace_context.as_ref().unwrap().trace_id,
        trace_context.trace_id.to_string()
    );
    assert_eq!(
        raw.trace_context.as_ref().unwrap().span_id,
        trace_context.span_id.to_string()
    );

    let public = PublicOplogEntry::Log(LogParams {
        timestamp,
        invocation_id: Some(public_invocation),
        level: LogLevel::Error,
        context: "public context".to_string(),
        message: "public message".to_string(),
        trace_context: Some(trace_context),
    });
    let oplog::PublicOplogEntry::Log(public) = oplog::PublicOplogEntry::try_from(public).unwrap()
    else {
        panic!("expected public log")
    };
    assert_eq!(public.timestamp.seconds, 1_700_000_123);
    assert_eq!(public.timestamp.nanoseconds, 456_000_000);
    assert!(matches!(public.level, oplog::LogLevel::Error));
    assert_eq!(public.context, "public context");
    assert_eq!(public.message, "public message");
    assert_eq!(
        public.invocation_id.map(Uuid::from),
        Some(public_invocation.0)
    );

    let decoded = golem_common::model::oplog::OplogEnrichmentEntry::try_from(
        oplog::OplogEntry::Log(oplog::RawLogParameters {
            timestamp: super::timestamp_to_instant(Timestamp::from(1_800_000_321_654)),
            parent_start_index: Some(53),
            invocation: Some(59),
            level: oplog::LogLevel::Debug,
            context: "decoded context".to_string(),
            message: "decoded message".to_string(),
            trace_context: Some(oplog::LogTraceContext {
                trace_id: "22223333444455556666777788889999".to_string(),
                span_id: "aaaabbbbccccdddd".to_string(),
            }),
        }),
    )
    .unwrap();
    assert_eq!(
        decoded,
        OplogEntry::Log {
            timestamp: Timestamp::from(1_800_000_321_654),
            invocation: Some(OplogIndex::from_u64(59)),
            parent_start_index: Some(OplogIndex::from_u64(53)),
            level: LogLevel::Debug,
            context: "decoded context".to_string(),
            message: "decoded message".to_string(),
            trace_context: Some(LogTraceContext {
                trace_id: TraceId::from_string("22223333444455556666777788889999").unwrap(),
                span_id: SpanId::from_string("aaaabbbbccccdddd").unwrap(),
            }),
        }
        .into()
    );
}

#[test]
fn timestamp_payload_conversions_and_trace_validation_keep_their_contract() {
    use golem_common::model::oplog::public_oplog_entry::SuspendParams;

    let timestamp = Timestamp::from(1_700_000_123_456);
    let oplog::OplogEntry::Suspend(raw) =
        oplog::OplogEntry::try_from(OplogEntry::Suspend { timestamp }).unwrap()
    else {
        panic!("expected raw suspend")
    };
    assert_eq!(raw.timestamp.seconds, 1_700_000_123);
    assert_eq!(raw.timestamp.nanoseconds, 456_000_000);
    let oplog::PublicOplogEntry::Suspend(public) =
        oplog::PublicOplogEntry::try_from(PublicOplogEntry::Suspend(SuspendParams { timestamp }))
            .unwrap()
    else {
        panic!("expected public suspend")
    };
    assert_eq!(public.timestamp.seconds, 1_700_000_123);
    assert_eq!(public.timestamp.nanoseconds, 456_000_000);
    assert_eq!(
        golem_common::model::oplog::OplogEnrichmentEntry::try_from(oplog::OplogEntry::Suspend(
            oplog::Timestamp {
                timestamp: super::timestamp_to_instant(Timestamp::from(1_800_000_321_654)),
            }
        ))
        .unwrap(),
        OplogEntry::Suspend {
            timestamp: Timestamp::from(1_800_000_321_654)
        }
        .into()
    );

    let error = golem_common::model::oplog::OplogEnrichmentEntry::try_from(oplog::OplogEntry::Log(
        oplog::RawLogParameters {
            timestamp: super::timestamp_to_instant(timestamp),
            parent_start_index: None,
            invocation: None,
            level: oplog::LogLevel::Info,
            context: String::new(),
            message: String::new(),
            trace_context: Some(oplog::LogTraceContext {
                trace_id: "invalid-trace".to_string(),
                span_id: "invalid-span".to_string(),
            }),
        },
    ))
    .unwrap_err();
    assert_eq!(error, TraceId::from_string("invalid-trace").unwrap_err());
}

#[test]
fn raw_create_conversions_flatten_parameters_without_swapping_fields() {
    use golem_common::model::AgentId;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::{AgentMode, OwnerKind};
    use golem_common::model::component::{ComponentId, ComponentRevision};
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::CreateParameters;

    let agent_id = AgentId::from_parts(7, 1);
    let parent = AgentId::from_parts(7, 2);
    let environment_id = EnvironmentId(Uuid::from_u128(0x123456789abcdef0fedcba9876543210));
    let created_by = AccountId(Uuid::from_u128(0x23456789abcdef01edcba9876543210f));
    let instance_id = Uuid::from_u128(0x3456789abcdef012dcba9876543210fe);
    let env = vec![
        ("second".to_string(), "2".to_string()),
        ("first".to_string(), "1".to_string()),
    ];
    for owner_kind in [OwnerKind::ComponentAgent, OwnerKind::OplogProcessor] {
        let never_live = owner_kind == OwnerKind::ComponentAgent;
        let entry = OplogEntry::Create {
            timestamp: Timestamp::from(1_700_000_123_456),
            parameters: Box::new(CreateParameters {
                standalone_tool: None,
                component_id: Some(ComponentId::new()),
                agent_type_name: None,
                canonical_key: None,
                agent_id,
                owner_kind,
                agent_mode: AgentMode::Ephemeral,
                component_revision: ComponentRevision::new(23).unwrap(),
                env: env.clone(),
                environment_id,
                created_by,
                parent: Some(parent),
                component_size: 317,
                initial_total_linear_memory_size: 941,
                initial_active_plugins: Default::default(),
                local_agent_config: Vec::new(),
                constructor_parameters: None,
                instance_id,
                create_request: golem_common::model::oplog::CreateRequest::new(
                    golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                    None,
                    golem_common::model::caller::Caller::anonymous(),
                    &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(
                    ),
                ),
                never_live,
            }),
        };
        let oplog::OplogEntry::Create(mut encoded) = oplog::OplogEntry::try_from(entry).unwrap()
        else {
            panic!("expected create")
        };
        assert_eq!(encoded.timestamp.seconds, 1_700_000_123);
        assert_eq!(encoded.timestamp.nanoseconds, 456_000_000);
        assert_eq!(
            golem_component_host::agent::decode_agent_id(encoded.agent_id),
            agent_id
        );
        assert_eq!(
            golem_component_host::agent::decode_agent_id(encoded.parent.unwrap()),
            parent
        );
        assert!(matches!(
            (owner_kind, encoded.owner_kind),
            (OwnerKind::ComponentAgent, oplog::OwnerKind::ComponentAgent)
                | (OwnerKind::OplogProcessor, oplog::OwnerKind::OplogProcessor)
        ));
        assert!(matches!(encoded.agent_mode, oplog::AgentMode::Ephemeral));
        assert_eq!(encoded.component_revision, 23);
        assert_eq!(encoded.env, env);
        assert_eq!(
            Uuid::from_u64_pair(
                encoded.environment_id.uuid.high_bits,
                encoded.environment_id.uuid.low_bits
            ),
            environment_id.0
        );
        assert_eq!(
            Uuid::from_u64_pair(
                encoded.created_by.uuid.high_bits,
                encoded.created_by.uuid.low_bits
            ),
            created_by.0
        );
        assert_eq!(encoded.component_size, 317);
        assert_eq!(encoded.initial_total_linear_memory_size, 941);
        assert_eq!(encoded.never_live, never_live);
        assert_eq!(
            Uuid::from_u64_pair(encoded.instance_id.high_bits, encoded.instance_id.low_bits),
            instance_id
        );

        encoded.component_revision = 29;
        encoded.component_size = 419;
        encoded.initial_total_linear_memory_size = 1031;
        let golem_common::model::oplog::OplogEnrichmentEntry::CreateProjection {
            timestamp,
            parameters,
        } = golem_common::model::oplog::OplogEnrichmentEntry::try_from(oplog::OplogEntry::Create(
            encoded,
        ))
        .unwrap()
        else {
            panic!("expected decoded create")
        };
        assert_eq!(timestamp, Timestamp::from(1_700_000_123_456));
        assert_eq!(parameters.agent_id, agent_id);
        assert_eq!(parameters.owner_kind, owner_kind);
        assert_eq!(parameters.parent, Some(parent));
        assert_eq!(
            parameters.component_revision,
            ComponentRevision::new(29).unwrap()
        );
        assert_eq!(parameters.component_size, 419);
        assert_eq!(parameters.initial_total_linear_memory_size, 1031);
        assert_eq!(parameters.env, env);
        assert_eq!(parameters.environment_id, environment_id);
        assert_eq!(parameters.created_by, created_by);
        assert_eq!(parameters.instance_id, instance_id);
        assert_eq!(parameters.never_live, never_live);
    }
}

struct TableCapabilityDropper {
    table: wasmtime::component::ResourceTable,
}

impl golem_schema::schema::wit::QuotaTokenHandleDropper for TableCapabilityDropper {
    fn drop_quota_token_handle(
        &mut self,
        handle: wasmtime::component::Resource<golem_schema::schema::wit::QuotaTokenHandleRep>,
    ) {
        let _ = self.table.delete(handle);
    }
}

impl golem_schema::schema::wit::SecretHandleDropper for TableCapabilityDropper {
    fn drop_secret_handle(
        &mut self,
        handle: wasmtime::component::Resource<golem_schema::schema::wit::SecretHandleRep>,
    ) {
        let _ = self.table.delete(handle);
    }
}

impl golem_schema::schema::wit::PermissionCardHandleDropper for TableCapabilityDropper {
    fn drop_permission_card_handle(
        &mut self,
        handle: wasmtime::component::Resource<golem_schema::schema::wit::PermissionCardHandleRep>,
    ) {
        let _ = self.table.delete(handle);
    }
}

impl golem_schema::schema::wit::SchemaValueStreamResolver for TableCapabilityDropper {
    type Error = String;

    fn handle_from_stream(
        &mut self,
        _stream: golem_schema::schema::SchemaValueStream,
    ) -> Result<
        wasmtime::component::Resource<golem_schema::schema::SchemaValueStreamHandleRep>,
        Self::Error,
    > {
        Err("the dropper does not create streams".to_string())
    }

    fn stream_from_handle(
        &mut self,
        _handle: wasmtime::component::Resource<golem_schema::schema::SchemaValueStreamHandleRep>,
    ) -> Result<golem_schema::schema::SchemaValueStream, Self::Error> {
        Err("the dropper does not read streams".to_string())
    }

    fn drop_stream_handle(
        &mut self,
        handle: wasmtime::component::Resource<golem_schema::schema::SchemaValueStreamHandleRep>,
    ) {
        let _ = self.table.delete(handle);
    }
}

fn raw_typed_value(
    value_nodes: Vec<golem_schema::schema::wit::wire::SchemaValueNode>,
) -> golem_schema::schema::wit::wire::TypedSchemaValue {
    use golem_schema::schema::wit::wire;

    wire::TypedSchemaValue {
        graph: wire::SchemaGraph {
            type_nodes: vec![],
            defs: vec![],
            root: 0,
        },
        value: wire::SchemaValueTree {
            value_nodes,
            root: 0,
        },
    }
}

#[test]
fn attachment_observation_rejection_drops_owned_secret() {
    use golem_schema::schema::wit::{SecretHandleRep, wire};
    use wasmtime::component::{Resource, ResourceTable};

    let mut dropper = TableCapabilityDropper {
        table: ResourceTable::new(),
    };
    let secret = dropper
        .table
        .push_resource(SecretHandleRep::new(()))
        .unwrap();
    let probe = Resource::<SecretHandleRep>::new_borrow(secret.rep());
    let entry = oplog::OplogEntry::ToolAttachmentRead(oplog::RawToolAttachmentReadParameters {
        timestamp: super::timestamp_to_instant(Timestamp::from(1_000)),
        entity_parent_start_index: None,
        observation: raw_typed_value(vec![
            wire::SchemaValueNode::BoolValue(false),
            wire::SchemaValueNode::SecretValue(secret),
        ]),
        payload: None,
    });

    assert!(super::reject_quota_handles_in_oplog_entries(vec![(9, entry)], &mut dropper).is_err());
    assert!(dropper.table.get(&probe).is_err());
}

#[test]
fn attachment_rejection_still_drains_transition_and_later_entries() {
    use golem_schema::schema::wit::{
        PermissionCardHandleRep, QuotaTokenHandleRep, SecretHandleRep, wire,
    };
    use wasmtime::component::{Resource, ResourceTable};

    let mut dropper = TableCapabilityDropper {
        table: ResourceTable::new(),
    };
    let card = dropper
        .table
        .push_resource(PermissionCardHandleRep::new(()))
        .unwrap();
    let quota = dropper
        .table
        .push_resource(QuotaTokenHandleRep::new(()))
        .unwrap();
    let secret = dropper
        .table
        .push_resource(SecretHandleRep::new(()))
        .unwrap();
    let card_probe = Resource::<PermissionCardHandleRep>::new_borrow(card.rep());
    let quota_probe = Resource::<QuotaTokenHandleRep>::new_borrow(quota.rep());
    let secret_probe = Resource::<SecretHandleRep>::new_borrow(secret.rep());
    let entry =
        oplog::OplogEntry::ToolAttachmentControl(oplog::RawToolAttachmentControlParameters {
            timestamp: super::timestamp_to_instant(Timestamp::from(1_000)),
            entity_parent_start_index: None,
            attachment: raw_typed_value(vec![wire::SchemaValueNode::PermissionCardHandle(card)]),
            transition: raw_typed_value(vec![wire::SchemaValueNode::QuotaTokenHandle(quota)]),
        });
    let later = oplog::OplogEntry::ToolAttachmentRead(oplog::RawToolAttachmentReadParameters {
        timestamp: super::timestamp_to_instant(Timestamp::from(1_000)),
        entity_parent_start_index: None,
        observation: raw_typed_value(vec![wire::SchemaValueNode::SecretValue(secret)]),
        payload: None,
    });

    let result =
        super::reject_quota_handles_in_oplog_entries(vec![(9, entry), (10, later)], &mut dropper);
    assert!(
        matches!(result, Err(error) if error.starts_with("an attachment must not contain an owned handle"))
    );
    assert!(dropper.table.get(&card_probe).is_err());
    assert!(dropper.table.get(&quota_probe).is_err());
    assert!(dropper.table.get(&secret_probe).is_err());
}

#[test]
fn attachment_transition_rejection_drops_owned_stream() {
    use golem_schema::schema::wit::wire;
    use golem_schema::schema::{SchemaValueStream, SchemaValueStreamHandleRep};
    use wasmtime::component::{Resource, ResourceTable};

    let mut dropper = TableCapabilityDropper {
        table: ResourceTable::new(),
    };
    let stream = dropper
        .table
        .push_resource(SchemaValueStreamHandleRep::new(
            SchemaValueStream::from_host_endpoint(()),
        ))
        .unwrap();
    let probe = Resource::<SchemaValueStreamHandleRep>::new_borrow(stream.rep());
    let entry =
        oplog::OplogEntry::ToolAttachmentControl(oplog::RawToolAttachmentControlParameters {
            timestamp: super::timestamp_to_instant(Timestamp::from(1_000)),
            entity_parent_start_index: None,
            attachment: raw_typed_value(vec![wire::SchemaValueNode::BoolValue(false)]),
            transition: raw_typed_value(vec![wire::SchemaValueNode::StreamValue(stream)]),
        });

    assert!(super::reject_quota_handles_in_oplog_entries(vec![(9, entry)], &mut dropper).is_err());
    assert!(dropper.table.get(&probe).is_err());
}

#[test]
fn handle_free_attachment_entries_survive_sanitization() {
    use golem_common::model::durable_stream::StreamConsumerObservation;
    use golem_common::model::oplog::OplogEnrichmentEntry;
    use golem_common::model::oplog::attachment::{
        ToolAttachmentControl, ToolAttachmentId, ToolAttachmentReadObservation,
        ToolAttachmentReadOutcome, ToolAttachmentSlot,
    };

    let attachment = ToolAttachmentId {
        creation_start: OplogIndex::from_u64(3),
        slot: ToolAttachmentSlot::Stdout,
    };
    let read = OplogEntry::ToolAttachmentRead {
        timestamp: Timestamp::from(1_000),
        entity_parent_start_index: None,
        observation: Box::new(ToolAttachmentReadObservation {
            attachment,
            logical_invocation: Uuid::from_u128(4).into(),
            observation: StreamConsumerObservation::Host,
            ordinal: 5,
            read_attempt_ordinal: 7,
            outcome: ToolAttachmentReadOutcome::Eof {
                terminal_index: OplogIndex::from_u64(8),
            },
            reobserves: None,
        }),
        payload: None,
    };
    let control = OplogEntry::ToolAttachmentControl {
        timestamp: Timestamp::from(2_000),
        entity_parent_start_index: None,
        attachment,
        transition: ToolAttachmentControl::ReaderDiscarded,
    };
    let entries = vec![
        (9, oplog::OplogEntry::try_from(read.clone()).unwrap()),
        (10, oplog::OplogEntry::try_from(control.clone()).unwrap()),
    ];
    let mut dropper = TableCapabilityDropper {
        table: wasmtime::component::ResourceTable::new(),
    };

    let sanitized = super::reject_quota_handles_in_oplog_entries(entries, &mut dropper).unwrap();
    let decoded: Vec<_> = sanitized
        .into_iter()
        .map(|(index, entry)| (index, OplogEnrichmentEntry::try_from(entry).unwrap()))
        .collect();
    assert_eq!(decoded, vec![(9, read.into()), (10, control.into())]);
}

/// A guest supplies raw entries to `enrich-oplog-entries`, so the requests of the divergence of a
/// raw `failed-update` can hold owned capability handles and owned streams. They are deleted from
/// the resource table, in the expected and in the actual step and also when no node reaches them,
/// and the batch is rejected. A stream alone rejects the batch too.
#[test]
fn failed_update_divergence_requests_drop_their_owned_handles() {
    use golem_common::model::oplog::OplogEnrichmentEntry;
    use golem_schema::schema::wit::{QuotaTokenHandleRep, SecretHandleRep, encode_typed, wire};
    use golem_schema::schema::{
        IntoTypedSchemaValue, SchemaValueStream, SchemaValueStreamHandleRep,
    };
    use wasmtime::component::Resource;

    let mut dropper = TableCapabilityDropper {
        table: wasmtime::component::ResourceTable::new(),
    };
    let quota = dropper
        .table
        .push_resource(QuotaTokenHandleRep::new(()))
        .unwrap();
    let secret = dropper
        .table
        .push_resource(SecretHandleRep::new(()))
        .unwrap();
    let stream = |dropper: &mut TableCapabilityDropper| {
        dropper
            .table
            .push_resource(SchemaValueStreamHandleRep::new(
                SchemaValueStream::from_host_endpoint(()),
            ))
            .unwrap()
    };
    let unreachable_stream = stream(&mut dropper);
    let only_stream = stream(&mut dropper);
    let quota_rep = quota.rep();
    let secret_rep = secret.rep();
    let unreachable_stream_rep = unreachable_stream.rep();
    let only_stream_rep = only_stream.rep();
    let host_call = |request| {
        oplog::ReplayStep::HostCall(oplog::ReplayHostCall {
            function_name: "golem::api::oplog::get-oplog".to_string(),
            durable_function_type: oplog::WrappedFunctionType::ReadRemote,
            parent_start_index: None,
            invocation_id: None,
            observational_owner: None,
            carries_request: true,
            request: Some(request),
        })
    };
    let failed_update = |expected, actual| {
        oplog::OplogEntry::FailedUpdate(oplog::FailedUpdateParameters {
            timestamp: super::timestamp_to_instant(Timestamp::from(1_000)),
            target_revision: 2,
            details: None,
            snapshot_assisted_details: None,
            update_attempt_index: None,
            failure_class: oplog::UpdateFailureClass::Divergence,
            divergence: Some(oplog::ReplayDivergence {
                oplog_index: 1,
                expected,
                actual,
                mismatched: vec![],
                replay_start: None,
            }),
        })
    };
    let entry = failed_update(
        host_call(raw_typed_value(vec![
            wire::SchemaValueNode::QuotaTokenHandle(quota),
            wire::SchemaValueNode::StreamValue(unreachable_stream),
        ])),
        host_call(raw_typed_value(vec![wire::SchemaValueNode::SecretValue(
            secret,
        )])),
    );
    let only_stream_entry = failed_update(
        oplog::ReplayStep::EndOfHistory,
        host_call(raw_typed_value(vec![wire::SchemaValueNode::StreamValue(
            only_stream,
        )])),
    );

    assert!(super::reject_quota_handles_in_oplog_entries(vec![(9, entry)], &mut dropper).is_err());
    assert!(
        super::reject_quota_handles_in_oplog_entries(vec![(10, only_stream_entry)], &mut dropper)
            .is_err()
    );
    assert!(
        dropper
            .table
            .get(&Resource::<QuotaTokenHandleRep>::new_borrow(quota_rep))
            .is_err()
    );
    assert!(
        dropper
            .table
            .get(&Resource::<SecretHandleRep>::new_borrow(secret_rep))
            .is_err()
    );
    for stream_rep in [unreachable_stream_rep, only_stream_rep] {
        assert!(
            dropper
                .table
                .get(&Resource::<SchemaValueStreamHandleRep>::new_borrow(
                    stream_rep
                ))
                .is_err()
        );
    }

    let handle_free = || {
        failed_update(
            oplog::ReplayStep::EndOfHistory,
            host_call(encode_typed(&true.into_typed_schema_value().unwrap()).unwrap()),
        )
    };
    let sanitized =
        super::reject_quota_handles_in_oplog_entries(vec![(11, handle_free())], &mut dropper)
            .unwrap();
    let [(index, entry)] = sanitized.try_into().ok().unwrap();
    assert_eq!(index, 11);
    assert_eq!(
        OplogEnrichmentEntry::try_from(entry).unwrap(),
        OplogEnrichmentEntry::try_from(handle_free()).unwrap()
    );
}

/// A guest supplies raw entries to `enrich-oplog-entries`, so the agent config of a raw `create`
/// can hold owned streams and owned capability handles. They are deleted from the resource table
/// in every config entry and the batch is rejected. A stream alone rejects the batch too.
#[test]
fn create_agent_config_rejection_drops_owned_stream_and_handles() {
    use golem_common::model::agent::{AgentMode, OwnerKind};
    use golem_common::model::component::ComponentId;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::{CreateParameters, CreateRequest, CreateRequestKind};
    use golem_schema::schema::wit::{SecretHandleRep, wire};
    use golem_schema::schema::{SchemaValueStream, SchemaValueStreamHandleRep};
    use wasmtime::component::{Resource, ResourceTable};

    let mut dropper = TableCapabilityDropper {
        table: ResourceTable::new(),
    };
    let stream = dropper
        .table
        .push_resource(SchemaValueStreamHandleRep::new(
            SchemaValueStream::from_host_endpoint(()),
        ))
        .unwrap();
    let secret = dropper
        .table
        .push_resource(SecretHandleRep::new(()))
        .unwrap();
    let stream_probe = Resource::<SchemaValueStreamHandleRep>::new_borrow(stream.rep());
    let secret_probe = Resource::<SecretHandleRep>::new_borrow(secret.rep());

    let entry = OplogEntry::Create {
        timestamp: Timestamp::from(1_000),
        parameters: Box::new(CreateParameters {
            standalone_tool: None,
            component_id: Some(ComponentId::new()),
            agent_type_name: None,
            canonical_key: None,
            agent_id: golem_common::model::AgentId::from_parts(7, 1),
            owner_kind: OwnerKind::ComponentAgent,
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::new(1).unwrap(),
            env: Vec::new(),
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            created_by: golem_common::model::account::AccountId(Uuid::from_u128(2)),
            parent: None,
            component_size: 0,
            initial_total_linear_memory_size: 0,
            initial_active_plugins: Default::default(),
            local_agent_config: Vec::new(),
            constructor_parameters: None,
            instance_id: Uuid::from_u128(3),
            create_request: CreateRequest::new(
                CreateRequestKind::GetOrCreate,
                None,
                Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
            never_live: false,
        }),
    };
    let raw_create = |local_agent_config| {
        let oplog::OplogEntry::Create(mut raw) =
            oplog::OplogEntry::try_from(entry.clone()).unwrap()
        else {
            panic!("expected create")
        };
        raw.local_agent_config = local_agent_config;
        oplog::OplogEntry::Create(raw)
    };
    let config = |path: &str, value_nodes| oplog::RawLocalAgentConfigEntry {
        path: vec![path.to_string()],
        value: wire::SchemaValueTree {
            value_nodes,
            root: 0,
        },
    };

    let result = super::reject_quota_handles_in_oplog_entries(
        vec![(
            1,
            raw_create(vec![
                config("stream", vec![wire::SchemaValueNode::StreamValue(stream)]),
                config("secret", vec![wire::SchemaValueNode::SecretValue(secret)]),
            ]),
        )],
        &mut dropper,
    );
    assert!(dropper.table.get(&stream_probe).is_err());
    assert!(dropper.table.get(&secret_probe).is_err());
    assert!(
        matches!(result, Err(error) if error.starts_with("agent config value must not contain an owned handle"))
    );

    let only_stream = dropper
        .table
        .push_resource(SchemaValueStreamHandleRep::new(
            SchemaValueStream::from_host_endpoint(()),
        ))
        .unwrap();
    let only_stream_probe = Resource::<SchemaValueStreamHandleRep>::new_borrow(only_stream.rep());
    let result = super::reject_quota_handles_in_oplog_entries(
        vec![(
            1,
            raw_create(vec![config(
                "stream",
                vec![
                    wire::SchemaValueNode::BoolValue(false),
                    wire::SchemaValueNode::StreamValue(only_stream),
                ],
            )]),
        )],
        &mut dropper,
    );
    assert!(dropper.table.get(&only_stream_probe).is_err());
    assert_eq!(
        result.err().as_deref(),
        Some("agent config value must not contain an owned handle: stream at value node 1")
    );
}

#[test]
fn rpc_waiter_entries_survive_raw_wit_roundtrip_and_encode_publicly() {
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::OplogEnrichmentEntry;
    use golem_common::model::oplog::public_oplog_entry::{
        RpcWaiterRegisteredParams, RpcWaitersWokenParams,
    };
    use golem_common::model::{AgentFingerprint, AgentId, InvocationId};

    let timestamp = Timestamp::now_utc().rounded();
    let invocation_id = InvocationId(Uuid::from_u128(0x0102030405060708090a0b0c0d0e0f10));
    let waiter_agent_id = AgentId::from_parts(7, 3);
    let waiter_environment_id = EnvironmentId(Uuid::from_u128(0x11));
    let waiter_fingerprint = AgentFingerprint(Uuid::from_u128(0x22));

    for entry in [
        OplogEntry::RpcWaiterRegistered {
            timestamp,
            invocation_id,
            waiter_agent_id,
            waiter_environment_id,
            waiter_fingerprint,
        },
        OplogEntry::RpcWaitersWoken {
            timestamp,
            invocation_id,
        },
    ] {
        let wire: oplog::OplogEntry = entry.clone().try_into().unwrap();
        assert_eq!(OplogEnrichmentEntry::try_from(wire).unwrap(), entry.into());
    }

    let oplog::PublicOplogEntry::RpcWaiterRegistered(registered) =
        oplog::PublicOplogEntry::try_from(PublicOplogEntry::RpcWaiterRegistered(
            RpcWaiterRegisteredParams {
                timestamp,
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
            },
        ))
        .unwrap()
    else {
        panic!("expected rpc-waiter-registered");
    };
    assert_eq!(Uuid::from(registered.invocation_id), invocation_id.0);
    assert_eq!(
        golem_component_host::agent::decode_agent_id(registered.waiter_agent_id),
        waiter_agent_id
    );
    assert_eq!(
        Uuid::from_u64_pair(
            registered.waiter_environment_id.uuid.high_bits,
            registered.waiter_environment_id.uuid.low_bits
        ),
        waiter_environment_id.0
    );
    assert_eq!(
        Uuid::from(registered.waiter_fingerprint),
        waiter_fingerprint.0
    );

    let oplog::PublicOplogEntry::RpcWaitersWoken(woken) = oplog::PublicOplogEntry::try_from(
        PublicOplogEntry::RpcWaitersWoken(RpcWaitersWokenParams {
            timestamp,
            invocation_id,
        }),
    )
    .unwrap() else {
        panic!("expected rpc-waiters-woken");
    };
    assert_eq!(Uuid::from(woken.invocation_id), invocation_id.0);
}

#[test]
fn public_tool_failures_use_shared_rpc_errors() {
    use golem_common::model::oplog::public_oplog_entry::ExternalToolResultParameters;
    use golem_common::model::oplog::types::{
        SerializableCustomToolError, SerializableToolError, SerializableToolRpcError,
    };
    use golem_common::model::oplog::{PublicAgentInvocationResult, PublicExternalToolResult};
    use golem_common::schema::IntoTypedSchemaValue;
    use golem_schema::schema::wit::{decode_typed, wire};

    let payload = (21_u32, "missing-record".to_string())
        .into_typed_schema_value()
        .unwrap();
    for error in [
        SerializableToolRpcError::Cancelled,
        SerializableToolRpcError::NotFound("missing tool".into()),
        SerializableToolRpcError::RemoteToolError(Box::new(SerializableToolError::CustomError(
            Box::new(SerializableCustomToolError {
                name: "lookup-failed".into(),
                payload: payload.clone(),
            }),
        ))),
    ] {
        let result = PublicAgentInvocationResult::ExternalTool(ExternalToolResultParameters {
            result: PublicExternalToolResult::Failure(error.clone()),
        });
        let oplog::AgentInvocationResult::ExternalTool(result) = result.try_into().unwrap() else {
            panic!("expected an external tool result");
        };
        match (error, result.result) {
            (SerializableToolRpcError::Cancelled, Err(wire::RpcError::Cancelled(details))) => {
                assert_eq!(details, "tool invocation was cancelled");
            }
            (
                SerializableToolRpcError::NotFound(expected),
                Err(wire::RpcError::NotFound(details)),
            ) => {
                assert_eq!(details, expected);
            }
            (
                SerializableToolRpcError::RemoteToolError(_),
                Err(wire::RpcError::RemoteToolError(wire::ToolError::CustomError(error))),
            ) => {
                assert_eq!(error.name, "lookup-failed");
                assert_eq!(decode_typed(&error.payload).unwrap(), payload);
            }
            other => panic!("the public projection changed the error category: {other:?}"),
        }
    }
}

/// The raw WIT forms of the records of a control's effect carry their requester as the oplog's
/// bytes, and the public WIT forms carry the public caller. Bytes that do not decode as a caller
/// are refused. An internal effect keeps no requester through either form.
#[test]
fn wit_control_records_keep_their_requester() {
    use golem_common::model::InvocationId;
    use golem_common::model::component::PluginInstallationId;
    use golem_common::model::component::PluginPriority;
    use golem_common::model::oplog::public_oplog_entry::{
        ActivatePluginParams, CancelPendingInvocationParams, DeactivatePluginParams,
        PluginInstallationDescription, ResumeRequestedParams, ResumedParams, RevertParams,
        SimulatedCrashParams,
    };

    let timestamp = Timestamp::now_utc().rounded();
    let requester = crate::test_callers::sample_caller();
    let boxed = || Box::new(requester.clone());
    let invocation_id = InvocationId::new();
    let region = OplogRegion {
        start: OplogIndex::from_u64(3),
        end: OplogIndex::from_u64(7),
    };
    let entries = [
        OplogEntry::Resumed {
            timestamp,
            requester: Some(boxed()),
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id,
            requester: Some(boxed()),
            removal_reason: None,
        },
        OplogEntry::SimulatedCrash {
            timestamp,
            requester: boxed(),
        },
        OplogEntry::ResumeRequested {
            timestamp,
            requester: boxed(),
        },
        OplogEntry::Revert {
            timestamp,
            dropped_region: region.clone(),
            restored_revision: ComponentRevision::new(4).unwrap(),
            requester: boxed(),
        },
        OplogEntry::ActivatePlugin {
            timestamp,
            installation_id: PluginInstallationId::new(),
            requester: boxed(),
        },
        OplogEntry::DeactivatePlugin {
            timestamp,
            installation_id: PluginInstallationId::new(),
            requester: boxed(),
        },
    ];

    fn requester_bytes(entry: &mut oplog::OplogEntry) -> &mut Vec<u8> {
        match entry {
            oplog::OplogEntry::Resumed(params) => params.requester.as_mut().unwrap(),
            oplog::OplogEntry::CancelPendingInvocation(params) => {
                params.requester.as_mut().unwrap()
            }
            oplog::OplogEntry::SimulatedCrash(params) => &mut params.requester,
            oplog::OplogEntry::ResumeRequested(params) => &mut params.requester,
            oplog::OplogEntry::Revert(params) => &mut params.requester,
            oplog::OplogEntry::ActivatePlugin(params) => &mut params.requester,
            oplog::OplogEntry::DeactivatePlugin(params) => &mut params.requester,
            other => panic!("expected a raw WIT record with a requester, got {other:?}"),
        }
    }

    for entry in entries {
        let mut encoded = oplog::OplogEntry::try_from(entry.clone()).unwrap();
        assert_eq!(
            golem_common::serialization::deserialize::<Caller>(requester_bytes(&mut encoded))
                .unwrap(),
            requester,
            "{entry:?}"
        );
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap(),
            entry.clone().into()
        );
        for bytes in [Vec::new(), vec![3], vec![99, 1, 2]] {
            let mut broken = oplog::OplogEntry::try_from(entry.clone()).unwrap();
            *requester_bytes(&mut broken) = bytes.clone();
            let error =
                golem_common::model::oplog::OplogEnrichmentEntry::try_from(broken).unwrap_err();
            assert!(
                error.contains("requester does not decode"),
                "{entry:?} {bytes:?}: {error}"
            );
        }
    }

    for internal in [
        OplogEntry::Resumed {
            timestamp,
            requester: None,
        },
        OplogEntry::CancelPendingInvocation {
            timestamp,
            invocation_id,
            requester: None,
            removal_reason: None,
        },
    ] {
        let encoded = oplog::OplogEntry::try_from(internal.clone()).unwrap();
        assert_eq!(
            golem_common::model::oplog::OplogEnrichmentEntry::try_from(encoded).unwrap(),
            internal.into()
        );
    }

    let public = PublicCaller::new(&requester, ClaimVisibility::Hidden);
    let expected = format!(
        "{:?}",
        super::public_entries::public_caller_to_wit(public.clone())
    );
    let public_requesters = |requester: Option<PublicCaller>| {
        [
            PublicOplogEntry::Resumed(ResumedParams {
                timestamp,
                requester: requester.clone(),
            }),
            PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
                timestamp,
                invocation_id,
                requester,
                removal_reason: None,
            }),
        ]
        .map(
            |entry| match oplog::PublicOplogEntry::try_from(entry).unwrap() {
                oplog::PublicOplogEntry::Resumed(params) => params.requester,
                oplog::PublicOplogEntry::CancelPendingInvocation(params) => params.requester,
                other => panic!("unexpected public WIT entry {other:?}"),
            },
        )
    };
    for wit in public_requesters(Some(public.clone())) {
        assert_eq!(format!("{:?}", wit.expect("a requester")), expected);
    }
    for wit in public_requesters(None) {
        assert!(wit.is_none());
    }
    let crash = PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
        timestamp,
        requester: public.clone(),
    });
    let oplog::PublicOplogEntry::SimulatedCrash(params) =
        oplog::PublicOplogEntry::try_from(crash).unwrap()
    else {
        panic!("expected a public WIT simulated crash");
    };
    assert_eq!(format!("{:?}", params.requester), expected);
    let resume = PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
        timestamp,
        requester: public.clone(),
    });
    let oplog::PublicOplogEntry::ResumeRequested(params) =
        oplog::PublicOplogEntry::try_from(resume).unwrap()
    else {
        panic!("expected a public WIT resume request");
    };
    assert_eq!(format!("{:?}", params.requester), expected);
    let revert = PublicOplogEntry::Revert(RevertParams {
        timestamp,
        dropped_region: region,
        restored_revision: ComponentRevision::new(4).unwrap(),
        requester: public.clone(),
    });
    let oplog::PublicOplogEntry::Revert(params) =
        oplog::PublicOplogEntry::try_from(revert).unwrap()
    else {
        panic!("expected a public WIT revert");
    };
    assert_eq!(params.restored_revision, 4);
    assert_eq!(format!("{:?}", params.requester), expected);
    let plugin = PluginInstallationDescription {
        installation_id: PluginInstallationId::new(),
        installation_name: "installation".to_string(),
        plugin_priority: PluginPriority(1),
        plugin_name: "plugin".to_string(),
        plugin_version: "1.0.0".to_string(),
        parameters: BTreeMap::new(),
    };
    let activate = PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
        timestamp,
        plugin: plugin.clone(),
        requester: public.clone(),
    });
    let oplog::PublicOplogEntry::ActivatePlugin(params) =
        oplog::PublicOplogEntry::try_from(activate).unwrap()
    else {
        panic!("expected a public WIT plugin activation");
    };
    assert_eq!(format!("{:?}", params.requester), expected);
    let deactivate = PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
        timestamp,
        plugin,
        requester: public,
    });
    let oplog::PublicOplogEntry::DeactivatePlugin(params) =
        oplog::PublicOplogEntry::try_from(deactivate).unwrap()
    else {
        panic!("expected a public WIT plugin deactivation");
    };
    assert_eq!(format!("{:?}", params.requester), expected);
}
