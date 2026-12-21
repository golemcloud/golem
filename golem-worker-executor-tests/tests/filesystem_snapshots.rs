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

//! Filesystem snapshots through the executor: a snapshot and a manual update keep the files of an
//! agent across a restart, and a restart from a snapshot gives the files that a full replay gives.

use crate::Tracing;
use anyhow::{Context as _, anyhow};
use futures::{StreamExt as _, TryStreamExt as _};
use golem_common::base_model::component::ComponentDto;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget, UpdateRecord};
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath, ComponentRevision};
use golem_common::model::oplog::public_oplog_entry::SnapshotParams;
use golem_common::model::oplog::{
    MultipartPartData, OplogEntry, PublicAgentInvocation, PublicOplogEntry, PublicSnapshotData,
    PublicSnapshotState,
};
use golem_common::model::{AgentFingerprint, AgentId, IdempotencyKey, OplogIndex, OwnedAgentId};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{
    AgentResult, TestDsl, failed_updates, poll_until, successful_updates,
};
use golem_test_framework::model::IFSEntry;
use golem_worker_executor::filesystem_snapshot_testing::{
    TestFilesystemSnapshotStore, with_snapshot_store,
};
use golem_worker_executor::services::golem_config::{
    AgentStatusCheckpointConfig, FilesystemSnapshotStoreConfig, FilesystemSnapshotUploadConfig,
    FilesystemSnapshotUploadValues, FilesystemSnapshotsConfig, FilesystemStorageMode,
    SnapshotPolicy,
};
use golem_worker_executor::worker::{WorkerDeletionHook, WorkerDeletionStage};
use golem_worker_executor_test_utils::assert_snapshot_recovery_loaded;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_with_overrides, take_agent_oplog_over_at_epoch,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use test_r::inherit_test_dep;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("initial_file_system")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("snapshot_sqlite_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The agent type of the test component that takes snapshots.
const AGENT_TYPE: &str = "SnapshotTree";

/// How long a start waits for a running upload to confirm its snapshot.
const CONFIRMATION_WAIT: Duration = Duration::from_secs(30);

/// A confirmation wait short enough that a start falls back instead of waiting for an upload.
const SHORT_CONFIRMATION_WAIT: Duration = Duration::from_secs(1);

/// The upload settings of the tests: a short wait of a start for an upload. The test store answers
/// an injected failure of a save at once.
fn uploads(confirmation_wait: Duration) -> FilesystemSnapshotUploadConfig {
    FilesystemSnapshotUploadConfig::new(FilesystemSnapshotUploadValues {
        max_concurrent_uploads: 4,
        max_concurrent_restores: 4,
        snapshot_read_idle_timeout: Duration::from_secs(60),
        confirmation_wait,
        store_check_limit: Duration::from_secs(5),
        capture_wait: Duration::from_secs(5),
        retained_periodic_snapshots: 2,
        retained_update_snapshots: 2,
        max_pending_deletes_per_agent: 1024,
    })
    .expect("valid upload settings")
}

/// Starts an executor that takes a snapshot after each invocation and keeps filesystem snapshots
/// in `store`. With `root`, the agent filesystems live under it.
async fn start_snapshotting(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    store: &TestFilesystemSnapshotStore,
    confirmation_wait: Duration,
    root: Option<&Path>,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(deps, context, snapshotting(store, confirmation_wait, root)).await
}

/// The overrides of an executor that takes a snapshot after each invocation and keeps filesystem
/// snapshots in `store`. With `root`, the agent filesystems live under it.
fn snapshotting(
    store: &TestFilesystemSnapshotStore,
    confirmation_wait: Duration,
    root: Option<&Path>,
) -> TestExecutorOverrides {
    let root: Option<Box<Path>> = root.map(Box::from);
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.filesystem_storage.mode = root
                .as_deref()
                .map_or(FilesystemStorageMode::Temporary, |root| {
                    FilesystemStorageMode::Directory { root: root.into() }
                });
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        filesystem_snapshot_store: Some((store.clone(), uploads(confirmation_wait))),
        ..TestExecutorOverrides::default()
    }
}

