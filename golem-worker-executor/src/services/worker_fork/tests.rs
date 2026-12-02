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

use golem_common::model::{IdempotencyKey, InvocationId};
use uuid::Uuid;
fn test_invocation_id(value: String) -> InvocationId {
    InvocationId(Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes()))
}

use super::*;
use golem_common::base_model::component::ComponentRevision;
use golem_common::model::caller::Caller;
use golem_common::model::card::{CardId, InvocationWalletPin, WalletVersionToken};
use golem_common::model::component::ComponentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::{OplogPayload, UpdateDescription};
use golem_common::model::{InvocationRequestOperation, StoredAgentInvocationPayload};
use golem_common::schema::SchemaValue;
use std::collections::HashSet;
use test_r::test;

fn agent_id(name: &str) -> AgentId {
    crate::test_agent_id(name)
}

fn owned_agent_id(name: &str) -> OwnedAgentId {
    OwnedAgentId::new(
        golem_common::model::environment::EnvironmentId(Uuid::from_u128(1)),
        &agent_id(name),
    )
}

pub struct StageRace {
    pub service: crate::services::oplog::PrimaryOplogService,
    pub target: OwnedAgentId,
    metadata: AgentMetadata,
    indexed: Arc<crate::storage::indexed::memory::InMemoryIndexedStorage>,
    _scheduler: Arc<UnusedScheduler>,
}

struct UnusedScheduler;

#[async_trait]
impl crate::services::scheduler::SchedulerService for UnusedScheduler {
    async fn schedule(
        &self,
        _: jiff::Timestamp,
        _: golem_common::model::ScheduledAction,
    ) -> golem_common::model::ScheduleId {
        unreachable!()
    }

    async fn schedule_with_id(
        &self,
        _: golem_common::model::ScheduleId,
        _: jiff::Timestamp,
        _: golem_common::model::ScheduledAction,
    ) -> golem_common::model::ScheduleId {
        unreachable!()
    }

    async fn cancel(&self, _: golem_common::model::ScheduleId) {
        unreachable!()
    }
}

impl StageRace {
    pub async fn new() -> Self {
        use crate::services::oplog::{OplogService, SealService};
        use crate::services::shard::ShardServiceDefault;
        use golem_common::model::{ShardEpoch, ShardId, ShardLeaseClock, ShardLeaseRevision};
        let indexed = Arc::new(crate::storage::indexed::memory::InMemoryIndexedStorage::new());
        let blobs = Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new());
        let service = crate::services::oplog::PrimaryOplogService::new(
            indexed.clone(),
            blobs.clone(),
            1,
            1,
            1,
            32,
            golem_common::model::RetryConfig::default(),
        )
        .await;
        let shard = Arc::new(ShardServiceDefault::new());
        shard.register(
            1,
            &std::collections::HashMap::from([(ShardId::new(0), ShardEpoch(1))]),
            Some(ShardLeaseClock {
                sent_at: std::time::Instant::now(),
                wall_anchor: std::time::SystemTime::now(),
                ttl: std::time::Duration::from_secs(60),
            }),
            ShardLeaseRevision {
                incarnation: Uuid::new_v4(),
                number: 1,
            },
            std::num::NonZeroUsize::MIN,
        );
        let scheduler = Arc::new(UnusedScheduler);
        let scheduler_ref: Arc<dyn crate::services::scheduler::SchedulerService> =
            scheduler.clone();
        service.set_seal_service(Arc::new(SealService::new(
            indexed.clone(),
            blobs,
            Arc::new(crate::storage::keyvalue::memory::InMemoryKeyValueStorage::new()),
            shard,
            Arc::downgrade(&scheduler_ref),
            crate::services::golem_config::OplogConfig {
                blob_storage_layers: 1,
                ..Default::default()
            },
            Default::default(),
        )));
        let target = owned_agent_id("stage-race-target");
        let metadata = AgentMetadata {
            agent_id: target.agent_id,
            component_id: ComponentId(Uuid::from_u128(2)),
            agent_type_name: None,
            canonical_key: None,
            constructor_parameters: None,
            owner_kind: OwnerKind::ComponentAgent,
            env: vec![],
            environment_id: target.environment_id,
            created_by: AccountId::new(),
            created_by_email: golem_common::model::account::AccountEmail::new("fork@test"),
            config: vec![],
            created_at: Timestamp::now_utc(),
            parent: None,
            last_known_status: golem_common::model::AgentStatusRecord::default(),
            fingerprint: AgentFingerprint::new(),
            agent_mode: AgentMode::Durable,
            standalone_tool: None,
            create_request: CreateRequest::new(
                golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                None,
                Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
        };
        Self {
            service,
            target,
            metadata,
            indexed,
            _scheduler: scheduler,
        }
    }

