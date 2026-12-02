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

use crate::Tracing;
use crate::durability::{
    assert_snapshot_declined, assert_snapshot_recovery_failed, assert_snapshot_recovery_loaded,
};
use async_lock::Mutex;
use axum::Router;
use axum::routing::post;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use golem_common::base_model::oplog::PublicUpdateDescription;
use golem_common::model::agent::{
    AgentUpdateMode, ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget, UpdateRecord,
};
use golem_common::model::component::{ComponentDto, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    DurableFunctionType, OplogEntry, OplogErrorKind, OplogIndex, PublicAgentInvocation,
    PublicOplogEntry, UpdateFailureClass,
};
use golem_common::model::{AgentEvent, AgentStatus, OwnedAgentId, ScanCursor, Timestamp};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::oplog_shape::assert_settled_oplog;
use golem_test_framework::dsl::{TestDsl, update_counts};

use golem_common::model::account::AccountId;
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::replayable_stream::ErasedReplayableStream;
use golem_service_base::storage::blob::{
    BlobMetadata, BlobMissingError, BlobRangeStream, BlobRefusal, BlobRefusedError, BlobStorage,
    BlobStorageBackend, BlobStorageNamespace, ExistsResult, ListedBlob, NormalizedBlobPath,
    PutIfAbsent,
};
use golem_test_framework::model::IFSEntry;
use golem_worker_executor::filesystem_snapshot_testing::{
    TestFilesystemSnapshotStore, with_snapshot_store,
};
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::golem_config::{
    FilesystemSnapshotUploadConfig, OplogConfig, SnapshotPolicy,
};
use golem_worker_executor::services::key_value::KeyValueService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start, start_customized, start_with_overrides,
    start_with_snapshot_policy,
};
use http::StatusCode;
use log::info;
use pretty_assertions::{assert_eq, assert_ne};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::spawn;
use tokio::task::JoinHandle;
use tracing::{Instrument, debug};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("snapshot_decline")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v2")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_update_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

pub struct F1Blocker {
    pub value: u64,
    pub reached: tokio::sync::oneshot::Sender<()>,
    pub resume: tokio::sync::oneshot::Receiver<()>,
}

pub struct F1Control {
    reached: Option<tokio::sync::oneshot::Receiver<()>>,
    resume: tokio::sync::oneshot::Sender<()>,
}

impl F1Control {
    pub async fn await_reached(&mut self) {
        self.reached.take().unwrap().await.unwrap();
        debug!("F1 control reached blocking point");
    }

    pub fn resume(self) {
        let _ = self.resume.send(());
        debug!("F1 control resumed from blocking point");
    }
}

pub struct TestHttpServer {
    handle: JoinHandle<()>,
    f1_blocker: Arc<Mutex<Option<F1Blocker>>>,
    port: u16,
}

impl TestHttpServer {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();

        let port = listener.local_addr().unwrap().port();

        let f1_blocker = Arc::new(Mutex::new(None::<F1Blocker>));
        let f1_blocker_clone = f1_blocker.clone();

        let handle = spawn(async move {
            let route = Router::new().route(
                "/f1",
                post(move |body: Bytes| {
                    async move {
                        let body: u64 = String::from_utf8(body.to_vec()).unwrap().parse().unwrap();
                        debug!("f1: {}", body);

                        let mut guard = f1_blocker_clone.lock().await;
                        if let Some(blocker) = &*guard
                            && blocker.value == body
                        {
                            let F1Blocker {
                                reached, resume, ..
                            } = guard.take().unwrap();
                            debug!("Reached f1 blocking point");
                            reached.send(()).unwrap();
                            debug!("Awaiting resume at f1 blocking point");
                            resume.await.unwrap();
                            debug!("Resuming from f1 blocking point");
                        }

                        StatusCode::OK
                    }
                    .in_current_span()
                }),
            );

            axum::serve(listener, route).await.unwrap();
        });
        Self {
            handle,
            f1_blocker,
            port,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn abort(&self) {
        self.handle.abort()
    }

    pub async fn f1_control(&mut self, value: u64) -> F1Control {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let blocker = F1Blocker {
            value,
            reached: reached_tx,
            resume: resume_rx,
        };
        let mut guard = self.f1_blocker.lock().await;
        *guard = Some(blocker);
        F1Control {
            reached: Some(reached_rx),
            resume: resume_tx,
        }
    }
}

/// The files of the agent of a snapshot-assisted update test.
#[derive(Clone)]
enum AgentFiles {
    /// The agent writes no file, and the executor keeps no filesystem snapshots.
    Untouched,
    /// The agent writes files before and after the selected snapshot record, and the executor
    /// keeps filesystem snapshots in the store.
    Snapshotted(TestFilesystemSnapshotStore),
}

impl AgentFiles {
    fn snapshotted(&self) -> bool {
        matches!(self, Self::Snapshotted(_))
    }

    /// Rejects the snapshot record after the last start of `method` when the agent writes files,
    /// as a start that could not load it does, so no update selects it.
    async fn reject_record_after(
        &self,
        executor: &TestWorkerExecutor,
        worker_id: &OwnedAgentId,
        method: &str,
    ) -> anyhow::Result<()> {
        if self.snapshotted() {
            let after = last_start_of(executor, worker_id, method).await?;
            let record = wait_for_snapshot_after(executor, worker_id, after).await?;
            executor
                .reject_automatic_snapshots(&worker_id.agent_id, [record])
                .await?;
        }
        Ok(())
    }

    /// The overrides of an executor with the snapshot policy `policy`.
    fn overrides(&self, policy: SnapshotPolicy) -> TestExecutorOverrides {
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = policy.clone();
            })),
            filesystem_snapshot_store: match self {
                Self::Untouched => None,
                Self::Snapshotted(store) => {
                    Some((store.clone(), FilesystemSnapshotUploadConfig::default()))
                }
            },
            ..Default::default()
        }
    }

    async fn start(
        &self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        policy: SnapshotPolicy,
    ) -> anyhow::Result<TestWorkerExecutor> {
        start_with_overrides(deps, context, self.overrides(policy)).await
    }

    async fn start_with_local_resume(
        &self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        policy: SnapshotPolicy,
    ) -> anyhow::Result<TestWorkerExecutor> {
        crate::fork::start_with_local_resume_and(deps, context, self.overrides(policy)).await
    }

    /// Writes the file `path` with `path` as its content, when the agent writes files.
    async fn write(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        agent_id: &golem_common::model::agent::ParsedAgentKey,
        path: &str,
    ) -> anyhow::Result<()> {
        if self.snapshotted() {
            executor
                .invoke_and_await_agent(
                    component,
                    agent_id,
                    "write_file",
                    data_value!(path.to_string(), path.to_string()),
                )
                .await?;
        }
        Ok(())
    }

    /// Checks that the agent holds each file of `paths` with its path as its content, when the
    /// agent writes files.
    async fn assert_files(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        agent_id: &OwnedAgentId,
        paths: &[&str],
    ) -> anyhow::Result<()> {
        if self.snapshotted() {
            let read = futures::stream::iter(paths)
                .then(|path| async move {
                    crate::agent::invoke_and_await_agent_by_id(
                        executor,
                        component,
                        agent_id,
                        None,
                        "read_file",
                        data_value!(path.to_string()),
                    )
                    .await?
                    .into_typed::<Option<String>>()
                })
                .try_collect::<Vec<_>>()
                .await?;
            assert_eq!(
                read,
                paths
                    .iter()
                    .map(|path| Some(path.to_string()))
                    .collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    /// The snapshot record that a snapshot-assisted update selects: the first one after
    /// `untouched_after` when the agent writes no file, and the first one after the last start
    /// of `method` when it writes files, as the writes move the records.
    async fn selected_record(
        &self,
        executor: &TestWorkerExecutor,
        worker_id: &OwnedAgentId,
        untouched_after: OplogIndex,
        method: &str,
    ) -> anyhow::Result<OplogIndex> {
        let after = if self.snapshotted() {
            last_start_of(executor, worker_id, method).await?
        } else {
            untouched_after
        };
        wait_for_snapshot_after(executor, worker_id, after).await
    }
}

/// The index of the last start of an invocation of `method`.
async fn last_start_of(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<OplogIndex> {
    executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .rev()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params)
                if matches!(
                    &params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(invoked)
                        if invoked.method_name == method
                ) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("no invocation of {method} started"))
}

pub(crate) async fn wait_for_snapshot_after(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    after: OplogIndex,
) -> anyhow::Result<OplogIndex> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            if let Some(snapshot) = oplog.iter().find(|entry| {
                entry.oplog_index > after && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
            }) {
                break anyhow::Ok(snapshot.oplog_index);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

async fn wait_for_update_counts(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    expected: (usize, usize, usize),
) -> anyhow::Result<golem_common::model::agent::AgentMetadataDto> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let metadata = executor.get_worker_metadata(worker_id).await?;
            if update_counts(&metadata) == expected {
                break anyhow::Ok(metadata);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

#[test]
#[tracing::instrument]
async fn auto_update_on_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();

    let mut control = http_server.f1_control(100).await;
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(50u64))
                .await
        }
        .in_current_span(),
    );

    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    control.resume();
    let mut control2 = http_server.f1_control(110).await;

    control2.await_reached().await;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);
    control2.resume();

    let result = fiber.await??;
    info!("result: {result:?}");

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?; // awaiting a result from f3 to make sure the metadata already contains the updates
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: f1 is interrupted in the middle to update the worker, so it get restarted
    // and eventually finishes with 150. The update is marked as a success.
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0
    assert_eq!(result.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_http_write_layout_updates_keep_indexed_divergence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use anyhow::Context;

    for scenario in [2u8, 0, 1] {
        let uploads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = uploads.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let router = Router::new().route(
            "/writes",
            post(move |body: Bytes| {
                received.lock().unwrap().push(body.to_vec());
                async { "accepted" }
            }),
        );
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        }));
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent = agent_key!("UpdateTest");
        let worker = executor
            .start_agent_with(
                &component.id,
                agent.clone(),
                HashMap::from([("PORT".to_string(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        let status = executor
            .invoke_and_await_agent(&component, &agent, "http_write", data_value!(scenario))
            .await?
            .into_typed::<u16>()?;
        assert_eq!(status, 200);
        let body = if scenario == 1 {
            b"".as_slice()
        } else {
            b"abcd"
        };
        assert_eq!(*uploads.lock().unwrap(), vec![body.to_vec()]);
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let recorded_function = if scenario == 1 {
            "http::types::request::trailers-write"
        } else {
            "http::types::request::contents-write"
        };
        let recorded_index = history
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) if start.function_name == recorded_function => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .expect("the source must record its write");
        let target = executor
            .update_component(&component.id, "it_agent_update_v2_release")
            .await?;
        executor
            .auto_update_worker(&worker, target.revision, false)
            .await?;
        let succeeds = scenario == 2;
        let metadata = wait_for_update_counts(
            &executor,
            &worker,
            if succeeds { (0, 1, 0) } else { (0, 0, 1) },
        )
        .await
        .with_context(|| format!("HTTP write update scenario {scenario} must settle"))?;
        assert_eq!(
            metadata.component_revision,
            if succeeds {
                target.revision
            } else {
                component.revision
            }
        );
        let failure = metadata.updates.iter().find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        });
        if let Some(failure) = failure {
            assert_eq!(failure.failure_class, UpdateFailureClass::Divergence);
            let divergence = failure.divergence.as_ref().expect("indexed divergence");
            assert_eq!(divergence.oplog_index, recorded_index);
            assert_ne!(divergence.expected, divergence.actual);
            if scenario == 0 {
                assert!(divergence.expected.to_string().contains("offered 4"));
                assert!(divergence.actual.to_string().contains("offered 2"));
            } else {
                assert!(divergence.expected.to_string().contains("trailers-write"));
                assert!(divergence.actual.to_string().contains("contents-write"));
            }
        }
        assert_eq!(*uploads.lock().unwrap(), vec![body.to_vec()]);
        drop(executor);
        let executor = start(deps, &context).await?;
        let recovered = executor.get_worker_metadata(&worker).await?;
        assert_eq!(update_counts(&recovered), update_counts(&metadata));
        assert_eq!(recovered.component_revision, metadata.component_revision);
        let recovered_failure = recovered.updates.iter().find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        });
        assert_eq!(
            recovered_failure.map(|failure| (&failure.failure_class, &failure.divergence)),
            failure.map(|failure| (&failure.failure_class, &failure.divergence))
        );
        let status = executor
            .invoke_and_await_agent(&component, &agent, "http_write", data_value!(scenario))
            .await?
            .into_typed::<u16>()?;
        assert_eq!(status, 200);
        assert_eq!(*uploads.lock().unwrap(), vec![body.to_vec(), body.to_vec()]);
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn incompatible_http_timeout_update_rejects_and_recovers_queued_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_update_effect")] baseline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/message", listener.local_addr()?);
    let router = Router::new().route(
        "/message",
        post(move || {
            let observed = observed.clone();
            async move {
                let count = observed.fetch_add(1, Ordering::SeqCst) + 1;
                format!("response-{count}")
            }
        }),
    );
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    }));
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, baseline)
        .store()
        .await?;
    let id = agent_key!("HttpUpdateProbe", "http-history");
    let worker = executor.start_agent(&component.id, id.clone()).await?;
    let result = executor
        .invoke_and_await_agent(&component, &id, "run", data_value!(url.clone()))
        .await?;
    assert_eq!(result.into_typed::<String>()?, "response-1");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let control_id = agent_key!("HttpUpdateProbe", "no-http-history");
    let control = executor
        .start_agent(&component.id, control_id.clone())
        .await?;
    let updated = executor
        .update_component(&component.id, "golem_it_http_update_effect_timeout")
        .await?;
    executor
        .auto_update_worker(&control, updated.revision, false)
        .await?;
    let result = executor
        .invoke_and_await_agent(&component, &control_id, "ping", data_value!())
        .await?;
    assert_eq!(result.into_typed::<String>()?, "timeout");
    assert_eq!(
        update_counts(&executor.get_worker_metadata(&control).await?),
        (0, 1, 0)
    );

    let (fetch_entered, release_fetch) = outage.gate_component(updated.revision);
    executor
        .auto_update_worker(&worker, updated.revision, false)
        .await?;
    fetch_entered.await?;
    let ping_key = golem_common::model::IdempotencyKey::fresh();
    let stored_ping_key = executor
        .external_invocation_key(&worker.agent_id, &ping_key, "ping")
        .await?;
    let mut result_wait = crate::invocation_waits::result_wait(&worker.agent_id, &stored_ping_key);
    let ping = {
        let executor = executor.clone();
        let component = component.clone();
        let id = id.clone();
        let key = ping_key.clone();
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &id, &key, "ping", data_value!())
                .await
        }))
    };
    result_wait.entered().await?;
    let queued = executor.get_worker_metadata(&worker).await?;
    assert_eq!(queued.pending_invocation_count, 1);
    assert_eq!(update_counts(&queued), (1, 0, 0));
    release_fetch.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(20), ping).await???;
    assert_eq!(result.into_typed::<String>()?, "baseline");
    let metadata = executor.get_worker_metadata(&worker).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.pending_invocation_count, 0);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    assert!(metadata.updates.iter().any(|update| matches!(update,
        UpdateRecord::FailedUpdate(update) if update.details.as_deref().is_some_and(|details|
            details.starts_with("UPDATE_REPLAY_FAILED:")))));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    drop(executor);

    let executor = start(deps, &context).await?;
    let result = executor
        .invoke_and_await_agent(&component, &id, "ping", data_value!())
        .await?;
    assert_eq!(result.into_typed::<String>()?, "baseline");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "completed replay must not repeat HTTP"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let queued_ping = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(params)
                if matches!(&params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == stored_ping_key) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the ping must be durably queued");
    let pending_update = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update must be enqueued")
        .oplog_index;
    let failed_update = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
        .expect("the update must be rejected")
        .oplog_index;
    assert!(pending_update < queued_ping && queued_ping < failed_update);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
        1
    );
    for (method_name, expected_completions) in [("run", 1), ("ping", 2)] {
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationFinished(finished)
                        if finished.method_name.as_deref() == Some(method_name)))
                .count(),
            expected_completions,
            "unexpected completion count for {method_name}"
        );
    }
    let fresh = executor
        .invoke_and_await_agent(&component, &id, "run", data_value!(url))
        .await?;
    assert_eq!(fresh.into_typed::<String>()?, "response-2");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_promotes_snapshot_from_previous_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);

    // Invocation completion does not wait for its queued automatic snapshot.
    let invocation_start = last_start_of(&executor, &worker_id, "loaded_snapshot_revision").await?;
    wait_for_snapshot_after(&executor, &worker_id, invocation_start).await?;

    let snapshots_before_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();
    assert!(snapshots_before_update > 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let snapshots_after_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();
    assert_eq!(snapshots_after_update, snapshots_before_update);

    drop(executor);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let loaded_snapshot_revision = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(loaded_snapshot_revision.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_after_auto_update_recovers_with_updated_component_context(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let revision_before_snapshot = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(revision_before_snapshot.into_typed::<u32>()?, 2);

    // Automatic snapshot creation is queued after the invocation result is published.
    let invocation_start = last_start_of(&executor, &worker_id, "revision_two_only").await?;
    wait_for_snapshot_after(&executor, &worker_id, invocation_start).await?;

    drop(executor);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;
    let mut events = executor.capture_output(&worker_id).await?;

    let revision = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let loaded_snapshot_revision = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(revision.into_typed::<u32>()?, 2);
    assert_eq!(loaded_snapshot_revision.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_assisted_update_skips_pre_snapshot_history_and_replays_in_flight_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    skips_pre_snapshot_history_and_replays_in_flight_tail(
        last_unique_id,
        deps,
        agent_update_v1,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_update_with_filesystem_snapshots_skips_pre_snapshot_history_and_keeps_the_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        skips_pre_snapshot_history_and_replays_in_flight_tail(
            last_unique_id,
            deps,
            agent_update_v1,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

async fn skips_pre_snapshot_history_and_replays_in_flight_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = files
        .start_with_local_resume(
            deps,
            &context,
            SnapshotPolicy::EveryNInvocation { count: 2 },
        )
        .await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 1);
    let untouched_snapshot = if files.snapshotted() {
        None
    } else {
        Some(wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?)
    };
    let post_snapshot = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(post_snapshot.into_typed::<u32>()?, 7);
    let snapshot_index = match untouched_snapshot {
        Some(snapshot_index) => snapshot_index,
        None => {
            files
                .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
                .await?
        }
    };
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;
    if files.snapshotted() {
        assert!(snapshot_index < last_start_of(&executor, &worker_id, "write_file").await?);
    }
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    let mut control = http_server.f1_control(900).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "blocking_stable",
                    data_value!(900u64),
                )
                .await
        }
        .in_current_span(),
    );
    control.await_reached().await;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let pending_index = executor
        .get_oplog(&worker_id, snapshot_index.next())
        .await?
        .into_iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)).then_some(entry.oplog_index)
        })
        .expect("assisted update must append PendingUpdate before source work completes");

    assert!(!invocation.is_finished());
    control.resume();
    assert_eq!(invocation.await??.into_typed::<u32>()?, 111);
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params)
                if matches!(
                    &params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "blocking_stable"
                ) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("blocking agent invocation must have a start");
    let success_index = oplog
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_))
                .then_some(entry.oplog_index)
        })
        .expect("assisted update must record SuccessfulUpdate");
    let invocation_end = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params)
                if params.method_name.as_deref() == Some("blocking_stable") =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("blocking invocation must finish after the update handoff");
    assert!(
        invocation_start < pending_index
            && pending_index < success_index
            && success_index < invocation_end,
        "blocking invocation must span P and finish only after U: start={invocation_start}, P={pending_index}, U={success_index}, end={invocation_end}"
    );
    drop(executor);

    let executor = files
        .start_with_local_resume(
            deps,
            &context,
            SnapshotPolicy::EveryNInvocation { count: 2 },
        )
        .await?;
    let loaded = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(loaded.into_typed::<u32>()?, 1);
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(accumulated.into_typed::<u32>()?, 111);

    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let success = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("assisted update must record a successful terminal outcome");
    assert_eq!(success.mode, AgentUpdateMode::Automatic);
    let details = success
        .snapshot_assisted_details
        .as_ref()
        .expect("assisted success must expose snapshot provenance");
    assert_eq!(details.snapshot_index, snapshot_index);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            .count(),
        1
    );
    assert!(!oplog.iter().any(|entry| matches!(
        entry.entry,
        PublicOplogEntry::FailedUpdate(_) | PublicOplogEntry::Error(_)
    )));

    let fork = executor.fork_worker(&worker_id, success_index).await?;
    let fork_value = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &fork,
        None,
        "accumulated_value",
        data_value!(),
    )
    .await?;
    assert_eq!(fork_value.into_typed::<u32>()?, 111);
    files
        .assert_files(&executor, &component, &fork, &["/before.txt", "/tail.txt"])
        .await?;

    let later_snapshot = wait_for_snapshot_after(&executor, &worker_id, success_index).await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, later_snapshot)
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let mut events = executor.capture_output(&worker_id).await?;
    let recovered = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(recovered.into_typed::<u32>()?, 111);
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut rejected_later_snapshot = false;
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoveryFailed {
                    snapshot_index,
                    error,
                    ..
                }) if snapshot_index == later_snapshot => {
                    assert!(error.contains("Snapshot is empty"), "{error}");
                    rejected_later_snapshot = true;
                }
                Ok(AgentEvent::SnapshotRecoverySucceeded {
                    snapshot_index: recovered_index,
                    ..
                }) if rejected_later_snapshot && recovered_index == snapshot_index => break,
                _ => {}
            }
        }
        assert!(rejected_later_snapshot);
    })
    .await?;
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
            &["/before.txt", "/tail.txt"],
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();
    Ok(())
}

