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

use super::*;
use crate::services::golem_config::{
    FilesystemStorageMode, IndexedStorageInMemoryConfig, KeyValueStorageInMemoryConfig,
    SchedulerStorageInMemoryConfig,
};
use crate::services::shard_manager::ShardManagerServiceSingleShard;
use crate::services::{HasShardManagerService, NoAdditionalDeps};
use crate::workerctx::default::Context;
use golem_api_grpc::proto::golem::shardmanager::v1 as shard_proto;
use golem_service_base::storage::blob::memory::InMemoryS3BlobStorageFactory;
use prost::Message;
use std::sync::Mutex;
use std::time::Duration;
use test_r::test;

#[derive(Default)]
struct RegistrationBootstrap {
    single_shard: bool,
    services: Mutex<Option<All<Context>>>,
}

#[async_trait]
impl Bootstrap<Context> for RegistrationBootstrap {
    fn create_additional_deps(
        &self,
        _registry_service: Arc<dyn RegistryService>,
    ) -> NoAdditionalDeps {
        NoAdditionalDeps::new()
    }

    fn create_shard_manager_service(
        &self,
        client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        shards: Arc<dyn ShardService>,
        shutdown: services::shutdown::Shutdown,
        issuer: Arc<OnceLock<GolemIssuer>>,
    ) -> Arc<dyn ShardManagerService> {
        if self.single_shard {
            Arc::new(ShardManagerServiceSingleShard)
        } else {
            services::shard_manager::GrpcShardManagerService::new(client, shards, shutdown, issuer)
        }
    }

    fn capture_services(&self, services: &All<Context>) {
        *self.services.lock().unwrap() = Some(services.clone());
    }
}

fn registration_test_config() -> GolemConfig {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut config = GolemConfig {
        key_value_storage: KeyValueStorageConfig::InMemory(KeyValueStorageInMemoryConfig {}),
        indexed_storage: IndexedStorageConfig::InMemory(IndexedStorageInMemoryConfig {}),
        scheduler_storage: SchedulerStorageConfig::InMemory(SchedulerStorageInMemoryConfig {}),
        blob_storage: BlobStorageConfig::InMemory(
            golem_service_base::config::InMemoryBlobStorageConfig {},
        ),
        http_port: 0,
        ..GolemConfig::default()
    };
    config.grpc.port = 0;
    config.memory.enable_measured_admission = false;
    config.engine.enable_fs_cache = false;
    config
}

fn unary_response(message: impl Message) -> http::Response<axum::body::Body> {
    let encoded = message.encode_to_vec();
    let mut body = vec![0];
    body.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    body.extend_from_slice(&encoded);
    http::Response::builder()
        .header("content-type", "application/grpc")
        .header("grpc-status", "0")
        .body(axum::body::Body::from(body))
        .unwrap()
}

