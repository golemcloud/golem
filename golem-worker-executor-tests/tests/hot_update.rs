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
use golem_test_framework::dsl::{
    AgentResult, SETTLE_TIMEOUT, TestDsl, UpdateCounts, failed_updates, successful_updates,
};

use golem_common::model::account::AccountId;
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::replayable_stream::ErasedReplayableStream;
use golem_service_base::storage::blob::{
    BlobRefusal, BlobRefusedError, BlobStorageNamespace, NormalizedBlobPath,
};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::model::IFSEntry;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::filesystem_snapshot_testing::{
    TestFilesystemSnapshotStore, with_snapshot_store,
};
use golem_worker_executor::services::golem_config::{
    FilesystemSnapshotUploadConfig, OplogConfig, SnapshotPolicy,
};
use golem_worker_executor::services::key_value::KeyValueService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, ComponentServiceOutage, ExecutorTest, FetchGate,
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, WrappedBlobStorage, assert_snapshot_recovery_failed,
    assert_snapshot_recovery_loaded, start, start_with_oplog_config, start_with_overrides,
    start_with_snapshot_policy,
};
use http::StatusCode;
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test_dep};
use tokio::spawn;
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
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

mod automatic;
mod component_outage;
mod initial_files;
mod initializer;
mod manual;
mod snapshot_assisted;
mod snapshot_decline;
mod snapshot_recovery;

const COUNTERS: &str = "it_agent_counters_release";

// Unlike test_component!, an update target must not warm the analysis cache before the update.
macro_rules! update_target {
    ($name:ident, $ty:ident, $wasm:literal) => {
        #[derive(Debug)]
        struct $ty(&'static str);

        #[test_dep(scope = Shared, label("golem.wasm", $wasm))]
        fn $name() -> $ty {
            $ty($wasm)
        }
    };
}

update_target!(update_v1_wasm, UpdateV1, "it_agent_update_v1_release");
update_target!(update_v2_wasm, UpdateV2, "it_agent_update_v2_release");
update_target!(update_v3_wasm, UpdateV3, "it_agent_update_v3_release");
update_target!(update_v4_wasm, UpdateV4, "it_agent_update_v4_release");
update_target!(counters_v2_wasm, CountersV2, "it_agent_counters_v2_release");
update_target!(
    http_timeout_wasm,
    HttpTimeout,
    "golem_it_http_update_effect_timeout"
);

const EVERY_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 1 };
const EVERY_SECOND_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };
const EVERY_THIRD_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 3 };

/// How long a test waits for the executor to retry a refused recovery.
const RECOVERY_RETRY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a test waits for an agent to reach a status, such as `Interrupted`.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// A started `SnapshotUpdateTest` agent.
struct UpdateAgent {
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// Starts the `SnapshotUpdateTest` agent of `component` with `env`.
async fn start_snapshot_update_agent(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    env: HashMap<String, String>,
) -> anyhow::Result<UpdateAgent> {
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    Ok(UpdateAgent {
        agent_id,
        worker_id,
    })
}

/// Waits until `invocation` is held at `control`, interrupts the agent while it is held,
/// releases the hold so that the interrupt can land, and waits until the agent is
/// `Interrupted`. The result of `invocation` is not checked.
async fn interrupt_held_invocation(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    mut control: F1Control,
    invocation: tokio::task::JoinHandle<anyhow::Result<AgentResult>>,
) -> anyhow::Result<()> {
    control.await_reached().await;
    let interrupt = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        spawn(async move { executor.interrupt(&worker_id).await })
    };
    control.resume();
    interrupt.await??;
    let _ = invocation.await?;
    executor
        .wait_for_status(worker_id, AgentStatus::Interrupted, STATUS_TIMEOUT)
        .await?;
    Ok(())
}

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
    handle: LocalHttpServer,
    f1_blocker: Arc<Mutex<Option<F1Blocker>>>,
    port: u16,
}

impl TestHttpServer {
    pub async fn start() -> Self {
        let f1_blocker = Arc::new(Mutex::new(None::<F1Blocker>));
        let f1_blocker_clone = f1_blocker.clone();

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
        let handle = LocalHttpServer::serve(route).await.unwrap();
        let port = handle.port();
        Self {
            handle,
            f1_blocker,
            port,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The environment of an agent that calls this server.
    pub fn env(&self) -> HashMap<String, String> {
        HashMap::from([("PORT".to_string(), self.port.to_string())])
    }

    pub fn abort(self) {
        drop(self.handle)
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
            let record = executor
                .wait_for_snapshot_after(worker_id, after, SETTLE_TIMEOUT)
                .await?;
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
        executor
            .wait_for_snapshot_after(worker_id, after, SETTLE_TIMEOUT)
            .await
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
        .method_starts(method)
        .last()
        .map(|start| start.oplog_index)
        .ok_or_else(|| anyhow::anyhow!("no invocation of {method} started"))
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

async fn assert_automatic_update_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v3: &UpdateV3,
    snapshot_policy: SnapshotPolicy,
) -> anyhow::Result<()> {
    let expect_snapshot = !matches!(snapshot_policy, SnapshotPolicy::Disabled);
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        snapshot_policy,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    let source_value = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_eq!(source_value, 0);
    if expect_snapshot {
        executor
            .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
            .await?;
    }

    let target = executor.update_component(&component.id, v3.0).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;

    // The update fails, and the agent stays at its revision without an error.
    let failure = failed_updates(&metadata)
        .next()
        .expect("mode-changing automatic update must fail");
    assert!(
        failure
            .details
            .as_deref()
            .is_some_and(|details| details.contains("mode Ephemeral")),
        "{failure:?}"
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
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_))),
        1,
        "one failed update entry"
    );
    Ok(())
}

/// The update entries of an agent's oplog.
struct UpdateEntries {
    /// The descriptions of the `PendingUpdate` entries, in order.
    descriptions: Vec<PublicUpdateDescription>,
    /// Whether the oplog holds a snapshot record.
    has_snapshot_record: bool,
}

async fn update_entries(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<UpdateEntries> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok(UpdateEntries {
        descriptions: oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => Some(params.description.clone()),
                _ => None,
            })
            .collect(),
        has_snapshot_record: oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
            > 0,
    })
}

/// Whether each description is a plain automatic update.
fn all_automatic(descriptions: &[PublicUpdateDescription]) -> bool {
    descriptions
        .iter()
        .all(|description| matches!(description, PublicUpdateDescription::Automatic(_)))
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