#[derive(Default)]
pub(crate) struct SaveHookCardService {
    revoked: std::sync::Mutex<HashSet<golem_common::model::card::CardId>>,
    pub(crate) revoke_calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl golem_worker_executor::services::card::CardService for SaveHookCardService {
    async fn record_revoked_cards(&self, ids: &[golem_common::model::card::CardId]) {
        self.revoked.lock().unwrap().extend(ids);
    }

    async fn create_runtime_card(
        &self,
        card: golem_common::model::card::StoredCard,
        provenance: golem_common::model::card::CardManagedByRuntimeDerived,
    ) -> Result<golem_worker_executor::services::card::RuntimeCardCreation, WorkerExecutorError>
    {
        golem_worker_executor_test_utils::TestCardService
            .create_runtime_card(card, provenance)
            .await
    }

    async fn check_cards(
        &self,
        ids: Vec<golem_common::model::card::CardId>,
    ) -> Result<
        HashMap<
            golem_common::model::card::CardId,
            golem_worker_executor::services::card::CardState,
        >,
        WorkerExecutorError,
    > {
        use golem_worker_executor::services::card::CardState;
        let mut states = golem_worker_executor_test_utils::TestCardService
            .check_cards(ids)
            .await?;
        for (id, state) in &mut states {
            if self.revoked.lock().unwrap().contains(id) {
                *state = CardState::Revoked;
            }
        }
        Ok(states)
    }

    async fn live_ancestor_ids_including_self(
        &self,
        card: &golem_common::model::card::StoredCard,
    ) -> Result<Vec<golem_common::model::card::CardId>, WorkerExecutorError> {
        Ok(std::iter::once(card.card_id())
            .chain(card.parent_ids().iter().copied())
            .collect())
    }

    async fn revoke_card(
        &self,
        id: golem_common::model::card::CardId,
    ) -> Result<golem_worker_executor::services::card::CardRevokeResult, WorkerExecutorError> {
        self.revoke_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(self.revoked.lock().unwrap().insert(id));
        Ok(golem_worker_executor::services::card::CardRevokeResult::Revoked(vec![id]))
    }
}

#[test]
#[timeout("120s")]
async fn gol838_save_hook_mutations_publish_owner_wallet_before_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::card::{
        Card, CardId, CardManagedByRuntimeDerived, PolymorphicPermissionPattern, StoredCard,
        parse_permission_fields, parse_polymorphic_permission,
    };
    use golem_schema::model::CardId as SchemaCardId;
    use golem_worker_executor::services::card::CardService;

    for revoke in [false, true] {
        let context = TestContext::new(last_unique_id);
        let service = Arc::new(SaveHookCardService::default());
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            create_card_service: Some(Arc::new({
                let service = service.clone();
                move || service.clone()
            })),
            // This proves source-side transfer, not target-side delivery.
            wrap_worker_proxy: Some(Arc::new(crate::api::accepting_card_transfer_proxy)),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .update_agent_provision_config("WalletSnapshotProbe", |config| {
                let grants = &mut config.initial_permissions.lower_bound.positive;
                grants.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Config(_)));
                grants.push(
                    parse_polymorphic_permission("config(?agent) @ * : read : control").unwrap(),
                );
                // The save hook revokes the queued card, or installs it into the target.
                let card_verb = if revoke { "revoke" } else { "install" };
                grants.push(
                    parse_polymorphic_permission(&format!("card(*) @ * : {card_verb} : *"))
                        .unwrap(),
                );
            })
            .store()
            .await?;
        let agent = agent_key!("WalletSnapshotProbe", format!("save-hook-{revoke}"));
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let card_id = CardId::new();
        let schema_id = SchemaCardId { uuid: card_id.0 };
        executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id))
            .await?;
        wait_for_snapshot_after(&executor, &worker, OplogIndex::INITIAL).await?;
        let card = StoredCard::Concrete(Card {
            card_id,
            parent_ids: Vec::new(),
            lower_positive: vec![
                parse_permission_fields("config", "*/*/*/*/*", "*", "read", "probe").unwrap(),
            ],
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        });
        service
            .create_runtime_card(
                card.clone(),
                CardManagedByRuntimeDerived {
                    environment_id: context.default_environment_id,
                    agent_id: worker.agent_id,
                    invocation_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                    oplog_index: OplogIndex::INITIAL,
                },
            )
            .await?;
        executor.queue_card_install(&worker.agent_id, card).await?;
        // A transfer reaches only an existing agent, so the target exists before the change.
        let target = if revoke {
            None
        } else {
            Some(
                executor
                    .start_agent(&component.id, agent_key!("WalletSnapshotProbe", "target"))
                    .await?
                    .agent_id,
            )
        };
        executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "arm_snapshot_change",
                data_value!(schema_id, target),
            )
            .await?;
        let before = last_start_of(&executor, &worker, "arm_snapshot_change").await?;
        let snapshot_index = wait_for_snapshot_after(&executor, &worker, before).await?;
        let entries = executor.stored_oplog(&worker.agent_id).await;
        let OplogEntry::Snapshot {
            active_cards,
            wallet_generation,
            ..
        } = &entries[snapshot_index.as_u64() as usize - 1]
        else {
            panic!("expected snapshot")
        };
        assert!(!active_cards.iter().any(|card| card.card_id() == card_id));
        assert_eq!(*wallet_generation, 2);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| match entry {
                    OplogEntry::CardRevokedCascade {
                        revoked_card_ids,
                        local_wallet_generation,
                        ..
                    } if revoke => {
                        assert_eq!(*local_wallet_generation, 2);
                        revoked_card_ids == &[card_id]
                    }
                    OplogEntry::CardTransferStarted {
                        card_id: transferred_card_id,
                        source_wallet_generation,
                        ..
                    } if !revoke => {
                        assert_eq!(*source_wallet_generation, 2);
                        *transferred_card_id == card_id
                    }
                    _ => false,
                })
                .count(),
            1
        );
        let observed = executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id))
            .await?
            .into_typed::<(bool, u64, bool, bool)>()?;
        assert_eq!(observed, (false, 2, true, true));
        let observed_start = last_start_of(&executor, &worker, "observe").await?;
        wait_for_snapshot_after(&executor, &worker, observed_start).await?;
        executor.shutdown_and_wait_for_invocation_loops().await?;
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let mut events = executor.capture_output(&worker).await?;
        let recovered = executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id))
            .await?
            .into_typed::<(bool, u64, bool, bool)>()?;
        assert_eq!(recovered, (false, 2, true, true));
        assert_snapshot_recovery_loaded(&mut events).await;
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn gol838_primary_reconstruction_retains_cancelled_accessor_preparation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] _agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent::AgentConfigSource;
    use golem_common::model::card::parse_polymorphic_permission;
    use golem_common::model::{IdempotencyKey, PromiseId};
    use golem_test_framework::dsl::stdout_event_matching;
    use golem_worker_executor_test_utils::ReplayAdmissionStage;

    const PROMISE: &str = "golem::api::get_promise_result";
    const CLOCK: &str = "clocks::monotonic-clock::wait-until";
    const CONFIG: &str = "golem::agent::get_config_value";
    for fail_metadata in [false, true] {
        let context = TestContext::new(last_unique_id);
        let outage = Arc::new(Outage::default());
        let wrapped_outage = outage.clone();
        let overrides = TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapped_outage.clone(),
                })
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let component =
            executor
                .component_dep(&context.default_environment_id, agent_update_v1)
                .update_agent_provision_config("WalletReplayProbe", |config| {
                    config.initial_permissions.lower_bound.positive.push(
                        parse_polymorphic_permission("config(?agent) @ * : read : *").unwrap(),
                    );
                    config.initial_permissions.lower_bound.negative.push(
                        parse_polymorphic_permission("secret(?env) @ * : hold : probe").unwrap(),
                    );
                })
                .store()
                .await?;
        let agent = agent_key!("WalletReplayProbe", "primary-preparation-cancellation");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        let promise = executor
            .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let key = IdempotencyKey::fresh();
        let params = data_value!(promise);
        let mut end = executor.gate_next_call_end(&worker_id.agent_id, true).await;
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "cancel_then_read_config",
                params.clone(),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(10), end.entered()).await?;
        let clock_start = end.start_index();
        let invocation_start = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                executor.commit_oplog(&worker_id.agent_id).await?;
                let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                assert!(entries.iter().any(|entry| entry.oplog_index == clock_start
                    && matches!(&entry.entry, PublicOplogEntry::Start(call) if call.function_name == CLOCK)));
                let promise_start = entries.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(call) if call.function_name == PROMISE => Some(entry.oplog_index),
                    _ => None,
                });
                let invocation_start = entries.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(start) => match &start.invocation {
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == "cancel_then_read_config" => Some(entry.oplog_index),
                        _ => None,
                    },
                    _ => None,
                });
                if let (Some(promise_start), Some(invocation_start)) = (promise_start, invocation_start) {
                    assert!(entries.iter().any(|entry| matches!(&entry.entry,
                        PublicOplogEntry::End(call) if call.start_index == clock_start)));
                    assert!(!entries.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::End(call) => call.start_index == promise_start,
                        PublicOplogEntry::Cancelled(call) => call.start_index == promise_start,
                        PublicOplogEntry::CompletionDelivered(call) => call.start_index == clock_start,
                        PublicOplogEntry::CompletionDiscarded(call) => call.start_index == clock_start,
                        PublicOplogEntry::AgentInvocationFinished(_) => entry.oplog_index > invocation_start,
                        _ => false,
                    }), "the committed cut must retain incomplete A and markerless completed C");
                    break anyhow::Ok(invocation_start);
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        let target = executor
            .update_component(&component.id, "it_agent_update_v2_release")
            .await?;
        for (metadata, source) in [
            (&component.metadata, AgentConfigSource::Local),
            (&target.metadata, AgentConfigSource::Secret),
        ] {
            let agent_type = metadata
                .agent_types
                .iter()
                .find(|agent_type| agent_type.declaration.type_name == agent.agent_type)
                .map(|agent_type| agent_type.declaration.clone())
                .unwrap();
            assert_eq!(
                agent_type
                    .config
                    .iter()
                    .find(|entry| entry.path == ["probe"])
                    .unwrap()
                    .source,
                source
            );
        }
        // Persist the update before restart so background recovery cannot enter source replay
        // and consume the admission gates before the target revision's startup preflight.
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.auto_update_worker(&worker_id, target.revision, false),
        )
        .await??;
        end.abort();
        executor.shutdown_and_wait_for_invocation_loops().await?;
        drop(end);
        drop(executor);

        let (startup_entered, startup_release) = outage.gate_component(target.revision);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        tokio::time::timeout(Duration::from_secs(30), startup_entered).await??;
        let mut a = executor.gate_next_replay_access_admission(
            &worker_id.agent_id,
            PROMISE,
            ReplayAdmissionStage::AfterStart,
        );
        let mut c = executor.gate_next_replay_access_admission(
            &worker_id.agent_id,
            CLOCK,
            ReplayAdmissionStage::AfterStart,
        );
        let mut events = executor.capture_output(&worker_id).await?;
        startup_release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(a.entered(), c.entered());
        })
        .await?;
        // Startup has already fetched its metadata. This gate selects only the update-point
        // preparation in the unfinished guest invocation, not creation of the replacement Store.
        let (metadata_entered, metadata_release) = outage.gate_metadata(target.revision);
        a.release();
        tokio::time::timeout(Duration::from_secs(10), metadata_entered).await??;
        let creations_before = outage.gets.lock().unwrap().clone();
        c.release();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if stdout_event_matching(&event, "wallet-replay-accessor-dropped\n") {
                    return anyhow::Ok(());
                }
            }
            anyhow::bail!("log stream ended before the guest dropped its accessor")
        })
        .await??;
        executor.commit_oplog(&worker_id.agent_id).await?;
        let held = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert!(
            !held.iter().any(|entry| entry.oplog_index > invocation_start
                && matches!(&entry.entry,
            PublicOplogEntry::Start(call) if call.function_name == CONFIG)),
            "the new config decision must wait for retained preparation"
        );
        assert_eq!(
            *outage.gets.lock().unwrap(),
            creations_before,
            "dropping an accessor must not replace its Store"
        );
        if fail_metadata {
            outage.begin(target.revision);
        }
        metadata_release.send(()).unwrap();
        if fail_metadata {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let metadata = executor.get_worker_metadata(&worker_id).await?;
                    if outage.refused() > 0
                        && metadata.last_error_kind == Some(OplogErrorKind::Recovery)
                    {
                        break anyhow::Ok(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            let failed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert!(
                !failed
                    .iter()
                    .any(|entry| entry.oplog_index > invocation_start
                        && matches!(&entry.entry,
                PublicOplogEntry::Start(call) if call.function_name == CONFIG)),
                "metadata failure must not admit a config decision from the stale prefix"
            );
            assert!(!failed.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Invocation
            )));
            outage.end();
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "cancel_then_read_config",
                    params,
                ),
            )
            .await??
            .into_typed::<(String, bool)>()?;
            assert_eq!(
                result,
                ("ConfigValueError::PermissionDenied".to_string(), true)
            );
            let completed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert!(!completed.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Invocation
            )));
            assert_eq!(
                completed
                    .iter()
                    .filter(|entry| matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(call) if call.function_name == PROMISE
                    ))
                    .count(),
                1,
                "recovery reuses the incomplete promise Start"
            );
        } else {
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "cancel_then_read_config",
                    params,
                ),
            )
            .await??
            .into_typed::<(String, bool)>()?;
            assert_eq!(
                result,
                ("ConfigValueError::PermissionDenied".to_string(), true)
            );
            assert_eq!(
                *outage.gets.lock().unwrap(),
                creations_before,
                "the same Store must finish after helping"
            );
            executor.commit_oplog(&worker_id.agent_id).await?;
            let completed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_eq!(
                completed
                    .iter()
                    .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::Start(call) if call.function_name == PROMISE))
                    .count(),
                1,
                "reconstruction reuses the incomplete promise Start"
            );
            assert!(completed.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::CompletionDelivered(call) if call.start_index == clock_start)));
            assert!(
                completed
                    .iter()
                    .any(|entry| entry.oplog_index > invocation_start
                        && matches!(&entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            );
        }
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_without_snapshot_falls_back_to_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let stable = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(stable.into_typed::<u32>()?, 7);
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let success = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("automatic fallback must record a successful terminal outcome");
    assert_eq!(success.mode, AgentUpdateMode::Automatic);
    assert!(success.snapshot_assisted_details.is_none());

    let source = executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(source.into_typed::<u32>()?, 2);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// An interrupt that lands while the start replays the whole history of a pending plain automatic
/// update of an idle agent on its target, with the replay held at the HTTP call of
/// `blocking_stable`. The published status of the agent stays `Idle` during the start, so the
/// interrupt is ignored, and the update completes.
#[test]
#[timeout("120s")]
async fn an_interrupt_during_the_full_replay_of_a_pending_automatic_update_of_an_idle_agent_is_ignored_and_the_update_completes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "blocking_stable",
            data_value!(903u64),
        )
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    let mut replaying = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        "client::send",
        golem_worker_executor_test_utils::ReplayAdmissionStage::BeforeScope,
    );
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    tokio::time::timeout(Duration::from_secs(30), replaying.entered()).await?;
    let interrupt = executor.interrupt(&worker_id);
    let interrupted_while_held = tokio::time::timeout(Duration::from_secs(10), interrupt).await;
    let while_held = executor.get_worker_metadata(&worker_id).await?;
    replaying.release();
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let updated = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let (descriptions, _) = update_entries(&executor, &worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let stable = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?
        .into_typed::<u32>()?;

    assert!(
        matches!(interrupted_while_held, Ok(Ok(()))),
        "{interrupted_while_held:?}"
    );
    assert_eq!(while_held.status, AgentStatus::Idle);
    assert_eq!(update_counts(&while_held), (1, 0, 0));
    assert_eq!(while_held.component_revision, component.revision);
    assert_eq!(updated.status, AgentStatus::Idle);
    assert_eq!(updated.component_revision, target.revision);
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
    );
    assert_eq!(stable, 7);
    http_server.abort();
    Ok(())
}

async fn assert_automatic_update_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    snapshot_policy: SnapshotPolicy,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let expect_snapshot = !matches!(snapshot_policy, SnapshotPolicy::Disabled);
    let executor = start_with_snapshot_policy(deps, &context, snapshot_policy).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let source_value = executor
        .invoke_and_await_agent(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_eq!(source_value.into_typed::<u32>()?, 0);
    if expect_snapshot {
        wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    }

    let target = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let failure = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("mode-changing automatic update must fail");
    assert!(
        failure
            .details
            .as_deref()
            .is_some_and(|details| details.contains("mode Ephemeral"))
    );
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(metadata.last_error, None);
    if expect_snapshot {
        assert!(
            failure.snapshot_assisted_details.as_ref().is_some(),
            "snapshot-assisted mode rejection must preserve selected snapshot provenance"
        );
    } else {
        assert!(failure.snapshot_assisted_details.is_none());
    }
    // The latest revision declares the type ephemeral, so a key no longer names the agent;
    // its ID still reaches the existing durable agent at its original revision.
    let source_value = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &worker_id,
        None,
        "replay_revision",
        data_value!(),
    )
    .await?;
    assert_eq!(source_value.into_typed::<u32>()?, 0);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_full_replay_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_automatic_update_rejects_agent_mode_change(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotPolicy::Disabled,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn automatic_snapshot_assisted_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_automatic_update_rejects_agent_mode_change(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_assisted_replay_mismatch_fails_once_and_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 3 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    for _ in 0..2 {
        let stable = executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
        assert_eq!(stable.into_typed::<u32>()?, 7);
    }
    let snapshot_index =
        wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    let source_value = executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(source_value.into_typed::<u32>()?, 1);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let failure = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("suffix mismatch must record one failed update");
    assert_eq!(failure.mode, AgentUpdateMode::Automatic);
    let details = failure
        .snapshot_assisted_details
        .as_ref()
        .expect("suffix replay failure must expose attempted provenance");
    assert_eq!(details.snapshot_index, snapshot_index);

    let source = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(source.into_typed::<u32>()?, 7);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum SnapshotAssistedSuffixFailure {
    HostCallDivergence,
    Trap,
    Exit,
}

async fn assert_snapshot_assisted_suffix_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: SnapshotAssistedSuffixFailure,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = files
        .start(
            deps,
            &context,
            SnapshotPolicy::EveryNInvocation { count: 2 },
        )
        .await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    // Two writes keep the records where the agent without files has them.
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;
    files
        .write(&executor, &component, &agent_id, "/before-2.txt")
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index = files
        .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
        .await?;
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;

    // An exit is a lifecycle failure, not a failure of the target code.
    let (function, input, expected_cause, expected_class) = match failure {
        SnapshotAssistedSuffixFailure::HostCallDivergence => (
            "suffix_host_value",
            data_value!(),
            "unexpected oplog entry",
            UpdateFailureClass::Divergence,
        ),
        SnapshotAssistedSuffixFailure::Trap => (
            "suffix_trap",
            data_value!(),
            "component trapped",
            UpdateFailureClass::TargetTrap,
        ),
        SnapshotAssistedSuffixFailure::Exit => (
            "suffix_exit",
            data_value!(),
            "exit",
            UpdateFailureClass::Interrupted,
        ),
    };
    let source_result = executor
        .invoke_and_await_agent(&component, &agent_id, function, input)
        .await?;
    assert_eq!(source_result.into_typed::<u32>()?, 7);
    // The record after the tail write and the diverging call is rejected, so the update selects
    // the record before them and replays both.
    files
        .reject_record_after(&executor, &worker_id, function)
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("assisted suffix failure must record FailedUpdate");
    let details = failed
        .details
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        details.contains(expected_cause),
        "unexpected assisted failure: {details}"
    );
    assert_eq!(failed.failure_class, expected_class, "{details}");
    // The target code decides the divergence of an update replay, not the snapshot load.
    assert_eq!(
        failed
            .divergence
            .as_ref()
            .and_then(|divergence| divergence.replay_start.clone()),
        None,
        "{details}"
    );
    assert!(!details.contains("replay started"), "{details}");
    assert_eq!(
        failed
            .snapshot_assisted_details
            .as_ref()
            .map(|details| details.snapshot_index),
        Some(snapshot_index)
    );

    let healthy = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(healthy.into_typed::<u32>()?, 7);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
            &["/before.txt", "/before-2.txt", "/tail.txt"],
        )
        .await?;
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_host_call_divergence_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotAssistedSuffixFailure::HostCallDivergence,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_host_call_divergence_with_filesystem_snapshots_preserves_source_and_its_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        assert_snapshot_assisted_suffix_failure(
            last_unique_id,
            deps,
            agent_update_v1,
            SnapshotAssistedSuffixFailure::HostCallDivergence,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_guest_trap_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotAssistedSuffixFailure::Trap,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_guest_exit_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotAssistedSuffixFailure::Exit,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_schema_rejection_fails_once_and_allows_later_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;

    let rejecting = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, rejecting.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    assert_eq!(failed.component_revision, component.revision);
    let cause = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.as_deref(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        cause.contains("Invalid snapshot - simulating failure"),
        "{cause}"
    );

    let compatible = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, compatible.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, compatible.revision, Duration::from_secs(30))
        .await?;
    let revision = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(revision.into_typed::<u32>()?, 2);
    Ok(())
}

/// A payload of the selected record that does not download once is a transient failure: the
/// frozen attempt runs again with the same record, and the update succeeds without a failed
/// update.
#[test]
#[timeout("120s")]
async fn snapshot_assisted_payload_download_failure_retries_the_same_record(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index =
        wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    executor.fail_snapshot_download_once(&worker_id.agent_id, snapshot_index);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let success = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update succeeds");

    assert_eq!(metadata.component_revision, updated_component.revision);
    assert!(success.snapshot_assisted_details.is_some());
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    Ok(())
}