#[test]
#[test_r::timeout("60s")]
async fn registration_supplies_the_issuer_and_a_mismatch_stops_the_executor() {
    let issuer = Arc::new(Mutex::new("https://issuer.golem-test.example".to_string()));
    let registry_calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback({
        let issuer = issuer.clone();
        let registry_calls = registry_calls.clone();
        move |uri: http::Uri| {
            let issuer = issuer.clone();
            let registry_calls = registry_calls.clone();
            async move {
                match uri.path().rsplit('/').next().unwrap() {
                    "Register" => unary_response(shard_proto::RegisterResponse {
                        result: Some(shard_proto::register_response::Result::Success(
                            shard_proto::RegisterSuccess {
                                number_of_shards: 8,
                                lease_ttl: Some(prost_types::Duration {
                                    seconds: 300,
                                    nanos: 0,
                                }),
                                executor_count: 1,
                                incarnation_id: uuid::Uuid::from_u128(42).to_string(),
                                golem_issuer: issuer.lock().unwrap().clone(),
                                ..Default::default()
                            },
                        )),
                    }),
                    "RenewShardLease" => unary_response(shard_proto::RenewShardLeaseResponse {
                        result: Some(shard_proto::renew_shard_lease_response::Result::Failure(
                            shard_proto::ShardLeaseError {
                                error: Some(shard_proto::shard_lease_error::Error::LeaseNotFound(
                                    proto::golem::common::ErrorBody {
                                        error: "lost".to_string(),
                                        ..Default::default()
                                    },
                                )),
                            },
                        )),
                    }),
                    "Deregister" => unary_response(shard_proto::DeregisterResponse {
                        result: Some(shard_proto::deregister_response::Result::Success(
                            golem_schema::proto::golem::common::Empty {},
                        )),
                    }),
                    _ => {
                        registry_calls.lock().unwrap().push(uri.path().to_string());
                        http::Response::builder()
                            .header("content-type", "application/grpc")
                            .header("grpc-status", "12")
                            .body(axum::body::Body::empty())
                            .unwrap()
                    }
                }
            }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = registration_test_config();
    config.shard_manager.host = "127.0.0.1".to_string();
    config.shard_manager.port = port;
    config.registry_service.host = "127.0.0.1".to_string();
    config.registry_service.port = port;
    let bootstrap = RegistrationBootstrap::default();
    let mut tasks = JoinSet::new();

    let running = bootstrap_and_run_worker_executor(
        &bootstrap,
        config.clone(),
        Registry::new(),
        Handle::current(),
        &mut tasks,
        false,
    )
    .await
    .unwrap();

    assert_eq!(
        config.resolved_golem_issuer().as_str(),
        "https://issuer.golem-test.example"
    );
    assert!(registry_calls.lock().unwrap().is_empty());
    let services = bootstrap.services.lock().unwrap().take().unwrap();
    *issuer.lock().unwrap() = "https://issuer.golem-test.example/".to_string();
    services.shard_manager_service().renew_shard_lease().await;

    assert_eq!(
        config.resolved_golem_issuer().as_str(),
        "https://issuer.golem-test.example"
    );
    assert!(running.shutdown.token().is_cancelled());
    let mut client =
        proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient::connect(
            format!("http://127.0.0.1:{}", running.grpc_port),
        )
        .await
        .unwrap();
    let response = client
        .assign_shards(proto::golem::workerexecutor::v1::AssignShardsRequest {
            number_of_shards: 8,
            revision: 1,
            incarnation_id: uuid::Uuid::from_u128(42).to_string(),
            executor_count: 1,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        response.result,
        Some(proto::golem::workerexecutor::v1::assign_shards_response::Result::Failure(_))
    ));
    let response = client
        .delete_worker(proto::golem::workerexecutor::v1::DeleteWorkerRequest {
            agent_id: Some(proto::golem::worker::AgentId {
                value: Some(uuid::Uuid::from_u128(7).into()),
            }),
            environment_id: Some(proto::golem::common::EnvironmentId {
                value: Some(uuid::Uuid::from_u128(8).into()),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let failure = match response.result {
        Some(proto::golem::workerexecutor::v1::delete_worker_response::Result::Failure(
            failure,
        )) => failure,
        other => panic!("an agent call after the mismatch must fail: {other:?}"),
    };
    assert!(matches!(
        failure.error,
        Some(proto::golem::worker::v1::worker_execution_error::Error::ShardingNotReady(_))
    ));
    let failure = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Err(error) = tasks.join_next().await.unwrap().unwrap() {
                break error;
            }
        }
    })
    .await
    .unwrap();
    assert!(failure.to_string().contains("Golem issuer"));
    tasks.shutdown().await;
    server.abort();
}

#[test]
#[test_r::timeout("60s")]
async fn single_shard_startup_requires_an_issuer_from_the_embedder() {
    for supplied in [false, true] {
        let bootstrap = RegistrationBootstrap {
            single_shard: true,
            ..Default::default()
        };
        let mut config = registration_test_config();
        if supplied {
            config.set_golem_issuer("https://issuer.golem-test.example".parse().unwrap());
        }
        let mut tasks = JoinSet::new();

        let result = bootstrap_and_run_worker_executor(
            &bootstrap,
            config,
            Registry::new(),
            Handle::current(),
            &mut tasks,
            false,
        )
        .await;

        match result {
            Ok(running) => {
                assert!(supplied);
                running
                    .shutdown
                    .cancel_and_wait_for_tracked(SHUTDOWN_GRACE)
                    .await;
            }
            Err(error) => {
                assert!(!supplied);
                assert!(error.to_string().contains("requires an issuer"));
            }
        }
        tasks.shutdown().await;
    }
}

#[test]
#[test_r::timeout("5s")]
async fn s3_startup_failure_stops_executor_before_engine_and_services() {
    let config = GolemConfig {
        key_value_storage: KeyValueStorageConfig::InMemory(KeyValueStorageInMemoryConfig {}),
        indexed_storage: IndexedStorageConfig::InMemory(IndexedStorageInMemoryConfig {}),
        scheduler_storage: SchedulerStorageConfig::InMemory(Default::default()),
        blob_storage: BlobStorageConfig::S3(golem_service_base::config::S3BlobStorageConfig {
            region: "us-east-1".to_string(),
            aws_endpoint_url: Some("http://s3.test".to_string()),
            oplog_payload_bucket: "executor-startup-only".to_string(),
            object_prefix: "objects-not-the-bucket".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let failure = std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        "selected bucket transport refusal",
    );
    let factory = InMemoryS3BlobStorageFactory::failed(failure);
    let mut tasks = JoinSet::new();
    let error = create_worker_executor_impl::<Context, _>(
        config,
        &crate::bootstrap::ServerBootstrap,
        Handle::current(),
        &Arc::new(LazyWorkerActivator::new()),
        services::shutdown::Shutdown::new(),
        &mut tasks,
        factory,
    )
    .await
    .err()
    .expect("S3 failure must stop executor construction");
    assert_eq!(
        error.to_string(),
        "S3 startup check failed for bucket executor-startup-only"
    );
    assert_eq!(
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
            .unwrap()
            .kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    assert_eq!(
        error.root_cause().to_string(),
        "selected bucket transport refusal"
    );
    assert!(tasks.is_empty(), "services must not start after S3 fails");
}

#[test]
#[test_r::timeout("10s")]
async fn failed_bootstrap_cleanup_is_bounded_and_leaves_caller_tasks_running() {
    let mut caller_tasks = JoinSet::<Result<(), anyhow::Error>>::new();
    let (started, running) = tokio::sync::oneshot::channel();
    let (release_caller, released_caller) = tokio::sync::oneshot::channel();
    let caller_task = caller_tasks.spawn(async move {
        started.send(()).unwrap();
        released_caller.await.unwrap();
        Ok(())
    });
    running.await.unwrap();

    let shutdown = services::shutdown::Shutdown::new();
    let (release_cleanup, released_cleanup) = tokio::sync::oneshot::channel();
    let token = shutdown.token();
    let cleanup = shutdown.spawn(async move {
        token.cancelled().await;
        released_cleanup.await.unwrap();
    });
    let completed = tokio::time::timeout(
        Duration::from_secs(1),
        shutdown.cancel_and_wait_for_tracked(Duration::from_millis(10)),
    )
    .await
    .expect("failed-bootstrap cleanup must return after its grace");
    assert!(!completed);
    assert!(shutdown.token().is_cancelled());
    assert!(
        !cleanup.is_finished(),
        "a timeout must not abandon owned cleanup"
    );
    assert!(
        !caller_task.is_finished(),
        "executor failure must not abort caller tasks"
    );

    release_cleanup.send(()).unwrap();
    shutdown.join_tracked().await;
    cleanup.await.unwrap();
    release_caller.send(()).unwrap();
    caller_tasks.join_next().await.unwrap().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::services::NoAdditionalDeps;
    use crate::services::agent_filesystem::file_creation_mask_for_test::{
        thread_file_creation_mask, with_private_file_creation_mask,
    };
    use test_r::test;

    /// Records the file mode creation mask of the thread when bootstrap starts the active agents,
    /// and starts none.
    #[derive(Default)]
    struct MaskRecordingBootstrap {
        mask: std::sync::Mutex<Option<libc::mode_t>>,
    }

    #[async_trait]
    #[golem_async_trait::region_simple]
    impl Bootstrap<Context> for MaskRecordingBootstrap {
        fn create_additional_deps(
            &self,
            _registry_service: Arc<dyn RegistryService>,
        ) -> NoAdditionalDeps {
            NoAdditionalDeps {}
        }

        async fn create_active_agents(
            &self,
            _golem_config: &GolemConfig,
            _initial_files_service: Arc<InitialAgentFilesService>,
            _shutdown_token: tokio_util::sync::CancellationToken,
        ) -> anyhow::Result<Arc<ActiveAgents<Context>>> {
            *self.mask.lock().unwrap() = Some(thread_file_creation_mask());
            Err(anyhow!("the test starts no active agents"))
        }
    }

    /// Bootstrap runs on a thread with its own filesystem attributes and the mask 0o227. The mask
    /// must be 0o027 when the active agents start, and stay 0o027 after.
    #[test]
    fn executor_bootstrap_clears_only_bit_0o200_before_the_agent_filesystems_start() {
        let (started, recorded, after) = with_private_file_creation_mask(0o227, || {
            let bootstrap = MaskRecordingBootstrap::default();
            let started = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(start_active_agents(
                    &bootstrap,
                    &GolemConfig::default(),
                    in_memory_initial_files_service(),
                    tokio_util::sync::CancellationToken::new(),
                ))
                .is_ok();
            let recorded = *bootstrap.mask.lock().unwrap();
            (started, recorded, thread_file_creation_mask())
        });

        assert!(!started, "the recording bootstrap starts no active agents");
        assert_eq!(
            recorded,
            Some(0o027),
            "the mask 227 must be 27 when the agent filesystems start"
        );
        assert_eq!(after, 0o027, "the mask must stay 27, and it is {after:o}");
    }
}

fn in_memory_initial_files_service() -> Arc<InitialAgentFilesService> {
    Arc::new(InitialAgentFilesService::new(Arc::new(
        golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
    )))
}

async fn directory_cleanup_services(
    root: &std::path::Path,
    shutdown: &services::shutdown::Shutdown,
) -> (
    Arc<services::agent_filesystem::AgentFilesystems>,
    Arc<AgentFilesystemSnapshots>,
) {
    let settings = services::golem_config::FilesystemStorageConfig {
        mode: FilesystemStorageMode::Directory { root: root.into() },
        ..Default::default()
    };
    let filesystems = Arc::new(
        services::agent_filesystem::AgentFilesystems::new(
            &settings,
            in_memory_initial_files_service(),
        )
        .await
        .unwrap(),
    );
    let snapshots = AgentFilesystemSnapshots::bind(
        &services::golem_config::FilesystemSnapshotsConfig::default(),
        StoreSource::configured(
            Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new()),
            VolumeRoom::Pressure {
                volume: filesystems.volume().clone(),
                pressure: filesystems.pressure_policy().clone(),
            },
        ),
        filesystems.volume().copies_on_write(),
        shutdown,
    )
    .unwrap();
    (filesystems, snapshots)
}

#[test]
#[test_r::timeout("30s")]
async fn executor_directory_cleanup_waits_for_invocation_drain_and_is_joined_by_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let shutdown = services::shutdown::Shutdown::new();
    let (filesystems, snapshots) = directory_cleanup_services(root.path(), &shutdown).await;
    let loops = InvocationLoops::new(shutdown.token());
    let (entered, started) = tokio::sync::oneshot::channel();
    let (draining, drain_started) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let invocation = loops.spawn(
        async move {
            let _ = entered.send(());
            std::future::pending::<()>().await;
        },
        move || {
            Box::pin(async move {
                let _ = draining.send(());
                let _ = released.await;
            })
        },
    );
    started.await.unwrap();
    let (continuation, continued) = tokio::sync::oneshot::channel();
    let (release_transaction, released_transaction) = tokio::sync::oneshot::channel();
    drop(
        loops
            .spawn_transaction(async move {
                invocation.await.unwrap();
                continuation.send(()).unwrap();
                released_transaction.await.unwrap();
            })
            .unwrap(),
    );
    filesystems.track_shutdown(&shutdown, loops, snapshots);
    shutdown.cancel();
    drain_started.await.unwrap();
    let waiting = shutdown.wait_for_tracked(std::time::Duration::from_secs(10));
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    assert!(root.path().join(".scratch").is_dir());
    assert!(root.path().join(".initial-files").is_dir());
    release.send(()).unwrap();
    continued.await.unwrap();
    assert!(futures::poll!(&mut waiting).is_pending());
    assert!(root.path().join(".scratch").is_dir());
    assert!(root.path().join(".initial-files").is_dir());
    release_transaction.send(()).unwrap();
    assert!(waiting.await);
    assert!(!root.path().join(".scratch").exists());
    assert!(!root.path().join(".initial-files").exists());
}

#[test]
#[test_r::timeout("10s")]
async fn failed_bootstrap_drops_run_details_and_releases_cleanup_owners() {
    let root = tempfile::tempdir().unwrap();
    let shutdown = services::shutdown::Shutdown::new();
    let (filesystems, snapshots) = directory_cleanup_services(root.path(), &shutdown).await;
    let released = Arc::downgrade(&filesystems);
    let loops = InvocationLoops::new(shutdown.token());
    let failed: anyhow::Result<RunDetails> = {
        let _run_details = RunDetails {
            http_port: 0,
            grpc_port: 0,
            _epoch: EpochTicker::start(std::time::Duration::from_secs(60), || {}),
            shutdown: shutdown.clone(),
            leak_detector: std::sync::Weak::new(),
            invocation_loops: loops.clone(),
        };
        filesystems.track_shutdown(&shutdown, loops, snapshots);
        drop(filesystems);
        Err(anyhow!("server bind failed"))
    };
    assert!(failed.is_err());
    assert!(shutdown.token().is_cancelled());
    shutdown.join_tracked().await;
    assert!(released.upgrade().is_none());
    assert!(!root.path().join(".scratch").exists());
    assert!(!root.path().join(".initial-files").exists());
}

/// The snapshot service gets the storage mode of the agent filesystems: on storage without
/// copy-on-write copies it refuses enabled snapshots.
#[test]
async fn the_snapshot_service_refuses_enabled_snapshots_on_storage_without_copy_on_write() {
    let root = tempfile::tempdir().unwrap();
    let key: Box<str> = "00".repeat(64).into_boxed_str();
    let mut golem_config = GolemConfig::default();
    golem_config.filesystem_storage.mode = FilesystemStorageMode::Directory {
        root: root.path().into(),
    };
    golem_config.filesystem_snapshots =
        services::golem_config::FilesystemSnapshotsConfig::Enabled(Box::new(
            services::golem_config::FilesystemSnapshotStoreConfig::new(
                &key,
                std::time::Duration::from_secs(60),
                1,
                1,
            )
            .unwrap(),
        ));
    let shutdown = services::shutdown::Shutdown::new();
    let active_agents = Arc::new(
        ActiveAgents::<Context>::new(
            &golem_config.active_agents,
            &golem_config.memory,
            &golem_config.filesystem_storage,
            in_memory_initial_files_service(),
            &golem_config.agent_status_flush,
            shutdown.token(),
        )
        .await
        .unwrap(),
    );

    let bound = bind_agent_filesystem_snapshots(
        &golem_config,
        None,
        Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new()),
        &active_agents,
        &shutdown,
    );

    let error = bound
        .err()
        .expect("enabled snapshots on storage without copy-on-write must be refused");
    assert!(
            format!("{error:#}").contains(
                "filesystem snapshots require storage with copy-on-write copies (XFS with reflink, or Apfs for local development)"
            ),
            "{error:#}"
        );
    shutdown.token().cancel();
}