    pub async fn hidden_stage(&self) -> (Uuid, Arc<dyn Oplog>) {
        use crate::services::oplog::OplogService;
        let stage_id = Uuid::new_v4();
        let mut metadata = self.metadata.clone();
        metadata.fingerprint = AgentFingerprint(stage_id);
        let stage = self
            .service
            .create_staged(&self.target, AgentMode::Durable, stage_id, metadata)
            .await
            .unwrap();
        (stage_id, stage)
    }

    pub async fn discard(&self, stage_id: Uuid) {
        discard_stage(&self.service, &self.target, stage_id).await;
    }

    fn create_entry(&self, instance_id: Uuid) -> OplogEntry {
        OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
            agent_id: self.target.agent_id,
            component_id: self.metadata.component_id,
            agent_type_name: None,
            canonical_key: None,
            constructor_parameters: None,
            owner_kind: OwnerKind::ComponentAgent,
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::INITIAL,
            env: vec![],
            environment_id: self.target.environment_id,
            created_by: self.metadata.created_by,
            parent: None,
            component_size: 100,
            initial_total_linear_memory_size: 100,
            initial_active_plugins: Default::default(),
            local_agent_config: vec![],
            instance_id,
            create_request: self.metadata.create_request.clone(),
            never_live: false,
            standalone_tool: self.metadata.standalone_tool.clone(),
        }))
    }

    pub async fn publish(
        &self,
        hash: [u8; 32],
        export: Option<golem_common::model::durable_stream::StreamExportFork>,
        initialized: Option<golem_common::model::durable_stream::StreamExportForkInitializedRecord>,
    ) {
        self.publish_after(hash, export, initialized, |_| async {})
            .await;
    }

    async fn publish_after<F, Fut>(
        &self,
        hash: [u8; 32],
        export: Option<golem_common::model::durable_stream::StreamExportFork>,
        initialized: Option<golem_common::model::durable_stream::StreamExportForkInitializedRecord>,
        before_publication: F,
    ) where
        F: FnOnce(Arc<dyn Oplog>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        use crate::services::oplog::OplogService;
        use golem_common::model::durable_stream::StreamForkCutRecord;
        let metadata = &self.metadata;
        let stage_id = metadata.fingerprint.0;
        let stage = self
            .service
            .create_staged(&self.target, AgentMode::Durable, stage_id, metadata.clone())
            .await
            .unwrap();
        stage.add(self.create_entry(stage_id)).await.unwrap();
        stage.add(OplogEntry::suspend()).await.unwrap();
        let cut = StreamSessionRecord::ForkCut(StreamForkCutRecord {
            format_version: 1,
            request_hash: hash.to_vec(),
            creation_fingerprint: metadata.fingerprint,
            export,
            cut_index: OplogIndex::from_u64(2),
            revert: None,
            epoch_floor: 1,
            selected_stream_id: None,
            retained_through: None,
        });
        for record in
            std::iter::once(cut).chain(initialized.map(StreamSessionRecord::ExportForkInitialized))
        {
            let record = stage.upload_payload(&record).await.unwrap();
            stage
                .add(OplogEntry::StreamSession {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: None,
                    record,
                    summary: None,
                })
                .await
                .unwrap();
        }
        stage.commit(CommitLevel::Always).await.unwrap();
        before_publication(stage.clone()).await;
        let last = stage.current_oplog_index().await;
        drop(stage);
        let _lifecycle = self.service.lock_lifecycle(&self.target.agent_id).await;
        assert!(
            self.service
                .publish_staged(
                    &self.target,
                    AgentMode::Durable,
                    crate::services::oplog::StagePublication::for_tests(stage_id),
                    last,
                )
                .await
                .unwrap()
        );
        self.discard(stage_id).await;
    }
}

#[test]
async fn fork_publication_reconciles_a_target_created_after_preflight() {
    use crate::services::oplog::{OplogService, StagePublication};

    for matching in [true, false] {
        let race = StageRace::new().await;
        let cut = OplogIndex::from_u64(2);
        let hash = [7; 32];
        assert_eq!(
            publication::existing_fork(&race.service, &race.target, cut, hash)
                .await
                .unwrap(),
            publication::ExistingFork::Absent
        );
        let winner_hash = if matching { hash } else { [8; 32] };
        race.publish(winner_hash, None, None).await;
        let (stage_id, stage) = race.hidden_stage().await;
        stage.add(OplogEntry::suspend()).await.unwrap();
        stage.commit(CommitLevel::Always).await.unwrap();
        let last = stage.current_oplog_index().await;
        let _lifecycle = race.service.lock_lifecycle(&race.target.agent_id).await;
        assert!(
            !race
                .service
                .publish_staged(
                    &race.target,
                    AgentMode::Durable,
                    StagePublication::for_tests(stage_id),
                    last
                )
                .await
                .unwrap()
        );
        let answer = publication::existing_fork(&race.service, &race.target, cut, hash)
            .await
            .unwrap()
            .matches(&race.target);
        if matching {
            assert!(answer.unwrap());
        } else {
            assert!(matches!(
                answer,
                Err(WorkerExecutorError::AgentAlreadyExists { .. })
            ));
        }
        drop(stage);
        race.discard(stage_id).await;
    }
}

