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

//! Never-live forks: a marked agent replays its history on an automatic update, writes one
//! update outcome and stops. It never runs guest code live and never reaches a peer.

use crate::Tracing;
use anyhow::anyhow;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::component::{ComponentDto, ComponentRevision};
use golem_common::model::durable_stream::StreamSessionRecord;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::public_oplog_entry::FailedUpdateParams;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex, UpdateFailureClass};
use golem_common::model::{AgentStatus, OplogIndex, OwnedAgentId};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

mod cancels;
mod hooks;
mod http_bodies;
mod initializers;
mod lifecycle;
mod peers;
mod processors;
mod settlers;
mod sockets;
mod streams;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v3")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_initializer")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// An executor whose fork activation stays local, with one stored component. Its key-value
/// storage counts every operation by label in `storage`: `"get"` counts the key reads of user
/// buckets.
pub(crate) struct Fixture {
    pub(crate) executor: TestWorkerExecutor,
    pub(crate) context: TestContext,
    pub(crate) component: ComponentDto,
    pub(crate) storage: KeyValueStorageFaults,
    overrides: TestExecutorOverrides,
}

impl Fixture {
    pub(crate) async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        component: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let storage = KeyValueStorageFaults::default();
        let executor = Self::executor(deps, &context, &storage, overrides.clone()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        Ok(Self {
            executor,
            context,
            component,
            storage,
            overrides,
        })
    }

    async fn executor(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        storage: &KeyValueStorageFaults,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<TestWorkerExecutor> {
        let storage = storage.clone();
        crate::fork::start_with_local_resume_and(
            deps,
            context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new(move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, storage.clone()))
                })),
                ..overrides
            },
        )
        .await
    }

    /// Stops the executor and starts it again over the same storage and overrides.
    pub(crate) async fn restarted(
        self,
        deps: &WorkerExecutorTestDependencies,
    ) -> anyhow::Result<Self> {
        let Self {
            executor,
            context,
            component,
            storage,
            overrides,
        } = self;
        drop(executor);
        let executor = Self::executor(deps, &context, &storage, overrides.clone()).await?;
        Ok(Self {
            executor,
            context,
            component,
            storage,
            overrides,
        })
    }

    /// A newer revision of the component, from the WASM file `wasm`.
    pub(crate) async fn newer_revision(&self, wasm: &str) -> anyhow::Result<ComponentRevision> {
        Ok(self
            .executor
            .update_component(&self.component.id, wasm)
            .await?
            .revision)
    }
}

/// The overrides that take a snapshot after every invocation.
pub(crate) fn snapshot_every_invocation() -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        ..Default::default()
    }
}

