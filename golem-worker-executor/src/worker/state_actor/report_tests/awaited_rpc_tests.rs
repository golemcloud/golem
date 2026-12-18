use super::*;
use crate::services::HasOplogService;
use crate::services::oplog::TEST_READ;
use crate::services::rpc::awaited_rpc::{VerifiedAwaitedRpc, VerifiedDroppedRpc};
use golem_common::model::oplog::{
    AwaitedRpcBinding, AwaitedRpcSource, AwaitedRpcState, DroppedRpcCancelDisposition,
};
use golem_common::model::{AgentInvocation, IdempotencyKey, InvocationRequestKey};
use test_r::{test, timeout};

struct Fixture {
    actor: WorkerStateActor<Context>,
    deps: All<Context>,
    account: AccountId,
    lifecycle: Arc<Mutex<WorkerLifecycle>>,
    oplog: Arc<dyn Oplog>,
    shutdown: crate::services::shutdown::Shutdown,
    _tasks: tokio::task::JoinSet<anyhow::Result<()>>,
    binding: Box<AwaitedRpcBinding>,
    /// The `Start` request of the last bound source call.
    request: Box<golem_common::model::oplog::HostRequest>,
    invocation: AgentInvocation,
    mode: AgentMode,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_mode(AgentMode::Durable).await
    }

    async fn with_mode(mode: AgentMode) -> Self {
        Self::with_epoch(mode, None).await
    }

    async fn with_epoch(mode: AgentMode, epoch: Option<golem_common::model::ShardEpoch>) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let service = Arc::new(
            PrimaryOplogService::new(
                Arc::new(ReadCountingIndexedStorage::new()),
                Arc::new(ReadCountingBlobStorage::new()),
                0,
                0,
                1024,
                0,
                RetryConfig::default(),
            )
            .await,
        );
        let mut config = GolemConfig {
            key_value_storage: KeyValueStorageConfig::InMemory(KeyValueStorageInMemoryConfig {}),
            indexed_storage: IndexedStorageConfig::InMemory(IndexedStorageInMemoryConfig {}),
            scheduler_storage: SchedulerStorageConfig::InMemory(SchedulerStorageInMemoryConfig {}),
            blob_storage: BlobStorageConfig::InMemory(InMemoryBlobStorageConfig {}),
            resource_limits: ResourceLimitsConfig::Disabled(ResourceLimitsDisabledConfig {}),
            ..Default::default()
        };
        config.filesystem_storage.mode = FilesystemStorageMode::Temporary;
        config.engine.enable_fs_cache = false;
        config.oplog.sweep.enabled = false;
        config.invocation_results.recent_capacity = 1;
        config.invocation_results.bloom_bits = 64;
        config.set_golem_issuer(TEST_ISSUER.parse().unwrap());
        let shutdown = crate::services::shutdown::Shutdown::new();
        let mut tasks = tokio::task::JoinSet::new();
        let bootstrap = ReportBootstrap(service.clone(), Default::default());
        let (deps, _, _) = crate::create_worker_executor_impl::<Context, _>(
            config,
            &bootstrap,
            tokio::runtime::Handle::current(),
            &Arc::new(crate::services::worker_activator::LazyWorkerActivator::new()),
            shutdown.clone(),
            &mut tasks,
            golem_service_base::storage::blob::s3::ConfiguredS3BlobStorageFactory::default(),
        )
        .await
        .unwrap();
        crate::services::HasShardService::shard_service(&deps).install_unexpiring(
            1,
            &HashMap::from([(
                golem_common::model::ShardId::new(0),
                golem_common::model::ShardEpoch(0),
            )]),
        );
        let id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(71, 9));
        let account = AccountId::new();
        let mut metadata = make_agent_metadata(id.agent_id, account, id.environment_id);
        metadata.agent_mode = mode;
        let fingerprint = metadata.fingerprint;
        let oplog = service
            .create_fresh(
                &mut service.lock_lifecycle(&id.agent_id).await,
                &id,
                mode,
                create_test_entry(
                    id.agent_id,
                    mode,
                    ComponentRevision::INITIAL,
                    id.environment_id,
                    account,
                    fingerprint.0,
                ),
                metadata,
                default_last_known_status(),
                default_execution_status(mode),
                epoch,
            )
            .await
            .unwrap();
        let initial = calculate_last_known_status_for_existing_worker(&deps, &id, mode, None)
            .await
            .unwrap();
        let current = Arc::new(ArcSwap::from_pointee(initial.clone()));
        let detached = Arc::new(AtomicBool::new(false));
        let lifecycle = Arc::new(Mutex::new(WorkerLifecycle::unresolved()));
        let flusher = AgentStatusFlusher::new(
            id.clone(),
            fingerprint,
            false,
            true,
            deps.worker_service(),
            deps.active_agents().status_flush_queue(),
            Some(initial),
            current.clone(),
            detached.clone(),
            tokio::sync::watch::channel(None).1,
        );
        let actor = WorkerStateActor::new(
            deps.clone(),
            id.clone(),
            fingerprint,
            mode,
            account,
            None,
            oplog.clone(),
            current,
            detached,
            Arc::new(WorkerStatusMetric::new(AgentStatus::Idle)),
            flusher,
            Arc::new(AtomicU64::new(0)),
            lifecycle.clone(),
        );
        let request_key = InvocationRequestKey::Internal(IdempotencyKey::fresh());
        let invocation = AgentInvocation::AgentMethod {
            idempotency_key: request_key.finalize(id.agent_id, fingerprint, "read").id(),
            method_name: "read".into(),
            allow_streams: false,
            input: SchemaValue::Tuple {
                elements: vec![SchemaValue::U32(17)],
            }
            .try_into()
            .unwrap(),
            invocation_context: InvocationContextStack::fresh_rounded(),
            caller: golem_common::model::caller::Caller::anonymous(),
            scope_card: None,
            ancestors: Default::default(),
            authority: None,
            parent_invocation: None,
        };
        let binding = Box::new(AwaitedRpcBinding {
            source: AwaitedRpcSource {
                owner: OwnedAgentId::new(id.environment_id, &AgentId::from_parts(72, 3)),
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
                start_index: OplogIndex::from_u64(5),
            },
            target: id,
            target_fingerprint: fingerprint,
            request_key,
            method_name: "read".into(),
            payload: invocation.clone().into_parts().1.into_stored().1,
            source_request_digest: [31; 32],
            logical_streaming_origin: None,
        });
        Self {
            actor,
            deps,
            account,
            lifecycle,
            oplog,
            shutdown,
            _tasks: tasks,
            binding,
            request: Box::new(golem_common::model::oplog::HostRequest::NoInput(
                golem_common::model::oplog::HostRequestNoInput {},
            )),
            invocation,
            mode,
        }
    }

    async fn source() -> (Self, OplogIndex) {
        let mut fixture =
            Self::with_epoch(AgentMode::Durable, Some(golem_common::model::ShardEpoch(0))).await;
        std::mem::swap(
            &mut fixture.binding.target,
            &mut fixture.binding.source.owner,
        );
        std::mem::swap(
            &mut fixture.binding.target_fingerprint,
            &mut fixture.binding.source.fingerprint,
        );
        let bound = fixture
            .bind_call(SchemaValue::Tuple {
                elements: vec![SchemaValue::U32(17)],
            })
            .await;
        (fixture, bound)
    }

    /// Replaces the invocation, and the binding that dispatches it, with a new call of `input`.
    fn next_invocation(&mut self, input: SchemaValue) {
        let request_key = InvocationRequestKey::Internal(IdempotencyKey::fresh());
        let AgentInvocation::AgentMethod {
            idempotency_key,
            input: invocation_input,
            ..
        } = &mut self.invocation
        else {
            unreachable!("the fixture invokes a method")
        };
        *idempotency_key = request_key
            .finalize(
                self.binding.target.agent_id,
                self.binding.target_fingerprint,
                &self.binding.method_name,
            )
            .id();
        *invocation_input = input.try_into().unwrap();
        self.binding.request_key = request_key;
        self.binding.payload = self.invocation.clone().into_parts().1.into_stored().1;
    }

    /// Starts a source call of `input` and commits its binding.
    async fn bind_call(&mut self, input: SchemaValue) -> OplogIndex {
        use golem_common::model::oplog::{
            DurableFunctionType, HostRequest, HostRequestGolemRpcInvoke,
            host_functions::HostFunctionName,
        };

        self.next_invocation(input.clone());
        let fixture = self;
        let request = HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
            remote_agent_id: fixture.binding.target.agent_id,
            request_key: fixture.binding.request_key.clone(),
            method_name: fixture.binding.method_name.clone(),
            input,
            logical_streaming_origin: None,
            remote_agent_type: None,
            remote_agent_parameters: None,
            scope_card: None,
            ancestors: Default::default(),
        });
        let start_index = fixture
            .oplog
            .add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(request.clone()))),
                durable_function_type: DurableFunctionType::WriteRemote,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        fixture.binding.source.start_index = start_index;
        fixture.binding.source_request_digest =
            AwaitedRpcBinding::request_digest(&request).unwrap();
        *fixture.request = request;
        fixture
            .actor
            .bind_awaited_rpc(fixture.binding.clone(), fixture.request.clone())
            .await
            .unwrap()
    }

    /// Records the result of the current source call.
    async fn end_call(&self) -> OplogIndex {
        let end = self
            .oplog
            .add(OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: self.binding.source.start_index,
                response: None,
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        self.actor
            .commit_and_update_state(CommitLevel::Always)
            .await
            .unwrap();
        end
    }

    /// The awaited RPC state of a status folded from the start of the oplog.
    async fn cold_state(&self, owner: &OwnedAgentId) -> AwaitedRpcState {
        calculate_last_known_status_for_existing_worker(&self.deps, owner, self.mode, None)
            .await
            .unwrap()
            .awaited_rpc
    }

    async fn drop_source(&self, expected_binding: OplogIndex) -> Result<(), WorkerExecutorError> {
        self.actor
            .commit
            .run_status_job(|done| StatusJob::RecordDroppedRpc {
                entry: Box::new(OplogEntry::Cancelled {
                    timestamp: Timestamp::now_utc(),
                    start_index: self.binding.source.start_index,
                    partial: None,
                    span_finished: None,
                    awaited_rpc_binding: None,
                }),
                expected_binding: Some(expected_binding),
                _worker_keepalive: Arc::new(()),
                done,
            })
            .await
    }

    async fn reserve(&self) -> Result<OplogIndex, WorkerExecutorError> {
        self.actor
            .reserve_awaited_rpc(
                self.binding.clone(),
                self.lifecycle.clone().lock_owned().await,
            )
            .await
    }

    async fn admit(
        &self,
        index: OplogIndex,
    ) -> Result<Arc<InvocationAdmission>, WorkerExecutorError> {
        assert_eq!(
            self.actor.status().await.awaited_rpc.reservations[&self.binding.invocation_id()].index,
            index
        );
        self.actor
            .begin_invocation_admission(
                &self.invocation,
                Some(VerifiedAwaitedRpc {
                    binding: self.binding.clone(),
                }),
            )
            .await
    }

    async fn restart(&mut self) {
        self.actor.stop_handle().stop_and_wait().await.unwrap();
        let owner = self.actor.commit.owned_agent_id.clone();
        let fingerprint = if owner == self.binding.source.owner {
            self.binding.source.fingerprint
        } else {
            self.binding.target_fingerprint
        };
        let status =
            calculate_last_known_status_for_existing_worker(&self.deps, &owner, self.mode, None)
                .await
                .unwrap();
        let current = Arc::new(ArcSwap::from_pointee(status.clone()));
        let detached = Arc::new(AtomicBool::new(false));
        self.lifecycle = Arc::new(Mutex::new(WorkerLifecycle::unresolved()));
        let flusher = AgentStatusFlusher::new(
            owner.clone(),
            fingerprint,
            false,
            true,
            self.deps.worker_service(),
            self.deps.active_agents().status_flush_queue(),
            Some(status),
            current.clone(),
            detached.clone(),
            tokio::sync::watch::channel(None).1,
        );
        self.actor = WorkerStateActor::new(
            self.deps.clone(),
            owner,
            fingerprint,
            self.mode,
            self.account,
            None,
            self.oplog.clone(),
            current,
            detached,
            Arc::new(WorkerStatusMetric::new(AgentStatus::Idle)),
            flusher,
            Arc::new(AtomicU64::new(0)),
            self.lifecycle.clone(),
        );
    }

    async fn close(self) {
        self.actor.stop_handle().stop_and_wait().await.unwrap();
        self.oplog.stop_and_wait().await.unwrap();
        self.shutdown
            .cancel_and_wait_for_tracked(Duration::from_secs(5))
            .await;
    }

    async fn cancel(&self, index: OplogIndex) -> DroppedRpcCancelDisposition {
        assert_eq!(
            self.actor.status().await.awaited_rpc.reservations[&self.binding.invocation_id()].index,
            index
        );
        self.actor
            .cancel_awaited_rpc(
                VerifiedDroppedRpc {
                    binding: self.binding.clone(),
                },
                self.lifecycle.clone().lock_owned().await,
            )
            .await
            .unwrap()
            .0
    }

    async fn start(&self, invocation_id: InvocationId) {
        let (operation, payload) = self
            .oplog
            .upload_request(self.invocation.clone().into_parts().1)
            .await
            .unwrap();
        let context = InvocationContextStack::fresh_rounded();
        self.oplog
            .add(OplogEntry::AgentInvocationStarted {
                timestamp: Timestamp::now_utc(),
                invocation_id,
                operation: Box::new(operation),
                payload,
                trace_id: context.trace_id.clone(),
                trace_states: context.trace_states.clone(),
                invocation_context: context.to_oplog_data(),
                wallet_pin: Box::new(InvocationWalletPin {
                    wallet_token: WalletVersionToken {
                        wallet_id_hash: [0; 32],
                        generation: 0,
                    },
                    pinned_card_ids: Vec::new(),
                    scope_card_id: None,
                }),
                ancestors: Default::default(),
            })
            .await
            .unwrap();
        self.actor
            .commit_and_update_state(CommitLevel::Always)
            .await
            .unwrap();
    }

    async fn finish(&self, invocation_id: InvocationId, value: u32, awaits_settlement: bool) {
        self.start(invocation_id).await;
        self.oplog
            .add(OplogEntry::AgentInvocationFinished {
                timestamp: Timestamp::now_utc(),
                invocation_id,
                result: golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
                    Box::new(
                        AgentInvocationResult::AgentMethod {
                            output: SchemaValue::U32(value),
                        }
                        .into(),
                    ),
                )),
                method_name: Some("read".into()),
                consumed_fuel: 17,
                component_revision: ComponentRevision::INITIAL,
                awaits_settlement,
                tool_contract: None,
            })
            .await
            .unwrap();
        self.actor
            .commit_and_update_state(CommitLevel::Always)
            .await
            .unwrap();
    }

    async fn append(
        &self,
        admission: Arc<InvocationAdmission>,
    ) -> Result<InvocationAppendOutcome, WorkerExecutorError> {
        let (operation, payload) = self
            .oplog
            .upload_request(self.invocation.clone().into_parts().1)
            .await
            .unwrap();
        let context = InvocationContextStack::fresh_rounded();
        let entry = OplogEntry::pending_agent_invocation(
            None,
            self.binding.invocation_id(),
            Box::new(operation),
            payload,
            context.trace_id.clone(),
            context.trace_states.clone(),
            context.to_oplog_data(),
            Box::default(),
            true,
            None,
        );
        let status = self.actor.repaired_status().await.unwrap();
        self.actor
            .append_invocation_if_version(
                entry,
                None,
                Some(admission),
                None,
                self.binding.invocation_id(),
                status.invocation_results.change_generation(),
                status.invocation_results.revert_generation(),
                None,
                self.lifecycle.clone().lock_owned().await,
            )
            .await
    }
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_pending_intent_survives_a_snapshot_skip_and_cold_status_rebuild() {
    use golem_common::model::ShardEpoch;

    let (mut fixture, bound) = Fixture::source().await;
    fixture.drop_source(bound).await.unwrap();
    let cancelled = fixture.oplog.current_oplog_index().await;
    let revision = ComponentRevision::new(2).unwrap();
    fixture
        .oplog
        .add(OplogEntry::pending_update(
            golem_common::model::oplog::UpdateDescription::SnapshotBased {
                target_revision: revision,
                payload: OplogPayload::Inline(Box::new(vec![17, 83])),
                mime_type: "application/octet-stream".into(),
                filesystem_snapshot: None,
            },
            None,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))
        .await
        .unwrap();
    fixture
        .oplog
        .add(OplogEntry::successful_update(
            revision,
            100,
            None,
            Default::default(),
            None,
            None,
        ))
        .await
        .unwrap();
    fixture
        .actor
        .commit_and_update_state(CommitLevel::Always)
        .await
        .unwrap();
    fixture.restart().await;
    let status = fixture.actor.repaired_status().await.unwrap();
    assert!(status.skipped_regions.is_in_deleted_region(bound));
    assert!(!status.deleted_regions.is_in_deleted_region(bound));
    let pending = fixture
        .actor
        .reconcile_dropped_rpcs(ShardEpoch(0))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].proof.cancelled_index, cancelled);
    assert_eq!(pending[0].binding_index, bound);
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_source_revert_serializes_with_ack_and_rediscovery() {
    use crate::services::oplog::DurableStreamOplogRecord;
    use golem_common::model::regions::OplogRegion;
    use golem_common::model::{ShardEpoch, ShardId};

    let (mut fixture, bound) = Fixture::source().await;
    fixture.drop_source(bound).await.unwrap();
    let pending = fixture
        .actor
        .reconcile_dropped_rpcs(ShardEpoch(0))
        .await
        .unwrap()
        .remove(0);
    let terminal = fixture.oplog.current_oplog_index().await;
    let guard = fixture
        .deps
        .worker_service()
        .cancellation_recovery_index()
        .lock(
            &pending.proof.binding.source.owner,
            pending.proof.binding.source.fingerprint,
            ShardId::new(0),
            ShardEpoch(0),
        )
        .await;
    let mut ack = Box::pin(
        fixture
            .actor
            .acknowledge_dropped_rpc(pending.clone(), DroppedRpcCancelDisposition::Requested),
    );
    assert!(futures::poll!(ack.as_mut()).is_pending());
    drop(ack);
    drop(guard);
    let batch = |start, end| {
        vec![DurableStreamOplogRecord::InlineEntry(OplogEntry::revert(
            OplogRegion { start, end },
            golem_common::model::component::ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))]
    };
    assert!(
        fixture
            .actor
            .revert(terminal, batch(bound, terminal), false)
            .await
            .is_err(),
        "the acknowledgement won before the preflight's cut could commit"
    );
    let acknowledged = fixture.oplog.current_oplog_index().await;
    assert_eq!(acknowledged, terminal.next());
    let index = fixture.deps.worker_service().cancellation_recovery_index();
    assert!(
        index
            .members(ShardId::new(0), ShardEpoch(0))
            .await
            .unwrap()
            .is_empty()
    );

    fixture
        .actor
        .revert(acknowledged, batch(acknowledged, acknowledged), true)
        .await
        .unwrap();
    assert_eq!(
        index.members(ShardId::new(0), ShardEpoch(0)).await.unwrap(),
        vec![(
            pending.proof.binding.source.owner.clone(),
            pending.proof.binding.source.fingerprint
        )],
        "removing only the ack restores durable rediscovery"
    );
    fixture.restart().await;
    let restored = fixture
        .actor
        .reconcile_dropped_rpcs(ShardEpoch(0))
        .await
        .unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        restored[0].proof.cancelled_index,
        pending.proof.cancelled_index
    );
    let before_cut = fixture.oplog.current_oplog_index().await;
    fixture
        .actor
        .revert(before_cut, batch(bound, before_cut), false)
        .await
        .unwrap();
    assert!(
        fixture
            .actor
            .acknowledge_dropped_rpc(pending, DroppedRpcCancelDisposition::Requested)
            .await
            .is_err(),
        "an in-flight reply cannot restore a removed source obligation"
    );
    fixture.restart().await;
    assert!(
        fixture
            .actor
            .reconcile_dropped_rpcs(ShardEpoch(0))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        index
            .members(ShardId::new(0), ShardEpoch(0))
            .await
            .unwrap()
            .is_empty()
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_source_revert_waits_for_and_fences_in_flight_relays() {
    use crate::services::oplog::DurableStreamOplogRecord;
    use golem_common::model::ShardEpoch;
    use golem_common::model::regions::OplogRegion;

    let (fixture, bound) = Fixture::source().await;
    fixture.drop_source(bound).await.unwrap();
    let pending = fixture
        .actor
        .reconcile_dropped_rpcs(ShardEpoch(0))
        .await
        .unwrap()
        .remove(0);
    let terminal = fixture.oplog.current_oplog_index().await;
    let lease = pending.relay.lease().await.unwrap();
    let mut revert = Box::pin(fixture.actor.revert(
        terminal,
        vec![DurableStreamOplogRecord::InlineEntry(OplogEntry::revert(
            OplogRegion {
                start: bound,
                end: terminal,
            },
            golem_common::model::component::ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ))],
        false,
    ));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), revert.as_mut())
            .await
            .is_err(),
        "the revert waits for the relay in flight"
    );
    drop(lease);
    revert.await.unwrap();
    assert!(
        pending.relay.lease().await.is_err(),
        "a relay read before the revert cannot start after it"
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_drop_commit_survives_losing_its_receipt_and_is_discoverable() {
    let (fixture, bound) = Fixture::source().await;
    let before = fixture.oplog.current_oplog_index().await;
    let mut receipt = Box::pin(fixture.drop_source(bound));
    assert!(futures::poll!(receipt.as_mut()).is_pending());
    drop(receipt);
    let published = fixture.actor.repaired_status().await.unwrap();
    let cancelled = OplogIndex::from_u64(before.as_u64() + 1);
    assert_eq!(
        published.awaited_rpc.pending_cancellations.get(&cancelled),
        Some(&bound)
    );
    let source = &fixture.binding.source;
    assert_eq!(
        fixture.cold_state(&source.owner).await,
        published.awaited_rpc
    );
    assert!(matches!(
        fixture.deps.oplog_service().read_exact(TEST_READ,
            &source.owner, AgentMode::Durable, cancelled, 1,
        ).await.unwrap().get(&cancelled),
        Some(OplogEntry::Cancelled { start_index, awaited_rpc_binding: Some(binding), .. })
            if *start_index == source.start_index && *binding == bound
    ));
    assert_eq!(
        fixture
            .deps
            .worker_service()
            .cancellation_recovery_index()
            .members(
                golem_common::model::ShardId::new(0),
                golem_common::model::ShardEpoch(0)
            )
            .await
            .unwrap(),
        vec![(source.owner.clone(), source.fingerprint)],
    );
    assert!(
        fixture.drop_source(bound).await.is_err(),
        "a repeated operation cannot append a second terminal"
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, cancelled);
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_acknowledgement_is_exact_durable_and_cancellation_safe() {
    use golem_common::model::{ShardEpoch, ShardId};

    for disposition in [
        DroppedRpcCancelDisposition::Fenced,
        DroppedRpcCancelDisposition::Withdrawn,
        DroppedRpcCancelDisposition::Requested,
        DroppedRpcCancelDisposition::Finished,
        DroppedRpcCancelDisposition::ObserverDetached,
        DroppedRpcCancelDisposition::TargetGone,
    ] {
        let (mut fixture, bound) = Fixture::source().await;
        fixture.drop_source(bound).await.unwrap();
        fixture.restart().await;
        let pending = fixture
            .actor
            .reconcile_dropped_rpcs(ShardEpoch(0))
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        let pending = pending.into_iter().next().unwrap();
        let before = fixture.oplog.current_oplog_index().await;
        for field in ["binding", "terminal", "epoch", "target"] {
            let mut wrong = pending.clone();
            match field {
                "binding" => wrong.binding_index = wrong.binding_index.next(),
                "terminal" => wrong.proof.cancelled_index = wrong.proof.cancelled_index.next(),
                "epoch" => wrong.proof.source_epoch = ShardEpoch(1),
                "target" => {
                    wrong.proof.binding.target_fingerprint = AgentFingerprint(uuid::Uuid::new_v4())
                }
                _ => unreachable!(),
            }
            assert!(
                fixture
                    .actor
                    .acknowledge_dropped_rpc(wrong, disposition)
                    .await
                    .is_err()
            );
            assert_eq!(fixture.oplog.current_oplog_index().await, before);
        }
        let index = fixture.deps.worker_service().cancellation_recovery_index();
        let guard = index
            .lock(
                &pending.proof.binding.source.owner,
                pending.proof.binding.source.fingerprint,
                ShardId::new(0),
                ShardEpoch(0),
            )
            .await;
        let mut acknowledgement = Box::pin(
            fixture
                .actor
                .acknowledge_dropped_rpc(pending.clone(), disposition),
        );
        assert!(futures::poll!(acknowledgement.as_mut()).is_pending());
        drop(acknowledgement);
        drop(guard);
        let status = fixture.actor.repaired_status().await.unwrap();
        let start_index = pending.proof.binding.source.start_index;
        assert_eq!(
            status.awaited_rpc,
            AwaitedRpcState {
                acknowledgements: im::OrdMap::unit(
                    start_index,
                    golem_common::model::oplog::AwaitedRpcAcknowledgement {
                        cancelled_index: pending.proof.cancelled_index,
                        binding_index: bound,
                        disposition,
                    },
                ),
                ..AwaitedRpcState::default()
            },
            "an acknowledged call leaves only its acknowledgement in the status"
        );
        assert_eq!(
            fixture
                .cold_state(&pending.proof.binding.source.owner)
                .await,
            status.awaited_rpc
        );
        let committed = fixture.oplog.current_oplog_index().await;
        assert_eq!(committed, before.next());
        assert!(
            fixture
                .deps
                .worker_service()
                .cancellation_recovery_index()
                .members(ShardId::new(0), ShardEpoch(0))
                .await
                .unwrap()
                .is_empty()
        );
        fixture.restart().await;
        fixture
            .actor
            .acknowledge_dropped_rpc(pending.clone(), disposition)
            .await
            .unwrap();
        assert_eq!(fixture.oplog.current_oplog_index().await, committed);
        assert!(
            fixture
                .actor
                .reconcile_dropped_rpcs(ShardEpoch(0))
                .await
                .unwrap()
                .is_empty()
        );
        let conflict = if disposition == DroppedRpcCancelDisposition::Requested {
            DroppedRpcCancelDisposition::Finished
        } else {
            DroppedRpcCancelDisposition::Requested
        };
        assert!(
            fixture
                .actor
                .acknowledge_dropped_rpc(pending, conflict)
                .await
                .is_err()
        );
        assert_eq!(fixture.oplog.current_oplog_index().await, committed);
        fixture.close().await;
    }
}

#[test]
#[timeout("60s")]
async fn a_reassigned_sources_old_actor_cannot_acknowledge_or_remove_recovery() {
    use golem_common::model::{ShardEpoch, ShardId};

    let (fixture, bound) = Fixture::source().await;
    fixture.drop_source(bound).await.unwrap();
    let pending = fixture
        .actor
        .reconcile_dropped_rpcs(ShardEpoch(0))
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let committed = fixture.oplog.current_oplog_index().await;
    let index = fixture.deps.worker_service().cancellation_recovery_index();
    index.claim(ShardId::new(0), ShardEpoch(1)).await.unwrap();
    crate::services::HasShardService::shard_service(&fixture.deps)
        .install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(1))]));
    assert!(matches!(
        fixture
            .actor
            .acknowledge_dropped_rpc(pending, DroppedRpcCancelDisposition::Requested,)
            .await,
        Err(WorkerExecutorError::ShardingNotReady)
    ));
    assert!(matches!(
        fixture.actor.reconcile_dropped_rpcs(ShardEpoch(1)).await,
        Err(WorkerExecutorError::ShardingNotReady)
    ));
    assert_eq!(fixture.oplog.current_oplog_index().await, committed);
    assert_eq!(
        index.members(ShardId::new(0), ShardEpoch(1)).await.unwrap(),
        vec![(
            fixture.binding.source.owner.clone(),
            fixture.binding.source.fingerprint
        )]
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_drop_refuses_a_lost_binding_or_recovery_epoch() {
    for newer_epoch in [false, true] {
        let (fixture, bound) = Fixture::source().await;
        let before = fixture.oplog.current_oplog_index().await;
        let expected = if newer_epoch {
            fixture
                .deps
                .worker_service()
                .cancellation_recovery_index()
                .claim(
                    golem_common::model::ShardId::new(0),
                    golem_common::model::ShardEpoch(1),
                )
                .await
                .unwrap();
            bound
        } else {
            OplogIndex::from_u64(bound.as_u64() + 1)
        };
        assert!(fixture.drop_source(expected).await.is_err());
        assert_eq!(fixture.oplog.current_oplog_index().await, before);
        assert!(
            fixture
                .actor
                .repaired_status()
                .await
                .unwrap()
                .awaited_rpc
                .pending_cancellations
                .is_empty()
        );
        fixture.close().await;
    }
}

#[test]
#[timeout("60s")]
async fn reverting_a_recorded_end_restores_the_binding_of_its_call() {
    use crate::services::oplog::DurableStreamOplogRecord;
    use golem_common::model::regions::OplogRegion;

    let (fixture, bound) = Fixture::source().await;
    let start_index = fixture.binding.source.start_index;
    let bindings = fixture.actor.status().await.awaited_rpc.bindings.clone();
    assert_eq!(bindings[&start_index].index, bound);
    let end = fixture.end_call().await;
    assert!(fixture.actor.status().await.awaited_rpc.bindings.is_empty());

    fixture
        .actor
        .revert(
            end,
            vec![DurableStreamOplogRecord::InlineEntry(OplogEntry::revert(
                OplogRegion { start: end, end },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ))],
            false,
        )
        .await
        .unwrap();

    let reverted = fixture.oplog.current_oplog_index().await;
    assert_eq!(
        fixture
            .actor
            .repaired_status()
            .await
            .unwrap()
            .awaited_rpc
            .bindings,
        bindings
    );
    assert_eq!(
        fixture
            .actor
            .bind_awaited_rpc(fixture.binding.clone(), fixture.request.clone())
            .await
            .unwrap(),
        bound,
        "a repair of the reopened call reuses its committed binding"
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, reverted);
    fixture.drop_source(bound).await.unwrap();
    let pending = fixture
        .actor
        .reconcile_dropped_rpcs(golem_common::model::ShardEpoch(0))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].proof.binding, fixture.binding);
    fixture.close().await;
}