/// A payload of the selected record that is missing from its store is a lost record: the update
/// fails once with `UPDATE_SNAPSHOT_UNAVAILABLE`, and the agent runs on its source revision.
#[test]
#[timeout("120s")]
async fn snapshot_assisted_missing_payload_fails_the_update_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index =
        wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    executor.lose_snapshot_payload(&worker_id.agent_id, snapshot_index);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update fails");
    let details = failed.details.as_deref().unwrap_or_default();
    assert!(
        details.starts_with("UPDATE_SNAPSHOT_UNAVAILABLE"),
        "{details}"
    );
    assert_eq!(metadata.component_revision, component.revision);
    drop(executor);

    // A fresh start folds the failed update from the oplog: it never selects the lost record
    // again, also where its payload downloads, and replays the whole history.
    let executor = start_customized(
        deps,
        &context,
        None,
        None,
        None,
        None,
        Some(OplogConfig {
            max_payload_size: 0,
            default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
            ..Default::default()
        }),
    )
    .await?;
    let loaded = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    assert_eq!(loaded, 0);
    assert_eq!(metadata.component_revision, component.revision);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_and_manual_update_contracts_remain_distinct(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let strict_context = TestContext::new(last_unique_id);
    let strict = start_with_snapshot_policy(
        deps,
        &strict_context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let strict_component = strict
        .component_dep(&strict_context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let strict_worker = strict
        .start_agent(&strict_component.id, agent_id.clone())
        .await?;
    strict
        .invoke_and_await_agent(
            &strict_component,
            &agent_id,
            "pre_snapshot_value",
            data_value!(),
        )
        .await?;
    wait_for_snapshot_after(&strict, &strict_worker, OplogIndex::INITIAL).await?;
    let strict_target = strict
        .update_component(&strict_component.id, "it_agent_update_v2_release")
        .await?;
    strict
        .auto_update_worker(&strict_worker, strict_target.revision, false)
        .await?;
    let automatic_metadata = wait_for_update_counts(&strict, &strict_worker, (0, 1, 0)).await?;
    assert_eq!(
        automatic_metadata.component_revision,
        strict_target.revision
    );
    let automatic_success = automatic_metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("automatic update must complete");
    assert!(automatic_success.snapshot_assisted_details.is_some());
    drop(strict);

    let manual_context = TestContext::new(last_unique_id);
    let manual = start(deps, &manual_context).await?;
    let mut http_server = TestHttpServer::start().await;
    let manual_component = manual
        .component_dep(&manual_context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let manual_worker = manual
        .start_agent_with(
            &manual_component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    let manual_target = manual
        .update_component(&manual_component.id, "it_agent_update_v2_release")
        .await?;
    let mut control = http_server.f1_control(700).await;
    let manual_clone = manual.clone();
    let component_clone = manual_component.clone();
    let agent_clone = agent_id.clone();
    let invocation = spawn(async move {
        manual_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_clone,
                "blocking_stable",
                data_value!(700u64),
            )
            .await
    });
    control.await_reached().await;
    manual
        .manual_update_worker(&manual_worker, manual_target.revision, false)
        .await?;
    let pending = wait_for_update_counts(&manual, &manual_worker, (1, 0, 0)).await?;
    assert_eq!(pending.component_revision, manual_component.revision);
    assert!(!invocation.is_finished());
    control.resume();
    assert_eq!(invocation.await??.into_typed::<u32>()?, 100);
    manual
        .wait_for_component_revision(
            &manual_worker,
            manual_target.revision,
            Duration::from_secs(30),
        )
        .await?;
    assert_eq!(
        update_counts(&manual.get_worker_metadata(&manual_worker).await?),
        (0, 1, 0)
    );
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn queued_methods_validate_against_the_selected_update_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::caller::Caller;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::{AgentInvocation, InvocationId};
    use golem_common::schema::SchemaValue;
    use golem_worker_executor::worker::ResultOrSubscription;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "revision_one_only", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let mut control = http_server.f1_control(2117).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_clone = agent_id.clone();
    let held = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_clone,
                "blocking_stable",
                data_value!(2117u64),
            )
            .await
    });
    control.await_reached().await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let pending = wait_for_update_counts(&executor, &worker_id, (1, 0, 0)).await?;
    assert_eq!(pending.component_revision, component.revision);

    let invocation = |method_name: &str| AgentInvocation::AgentMethod {
        idempotency_key: InvocationId(uuid::Uuid::new_v4()),
        method_name: method_name.to_string(),
        allow_streams: false,
        input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: Caller::anonymous(),
        scope_card: None,
    };
    let removed = invocation("revision_one_only");
    let added = invocation("revision_two_only");
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    for request in [&removed, &added] {
        assert!(matches!(
            worker.clone().invoke(request.clone()).await?,
            ResultOrSubscription::Pending(_)
        ));
    }
    // Both observations use revision one's read-only policy while the update is
    // pending. Revision two makes the method mutating, so neither caller may
    // borrow the other key's execution result.
    let mut reads = [
        Box::pin(
            worker
                .clone()
                .invoke_and_await(invocation("revision_cache_probe")),
        ),
        Box::pin(
            worker
                .clone()
                .invoke_and_await(invocation("revision_cache_probe")),
        ),
    ];
    for read in &mut reads {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read)
                .await
                .is_err(),
            "a cache miss cannot complete while the gate is held"
        );
    }
    assert!(!held.is_finished());
    control.resume();
    assert_eq!(held.await??.into_typed::<u32>()?, 100);

    assert!(matches!(
        worker.clone().invoke_and_await(removed).await,
        Err(WorkerExecutorError::InvalidRequest { details })
            if details.contains("revision_one_only") && details.contains("not found")
    ));
    let output = worker.clone().invoke_and_await(added).await?;
    assert_eq!(output.component_revision, Some(target.revision));
    assert!(matches!(
        output.result,
        golem_common::model::AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(2)
        }
    ));
    let mut values = Vec::new();
    for read in reads {
        let output = read.await?;
        assert_eq!(output.component_revision, Some(target.revision));
        let golem_common::model::AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(value),
        } = output.result
        else {
            panic!("expected the selected revision's counter result");
        };
        values.push(value);
    }
    values.sort();
    assert_eq!(values, vec![101, 102]);
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
            .await?
            .into_typed::<u32>()?,
        102
    );
    http_server.abort();
    Ok(())
}

/// A repeated trigger with an accepted key is answered by the retained invocation, even after an
/// update removed its method.
#[test]
#[timeout("120s")]
async fn repeated_trigger_after_an_update_keeps_the_retained_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{
        AgentInvocationMode, InvocationFreshnessDisposition, InvocationStart,
    };
    use golem_common::model::{IdempotencyKey, InvocationRequestKey};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let (_, input) = data_value!().into_parts();
    let trigger = |method_name: &str| -> anyhow::Result<InvocationStart> {
        Ok(InvocationStart {
            target: Some(crate::agent::id_target(&worker_id)),
            component_id: Some(component.id.into()),
            method_name: Some(method_name.to_string()),
            input: Some(input.clone().try_into().map_err(anyhow::Error::msg)?),
            mode: AgentInvocationMode::Schedule as i32,
            idempotency_key: Some(key.clone().into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(golem_worker_executor_test_utils::callers::anonymous().into()),
            freshness_disposition: InvocationFreshnessDisposition::MayExist as i32,
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)).into(),
            ),
            ..Default::default()
        })
    };
    let starts = |entries: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        entries
            .iter()
            .filter(|entry| {
                matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(&start.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(call)
                                if call.method_name == "revision_one_only"))
            })
            .count()
    };

    executor
        .invoke_agent_session(trigger("revision_one_only")?)
        .await?;
    // Invocations run in order, so this read returns after the trigger finished.
    executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    // Revision two cannot replay the removed method, so the update restores a snapshot.
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;

    executor
        .invoke_agent_session(trigger("revision_one_only")?)
        .await?;
    assert_eq!(
        starts(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?),
        1,
        "the repeated trigger must not execute the method again"
    );

    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_restart_before_attempt_and_later_update_modes_succeed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    restart_before_attempt_and_later_update_modes_succeed(
        last_unique_id,
        deps,
        agent_update_v1,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_restart_before_attempt_and_later_update_modes_with_filesystem_snapshots_keep_the_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        store.set_save_delay(Duration::from_secs(2));
        restart_before_attempt_and_later_update_modes_succeed(
            last_unique_id,
            deps,
            agent_update_v1,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

async fn restart_before_attempt_and_later_update_modes_succeed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = files.start(deps, &context, policy.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut http_server = TestHttpServer::start().await;
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    // Two writes keep the records where the agent without files has them.
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;
    if files.snapshotted() {
        // An upload still in flight would skip the next periodic snapshot boundary.
        crate::filesystem_snapshots::newest_snapshot_confirmed(&executor, &worker_id).await?;
    }
    files
        .write(&executor, &component, &agent_id, "/before-2.txt")
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index = files
        .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
        .await?;
    if files.snapshotted() {
        crate::filesystem_snapshots::newest_snapshot_confirmed(&executor, &worker_id).await?;
    }
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;

    let mut control = http_server.f1_control(901).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(901u64),
            )
            .await
    });
    control.await_reached().await;
    let executor_clone = executor.clone();
    let worker_id_clone = worker_id.clone();
    let interrupt = spawn(async move { executor_clone.interrupt(&worker_id_clone).await });
    control.resume();
    interrupt.await??;
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let assisted = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    // The strategy entry of this update is written after the restart: it must still name the
    // requester of the admission.
    let assisted_requester = callers::account(AccountId::new());
    let assisted_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Automatic,
            assisted.revision,
            true,
            assisted_requester.clone(),
        )
        .await?;
    let pending = wait_for_update_counts(&executor, &worker_id, (1, 0, 0)).await?;
    assert_eq!(pending.component_revision, component.revision);
    drop(executor);

    let executor = files.start(deps, &context, policy).await?;
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, assisted.revision, Duration::from_secs(30))
        .await?;
    let first_update = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(update_counts(&first_update), (0, 1, 0));
    assert_eq!(
        first_update.updates.iter().find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => update
                .snapshot_assisted_details
                .as_ref()
                .map(|details| details.snapshot_index),
            _ => None,
        }),
        Some(snapshot_index),
        "the update after the restart restores the record before the tail"
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;

    let automatic_without_new_snapshot = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, automatic_without_new_snapshot.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            automatic_without_new_snapshot.revision,
            Duration::from_secs(30),
        )
        .await?;

    let manual = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let manual_requester = callers::account(AccountId::new());
    let manual_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Manual,
            manual.revision,
            false,
            manual_requester.clone(),
        )
        .await?;
    executor
        .wait_for_component_revision(&worker_id, manual.revision, Duration::from_secs(30))
        .await?;
    let before_snapshot = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
    }
    wait_for_snapshot_after(&executor, &worker_id, before_snapshot).await?;

    let assisted_again = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, assisted_again.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, assisted_again.revision, Duration::from_secs(30))
        .await?;
    assert_eq!(
        update_counts(&executor.get_worker_metadata(&worker_id).await?),
        (0, 4, 0)
    );
    // The admission and the strategy entry of the first update, and the queued manual update
    // and its `PendingUpdate`, each name their own requester.
    let requesters = update_requesters(&executor, &worker_id).await?;
    assert_requested_by(&requesters, assisted_attempt, &assisted_requester, 2);
    assert_requested_by(&requesters, manual_attempt, &manual_requester, 2);
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
            &["/before.txt", "/before-2.txt", "/tail.txt"],
        )
        .await?;
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn queued_automatic_targets_select_strategy_when_each_reaches_queue_head(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut http_server = TestHttpServer::start().await;
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    let mut control = http_server.f1_control(902).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(902u64),
            )
            .await
    });
    control.await_reached().await;
    let executor_clone = executor.clone();
    let worker_id_clone = worker_id.clone();
    let interrupt = spawn(async move { executor_clone.interrupt(&worker_id_clone).await });
    control.resume();
    interrupt.await??;
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;

    let revision_two = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let revision_three = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    // Two accounts each queue one update. The executor writes the strategy entry of each when it
    // reaches the head of the queue, with the requester of that update's own admission.
    let first_requester = callers::account(AccountId::new());
    let second_requester = callers::account(AccountId::new());
    let first_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Automatic,
            revision_two.revision,
            true,
            first_requester.clone(),
        )
        .await?;
    let second_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Automatic,
            revision_three.revision,
            true,
            second_requester.clone(),
        )
        .await?;

    let pending = wait_for_update_counts(&executor, &worker_id, (2, 0, 0)).await?;
    assert_eq!(pending.component_revision, component.revision);
    let pending_attempts = pending
        .updates
        .iter()
        .filter_map(|record| match record {
            UpdateRecord::PendingUpdate(update) => update.pending_update_index,
            _ => None,
        })
        .collect::<HashSet<_>>();
    assert_eq!(pending_attempts.len(), 2);

    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, revision_three.revision, Duration::from_secs(30))
        .await?;
    let completed = wait_for_update_counts(&executor, &worker_id, (0, 2, 0)).await?;
    assert_eq!(completed.component_revision, revision_three.revision);
    let successes = completed
        .updates
        .iter()
        .filter_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(successes.len(), 2);
    assert_eq!(successes[0].target_revision, revision_two.revision);
    assert_eq!(successes[1].target_revision, revision_three.revision);
    assert!(successes[0].snapshot_assisted_details.is_some());
    assert!(successes[1].snapshot_assisted_details.is_none());
    assert_eq!(
        successes
            .iter()
            .filter_map(|update| update.pending_update_index)
            .collect::<HashSet<_>>(),
        pending_attempts,
    );
    let requesters = update_requesters(&executor, &worker_id).await?;
    assert_requested_by(&requesters, first_attempt, &first_requester, 2);
    assert_requested_by(&requesters, second_attempt, &second_requester, 2);
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_retries_retained_successful_and_failed_requests(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    revert_retries_retained_successful_and_failed_requests(
        last_unique_id,
        deps,
        agent_update_v1,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_with_filesystem_snapshots_retries_retained_requests_with_the_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        revert_retries_retained_successful_and_failed_requests(
            last_unique_id,
            deps,
            agent_update_v1,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

async fn revert_retries_retained_successful_and_failed_requests(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    files: AgentFiles,
) -> anyhow::Result<()> {
    for succeeds in [true, false] {
        let context = TestContext::new(last_unique_id);
        let executor = files
            .start(
                deps,
                &context,
                SnapshotPolicy::EveryNInvocation { count: 3 },
            )
            .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent_id = agent_key!("SnapshotUpdateTest");
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        // The write takes the place of one invocation, so the records stay where the agent
        // without files has them.
        files
            .write(&executor, &component, &agent_id, "/before.txt")
            .await?;
        let before_record = if files.snapshotted() { 1 } else { 2 };
        futures::stream::iter(0..before_record)
            .then(|_| {
                executor.invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "stable_value",
                    data_value!(),
                )
            })
            .try_collect::<Vec<_>>()
            .await?;
        files
            .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
            .await?;
        files
            .write(&executor, &component, &agent_id, "/tail.txt")
            .await?;
        if !succeeds {
            executor
                .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
                .await?;
        }
        let target = executor
            .update_component(&component.id, "it_agent_update_v2_release")
            .await?;
        executor
            .auto_update_worker(&worker_id, target.revision, false)
            .await?;
        let expected = if succeeds { (0, 1, 0) } else { (0, 0, 1) };
        let first_terminal = wait_for_update_counts(&executor, &worker_id, expected).await?;
        let (attempt_index, assisted_details) = first_terminal
            .updates
            .iter()
            .find_map(|record| match record {
                UpdateRecord::SuccessfulUpdate(update) => Some((
                    update.pending_update_index,
                    update.snapshot_assisted_details.as_ref(),
                )),
                UpdateRecord::FailedUpdate(update) => Some((
                    update.pending_update_index,
                    update.snapshot_assisted_details.as_ref(),
                )),
                UpdateRecord::PendingUpdate(_) => None,
            })
            .map(|(attempt, details)| {
                (
                    attempt.expect("terminal update must retain its admission identity"),
                    details
                        .expect("terminal update must retain assisted provenance")
                        .clone(),
                )
            })
            .expect("update must have a terminal record");
        let pending_entries = executor
            .get_oplog(&worker_id, OplogIndex::INITIAL)
            .await?
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => Some((
                    entry.oplog_index,
                    params.update_attempt_index,
                    params.description.clone(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(pending_entries.len(), 2);
        assert!(matches!(
            pending_entries[0].2,
            PublicUpdateDescription::Automatic(_)
        ));
        assert!(matches!(
            pending_entries[1].2,
            PublicUpdateDescription::SnapshotAssistedAutomatic(_)
        ));
        assert_eq!(pending_entries[0].1, attempt_index);
        assert_eq!(pending_entries[1].1, attempt_index);
        let selection_index = pending_entries[1].0;
        executor
            .revert(
                &worker_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: selection_index,
                }),
            )
            .await?;
        executor.resume(&worker_id, true).await?;
        let retried = wait_for_update_counts(&executor, &worker_id, expected).await?;
        assert_eq!(
            retried.component_revision,
            if succeeds {
                target.revision
            } else {
                component.revision
            }
        );
        let (retried_attempt, retried_details) = retried
            .updates
            .iter()
            .find_map(|record| match record {
                UpdateRecord::SuccessfulUpdate(update) => Some((
                    update.pending_update_index,
                    update.snapshot_assisted_details.as_ref(),
                )),
                UpdateRecord::FailedUpdate(update) => Some((
                    update.pending_update_index,
                    update.snapshot_assisted_details.as_ref(),
                )),
                UpdateRecord::PendingUpdate(_) => None,
            })
            .expect("retried update must have a terminal record");
        assert_eq!(retried_attempt, Some(attempt_index));
        assert_eq!(retried_details, Some(&assisted_details));
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
                .count(),
            2,
            "outcome-only revert must reuse the persisted strategy"
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            0
        );
        files
            .assert_files(
                &executor,
                &component,
                &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
                &["/before.txt", "/tail.txt"],
            )
            .await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum AutomaticSnapshotLoadFailure {
    InvalidEntry,
    PayloadDownload,
}

async fn manual_update_with_periodic_snapshot(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v1: &PrecompiledComponent,
) -> anyhow::Result<(ComponentDto, OwnedAgentId, OplogIndex)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    // The manual snapshot contains v1's marker, even though the new component saves marker 2.
    let restored = executor
        .invoke_and_await_agent(
            &updated_component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored.into_typed::<u32>()?, 1);
    let result = executor
        .invoke_and_await_agent(
            &updated_component,
            &agent_id,
            "revision_two_only",
            data_value!(),
        )
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);

    let snapshot_index = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let update_position = oplog
                .iter()
                .rposition(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
                .unwrap();
            if let Some(snapshot) = oplog[update_position + 1..]
                .iter()
                .find(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            {
                return anyhow::Ok(snapshot.oplog_index);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok((updated_component, worker_id, snapshot_index))
}

#[test]
#[timeout("120s")]
async fn snapshot_only_recovery_reconciles_memory_before_subsequent_growth(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        let files = AgentFiles::Snapshotted(store);
        let context = TestContext::new(last_unique_id);
        let executor = files
            .start(
                deps,
                &context,
                SnapshotPolicy::EveryNInvocation { count: 1 },
            )
            .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent_id = agent_key!("SnapshotUpdateTest");
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;

        // The file survives in the filesystem snapshot, but its transient input allocation does
        // not belong to the application snapshot. Recovery must replace this larger requirement.
        executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "write_file",
                data_value!("/large-input".to_string(), "a".repeat(8 * 1024 * 1024)),
            )
            .await?;
        let write_start = last_start_of(&executor, &worker_id, "write_file").await?;
        let snapshot_index = wait_for_snapshot_after(&executor, &worker_id, write_start).await?;
        let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert!(
            before
                .iter()
                .all(|entry| entry.oplog_index <= snapshot_index
                    || !matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
        let saved = executor
            .get_worker_metadata(&worker_id)
            .await?
            .total_linear_memory_size;
        assert!(saved >= 8 * 1024 * 1024);
        drop(executor);

        // Disable new snapshots so that the second restart exercises the ordinary replay suffix.
        let executor = files
            .start(deps, &context, SnapshotPolicy::Disabled)
            .await?;
        let mut events = executor.capture_output(&worker_id).await?;
        let restored = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "loaded_snapshot_revision",
                data_value!(),
            )
            .await?;
        assert_eq!(restored.into_typed::<u32>()?, 1);
        assert_snapshot_recovery_loaded(&mut events).await;
        let fresh_start = last_start_of(&executor, &worker_id, "loaded_snapshot_revision").await?;
        let recovered = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let baseline = recovered
            .iter()
            .filter(|entry| entry.oplog_index > snapshot_index && entry.oplog_index < fresh_start)
            .rev()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::MemorySizeReconciled(params) => Some(params.bytes),
                _ => None,
            })
            .expect("snapshot reconstruction must persist its allocation before fresh work starts");
        assert!(
            baseline > 0 && baseline < saved,
            "baseline={baseline}, saved={saved}"
        );
        assert_eq!(
            executor
                .get_worker_metadata(&worker_id)
                .await?
                .total_linear_memory_size,
            baseline
        );

        executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "write_file",
                data_value!("/large-input".to_string(), "b".repeat(16 * 1024 * 1024)),
            )
            .await?;
        let grown = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let growth: u64 = grown
            .iter()
            .filter(|entry| entry.oplog_index > fresh_start)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::GrowMemory(params) => Some(params.delta),
                _ => None,
            })
            .sum();
        assert!(
            growth > 0,
            "fresh allocation must record growth after the snapshot baseline"
        );
        assert_eq!(
            executor
                .get_worker_metadata(&worker_id)
                .await?
                .total_linear_memory_size,
            baseline + growth
        );
        drop(executor);

        let executor = files
            .start(deps, &context, SnapshotPolicy::Disabled)
            .await?;
        let mut events = executor.capture_output(&worker_id).await?;
        let restored = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "loaded_snapshot_revision",
                data_value!(),
            )
            .await?;
        assert_eq!(restored.into_typed::<u32>()?, 1);
        assert_snapshot_recovery_loaded(&mut events).await;
        let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let replayed_growth: u64 = replayed
            .iter()
            .filter(|entry| entry.oplog_index > fresh_start)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::GrowMemory(params) => Some(params.delta),
                _ => None,
            })
            .sum();
        assert_eq!(
            replayed_growth, growth,
            "replay must not record additive growth for old work"
        );
        let file = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "read_file",
                data_value!("/large-input".to_string()),
            )
            .await?;
        assert_eq!(
            file.into_typed::<Option<String>>()?,
            Some("b".repeat(16 * 1024 * 1024))
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_valid_tail_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;
    let (component, worker_id, snapshot_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let tail = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(tail.into_typed::<u32>()?, 2);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .unwrap()
            .oplog_index,
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    assert_snapshot_recovery_loaded(&mut events).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_result_divergence_uses_manual_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;
    let (component, worker_id, snapshot_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let tail = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(tail.into_typed::<u32>()?, 1);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .unwrap()
            .oplog_index,
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    let loaded_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return snapshot_index;
                }
                Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                    panic!("The periodic snapshot must load before its result diverges: {error}");
                }
                _ => {}
            }
        }
        panic!("Missing snapshot load success before result divergence");
    })
    .await?;
    assert_eq!(loaded_index, snapshot_index);
    assert!(
        result.is_ok(),
        "Result divergence after snapshot {snapshot_index} must retry the valid manual baseline: {result:?}"
    );
    assert_eq!(result?.into_typed::<u32>()?, 1);
    let failed_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::SnapshotRecoveryFailed {
                snapshot_index,
                error,
                ..
            }) = AgentEvent::try_from(event)
            {
                assert!(error.contains("loaded_snapshot_revision"), "{error}");
                return snapshot_index;
            }
        }
        panic!("Missing periodic snapshot rejection");
    })
    .await?;
    assert_eq!(failed_index, snapshot_index);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