/// The index of the last entry of the agent's oplog.
pub(crate) async fn tip(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<OplogIndex> {
    executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .map(|entry| entry.oplog_index)
        .ok_or_else(|| anyhow!("the oplog of {worker_id} is empty"))
}

/// Forks `source_id` at `cut` with the never-live mark and requests an automatic update of the
/// fork to `revision`.
pub(crate) async fn fork_and_update(
    executor: &TestWorkerExecutor,
    source_id: &OwnedAgentId,
    cut: OplogIndex,
    revision: ComponentRevision,
) -> anyhow::Result<OwnedAgentId> {
    let fork = executor.fork_worker_never_live(source_id, cut).await?;
    executor.auto_update_worker(&fork, revision, false).await?;
    Ok(fork)
}

/// [`fork_and_update`], and the update outcomes of the fork once it has one and is unloaded.
pub(crate) async fn marked_update(
    executor: &TestWorkerExecutor,
    source_id: &OwnedAgentId,
    cut: OplogIndex,
    revision: ComponentRevision,
) -> anyhow::Result<(OwnedAgentId, Vec<PublicOplogEntryWithIndex>)> {
    let fork = fork_and_update(executor, source_id, cut, revision).await?;
    let outcomes = settled_update_outcomes(executor, &fork, cut).await?;
    Ok((fork, outcomes))
}

/// Forks `source_id` at `cut` without the mark, applies an automatic update to `revision` and
/// returns its first update outcome.
pub(crate) async fn unmarked_update(
    executor: &TestWorkerExecutor,
    source_id: &OwnedAgentId,
    cut: OplogIndex,
    revision: ComponentRevision,
) -> anyhow::Result<PublicOplogEntryWithIndex> {
    let twin = executor.fork_worker(source_id, cut).await?;
    executor.auto_update_worker(&twin, revision, false).await?;
    Ok(wait_for_update_outcomes(executor, &twin, cut, 1, false)
        .await?
        .remove(0))
}

/// Asserts that an agent stopped for good after its updates: it is unloaded, holds no
/// pending update, and ran exactly `generations` instances. A never-live agent starts only for a
/// pending update, so once it is unloaded without one, no later instance can make the count
/// higher. A never-live fork is not resumed, so each of its instances is the generation of one
/// update.
pub(crate) async fn assert_stopped_for_good(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    generations: usize,
) -> anyhow::Result<()> {
    assert!(
        !executor.worker_is_loaded(worker_id).await,
        "{worker_id} is still loaded"
    );
    let metadata = executor.get_worker_metadata(worker_id).await?;
    assert!(
        !metadata.updates.iter().any(|update| matches!(
            update,
            golem_common::model::agent::UpdateRecord::PendingUpdate(_)
        )),
        "{:?}",
        metadata.updates
    );
    assert_eq!(
        executor.instance_load_count(&worker_id.agent_id),
        generations,
        "{worker_id} did not run exactly one instance for each update"
    );
    Ok(())
}

/// The update outcomes after `after` of the agent's oplog once it holds one and the agent is
/// unloaded. A fork cut at `after` copies the update outcomes of its source before it.
pub(crate) async fn settled_update_outcomes(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    after: OplogIndex,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    wait_for_update_outcomes(executor, worker_id, after, 1, true).await
}

/// Waits until the agent's oplog holds at least `count` update outcomes after `after`, and, when
/// `unloaded`, the agent is unloaded, and returns those outcomes.
pub(crate) async fn wait_for_update_outcomes(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    after: OplogIndex,
    count: usize,
    unloaded: bool,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let outcomes = update_outcomes(executor, worker_id)
                .await?
                .into_iter()
                .filter(|entry| entry.oplog_index > after)
                .collect::<Vec<_>>();
            if outcomes.len() >= count && (!unloaded || !executor.worker_is_loaded(worker_id).await)
            {
                break anyhow::Ok(outcomes);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("{worker_id} did not get {count} update outcomes after {after}"))?
}

pub(crate) async fn update_outcomes(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    Ok(executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                entry.entry,
                PublicOplogEntry::SuccessfulUpdate(_) | PublicOplogEntry::FailedUpdate(_)
            )
        })
        .collect())
}

/// The one outcome of `outcomes`, which must be a failed update.
pub(crate) fn the_failure(
    outcomes: &[PublicOplogEntryWithIndex],
) -> anyhow::Result<&FailedUpdateParams> {
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    match &outcomes[0].entry {
        PublicOplogEntry::FailedUpdate(failed) => Ok(failed),
        _ => Err(anyhow!("the update did not fail: {outcomes:?}")),
    }
}

/// Asserts that `failed` is a never-live refusal: the class `NotReplayable`, the code
/// `UPDATE_NOT_REPLAYABLE`, and, if given, the refused boundary `refused` in the details.
pub(crate) fn assert_not_replayable(failed: &FailedUpdateParams, refused: Option<&str>) {
    assert_eq!(
        failed.failure_class,
        UpdateFailureClass::NotReplayable,
        "{failed:?}"
    );
    let details = failed.details.as_deref().unwrap_or_default();
    assert!(
        details.starts_with("UPDATE_NOT_REPLAYABLE: "),
        "the code is not UPDATE_NOT_REPLAYABLE: {failed:?}"
    );
    if let Some(refused) = refused {
        assert!(
            details.contains(refused),
            "the refused boundary {refused} is not named: {failed:?}"
        );
    }
}

/// Asserts that `outcomes` are exactly `count` successful updates.
pub(crate) fn assert_successes(outcomes: &[PublicOplogEntryWithIndex], count: usize) {
    assert_eq!(outcomes.len(), count, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome.entry, PublicOplogEntry::SuccessfulUpdate(_))),
        "{outcomes:?}"
    );
}

