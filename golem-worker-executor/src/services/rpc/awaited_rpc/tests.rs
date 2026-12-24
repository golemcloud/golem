use super::*;
use crate::services::oplog::tests::{
    ReadCountingIndexedStorage, create_test_entry, default_execution_status,
    default_last_known_status, make_agent_metadata,
};
use crate::services::oplog::{CommitLevel, Oplog, OplogService, PrimaryOplogService};
use crate::services::shard::{ShardService, ShardServiceDefault};
use crate::services::shard_manager::{RenewalDelay, ShardManagerService};
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{
    AwaitedRpcSource, DurableFunctionType, HostRequestGolemRpcInvoke, OplogPayload,
};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, IdempotencyKey, InvocationRequestKey, OwnedAgentId,
    RetryConfig, ShardAssignment, ShardEpoch, Timestamp,
};
use golem_common::schema::SchemaValue;
use golem_service_base::clients::shard_manager::{ExecutorEndpoint, ShardManagerError};
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use test_r::{test, timeout};

struct Epochs(Mutex<VecDeque<Option<ShardEpoch>>>);

#[async_trait::async_trait]
impl ShardManagerService for Epochs {
    async fn get_live_shard_epoch(
        &self,
        _: ShardId,
    ) -> Result<Option<ShardEpoch>, ShardManagerError> {
        Ok(self.0.lock().unwrap().pop_front().expect("epoch read"))
    }

    async fn register(
        &self,
        _: ExecutorEndpoint,
        _: Option<String>,
    ) -> Result<ShardAssignment, ShardManagerError> {
        unreachable!()
    }

    async fn renew_shard_lease(&self) -> RenewalDelay {
        unreachable!()
    }

    async fn deregister(&self) {}
}

struct Services {
    oplog: Arc<dyn OplogService>,
    shard: Arc<dyn ShardService>,
    epochs: Arc<Epochs>,
}

impl HasOplogService for Services {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.oplog.clone()
    }
}

impl HasShardService for Services {
    fn shard_service(&self) -> Arc<dyn ShardService> {
        self.shard.clone()
    }
}

impl HasShardManagerService for Services {
    fn shard_manager_service(&self) -> Arc<dyn ShardManagerService> {
        self.epochs.clone()
    }
}

struct ProofFixture {
    services: Services,
    oplog: Arc<dyn Oplog>,
    indexed: Arc<ReadCountingIndexedStorage>,
    binding: Box<AwaitedRpcBinding>,
    proof: AwaitedRpcProof,
    origin: Option<StreamInvocationId>,
}

async fn proof_fixture(streaming: bool) -> ProofFixture {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            10000,
            10000,
            1024,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let shard = Arc::new(ShardServiceDefault::new());
    shard.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(0))]));
    let epochs = Arc::new(Epochs(Mutex::new(VecDeque::new())));
    let services = Services {
        oplog: primary.clone(),
        shard,
        epochs: epochs.clone(),
    };
    let environment = EnvironmentId::new();
    let owner = OwnedAgentId::new(environment, &AgentId::from_parts(72, 3));
    let account = golem_common::model::account::AccountId::new();
    let metadata = make_agent_metadata(owner.agent_id, account, environment);
    let fingerprint = metadata.fingerprint;
    let origin = streaming.then(|| StreamInvocationId {
        callee_environment_id: environment,
        callee: owner.agent_id,
        callee_fingerprint: fingerprint,
        idempotency_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
    });
    let oplog = primary
        .create_fresh(
            &mut primary.lock_lifecycle(&owner.agent_id).await,
            &owner,
            AgentMode::Durable,
            create_test_entry(
                owner.agent_id,
                AgentMode::Durable,
                ComponentRevision::INITIAL,
                environment,
                account,
                fingerprint.0,
            ),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let target = OwnedAgentId::new(environment, &AgentId::from_parts(71, 9));
    let target_fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let key = InvocationRequestKey::Internal(IdempotencyKey::fresh());
    let input = SchemaValue::Tuple {
        elements: vec![SchemaValue::U32(17)],
    };
    let request = HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
        remote_agent_id: target.agent_id,
        request_key: key.clone(),
        method_name: "read".into(),
        input: input.clone(),
        logical_streaming_origin: origin.clone(),
        remote_agent_type: None,
        remote_agent_parameters: None,
        scope_card: None,
        ancestors: Default::default(),
    });
    let start_index = oplog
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
        })
        .await
        .unwrap();
    let invocation = AgentInvocation::AgentMethod {
        idempotency_key: key
            .finalize(target.agent_id, target_fingerprint, "read")
            .id(),
        method_name: "read".into(),
        input: input.try_into().unwrap(),
        allow_streams: streaming,
        invocation_context: InvocationContextStack::fresh_rounded(),
        caller: Caller::anonymous(),
        scope_card: None,
        ancestors: Default::default(),
    };
    let binding = Box::new(AwaitedRpcBinding {
        source: AwaitedRpcSource {
            owner,
            fingerprint,
            start_index,
        },
        target,
        target_fingerprint,
        request_key: key,
        method_name: "read".into(),
        payload: invocation.into_parts().1.into_stored().1,
        source_request_digest: AwaitedRpcBinding::request_digest(&request).unwrap(),
        logical_streaming_origin: origin.clone(),
    });
    let binding_index = oplog
        .add(OplogEntry::awaited_rpc(OplogPayload::Inline(Box::new(
            AwaitedRpcRecord::Bound {
                binding: binding.clone(),
            },
        ))))
        .await
        .unwrap();
    let proof = AwaitedRpcProof {
        source: binding.source.clone(),
        binding_index,
        source_epoch: ShardEpoch(0),
    };
    ProofFixture {
        services,
        oplog,
        indexed,
        binding,
        proof,
        origin,
    }
}