/// Starts an executor without snapshots, whose agent filesystems live under the empty `root`. A
/// start of an agent then replays its whole oplog.
async fn start_replaying(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    root: &Path,
) -> anyhow::Result<TestWorkerExecutor> {
    start_replaying_with(deps, context, root, None).await
}

/// Starts an executor that takes no snapshots, whose agent filesystems live under the empty
/// `root`, and that restores filesystem snapshots from `store` when it is given.
async fn start_replaying_with(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    root: &Path,
    store: Option<&TestFilesystemSnapshotStore>,
) -> anyhow::Result<TestWorkerExecutor> {
    let root: Box<Path> = Box::from(root);
    start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.filesystem_storage.mode =
                    FilesystemStorageMode::Directory { root: root.clone() };
                config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
                config.oplog.oplog_processor_snapshotting = SnapshotPolicy::Disabled;
            })),
            filesystem_snapshot_store: store
                .map(|store| (store.clone(), FilesystemSnapshotUploadConfig::default())),
            ..TestExecutorOverrides::default()
        },
    )
    .await
}

fn entry(source: &str, target: &str, permissions: AgentFilePermissions) -> IFSEntry {
    IFSEntry {
        source_path: PathBuf::from(format!("initial-file-system/files/{source}")),
        target_path: CanonicalFilePath::from_abs_str(target).expect("valid path"),
        permissions,
    }
}

/// One filesystem operation of the test agent, relative to the root of its filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Mkdir {
        path: &'static str,
    },
    Write {
        path: &'static str,
        content: &'static str,
    },
    Remove {
        path: &'static str,
    },
    Rename {
        from: &'static str,
        to: &'static str,
    },
    Link {
        existing: &'static str,
        link: &'static str,
    },
    Symlink {
        link: &'static str,
        target: &'static str,
    },
}

impl Operation {
    /// The operation, the path and the argument of the `apply` call of the agent.
    fn call(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Mkdir { path } => ("mkdir", path, ""),
            Self::Write { path, content } => ("write", path, content),
            Self::Remove { path } => ("remove", path, ""),
            Self::Rename { from, to } => ("rename", from, to),
            Self::Link { existing, link } => ("link", existing, link),
            Self::Symlink { link, target } => ("symlink", link, target),
        }
    }
}

/// The agent under test, with its component. A keyed agent is invoked by its key, and a fork
/// target, which has no key, by its ID.
struct Agent {
    component: ComponentDto,
    agent: Option<ParsedAgentKey>,
    worker_id: OwnedAgentId,
}