/// The index of the last `Start` after `after` of `agent_id` that has no `End`, once there is
/// one.
pub(crate) async fn incomplete_start(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
    after: OplogIndex,
) -> anyhow::Result<OplogIndex> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
            let ended: Vec<OplogIndex> = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => Some(end.start_index),
                    _ => None,
                })
                .collect();
            if let Some(start) = oplog.iter().rev().find(|entry| {
                entry.oplog_index > after
                    && matches!(entry.entry, PublicOplogEntry::Start(_))
                    && !ended.contains(&entry.oplog_index)
            }) {
                break anyhow::Ok(start.oplog_index);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

/// The kinds of the entries after `after`, in oplog order.
pub(crate) fn entry_kinds(oplog: &[PublicOplogEntryWithIndex], after: OplogIndex) -> Vec<String> {
    oplog
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .map(|entry| {
            let rendered = format!("{:?}", entry.entry);
            rendered
                .split(['(', ' ', '{'])
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// Checks that `kinds` are the entries of one automatic update: its `PendingUpdate` entries (the
/// admission and the chosen strategy), then exactly one outcome.
pub(crate) fn assert_only_update_entries(kinds: &[String]) {
    let (outcome, pending) = kinds.split_last().expect("no entries were appended");
    assert!(
        !pending.is_empty() && pending.iter().all(|kind| kind == "PendingUpdate"),
        "{kinds:?}"
    );
    assert!(
        outcome == "SuccessfulUpdate" || outcome == "FailedUpdate",
        "{kinds:?}"
    );
}

/// Entries that only a live generation appends.
fn live_entries(oplog: &[PublicOplogEntryWithIndex], after: OplogIndex) -> Vec<String> {
    oplog
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .filter(|entry| {
            matches!(
                entry.entry,
                PublicOplogEntry::AgentInvocationStarted(_)
                    | PublicOplogEntry::AgentInvocationFinished(_)
                    | PublicOplogEntry::Start(_)
                    | PublicOplogEntry::End(_)
                    | PublicOplogEntry::Error(_)
                    | PublicOplogEntry::Snapshot(_)
            )
        })
        .map(|entry| format!("{}: {:?}", entry.oplog_index, entry.entry))
        .collect()
}

/// Asserts that `error` refuses `agent` as never-live. An invocation carries the worker error in
/// its [`InvocationError`](golem_test_framework::dsl::invocation_error::InvocationError); an
/// update request returns it directly.
fn assert_never_live_refusal(error: &anyhow::Error, agent: &OwnedAgentId) {
    use golem_test_framework::dsl::invocation_error::InvocationErrorExt;
    assert!(
        matches!(
            error
                .worker_error()
                .or_else(|| error.downcast_ref::<WorkerExecutorError>()),
            Some(WorkerExecutorError::AgentNeverLive { agent_id }) if *agent_id == agent.agent_id
        ),
        "{error:?}"
    );
}

/// A never-live fork refuses invocations, shows the `Sandboxed` status, refuses a manual update,
/// and replays its history on an automatic update to its own revision: one `SuccessfulUpdate`,
/// no live work, and no further start. A fork of it is never-live too. An ordinary agent still
/// refuses an update to its own revision.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_replays_an_update_to_its_own_revision_and_never_goes_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        ..
    } = Fixture::start(last_unique_id, deps, agent_update_v1, Default::default()).await?;
    let source = agent_key!("SnapshotUpdateTest");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &source, "pre_snapshot_value", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &source, "stable_value", data_value!())
        .await?;
    let cut = tip(&executor, &source_id).await?;

    let fork = executor.fork_worker_never_live(&source_id, cut).await?;

    let refused = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &fork,
        None,
        "accumulated_value",
        data_value!(),
    )
    .await
    .expect_err("a never-live fork refuses an invocation");
    assert_never_live_refusal(&refused, &fork);
    let metadata = executor.get_worker_metadata(&fork).await?;
    assert_eq!(metadata.status, AgentStatus::Sandboxed);
    assert!(metadata.underlying_status.is_some());

    let before_update = tip(&executor, &fork).await?;
    let refused = executor
        .manual_update_worker(&fork, component.revision, false)
        .await
        .expect_err("a never-live fork refuses a manual update");
    assert_never_live_refusal(&refused, &fork);
    assert_eq!(tip(&executor, &fork).await?, before_update);

    executor
        .auto_update_worker(&fork, component.revision, false)
        .await?;
    assert_successes(
        &settled_update_outcomes(&executor, &fork, before_update).await?,
        1,
    );
    let oplog = executor.get_oplog(&fork, OplogIndex::INITIAL).await?;
    assert_eq!(live_entries(&oplog, before_update), Vec::<String>::new());
    let metadata = executor.get_worker_metadata(&fork).await?;
    assert_eq!(metadata.status, AgentStatus::Sandboxed);
    assert_eq!(metadata.component_revision, component.revision);

    let second = executor
        .fork_worker(&fork, tip(&executor, &fork).await?)
        .await?;
    assert_eq!(
        executor.get_worker_metadata(&second).await?.status,
        AgentStatus::Sandboxed
    );

    executor
        .auto_update_worker(&source_id, component.revision, false)
        .await
        .expect_err("an ordinary agent refuses an update to its own revision");
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &source, "accumulated_value", data_value!())
            .await?
            .into_typed::<u32>()?,
        11
    );
    Ok(())
}