#[test]
async fn parallel_stages_are_hidden_and_independently_writable() {
    use crate::services::oplog::OplogService;
    use crate::storage::indexed::{IndexedStorageLabelledApi, IndexedStorageNamespace};

    let race = StageRace::new().await;
    let (first_id, first) = race.hidden_stage().await;
    let (second_id, second) = race.hidden_stage().await;
    assert_ne!(first_id, second_id);
    for stage in [&first, &second] {
        stage.add(OplogEntry::suspend()).await.unwrap();
        stage.commit(CommitLevel::Always).await.unwrap();
    }
    for stage_id in [first_id, second_id] {
        assert!(
            race.indexed
                .with("test", "stage_isolation")
                .exists(
                    IndexedStorageNamespace::StagedOpLog {
                        owned_agent_id: race.target.clone(),
                        agent_mode: AgentMode::Durable,
                    },
                    &format!("{}/{stage_id}", race.target.environment_id.0),
                )
                .await
                .unwrap()
        );
    }
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        assert!(!race.service.exists(&race.target, mode).await.unwrap());
    }
    let existing = publication::existing_fork(
        &race.service,
        &race.target,
        OplogIndex::from_u64(2),
        [7; 32],
    )
    .await
    .unwrap();
    assert_eq!(existing, publication::ExistingFork::Absent);
    drop(first);
    race.discard(first_id).await;
    assert!(
        race.service
            .staged_exists(&race.target, AgentMode::Durable, second_id)
            .await
            .unwrap()
    );
    second.add(OplogEntry::suspend()).await.unwrap();
    second.commit(CommitLevel::Always).await.unwrap();
    drop(second);
    race.discard(second_id).await;
}

#[test]
async fn ordinary_create_over_abandoned_stage_rows_keeps_the_target_after_cleanup() {
    use crate::services::oplog::OplogService;

    let race = StageRace::new().await;
    let (stage_id, stage) = race.hidden_stage().await;
    stage.add(OplogEntry::suspend()).await.unwrap();
    stage.commit(CommitLevel::Always).await.unwrap();
    drop(stage);
    let initial = race.create_entry(race.metadata.fingerprint.0).rounded();
    let oplog = race
        .service
        .create(
            &mut race.service.lock_lifecycle(&race.target.agent_id).await,
            &mut OpenContext::default(),
            &race.target,
            AgentMode::Durable,
            initial.clone(),
            race.metadata.clone(),
            read_only_lock::arc_swap::ReadOnlyView::new(Arc::new(arc_swap::ArcSwap::from_pointee(
                race.metadata.last_known_status.clone(),
            ))),
            read_only_lock::std::ReadOnlyLock::new(Arc::new(std::sync::RwLock::new(
                ExecutionStatus::Suspended {
                    agent_mode: AgentMode::Durable,
                    timestamp: Timestamp::now_utc(),
                },
            ))),
            Some(golem_common::model::ShardEpoch(1)),
        )
        .await
        .unwrap();
    race.discard(stage_id).await;
    assert_eq!(
        oplog
            .read_exact(OplogIndex::INITIAL, 1)
            .await
            .unwrap()
            .get(&OplogIndex::INITIAL),
        Some(&initial)
    );
    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
}

#[test]
async fn fork_publication_over_abandoned_stage_rows_is_isolated_from_cleanup() {
    let race = StageRace::new().await;
    let (abandoned_id, abandoned) = race.hidden_stage().await;
    abandoned.add(OplogEntry::suspend()).await.unwrap();
    abandoned.commit(CommitLevel::Always).await.unwrap();
    drop(abandoned);
    let hash = [7; 32];
    race.publish(hash, None, None).await;
    race.discard(abandoned_id).await;
    assert!(
        publication::existing_fork(&race.service, &race.target, OplogIndex::from_u64(2), hash)
            .await
            .unwrap()
            .matches(&race.target)
            .unwrap()
    );
}