async fn assert_manual_periodic_snapshot_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    newer_snapshot: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor =
        start_customized(deps, &context, None, None, None, None, Some(config.clone())).await?;
    let (component, worker_id, rejected_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, rejected_index)
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    assert_snapshot_recovery_failed(&mut events, "load-snapshot returned error").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::InvocationFinished { function, .. }) = AgentEvent::try_from(event)
                && function == "revision_two_only"
            {
                return;
            }
        }
        panic!("Missing live invocation completion after fallback");
    })
    .await?;

    let expected_snapshot = if newer_snapshot {
        let result = executor
            .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
            .await?;
        assert_eq!(result.into_typed::<u32>()?, 2);
        let new_index = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                if let Some(entry) = oplog.iter().find(|entry| {
                    entry.oplog_index > rejected_index
                        && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
                }) {
                    return anyhow::Ok(entry.oplog_index);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !executor.stop_worker_if_idle(&owned).await? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        Some(new_index)
    } else {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                .unwrap()
                .oplog_index,
            rejected_index
        );
        None
    };
    let executor = if newer_snapshot {
        executor
    } else {
        drop(executor);
        start_customized(deps, &context, None, None, None, None, Some(config)).await?
    };
    let mut events = if newer_snapshot {
        events
    } else {
        drop(events);
        executor.capture_output(&worker_id).await?
    };
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    let selected_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return snapshot_index;
                }
                Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                    panic!("Unexpected recovery failure: {error}")
                }
                _ => {}
            }
        }
        panic!("Missing recovery event");
    })
    .await?;
    match expected_snapshot {
        Some(expected) => assert_eq!(
            selected_index, expected,
            "A newer snapshot must be eligible after successful live execution and unload"
        ),
        None => assert_ne!(
            selected_index, rejected_index,
            "Executor restart selected the rejected periodic snapshot again"
        ),
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_rejection_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_periodic_snapshot_rejection(last_unique_id, deps, agent_update_v1, false).await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_rejection_allows_newer_snapshot_after_unload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_periodic_snapshot_rejection(last_unique_id, deps, agent_update_v1, true).await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_failed_manual_baseline_returns_error_without_looping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
    let (component, worker_id, periodic_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let manual_index = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .unwrap()
        .oplog_index;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, periodic_index)
        .await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, manual_index)
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;

    let mut events = executor.capture_output(&worker_id).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let invocation =
        executor.invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!());
    tokio::pin!(invocation);
    let mut manual_failures = 0;
    let mut periodic_failures = 0;
    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let mut outcome = None;
        loop {
            // Invocation responses and captured events use independent transports.
            if periodic_failures > 0 && manual_failures > 0
                && let Some(result) = outcome.take()
            {
                break result;
            }
            tokio::select! {
                biased;
                event = events.recv() => {
                    let event = event.expect("Recovery event stream ended before both failures arrived");
                    if let Ok(AgentEvent::SnapshotRecoveryFailed { snapshot_index, error, .. }) = AgentEvent::try_from(event) {
                        if snapshot_index == periodic_index {
                            periodic_failures += 1;
                        } else {
                            assert_eq!(snapshot_index, manual_index);
                            manual_failures += 1;
                            assert!(manual_failures <= 1, "Manual baseline {manual_index} was retried after its load failed: {error}");
                        }
                    }
                }
                result = &mut invocation, if outcome.is_none() => outcome = Some(result),
            }
        }
    }).await.expect("Recovery must return the manual snapshot load failure rather than retry forever");
    let error = outcome.expect_err("Both snapshot payloads are invalid");
    let details = format!("{error:#}");
    assert!(details.contains("Snapshot is empty"), "{details}");
    assert!(details.contains(&manual_index.to_string()), "{details}");
    assert!(!details.contains("PreviousInvocationFailed"), "{details}");
    assert_eq!(periodic_failures, 1);
    assert_eq!(manual_failures, 1);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_temporary_download_failure_is_retryable_on_cached_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let (component, worker_id, periodic_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let manual_index = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .unwrap()
        .oplog_index;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, manual_index)
        .await?;
    executor.fail_snapshot_download_once(&worker_id.agent_id, periodic_index);

    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;

    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut events = executor.capture_output(&worker_id).await?;
    let first = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await;
    let details = format!(
        "{:#}",
        first.expect_err("The periodic download and manual snapshot load must both fail")
    );
    assert!(details.contains("Snapshot is empty"), "{details}");
    assert!(details.contains(&manual_index.to_string()), "{details}");
    assert_snapshot_recovery_failed(&mut events, "Failed to download snapshot payload").await;
    assert_snapshot_recovery_failed(&mut events, "load-snapshot returned error").await;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(params)
                    if params.kind == OplogErrorKind::Recovery
            ))
            .count(),
        1,
        "The failed startup must append one durable recovery error"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            .count(),
        0,
        "Recovery must remain unresolved until a startup succeeds"
    );
    assert!(
        executor.worker_is_cached(&owned).await,
        "The second logical startup must reuse the same cached Worker"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // The unavailable periodic snapshot is retryable, but this startup ultimately failed on the
    // invalid manual baseline, so explicitly force the next attempt after fixing that baseline.
    executor.resume(&worker_id, true).await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    let loaded_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return snapshot_index;
                }
                Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                    panic!("The healthy periodic snapshot must be retried: {error}")
                }
                _ => {}
            }
        }
        panic!("Missing snapshot recovery success");
    })
    .await?;
    assert_eq!(loaded_index, periodic_index);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(params)
                    if params.kind == OplogErrorKind::Recovery
            ))
            .count(),
        1,
        "Successful recovery must retain the failure history"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            .count(),
        1,
        "Successful startup must resolve the durable recovery error"
    );
    Ok(())
}

async fn assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: AutomaticSnapshotLoadFailure,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let oplog_config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 1 },
        ..Default::default()
    };
    let executor =
        start_customized(deps, &context, None, None, None, None, Some(oplog_config)).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Complete construction on the original revision before admitting the automatic update.
    let initial_revision = executor
        .invoke_and_await_agent(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_eq!(initial_revision.into_typed::<u32>()?, 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let last_finished = oplog
                .iter()
                .rev()
                .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .expect("The invocation completed")
                .oplog_index;
            if let Some(snapshot) = oplog.iter().find(|entry| {
                entry.oplog_index > last_finished
                    && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
            }) {
                break anyhow::Ok(snapshot.oplog_index);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;

    let expected_error = match failure {
        AutomaticSnapshotLoadFailure::InvalidEntry => {
            // Context initialization reads the snapshot boundary once before recovery loads it.
            executor.return_non_snapshot_after_oplog_reads(&worker_id.agent_id, snapshot_index, 1);
            "Expected Snapshot entry"
        }
        AutomaticSnapshotLoadFailure::PayloadDownload => {
            executor.fail_snapshot_download_once(&worker_id.agent_id, snapshot_index);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    let replay_revision = executor
        .invoke_and_await_agent(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_snapshot_recovery_failed(&mut events, expected_error).await;
    let revision_two_only = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // The start from the promoted record replays its tail with the source revision, as the
    // update attempt did, and moves to the target at the replayed update.
    assert_eq!(replay_revision.into_typed::<u32>()?, 0);
    assert_eq!(revision_two_only.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_invalid_entry_retries_promoted_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        AutomaticSnapshotLoadFailure::InvalidEntry,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_download_failure_retries_promoted_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        AutomaticSnapshotLoadFailure::PayloadDownload,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_does_not_fallback_after_selected_snapshot_is_rejected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let revision_two = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, revision_two.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, revision_two.revision, Duration::from_secs(30))
        .await?;

    let snapshots_before_invocation = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();
    let loaded_manual_snapshot = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(loaded_manual_snapshot.into_typed::<u32>()?, 1);
    let snapshots_after_invocation = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let count = executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
                .count();
            if count > snapshots_before_invocation {
                break Ok::<_, anyhow::Error>(count);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(snapshots_after_invocation, snapshots_before_invocation + 1);

    let revision_four = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, revision_four.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 1, 1)).await?;
    failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update)
                if update.target_revision == revision_four.revision =>
            {
                update.snapshot_assisted_details.as_ref()
            }
            _ => None,
        })
        .expect("selected snapshot rejection must record assisted failure provenance");

    let loaded_snapshot_revision = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // Once Automatic selects the periodic snapshot, target rejection fails that update without
    // falling back to full replay or an older snapshot. The source remains healthy.
    assert_eq!(loaded_snapshot_revision.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, revision_two.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 1));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn failing_auto_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();

    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: we finish executing f1 which returns with 300. Then we try updating, but the
    // updated f1 would return 150 which we detect as a divergence and fail the update. After this
    // f2's original version is executed which returns random u64.
    assert_ne!(result.clone().into_typed::<u64>()?, 150);
    assert_ne!(result.into_typed::<u64>()?, 300);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle_with_non_diverging_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f4", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the f3 function is not changing between the versions, so we can safely
    // update the component and call f4 which only exists in the new version.
    // the current state which is 0
    assert_eq!(result.into_typed::<u64>()?, 11);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn failing_auto_update_on_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();

    let mut control = http_server.f1_control(100).await;
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(20u64))
                .await
        }
        .in_current_span(),
    );

    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    control.resume();
    let mut control2 = http_server.f1_control(110).await;

    control2.await_reached().await;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);
    control2.resume();

    let result = fiber.await??;
    info!("result: {result:?}");

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?; // awaiting a result from f3 to make sure the metadata already contains the updates
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: f1 is interrupted in the middle to update the worker, so it get restarted
    // and tries to get updated, but it fails because f2 was previously executed, and it is
    // diverging from the new version. The update is marked as a failure and the invocation continues
    // with the original version, resulting in 300.
    assert_eq!(result.into_typed::<u64>()?, 300);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // An account requests the update: the queued manual update and its `PendingUpdate` both
    // record it.
    let requester = callers::account(AccountId::new());
    let attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Manual,
            updated_component.revision,
            false,
            requester.clone(),
        )
        .await?;

    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let requesters = update_requesters(&executor, &worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Explanation: we can call 'get' on the updated component that does not exist in previous
    // versions, and it returns the previous global state which has been transferred to it
    // using the v2 component's 'save' function through the v3 component's load function.

    drop(executor);
    http_server.abort();

    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_requested_by(&requesters, attempt, &requester, 2);

    Ok(())
}

/// A stop arriving while a manual update is in flight must not deadlock either side.
///
/// The update is enqueued from the invocation loop, under the worker lifecycle lock, while an
/// interrupt takes the same worker down. The order is forced: the loop is held inside its
/// enqueue, the interrupt is issued against it, then the enqueue is released. Either outcome is
/// legal, a hang is not - and the timeout is the assertion.
#[test]
#[tracing::instrument]
#[timeout(120000)]
async fn a_stop_racing_a_manual_update_never_deadlocks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    // The loop is held inside its enqueue of the update, under the worker lifecycle lock, and
    // the interrupt is issued while it waits there.
    let mut gate = executor
        .gate_next_pending_update_enqueue(&worker_id.agent_id)
        .await;
    let update = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        let revision = updated_component.revision;
        spawn(
            async move {
                executor
                    .manual_update_worker(&worker_id, revision, false)
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::timeout(Duration::from_secs(60), gate.entered())
        .await
        .map_err(|_| anyhow::anyhow!("the loop never reached the update's enqueue"))?;
    let stop = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        spawn(async move { executor.interrupt(&worker_id).await }.in_current_span())
    };
    // The interrupt has to take the worker down while the loop holds the lock; a short wait
    // without a hook for "the stop is waiting on the loop", then the enqueue is released.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(gate);

    let (update, stop) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(update, stop)
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!("a stop racing a manual update deadlocked: neither call came back")
    })?;
    // Either may fail on its own terms - the worker is being stopped - but neither may hang, and
    // the executor has to stay usable afterwards.
    let _ = update?;
    let _ = stop?;

    // The worker is still answerable, and on a revision that is one of the two legal outcomes -
    // the method set differs between them, so the probe is the metadata rather than a call.
    let metadata = tokio::time::timeout(
        Duration::from_secs(60),
        executor.get_worker_metadata(&worker_id),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the agent never answered again after the race"))??;
    assert!(
        metadata.component_revision == updated_component.revision
            || metadata.component_revision == ComponentRevision::INITIAL,
        "the update either landed or did not, but the revision must be one of the two, got {:?}",
        metadata.component_revision
    );
    assert!(
        !matches!(metadata.status, AgentStatus::Failed),
        "a stop racing an update must not fail the agent, got {:?}",
        metadata.status
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_without_save_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    // The save fails, so no `PendingUpdate` exists: the queued manual update alone records the
    // requester.
    let requester = callers::account(AccountId::new());
    let attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Manual,
            updated_component.revision,
            false,
            requester.clone(),
        )
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let requesters = update_requesters(&executor, &worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Explanation: We are trying to update v1 to v3 using snapshots, but v1 does not
    // export a save function, so the update attempt fails and the worker continues running
    // the original version which we can invoke.
    // f3 returns args.len() + env_vars.len(): no args, PORT, and the GOLEM_AGENT_ID,
    // GOLEM_AGENT_KEY, GOLEM_AGENT_TYPE and GOLEM_COMPONENT_REVISION that Golem sets
    assert_eq!(result.into_typed::<u64>()?, 5);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    assert_requested_by(&requesters, attempt, &requester, 1);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_running_followed_by_manual(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component_1 = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component_1.revision
    );

    let updated_component_2 = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component_2.revision
    );

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();

    let mut control = http_server.f1_control(100).await;

    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(20u64))
                .await
        }
        .in_current_span(),
    );

    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component_1.revision, false)
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component_2.revision, false)
        .await?;
    control.resume();

    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);
    control2.resume();

    let result1 = fiber.await??;
    info!("result1: {result1:?}");

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    info!("result2: {result2:?}");

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: f1 is interrupted in the middle to update the worker, so it get restarted
    // and eventually finishes with 150. The update is marked as a success, but immediately
    // it gets updated again to v3 on which we can call the previously non-existent 'get'
    // function to get the same state that was generated by 'v2'.
    assert_eq!(result1.into_typed::<u64>()?, 150);
    assert_eq!(result2.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component_2.revision);
    assert_eq!(update_counts(&metadata), (0, 2, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_with_failing_load(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Explanation: We try to update v2 to v4, but v4's load function always fails. So
    // the component must stay on v2, on which we can invoke f3.
    // f3 returns args.len() + env_vars.len(): no args, PORT, and the GOLEM_AGENT_ID,
    // GOLEM_AGENT_KEY, GOLEM_AGENT_TYPE and GOLEM_COMPONENT_REVISION that Golem sets
    assert_eq!(result.into_typed::<u64>()?, 5);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 1));

    Ok(())
}

/// Starts a resident `SaveFaultAgent` whose save hook asks a local server whether to fail: the
/// server answers with `faults` in order and "ok" after them. Gives the agent, a new revision of
/// its component to update to, and the count of saves that asked the server.
async fn start_save_fault_agent(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    constructor_parameter_echo: &PrecompiledComponent,
    faults: &'static [&'static str],
) -> anyhow::Result<SaveFaultAgent> {
    let saves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let fault_server = spawn({
        let saves = saves.clone();
        async move {
            let route = Router::new().route(
                "/save-fault",
                axum::routing::get(move || {
                    let save = saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move { faults.get(save).copied().unwrap_or("ok") }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
    });

    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(256 * 1024 * 1024);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, constructor_parameter_echo)
        .store()
        .await?;
    let agent_id = agent_key!("SaveFaultAgent", "resident");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "setFaultPort",
            data_value!(port as f64),
        )
        .await?;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
    }
    let target = executor
        .update_component(&component.id, "golem_it_constructor_parameter_echo")
        .await?;
    Ok(SaveFaultAgent {
        executor,
        component,
        agent_id,
        worker_id,
        target_revision: target.revision,
        saves,
        fault_server,
    })
}

struct SaveFaultAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    target_revision: ComponentRevision,
    saves: Arc<std::sync::atomic::AtomicUsize>,
    fault_server: JoinHandle<()>,
}

impl SaveFaultAgent {
    /// Requests a manual update, waits until it fails, and gives the details of the failure.
    async fn failed_update(&self) -> anyhow::Result<String> {
        self.executor
            .manual_update_worker(&self.worker_id, self.target_revision, false)
            .await?;
        let failed = wait_for_update_counts(&self.executor, &self.worker_id, (0, 0, 1)).await?;
        Ok(failed
            .updates
            .iter()
            .find_map(|record| match record {
                UpdateRecord::FailedUpdate(update) => update.details.clone(),
                _ => None,
            })
            .unwrap_or_default())
    }

    /// Requests the manual update again at once and checks that it succeeds with the second save.
    async fn retried_update_succeeds(&self) -> anyhow::Result<()> {
        self.executor
            .manual_update_worker(&self.worker_id, self.target_revision, false)
            .await?;
        let settled = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let metadata = self.executor.get_worker_metadata(&self.worker_id).await?;
                let (pending, successful, failed) = update_counts(&metadata);
                if pending == 0 && successful + failed == 2 {
                    break anyhow::Ok(metadata);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let failures: Vec<_> = settled
            .updates
            .iter()
            .filter_map(|record| match record {
                UpdateRecord::FailedUpdate(update) => update.details.clone(),
                _ => None,
            })
            .collect();
        let saves = self.saves.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            update_counts(&settled),
            (0, 1, 1),
            "{failures:?}, saves: {saves}"
        );
        assert_eq!(settled.component_revision, self.target_revision);
        assert_eq!(saves, 2);

        let count = self
            .executor
            .invoke_and_await_agent(&self.component, &self.agent_id, "get", data_value!())
            .await?;
        assert_eq!(count.into_typed::<f64>()?, 2.0);
        self.executor
            .check_oplog_is_queryable(&self.worker_id)
            .await?;
        self.fault_server.abort();
        Ok(())
    }
}

/// A save hook that runs out of memory fails the manual update. A second manual update requested
/// right after it, with no invocation, interrupt or eviction in between, takes its snapshot and
/// succeeds: the agent restarts with new memory permits, so the save does not run on the instance
/// that trapped.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_manual_update_after_a_save_hook_ran_out_of_memory_succeeds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let agent =
        start_save_fault_agent(deps, &context, constructor_parameter_echo, &["oom"]).await?;
    assert_eq!(
        agent.failed_update().await?,
        "failed to get a snapshot for manual update: Out of memory"
    );
    agent.retried_update_succeeds().await
}

/// A save hook that throws traps the guest (the SDK turns the uncaught error into a panic), and
/// it throws on every save: a restart would not heal it. So the agent keeps its instance after the
/// failed update, and a second update requested right after it fails without running the hook
/// again, as before the out-of-memory restart. The server counts each save that reached the hook.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_manual_update_whose_save_hook_threw_keeps_the_instance(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let agent = start_save_fault_agent(
        deps,
        &context,
        constructor_parameter_echo,
        &["throw", "throw"],
    )
    .await?;
    let failure = agent.failed_update().await?;
    assert!(
        failure.starts_with("failed to get a snapshot for manual update: ")
            && failure.contains("save fault"),
        "{failure}"
    );

    agent
        .executor
        .manual_update_worker(&agent.worker_id, agent.target_revision, false)
        .await?;
    let settled = wait_for_update_counts(&agent.executor, &agent.worker_id, (0, 0, 2)).await?;
    let saves = agent.saves.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(saves, 1, "{:?}", settled.updates);
    assert_ne!(settled.component_revision, agent.target_revision);
    agent.fault_server.abort();
    Ok(())
}