/// A never-live fork of a failed agent refuses an invocation as never-live: the mark is checked
/// before the failed status it copied from its source.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_of_a_failed_agent_refuses_an_invocation_as_never_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        ..
    } = Fixture::start(last_unique_id, deps, agent_sdk_rust, Default::default()).await?;
    let source = agent_key!("RustMethodFailure", "never-live-failed-source");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &source, "panic", data_value!())
        .await
        .expect_err("the source fails");
    executor
        .wait_for_status(&source_id, AgentStatus::Failed, Duration::from_secs(10))
        .await?;

    let fork = executor
        .fork_worker_never_live(&source_id, tip(&executor, &source_id).await?)
        .await?;
    let metadata = executor.get_worker_metadata(&fork).await?;
    assert_eq!(metadata.status, AgentStatus::Sandboxed);
    assert_eq!(metadata.underlying_status, Some(AgentStatus::Failed));

    let refused = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &fork,
        None,
        "value",
        data_value!(),
    )
    .await
    .expect_err("a never-live fork refuses an invocation");
    assert_never_live_refusal(&refused, &fork);
    Ok(())
}

/// A never-live fork cut after a periodic snapshot record gets an automatic update to a newer
/// revision with the same code. The record is the baseline of the update, so the target's load
/// hook runs, and it reads a key: a remote read, which read-only strictness admits in a load hook.
/// The never-live rule admits only local reads, so it refuses the call before it reaches the
/// store, and the update fails as not replayable. The control, an unmarked fork of the same cut,
/// reads the key and succeeds.
#[test]
#[timeout("4m")]
async fn a_key_value_read_in_the_load_hook_of_a_never_live_fork_is_refused_as_not_replayable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v3")] agent_update_v3: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        storage,
        ..
    } = Fixture::start(
        last_unique_id,
        deps,
        agent_update_v3,
        snapshot_every_invocation(),
    )
    .await?;
    let source = agent_key!("KeyValueLoadTest");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &source, "set", data_value!(42u64))
        .await?;
    let snapshot = executor
        .wait_for_snapshot_after(
            &source_id,
            OplogIndex::INITIAL,
            golem_test_framework::dsl::SETTLE_TIMEOUT,
        )
        .await?;
    let cut = tip(&executor, &source_id).await?;
    assert!(snapshot <= cut);
    let target = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    let reads = storage.calls("get");
    let (marked, outcomes) = marked_update(&executor, &source_id, cut, target.revision).await?;
    assert_eq!(storage.calls("get"), reads);
    let failed = the_failure(&outcomes)?;
    assert_not_replayable(failed, None);
    assert!(
        failed.snapshot_assisted_details.is_some(),
        "the record is not the baseline: {failed:?}"
    );
    assert!(
        failed
            .details
            .as_deref()
            .is_some_and(|details| details.contains("keyvalue")),
        "the refused function is not named: {failed:?}"
    );
    assert_eq!(
        executor
            .get_worker_metadata(&marked)
            .await?
            .component_revision,
        component.revision
    );

    let unmarked = unmarked_update(&executor, &source_id, cut, target.revision).await?;
    assert!(
        matches!(unmarked.entry, PublicOplogEntry::SuccessfulUpdate(_)),
        "{unmarked:?}"
    );
    assert_eq!(storage.calls("get"), reads + 1);
    Ok(())
}

