use super::*;
use crate::Bootstrap;
use crate::services::component::ComponentService;
use crate::services::golem_config::*;
use crate::services::oplog::tests::{
    ReadCountingBlobStorage, create_test_entry, default_execution_status,
    default_last_known_status, make_agent_metadata,
};
use crate::services::oplog::{CommitLevel, DurableStreamOplogRecord, OplogOps};
use crate::services::shard_manager::{RenewalDelay, ShardManagerService};
use crate::services::worker_activator::{DefaultWorkerActivator, LazyWorkerActivator};
use crate::services::{HasActiveAgents, HasOplogService, HasShardService, NoAdditionalDeps};
use crate::worker::Worker;
use crate::workerctx::default::Context;
use golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition as WireDisposition;
use golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result as RelayResult;
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient;
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_server::WorkerExecutorServer;
use golem_common::model::account::AccountId as ModelAccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::component::ComponentId;
use golem_common::model::durable_stream::{
    AttemptId, StreamSessionAttachedRecord, StreamSessionRecord,
};
use golem_common::model::oplog::payload::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    AwaitedRpcBinding, AwaitedRpcProof, AwaitedRpcRecord, AwaitedRpcSource, DroppedRpcCancelProof,
    DurableFunctionType, HostRequest, HostRequestGolemRpcInvoke, OplogEntry, OplogPayload,
};
use golem_common::model::{
    InvocationRequestKey, OwnedAgentId, ShardAssignment, ShardEpoch, ShardId, Timestamp,
};
use golem_service_base::clients::registry::RegistryService;
use golem_service_base::clients::shard_manager::{
    ExecutorEndpoint, ShardManager, ShardManagerError,
};
use golem_service_base::config::{BlobStorageConfig, InMemoryBlobStorageConfig};
use golem_service_base::model::component::Component;
use golem_service_base::storage::blob::BlobStorage;
use std::sync::{Arc, OnceLock};
use test_r::test;

struct OriginBootstrap {
    component: Component,
    blobs: Arc<ReadCountingBlobStorage>,
    load_release: tokio_util::sync::CancellationToken,
}

impl Bootstrap<Context> for OriginBootstrap {
    fn create_additional_deps(&self, _: Arc<dyn RegistryService>) -> NoAdditionalDeps {
        NoAdditionalDeps::new()
    }

    fn create_component_service(
        &self,
        _: &GolemConfig,
        _: Arc<dyn RegistryService>,
        _: Arc<dyn BlobStorage>,
    ) -> Arc<dyn ComponentService> {
        Arc::new(Self {
            component: self.component.clone(),
            blobs: self.blobs.clone(),
            load_release: self.load_release.clone(),
        })
    }

    fn wrap_blob_storage(&self, _: Arc<dyn BlobStorage>) -> Arc<dyn BlobStorage> {
        self.blobs.clone()
    }

    fn create_shard_manager_service(
        &self,
        _: Arc<dyn ShardManager>,
        _: Arc<dyn crate::services::shard::ShardService>,
        _: crate::services::shutdown::Shutdown,
        _: Arc<OnceLock<golem_common::model::golem_issuer::GolemIssuer>>,
    ) -> Arc<dyn ShardManagerService> {
        Arc::new(EpochZero)
    }

    fn create_wasmtime_linker(
        &self,
        engine: &wasmtime::Engine,
    ) -> anyhow::Result<wasmtime::component::Linker<Context>> {
        Ok(wasmtime::component::Linker::new(engine))
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for OriginBootstrap {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        // Acceptance may start loading the queued target, but this fixture never executes it.
        self.load_release.cancelled().await;
        Err(WorkerExecutorError::runtime(
            "fixture released component loading",
        ))
    }

    async fn get_metadata(
        &self,
        id: ComponentId,
        _revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        assert_eq!(id, self.component.id);
        Ok(self.component.clone())
    }

    async fn resolve_component(
        &self,
        _name: String,
        _environment: EnvironmentId,
        _application: ApplicationId,
        _account: ModelAccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        unreachable!()
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        vec![self.component.clone()]
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment: EnvironmentId) {}
}

struct EpochZero;

#[async_trait::async_trait]
impl ShardManagerService for EpochZero {
    async fn get_live_shard_epoch(
        &self,
        _: ShardId,
    ) -> Result<Option<ShardEpoch>, ShardManagerError> {
        Ok(Some(ShardEpoch(0)))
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

/// The in-process server dispatches through the production gRPC path, which needs the thread stack
/// of the production runtime.
#[test]
fn queued_origin_acceptance_serializes_with_awaited_cancellation() {
    let runtime = crate::bootstrap::create_runtime().unwrap();
    let finished = runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tokio::spawn(queued_origin_acceptance_race()),
        )
        .await
    });
    // A race that hangs can hold a blocking task, which must not hold the end of the test.
    runtime.shutdown_background();
    finished
        .expect("the acceptance race did not finish within 60s")
        .unwrap();
}