#[test]
#[timeout("60s")]
async fn dispatch_proof_requires_committed_binding_and_bracketed_live_epoch() {
    for streaming in [false, true] {
        let ProofFixture {
            services,
            oplog,
            binding,
            proof,
            origin,
            ..
        } = proof_fixture(streaming).await;
        let epochs = &services.epochs;
        let binding_index = proof.binding_index;
        epochs.0.lock().unwrap().extend([Some(ShardEpoch(0))]);
        assert!(
            validate_dispatch(&services, &proof, origin.as_ref())
                .await
                .is_err()
        );
        oplog.commit(CommitLevel::Always).await.unwrap();
        epochs
            .0
            .lock()
            .unwrap()
            .extend([Some(ShardEpoch(0)), Some(ShardEpoch(0))]);
        let verified = validate_dispatch(&services, &proof, origin.as_ref())
            .await
            .unwrap();
        assert_eq!(verified.binding, binding);

        let substituted_origin = StreamInvocationId {
            callee_environment_id: proof.source.owner.environment_id,
            callee: proof.source.owner.agent_id,
            callee_fingerprint: proof.source.fingerprint,
            idempotency_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
        };
        epochs
            .0
            .lock()
            .unwrap()
            .extend([Some(ShardEpoch(0)), Some(ShardEpoch(0))]);
        assert!(
            validate_dispatch(&services, &proof, Some(&substituted_origin))
                .await
                .is_err()
        );
        if streaming {
            epochs
                .0
                .lock()
                .unwrap()
                .extend([Some(ShardEpoch(0)), Some(ShardEpoch(0))]);
            assert!(validate_dispatch(&services, &proof, None).await.is_err());
        }

        for observations in [
            vec![None],
            vec![Some(ShardEpoch(1))],
            vec![Some(ShardEpoch(0)), None],
            vec![Some(ShardEpoch(0)), Some(ShardEpoch(1))],
        ] {
            epochs.0.lock().unwrap().extend(observations);
            assert!(
                matches!(
                    validate_dispatch(&services, &proof, origin.as_ref()).await,
                    Err(WorkerExecutorError::ShardingNotReady)
                ),
                "a moving source shard is retryable, unlike a proof mismatch"
            );
            assert!(epochs.0.lock().unwrap().is_empty());
        }
        let mut wrong_incarnation = proof.clone();
        wrong_incarnation.source.fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
        epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
        assert!(
            validate_dispatch(&services, &wrong_incarnation, origin.as_ref())
                .await
                .is_err()
        );
        oplog
            .add(OplogEntry::revert(
                golem_common::model::regions::OplogRegion {
                    start: binding_index,
                    end: binding_index,
                },
                golem_common::model::component::ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ))
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();
        epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
        assert!(
            validate_dispatch(&services, &proof, origin.as_ref())
                .await
                .is_err()
        );
        oplog.stop_and_wait().await.unwrap();
    }
}

#[test]
#[timeout("60s")]
async fn cancellation_revalidates_a_discovered_pointer_after_a_source_cut() {
    for change in 0..3 {
        let fixture = proof_fixture(false).await;
        let cancelled_index = fixture
            .oplog
            .add(OplogEntry::cancelled(
                fixture.proof.source.start_index,
                None,
                None,
                Some(fixture.proof.binding_index),
            ))
            .await
            .unwrap();
        fixture.oplog.commit(CommitLevel::Always).await.unwrap();
        fixture
            .services
            .epochs
            .0
            .lock()
            .unwrap()
            .push_back(Some(ShardEpoch(0)));
        let proof = DroppedRpcCancelProof {
            source: fixture.proof.source.clone(),
            cancelled_index,
            source_epoch: ShardEpoch(0),
        };
        // This storage gate holds the old terminal bytes after its first retained view has
        // captured its horizon and scanned reverts, but before the validator can follow its pointer.
        let (discovered, release) = fixture.indexed.pause_read_at(cancelled_index.as_u64());
        let validation = validate_cancellation(&fixture.services, &proof);
        tokio::pin!(validation);
        tokio::select! {
            _ = discovered => {},
            result = &mut validation => panic!("validation bypassed its terminal read: {}", result.is_ok()),
        }
        match change {
            0 => {}
            1 => {
                fixture
                    .oplog
                    .add(OplogEntry::revert(
                        golem_common::model::regions::OplogRegion {
                            start: cancelled_index,
                            end: cancelled_index,
                        },
                        golem_common::model::component::ComponentRevision::INITIAL,
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    ))
                    .await
                    .unwrap();
            }
            _ => {
                fixture
                    .oplog
                    .add(OplogEntry::Suspend {
                        timestamp: Timestamp::now_utc(),
                    })
                    .await
                    .unwrap();
            }
        }
        fixture.oplog.commit(CommitLevel::Always).await.unwrap();
        if change != 1 {
            fixture
                .services
                .epochs
                .0
                .lock()
                .unwrap()
                .push_back(Some(ShardEpoch(0)));
        }
        release.send(()).unwrap();
        let result = validation.await;
        if change == 1 {
            assert!(
                matches!(result, Err(WorkerExecutorError::InvalidRequest { .. })),
                "the first retained view's pointer cannot authorize a reverted intent"
            );
        } else {
            assert_eq!(
                result.unwrap().binding,
                fixture.binding,
                "an unchanged intent remains valid across an unrelated append"
            );
        }
        assert!(fixture.services.epochs.0.lock().unwrap().is_empty());
        fixture.oplog.stop_and_wait().await.unwrap();
    }
}