/// The load hook of a `ToolStreamingCaller` constructs the tool attachment that its environment
/// names. Each constructor checks the never-live mark before the read-only rule: a never-live
/// fork updated to a newer revision with the same code loads the snapshot of its source, and its
/// update fails as not replayable with the constructor named, before the constructor creates
/// anything. The unmarked controls are in the tool-streaming snapshot tests, where the same load
/// hooks fail by the read-only rule.
#[test]
#[timeout("4m")]
async fn a_tool_attachment_constructor_in_the_load_hook_of_a_never_live_fork_is_refused_as_not_replayable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        ..
    } = Fixture::start(last_unique_id, deps, caller, snapshot_every_invocation()).await?;
    let mut sources = Vec::new();
    for (mode, constructor) in [
        ("load-stdin", "golem::tool::host::create-stdin"),
        ("load-output", "golem::tool::host::create-output"),
        ("load-stream", "golem::tool::host::create-stdin-from-stream"),
    ] {
        let agent = agent_key!("ToolStreamingCaller", format!("never-live-{mode}"));
        let source_id = executor
            .start_agent_with(
                &component.id,
                agent.clone(),
                std::collections::HashMap::from([(
                    "SNAPSHOT_ATTACHMENTS".to_string(),
                    mode.to_string(),
                )]),
                Vec::new(),
            )
            .await?;
        executor
            .invoke_and_await_agent(&component, &agent, "replay_probe", data_value!())
            .await?;
        executor
            .wait_for_snapshot_after(
                &source_id,
                OplogIndex::INITIAL,
                golem_test_framework::dsl::SETTLE_TIMEOUT,
            )
            .await?;
        let cut = tip(&executor, &source_id).await?;
        sources.push((mode, constructor, source_id, cut));
    }
    let target = executor
        .update_component(&component.id, "golem_it_tool_streaming_rust_caller_release")
        .await?;

    for (mode, constructor, source_id, cut) in sources {
        let (fork, outcomes) = marked_update(&executor, &source_id, cut, target.revision).await?;
        let failed = the_failure(&outcomes)?;
        assert_not_replayable(failed, Some(constructor));
        assert!(
            failed.snapshot_assisted_details.is_some(),
            "{mode}: the snapshot is not the baseline: {failed:?}"
        );
        let tool_starts = executor
            .get_oplog(&fork, OplogIndex::INITIAL)
            .await?
            .iter()
            .filter(|entry| entry.oplog_index > cut)
            .filter(|entry| {
                matches!(&entry.entry,
                    PublicOplogEntry::Start(start) if start.function_name.starts_with("golem::tool::"))
            })
            .count();
        assert_eq!(
            tool_starts, 0,
            "{mode}: the refused constructor started a call"
        );
    }
    Ok(())
}