async fn queued_origin_acceptance_race() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    for cancel_first in [true, false] {
        let (mut request, metadata, mut invocation) = builder_fixture();
        let environment = EnvironmentId::new();
        let target = OwnedAgentId::new(environment, &callee_of(&request));
        let fingerprint = AgentFingerprint(uuid::Uuid::from_u128(3));
        let source = OwnedAgentId::new(environment, &AgentId::from_parts(72, 11));
        let source_fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
        let caller = Caller::entry(golem_common::model::caller::Principal::Agent(
            golem_common::model::caller::AgentPrincipal::of_agent(
                crate::test_callers::TEST_ISSUER.into(),
                source.agent_id,
                source_fingerprint,
                AgentTypeName("source".into()),
                environment,
            ),
        ));
        let origin = StreamInvocationId {
            callee_environment_id: environment,
            callee: source.agent_id,
            callee_fingerprint: source_fingerprint,
            idempotency_key: golem_common::model::InvocationId::new(),
        };
        let request_key = InvocationRequestKey::Internal(IdempotencyKey::fresh());
        let id = request_key
            .finalize(target.agent_id, fingerprint, "run")
            .id();
        request.environment_id = Some(environment.into());
        request.mode = golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32;
        request.allow_streams = true;
        request.idempotency_key = Some(IdempotencyKey::from_uuid(id.0).into());
        request.request_key = Some(request_key.clone().into());
        request.caller = Some(caller.clone().into());
        request.auth_ctx = Some(golem_service_base::model::auth::AuthCtx::System.into());
        request.context = Some(golem_api_grpc::proto::golem::worker::InvocationContext {
            parent: Some(source.agent_id.into()),
            ..Default::default()
        });
        request.origin_invocation = Some(
            golem_api_grpc::proto::golem::worker::StreamInvocationIdentity {
                callee_environment_id: Some(environment.into()),
                callee: Some(source.agent_id.into()),
                callee_fingerprint: Some(source_fingerprint.0.into()),
                idempotency_key: Some(origin.idempotency_key.0.into()),
            },
        );
        request.durable_input_mappings = [
            (101, SchemaType::u64()),
            (7, SchemaType::string()),
            (55, SchemaType::bool()),
        ]
        .into_iter()
        .map(|(id, ty)| {
            let mut mapping = foreign_mapping(
                id,
                schema_fingerprint_v1(&SchemaGraph::empty(), Some(&ty)).unwrap(),
                &request,
            );
            mapping.handle.producer = source.agent_id;
            mapping.handle.expected_producer_fingerprint = source_fingerprint;
            mapping.handle.source_invocation = origin.clone();
            durable_stream_mapping_to_proto(&mapping, None)
        })
        .collect();
        let account = ModelAccountId::new();
        request.component_owner_account_id = Some(account.into());
        let AgentInvocation::AgentMethod {
            idempotency_key,
            caller: invocation_caller,
            input,
            ..
        } = &mut invocation
        else {
            unreachable!()
        };
        *idempotency_key = id;
        *invocation_caller = caller;
        *input = capture_method_input(&request).unwrap();
        let component = Component {
            id: ComponentId(uuid::Uuid::new_v4()),
            revision: ComponentRevision::INITIAL,
            environment_id: environment,
            component_name: "test:origin-race".parse().unwrap(),
            hash: golem_common::model::diff::Hash::empty(),
            application_id: ApplicationId::new(),
            account_id: account,
            account_email: golem_common::model::account::AccountEmail::new("test@golem"),
            application_name: "test-app".parse().unwrap(),
            environment_name: "test-env".parse().unwrap(),
            component_size: 100,
            metadata,
            created_at: jiff::Timestamp::now(),
            wasm_hash: golem_common::model::diff::Hash::empty(),
            package_metadata: None,
            object_store_key: "unused".into(),
        };
        let mut config = GolemConfig {
            key_value_storage: KeyValueStorageConfig::InMemory(KeyValueStorageInMemoryConfig {}),
            indexed_storage: IndexedStorageConfig::InMemory(IndexedStorageInMemoryConfig {}),
            scheduler_storage: SchedulerStorageConfig::InMemory(SchedulerStorageInMemoryConfig {}),
            blob_storage: BlobStorageConfig::InMemory(InMemoryBlobStorageConfig {}),
            resource_limits: ResourceLimitsConfig::Disabled(ResourceLimitsDisabledConfig {}),
            ..Default::default()
        };
        config.set_golem_issuer(crate::test_callers::TEST_ISSUER.parse().unwrap());
        config.filesystem_storage.mode = FilesystemStorageMode::Temporary;
        config.engine.enable_fs_cache = false;
        config.oplog.sweep.enabled = false;
        config.oplog.max_payload_size = 0;
        let live_join_capacity = config.limits.live_stream_event_broadcast_capacity.get();
        let blobs = Arc::new(ReadCountingBlobStorage::new());
        let load_release = tokio_util::sync::CancellationToken::new();
        let shutdown = crate::services::shutdown::Shutdown::new();
        let mut tasks = tokio::task::JoinSet::new();
        let (services, _, _) = crate::create_worker_executor_impl(
            config,
            &OriginBootstrap {
                component: component.clone(),
                blobs: blobs.clone(),
                load_release: load_release.clone(),
            },
            tokio::runtime::Handle::current(),
            &Arc::new(LazyWorkerActivator::new()),
            shutdown.clone(),
            &mut tasks,
            golem_service_base::storage::blob::s3::ConfiguredS3BlobStorageFactory::default(),
        )
        .await
        .unwrap();
        services
            .shard_service()
            .install_unexpiring(1, &[(ShardId::new(0), ShardEpoch(0))].into());
        let service = services.oplog_service();
        let mut logs = Vec::new();
        for (owner, incarnation) in [(&target, fingerprint), (&source, source_fingerprint)] {
            let mut create = create_test_entry(
                owner.agent_id,
                AgentMode::Durable,
                component.revision,
                environment,
                account,
                incarnation.0,
            );
            let mut agent_metadata = make_agent_metadata(owner.agent_id, account, environment);
            agent_metadata.fingerprint = incarnation;
            let OplogEntry::Create { parameters, .. } = &mut create else {
                unreachable!()
            };
            parameters.component_id = Some(component.id);
            agent_metadata.component_id = Some(component.id);
            if owner == &target {
                parameters.agent_type_name = Some(AgentTypeName("test-agent".into()));
                parameters.constructor_parameters = Some(String::new());
                agent_metadata.agent_type_name = parameters.agent_type_name.clone();
                agent_metadata.constructor_parameters = parameters.constructor_parameters.clone();
            }
            logs.push(
                service
                    .create_fresh(
                        &mut service.lock_lifecycle(&owner.agent_id).await,
                        owner,
                        AgentMode::Durable,
                        create,
                        agent_metadata,
                        default_last_known_status(),
                        default_execution_status(AgentMode::Durable),
                        None,
                    )
                    .await
                    .unwrap(),
            );
        }
        let source_request = HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
            remote_agent_id: target.agent_id,
            request_key: request_key.clone(),
            method_name: "run".into(),
            input: crate::durable_host::durable_session::strip_streams(
                decode_invocation_input(request.input.clone().unwrap()).unwrap(),
            ),
            logical_streaming_origin: Some(origin.clone()),
            remote_agent_type: None,
            remote_agent_parameters: None,
            scope_card: None,
            ancestors: Default::default(),
        });
        let start_index = logs[1]
            .add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(source_request.clone()))),
                durable_function_type: DurableFunctionType::WriteRemote,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            })
            .await
            .unwrap();
        let binding = Box::new(AwaitedRpcBinding {
            source: AwaitedRpcSource {
                owner: source,
                fingerprint: source_fingerprint,
                start_index,
            },
            target: target.clone(),
            target_fingerprint: fingerprint,
            request_key,
            method_name: "run".into(),
            payload: invocation.clone().into_parts().1.into_stored().1,
            source_request_digest: AwaitedRpcBinding::request_digest(&source_request).unwrap(),
            logical_streaming_origin: Some(origin),
        });
        let binding_index = logs[1]
            .add(OplogEntry::awaited_rpc(OplogPayload::Inline(Box::new(
                AwaitedRpcRecord::Bound {
                    binding: binding.clone(),
                },
            ))))
            .await
            .unwrap();
        logs[1].commit(CommitLevel::Always).await.unwrap();
        let proof = AwaitedRpcProof {
            binding: binding.clone(),
            binding_index,
            source_epoch: ShardEpoch(0),
        };
        request.awaited_rpc_proof = Some(proof.clone().into_dispatch_wire());
        let cancelled_index = logs[1]
            .add(OplogEntry::cancelled(
                start_index,
                None,
                None,
                Some(binding_index),
            ))
            .await
            .unwrap();
        logs[1].commit(CommitLevel::Always).await.unwrap();
        let cancellation = golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest {
            environment_id: Some(environment.into()),
            agent_id: Some(target.agent_id.into()),
            operation: Some(
                golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request::Operation::Cancel(
                    DroppedRpcCancelProof {
                        binding: binding.clone(),
                        cancelled_index,
                        source_epoch: ShardEpoch(0),
                    }
                    .into(),
                ),
            ),
        };
        let local_rpc = crate::services::HasRpc::rpc(&services);
        let local_reservation = local_rpc
            .relay_awaited_rpc(golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest {
                environment_id: Some(environment.into()),
                agent_id: Some(target.agent_id.into()),
                operation: Some(
                    golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request::Operation::Reserve(
                        proof.into(),
                    ),
                ),
            })
            .await
            .expect("a local reservation must not require the worker-service proxy");
        assert!(matches!(local_reservation, RelayResult::Reserved(_)));
        let worker = Worker::get_exact_existing_suspended(&services, &target)
            .await
            .unwrap();
        let (_, payload, context, _) = invocation.into_parts();
        let (operation, payload) = logs[0].upload_request(payload).await.unwrap();
        // Ingress reads this blob after it began admission and before it validates it. The
        // freshness check before admission reads the target's other payloads.
        let OplogPayload::External {
            payload_id,
            md5_hash,
            ..
        } = &payload
        else {
            unreachable!("a zero payload size limit stores every request externally")
        };
        let request_blob =
            std::path::PathBuf::from(format!("{}/{}", hex::encode(md5_hash), payload_id.0));
        let pending_index = worker
            .add_and_commit_oplog(OplogEntry::pending_agent_invocation(
                None,
                id,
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
        let mut acceptance =
            super::super::request::capture_session_acceptance(&request, live_join_capacity)
                .unwrap();
        acceptance.public_session_id = id.to_string();
        let attached = StreamSessionAttachedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: id,
            attachment_id: AttachmentId::primary(environment, &target.agent_id, &id).unwrap(),
            attempt_id: AttemptId(uuid::Uuid::new_v4()),
            epoch: 1,
            pending_invocation_oplog_index: pending_index,
            acceptance,
        };
        worker
            .add_and_commit_oplog(
                DurableStreamOplogRecord::Session(
                    None,
                    Box::new(StreamSessionRecord::Attached(attached)),
                )
                .into_inline_entry(),
            )
            .await
            .unwrap();
        let executor = Arc::new(crate::grpc::WorkerExecutorImpl {
            _worker_activator: Arc::new(DefaultWorkerActivator::new(services.clone())),
            _assignment_changed_hook: Arc::new(|| {
                Box::pin(async { Ok(crate::services::shard_manager::RecoveryOutcome::Recovered) })
            }),
            oplog_entry_reads: Arc::new(tokio::sync::Semaphore::new(1)),
            services: services.clone(),
            ctx: std::marker::PhantomData,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop_server, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(WorkerExecutorServer::from_arc(executor.clone()))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    async {
                        let _ = stopped.await;
                    },
                ),
        );
        let mut client = WorkerExecutorClient::connect(format!("http://{address}"))
            .await
            .unwrap();
        let target_tail = service
            .get_last_index(&target, AgentMode::Durable)
            .await
            .unwrap();
        for mismatch in 0..3 {
            let mut mismatched = cancellation.clone();
            match mismatch {
                0 => mismatched.environment_id = Some(EnvironmentId::new().into()),
                1 => mismatched.agent_id = Some(AgentId::from_parts(98, 17).into()),
                _ => {
                    let Some(golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request::Operation::Cancel(proof)) = &mut mismatched.operation else {
                        unreachable!()
                    };
                    proof.cancelled_index = start_index.as_u64();
                }
            }
            assert!(matches!(
                local_rpc.relay_awaited_rpc(mismatched.clone()).await,
                Err(WorkerExecutorError::InvalidRequest { .. })
            ));
            let response = client
                .relay_awaited_rpc(mismatched)
                .await
                .unwrap()
                .into_inner();
            let Some(RelayResult::Failure(error)) = response.result else {
                panic!("invalid evidence must not receive a definitive disposition");
            };
            assert!(matches!(
                WorkerExecutorError::try_from(error),
                Ok(WorkerExecutorError::InvalidRequest { .. })
            ));
            assert_eq!(
                service
                    .get_last_index(&target, AgentMode::Durable)
                    .await
                    .unwrap(),
                target_tail,
                "a mismatched envelope or reserve-only proof must not mutate the target"
            );
        }
        for mismatch in 0..4 {
            let mut forged = request.clone();
            match mismatch {
                0 => forged.caller = Some(Caller::anonymous().into()),
                1 => {
                    forged
                        .origin_invocation
                        .as_mut()
                        .unwrap()
                        .callee_fingerprint = Some(uuid::Uuid::new_v4().into())
                }
                2 => {
                    let proof = forged.awaited_rpc_proof.as_mut().unwrap();
                    let mut other_source: golem_common::model::oplog::AwaitedRpcCall =
                        golem_common::serialization::deserialize(&proof.call).unwrap();
                    other_source.source.fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
                    proof.call = golem_common::serialization::serialize(&other_source).unwrap();
                }
                _ => {
                    let mut input = decode_invocation_input(forged.input.clone().unwrap()).unwrap();
                    let SchemaValue::Record { fields } = &mut input else {
                        unreachable!()
                    };
                    fields[0] = SchemaValue::Map { entries: vec![] };
                    forged.input = Some(
                        golem_common::schema::streaming::encode_recursive_stream_value(
                            &input,
                            |stream, _| {
                                stream.with_host_endpoint::<TransportStreamId, _>(|id| id.0)
                            },
                        )
                        .unwrap(),
                    );
                    forged
                        .durable_input_mappings
                        .retain(|mapping| mapping.transport_stream_id == 55);
                }
            }
            let (accepted, accepted_result) = tokio::sync::oneshot::channel();
            let (committed, committed_result) = tokio::sync::oneshot::channel();
            assert!(
                executor
                    .invoke_agent_internal(
                        &forged,
                        committed,
                        accepted,
                        &crate::worker::tasks::TaskScope::default()
                    )
                    .await
                    .is_err()
            );
            assert!(accepted_result.await.is_err());
            assert!(committed_result.await.is_err());
            let mut responses = client.invoke_agent_session(tokio_stream::iter([
                golem_api_grpc::proto::golem::worker::InvocationRequest {
                    request: Some(golem_api_grpc::proto::golem::worker::invocation_request::Request::Start(forged)),
                },
            ])).await.unwrap().into_inner();
            let mut refused = false;
            while let Some(response) = responses.message().await.unwrap() {
                use golem_api_grpc::proto::golem::worker::invocation_response::Response;
                assert!(
                    !matches!(response.response, Some(Response::Accepted(_))),
                    "forged dispatch must never publish acceptance"
                );
                refused |= matches!(response.response, Some(Response::Rejected(_)));
            }
            assert!(
                refused,
                "forged dispatch must report its refusal over the wire"
            );
            assert_eq!(
                service
                    .get_last_index(&target, AgentMode::Durable)
                    .await
                    .unwrap(),
                target_tail,
                "forged principal, source, origin or input must not mutate the target"
            );
        }
        let (accepted_tx, mut accepted_rx) = tokio::sync::oneshot::channel();
        let (committed_tx, mut committed_rx) = tokio::sync::oneshot::channel();
        let gate = cancel_first.then(|| {
            blobs.pause_next_read_of(
                Some(
                    golem_service_base::storage::blob::BlobStorageNamespace::OplogPayload {
                        environment_id: environment,
                        agent_id: target.agent_id,
                        agent_mode: AgentMode::Durable,
                    },
                ),
                Some(request_blob.clone()),
            )
        });
        let dispatch_executor = executor.clone();
        let delayed_dispatch = request.clone();
        let ingress = tokio::spawn(async move {
            let scope = crate::worker::tasks::TaskScope::default();
            dispatch_executor
                .invoke_agent_internal(&request, committed_tx, accepted_tx, &scope)
                .await
        });
        if let Some((entered, release)) = gate {
            entered.await.unwrap();
            assert!(matches!(
                accepted_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(
                client
                    .relay_awaited_rpc(cancellation.clone())
                    .await
                    .unwrap()
                    .into_inner()
                    .result
                    .unwrap(),
                RelayResult::Cancelled(WireDisposition::Withdrawn as i32)
            );
            release.send(()).unwrap();
            let outcome = ingress.await.unwrap();
            assert!(
                matches!(
                    &outcome,
                    Err(WorkerExecutorError::InvalidRequest { details })
                        if details == "Awaited RPC admission is no longer permitted"
                ),
                "cancel-first ingress outcome: {outcome:?}"
            );
            assert!(
                accepted_rx.await.is_err(),
                "cancel-first must not publish queued observer acceptance"
            );
            assert!(committed_rx.await.is_err());
        } else {
            let accepted = (&mut accepted_rx).await.unwrap();
            assert!(accepted.joined_origin_observer);
            assert!(accepted.durable_replayed);
            assert!(accepted.queued.is_some());
            (&mut committed_rx).await.unwrap();
            assert_eq!(
                client
                    .relay_awaited_rpc(cancellation.clone())
                    .await
                    .unwrap()
                    .into_inner()
                    .result
                    .unwrap(),
                RelayResult::Cancelled(WireDisposition::Withdrawn as i32)
            );
            assert!(matches!(
                ingress.await.unwrap(),
                Err(WorkerExecutorError::InvocationCancelled)
            ));
        }
        assert_eq!(
            client
                .relay_awaited_rpc(cancellation.clone())
                .await
                .unwrap()
                .into_inner()
                .result
                .unwrap(),
            RelayResult::Cancelled(WireDisposition::Withdrawn as i32),
            "retry after a lost reply must retain the original disposition"
        );
        let status = worker.get_last_known_status().await;
        assert!(
            status
                .pending_invocations
                .iter()
                .all(|pending| pending.idempotency_key()
                    == Some(&golem_common::model::InvocationId::constructor(fingerprint))),
            "only the unrelated durable constructor may remain pending: {:?}",
            status.pending_invocations
        );
        assert!(status.running.is_empty());
        assert!(status.cancel_requests.is_empty());
        load_release.cancel();
        services.active_agents().remove(&target).await;
        service
            .delete(
                &mut service.lock_lifecycle(&target.agent_id).await,
                &target,
                AgentMode::Durable,
                fingerprint,
                Some(ShardEpoch(0)),
            )
            .await
            .unwrap();
        if !cancel_first {
            let replacement = AgentFingerprint(uuid::Uuid::new_v4());
            let mut metadata = make_agent_metadata(target.agent_id, account, environment);
            metadata.fingerprint = replacement;
            metadata.component_id = Some(component.id);
            let mut create = create_test_entry(
                target.agent_id,
                AgentMode::Durable,
                component.revision,
                environment,
                account,
                replacement.0,
            );
            let OplogEntry::Create { parameters, .. } = &mut create else {
                unreachable!()
            };
            parameters.component_id = Some(component.id);
            service
                .create_fresh(
                    &mut service.lock_lifecycle(&target.agent_id).await,
                    &target,
                    AgentMode::Durable,
                    create,
                    metadata,
                    default_last_known_status(),
                    default_execution_status(AgentMode::Durable),
                    None,
                )
                .await
                .unwrap();
        }
        let tail = service
            .get_last_index(&target, AgentMode::Durable)
            .await
            .unwrap();
        assert_eq!(
            client
                .relay_awaited_rpc(cancellation.clone())
                .await
                .unwrap()
                .into_inner()
                .result
                .unwrap(),
            RelayResult::Cancelled(WireDisposition::TargetGone as i32),
            "the absence or replacement of the bound incarnation finishes the old source intent"
        );
        let (accepted, accepted_result) = tokio::sync::oneshot::channel();
        let (committed, committed_result) = tokio::sync::oneshot::channel();
        assert!(
            executor
                .invoke_agent_internal(
                    &delayed_dispatch,
                    committed,
                    accepted,
                    &crate::worker::tasks::TaskScope::default(),
                )
                .await
                .is_err()
        );
        assert!(accepted_result.await.is_err());
        assert!(committed_result.await.is_err());
        assert_eq!(
            service
                .get_last_index(&target, AgentMode::Durable)
                .await
                .unwrap(),
            tail,
            "neither a delayed dispatch nor a cancel may create or mutate another incarnation"
        );
        stop_server.send(()).unwrap();
        server.await.unwrap().unwrap();
        shutdown
            .cancel_and_wait_for_tracked(std::time::Duration::from_secs(5))
            .await;
    }
}