struct SnapshotLoadKeyValueService {
    inner: Arc<dyn KeyValueService>,
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl KeyValueService for SnapshotLoadKeyValueService {
    async fn get(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if bucket == "snapshot-load" {
            self.entered.send(key.clone())?;
            self.release.acquire().await?.forget();
        }
        self.inner.get(environment_id, bucket, key).await
    }

    async fn delete(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<()> {
        self.inner.delete(environment_id, bucket, key).await
    }

    async fn delete_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<()> {
        self.inner.delete_many(environment_id, bucket, keys).await
    }

    async fn exists(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<bool> {
        self.inner.exists(environment_id, bucket, key).await
    }

    async fn get_keys(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.get_keys(environment_id, bucket).await
    }

    async fn get_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.inner.get_many(environment_id, bucket, keys).await
    }

    async fn set(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
        outgoing_value: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.inner
            .set(environment_id, bucket, key, outgoing_value)
            .await
    }

    async fn set_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key_values: Arc<[(String, Vec<u8>)]>,
    ) -> anyhow::Result<()> {
        self.inner
            .set_many(environment_id, bucket, key_values)
            .await
    }
}

/// The update agent of a manual update test, on revision 2 with `f1` called once, so its state is
/// 150. The env variable `snapshot_env` of the agent steers the save of revision 2
/// (`SAVE_SNAPSHOT`) or the load of the target revision 3 (`LOAD_SNAPSHOT`).
async fn manual_update_agent_with_snapshot_env(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v2: &PrecompiledComponent,
    http_server: &TestHttpServer,
    snapshot_env: (&str, &str),
) -> anyhow::Result<(
    ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
    ComponentDto,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([
                ("PORT".to_string(), http_server.port().to_string()),
                (snapshot_env.0.to_string(), snapshot_env.1.to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;
    Ok((component, agent_id, worker_id, target))
}

/// An interrupt during the snapshot load of a manual update leaves the update pending. The load is
/// held at its key-value read while the interrupt arrives. The resume waits until the interrupted
/// start has unloaded the agent: a resume while the agent is still loaded starts nothing. The next
/// start loads the snapshot again, and only that load applies the update.
#[test]
#[timeout("120s")]
async fn an_interrupted_snapshot_load_keeps_a_manual_update_pending_and_the_next_start_loads_it_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (entered, mut loads) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let release_service = release.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_service: Some(Arc::new(move |inner| {
                Arc::new(SnapshotLoadKeyValueService {
                    inner,
                    entered: entered.clone(),
                    release: release_service.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id, target) = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        &http_server,
        ("LOAD_SNAPSHOT", "read-key"),
    )
    .await?;
    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    let owned_agent_id = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    let snapshot_key = before_update.clone().into_typed::<u64>()?.to_string();
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), loads.recv()).await?,
        Some(snapshot_key.clone())
    );
    executor
        .interrupt_loaded_worker(
            &worker_id.agent_id,
            golem_common::model::InterruptKind::Interrupt(
                golem_common::model::Timestamp::now_utc(),
            ),
        )
        .await?;
    release.add_permits(1);
    let interrupted = executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(30),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    executor.resume(&worker_id, false).await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), loads.recv()).await?,
        Some(snapshot_key)
    );
    release.add_permits(1);
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    let updated = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();

    assert_eq!(interrupted.component_revision, component.revision);
    assert_eq!(update_counts(&interrupted), (1, 0, 0));
    assert_eq!(before_update, after_update);
    assert_eq!(updated.component_revision, target.revision);
    assert_eq!(update_counts(&updated), (0, 1, 0));
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
    );
    Ok(())
}

/// A guest exit during the snapshot load of a manual update fails the update with a message that
/// names the exit, and the agent stays on its source revision with its state.
#[test]
#[timeout("120s")]
async fn a_guest_exit_during_the_snapshot_load_fails_a_manual_update_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id, target) = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        &http_server,
        ("LOAD_SNAPSHOT", "exit"),
    )
    .await?;

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let state = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?
        .into_typed::<u64>()?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();

    let (details, class) = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some((
                update.details.clone().unwrap_or_default(),
                update.failure_class,
            )),
            _ => None,
        })
        .expect("the exit must record a failed update");
    assert_eq!(
        details,
        "Manual update failed to load snapshot: the agent exited during the snapshot load"
    );
    assert_eq!(class, UpdateFailureClass::Interrupted);
    assert_eq!(state, 150);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    Ok(())
}

/// A guest exit during the snapshot save of a manual update is a lifecycle event: the update fails
/// with the class `Interrupted`, and the agent stays on its source revision.
#[test]
#[timeout("120s")]
async fn a_guest_exit_during_the_snapshot_save_fails_a_manual_update_as_interrupted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let (component, _agent_id, worker_id, target) = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        &http_server,
        ("SAVE_SNAPSHOT", "exit"),
    )
    .await?;

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    http_server.abort();

    let (details, class) = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some((
                update.details.clone().unwrap_or_default(),
                update.failure_class,
            )),
            _ => None,
        })
        .expect("the exit must record a failed update");
    assert_eq!(
        details,
        "failed to get a snapshot for manual update: it called exit"
    );
    assert_eq!(class, UpdateFailureClass::Interrupted);
    assert_eq!(failed.component_revision, component.revision);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_using_v11(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Explanation: we can call 'get' on the updated component that does not exist in previous
    // versions, and it returns the previous global state which has been transferred to it
    // using the v2 component's 'save' function through the v3 component's load function.

    drop(executor);
    http_server.abort();

    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_using_golem_rust_sdk(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Explanation: we can call 'get' on the updated component that does not exist in previous
    // versions, and it returns the previous global state which has been transferred to it
    // using the v2 component's 'save' function through the v3 component's load function.

    drop(executor);
    http_server.abort();

    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle_to_non_existing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // Now we try to update to version target_version + 1, which does not exist.
    executor
        .auto_update_worker(&worker_id, updated_component.revision.next()?, false)
        .await?;

    // We expect this update to fail, and the component to remain on `target_version` and remain
    // responsible to further invocations:

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0
    assert_eq!(result1.into_typed::<u64>()?, 0);
    assert_eq!(result2.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 1));
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(failed.starts_with("UPDATE_TARGET_NOT_FOUND: "), "{failed}");

    Ok(())
}

/// A component service that cannot give one component revision while it is down.
pub(crate) struct FlakyComponentService {
    pub(crate) inner: Arc<dyn ComponentService>,
    pub(crate) outage: Arc<Outage>,
}

struct ComponentFetchGate {
    revision: ComponentRevision,
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

/// The revision that a [`FlakyComponentService`] cannot give, whether it is down, and how many
/// fetches it refused. A revision whose metadata is lost gives its component, and after that no
/// metadata, as if the revision were deleted between the two fetches. A revision whose metadata
/// is unavailable gives its component, and after that no metadata while the service is down.
#[derive(Default)]
pub(crate) struct Outage {
    revision: std::sync::Mutex<Option<ComponentRevision>>,
    down: std::sync::atomic::AtomicBool,
    refused: std::sync::atomic::AtomicUsize,
    get_failure: std::sync::Mutex<Option<(ComponentRevision, WorkerExecutorError)>>,
    target_gets: std::sync::atomic::AtomicUsize,
    gets: std::sync::Mutex<HashMap<ComponentRevision, usize>>,
    shared_metadata: std::sync::Mutex<
        Vec<(
            ComponentRevision,
            Vec<golem_common::model::component_metadata::LinearMemory>,
        )>,
    >,
    metadata_lost: std::sync::Mutex<Option<ComponentRevision>>,
    metadata_unavailable: std::sync::Mutex<Option<ComponentRevision>>,
    fetched: std::sync::atomic::AtomicBool,
    metadata_gate: std::sync::Mutex<Option<ComponentFetchGate>>,
    component_gate: std::sync::Mutex<Option<ComponentFetchGate>>,
    metadata_fetches: std::sync::Mutex<Vec<ComponentRevision>>,
}

impl Outage {
    fn gate_component(
        &self,
        revision: ComponentRevision,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, receipt) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        assert!(
            self.component_gate
                .lock()
                .unwrap()
                .replace(ComponentFetchGate {
                    revision,
                    entered,
                    release: released,
                })
                .is_none()
        );
        (receipt, release)
    }

    pub(crate) fn gate_metadata(
        &self,
        revision: ComponentRevision,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, receipt) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        assert!(
            self.metadata_gate
                .lock()
                .unwrap()
                .replace(ComponentFetchGate {
                    revision,
                    entered,
                    release: released,
                })
                .is_none()
        );
        (receipt, release)
    }

    pub(crate) fn metadata_fetches(&self) -> Vec<ComponentRevision> {
        self.metadata_fetches.lock().unwrap().clone()
    }

    pub(crate) fn begin(&self, revision: ComponentRevision) {
        *self.revision.lock().unwrap() = Some(revision);
        self.down.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn end(&self) {
        self.down.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn lose_metadata_after_get(&self, revision: ComponentRevision) {
        *self.metadata_lost.lock().unwrap() = Some(revision);
    }

    fn make_metadata_unavailable_after_get(&self, revision: ComponentRevision) {
        *self.metadata_unavailable.lock().unwrap() = Some(revision);
        self.down.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn got(&self, revision: ComponentRevision) {
        if *self.metadata_lost.lock().unwrap() == Some(revision)
            || *self.metadata_unavailable.lock().unwrap() == Some(revision)
        {
            self.fetched
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Fails a fetch of the metadata of the revision after its component was fetched.
    fn check_metadata(
        &self,
        component_id: golem_common::model::component::ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<(), WorkerExecutorError> {
        let lost = revision.is_some()
            && *self.metadata_lost.lock().unwrap() == revision
            && self.fetched.load(std::sync::atomic::Ordering::SeqCst);
        let unavailable = revision.is_some()
            && *self.metadata_unavailable.lock().unwrap() == revision
            && self.fetched.load(std::sync::atomic::Ordering::SeqCst)
            && self.down.load(std::sync::atomic::Ordering::SeqCst);
        if lost {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(WorkerExecutorError::ComponentNotFound { component_id })
        } else if unavailable {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(WorkerExecutorError::ComponentServiceUnavailable {
                component_id,
                component_revision: revision,
                reason: "the component service is down".to_string(),
            })
        } else {
            self.check(component_id, revision)
        }
    }

    /// Fails a fetch of the revision while the service is down.
    fn check(
        &self,
        component_id: golem_common::model::component::ComponentId,
        revision: Option<ComponentRevision>,
    ) -> Result<(), WorkerExecutorError> {
        let affected = revision.is_some() && *self.revision.lock().unwrap() == revision;
        if affected && self.down.load(std::sync::atomic::Ordering::SeqCst) {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(WorkerExecutorError::ComponentServiceUnavailable {
                component_id,
                component_revision: revision,
                reason: "the component service is down".to_string(),
            })
        } else {
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl ComponentService for FlakyComponentService {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: golem_common::model::component::ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<
        (
            wasmtime::component::Component,
            golem_service_base::model::component::Component,
        ),
        WorkerExecutorError,
    > {
        let gate = {
            let mut gate = self.outage.component_gate.lock().unwrap();
            if gate
                .as_ref()
                .is_some_and(|gate| gate.revision == component_revision)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            gate.release
                .await
                .map_err(|_| WorkerExecutorError::runtime("component gate dropped"))?;
        }
        *self
            .outage
            .gets
            .lock()
            .unwrap()
            .entry(component_revision)
            .or_default() += 1;
        if *self.outage.revision.lock().unwrap() == Some(component_revision) {
            self.outage
                .target_gets
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        {
            let mut failure = self.outage.get_failure.lock().unwrap();
            if failure
                .as_ref()
                .is_some_and(|(revision, _)| *revision == component_revision)
            {
                let (_, error) = failure.take().unwrap();
                self.outage
                    .refused
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(error);
            }
        }
        self.outage.check(component_id, Some(component_revision))?;
        let result = self
            .inner
            .get(engine, component_id, component_revision)
            .await?;
        self.outage.got(component_revision);
        Ok(result)
    }

    async fn get_metadata(
        &self,
        component_id: golem_common::model::component::ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<golem_service_base::model::component::Component, WorkerExecutorError> {
        if let Some(revision) = forced_revision {
            self.outage.metadata_fetches.lock().unwrap().push(revision);
        }
        let gate = {
            let mut gate = self.outage.metadata_gate.lock().unwrap();
            if gate
                .as_ref()
                .is_some_and(|gate| Some(gate.revision) == forced_revision)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            gate.release
                .await
                .map_err(|_| WorkerExecutorError::runtime("metadata gate dropped"))?;
        }
        self.outage.check_metadata(component_id, forced_revision)?;
        let mut component = self
            .inner
            .get_metadata(component_id, forced_revision)
            .await?;
        if let Some((_, memories)) = self
            .outage
            .shared_metadata
            .lock()
            .unwrap()
            .iter()
            .find(|(revision, _)| component.revision == *revision)
        {
            let metadata = &component.metadata;
            component.metadata =
                golem_common::model::component_metadata::ComponentMetadata::from_parts(
                    metadata.known_exports().clone(),
                    memories.clone(),
                    metadata.agent_types().to_vec(),
                    metadata.agent_type_provision_configs().clone(),
                )
                .with_component_config(
                    metadata.config_schema().clone(),
                    metadata.component_provision_config().clone(),
                );
        }
        Ok(component)
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: golem_common::model::environment::EnvironmentId,
        resolving_application: golem_common::model::application::ApplicationId,
        resolving_account: golem_common::model::account::AccountId,
    ) -> Result<Option<golem_common::model::component::ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<golem_service_base::model::component::Component> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_current_deployed_metadata(&self) {
        self.inner.invalidate_current_deployed_metadata().await;
    }

    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_current_deployed_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all(&self) {
        self.inner.invalidate_all().await;
    }
}

async fn target_get_regression(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: Option<WorkerExecutorError>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(1024 * 1024 * 1024);
            })),
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    *outage.revision.lock().unwrap() = Some(target.revision);
    let shared = failure.is_none();
    if let Some(error) = failure {
        *outage.get_failure.lock().unwrap() = Some((target.revision, error));
    } else {
        // The binary is small, but its initial memory is larger than the executor's budget.
        let wasm = wat::parse_str("(component (core module (memory 65536 65536 shared)))")?;
        let metadata =
            golem_common::model::component_metadata::ComponentMetadata::analyse_component(
                &wasm,
                Vec::new(),
                Default::default(),
                Default::default(),
                Default::default(),
            )?;
        assert!(metadata.has_shared_linear_memory());
        assert_eq!(
            metadata.initial_linear_memory_bytes(),
            4 * 1024 * 1024 * 1024
        );
        *outage.shared_metadata.lock().unwrap() =
            vec![(target.revision, metadata.memories().to_vec())];
    }
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    // Observe settlement before invoking again: a fresh invocation must not drive recovery.
    let expected_counts = if shared { (0, 0, 1) } else { (0, 1, 0) };
    let metadata = wait_for_update_counts(&executor, &worker_id, expected_counts).await?;
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(
        metadata.component_revision,
        if shared {
            component.revision
        } else {
            target.revision
        }
    );
    assert_eq!(
        outage.target_gets.load(std::sync::atomic::Ordering::SeqCst),
        if shared { 0 } else { 2 }
    );
    assert_eq!(outage.refused(), if shared { 0 } else { 1 });
    if shared {
        let details = metadata.updates.iter().find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.as_deref(),
            _ => None,
        });
        assert_eq!(
            details,
            Some(
                "UPDATE_TARGET_REFUSED: The target revision uses WebAssembly threads, which Golem does not support"
            )
        );
    }
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(value.into_typed::<u32>()?, 10);
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(value.into_typed::<u32>()?, 20);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(update_counts(&metadata), expected_counts);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(!oplog.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Invocation)));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn runtime_target_get_retries_update_without_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(
        last_unique_id,
        deps,
        agent_update_v1,
        Some(WorkerExecutorError::Runtime {
            details: "one-shot target fetch failure".to_string(),
        }),
    )
    .await
}

#[test]
#[timeout("120s")]
async fn restart_target_get_retries_update_without_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(
        last_unique_id,
        deps,
        agent_update_v1,
        Some(WorkerExecutorError::Interrupted {
            kind: golem_common::model::InterruptKind::Restart,
        }),
    )
    .await
}

#[test]
#[timeout("120s")]
async fn oversized_shared_memory_update_refused_before_target_get(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(last_unique_id, deps, agent_update_v1, None).await
}

#[test]
#[timeout("120s")]
async fn refused_shared_target_readmits_the_next_queued_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(1024 * 1024 * 1024);
            })),
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut http_server = TestHttpServer::start().await;
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    // An idle agent ignores an interrupt and restarts for an automatic update even with
    // `disable_wakeup`. Interrupt it while it runs, so both updates stay queued.
    let mut control = http_server.f1_control(903).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(903u64),
            )
            .await
    });
    control.await_reached().await;
    executor.interrupt(&worker_id).await?;
    control.resume();
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let shared = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let supported = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let mut memories = Vec::new();
    for (revision, memory) in [
        (shared.revision, "(memory 65536 65536 shared)"),
        (supported.revision, "(memory 65536 65536)"),
    ] {
        let wasm = wat::parse_str(format!("(component (core module {memory}))"))?;
        let metadata =
            golem_common::model::component_metadata::ComponentMetadata::analyse_component(
                &wasm,
                Vec::new(),
                Default::default(),
                Default::default(),
                Default::default(),
            )?;
        memories.push((revision, metadata.memories().to_vec()));
    }
    *outage.shared_metadata.lock().unwrap() = memories;
    executor
        .auto_update_worker(&worker_id, shared.revision, true)
        .await?;
    executor
        .auto_update_worker(&worker_id, supported.revision, true)
        .await?;
    assert_eq!(
        update_counts(&executor.get_worker_metadata(&worker_id).await?),
        (2, 0, 0)
    );
    let resume_executor = executor.clone();
    let resume_id = worker_id.clone();
    let resume = spawn(async move { resume_executor.resume(&resume_id, true).await });
    let metadata = wait_for_update_counts(&executor, &worker_id, (1, 0, 1)).await?;
    assert_eq!(metadata.component_revision, component.revision);
    // The supported target also requires 4 GiB. It cannot fit the 1 GiB budget, so its
    // component must never be loaded using the source's smaller reservation.
    tokio::time::sleep(Duration::from_millis(750)).await;
    let gets = outage.gets.lock().unwrap().clone();
    assert_eq!(gets.get(&shared.revision).copied().unwrap_or(0), 0);
    assert_eq!(gets.get(&supported.revision).copied().unwrap_or(0), 0);
    assert_eq!(
        update_counts(&executor.get_worker_metadata(&worker_id).await?),
        (1, 0, 1)
    );
    executor.interrupt(&worker_id).await?;
    let _ = resume.await?;
    http_server.abort();
    Ok(())
}

/// While the component service cannot give the target of an update, the start of the agent fails
/// as a recovery that is retried, and no failed update is written; a start after the outage
/// applies the update.
#[test]
#[timeout("120s")]
async fn an_unavailable_component_service_delays_the_update_and_fails_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    outage.begin(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let polled = (&executor, &worker_id, &outage);
    let during = tokio::time::timeout(
        Duration::from_secs(60),
        futures::StreamExt::into_future(futures::StreamExt::boxed(
            futures::TryStreamExt::try_skip_while(
                futures::StreamExt::then(
                    futures::stream::repeat(polled),
                    |(executor, worker_id, _)| async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        executor.get_worker_metadata(worker_id).await
                    },
                ),
                |metadata| {
                    futures::future::ready(Ok(!(polled.2.refused() > 0
                        && metadata.last_error.as_deref().is_some_and(|error| {
                            error.contains("component service is unavailable")
                        }))))
                },
            ),
        )),
    )
    .await?
    .0
    .expect("the metadata polls do not end")?;
    outage.end();
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(during.component_revision, component.revision);
    assert_eq!(update_counts(&during), (1, 0, 0));
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

/// A target whose metadata is gone when the replay reaches the update point fails the update
/// there: one failed update with its code is written, and the agent runs on its source revision
/// with the state that the source built.
#[test]
#[timeout("120s")]
async fn a_failure_at_the_update_point_fails_the_update_once_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
    }

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    outage.lose_metadata_after_get(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let details = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();

    assert!(details.starts_with("UPDATE_TARGET_NOT_FOUND"), "{details}");
    assert!(outage.refused() > 0);
    assert_eq!(metadata.component_revision, component.revision);

    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(accumulated.into_typed::<u32>()?, 20);
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(accumulated.into_typed::<u32>()?, 30);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    Ok(())
}

/// While the component service cannot give the metadata of the target at the update point, and
/// the replay reaches the update point inside a host call of the in-flight invocation, the agent
/// retries through recovery: the invocation records no error and no failed update is written,
/// and after the outage the update completes and the invocation finishes on the target.
#[test]
#[timeout("120s")]
async fn an_unavailable_component_service_at_a_host_call_update_point_retries_and_fails_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let mut control = http_server.f1_control(100).await;
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(50u64))
                .await
        }
        .in_current_span(),
    );
    control.await_reached().await;

    outage.make_metadata_unavailable_after_get(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            if outage.refused() > 0 && metadata.last_error_kind == Some(OplogErrorKind::Recovery) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let during = executor.get_worker_metadata(&worker_id).await?;
    outage.end();

    control.resume();
    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    control2.resume();
    let result = fiber.await??;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let error_count = |kind: OplogErrorKind| {
        oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Error(params) if params.kind == kind)
            })
            .count()
    };
    let invocation_errors = error_count(OplogErrorKind::Invocation);
    let recovery_errors = error_count(OplogErrorKind::Recovery);

    drop(executor);
    http_server.abort();

    assert_eq!(during.last_error_kind, Some(OplogErrorKind::Recovery));
    assert!(recovery_errors > 0);
    assert_eq!(during.component_revision, component.revision);
    assert_eq!(update_counts(&during), (1, 0, 0));
    assert_eq!(invocation_errors, 0);
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