/// A recorded result is admitted. A source reads a key of the bucket
/// `snapshot-load` and the oplog records the read. A never-live fork cut after it, updated to its
/// own revision, replays the recorded value: the store counts no further read and the update
/// succeeds. The same read executing now is refused (see the load-hook test above).
#[test]
#[timeout("4m")]
async fn a_recorded_key_value_read_replays_on_a_never_live_fork_without_reaching_the_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let Fixture {
        executor,
        component,
        storage,
        ..
    } = Fixture::start(last_unique_id, deps, host_api_tests, Default::default()).await?;
    let source = agent_key!("KeyValue", "never-live-recorded-read");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &source,
            "set",
            data_value!("snapshot-load".to_string(), "k".to_string(), vec![7u8]),
        )
        .await?;
    let reads = storage.calls("get");
    let value = executor
        .invoke_and_await_agent(
            &component,
            &source,
            "get",
            data_value!("snapshot-load".to_string(), "k".to_string()),
        )
        .await?
        .into_typed::<Option<Vec<u8>>>()?;
    assert_eq!(value, Some(vec![7u8]));
    assert_eq!(storage.calls("get"), reads + 1);
    let cut = tip(&executor, &source_id).await?;

    let (_, outcomes) = marked_update(&executor, &source_id, cut, component.revision).await?;
    assert_successes(&outcomes, 1);
    assert_eq!(storage.calls("get"), reads + 1);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn never_live_reveal_replays_completed_revisions_but_does_not_repair_a_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let Fixture {
        executor,
        context,
        component,
        ..
    } = Fixture::start(
        last_unique_id,
        deps,
        guest,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::Disabled
            })),
            ..Default::default()
        }
        .with_environment_state(&secrets),
    )
    .await?;
    secrets.set_agent_secret(AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["secretPath".to_string()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("snapshot-secret-value".to_string())),
        destinations: vec![],
        oauth: None,
    });
    let source = agent_key!("SecretHandleAgent", "never-live-reveal");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let revealed: Result<String, String> = executor
        .invoke_and_await_typed(&component, &source, "reveal_secret_digest", data_value!())
        .await?;
    assert_eq!(
        revealed,
        Ok("c9eed3660ac3700afe55aea22b486bf7e3cad726b90778ce4428f9bb472b8490".to_string())
    );
    let source_history = executor.get_oplog(&source_id, OplogIndex::INITIAL).await?;
    let starts = source_history.starts_of("golem::secrets::reveal::reveal");
    assert_eq!(starts.len(), 1);
    let start = starts[0].oplog_index;
    for (cut, completed) in [(tip(&executor, &source_id).await?, true), (start, false)] {
        let before = secrets.agent_secret_revision_lookups();
        let (fork, outcomes) =
            marked_update(&executor, &source_id, cut, component.revision).await?;
        assert_successes(&outcomes, 1);
        assert_eq!(
            executor.get_worker_metadata(&fork).await?.status,
            AgentStatus::Sandboxed
        );
        let after = secrets.agent_secret_revision_lookups();
        assert!(after.starts_with(&before));
        let expected = if completed {
            vec![(
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Historical,
            )]
        } else {
            vec![]
        };
        assert_eq!(&after[before.len()..], &expected);
        let fork_history = executor.get_oplog(&fork, OplogIndex::INITIAL).await?;
        let fork_starts = fork_history.starts_of("golem::secrets::reveal::reveal");
        assert_eq!(fork_starts.len(), 1);
        assert_eq!(fork_starts[0].oplog_index, start);
        let original = source_history.call(start);
        let replayed = fork_history.call(start);
        if completed {
            assert_eq!(replayed.ends, original.ends);
            assert_eq!(replayed.deliveries, original.deliveries);
        } else {
            assert_eq!(replayed.terminal_count(), 0);
            assert!(replayed.deliveries.is_empty());
        }
        assert!(replayed.discards.is_empty());
        assert!(replayed.cancellations.is_empty());
        let appended: Vec<_> = fork_history
            .iter()
            .filter(|entry| entry.oplog_index > cut)
            .collect();
        let PublicOplogEntry::StreamSession(session) = &appended[0].entry else {
            panic!("the fork must append its cut receipt first");
        };
        let StreamSessionRecord::ForkCut(receipt) =
            StreamSessionRecord::from_value(session.record.value())?
        else {
            panic!("the first session record must describe the fork cut");
        };
        assert_eq!(receipt.cut_index, cut);
        assert_only_update_entries(&entry_kinds(&fork_history, appended[0].oplog_index));
    }
    Ok(())
}

/// A quota service that throttles until capacity becomes available, with an estimated wait
/// or `None` as for a capacity resource.
struct ThrottlingQuotaService {
    estimated_wait_nanos: Option<u64>,
    calls: std::sync::Mutex<Vec<&'static str>>,
    available: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl golem_worker_executor::services::quota::QuotaService for ThrottlingQuotaService {
    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: golem_common::model::quota::ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> golem_worker_executor::services::quota::LeaseInterest {
        self.calls.lock().unwrap().push("acquire");
        golem_worker_executor::services::quota::QuotaService::acquire(
            &golem_worker_executor::services::quota::UnlimitedQuotaService,
            environment_id,
            resource_name,
            expected_use,
            previous_credit,
            previous_credit_at,
        )
        .await
    }

    async fn reserve_grant(
        &self,
        interest: golem_worker_executor::services::quota::LeaseInterest,
        amount: u64,
    ) -> golem_worker_executor::services::quota::QuotaAllocation {
        self.calls.lock().unwrap().push("reserve");
        if self.available.load(std::sync::atomic::Ordering::SeqCst) {
            return golem_worker_executor::services::quota::QuotaService::reserve_grant(
                &golem_worker_executor::services::quota::UnlimitedQuotaService,
                interest,
                amount,
            )
            .await;
        }
        golem_worker_executor::services::quota::QuotaAllocation::InsufficientAllocation {
            enforcement_action: golem_common::model::quota::EnforcementAction::Throttle,
            estimated_wait_nanos: self.estimated_wait_nanos,
        }
    }

    async fn prepare_commit(
        &self,
        interest: golem_worker_executor::services::quota::LeaseInterest,
        reservation: golem_common::model::quota::Reservation,
        used: u64,
    ) -> golem_worker_executor::services::quota::QuotaSettlement {
        self.calls.lock().unwrap().push("commit");
        golem_worker_executor::services::quota::QuotaService::prepare_commit(
            &golem_worker_executor::services::quota::UnlimitedQuotaService,
            interest,
            reservation,
            used,
        )
        .await
    }
}

/// Scheduler storage that records the agent of every `Resume` it stores.
#[derive(Debug)]
struct RecordingResumes {
    inner: Arc<dyn golem_worker_executor::storage::scheduler::SchedulerStorage + Send + Sync>,
    resumed: Arc<std::sync::Mutex<Vec<OwnedAgentId>>>,
}

#[async_trait::async_trait]
impl golem_worker_executor::storage::scheduler::SchedulerStorage for RecordingResumes {
    async fn insert(
        &self,
        id: golem_common::model::ScheduleId,
        due: jiff::Timestamp,
        shard: golem_common::model::ShardId,
        action: &[u8],
    ) -> Result<(), golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        if let golem_common::model::ScheduledAction::Resume { owned_agent_id, .. } =
            golem_common::serialization::deserialize(action).unwrap()
        {
            self.resumed.lock().unwrap().push(owned_agent_id);
        }
        self.inner.insert(id, due, shard, action).await
    }