#[test]
#[test_r::timeout("30s")]
async fn stage_admission_and_discard_do_not_wait_for_the_target_guard() {
    use crate::services::oplog::OplogService;

    let race = StageRace::new().await;
    let target_guard = race.service.lock_lifecycle(&race.target.agent_id).await;
    let (stage_id, stage) = race.hidden_stage().await;
    stage.add(OplogEntry::suspend()).await.unwrap();
    stage.commit(CommitLevel::Always).await.unwrap();
    let closed = stage.closed();
    drop(stage);
    closed.await.unwrap();
    assert!(
        race.service
            .staged_exists(&race.target, AgentMode::Durable, stage_id)
            .await
            .unwrap()
    );

    race.discard(stage_id).await;
    assert!(
        !race
            .service
            .staged_exists(&race.target, AgentMode::Durable, stage_id)
            .await
            .unwrap()
    );
    drop(target_guard);
}

#[test]
#[test_r::timeout("30s")]
async fn independent_service_stage_cleanup_keeps_parallel_stage_publishable() {
    use crate::services::oplog::{OplogService, PrimaryOplogService};

    let race = StageRace::new().await;
    let old_service = PrimaryOplogService::new(
        race.indexed.clone(),
        Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new()),
        1,
        1,
        1,
        32,
        golem_common::model::RetryConfig::default(),
    )
    .await;
    let old_id = Uuid::new_v4();
    let mut metadata = race.metadata.clone();
    metadata.fingerprint = AgentFingerprint(old_id);
    let old = old_service
        .create_staged(&race.target, AgentMode::Durable, old_id, metadata)
        .await
        .unwrap();
    old.add(OplogEntry::suspend()).await.unwrap();
    old.commit(CommitLevel::Always).await.unwrap();
    let closed = old.closed();
    drop(old);
    closed.await.unwrap();
    let hash = [7; 32];
    let target = race.target.clone();
    race.publish_after(hash, None, None, |replacement| async move {
        old_service
            .discard_staged(&target, AgentMode::Durable, old_id)
            .await
            .unwrap();
        replacement.add(OplogEntry::suspend()).await.unwrap();
        replacement.commit(CommitLevel::Always).await.unwrap();
    })
    .await;
    assert!(
        publication::existing_fork(&race.service, &race.target, OplogIndex::from_u64(2), hash,)
            .await
            .unwrap()
            .matches(&race.target)
            .unwrap()
    );
}

#[test]
async fn empty_stage_admission_has_no_target_presence_or_seal_side_effects() {
    use crate::services::oplog::{OplogService, seal::AgentSealState};

    let race = StageRace::new().await;
    let (first_id, first) = race.hidden_stage().await;
    assert!(matches!(
        race.service
            .seal_service()
            .unwrap()
            .state(&race.target)
            .await
            .unwrap(),
        AgentSealState::Absent
    ));
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        assert!(!race.service.exists(&race.target, mode).await.unwrap());
    }

    let (second_id, second) = race.hidden_stage().await;
    assert_ne!(first_id, second_id);
    assert!(matches!(
        race.service
            .seal_service()
            .unwrap()
            .state(&race.target)
            .await
            .unwrap(),
        AgentSealState::Absent
    ));
    for stage_id in [first_id, second_id] {
        assert!(
            !race
                .service
                .staged_exists(&race.target, AgentMode::Durable, stage_id)
                .await
                .unwrap()
        );
    }
    drop((first, second));
    race.discard(first_id).await;
    race.discard(second_id).await;
}