/// While the blob storage cannot give a new initial file of the target at the update point, and
/// the replay reaches the update point inside a host call of the in-flight invocation, the agent
/// retries through recovery: the invocation records no error and no failed update is written,
/// and after the outage the update completes with the file and the invocation finishes on the
/// target.
#[test]
#[timeout("120s")]
async fn a_transient_initial_file_download_at_a_host_call_update_point_retries_and_fails_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(InitialFileOutage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(Arc::new(move |inner| {
                Arc::new(FlakyInitialFileStorage {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let mut control = http_server.f1_control(100).await;
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(50u64))
                .await
        }
        .in_current_span(),
    );
    control.await_reached().await;

    outage.begin();
    let updated_component = executor
        .update_component_with_files(
            &component.id,
            "UpdateTest",
            "it_agent_update_v2_release",
            vec![IFSEntry {
                source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                target_path: CanonicalFilePath::from_abs_str("/update-point.txt")
                    .map_err(anyhow::Error::msg)?,
                permissions: AgentFilePermissions::ReadOnly,
            }],
        )
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            if outage.refused() > 0 && metadata.last_error_kind == Some(OplogErrorKind::Recovery) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let during = executor.get_worker_metadata(&worker_id).await?;
    let error_count = |oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
                       kind: OplogErrorKind| {
        oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Error(params) if params.kind == kind)
            })
            .count()
    };
    let invocation_errors_during = error_count(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        OplogErrorKind::Invocation,
    );
    outage.end();

    control.resume();
    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    control2.resume();
    let result = fiber.await??;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let file = executor
        .get_file_contents(&worker_id, "/update-point.txt")
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_errors = error_count(&oplog, OplogErrorKind::Invocation);
    let recovery_errors = error_count(&oplog, OplogErrorKind::Recovery);

    drop(executor);
    http_server.abort();

    assert_eq!(during.last_error_kind, Some(OplogErrorKind::Recovery));
    assert_eq!(during.component_revision, component.revision);
    assert_eq!(update_counts(&during), (1, 0, 0));
    assert_eq!(invocation_errors_during, 0);
    assert!(recovery_errors > 0);
    assert_eq!(invocation_errors, 0);
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_eq!(file, Bytes::from_static(b"foo\n"));
    Ok(())
}

/// A cold start keeps its caller pending through an unavailable initial file or component, but a
/// refused source fails the caller and agent instead of retrying until the caller's deadline.
#[test]
#[timeout("120s")]
async fn cold_initial_file_starts_wait_for_an_outage_but_fail_for_a_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (permanent, component_unavailable) in [(false, false), (true, false), (false, true)] {
        let context = TestContext::new(last_unique_id);
        let outage = Arc::new(InitialFileOutage::default());
        let wrapper_outage = outage.clone();
        let component_outage = Arc::new(Outage::default());
        let wrapper_component_outage = component_outage.clone();
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_blob_storage: Some(Arc::new(move |inner| {
                    Arc::new(FlakyInitialFileStorage {
                        inner,
                        outage: wrapper_outage.clone(),
                    })
                })),
                wrap_component_service: Some(Arc::new(move |inner| {
                    Arc::new(FlakyComponentService {
                        inner,
                        outage: wrapper_component_outage.clone(),
                    })
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .with_files(
                "RevisionEnvAgent",
                &[IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/source.txt")
                        .map_err(anyhow::Error::msg)?,
                    permissions: AgentFilePermissions::ReadOnly,
                }],
            )
            .store()
            .await?;
        let id = agent_key!("RevisionEnvAgent");
        let worker = executor.start_agent(&component.id, id.clone()).await?;
        executor
            .invoke_and_await_agent(&component, &id, "get_revision_from_env_var", data_value!())
            .await?;
        let owned = OwnedAgentId::new(context.default_environment_id, &worker.agent_id);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !executor.stop_worker_if_idle(&owned).await? {
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        })
        .await??;
        if component_unavailable {
            *component_outage.get_failure.lock().unwrap() = Some((
                component.revision,
                WorkerExecutorError::ComponentServiceUnavailable {
                    component_id: component.id,
                    component_revision: Some(component.revision),
                    reason: "injected startup outage".to_string(),
                },
            ));
        } else if permanent {
            outage.refuse(None);
        } else {
            outage.begin();
        }

        let key = golem_common::model::IdempotencyKey::fresh();
        let mut call = Box::pin(executor.invoke_and_await_agent_with_key(
            &component,
            &id,
            &key,
            "get_revision_from_env_var",
            data_value!(),
        ));
        if component_unavailable {
            let result = tokio::time::timeout(Duration::from_secs(20), call).await??;
            assert_eq!(result.into_typed::<String>()?, "0");
            assert_eq!(component_outage.refused(), 1);
            assert_ne!(
                executor.get_worker_metadata(&worker).await?.status,
                AgentStatus::Failed
            );
        } else if permanent {
            let error = tokio::time::timeout(Duration::from_secs(20), call)
                .await?
                .unwrap_err();
            assert!(format!("{error:?}").contains("access denied"), "{error:?}");
            let metadata = executor.get_worker_metadata(&worker).await?;
            assert_eq!(metadata.status, AgentStatus::Failed);
            assert!(
                metadata
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("access denied")),
                "{metadata:?}"
            );
            assert_eq!(outage.refused(), 1);
        } else {
            tokio::select! {
                result = &mut call => panic!("the caller completed during the outage: {result:?}"),
                observed = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let metadata = executor.get_worker_metadata(&worker).await?;
                        if outage.refused() >= 2 && metadata.last_error_kind == Some(OplogErrorKind::Recovery) {
                            break anyhow::Ok(());
                        }
                        tokio::task::yield_now().await;
                    }
                }) => { observed??; }
            }
            // A second caller can reach its own deadline without ending the first caller's wait.
            assert!(
                tokio::time::timeout(
                    Duration::from_millis(50),
                    executor.invoke_and_await_agent_with_key(
                        &component,
                        &id,
                        &key,
                        "get_revision_from_env_var",
                        data_value!()
                    )
                )
                .await
                .is_err()
            );
            outage.end();
            let result = tokio::time::timeout(Duration::from_secs(20), call).await??;
            assert_eq!(result.into_typed::<String>()?, "0");
            let metadata = executor.get_worker_metadata(&worker).await?;
            assert_ne!(metadata.status, AgentStatus::Failed);
        }
    }
    Ok(())
}

/// The target's refused initial files fail the update first. The next start reads the source's
/// different content and fails permanently with the refusal, releasing the waiting invocation.
#[test]
#[timeout("120s")]
async fn refusing_initial_files_of_both_revisions_fails_the_update_then_the_source_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(InitialFileOutage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(Arc::new(move |inner| {
                Arc::new(FlakyInitialFileStorage {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let mut http_server = TestHttpServer::start().await;
    let env = HashMap::from([("PORT".to_string(), http_server.port().to_string())]);
    let source_file = IFSEntry {
        source_path: PathBuf::from("initial-file-system/files/foo.txt"),
        target_path: CanonicalFilePath::from_abs_str("/version.txt").map_err(anyhow::Error::msg)?,
        permissions: AgentFilePermissions::ReadOnly,
    };
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .with_files("UpdateTest", std::slice::from_ref(&source_file))
        .store()
        .await?;
    let id = agent_key!("UpdateTest");
    let worker = executor
        .start_agent_with(&component.id, id.clone(), env, Vec::new())
        .await?;
    let mut control = http_server.f1_control(100).await;
    let mut call =
        Box::pin(executor.invoke_and_await_agent(&component, &id, "f1", data_value!(50u64)));
    tokio::select! {
        result = &mut call => panic!("the invocation did not reach its gate: {result:?}"),
        () = control.await_reached() => {}
    }
    let source_path = outage.reads.lock().unwrap()[0].clone();
    let reads_before = outage.reads.lock().unwrap().len();
    let target = executor
        .update_component_with_files(
            &component.id,
            "UpdateTest",
            "it_agent_update_v2_release",
            vec![IFSEntry {
                source_path: PathBuf::from("initial-file-system/files/bar.txt"),
                ..source_file
            }],
        )
        .await?;
    outage.refuse(Some(source_path.clone()));
    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let error = tokio::time::timeout(Duration::from_secs(20), call)
        .await?
        .unwrap_err();
    assert!(format!("{error:?}").contains("access denied"), "{error:?}");
    let metadata = executor.get_worker_metadata(&worker).await?;
    assert_eq!(metadata.status, AgentStatus::Failed);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
    assert!(metadata.updates.iter().any(|update| matches!(update,
        UpdateRecord::FailedUpdate(update) if update.details.as_deref().is_some_and(|details| details.starts_with("UPDATE_BLOB_STORAGE_REFUSED:"))
    )), "{metadata:?}");
    assert!(
        metadata
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("access denied")),
        "{metadata:?}"
    );
    let reads = outage.reads.lock().unwrap()[reads_before..].to_vec();
    assert!(reads.len() >= 2, "{reads:?}");
    assert_ne!(
        reads[reads.len() - 2],
        source_path,
        "the target content must be read before the refused source: {reads:?}"
    );
    assert_eq!(reads.last(), Some(&source_path));
    assert_eq!(
        outage.refused(),
        2,
        "the permanent source refusal must not retry"
    );
    http_server.abort();
    Ok(())
}

/// A pending manual update starts on its target revision, so that start loads the initial files
/// of the target. A target file that the blob storage refuses, or does not have, fails only the
/// update: the agent starts again on its source revision, which has no initial files, and keeps
/// its state.
#[test]
#[timeout("120s")]
async fn a_manual_update_whose_target_initial_file_does_not_load_fails_only_the_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for missing in [false, true] {
        let context = TestContext::new(last_unique_id);
        let outage = Arc::new(InitialFileOutage::default());
        let wrapper_outage = outage.clone();
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_blob_storage: Some(Arc::new(move |inner| {
                    Arc::new(FlakyInitialFileStorage {
                        inner,
                        outage: wrapper_outage.clone(),
                    })
                })),
                ..Default::default()
            },
        )
        .await?;
        let http_server = TestHttpServer::start().await;
        let env = HashMap::from([("PORT".to_string(), http_server.port().to_string())]);
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v2)
            .store()
            .await?;
        let agent_id = agent_key!("UpdateTest");
        let worker_id = executor
            .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
            .await?;
        let before_update = executor
            .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
            .await?;
        let target = executor
            .update_component_with_files(
                &component.id,
                "UpdateTest",
                "it_agent_update_v3_release",
                vec![IFSEntry {
                    source_path: PathBuf::from("initial-file-system/files/foo.txt"),
                    target_path: CanonicalFilePath::from_abs_str("/target.txt")
                        .map_err(anyhow::Error::msg)?,
                    permissions: AgentFilePermissions::ReadOnly,
                }],
            )
            .await?;
        if missing {
            outage.lose();
        } else {
            outage.refuse(None);
        }

        executor
            .manual_update_worker(&worker_id, target.revision, false)
            .await?;
        let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
        let after_update = executor
            .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
            .await?;
        let metadata = executor.get_worker_metadata(&worker_id).await?;
        executor.check_oplog_is_queryable(&worker_id).await?;
        drop(executor);
        http_server.abort();

        let details = failed
            .updates
            .iter()
            .find_map(|record| match record {
                UpdateRecord::FailedUpdate(update) => update.details.clone(),
                _ => None,
            })
            .unwrap_or_default();
        if missing {
            assert!(
                !details.starts_with("UPDATE_") && details.contains("File not found"),
                "{details}"
            );
        } else {
            assert!(
                details.starts_with("UPDATE_BLOB_STORAGE_REFUSED:")
                    && details.contains("access denied"),
                "{details}"
            );
        }
        assert_eq!(before_update, after_update);
        assert_eq!(metadata.component_revision, component.revision);
        assert_ne!(metadata.status, AgentStatus::Failed);
        assert_eq!(update_counts(&metadata), (0, 0, 1));
        assert_eq!(outage.refused(), 1, "only the target start reads the file");
    }
    Ok(())
}

/// Two initial files where the second is under the first, `/a` and `/a/b`. They can never
/// install: the file at `/a` leaves no directory for `/a/b`.
fn nested_initial_files() -> anyhow::Result<Vec<IFSEntry>> {
    [("foo.txt", "/a"), ("bar.txt", "/a/b")]
        .into_iter()
        .map(|(source, target)| {
            Ok(IFSEntry {
                source_path: PathBuf::from(format!("initial-file-system/files/{source}")),
                target_path: CanonicalFilePath::from_abs_str(target).map_err(anyhow::Error::msg)?,
                permissions: AgentFilePermissions::ReadOnly,
            })
        })
        .collect()
}

/// A start whose initial files nest fails before any change. The caller gets the failure
/// promptly, and the start does not run again.
#[test]
#[timeout("120s")]
async fn a_start_with_an_initial_file_under_another_declared_file_fails_once_and_promptly(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .with_files("RevisionEnvAgent", &nested_initial_files()?)
        .store()
        .await?;
    let id = agent_key!("RevisionEnvAgent");
    let worker = crate::agent::keyed_agent_id(component.environment_id, &id);

    let error = tokio::time::timeout(
        Duration::from_secs(20),
        executor.invoke_and_await_agent(
            &component,
            &id,
            "get_revision_from_env_var",
            data_value!(),
        ),
    )
    .await?
    .unwrap_err();
    let metadata = executor.get_worker_metadata(&worker).await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    drop(executor);

    let recovery_errors = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Recovery)
        })
        .count();
    assert!(format!("{error:?}").contains("a/b"), "{error:?}");
    assert_eq!(metadata.status, AgentStatus::Failed);
    assert_eq!(recovery_errors, 1, "the start must not run again");
    Ok(())
}

/// An automatic update whose target initial files nest fails at the update point before any
/// change. The update does not stay pending, and the agent keeps running on its source revision.
#[test]
#[timeout("120s")]
async fn an_update_to_an_initial_file_under_another_declared_file_fails_only_the_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let id = agent_key!("RevisionEnvAgent");
    let worker = executor.start_agent(&component.id, id.clone()).await?;
    let before = executor
        .invoke_and_await_agent(&component, &id, "get_revision_from_env_var", data_value!())
        .await?;
    let target = executor
        .update_component_with_files(
            &component.id,
            "RevisionEnvAgent",
            "it_agent_update_v2_release",
            nested_initial_files()?,
        )
        .await?;

    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker, (0, 0, 1)).await?;
    let after = executor
        .invoke_and_await_agent(&component, &id, "get_revision_from_env_var", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker).await?;
    drop(executor);

    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(details.contains("a/b"), "{details}");
    assert_eq!(before, after);
    assert_eq!(metadata.component_revision, component.revision);
    assert_ne!(metadata.status, AgentStatus::Failed);
    Ok(())
}

/// A blob storage that cannot give the content of an initial file while it is down, as a blob
/// storage whose outage outlived the retry budget of its backend cannot. Every other operation
/// goes to the storage that it wraps.
#[derive(Debug)]
struct FlakyInitialFileStorage {
    inner: Arc<dyn BlobStorage>,
    outage: Arc<InitialFileOutage>,
}

#[derive(Debug)]
enum InitialFileFailure {
    Unavailable,
    Refused {
        source_before_target: Option<PathBuf>,
    },
    /// The storage has no content for any initial file.
    Missing,
}

/// The failure of a [`FlakyInitialFileStorage`] and the initial-file reads it observed.
#[derive(Debug, Default)]
struct InitialFileOutage {
    failure: std::sync::Mutex<Option<InitialFileFailure>>,
    refused: std::sync::atomic::AtomicUsize,
    reads: std::sync::Mutex<Vec<PathBuf>>,
}

impl InitialFileOutage {
    fn begin(&self) {
        *self.failure.lock().unwrap() = Some(InitialFileFailure::Unavailable);
    }

    fn refuse(&self, source_before_target: Option<PathBuf>) {
        *self.failure.lock().unwrap() = Some(InitialFileFailure::Refused {
            source_before_target,
        });
    }

    fn lose(&self) {
        *self.failure.lock().unwrap() = Some(InitialFileFailure::Missing);
    }

    fn end(&self) {
        *self.failure.lock().unwrap() = None;
    }

    /// The number of initial-file reads that failed or found no content.
    fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Records a read of `path`. `Ok(true)` lets the read go to the wrapped storage, `Ok(false)`
    /// answers that the storage has no content at `path`, and `Err` fails the read.
    fn check(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<bool> {
        if !matches!(namespace, BlobStorageNamespace::InitialAgentFiles { .. }) {
            return Ok(true);
        }
        let path = path.to_path_buf();
        self.reads.lock().unwrap().push(path.clone());
        let mut failure = self.failure.lock().unwrap();
        let error = match failure.as_mut() {
            None => return Ok(true),
            Some(InitialFileFailure::Missing) => {
                self.refused
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(false);
            }
            Some(InitialFileFailure::Unavailable) => {
                anyhow::anyhow!("injected 503: the blob storage is down")
            }
            Some(InitialFileFailure::Refused {
                source_before_target,
            }) => {
                if source_before_target.as_ref() == Some(&path) {
                    return Ok(true);
                }
                // Once the target is refused, the restarted source is refused too.
                *source_before_target = None;
                anyhow::anyhow!(BlobRefusedError {
                    refusal: BlobRefusal::AccessDenied
                })
            }
        };
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(error)
    }
}

#[async_trait::async_trait]
impl BlobStorageBackend for FlakyInitialFileStorage {
    async fn get_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if !self.outage.check(&namespace, path)? {
            return Ok(None);
        }
        self.inner
            .get_raw(target_label, op_label, namespace, path)
            .await
    }

    async fn get_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BoxStream<'static, anyhow::Result<Bytes>>>> {
        if !self.outage.check(&namespace, path)? {
            return Ok(None);
        }
        self.inner
            .get_stream(target_label, op_label, namespace, path)
            .await
    }

    async fn get_range_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Option<BlobRangeStream>> {
        self.inner
            .get_range_stream(target_label, op_label, namespace, path, offset, length)
            .await
    }

    async fn get_raw_slice_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner
            .get_raw_slice(target_label, op_label, namespace, path, start, end)
            .await
    }

    async fn get_metadata_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BlobMetadata>> {
        self.inner
            .get_metadata(target_label, op_label, namespace, path)
            .await
    }

    async fn put_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        self.inner
            .put_raw(target_label, op_label, namespace, path, data)
            .await
    }

    async fn put_raw_if_absent_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<PutIfAbsent> {
        self.inner
            .put_raw_if_absent(target_label, op_label, namespace, path, data)
            .await
    }

    async fn put_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        stream: &dyn ErasedReplayableStream<Item = anyhow::Result<Vec<u8>>, Error = anyhow::Error>,
    ) -> anyhow::Result<()> {
        self.inner
            .put_stream(target_label, op_label, namespace, path, stream)
            .await
    }

    async fn delete_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        self.inner
            .delete(target_label, op_label, namespace, path)
            .await
    }

    async fn delete_many_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        paths: &[NormalizedBlobPath<'_>],
    ) -> anyhow::Result<()> {
        let paths = paths
            .iter()
            .map(|path| path.to_path_buf())
            .collect::<Vec<_>>();
        self.inner
            .delete_many(target_label, op_label, namespace, &paths)
            .await
    }

    async fn create_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        self.inner
            .create_dir(target_label, op_label, namespace, path)
            .await
    }

    async fn list_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        self.inner
            .list_dir(target_label, op_label, namespace, path)
            .await
    }

    async fn list_blobs_below_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Box<[ListedBlob]>> {
        self.inner
            .list_blobs_below(target_label, op_label, namespace, path)
            .await
    }

    async fn delete_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<u64>> {
        self.inner
            .delete_dir(target_label, op_label, namespace, path)
            .await
    }

    async fn exists_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<ExistsResult> {
        self.inner
            .exists(target_label, op_label, namespace, path)
            .await
    }

    async fn copy_between_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<bool> {
        match self
            .inner
            .copy_between(
                target_label,
                op_label,
                from_namespace,
                from,
                to_namespace,
                to,
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(error) if error.is::<BlobMissingError>() => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Check that GOLEM_COMPONENT_REVISION environment variable is updated as part of a worker update
#[test]
#[tracing::instrument]
async fn update_component_revision_environment_variable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("RevisionEnvAgent");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_revision_from_env_var",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "0");
    }

    let updated_component_1 = executor
        .update_component(&component.id, "it_agent_update_v1_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component_1.revision, false)
        .await?;

    {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_revision_from_env_var",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "0");

        // FIXME: broken as get-environment during the replay is getting cached
        // assert_eq!(result, data_value!("1"));
    }

    // agent created on the new version sees correct component version
    {
        let worker2 = crate::agent::create_unkeyed_agent(
            &executor,
            &component,
            &agent_key!("RevisionEnvAgent"),
        )
        .await?;

        let result = crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &worker2,
            None,
            "get_revision_from_env_var",
            data_value!(),
        )
        .await?;

        assert_eq!(result.into_typed::<String>()?, "1");
    }

    let updated_component_2 = executor
        .update_component(&component.id, "it_agent_update_v1_release")
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component_2.revision, false)
        .await?;

    {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_revision_from_env_var",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "2");
    }

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_with_disable_wakeup_keeps_worker_interrupted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    // Invoke f1 with a blocking control point so the worker stays Running
    let mut control = http_server.f1_control(100).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(50u64))
                .await
        }
        .in_current_span(),
    );

    // Wait until the worker reaches the blocking point (Running state)
    control.await_reached().await;

    // Interrupt and resume concurrently: interrupt() blocks until the worker is
    // actually interrupted, but the worker is waiting for the HTTP response,
    // so we must resume the HTTP server in parallel to avoid a deadlock.
    let executor_clone2 = executor.clone();
    let worker_id_clone2 = worker_id.clone();
    let interrupt_fiber = spawn(async move { executor_clone2.interrupt(&worker_id_clone2).await });
    control.resume();
    interrupt_fiber.await??;

    // The invoke should fail due to interruption
    let _ = fiber.await?;

    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;

    // Upload an updated component
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    // Request auto-update with disable_wakeup=true
    executor
        .auto_update_worker(&worker_id, updated_component.revision, true)
        .await?;

    // Give some time for any unintended wake-up to happen
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Verify the worker is still Interrupted (not woken up)
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // The worker should still be interrupted since disable_wakeup was true
    assert_eq!(metadata.status, AgentStatus::Interrupted);
    // The update should be pending, not yet applied
    assert_eq!(update_counts(&metadata), (1, 0, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_can_be_invoked_after_manual_snapshot_update_and_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;

    let agent_id = agent_key!("UpdateTest");

    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    // restart and force the agent to reload the last snapshot
    drop(executor);
    let executor = start(deps, &context).await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(result.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_))),
        "routine recovery must not append a recovery-success marker"
    );

    Ok(())
}