impl Agent {
    /// Stores the component with `files` as the initial files of the agent type, and starts the
    /// agent `name`.
    async fn start(
        executor: &TestWorkerExecutor,
        context: &TestContext,
        component: &PrecompiledComponent,
        name: &str,
        files: &[IFSEntry],
    ) -> anyhow::Result<Self> {
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .with_files(AGENT_TYPE, files)
            .store()
            .await?;
        let agent = agent_key!(AGENT_TYPE, name);
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            component,
            agent: Some(agent),
            worker_id,
        })
    }

    fn owned(&self, _context: &TestContext) -> OwnedAgentId {
        self.worker_id.clone()
    }

    /// Invokes `method_name` on the agent and awaits its result.
    async fn invoke(
        &self,
        executor: &TestWorkerExecutor,
        idempotency_key: Option<&IdempotencyKey>,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        match (&self.agent, idempotency_key) {
            (Some(agent), None) => {
                executor
                    .invoke_and_await_agent(&self.component, agent, method_name, params)
                    .await
            }
            (Some(agent), Some(key)) => {
                executor
                    .invoke_and_await_agent_with_key(
                        &self.component,
                        agent,
                        key,
                        method_name,
                        params,
                    )
                    .await
            }
            (None, key) => {
                executor
                    .invoke_and_await_agent_by_id(
                        &self.component,
                        &self.worker_id,
                        key,
                        method_name,
                        params,
                    )
                    .await
            }
        }
    }

    /// The agent and the fingerprint of its incarnation, which the `Create` entry of its oplog
    /// holds. The filesystem snapshots of the agent are keyed by both.
    async fn incarnation(
        &self,
        executor: &TestWorkerExecutor,
        context: &TestContext,
    ) -> anyhow::Result<(OwnedAgentId, AgentFingerprint)> {
        let fingerprint = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .find_map(|entry| match entry.entry {
                PublicOplogEntry::Create(create) => Some(AgentFingerprint(create.instance_id)),
                _ => None,
            })
            .ok_or_else(|| anyhow!("the oplog of the agent has no create entry"))?;
        Ok((self.owned(context), fingerprint))
    }

    /// Applies `operation` and gives its result: `ok`, or the error of the agent.
    async fn apply(
        &self,
        executor: &TestWorkerExecutor,
        operation: Operation,
    ) -> anyhow::Result<String> {
        let (operation, path, argument) = operation.call();
        let (operation, path, argument) = (
            operation.to_string(),
            path.to_string(),
            argument.to_string(),
        );
        self.invoke(
            executor,
            None,
            "apply",
            data_value!(operation, path, argument),
        )
        .await?
        .into_typed::<String>()
    }

    /// Applies each operation and requires `ok`.
    async fn apply_all(
        &self,
        executor: &TestWorkerExecutor,
        operations: &[Operation],
    ) -> anyhow::Result<()> {
        let outcomes = futures::stream::iter(operations.iter())
            .then(|operation| self.apply(executor, *operation))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()?;
        if outcomes.iter().all(|outcome| outcome == "ok") {
            Ok(())
        } else {
            Err(anyhow!("the operations gave {outcomes:?}"))
        }
    }

    async fn describe(&self, executor: &TestWorkerExecutor) -> anyhow::Result<Vec<String>> {
        self.invoke(executor, None, "describe", data_value!())
            .await?
            .into_typed::<Vec<String>>()
    }

    async fn applied(&self, executor: &TestWorkerExecutor) -> anyhow::Result<u32> {
        self.invoke(executor, None, "applied", data_value!())
            .await?
            .into_typed::<u32>()
    }

    /// The filesystem snapshot names of the snapshot records, and the names of the confirmation
    /// records, in oplog order.
    async fn records(&self, executor: &TestWorkerExecutor) -> anyhow::Result<Records> {
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        let (snapshots, confirmations, failed_updates) = oplog.into_iter().fold(
            (Vec::new(), Vec::new(), Vec::new()),
            |(mut snapshots, mut confirmations, mut failed_updates), entry| {
                match entry.entry {
                    PublicOplogEntry::Snapshot(snapshot) => {
                        snapshots.push(snapshot.filesystem_snapshot.map(String::into_boxed_str))
                    }
                    PublicOplogEntry::SnapshotConfirmed(confirmed) => {
                        confirmations.push(confirmed.filesystem_snapshot.into_boxed_str())
                    }
                    PublicOplogEntry::FailedUpdate(failed) => {
                        failed_updates.push(failed.details.unwrap_or_default().into_boxed_str())
                    }
                    _ => {}
                }
                (snapshots, confirmations, failed_updates)
            },
        );
        Ok(Records {
            snapshots: snapshots.into_boxed_slice(),
            confirmations: confirmations.into_boxed_slice(),
            failed_updates: failed_updates.into_boxed_slice(),
        })
    }

    /// Waits until the confirmation of the newest snapshot record with a name is in the oplog,
    /// and gives the name.
    async fn confirmed(&self, executor: &TestWorkerExecutor) -> anyhow::Result<String> {
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the newest named snapshot to be confirmed",
            || async {
                let records = self.records(executor).await?;
                Ok(records.newest_name().filter(|name| {
                    records.confirmations.last().map(|confirmed| &**confirmed)
                        == Some(name.as_str())
                }))
            },
        )
        .await
    }

    /// Waits until the oplog holds a failed update, and gives the details of each one.
    async fn failed_updates(&self, executor: &TestWorkerExecutor) -> anyhow::Result<Vec<String>> {
        poll_some(UPDATE_TIMEOUT, "a failed update in the oplog", || async {
            let records = self.records(executor).await?;
            Ok((!records.failed_updates.is_empty()).then(|| {
                records
                    .failed_updates
                    .iter()
                    .map(|details| details.to_string())
                    .collect()
            }))
        })
        .await
    }

    /// Applies `operation` and waits until the snapshot record that it wrote is confirmed. Gives
    /// the index of the record and its name.
    async fn apply_and_confirm(
        &self,
        executor: &TestWorkerExecutor,
        operation: Operation,
    ) -> anyhow::Result<(OplogIndex, String)> {
        self.apply_all(executor, &[operation]).await?;
        // The snapshot record of an invocation comes after the invocation returns, but before the
        // next invocation starts. Thus the record of the operation comes after the start of the
        // operation, the newest method invocation, and the record of the operation before it
        // does not.
        poll_some(
            SNAPSHOT_TIMEOUT,
            "a confirmed snapshot of the operation",
            || async {
                let oplog = executor
                    .get_oplog(&self.worker_id, OplogIndex::INITIAL)
                    .await?;
                let started = oplog
                    .iter()
                    .rposition(|entry| {
                        matches!(
                            &entry.entry,
                            PublicOplogEntry::AgentInvocationStarted(start)
                                if matches!(
                                    start.invocation,
                                    PublicAgentInvocation::AgentMethodInvocation(_)
                                )
                        )
                    })
                    .ok_or_else(|| anyhow!("the oplog has no start of the operation"))?;
                let record = oplog[started..]
                    .iter()
                    .rev()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Snapshot(snapshot) => snapshot
                            .filesystem_snapshot
                            .clone()
                            .map(|name| (entry.oplog_index, name)),
                        _ => None,
                    });
                Ok(record.filter(|(_, name)| {
                    oplog.iter().any(|entry| {
                        matches!(
                            &entry.entry,
                            PublicOplogEntry::SnapshotConfirmed(confirmed)
                                if confirmed.filesystem_snapshot == *name
                        )
                    })
                }))
            },
        )
        .await
    }

    /// Stops the agent, starts it again and gives the kinds of the oplog entries that the start
    /// and one `describe` wrote up to the end of `describe`, and the tree that `describe` gave.
    async fn restart_and_describe(
        &self,
        executor: &TestWorkerExecutor,
        context: &TestContext,
    ) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        self.stop(executor, context).await?;
        let before = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .len();
        executor.resume(&self.worker_id, false).await?;
        let tree = self.describe(executor).await?;
        let kinds = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .skip(before)
            .map(|entry| entry_kind(&entry.entry))
            .scan(false, |finished, kind| {
                (!*finished).then(|| {
                    *finished = kind == "AgentInvocationFinished";
                    kind
                })
            })
            .collect();
        Ok((kinds, tree))
    }

    /// Stops the agent once it is idle.
    async fn stop(
        &self,
        executor: &TestWorkerExecutor,
        context: &TestContext,
    ) -> anyhow::Result<()> {
        poll_some(
            Duration::from_secs(10),
            "the agent to stop when idle",
            || async {
                Ok(executor
                    .stop_worker_if_idle(&self.owned(context))
                    .await?
                    .then_some(()))
            },
        )
        .await
    }

    /// Asks for a manual update to a new revision with `files`, and waits until the oplog holds
    /// one more update outcome. Gives the new component.
    async fn manual_update(
        &self,
        executor: &TestWorkerExecutor,
        files: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto> {
        let outcomes = self.update_results(executor).await?.len();
        let updated = executor
            .update_component_with_files(
                &self.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                files,
            )
            .await?;
        executor
            .manual_update_worker(&self.worker_id, updated.revision, false)
            .await?;
        poll_some(
            UPDATE_TIMEOUT,
            "the outcome of the manual update",
            || async { Ok((self.update_results(executor).await?.len() > outcomes).then_some(())) },
        )
        .await?;
        Ok(updated)
    }

    /// Asks for an automatic update to a new revision with the same initial files, and waits
    /// until the agent runs on it. Gives the agent on the new revision and the index of the
    /// snapshot record that the update restored, when it was a snapshot-assisted update.
    async fn automatic_update(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<(Agent, Option<OplogIndex>)> {
        let updated = executor
            .update_component_with_files(
                &self.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await?;
        executor
            .auto_update_worker(&self.worker_id, updated.revision, false)
            .await?;
        let metadata = executor
            .wait_for_component_revision(&self.worker_id, updated.revision, Duration::from_secs(60))
            .await?;
        let selected = successful_updates(&metadata).rev().find_map(|update| {
            update
                .snapshot_assisted_details
                .as_ref()
                .map(|details| details.snapshot_index)
        });
        Ok((
            Agent {
                component: updated,
                agent: self.agent.clone(),
                worker_id: self.worker_id.clone(),
            },
            selected,
        ))
    }

    /// Asks for an automatic update to the revision of `target`, and waits until the oplog holds
    /// one more update outcome.
    async fn automatic_update_to(
        &self,
        executor: &TestWorkerExecutor,
        target: &ComponentDto,
    ) -> anyhow::Result<()> {
        let outcomes = self.update_results(executor).await?.len();
        executor
            .auto_update_worker(&self.worker_id, target.revision, false)
            .await?;
        poll_some(
            UPDATE_TIMEOUT,
            "the outcome of the automatic update",
            || async { Ok((self.update_results(executor).await?.len() > outcomes).then_some(())) },
        )
        .await
    }

    /// The snapshot record and its filesystem snapshot name that the last successful
    /// snapshot-assisted update of the agent restored.
    async fn assisted_selection(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<Option<(OplogIndex, Option<String>)>> {
        let metadata = executor.get_worker_metadata(&self.worker_id).await?;
        Ok(successful_updates(&metadata)
            .next_back()
            .and_then(|update| update.snapshot_assisted_details.as_ref())
            .map(|details| (details.snapshot_index, details.filesystem_snapshot.clone())))
    }

    /// The same agent on the revision of `component`.
    fn on(&self, component: &ComponentDto) -> Agent {
        Agent {
            component: component.clone(),
            agent: self.agent.clone(),
            worker_id: self.worker_id.clone(),
        }
    }

    /// The index of the newest snapshot record of the agent.
    async fn newest_record(&self, executor: &TestWorkerExecutor) -> anyhow::Result<OplogIndex> {
        executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .iter()
            .rev()
            .find_map(|entry| {
                matches!(entry.entry, PublicOplogEntry::Snapshot(_)).then_some(entry.oplog_index)
            })
            .ok_or_else(|| anyhow!("the agent has no snapshot record"))
    }

    /// Asks for an update to a new revision with the same initial files, and gives the new
    /// component.
    async fn new_revision(&self, executor: &TestWorkerExecutor) -> anyhow::Result<ComponentDto> {
        executor
            .update_component_with_files(
                &self.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await
    }

    /// The outcome of each update in the oplog, in oplog order.
    async fn update_results(&self, executor: &TestWorkerExecutor) -> anyhow::Result<Vec<String>> {
        Ok(executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::SuccessfulUpdate(updated) => {
                    Some(format!("updated to {:?}", updated.target_revision))
                }
                PublicOplogEntry::FailedUpdate(failed) => Some(format!(
                    "failed to update to {:?}: {}",
                    failed.target_revision,
                    failed.details.unwrap_or_default()
                )),
                _ => None,
            })
            .collect())
    }
}

/// The name of the kind of `entry`, without its fields.
fn entry_kind(entry: &PublicOplogEntry) -> String {
    let text = format!("{entry:?}");
    text.split(['(', ' ', '{'])
        .next()
        .unwrap_or_default()
        .to_string()
}

/// What the oplog of an agent holds about snapshots, in oplog order.
#[derive(Debug, Default)]
struct Records {
    snapshots: Box<[Option<Box<str>>]>,
    confirmations: Box<[Box<str>]>,
    failed_updates: Box<[Box<str>]>,
}

impl Records {
    /// The filesystem snapshot name of the newest snapshot record with a name.
    fn newest_name(&self) -> Option<String> {
        self.snapshots
            .iter()
            .rev()
            .flatten()
            .next()
            .map(|name| name.to_string())
    }

    /// The filesystem snapshot name of the oldest snapshot record with a name.
    fn oldest_name(&self) -> Option<String> {
        self.snapshots
            .iter()
            .flatten()
            .next()
            .map(|name| name.to_string())
    }

    /// Whether a confirmation record confirms `name`.
    fn is_confirmed(&self, name: &str) -> bool {
        self.confirmations
            .iter()
            .any(|confirmed| &**confirmed == name)
    }
}

/// How long a test waits for a snapshot record, a confirmation or an upload.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a test waits for the outcome of an update, or for the store after a retention.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60);

/// How often [`poll_some`] checks.
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Calls `check` every [`SNAPSHOT_POLL_INTERVAL`] until it gives a value, for at most `timeout`,
/// as [`poll_until`] does. `check` gives `None` while the condition does not hold.
async fn poll_some<T, Check, Checking>(
    timeout: Duration,
    what: impl std::fmt::Display,
    check: Check,
) -> anyhow::Result<T>
where
    Check: Fn() -> Checking,
    Checking: std::future::Future<Output = anyhow::Result<Option<T>>>,
{
    // The first check comes after one interval, not at once. Some checks act, such as a
    // `describe` that takes a pending snapshot, and an immediate first check changes when.
    tokio::time::sleep(SNAPSHOT_POLL_INTERVAL).await;
    poll_until(
        timeout.saturating_sub(SNAPSHOT_POLL_INTERVAL),
        SNAPSHOT_POLL_INTERVAL,
        what,
        || {
            let checking = check();
            async move { Ok(checking.await?.ok_or_else(|| "not yet".to_string())) }
        },
    )
    .await
}

/// The shape of the invocation entries of an oplog after a restart.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InvocationShape {
    /// Each idempotency key whose invocation has no `AgentInvocationFinished`, or more than one.
    pub(crate) not_finished_once: Box<[Box<str>]>,
    /// The index of each durable-call `Start` without an `End` or a `Cancelled`.
    pub(crate) starts_without_terminal: Box<[u64]>,
    /// The index of each durable-call `Start`, `End` or `Cancelled` in a gap between
    /// invocations: after an `AgentInvocationFinished` and before the next
    /// `AgentInvocationStarted`, or the end.
    pub(crate) durable_calls_between_invocations: Box<[u64]>,
    /// The number of finished `apply` invocations.
    pub(crate) applied: usize,
}

impl InvocationShape {
    /// The shape of a settled oplog without `apply` invocations: each invocation finished once,
    /// each durable call ended, and no durable call between invocations.
    pub(crate) fn settled() -> Self {
        Self {
            not_finished_once: Box::default(),
            starts_without_terminal: Box::default(),
            durable_calls_between_invocations: Box::default(),
            applied: 0,
        }
    }
}

/// Reads the shape of the invocation entries of `oplog`, whose first entry is at index 1. An
/// `AgentInvocationFinished` belongs to the `AgentInvocationStarted` before it.
pub(crate) fn invocation_shape(oplog: &[OplogEntry]) -> InvocationShape {
    let (finished, _) = oplog.iter().fold(
        (std::collections::BTreeMap::<String, usize>::new(), None),
        |(mut finished, current), entry| match entry {
            OplogEntry::AgentInvocationStarted {
                invocation_id: idempotency_key,
                ..
            } => {
                let key = idempotency_key.to_string();
                finished.entry(key.clone()).or_insert(0);
                (finished, Some(key))
            }
            OplogEntry::AgentInvocationFinished { .. } => {
                *finished
                    .entry(current.unwrap_or_else(|| "<no started invocation>".to_string()))
                    .or_insert(0) += 1;
                (finished, None)
            }
            _ => (finished, current),
        },
    );
    let indexed = || (1u64..).zip(oplog.iter());
    let terminated = indexed()
        .filter_map(|(_, entry)| match entry {
            OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. } => {
                Some(u64::from(*start_index))
            }
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    InvocationShape {
        not_finished_once: finished
            .into_iter()
            .filter(|(_, count)| *count != 1)
            .map(|(key, count)| format!("{key}: {count}").into_boxed_str())
            .collect(),
        starts_without_terminal: indexed()
            .filter(|(index, entry)| {
                matches!(entry, OplogEntry::Start { .. }) && !terminated.contains(index)
            })
            .map(|(index, _)| index)
            .collect(),
        durable_calls_between_invocations: indexed()
            .scan(false, |between, (index, entry)| {
                let durable_call = *between
                    && matches!(
                        entry,
                        OplogEntry::Start { .. }
                            | OplogEntry::End { .. }
                            | OplogEntry::Cancelled { .. }
                    );
                match entry {
                    OplogEntry::AgentInvocationFinished { .. } => *between = true,
                    OplogEntry::AgentInvocationStarted { .. } => *between = false,
                    _ => {}
                }
                Some(durable_call.then_some(index))
            })
            .flatten()
            .collect(),
        applied: oplog
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    OplogEntry::AgentInvocationFinished { method_name: Some(name), .. }
                        if name == "apply"
                )
            })
            .count(),
    }
}

