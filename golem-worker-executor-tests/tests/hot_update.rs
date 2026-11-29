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
use crate::durability::{assert_snapshot_recovery_failed, assert_snapshot_recovery_loaded};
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
use golem_test_framework::dsl::{TestDsl, update_counts};

use golem_common::model::account::AccountId;
use golem_common::model::caller::{Caller, ClaimVisibility, PublicCaller};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::replayable_stream::ErasedReplayableStream;
use golem_service_base::storage::blob::{
    BlobRefusal, BlobRefusedError, BlobStorageNamespace, NormalizedBlobPath,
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
    BlobStorageDecorator, BlobStorageInner, EmulatedWorkerService, LastUniqueId, LocalHttpServer,
    PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, WorkerServiceOptions, WrappedBlobStorage, start,
    start_customized, start_with_overrides, start_with_snapshot_policy,
};
use http::StatusCode;
use log::info;
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use test_r::inherit_test_dep;
use tokio::spawn;
use tracing::{Instrument, debug};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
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

mod automatic;
mod component_outage;
mod initial_files;
mod initializer;
mod manual;
mod snapshot_assisted;
mod snapshot_recovery;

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