#[test]
async fn stage_appends_commits_and_guest_results_are_isolated_from_publication() {
    for winner in [None, Some(true), Some(false)] {
        for operation in ["append", "commit", "guest-result"] {
            let race = StageRace::new().await;
            let (stage_id, stage) = race.hidden_stage().await;
            stage.add(OplogEntry::suspend()).await.unwrap();
            let hash = [7; 32];
            if let Some(matching) = winner {
                race.publish(if matching { hash } else { [8; 32] }, None, None)
                    .await;
            }
            let result: Result<(), WorkerExecutorError> = async {
                match operation {
                    "append" => {
                        stage.add(OplogEntry::suspend()).await?;
                    }
                    "commit" => {
                        stage.commit(CommitLevel::Always).await?;
                    }
                    "guest-result" => {
                        publication::write_guest_result(
                            stage.as_ref(),
                            ForkCallOwner::default(),
                            &race.target.agent_id,
                        )
                        .await?;
                    }
                    _ => unreachable!(),
                }
                Ok(())
            }
            .await;
            result.unwrap();
            stage.commit(CommitLevel::Always).await.unwrap();
            drop(stage);
            race.discard(stage_id).await;
            let answer = publication::existing_fork(
                &race.service,
                &race.target,
                OplogIndex::from_u64(2),
                hash,
            )
            .await
            .unwrap()
            .matches(&race.target);
            match winner {
                Some(true) => assert!(answer.unwrap()),
                Some(false) => assert!(matches!(
                    answer,
                    Err(WorkerExecutorError::AgentAlreadyExists { .. })
                )),
                None => assert!(!answer.unwrap()),
            }
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn export_input_and_terminal_commits_are_isolated_from_other_stages() {
    use crate::durable_host::durable_stream::tests as stream_tests;
    use golem_common::model::durable_stream::{
        StreamInvocationId, StreamItemsPayload, StreamRegistrationCoordinate, StreamRootKind,
        StreamSourceKind,
    };
    for input in [false, true] {
        for winner in [None, Some(true), Some(false)] {
            let race = StageRace::new().await;
            let (stage_id, stage) = race.hidden_stage().await;
            let fingerprint = AgentFingerprint(stage_id);
            let invocation = StreamInvocationId {
                callee_environment_id: race.target.environment_id,
                callee: race.target.agent_id,
                callee_fingerprint: fingerprint,
                idempotency_key: InvocationId(Uuid::new_v4()),
            };
            let identity = stream_tests::TestIdentity {
                environment_id: race.target.environment_id,
                agent_id: race.target.agent_id,
                fingerprint,
                invocation: invocation.clone(),
            };
            let producer = DurableStreamStore::load(
                stage.clone(),
                race.target.environment_id,
                race.target.agent_id,
                fingerprint,
                None,
            )
            .await
            .unwrap();
            let handle = producer
                .register(
                    None,
                    stream_tests::registration(
                        &identity,
                        StreamRegistrationCoordinate::Root {
                            invocation_id: invocation.clone(),
                            root_kind: StreamRootKind::MethodInput,
                            recursive_value_path: Vec::new(),
                        },
                        StreamSourceKind::ExternalInlineInput,
                    ),
                )
                .await
                .unwrap()
                .value;
            let (other_id, other) = race.hidden_stage().await;
            other.add(OplogEntry::suspend()).await.unwrap();
            other.commit(CommitLevel::Always).await.unwrap();
            drop(other);
            race.discard(other_id).await;
            let result = producer
                .append_external_input(
                    None,
                    &invocation,
                    handle.stream_id,
                    input.then(|| StreamItemsPayload::PackedU8(vec![7])),
                    (!input).then_some((StreamTerminalAuthor::Protocol, StreamTerminal::Finished)),
                    None,
                )
                .await
                .unwrap();
            assert!(matches!(
                result,
                crate::durable_host::durable_stream::ExternalAppendOutcome::Accepted(_)
            ));
            stage.commit(CommitLevel::Always).await.unwrap();
            let hash = [7; 32];
            if let Some(matching) = winner {
                race.publish(if matching { hash } else { [8; 32] }, None, None)
                    .await;
            }
            drop(producer);
            drop(stage);
            race.discard(stage_id).await;
            let answer = publication::existing_fork(
                &race.service,
                &race.target,
                OplogIndex::from_u64(2),
                hash,
            )
            .await
            .unwrap()
            .matches(&race.target);
            match winner {
                Some(true) => assert!(answer.unwrap()),
                Some(false) => assert!(matches!(
                    answer,
                    Err(WorkerExecutorError::AgentAlreadyExists { .. })
                )),
                None => assert!(!answer.unwrap()),
            }
        }
    }
}

fn holder(owned_agent_id: &OwnedAgentId) -> CardHolder {
    CardHolder::Agent(AgentCardHolder {
        environment_id: owned_agent_id.environment_id,
        agent_id: owned_agent_id.agent_id,
    })
}

#[test]
fn fork_rewrites_invocation_wallet_identity() {
    let source = owned_agent_id("source");
    let target = owned_agent_id("target");
    let entry = OplogEntry::AgentInvocationStarted {
        timestamp: Timestamp::now_utc(),
        invocation_id: test_invocation_id("fork-wallet-pin".to_string()),
        operation: Box::new(InvocationRequestOperation::AgentMethod {
            method_name: "test".to_string(),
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
        wallet_pin: Box::new(InvocationWalletPin {
            wallet_token: WalletVersionToken {
                wallet_id_hash: holder(&source).wallet_id_hash(),
                generation: 7,
            },
            pinned_card_ids: Vec::new(),
            scope_card_id: None,
        }),
    };

    match rewrite_forked_oplog_entry(entry, &source, &target) {
        OplogEntry::AgentInvocationStarted { wallet_pin, .. } => assert_eq!(
            wallet_pin.wallet_token.wallet_id_hash,
            holder(&target).wallet_id_hash()
        ),
        other => panic!("expected pinned invocation start, got {other:?}"),
    }
}

#[test]
fn fork_target_create_records_the_fork_request_not_the_source_request() {
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::{AgentMode, OwnerKind};
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::oplog::{CreateParameters, CreateRequestKind};

    let source = agent_id("source");
    let target = agent_id("target");
    let source_request = CreateRequest::new(
        CreateRequestKind::Exclusive,
        Some(IdempotencyKey::new("source-create".to_string())),
        Caller::anonymous(),
        &InvocationContextStack::fresh_rounded(),
    );
    let fork_request = CreateRequest::new(
        CreateRequestKind::Fork,
        None,
        crate::test_callers::agent_caller(agent_id("forker")),
        &InvocationContextStack::fresh_rounded(),
    );
    let entry = OplogEntry::create(Box::new(CreateParameters {
        standalone_tool: None,
        agent_id: source,
        component_id: ComponentId(Uuid::from_u128(2)),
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
        initial_total_linear_memory_size: 100,
        initial_active_plugins: HashSet::new(),
        local_agent_config: vec![],
        constructor_parameters: None,
        instance_id: Uuid::new_v4(),
        create_request: source_request,
        never_live: false,
    }));
    let instance_id = Uuid::new_v4();

    match DefaultWorkerFork::<crate::workerctx::default::Context>::update_agent_id(
        entry,
        &target,
        instance_id,
        fork_request.clone(),
    ) {
        Some(OplogEntry::Create { parameters, .. }) => {
            assert_eq!(parameters.agent_id, target);
            assert_eq!(parameters.instance_id, instance_id);
            assert_eq!(parameters.create_request, fork_request);
        }
        other => panic!("expected a Create entry, got {other:?}"),
    }
}

#[test]
fn fork_rewrites_only_local_transfer_holders() {
    let source = owned_agent_id("source");
    let target = owned_agent_id("target");
    let remote = owned_agent_id("remote");
    let entry = OplogEntry::CardTransferStarted {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        transfer_id: Uuid::new_v4(),
        card_id: CardId::new(),
        source_holder: holder(&source),
        target_holder: holder(&remote),
        source_wallet_generation: 8,
    };

    match rewrite_forked_oplog_entry(entry, &source, &target) {
        OplogEntry::CardTransferStarted {
            source_holder,
            target_holder,
            ..
        } => {
            assert_eq!(source_holder, holder(&target));
            assert_eq!(target_holder, holder(&remote));
        }
        other => panic!("expected transfer start, got {other:?}"),
    }
}

fn revision(value: u64) -> ComponentRevision {
    ComponentRevision::new(value).unwrap()
}

fn index(value: u64) -> OplogIndex {
    OplogIndex::from_u64(value)
}

fn automatic_admission(target: u64) -> OplogEntry {
    OplogEntry::pending_update(
        UpdateDescription::Automatic {
            target_revision: revision(target),
        },
        None,
        Box::new(golem_common::model::caller::Caller::anonymous()),
    )
}

fn assisted_strategy(
    target: u64,
    admission: u64,
    snapshot: u64,
    name: Option<FilesystemSnapshotName>,
) -> OplogEntry {
    OplogEntry::pending_update(
        UpdateDescription::SnapshotAssistedAutomatic {
            target_revision: revision(target),
            source_component_revision: revision(1),
            source_revision_start_index: OplogIndex::INITIAL,
            snapshot_index: index(snapshot),
            snapshot_revision: revision(1),
            filesystem_snapshot: name,
            snapshot_bootstrap: None,
        },
        Some(index(admission)),
        Box::new(golem_common::model::caller::Caller::anonymous()),
    )
}

fn manual_pending_update(target: u64, name: Option<FilesystemSnapshotName>) -> OplogEntry {
    OplogEntry::pending_update(
        UpdateDescription::SnapshotBased {
            target_revision: revision(target),
            payload: OplogPayload::Inline(Box::new(vec![])),
            mime_type: "application/octet-stream".to_string(),
            filesystem_snapshot: name,
        },
        None,
        Box::new(golem_common::model::caller::Caller::anonymous()),
    )
}

fn manual_invocation(target: u64) -> OplogEntry {
    OplogEntry::PendingAgentInvocation {
        timestamp: Timestamp::now_utc(),
        not_before: None,
        invocation_id: InvocationId(Uuid::new_v4()),
        operation: Box::new(InvocationRequestOperation::ManualUpdate {
            target_revision: revision(target),
        }),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
            requester: golem_common::model::caller::Caller::anonymous(),
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
    }
}

fn succeeded(target: u64) -> OplogEntry {
    OplogEntry::successful_update(revision(target), 10, None, HashSet::new(), None, None)
}

/// The updates of the prefix `entries` from oplog index 2, with the regions in `deleted`.
fn fork_updates(
    entries: &[OplogEntry],
    deleted: &[u64],
) -> (Box<[OplogEntry]>, Option<FilesystemSnapshotName>) {
    let (cancellations, baseline) = entries
        .iter()
        .enumerate()
        .fold(ForkUpdates::default(), |updates, (position, entry)| {
            let at = position as u64 + 2;
            updates.after(index(at), entry, deleted.contains(&at))
        })
        .into_parts();
    (cancellations.collect(), baseline)
}

/// The target revision, the attempt index, the details, the snapshot-assisted pending update
/// index and the snapshot fault of each failed update in `entries`.
#[allow(clippy::type_complexity)]
fn failed_updates(
    entries: &[OplogEntry],
) -> Vec<(
    ComponentRevision,
    Option<OplogIndex>,
    Option<String>,
    Option<OplogIndex>,
    bool,
)> {
    entries
        .iter()
        .map(|entry| match entry {
            OplogEntry::FailedUpdate {
                target_revision,
                details,
                snapshot_assisted_details,
                update_attempt_index,
                snapshot_fault,
                ..
            } => (
                *target_revision,
                *update_attempt_index,
                details.clone(),
                snapshot_assisted_details
                    .as_ref()
                    .map(|details| details.pending_update_index),
                snapshot_fault.is_some(),
            ),
            other => panic!("expected a failed update, got {other:?}"),
        })
        .collect()
}

#[test]
fn early_manual_failure_does_not_consume_automatic_fork_update() {
    let (cancelled, _) = fork_updates(
        &[
            automatic_admission(2),
            OplogEntry::failed_update(
                revision(2),
                None,
                None,
                Some(index(3)),
                None,
                golem_common::model::oplog::UpdateFailureClass::Other,
                None,
            ),
        ],
        &[],
    );

    assert_eq!(
        failed_updates(&cancelled),
        vec![(
            revision(2),
            Some(index(2)),
            Some("cancelled by fork".to_string()),
            None,
            false
        )],
        "the fork must retain the Automatic request so it receives its own cancellation"
    );
}

#[test]
fn a_successful_assisted_update_makes_the_name_of_its_record_the_fork_baseline() {
    let manual = FilesystemSnapshotName::update();
    let assisted = FilesystemSnapshotName::periodic();

    let named = fork_updates(
        &[
            manual_pending_update(2, Some(manual.clone())),
            succeeded(2),
            automatic_admission(3),
            assisted_strategy(3, 4, 2, Some(assisted.clone())),
            succeeded(3),
        ],
        &[],
    );
    let unnamed = fork_updates(
        &[
            manual_pending_update(2, Some(manual.clone())),
            succeeded(2),
            automatic_admission(3),
            assisted_strategy(3, 4, 2, None),
            succeeded(3),
        ],
        &[],
    );
    let plain = fork_updates(
        &[
            manual_pending_update(2, Some(manual.clone())),
            succeeded(2),
            automatic_admission(3),
            succeeded(3),
        ],
        &[],
    );
    let reverted = fork_updates(
        &[
            manual_pending_update(2, Some(manual.clone())),
            succeeded(2),
            automatic_admission(3),
            assisted_strategy(3, 4, 2, Some(assisted.clone())),
            succeeded(3),
        ],
        &[6],
    );

    assert_eq!(
        [named.1, unnamed.1, plain.1, reverted.1],
        [Some(assisted), None, Some(manual.clone()), Some(manual)]
    );
}

#[test]
fn a_fork_cancels_a_pending_assisted_update_with_its_admission_and_its_details() {
    let (cancelled, _) = fork_updates(
        &[
            automatic_admission(3),
            assisted_strategy(3, 2, 1, Some(FilesystemSnapshotName::periodic())),
        ],
        &[],
    );

    assert_eq!(
        failed_updates(&cancelled),
        vec![(
            revision(3),
            Some(index(2)),
            Some("cancelled by fork".to_string()),
            Some(index(3)),
            false
        )]
    );
}

/// The updates of a prefix with deleted regions are the same when the fold reads only the
/// entries that [`ForkUpdates::update_entry`] keeps, and a kept manual update invocation is
/// its admission.
#[test]
fn the_updates_of_the_kept_entries_are_the_updates_of_the_whole_prefix() {
    let invocation = OplogEntry::PendingAgentInvocation {
        timestamp: Timestamp::now_utc(),
        not_before: None,
        invocation_id: InvocationId(Uuid::new_v4()),
        operation: Box::new(InvocationRequestOperation::SaveSnapshot),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
            caller: golem_common::model::caller::Caller::anonymous(),
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
    };
    let entries = [
        automatic_admission(3),
        invocation.clone(),
        manual_invocation(4),
        assisted_strategy(3, 2, 1, Some(FilesystemSnapshotName::periodic())),
        OplogEntry::pending_update(
            UpdateDescription::SnapshotBased {
                target_revision: revision(4),
                payload: OplogPayload::Inline(Box::new(vec![])),
                mime_type: "application/octet-stream".to_string(),
                filesystem_snapshot: None,
            },
            Some(index(4)),
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
        invocation,
        succeeded(3),
        manual_invocation(5),
        OplogEntry::failed_update(
            revision(5),
            None,
            None,
            Some(index(9)),
            None,
            golem_common::model::oplog::UpdateFailureClass::Other,
            None,
        ),
        manual_pending_update(6, Some(FilesystemSnapshotName::update())),
        manual_invocation(7),
    ];
    let kept_outcome = |entries: &[OplogEntry], deleted: &[u64]| {
        let (cancellations, baseline) = entries
            .iter()
            .enumerate()
            .fold(ForkUpdates::default(), |updates, (position, entry)| {
                let at = position as u64 + 2;
                let manual_update = match entry {
                    OplogEntry::PendingAgentInvocation { operation, .. } => {
                        operation.manual_update_target()
                    }
                    _ => None,
                };
                match ForkUpdates::update_entry(entry.clone(), manual_update) {
                    Some(kept) => updates.after_kept(index(at), kept, deleted.contains(&at)),
                    None => updates,
                }
            })
            .into_parts();
        (failed_updates(&cancellations.collect::<Vec<_>>()), baseline)
    };

    let outcome = |entries: &[OplogEntry], deleted: &[u64]| {
        let (cancellations, baseline) = fork_updates(entries, deleted);
        (failed_updates(&cancellations), baseline)
    };

    [
        vec![],
        vec![4, 5, 6],
        vec![8, 9, 10],
        vec![3, 4, 5, 6, 7, 8],
    ]
    .iter()
    .for_each(|deleted| {
        assert_eq!(
            kept_outcome(&entries, deleted),
            outcome(&entries, deleted),
            "{deleted:?}"
        )
    });
    assert!(!fork_updates(&entries, &[]).0.is_empty());

    let stored = OplogEntry::PendingAgentInvocation {
        timestamp: Timestamp::now_utc(),
        not_before: None,
        invocation_id: InvocationId(Uuid::new_v4()),
        operation: Box::new(InvocationRequestOperation::ManualUpdate {
            target_revision: revision(4),
        }),
        payload: OplogPayload::SerializedInline {
            bytes: golem_common::serialization::serialize(
                &StoredAgentInvocationPayload::ManualUpdate {
                    requester: golem_common::model::caller::Caller::anonymous(),
                },
            )
            .unwrap(),
            cached: None,
        },
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
    };
    assert!(matches!(
        ForkUpdates::update_entry(stored, Some(revision(4))),
        Some(KeptUpdateEntry::ManualAdmission {
            target_revision,
            ..
        }) if target_revision == revision(4)
    ));
}

/// The manual admission variant fits in the niche of the oplog entry, so a kept entry is no
/// larger than the oplog entry that the copy kept before.
#[test]
fn a_kept_update_entry_has_the_size_of_an_oplog_entry() {
    assert_eq!(
        std::mem::size_of::<KeptUpdateEntry>(),
        std::mem::size_of::<OplogEntry>()
    );
}

#[test]
fn a_fork_cancels_a_manual_update_invocation_that_no_pending_update_paired_after_the_queue() {
    let (cancelled, _) = fork_updates(
        &[
            automatic_admission(3),
            manual_invocation(4),
            manual_invocation(5),
        ],
        &[],
    );
    let (paired, _) = fork_updates(
        &[
            manual_invocation(4),
            OplogEntry::pending_update(
                UpdateDescription::SnapshotBased {
                    target_revision: revision(4),
                    payload: OplogPayload::Inline(Box::new(vec![])),
                    mime_type: "application/octet-stream".to_string(),
                    filesystem_snapshot: None,
                },
                Some(index(2)),
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ),
        ],
        &[],
    );

    let cancelled_by_fork = Some("cancelled by fork".to_string());
    assert_eq!(
        failed_updates(&cancelled),
        vec![
            (
                revision(3),
                Some(index(2)),
                cancelled_by_fork.clone(),
                None,
                false
            ),
            (
                revision(4),
                Some(index(3)),
                cancelled_by_fork.clone(),
                None,
                false
            ),
            (
                revision(5),
                Some(index(4)),
                cancelled_by_fork.clone(),
                None,
                false
            ),
        ]
    );
    assert_eq!(
        failed_updates(&paired),
        vec![(revision(4), Some(index(2)), cancelled_by_fork, None, false)]
    );
}