#[test]
#[timeout("60s")]
async fn cancellation_proof_requires_its_own_committed_terminal_intent() {
    for streaming in [false, true] {
        let ProofFixture {
            services,
            oplog,
            binding,
            proof,
            ..
        } = proof_fixture(streaming).await;
        let epochs = &services.epochs;
        oplog.commit(CommitLevel::Always).await.unwrap();

        let mut cancellation = DroppedRpcCancelProof {
            source: proof.source.clone(),
            cancelled_index: proof.binding_index,
            source_epoch: proof.source_epoch,
        };
        epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
        assert!(
            matches!(
                validate_cancellation(&services, &cancellation).await,
                Err(WorkerExecutorError::InvalidRequest { .. })
            ),
            "a committed dispatch binding does not authorize cancellation"
        );

        for (start_index, awaited_rpc_binding) in [
            (proof.source.start_index, None),
            (proof.source.start_index, Some(proof.source.start_index)),
            (proof.source.start_index.next(), Some(proof.binding_index)),
        ] {
            cancellation.cancelled_index = oplog
                .add(OplogEntry::Cancelled {
                    timestamp: Timestamp::now_utc(),
                    start_index,
                    partial: None,
                    span_finished: None,
                    awaited_rpc_binding,
                })
                .await
                .unwrap();
            oplog.commit(CommitLevel::Always).await.unwrap();
            epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
            assert!(matches!(
                validate_cancellation(&services, &cancellation).await,
                Err(WorkerExecutorError::InvalidRequest { .. })
            ));
        }

        cancellation.cancelled_index = oplog
            .add(OplogEntry::Cancelled {
                timestamp: Timestamp::now_utc(),
                start_index: proof.source.start_index,
                partial: None,
                span_finished: None,
                awaited_rpc_binding: Some(proof.binding_index),
            })
            .await
            .unwrap();
        epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
        assert!(
            matches!(
                validate_cancellation(&services, &cancellation).await,
                Err(WorkerExecutorError::InvalidRequest { .. })
            ),
            "an uncommitted intent cannot authorize cancellation"
        );
        oplog.commit(CommitLevel::Always).await.unwrap();
        epochs
            .0
            .lock()
            .unwrap()
            .extend([Some(ShardEpoch(0)), Some(ShardEpoch(0))]);
        assert_eq!(
            validate_cancellation(&services, &cancellation)
                .await
                .unwrap()
                .binding,
            binding
        );

        for observations in [
            vec![None],
            vec![Some(ShardEpoch(1))],
            vec![Some(ShardEpoch(0)), None],
            vec![Some(ShardEpoch(0)), Some(ShardEpoch(1))],
        ] {
            epochs.0.lock().unwrap().extend(observations);
            assert!(matches!(
                validate_cancellation(&services, &cancellation).await,
                Err(WorkerExecutorError::ShardingNotReady)
            ));
            assert!(epochs.0.lock().unwrap().is_empty());
        }
        let mut wrong_incarnation = cancellation.clone();
        wrong_incarnation.source.fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
        epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
        assert!(matches!(
            validate_cancellation(&services, &wrong_incarnation).await,
            Err(WorkerExecutorError::InvalidRequest { .. })
        ));
        oplog
            .add(OplogEntry::revert(
                golem_common::model::regions::OplogRegion {
                    start: cancellation.cancelled_index,
                    end: cancellation.cancelled_index,
                },
                golem_common::model::component::ComponentRevision::INITIAL,
                Box::new(golem_common::model::caller::Caller::anonymous()),
            ))
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();
        epochs.0.lock().unwrap().push_back(Some(ShardEpoch(0)));
        assert!(
            matches!(
                validate_cancellation(&services, &cancellation).await,
                Err(WorkerExecutorError::InvalidRequest { .. })
            ),
            "a reverted intent cannot authorize cancellation"
        );
        oplog.stop_and_wait().await.unwrap();
    }
}