    async fn cancel(
        &self,
        id: &golem_common::model::ScheduleId,
    ) -> Result<(), golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        self.inner.cancel(id).await
    }

    async fn claim_due(
        &self,
        now: jiff::Timestamp,
        assignment: &golem_common::model::ShardAssignment,
        limit: u32,
        ttl: Duration,
    ) -> Result<
        Vec<golem_worker_executor::storage::scheduler::ClaimedScheduledAction>,
        golem_worker_executor::storage::scheduler::SchedulerStorageError,
    > {
        self.inner.claim_due(now, assignment, limit, ttl).await
    }

    async fn count_due(
        &self,
        now: jiff::Timestamp,
        assignment: &golem_common::model::ShardAssignment,
    ) -> Result<u64, golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        self.inner.count_due(now, assignment).await
    }

    async fn extend_lease(
        &self,
        id: &golem_common::model::ScheduleId,
        owner: uuid::Uuid,
        until: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        self.inner.extend_lease(id, owner, until, now).await
    }

    async fn ack(
        &self,
        id: &golem_common::model::ScheduleId,
        owner: uuid::Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        self.inner.ack(id, owner, now).await
    }

    async fn get_action(
        &self,
        id: &golem_common::model::ScheduleId,
    ) -> Result<Option<Vec<u8>>, golem_worker_executor::storage::scheduler::SchedulerStorageError>
    {
        self.inner.get_action(id).await
    }

    async fn replace_action(
        &self,
        id: &golem_common::model::ScheduleId,
        expected_action: &[u8],
        action: &[u8],
        due: jiff::Timestamp,
    ) -> Result<bool, golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        self.inner
            .replace_action(id, expected_action, action, due)
            .await
    }

    async fn reschedule(
        &self,
        id: &golem_common::model::ScheduleId,
        owner: uuid::Uuid,
        due: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, golem_worker_executor::storage::scheduler::SchedulerStorageError> {
        self.inner.reschedule(id, owner, due, now).await
    }
}

/// A throttled source schedules a `Resume` and leaves its reserve incomplete. A never-live
/// fork stops at that incomplete call without asking the allocator or scheduling a wake,
/// including after a cold restart. Its automatic update succeeds without executing live.
#[test]
#[timeout("4m")]
async fn an_incomplete_quota_reserve_of_a_never_live_fork_schedules_no_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    replay_an_incomplete_quota_reserve_on_a_never_live_fork(
        last_unique_id,
        deps,
        host_api_tests,
        Some(3_600_000_000_000),
    )
    .await
}

/// A throttle without a wait estimate suspends the source without scheduling a wake.
/// Its never-live fork stops before executing the incomplete reserve and remains sandboxed.
#[test]
#[timeout("4m")]
async fn an_incomplete_quota_reserve_without_a_wait_keeps_its_fork_never_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    replay_an_incomplete_quota_reserve_on_a_never_live_fork(
        last_unique_id,
        deps,
        host_api_tests,
        None,
    )
    .await
}