/// Runs `future` and gives its output with the time it took.
async fn timed<T>(future: impl std::future::Future<Output = T>) -> (T, Duration) {
    let started = std::time::Instant::now();
    let output = future.await;
    (output, started.elapsed())
}

impl Agent {
    /// A target of a fork of this agent, which does not exist yet: an agent without a key, at a
    /// fresh ID with the type tag of this agent. `_name` only labels the target in the test.
    fn fork_target(&self, _name: &str) -> anyhow::Result<Agent> {
        let type_id = self
            .worker_id
            .agent_id
            .type_id()
            .ok_or_else(|| anyhow!("the agent has no agent type"))?;
        Ok(Agent {
            component: self.component.clone(),
            worker_id: OwnedAgentId::new(self.worker_id.environment_id, &AgentId::random(type_id)),
            agent: None,
        })
    }

    /// Forks `self` at `cut` into `target`.
    async fn fork_into(
        &self,
        executor: &TestWorkerExecutor,
        target: &Agent,
        cut: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId> {
        executor
            .fork_worker_to(&self.worker_id, &target.worker_id.agent_id, cut)
            .await
    }

    /// The index of the oldest oplog entry that `matches`.
    async fn first_index(
        &self,
        executor: &TestWorkerExecutor,
        matches: impl Fn(&PublicOplogEntry) -> bool,
    ) -> anyhow::Result<OplogIndex> {
        executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .find(|entry| matches(&entry.entry))
            .map(|entry| entry.oplog_index)
            .ok_or_else(|| anyhow!("no oplog entry matches"))
    }
}

/// The names of the manual-update snapshots of the incarnation in `store`.
async fn update_names(
    store: &TestFilesystemSnapshotStore,
    incarnation: &(OwnedAgentId, AgentFingerprint),
) -> Vec<String> {
    store
        .snapshot_names(&incarnation.0, incarnation.1)
        .await
        .into_iter()
        .filter(|name| name.starts_with("u-"))
        .collect()
}

fn write(path: &'static str) -> Operation {
    Operation::Write {
        path,
        content: path,
    }
}

/// The line of `describe` for a written file whose content is its path.
fn written(path: &str) -> String {
    format!(r#"{path} file links=1 writable=true content="{path}""#)
}

/// Waits until the oplog of `worker_id` holds, after its last `AgentInvocationFinished`, a
/// snapshot record with a name, and a confirmation of that name. The caller calls it after an
/// invocation that ends at a snapshot boundary, so the record is the snapshot of that invocation,
/// and no snapshot record is waiting for its upload when the wait ends.
pub(crate) async fn newest_snapshot_confirmed(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::OwnedAgentId,
) -> anyhow::Result<()> {
    poll_some(
        SNAPSHOT_TIMEOUT,
        "the newest snapshot to be confirmed",
        || async {
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let after_last_invocation = oplog
                .iter()
                .rposition(|entry| {
                    matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                })
                .map_or(&oplog[..], |last| &oplog[last..]);
            let newest = after_last_invocation
                .iter()
                .rev()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Snapshot(snapshot) => snapshot.filesystem_snapshot.clone(),
                    _ => None,
                });
            Ok(newest.filter(|name| {
                oplog.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::SnapshotConfirmed(confirmed)
                            if &confirmed.filesystem_snapshot == name
                    )
                })
            }))
        },
    )
    .await
    .map(|_| ())
}

mod assisted_updates;
mod file_reads;
mod generated_histories;
mod manual_updates;
mod never_live;
mod record_selection;
mod revert_fork_delete;
mod sqlite;
mod uploads;
mod without_snapshots;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native;

#[cfg(target_os = "macos")]
mod macos;