/// How the manual-update snapshot is made unreadable on restart.
enum ManualSnapshotLoadFailure {
    /// The oplog entry at the snapshot index is not the update that wrote it.
    InvalidEntry,
    /// The snapshot payload's download fails. `ExternalSnapshotUpdateTest` writes a snapshot
    /// larger than the default `max_payload_size`, so it is stored outside the oplog.
    PayloadDownload,
}

/// A manual-update snapshot that cannot be read on restart. The oplog before
/// that update was recorded against a build the current one is incompatible
/// with, so there is no full replay to fall back to: the start attempt has to
/// fail and leave the baseline in place for the next one.
async fn assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: ManualSnapshotLoadFailure,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    // Committed before the restart, so the update is complete and not re-run on recovery.
    let after_update = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(after_update.into_typed::<u32>()?, 1);
    let snapshot_index = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::PendingUpdate(_)).then_some(entry.oplog_index)
        })
        .expect("Expected the manual update's pending-update entry");

    drop(executor);
    let executor = start(deps, &context).await?;

    let expected_error = match failure {
        ManualSnapshotLoadFailure::InvalidEntry => {
            // The start reads the update entry for its filesystem baseline, and context
            // initialization reads the snapshot boundary, before recovery loads it.
            executor.return_non_snapshot_after_oplog_reads(&worker_id.agent_id, snapshot_index, 2);
            "Expected Snapshot entry"
        }
        ManualSnapshotLoadFailure::PayloadDownload => {
            executor.fail_next_oplog_download(&worker_id.agent_id);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    let failed_start = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    assert!(
        failed_start.is_err(),
        "the start whose snapshot could not be read must not succeed: {failed_start:?}"
    );
    assert_snapshot_recovery_failed(&mut events, expected_error).await;

    let failed_metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(failed_metadata.status, AgentStatus::Failed);
    assert_eq!(
        failed_metadata.last_error_kind,
        Some(OplogErrorKind::Recovery)
    );
    assert!(
        failed_metadata
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(expected_error)),
        "recovery failure metadata must retain the actionable cause: {failed_metadata:?}"
    );

    let (_, listed) = executor
        .get_workers_metadata(
            &component.environment_id,
            failed_metadata
                .agent_type_name
                .as_ref()
                .expect("a component agent has an agent type"),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    let listed = listed
        .iter()
        .find(|metadata| metadata.agent_id == failed_metadata.agent_id)
        .expect("failed agent must be present in list metadata");
    assert_eq!(listed.status, AgentStatus::Failed);
    assert_eq!(listed.last_error_kind, failed_metadata.last_error_kind);
    assert_eq!(listed.last_error, failed_metadata.last_error);

    let repeated_failure = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await
        .expect_err("an unresolved recovery failure must reject invocation");
    let repeated_failure = repeated_failure.to_string();
    assert!(repeated_failure.contains("Failed to resume"));
    assert!(repeated_failure.contains(expected_error));

    // A failed start stays on the worker until it is resumed or unloaded, like any other
    // instance-creation failure; the resume is the next start attempt.
    executor.resume(&worker_id, true).await?;
    // Loading can still expose the cached idle status before recovery completes.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            if oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let recovered_metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    assert_eq!(recovered_metadata.status, AgentStatus::Idle);
    assert_eq!(recovered_metadata.last_error_kind, None);
    assert_eq!(recovered_metadata.last_error, None);

    let after_retry = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(after_retry.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_eq!(metadata.last_error_kind, None);
    assert_eq!(metadata.last_error, None);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            .count(),
        1,
        "successful recovery must append exactly one clearing marker"
    );

    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_snapshot_invalid_entry_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        ManualSnapshotLoadFailure::InvalidEntry,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_snapshot_download_failure_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        ManualSnapshotLoadFailure::PayloadDownload,
    )
    .await
}

/// A second manual update on the same agent. The first one leaves a snapshot
/// baseline behind, and everything after it still has to be replayed unless the
/// pending update's own override survives.
///
/// `SnapshotUpdateTest` stamps the build that wrote the snapshot into it, so
/// each update's own snapshot round-trip is visible: `1` after the update out of
/// v1, `2` after the one out of v2.
#[test]
#[tracing::instrument]
async fn manual_update_on_idle_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // A suffix between the two snapshots for the second update to account for.
    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    // Both revisions carry the same build, so nothing depends on a behaviour change.
    let first = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, first.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, first.revision, Duration::from_secs(30))
        .await?;

    let after_first = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    let second = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, second.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, second.revision, Duration::from_secs(30))
        .await?;

    let after_second = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    assert_ne!(second.revision, first.revision);
    assert_eq!(initial.into_typed::<u32>()?, 0);
    assert_eq!(after_first.into_typed::<u32>()?, 1);
    assert_eq!(after_second.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, second.revision);
    assert_eq!(update_counts(&metadata), (0, 2, 0));

    Ok(())
}

/// A manual update to a revision carrying an earlier build. Automatic update
/// cannot do this once any recorded invocation diverges, which is what makes
/// the snapshot path the one a rollback has to use.
#[test]
#[tracing::instrument]
async fn manual_update_on_idle_to_earlier_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    let forward = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, forward.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, forward.revision, Duration::from_secs(30))
        .await?;

    let after_forward = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    // Re-uploading the original build as a new revision is what a rollback is.
    let back = executor
        .update_component(&component.id, "it_agent_update_v1_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, back.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, back.revision, Duration::from_secs(30))
        .await?;

    let after_rollback = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    // The snapshot carries the agent's state across both builds.
    assert_eq!(after_forward.into_typed::<u32>()?, 1);
    assert_eq!(after_rollback.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, back.revision);
    assert_eq!(update_counts(&metadata), (0, 2, 0));

    Ok(())
}

/// An automatic update on an agent that has already had a manual one.
///
/// The manual update's snapshot is the authoritative replay baseline, so a later
/// automatic update must replay only the suffix after it. The prefix cannot
/// replay: it recorded a `component_version` of 1 under a build that now answers
/// 2, so divergence detection would fail the update.
///
/// This does not guard the `set_override` fix, which it survives. It goes red
/// when the status reducer stops folding the snapshot region into the skipped
/// regions.
#[test]
#[tracing::instrument]
async fn auto_update_on_idle_after_manual_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("SnapshotCounter", "auto-after-manual");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    // Recorded under the original build, and unreplayable under any other one.
    let version_before = executor
        .invoke_and_await_agent(&component, &counter_id, "component_version", data_value!())
        .await?;

    let migrated = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, migrated.revision, false)
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Same build again, so nothing after the snapshot can diverge.
    let later = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, later.revision, false)
        .await?;
    let count = executor
        .invoke_and_await_agent(&component, &counter_id, "get", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    assert_eq!(version_before.into_typed::<u32>()?, 1);
    assert_eq!(count.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, later.revision);
    assert_eq!(update_counts(&metadata), (0, 2, 0));

    Ok(())
}

/// The `u64` answer of `method` of the `SnapshotCounter` agent `agent_id`.
async fn snapshot_counter_u64(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    method: &str,
) -> anyhow::Result<u64> {
    executor
        .invoke_and_await_agent(component, agent_id, method, data_value!())
        .await?
        .into_typed::<u64>()
}

/// The `u32` answer of `method` of the `SnapshotCounter` agent `agent_id`.
async fn snapshot_counter_u32(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    method: &str,
) -> anyhow::Result<u32> {
    executor
        .invoke_and_await_agent(component, agent_id, method, data_value!())
        .await?
        .into_typed::<u32>()
}

/// The function names of the durable calls whose `Start` entries are in `range` of `oplog`.
fn starts_in(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    range: std::ops::RangeInclusive<OplogIndex>,
) -> Vec<String> {
    oplog
        .iter()
        .filter(|entry| range.contains(&entry.oplog_index))
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) => Some(params.function_name.clone()),
            _ => None,
        })
        .collect()
}

/// The index of the first entry of `oplog` that `matches` accepts.
fn first_index_of(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    matches: impl Fn(&PublicOplogEntry) -> bool,
) -> OplogIndex {
    oplog
        .iter()
        .find(|entry| matches(&entry.entry))
        .expect("the oplog has the entry")
        .oplog_index
}

/// The durable calls of the core initializer of agent-counters, in the order the constructors
/// make them. The core initializer runs every constructor of the component. The first agent
/// registration draws the keys of `RandomState`, and the memory-growth constructor reads the
/// environment; the standard library keeps both, so the initializer witness reads only the clock.
const INITIALIZER_CALLS: [&str; 3] = [
    "random::insecure_seed::insecure_seed",
    "cli::environment::get-environment",
    "monotonic_clock::now",
];

/// The last durable call of the core initializer of agent-counters.
const LAST_INITIALIZER_CALL: &str = INITIALIZER_CALLS[INITIALIZER_CALLS.len() - 1];

/// A snapshot-based update to a target whose core initializer makes durable calls, the
/// environment read among them. The update appends the calls of the target's initializer after
/// its `PendingUpdate` entry and names them in the bootstrap range of its `SuccessfulUpdate`
/// entry; a restart replays them from that range and reproduces the state that the initializer
/// derived from them.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_snapshot_based_update_runs_a_target_initializer_that_makes_durable_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "initializer-calls");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "increment").await?;
    let environment_size = snapshot_counter_u32(
        &executor,
        &component,
        &agent_id,
        "initializer_environment_size",
    )
    .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let pending_update = first_index_of(&oplog, |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(_))
    });
    let (successful_update, bootstrap) = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Some((entry.oplog_index, params.bootstrap.clone()))
            }
            _ => None,
        })
        .expect("the update succeeded");
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
    assert!(
        pending_update < bootstrap.start && bootstrap.end < successful_update,
        "the bootstrap range {bootstrap} lies between the update entries {pending_update} and {successful_update}"
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(version, 2);
    assert_eq!(count, 2);
    assert!(environment_size > 0);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(count_after_restart, 2);

    Ok(())
}

/// A restart after a snapshot-based update and before the first invocation on the target
/// recovers from the promoted baseline, and every later recovery reproduces the state that the
/// target's core initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_right_after_a_snapshot_based_update_recovers_the_target_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "restart-after-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let seed_hash_after_second_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(version, 2);
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_second_restart, seed_hash);
    assert_eq!(update_counts(&metadata), (0, 1, 0));

    Ok(())
}

/// A periodic snapshot that the generation of a snapshot-based update takes names the bootstrap
/// range of the target's core initializer, so a recovery loads that snapshot rather than the
/// baseline of the update, and reproduces the initializer state of the update.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_periodic_snapshot_after_a_snapshot_based_update_recovers_from_that_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "periodic-after-manual");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    for _ in 0..4 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
    }
    let successful_update = first_index_of(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        |entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_)),
    );
    wait_for_snapshot_after(&executor, &worker_id, successful_update).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let last_snapshot = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
        .expect("the generation of the update took a periodic snapshot")
        .oplog_index;
    let mut events = executor.capture_output(&worker_id).await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let recovery = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return Ok(snapshot_index);
                }
                Ok(AgentEvent::SnapshotRecoveryFailed {
                    snapshot_index,
                    error,
                    ..
                }) => return Err(format!("{snapshot_index}: {error}")),
                _ => {}
            }
        }
        Err("the event stream ended".to_string())
    })
    .await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert!(last_snapshot > successful_update);
    assert_eq!(recovery, Ok(last_snapshot));
    assert_eq!(count, 5);
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// A snapshot-based update whose snapshot cannot be loaded fails after the target's core
/// initializer appended its durable calls. The source replays its history without those calls,
/// before and after a restart, and keeps the state that its own initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_failed_snapshot_based_update_keeps_the_source_and_its_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "failed-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    // The start of the update loads the target only after the update entry is committed. The
    // entry then gives an empty snapshot, which the load of the update refuses after the
    // target's core initializer ran.
    let (fetch_entered, release_fetch) = outage.gate_component(target.revision);
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    fetch_entered.await?;
    let pending_update = first_index_of(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        |entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)),
    );
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, pending_update)
        .await?;
    release_fetch.send(()).unwrap();
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let version_after_restart =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let failed_update = first_index_of(&oplog, |entry| {
        matches!(entry, PublicOplogEntry::FailedUpdate(_))
    });
    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert_eq!(
        details,
        "Manual update failed to load snapshot: Snapshot is empty"
    );
    assert_eq!(
        starts_in(&oplog, pending_update.next()..=failed_update.previous()),
        INITIALIZER_CALLS,
        "the attempt recorded the durable calls of the target initializer"
    );
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(version_after_restart, 1);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));

    Ok(())
}

/// An executor restart interrupts a snapshot-based update after the target's core initializer
/// committed its durable calls and before the update succeeded. The next attempt replays those
/// calls instead of recording new ones, and the bootstrap range of its `SuccessfulUpdate` entry
/// names the calls of the interrupted attempt.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_interrupted_snapshot_based_update_attempt_replays_its_initializer_calls_on_the_next_attempt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "interrupted-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    // Holds the first attempt at the End of the last durable call of the target initializer,
    // after the gate committed the prefix and that End, and before the snapshot load.
    let mut gate = executor.gate_next_call_end(&worker_id.agent_id, true).await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let last_call_start = loop {
        tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
        let start = gate.start_index();
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        if oplog.iter().any(|entry| {
            entry.oplog_index == start
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name == LAST_INITIALIZER_CALL)
        }) {
            break start;
        }
        let next = executor.gate_next_call_end(&worker_id.agent_id, true).await;
        drop(gate);
        gate = next;
    };
    let first_attempt = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor = start(deps, &context).await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let pending_update = first_index_of(&first_attempt, |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(_))
    });
    let first_attempt_tip = first_attempt
        .last()
        .expect("the oplog is not empty")
        .oplog_index;
    let last_call_end = first_index_of(&first_attempt, |entry| match entry {
        PublicOplogEntry::End(params) => params.start_index == last_call_start,
        _ => false,
    });
    let first_attempt_first_call_start = first_attempt
        .iter()
        .find(|entry| {
            entry.oplog_index > pending_update
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name == INITIALIZER_CALLS[0])
        })
        .expect("the first attempt made the first initializer call")
        .oplog_index;
    assert_eq!(
        starts_in(&first_attempt, pending_update.next()..=first_attempt_tip),
        INITIALIZER_CALLS,
        "the first attempt committed the durable calls of the target initializer"
    );
    assert!(
        !first_attempt.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::SuccessfulUpdate(_) | PublicOplogEntry::FailedUpdate(_)
        )),
        "the first attempt was interrupted before its outcome"
    );
    assert!(pending_update < first_attempt_first_call_start);
    assert_eq!(last_call_end, first_attempt_tip);

    let (successful_update, bootstrap) = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Some((entry.oplog_index, params.bootstrap.clone()))
            }
            _ => None,
        })
        .expect("the update succeeded");
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_))),
        "no attempt of the update failed"
    );
    assert_eq!(
        bootstrap.start, first_attempt_first_call_start,
        "the bootstrap range starts at the first durable call of the interrupted attempt"
    );
    assert!(
        last_call_end <= bootstrap.end && bootstrap.end < successful_update,
        "the bootstrap range {bootstrap} covers every entry of the interrupted attempt up to {last_call_end}"
    );
    assert_eq!(
        starts_in(&oplog, pending_update.next()..=successful_update.previous()),
        INITIALIZER_CALLS,
        "the next attempt replayed the calls of the interrupted attempt instead of recording new ones"
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(version, 2);
    assert_eq!(count, 1);
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// The next attempt of an interrupted snapshot-based update finds a durable call after the first
/// call of the target initializer that the initializer does not make. The replay of the bootstrap
/// block diverges, which fails the manual update; the source replays its history without the
/// attempt and keeps the state that its own initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_divergent_bootstrap_block_fails_the_snapshot_based_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "divergent-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    // Holds the first attempt at the End of the first durable call of the target initializer.
    let mut gate = executor.gate_next_call_end(&worker_id.agent_id, true).await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let pending_update = loop {
        tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
        let start = gate.start_index();
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let pending_update = oplog
            .iter()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
            .map(|entry| entry.oplog_index);
        if let Some(pending_update) = pending_update
            && start > pending_update
            && oplog.iter().any(|entry| {
                entry.oplog_index == start
                    && matches!(&entry.entry, PublicOplogEntry::Start(params)
                        if params.function_name == INITIALIZER_CALLS[0])
            })
        {
            break pending_update;
        }
        let next = executor.gate_next_call_end(&worker_id.agent_id, true).await;
        drop(gate);
        gate = next;
    };
    let foreign = executor
        .add_and_commit_oplog_entry(
            &worker_id.agent_id,
            OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::WallClockNow,
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: DurableFunctionType::ReadLocal,
                span_started: None,
                denial: None,
            },
        )
        .await?;
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor = start(deps, &context).await?;
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let failed_update = first_index_of(&oplog, |entry| {
        matches!(entry, PublicOplogEntry::FailedUpdate(_))
    });
    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        details.starts_with("Manual update failed: "),
        "the divergence failed the manual update: {details}"
    );
    assert!(pending_update < foreign && foreign < failed_update);
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));

    Ok(())
}

/// The snapshot policy of the snapshot-assisted update tests of agent-counters: a generation
/// takes a periodic record after every second invocation that it runs.
const ASSISTED_POLICY: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };

/// Stores agent-counters v1 and starts its `SnapshotCounter` agent `name` on `executor`, whose
/// snapshot policy is [`ASSISTED_POLICY`]. The agent initialization and one increment end with the
/// periodic record that a snapshot-assisted update selects. Gives the component, the agent, its
/// id and the index of that record.
async fn assisted_update_source(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_counters: &PrecompiledComponent,
    name: &str,
) -> anyhow::Result<(
    ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
    OplogIndex,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let increment = last_start_of(executor, &worker_id, "increment").await?;
    let record = wait_for_snapshot_after(executor, &worker_id, increment).await?;
    Ok((component, agent_id, worker_id, record))
}

/// The index of the strategy entry of the snapshot-assisted update in `oplog`.
fn assisted_strategy_entry(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> OplogIndex {
    first_index_of(oplog, |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(params)
            if matches!(params.description, PublicUpdateDescription::SnapshotAssistedAutomatic(_)))
    })
}

/// The index and the bootstrap range of the `SuccessfulUpdate` entry of `oplog`.
fn successful_update_with_bootstrap(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> (
    OplogIndex,
    Option<golem_common::model::regions::OplogRegion>,
) {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Some((entry.oplog_index, params.bootstrap.clone()))
            }
            _ => None,
        })
        .expect("the update succeeded")
}

/// The bootstrap range that the `Snapshot` entry at `record` of `oplog` names.
fn record_bootstrap(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    record: OplogIndex,
) -> Option<golem_common::model::regions::OplogRegion> {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(params) if entry.oplog_index == record => {
                Some(params.bootstrap.clone())
            }
            _ => None,
        })
        .expect("the record is a Snapshot entry")
}

/// The index of the periodic record that the recovery reported by `events` loaded.
async fn recovered_record(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<
        golem_api_grpc::proto::golem::worker::LogEvent,
    >,
) -> anyhow::Result<Result<OplogIndex, String>> {
    Ok(tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return Ok(snapshot_index);
                }
                Ok(AgentEvent::SnapshotRecoveryFailed {
                    snapshot_index,
                    error,
                    ..
                }) => return Err(format!("{snapshot_index}: {error}")),
                _ => {}
            }
        }
        Err("the event stream ended".to_string())
    })
    .await?)
}

/// A snapshot-assisted update to a target whose core initializer makes the durable calls of the
/// source's, the environment read among them. The source tail after the selected record was
/// recorded with the inputs of the record's bootstrap block, so the target's initializer replays
/// that block: it gets the source's seed and appends no call, and the bootstrap range of the
/// `SuccessfulUpdate` entry is the record's. A restart from the promoted baseline of the update
/// replays that block, and so does a restart from a later periodic record.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_snapshot_assisted_update_replays_the_source_initializer_block_for_its_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let (component, agent_id, worker_id, record) =
        assisted_update_source(&executor, &context, agent_counters, "assisted-initializer").await?;
    // The source tail after the record.
    let source_seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    // One invocation of the generation of the update, so it takes no periodic record and a
    // restart recovers from the promoted baseline of the update.
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let seed_hash_from_promoted_baseline =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let environment_size = snapshot_counter_u32(
        &executor,
        &component,
        &agent_id,
        "initializer_environment_size",
    )
    .await?;
    let (successful_update, _) = successful_update_with_bootstrap(&oplog);
    let later_record = wait_for_snapshot_after(&executor, &worker_id, successful_update).await?;
    let oplog_after_promoted_recovery = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let recovery = recovered_record(&mut events).await?;
    let seed_hash_from_later_record =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let strategy = assisted_strategy_entry(&oplog);
    let (successful_update, bootstrap) = successful_update_with_bootstrap(&oplog);
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
    assert_eq!(
        Some(bootstrap.clone()),
        record_bootstrap(&oplog, record),
        "the update names the bootstrap range of its selected record"
    );
    assert!(bootstrap.end < record && record < strategy);
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=successful_update.previous()),
        Vec::<String>::new(),
        "the target initializer replayed the block of the record instead of recording one"
    );
    assert_eq!(
        starts_in(
            &oplog_after_promoted_recovery,
            successful_update.next()..=later_record
        ),
        Vec::<String>::new(),
        "the recovery from the promoted baseline replayed the target initializer's calls"
    );
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(version, 2);
    assert!(environment_size > 0);
    assert_eq!(count, 1);
    assert_eq!(seed_hash, source_seed_hash);
    assert_eq!(seed_hash_from_promoted_baseline, seed_hash);
    assert_eq!(recovery, Ok(later_record));
    assert_eq!(seed_hash_from_later_record, seed_hash);

    Ok(())
}