async fn replay_an_incomplete_quota_reserve_on_a_never_live_fork(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    estimated_wait_nanos: Option<u64>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let resumed = Arc::new(std::sync::Mutex::new(Vec::<OwnedAgentId>::new()));
    let quota = Arc::new(ThrottlingQuotaService {
        estimated_wait_nanos,
        calls: Default::default(),
        available: Default::default(),
    });
    let overrides = TestExecutorOverrides {
        quota_service: Some(quota.clone()),
        wrap_scheduler_storage: Some(Arc::new({
            let resumed = resumed.clone();
            move |inner| {
                Arc::new(RecordingResumes {
                    inner,
                    resumed: resumed.clone(),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let source = agent_key!("QuotaApi", "never-live-throttle");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_agent(
            &component,
            &source,
            "reserve_and_commit",
            data_value!("never-live-rate".to_string(), 1u64, 1u64, 1u64),
        )
        .await?;
    executor
        .wait_for_status(&source_id, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;
    assert_eq!(
        resumed
            .lock()
            .unwrap()
            .iter()
            .filter(|agent| **agent == source_id)
            .count(),
        usize::from(estimated_wait_nanos.is_some()),
        "the source scheduled its resume only with a wait estimate"
    );
    let cut = tip(&executor, &source_id).await?;
    let source_oplog = executor.get_oplog(&source_id, OplogIndex::INITIAL).await?;
    let reserve = source_oplog.iter().find(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start) if start.function_name == "golem::quota::quota-token::reserve"))
        .expect("the source started its reserve").oplog_index;
    assert!(
        !source_oplog.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.start_index == reserve,
            PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == reserve,
            _ => false,
        }),
        "throttling leaves no reserve terminal to replay"
    );
    let source_calls = quota.calls.lock().unwrap().clone();
    assert_eq!(source_calls, vec!["acquire", "reserve"]);

    let fork = executor.fork_worker_never_live(&source_id, cut).await?;
    let forked = tip(&executor, &fork).await?;
    executor
        .auto_update_worker(&fork, component.revision, false)
        .await?;
    let outcomes = settled_update_outcomes(&executor, &fork, OplogIndex::NONE).await?;
    assert_successes(&outcomes, 1);
    assert_eq!(*quota.calls.lock().unwrap(), source_calls);
    let first_outcome = outcomes[0].oplog_index;
    assert_only_update_entries(&entry_kinds(
        &executor.get_oplog(&fork, OplogIndex::INITIAL).await?,
        forked,
    ));

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .auto_update_worker(&fork, component.revision, false)
        .await?;
    let outcomes = wait_for_update_outcomes(&executor, &fork, OplogIndex::NONE, 2, true).await?;
    assert_successes(&outcomes, 2);
    assert_eq!(*quota.calls.lock().unwrap(), source_calls);
    let oplog = executor.get_oplog(&fork, OplogIndex::INITIAL).await?;
    assert_only_update_entries(&entry_kinds(&oplog, first_outcome));

    assert!(
        !resumed.lock().unwrap().contains(&fork),
        "the never-live fork scheduled a resume: {:?}",
        resumed.lock().unwrap()
    );
    assert_eq!(
        executor.get_worker_metadata(&fork).await?.status,
        AgentStatus::Sandboxed
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_quota_throttle_wakes_and_retries_its_incomplete_reserve(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let quota = Arc::new(ThrottlingQuotaService {
        estimated_wait_nanos: Some(500_000_000),
        calls: Default::default(),
        available: Default::default(),
    });
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            quota_service: Some(quota.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .store()
        .await?;
    let agent = agent_key!("QuotaApi", "throttle-wake");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = golem_common::model::IdempotencyKey::fresh();
    let args = data_value!("wake-quota".to_string(), 1u64, 1u64, 1u64);
    executor
        .invoke_agent_with_key(&component, &agent, &key, "reserve_and_commit", args.clone())
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;
    quota
        .available
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // No caller resumes the agent: only the stored scheduler action can finish this invocation.
    executor
        .wait_for_status(&worker, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    golem_test_framework::dsl::within(
        Duration::from_secs(30),
        "the scheduled quota wake to retry and complete the original reserve",
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "reserve_and_commit",
            args,
        ),
    )
    .await??;
    let calls = quota.calls.lock().unwrap().clone();
    assert!(calls.iter().filter(|call| **call == "reserve").count() >= 2);
    assert_eq!(calls.iter().filter(|call| **call == "commit").count(), 1);
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = entries.iter().filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start) if start.function_name == "golem::quota::quota-token::reserve")).collect::<Vec<_>>();
    assert_eq!(starts.len(), 1, "wake repairs the original reserve Start");
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end) if end.start_index == starts[0].oplog_index))
            .count(),
        1
    );
    Ok(())
}