/// Far larger than everything the status may keep about one call.
const LARGE_VALUE_BYTES: usize = 64 * 1024;
const MAX_STATUS_BYTES_PER_CALL: usize = 256;

fn large_value() -> SchemaValue {
    SchemaValue::Tuple {
        elements: vec![SchemaValue::String("x".repeat(LARGE_VALUE_BYTES))],
    }
}

fn serialized_len(state: &AwaitedRpcState) -> usize {
    golem_common::serialization::serialize(state).unwrap().len()
}

#[test]
#[timeout("60s")]
async fn finished_source_calls_leave_nothing_in_the_status() {
    let (mut fixture, _) = Fixture::source().await;
    fixture.end_call().await;
    for _ in 0..8 {
        fixture.bind_call(large_value()).await;
        let mut open = fixture.actor.status().await.awaited_rpc.clone();
        assert_eq!(open.bindings.len(), 1);
        assert_eq!(
            open.binding(fixture.binding.source.start_index),
            Some(fixture.binding.as_ref())
        );
        open.binding_records.clear();
        assert!(
            serialized_len(&open) < MAX_STATUS_BYTES_PER_CALL,
            "an open call keeps its input only in its binding record"
        );
        fixture.end_call().await;
        assert_eq!(
            fixture.actor.status().await.awaited_rpc,
            AwaitedRpcState::default()
        );
    }
    assert_eq!(
        fixture.cold_state(&fixture.binding.source.owner).await,
        AwaitedRpcState::default()
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn target_reservations_keep_no_input_or_output_in_the_status() {
    const CALLS: usize = 8;

    let mut fixture = Fixture::new().await;
    let output = AgentInvocationOutput {
        result: AgentInvocationResult::AgentMethod {
            output: large_value(),
        },
        consumed_fuel: None,
        invocation_status: None,
        component_revision: None,
        agent_id: None,
        idempotency_key: None,
        oplog_index: None,
        agent_fingerprint: None,
        background_failure: None,
    };
    for _ in 0..CALLS {
        fixture.next_invocation(large_value());
        let reserved = fixture.reserve().await.unwrap();
        let admission = fixture.admit(reserved).await.unwrap();
        fixture
            .actor
            .observe_invocation(admission, output.clone())
            .await
            .unwrap();
    }
    let state = fixture.actor.status().await.awaited_rpc.clone();
    assert_eq!(state.reservations.len(), CALLS);
    assert!(
        state
            .reservations
            .values()
            .all(|reservation| reservation.observation.is_some())
    );
    assert!(serialized_len(&state) < CALLS * MAX_STATUS_BYTES_PER_CALL);
    assert_eq!(fixture.cold_state(&fixture.binding.target).await, state);
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_drop_does_not_replace_a_recorded_end() {
    let (fixture, bound) = Fixture::source().await;
    let end = fixture.end_call().await;
    assert!(fixture.drop_source(bound).await.is_err());
    assert_eq!(fixture.oplog.current_oplog_index().await, end);
    assert!(
        fixture
            .actor
            .repaired_status()
            .await
            .unwrap()
            .awaited_rpc
            .pending_cancellations
            .is_empty()
    );
    assert!(
        fixture
            .deps
            .worker_service()
            .cancellation_recovery_index()
            .members(
                golem_common::model::ShardId::new(0),
                golem_common::model::ShardEpoch(0)
            )
            .await
            .unwrap()
            .is_empty()
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_cancellation_before_reservation_survives_reconstruction() {
    let mut fixture = Fixture::new().await;
    let before = fixture.oplog.current_oplog_index().await;
    let (disposition, withdrawn) = fixture
        .actor
        .cancel_awaited_rpc(
            VerifiedDroppedRpc {
                binding: fixture.binding.clone(),
            },
            fixture.lifecycle.clone().lock_owned().await,
        )
        .await
        .unwrap();
    assert_eq!(disposition, DroppedRpcCancelDisposition::Fenced);
    assert!(withdrawn.is_empty());
    let fenced = fixture.oplog.current_oplog_index().await;
    assert_eq!(fenced, before.next());
    for restart in [false, true] {
        if restart {
            fixture.restart().await;
        }
        let reserved = fixture.reserve().await.unwrap();
        assert_eq!(
            reserved, fenced,
            "delayed reserve retains the original fence"
        );
        assert_eq!(
            fixture.cancel(reserved).await,
            DroppedRpcCancelDisposition::Fenced
        );
        assert!(fixture.admit(reserved).await.is_err());
        assert!(
            fixture
                .actor
                .begin_invocation_admission(&fixture.invocation, None)
                .await
                .is_err()
        );
        let status = fixture.actor.repaired_status().await.unwrap();
        assert!(status.pending_invocations.is_empty());
        assert!(status.running.is_empty());
        assert!(status.cancel_requests.is_empty());
        assert_eq!(fixture.oplog.current_oplog_index().await, fenced);
    }
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_cancellation_cannot_adopt_a_generic_admission() {
    let fixture = Fixture::new().await;
    let admission = fixture
        .actor
        .begin_invocation_admission(&fixture.invocation, None)
        .await
        .unwrap();
    for pending in [false, true] {
        if pending {
            assert!(matches!(
                fixture.append(admission.clone()).await,
                Ok(InvocationAppendOutcome::Appended(_))
            ));
        }
        let before = fixture.oplog.current_oplog_index().await;
        assert!(
            fixture
                .actor
                .cancel_awaited_rpc(
                    VerifiedDroppedRpc {
                        binding: fixture.binding.clone()
                    },
                    fixture.lifecycle.clone().lock_owned().await,
                )
                .await
                .is_err()
        );
        assert!(fixture.reserve().await.is_err());
        assert_eq!(fixture.oplog.current_oplog_index().await, before);
        assert!(
            fixture
                .actor
                .status()
                .await
                .awaited_rpc
                .reservations
                .is_empty()
        );
    }
    drop(admission);
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_reservation_waits_for_every_generic_admission_owner() {
    let fixture = Fixture::new().await;
    let first = fixture
        .actor
        .begin_invocation_admission(&fixture.invocation, None)
        .await
        .unwrap();
    let detached = first.clone();
    let second = fixture
        .actor
        .begin_invocation_admission(&fixture.invocation, None)
        .await
        .unwrap();
    let before = fixture.oplog.current_oplog_index().await;
    drop(first);
    assert!(fixture.reserve().await.is_err());
    drop(second);
    assert!(
        fixture.reserve().await.is_err(),
        "a detached owner can still admit work"
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, before);
    drop(detached);
    let reserved = fixture.reserve().await.unwrap();
    assert_eq!(
        fixture.reserve().await.unwrap(),
        reserved,
        "retry must not append another reservation"
    );
    assert!(
        fixture
            .actor
            .begin_invocation_admission(&fixture.invocation, None)
            .await
            .is_err()
    );
    assert!(fixture.admit(reserved).await.is_ok());
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_observer_retries_keep_the_first_durable_outcome() {
    let mut fixture = Fixture::new().await;
    let reserved = fixture.reserve().await.unwrap();
    let admission = fixture.admit(reserved).await.unwrap();
    let output = AgentInvocationOutput {
        result: AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(47),
        },
        consumed_fuel: None,
        invocation_status: None,
        component_revision: None,
        agent_id: None,
        idempotency_key: None,
        oplog_index: None,
        agent_fingerprint: None,
        background_failure: None,
    };
    let observed = fixture
        .actor
        .observe_invocation(admission, output.clone())
        .await
        .unwrap();
    assert_eq!(
        observed,
        InvocationObservation::Observed(Box::new(output.clone()))
    );
    let retained = fixture.oplog.current_oplog_index().await;
    assert_eq!(
        fixture.cancel(reserved).await,
        DroppedRpcCancelDisposition::ObserverDetached
    );
    let detached = fixture.oplog.current_oplog_index().await;
    assert!(detached > retained);
    fixture.restart().await;
    let mut conflicting = output.clone();
    conflicting.result = AgentInvocationResult::AgentMethod {
        output: SchemaValue::U32(91),
    };
    let retry = fixture.admit(reserved).await.unwrap();
    assert_eq!(
        fixture
            .actor
            .observe_invocation(retry, conflicting)
            .await
            .unwrap(),
        InvocationObservation::Observed(Box::new(output.clone()))
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, detached);
    let status = fixture.actor.repaired_status().await.unwrap();
    assert_eq!(
        status.awaited_rpc.reservations[&fixture.binding.invocation_id()].observation,
        Some(retained)
    );
    assert!(
        status.pending_invocations.is_empty(),
        "an observer must not become an invocation"
    );
    let cold = calculate_last_known_status_for_existing_worker(
        &fixture.deps,
        &fixture.binding.target,
        AgentMode::Durable,
        None,
    )
    .await
    .unwrap();
    assert_eq!(cold.awaited_rpc, status.awaited_rpc);
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_fence_invalidates_previously_verified_admission() {
    let fixture = Fixture::new().await;
    let reserved = fixture.reserve().await.unwrap();
    let delayed = fixture.admit(reserved).await.unwrap();
    fixture
        .actor
        .validate_invocation_admission(delayed.clone())
        .await
        .unwrap();
    assert_eq!(
        fixture.cancel(reserved).await,
        DroppedRpcCancelDisposition::Fenced
    );
    let fenced = fixture.oplog.current_oplog_index().await;
    assert!(
        fixture
            .actor
            .validate_invocation_admission(delayed.clone())
            .await
            .is_err()
    );
    assert!(fixture.append(delayed).await.is_err());
    assert!(fixture.admit(reserved).await.is_err());
    assert_eq!(fixture.reserve().await.unwrap(), reserved);
    assert_eq!(
        fixture.cancel(reserved).await,
        DroppedRpcCancelDisposition::Fenced
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, fenced);
    let status = fixture.actor.repaired_status().await.unwrap();
    assert!(status.pending_invocations.is_empty());
    assert!(
        !status
            .invocation_results
            .might_contain(&fixture.binding.invocation_id())
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_admission_before_cancel_is_withdrawn_once() {
    let fixture = Fixture::new().await;
    let reserved = fixture.reserve().await.unwrap();
    let admission = fixture.admit(reserved).await.unwrap();
    assert!(matches!(
        fixture.append(admission).await,
        Ok(InvocationAppendOutcome::Appended(_))
    ));
    assert_eq!(
        fixture.cancel(reserved).await,
        DroppedRpcCancelDisposition::Withdrawn
    );
    let withdrawn = fixture.oplog.current_oplog_index().await;
    assert_eq!(
        fixture.cancel(reserved).await,
        DroppedRpcCancelDisposition::Withdrawn
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, withdrawn);
    assert!(fixture.admit(reserved).await.is_err());
    assert!(
        fixture
            .actor
            .repaired_status()
            .await
            .unwrap()
            .pending_invocations
            .is_empty()
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_ephemeral_withdrawal_includes_the_unstarted_constructor() {
    use crate::worker::invocation_loop::{EphemeralStart, ephemeral_start_decision};

    for started in [false, true] {
        let mut fixture = Fixture::with_mode(AgentMode::Ephemeral).await;
        let constructor = InvocationId::constructor(fixture.binding.target_fingerprint);
        let invocation = AgentInvocation::AgentInitialization {
            idempotency_key: constructor,
            input: SchemaValue::Tuple { elements: vec![] },
            invocation_context: InvocationContextStack::fresh_rounded(),
            caller: golem_common::model::caller::Caller::anonymous(),
            ancestors: Default::default(),
            parent_invocation: None,
        };
        let (operation, payload) = fixture
            .oplog
            .upload_request(invocation.into_parts().1)
            .await
            .unwrap();
        let context = InvocationContextStack::fresh_rounded();
        fixture
            .oplog
            .add(OplogEntry::pending_agent_invocation(
                None,
                constructor,
                Box::new(operation),
                payload,
                context.trace_id.clone(),
                context.trace_states.clone(),
                context.to_oplog_data(),
                Box::default(),
                true,
                None,
            ))
            .await
            .unwrap();
        let reserved = fixture.reserve().await.unwrap();
        let admission = fixture.admit(reserved).await.unwrap();
        assert!(matches!(
            fixture.append(admission).await,
            Ok(InvocationAppendOutcome::Appended(_))
        ));
        if started {
            fixture.oplog.add(OplogEntry::restart()).await.unwrap();
            fixture
                .actor
                .commit_and_update_state(CommitLevel::Always)
                .await
                .unwrap();
        }
        let (disposition, withdrawn) = fixture
            .actor
            .cancel_awaited_rpc(
                VerifiedDroppedRpc {
                    binding: fixture.binding.clone(),
                },
                fixture.lifecycle.clone().lock_owned().await,
            )
            .await
            .unwrap();
        let expected = if started {
            DroppedRpcCancelDisposition::Requested
        } else {
            DroppedRpcCancelDisposition::Withdrawn
        };
        assert_eq!(disposition, expected);
        let status = fixture.actor.repaired_status().await.unwrap();
        if started {
            assert!(withdrawn.is_empty());
            assert_eq!(status.pending_invocations.len(), 2);
            assert!(
                status
                    .cancel_requests
                    .contains_key(&fixture.binding.invocation_id().into())
            );
        } else {
            assert_eq!(
                withdrawn,
                vec![constructor, fixture.binding.invocation_id()]
            );
            assert!(status.pending_invocations.is_empty());
            assert_eq!(
                ephemeral_start_decision(&status, &constructor, Timestamp::now_utc()),
                EphemeralStart::Withdrawn
            );
        }
        let committed = fixture.oplog.current_oplog_index().await;
        fixture.restart().await;
        assert_eq!(fixture.cancel(reserved).await, expected);
        assert_eq!(fixture.oplog.current_oplog_index().await, committed);
        if !started {
            let status = fixture.actor.repaired_status().await.unwrap();
            assert!(status.pending_invocations.is_empty());
            assert_eq!(
                ephemeral_start_decision(&status, &constructor, Timestamp::now_utc()),
                EphemeralStart::Withdrawn
            );
        }
        fixture.close().await;
    }
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_admission_is_not_reusable_across_actor_reconstruction() {
    let mut fixture = Fixture::new().await;
    let reserved = fixture.reserve().await.unwrap();
    let old = fixture.admit(reserved).await.unwrap();
    fixture.restart().await;
    let current = fixture.admit(reserved).await.unwrap();
    assert!(fixture.append(old.clone()).await.is_err());
    drop(old);
    assert!(matches!(
        fixture.append(current).await,
        Ok(InvocationAppendOutcome::Appended(_))
    ));
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_observation_defers_to_a_concurrently_admitted_invocation() {
    let fixture = Fixture::new().await;
    let reserved = fixture.reserve().await.unwrap();
    let observer = fixture.admit(reserved).await.unwrap();
    let owner = fixture.admit(reserved).await.unwrap();
    assert!(matches!(
        fixture.append(owner).await,
        Ok(InvocationAppendOutcome::Appended(_))
    ));
    let before = fixture.oplog.current_oplog_index().await;
    let output = AgentInvocationOutput {
        result: AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(999),
        },
        consumed_fuel: None,
        invocation_status: None,
        component_revision: None,
        agent_id: None,
        idempotency_key: None,
        oplog_index: None,
        agent_fingerprint: None,
        background_failure: None,
    };
    assert_eq!(
        fixture
            .actor
            .observe_invocation(observer, output)
            .await
            .unwrap(),
        InvocationObservation::UseOwnInvocation
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, before);
    assert!(
        fixture
            .actor
            .repaired_status()
            .await
            .unwrap()
            .awaited_rpc
            .reservations[&fixture.binding.invocation_id()]
            .observation
            .is_none()
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_observation_defers_to_an_evicted_invocation_result() {
    let fixture = Fixture::new().await;
    let reserved = fixture.reserve().await.unwrap();
    let observer = fixture.admit(reserved).await.unwrap();
    let owner = fixture.admit(reserved).await.unwrap();
    assert!(matches!(
        fixture.append(owner).await,
        Ok(InvocationAppendOutcome::Appended(_))
    ));
    let id = fixture.binding.invocation_id();
    fixture.finish(id, 47, false).await;
    for value in [19, 83, 5] {
        fixture
            .finish(InvocationId(uuid::Uuid::new_v4()), value, false)
            .await;
    }
    let status = fixture.actor.repaired_status().await.unwrap();
    assert!(!status.invocation_results.contains_key(&id));
    assert!(status.invocation_results.might_contain(&id));
    let before = fixture.oplog.current_oplog_index().await;
    let output = AgentInvocationOutput {
        result: AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(999),
        },
        consumed_fuel: None,
        invocation_status: None,
        component_revision: None,
        agent_id: None,
        idempotency_key: None,
        oplog_index: None,
        agent_fingerprint: None,
        background_failure: None,
    };
    assert_eq!(
        fixture
            .actor
            .observe_invocation(observer, output)
            .await
            .unwrap(),
        InvocationObservation::UseOwnInvocation
    );
    assert_eq!(fixture.oplog.current_oplog_index().await, before);
    assert!(
        fixture
            .actor
            .repaired_status()
            .await
            .unwrap()
            .awaited_rpc
            .reservations[&id]
            .observation
            .is_none()
    );
    fixture.close().await;
}

#[test]
#[timeout("60s")]
async fn awaited_rpc_cancellation_distinguishes_running_settling_and_final_work() {
    for (terminal, expected) in [
        (None, DroppedRpcCancelDisposition::Requested),
        (Some(true), DroppedRpcCancelDisposition::Requested),
        (Some(false), DroppedRpcCancelDisposition::Finished),
    ] {
        let mut fixture = Fixture::new().await;
        let reserved = fixture.reserve().await.unwrap();
        let admission = fixture.admit(reserved).await.unwrap();
        assert!(matches!(
            fixture.append(admission).await,
            Ok(InvocationAppendOutcome::Appended(_))
        ));
        let id = fixture.binding.invocation_id();
        if let Some(awaits_settlement) = terminal {
            fixture.finish(id, 47, awaits_settlement).await;
            for value in [19, 83, 5] {
                fixture
                    .finish(InvocationId(uuid::Uuid::new_v4()), value, false)
                    .await;
            }
            assert!(
                !fixture
                    .actor
                    .repaired_status()
                    .await
                    .unwrap()
                    .invocation_results
                    .contains_key(&id)
            );
        } else {
            fixture.start(id).await;
        }
        assert_eq!(fixture.cancel(reserved).await, expected);
        let committed = fixture.oplog.current_oplog_index().await;
        let status = fixture.actor.repaired_status().await.unwrap();
        assert_eq!(
            status.cancel_requests.contains_key(&id.into()),
            expected == DroppedRpcCancelDisposition::Requested
        );
        fixture.restart().await;
        assert_eq!(fixture.cancel(reserved).await, expected);
        assert_eq!(fixture.oplog.current_oplog_index().await, committed);
        fixture.close().await;
    }
}

#[test]
#[timeout("60s")]
async fn a_dispatch_whose_reservation_was_reverted_is_retryable_and_can_reserve_again() {
    use crate::services::oplog::DurableStreamOplogRecord;
    use crate::services::rpc::RpcError;
    use golem_common::model::regions::OplogRegion;

    let fixture =
        Fixture::with_epoch(AgentMode::Durable, Some(golem_common::model::ShardEpoch(0))).await;
    let reserved = fixture.reserve().await.unwrap();
    fixture
        .actor
        .revert(
            reserved,
            vec![DurableStreamOplogRecord::InlineEntry(OplogEntry::revert(
                OplogRegion {
                    start: reserved,
                    end: reserved,
                },
                ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ))],
            false,
        )
        .await
        .unwrap();
    let Err(error) = fixture
        .actor
        .begin_invocation_admission(
            &fixture.invocation,
            Some(VerifiedAwaitedRpc {
                binding: fixture.binding.clone(),
            }),
        )
        .await
    else {
        panic!("a dispatch without a reservation must not be admitted");
    };
    assert!(
        matches!(RpcError::from(error), RpcError::ReservationLost { .. }),
        "the source must learn that the target accepted nothing, so it can send the call again"
    );
    let reserved_again = fixture.reserve().await.unwrap();
    assert!(reserved_again > reserved);
    assert!(fixture.admit(reserved_again).await.is_ok());
    fixture.close().await;
}