/// A snapshot-assisted update requested right after its record: only hints lie between the
/// record and the strategy entry, so the source tail that the target replays is empty.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_snapshot_assisted_update_requested_right_after_its_record_recovers_the_target_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let (component, agent_id, worker_id, record) =
        assisted_update_source(&executor, &context, agent_counters, "assisted-right-after").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let strategy = assisted_strategy_entry(&oplog);
    let (successful_update, bootstrap) = successful_update_with_bootstrap(&oplog);
    assert_eq!(bootstrap, record_bootstrap(&oplog, record));
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
    assert!(
        !oplog.iter().any(|entry| {
            record < entry.oplog_index
                && entry.oplog_index < strategy
                && matches!(
                    entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(_) | PublicOplogEntry::Start(_)
                )
        }),
        "no invocation and no durable call lies between the record {record} and the strategy entry {strategy}"
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=successful_update.previous()),
        Vec::<String>::new()
    );
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    assert_eq!(version, 2);
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// A snapshot-assisted update whose record the target cannot load fails after the target's core
/// initializer replayed the block of the record. The attempt appends no durable call, and the
/// source keeps the state that its own initializer derived, before and after a restart.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_failed_snapshot_assisted_update_keeps_the_source_and_its_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let (component, agent_id, worker_id, record) =
        assisted_update_source(&executor, &context, agent_counters, "assisted-failed").await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    // The target cannot load an empty snapshot.
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, record)
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let version_after_restart =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let strategy = assisted_strategy_entry(&oplog);
    let (failed_update, details) = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::FailedUpdate(params) => Some((
                entry.oplog_index,
                params.details.clone().unwrap_or_default(),
            )),
            _ => None,
        })
        .expect("the update failed");
    assert!(
        details.starts_with("UPDATE_SNAPSHOT_INCOMPATIBLE"),
        "{details}"
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=failed_update.previous()),
        Vec::<String>::new(),
        "the attempt appended no durable call"
    );
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(version_after_restart, 1);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));

    Ok(())
}

/// A snapshot-assisted update to the same component bytes, whose source tail after the selected
/// record holds an invocation that makes a durable call only when the initializer seed differs.
/// The target replays that invocation with the seed of the record's bootstrap block, so it takes
/// the same branch and the update succeeds.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_snapshot_assisted_update_replays_a_source_tail_that_depends_on_the_initializer_seed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "assisted-seed-tail");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    // The agent initialization and this read end with the record that the update selects.
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let read = last_start_of(&executor, &worker_id, "initializer_seed_hash").await?;
    let record = wait_for_snapshot_after(&executor, &worker_id, read).await?;
    let matched = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "check_initializer_seed",
            data_value!(seed_hash),
        )
        .await?
        .into_typed::<bool>()?;
    let check = last_start_of(&executor, &worker_id, "check_initializer_seed").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let seed_hash_after_update =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let strategy = assisted_strategy_entry(&oplog);
    let selected = oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::SuccessfulUpdate(params) => params
            .snapshot_assisted_details
            .as_ref()
            .map(|details| details.snapshot_index),
        _ => None,
    });
    assert!(matched);
    assert_eq!(selected, Some(record), "the update selected the record");
    assert!(
        record < check && check < strategy,
        "the source tail between the record {record} and the strategy entry {strategy} holds the check at {check}"
    );
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(seed_hash_after_update, seed_hash);
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// A snapshot-based update whose target's core initializer makes a durable call that is not a
/// read fails: every later start from the update would replay the target's bootstrap block on a
/// strict cursor, which admits only direct reads. The source keeps running with the state that
/// its own initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_manual_update_whose_target_initializer_makes_a_write_fails_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .with_env(
            "SnapshotCounter",
            vec![(
                "INITIALIZER_GENERATES_IDEMPOTENCY_KEY".to_string(),
                "1".to_string(),
            )],
        )
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "manual-initializer-write");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        details.starts_with("Manual update failed: ")
            && details.contains("may make only direct reads")
            && details.contains("golem::api::generate_idempotency-key"),
        "the write of the target initializer failed the manual update: {details}"
    );
    assert_eq!(failed.component_revision, component.revision);
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));

    Ok(())
}

/// Stores agent-updates v1 and starts its `SnapshotUpdateTest` agent with the port of
/// `http_server`. The agent writes `/before.txt` with its path as its content before its first
/// snapshot boundary, so an executor without filesystem snapshots writes no snapshot record for
/// it.
async fn agent_with_a_written_file(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v1: &PrecompiledComponent,
    http_server: &TestHttpServer,
) -> anyhow::Result<(
    ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "write_file",
            data_value!("/before.txt".to_string(), "/before.txt".to_string()),
        )
        .await?;
    Ok((component, agent_id, worker_id))
}

/// The content of the file `/before.txt` of the agent.
async fn written_file(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<Option<String>> {
    executor
        .invoke_and_await_agent(
            component,
            agent_id,
            "read_file",
            data_value!("/before.txt".to_string()),
        )
        .await?
        .into_typed::<Option<String>>()
}

/// The descriptions of the `PendingUpdate` entries of the agent, and whether its oplog holds a
/// snapshot record.
async fn update_entries(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<(Vec<PublicUpdateDescription>, bool)> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok((
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => Some(params.description.clone()),
                _ => None,
            })
            .collect(),
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_))),
    ))
}

/// Whether each description is a plain automatic update.
fn all_automatic(descriptions: &[PublicUpdateDescription]) -> bool {
    descriptions
        .iter()
        .all(|description| matches!(description, PublicUpdateDescription::Automatic(_)))
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_after_a_file_write_without_filesystem_snapshots_replays_the_full_history_and_keeps_the_file(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor =
        crate::fork::start_with_local_resume_and_snapshot_policy(deps, &context, policy.clone())
            .await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id) =
        agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    futures::stream::iter(0..2)
        .then(|_| {
            executor.invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        })
        .try_collect::<Vec<_>>()
        .await?;
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, Duration::from_secs(30))
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
    let file_after_update = written_file(&executor, &component, &agent_id).await?;
    let accumulated_after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?
        .into_typed::<u32>()?;
    drop(executor);
    let restarted =
        crate::fork::start_with_local_resume_and_snapshot_policy(deps, &context, policy).await?;
    let file_after_restart = written_file(&restarted, &component, &agent_id).await?;

    assert!(!has_snapshot_record);
    assert_eq!(descriptions.len(), 2, "{descriptions:?}");
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(metadata.updates.iter().all(|record| match record {
        UpdateRecord::SuccessfulUpdate(update) => update.snapshot_assisted_details.is_none(),
        _ => true,
    }));
    assert_eq!(accumulated_after_update, 20);
    assert_eq!(file_after_update, Some("/before.txt".to_string()));
    assert_eq!(file_after_restart, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_host_call_divergence_of_an_automatic_update_after_a_file_write_without_filesystem_snapshots_fails_the_full_replay_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id) =
        agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "suffix_host_value", data_value!())
        .await?;
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update fails");
    let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
    let healthy = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?
        .into_typed::<u32>()?;
    let file = written_file(&executor, &component, &agent_id).await?;

    assert!(!has_snapshot_record);
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(
        failed
            .details
            .as_deref()
            .is_some_and(|details| details.starts_with("UPDATE_REPLAY_FAILED")),
        "{:?}",
        failed.details
    );
    assert!(failed.snapshot_assisted_details.is_none());
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(healthy, 7);
    assert_eq!(file, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_after_a_file_write_without_filesystem_snapshots_survives_a_restart_before_its_attempt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;
    let mut http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id) =
        agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let mut control = http_server.f1_control(902).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(902u64),
            )
            .await
    });
    control.await_reached().await;
    executor.interrupt(&worker_id).await?;
    control.resume();
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated.revision, true)
        .await?;
    let pending = wait_for_update_counts(&executor, &worker_id, (1, 0, 0)).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, Duration::from_secs(30))
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
    let file = written_file(&executor, &component, &agent_id).await?;

    assert_eq!(pending.component_revision, component.revision);
    assert!(!has_snapshot_record);
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert_eq!(metadata.component_revision, updated.revision);
    assert_eq!(file, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_revert_of_an_automatic_update_after_a_file_write_without_filesystem_snapshots_retries_the_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    futures::stream::iter([true, false])
        .then(|succeeds| async move {
            let context = TestContext::new(last_unique_id);
            let executor = start_with_snapshot_policy(
                deps,
                &context,
                SnapshotPolicy::EveryNInvocation { count: 3 },
            )
            .await?;
            let http_server = TestHttpServer::start().await;
            let (component, agent_id, worker_id) =
                agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server)
                    .await?;
            futures::stream::iter(0..2)
                .then(|_| {
                    executor.invoke_and_await_agent(
                        &component,
                        &agent_id,
                        "stable_value",
                        data_value!(),
                    )
                })
                .try_collect::<Vec<_>>()
                .await?;
            if !succeeds {
                executor
                    .invoke_and_await_agent(
                        &component,
                        &agent_id,
                        "pre_snapshot_value",
                        data_value!(),
                    )
                    .await?;
            }
            let target = executor
                .update_component(&component.id, "it_agent_update_v2_release")
                .await?;
            executor
                .auto_update_worker(&worker_id, target.revision, false)
                .await?;
            let expected = if succeeds { (0, 1, 0) } else { (0, 0, 1) };
            wait_for_update_counts(&executor, &worker_id, expected).await?;
            let strategy_index = executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
                .map(|entry| entry.oplog_index)
                .next_back()
                .ok_or_else(|| anyhow::anyhow!("the update has no strategy entry"))?;
            executor
                .revert(
                    &worker_id,
                    RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                        last_oplog_index: strategy_index,
                    }),
                )
                .await?;
            executor.resume(&worker_id, true).await?;
            let retried = wait_for_update_counts(&executor, &worker_id, expected).await?;
            let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
            let file = written_file(&executor, &component, &agent_id).await?;

            assert!(!has_snapshot_record);
            assert_eq!(descriptions.len(), 2, "{descriptions:?}");
            assert!(all_automatic(&descriptions), "{descriptions:?}");
            assert_eq!(
                retried.component_revision,
                if succeeds {
                    target.revision
                } else {
                    component.revision
                }
            );
            assert!(retried.updates.iter().all(|record| match record {
                UpdateRecord::SuccessfulUpdate(update) =>
                    update.snapshot_assisted_details.is_none(),
                UpdateRecord::FailedUpdate(update) => update.snapshot_assisted_details.is_none(),
                UpdateRecord::PendingUpdate(_) => true,
            }));
            assert_eq!(file, Some("/before.txt".to_string()));
            http_server.abort();
            anyhow::Ok(())
        })
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

/// The details of each failed update of the agent, and the description of each `PendingUpdate`
/// entry, in oplog order.
async fn failures_and_strategies(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<(Vec<String>, Vec<PublicUpdateDescription>)> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok((
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::FailedUpdate(params) => {
                    Some(params.details.clone().unwrap_or_default())
                }
                _ => None,
            })
            .collect(),
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => Some(params.description.clone()),
                _ => None,
            })
            .collect(),
    ))
}

#[test]
#[timeout("120s")]
async fn a_snapshot_the_target_cannot_load_makes_the_next_request_of_the_same_update_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index =
        wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    // The target cannot load an empty snapshot; a full replay does not read it.
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, snapshot_index)
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 1)).await?;
    let (failures, strategies) = failures_and_strategies(&executor, &worker_id).await?;
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?
        .into_typed::<u32>()?;

    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].starts_with("UPDATE_SNAPSHOT_INCOMPATIBLE"),
        "{failures:?}"
    );
    assert_eq!(strategies.len(), 4, "{strategies:?}");
    assert!(matches!(
        strategies[1],
        PublicUpdateDescription::SnapshotAssistedAutomatic(_)
    ));
    assert!(matches!(
        strategies[3],
        PublicUpdateDescription::Automatic(_)
    ));
    assert!(metadata.updates.iter().all(|record| match record {
        UpdateRecord::SuccessfulUpdate(update) => update.snapshot_assisted_details.is_none(),
        _ => true,
    }));
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(accumulated, 10);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_from_a_promoted_snapshot_that_the_target_cannot_load_fails_at_once_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    wait_for_snapshot_after(&executor, &worker_id, OplogIndex::INITIAL).await?;
    let assisted = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, assisted.revision, false)
        .await?;
    wait_for_update_counts(&executor, &worker_id, (0, 1, 0)).await?;
    let rejecting = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, rejecting.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 1, 1)).await?;
    let (failures, strategies) = failures_and_strategies(&executor, &worker_id).await?;
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?
        .into_typed::<u32>()?;

    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].starts_with("UPDATE_REPLAY_FAILED"),
        "{failures:?}"
    );
    assert_eq!(strategies.len(), 4, "{strategies:?}");
    assert!(matches!(
        strategies[1],
        PublicUpdateDescription::SnapshotAssistedAutomatic(_)
    ));
    assert!(matches!(
        strategies[3],
        PublicUpdateDescription::Automatic(_)
    ));
    assert_eq!(metadata.component_revision, assisted.revision);
    assert_eq!(accumulated, 10);
    Ok(())
}

/// The requester of every `PendingUpdate` and of every queued manual update of the agent, by the
/// update attempt that each belongs to, in oplog order.
async fn update_requesters(
    executor: &impl TestDsl,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<BTreeMap<OplogIndex, Vec<PublicCaller>>> {
    let mut requesters: BTreeMap<OplogIndex, Vec<PublicCaller>> = BTreeMap::new();
    for entry in executor.get_oplog(worker_id, OplogIndex::INITIAL).await? {
        match entry.entry {
            PublicOplogEntry::PendingUpdate(params) => requesters
                .entry(params.update_attempt_index)
                .or_default()
                .push(params.requester),
            PublicOplogEntry::PendingAgentInvocation(params) => {
                if let PublicAgentInvocation::ManualUpdate(manual) = params.invocation {
                    requesters
                        .entry(entry.oplog_index)
                        .or_default()
                        .push(manual.requester);
                }
            }
            _ => {}
        }
    }
    Ok(requesters)
}

/// Every record of update attempt `attempt` names `requester`, and there are `count` of them.
fn assert_requested_by(
    requesters: &BTreeMap<OplogIndex, Vec<PublicCaller>>,
    attempt: OplogIndex,
    requester: &Caller,
    count: usize,
) {
    let expected = PublicCaller::new(requester, ClaimVisibility::Hidden);
    assert_eq!(
        requesters.get(&attempt).cloned().unwrap_or_default(),
        vec![expected; count],
        "the requesters of update attempt {attempt}"
    );
}

/// An automatic update whose target makes a different host call than the recorded one fails with
/// the class `Divergence` and the divergence at the recorded `Start`. After a real restart, the
/// agent metadata and the public oplog still show the class, the index, both calls and the
/// request of the recorded call.
#[test]
#[timeout("120s")]
async fn a_diverging_automatic_update_keeps_its_class_and_divergence_across_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::{ReplayStep, StartIdentityField};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let source_result = executor
        .invoke_and_await_agent(&component, &agent_id, "suffix_host_value", data_value!())
        .await?;
    assert_eq!(source_result.into_typed::<u32>()?, 7);
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let from_metadata = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update fails");
    let from_oplog = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::FailedUpdate(params) => Some(params),
            _ => None,
        })
        .expect("the oplog records the failed update");
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(from_metadata.failure_class, UpdateFailureClass::Divergence);
    assert_eq!(from_oplog.failure_class, UpdateFailureClass::Divergence);
    assert!(
        from_oplog
            .details
            .as_deref()
            .is_some_and(|details| details.starts_with("UPDATE_REPLAY_FAILED")),
        "{:?}",
        from_oplog.details
    );
    let divergence = from_oplog
        .divergence
        .clone()
        .expect("the oplog keeps the divergence");
    assert_eq!(from_metadata.divergence.as_ref(), Some(&divergence));
    // The new code decides the divergence of an update replay, so it names no replay start.
    assert_eq!(divergence.replay_start, None);

    // The index names the recorded `Start` of the call that the source made.
    let recorded = oplog
        .iter()
        .find(|entry| entry.oplog_index == divergence.oplog_index)
        .expect("the divergence names an entry of the oplog");
    let PublicOplogEntry::Start(recorded) = &recorded.entry else {
        panic!("the divergence names a Start: {:?}", recorded.entry);
    };
    let (ReplayStep::HostCall(expected), ReplayStep::HostCall(actual)) =
        (&divergence.expected, &divergence.actual)
    else {
        panic!("both steps are host calls: {divergence:?}");
    };
    assert_eq!(expected.function_name, recorded.function_name);
    assert!(expected.function_name.contains("bytes"), "{expected:?}");
    assert!(actual.function_name.contains("u64"), "{actual:?}");
    assert!(
        divergence
            .mismatched
            .contains(&StartIdentityField::FunctionName)
    );
    assert!(recorded.request.is_some());
    assert_eq!(expected.request.as_deref(), recorded.request.as_ref());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_update_declined_snapshot_fails_once_and_keeps_the_source_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, snapshot_decline)
        .store()
        .await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, "snapshot_decline_release")
        .await?;

    executor
        .manual_update_worker(&worker, target.revision, false)
        .await?;
    let failed = wait_for_update_counts(&executor, &worker, (0, 0, 1)).await?;
    assert_eq!(failed.component_revision, component.revision);
    let failure = failed
        .updates
        .iter()
        .find_map(|update| match update {
            UpdateRecord::FailedUpdate(failure) => Some(failure),
            _ => None,
        })
        .expect("the decline must fail the manual update");
    assert_eq!(
        failure.details.as_deref(),
        Some("snapshot save declined: snapshot deliberately declined")
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &key, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        2
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
    assert_settled_oplog(&oplog, &[], &[]);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_update_replays_when_declines_leave_no_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, snapshot_decline)
        .store()
        .await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    let mut events = executor.capture_output(&worker).await?;
    executor
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    assert_snapshot_declined(&mut events).await;
    let target = executor
        .update_component(&component.id, "snapshot_decline_release")
        .await?;

    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let updated = wait_for_update_counts(&executor, &worker, (0, 1, 0)).await?;
    assert_eq!(updated.component_revision, target.revision);
    assert!(updated.updates.iter().any(|update| matches!(update,
        UpdateRecord::SuccessfulUpdate(update) if update.snapshot_assisted_details.is_none())));
    assert_eq!(
        executor
            .invoke_and_await_agent(&target, &key, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        2
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
    assert_settled_oplog(&oplog, &[], &[]);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_update_keeps_the_snapshot_before_a_decline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, snapshot_decline)
        .store()
        .await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &key, "allow", data_value!())
        .await?;
    let saved = wait_for_snapshot_after(&executor, &worker, OplogIndex::INITIAL).await?;
    let mut events = executor.capture_output(&worker).await?;
    executor
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &key, "decline", data_value!())
        .await?;
    assert_snapshot_declined(&mut events).await;
    let target = executor
        .update_component(&component.id, "snapshot_decline_release")
        .await?;

    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let updated = wait_for_update_counts(&executor, &worker, (0, 1, 0)).await?;
    assert!(updated.updates.iter().any(|update| matches!(update,
        UpdateRecord::SuccessfulUpdate(update) if update.snapshot_assisted_details.is_some())));
    assert_eq!(
        executor
            .invoke_and_await_agent(&target, &key, "get", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        vec![saved]
    );
    assert_settled_oplog(&oplog, &[], &[]);
    Ok(())
}

/// After an update removed its method, a completed invocation stays observable through its
/// handle: the status is `Completed` and the await returns the result recorded by the old
/// revision, without running the method again.
#[test]
#[timeout("120s")]
async fn a_handle_reads_a_completed_result_after_an_update_removed_its_method(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::invocation_session_result;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InvocationHandleOperation as Operation, InvocationLifecycleState,
        invocation_handle_response as response, invocation_handle_success as success,
    };
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::{AgentInvocation, InvocationId};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    let key = InvocationId(uuid::Uuid::new_v4());
    worker
        .clone()
        .invoke(AgentInvocation::AgentMethod {
            idempotency_key: key,
            method_name: "revision_one_only".to_string(),
            input: data_value!().into_parts().1.try_into().unwrap(),
            allow_streams: false,
            invocation_context: InvocationContextStack::fresh(),
            caller: callers::agent_in(
                worker_id.agent_id,
                AgentTypeName("SnapshotUpdateTest".to_string()),
                worker.get_initial_worker_metadata().fingerprint,
                worker_id.environment_id,
            ),
            scope_card: None,
        })
        .await?;
    drop(worker);
    // Invocations run in order, so this read returns after the invocation finished.
    executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    // Revision two has no `revision_one_only`, so the update restores a snapshot.
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;

    let status = crate::invocation_reads::handle_operation(
        &executor,
        &worker_id,
        &worker_id.agent_id,
        key,
        Operation::Status,
    )
    .await?;
    assert!(
        matches!(&status, response::Result::Success(value)
            if value.result == Some(success::Result::Status(InvocationLifecycleState::Completed as i32))),
        "{status:?}"
    );
    let awaited = crate::invocation_reads::handle_operation(
        &executor,
        &worker_id,
        &worker_id.agent_id,
        key,
        Operation::Await,
    )
    .await?;
    let response::Result::Success(value) = &awaited else {
        anyhow::bail!("the await failed: {awaited:?}");
    };
    let Some(success::Result::Output(output)) = &value.result else {
        anyhow::bail!("expected the recorded result: {value:?}");
    };
    assert_eq!(
        output.result,
        Some(invocation_session_result::Result::MethodResult(
            golem_common::schema::SchemaValue::U32(1)
                .try_into()
                .unwrap()
        )),
        "the result recorded by revision one"
    );
    let started = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(start)
                    if matches!(&start.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == "revision_one_only"))
        })
        .count();
    assert_eq!(
        started, 1,
        "observing the result does not run the method again"
    );

    http_server.abort();
    Ok(())
}
