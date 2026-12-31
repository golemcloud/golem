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

//! Runtime images as the periodic snapshots of an agent: the capture at the periodic snapshot,
//! and the restore at a start in place of the guest's `load-snapshot`.

use crate::Tracing;
use crate::external_durable_stream::{Server, bearer_secret, json_lexemes};
use crate::runtime_image_recipes::http::{HTTP_PEER_BODY, HttpPeer};
use crate::runtime_image_recipes::wasi::TcpPeer;
use crate::scope_cards::{
    ScopeCardAuthority, ScopeCardService, configure_scope_card_root, scope_card_initial_permissions,
};
use crate::websocket::{Accept, PeerScript, TestPeer};
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent::SnapshotKind;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    AgentError, OplogEntry, OplogIndex, PublicAgentInvocation, PublicOplogEntry,
    PublicOplogEntryWithIndex, PublicSnapshotState, RuntimeImageBase, SnapshotState,
};
use golem_common::model::{AgentEvent, AgentStatus, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::filesystem_snapshot_testing::{
    TestFilesystemSnapshotStore, with_snapshot_store,
};
use golem_worker_executor::services::golem_config::{
    FilesystemSnapshotUploadConfig, SnapshotPolicy,
};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, assert_worker_error, start_with_overrides,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("snapshot_decline")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("external_durable_streams")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("gc_heap")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("snapshot_sqlite_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long a test waits for automatic snapshots and for snapshot recovery events.
pub(crate) const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an agent to reach a status.
pub(crate) const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
/// A snapshot after every second invocation: increments 1 and 2 give a full image, 3 and 4 a
/// link on it, and a fifth increment is the tail that a restart replays.
const EVERY_SECOND_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };
/// The retry policy that the guest sets before an image.
const IMAGE_POLICY: &str = "set-before-the-image";
/// A snapshot after every invocation, so the last image holds every resource the agent keeps.
pub(crate) const EVERY_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 1 };

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeStatus {
    value: u64,
    constructor_calls_now: u32,
    load_calls_now: u32,
}

/// An executor and a test component whose agents take runtime images.
struct ImageFixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
}

/// An executor that takes a runtime image after every second invocation of an agent that leaves
/// the snapshot policy and the snapshot kind to the server.
async fn start_image_executor(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(
        deps,
        context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
            config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
        }),
    )
    .await
}

/// The Rust SDK test component on an executor whose server default is the application snapshot.
/// Its `RuntimeImageProbe` declares runtime images, so the declared kind wins.
async fn start_image_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<ImageFixture> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
            config.oplog.default_snapshot_kind = SnapshotKind::Application;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    Ok(ImageFixture {
        executor,
        component,
    })
}

/// An executor as [`start_image_executor`] starts it, and `component` of another SDK without
/// agent config.
async fn start_sdk_image_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    component: &PrecompiledComponent,
) -> anyhow::Result<ImageFixture> {
    let context = TestContext::new(last_unique_id);
    let executor = start_image_executor(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, component)
        .store()
        .await?;
    Ok(ImageFixture {
        executor,
        component,
    })
}

/// The runtime image records of `oplog`, in order, with whether each is a link.
pub(crate) fn image_records(oplog: &[PublicOplogEntryWithIndex]) -> Vec<(OplogIndex, bool)> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(params) => match &params.state {
                PublicSnapshotState::RuntimeImage(image) => Some((
                    entry.oplog_index,
                    matches!(image.base, RuntimeImageBase::Link(_)),
                )),
                PublicSnapshotState::Application(_) => {
                    panic!("an agent of the runtime image kind wrote an application snapshot")
                }
            },
            _ => None,
        })
        .collect()
}

/// The record that the recovery restored and kept. Reads the events up to the first finished
/// invocation, so it must be called after the first invocation on the recovered agent: a record
/// that restored but was rejected later, when its replayed tail diverged, fails the test, as
/// does any failed recovery.
pub(crate) async fn kept_recovery(events: &mut UnboundedReceiver<LogEvent>) -> OplogIndex {
    within(SNAPSHOT_TIMEOUT, "the snapshot recovery event", async {
        let mut restored = None;
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    restored = Some(snapshot_index);
                }
                Ok(AgentEvent::InvocationFinished { .. }) => {
                    return restored.expect("an invocation finished before the recovery event");
                }
                Ok(AgentEvent::SnapshotRecoveryFailed {
                    snapshot_index,
                    error,
                    ..
                }) => panic!("Snapshot recovery from {snapshot_index} failed: {error}"),
                _ => {}
            }
        }
        panic!("Worker event stream ended before the snapshot recovery event")
    })
    .await
    .expect("Timed out waiting for the snapshot recovery event")
}

/// The oplog of the agent is a settled history.
pub(crate) async fn assert_settled(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

/// Increments the probe from `from` to `to`, and checks each result.
async fn increment(
    fixture: &ImageFixture,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    from: u64,
    to: u64,
) -> anyhow::Result<()> {
    let caller = callers::account(AccountId::new());
    for expected in from..=to {
        let result = fixture
            .executor
            .invoke_and_await_agent_as_caller(
                &fixture.component,
                agent_id,
                caller.clone(),
                "increment",
                data_value!(),
            )
            .await?;
        assert_eq!(result.into_typed::<u64>()?, expected);
    }
    Ok(())
}

async fn status(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<ProbeStatus> {
    let status = executor
        .invoke_and_await_agent_as_caller(
            component,
            agent_id,
            callers::account(AccountId::new()),
            "status",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    Ok(serde_json::from_str(&status)?)
}

/// Calls the argumentless `method` of the agent once for each value in `expected`, and checks
/// that each call returns that value.
async fn call_expecting<T>(
    fixture: &ImageFixture,
    agent_id: &ParsedAgentKey,
    method: &str,
    expected: impl IntoIterator<Item = T>,
) -> anyhow::Result<()>
where
    T: FromSchema + Send + PartialEq + Debug,
{
    for expected in expected {
        let result = fixture
            .executor
            .invoke_and_await_typed::<T>(&fixture.component, agent_id, method, data_value!())
            .await?;
        assert_eq!(result, expected, "the result of {method}");
    }
    Ok(())
}

/// Waits for the full runtime image and the link on it that the initialization and three more
/// invocations write under [`EVERY_SECOND_INVOCATION`], and returns the index of the link.
async fn wait_for_full_image_and_link(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<OplogIndex> {
    let oplog = executor
        .wait_for_oplog(
            worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime images after the second and the fourth invocation",
            |oplog| image_records(oplog).len() == 2,
        )
        .await?;
    let images = image_records(&oplog);
    assert_eq!(
        images.iter().map(|(_, link)| *link).collect::<Vec<_>>(),
        vec![false, true],
        "the first image is full and the second is a link on it"
    );
    Ok(images[1].0)
}

/// The executor after a restart, and the events of the agent from its start on it.
struct Restarted {
    executor: TestWorkerExecutor,
    events: UnboundedReceiver<LogEvent>,
}

/// Restarts the executor over the same storage and starts the agent on it, until it is idle.
async fn restart_and_start(
    executor: TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Restarted> {
    // An agent settles after its last invocation returns. A restart before that recovers the
    // agent on its own, so the resume would find it running.
    executor
        .wait_for_status(worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let events = executor.capture_output(worker_id).await?;
    executor.resume(worker_id, false).await?;
    executor
        .wait_for_status(worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    Ok(Restarted { executor, events })
}

/// The scenario of [`a_restart_restores_the_last_runtime_image_and_replays_only_the_tail`] on
/// the image probe agent `agent_type` of another SDK. The probe counts its constructor and its
/// `load-snapshot` calls in its memory, and its `increment` returns a `T`.
async fn a_probe_restart_restores_the_last_image_and_replays_only_the_tail<T>(
    fixture: ImageFixture,
    agent_type: &str,
) -> anyhow::Result<()>
where
    T: FromSchema + Send + PartialEq + Debug + From<u32>,
{
    let agent_id = agent_key!(agent_type, "image");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;

    call_expecting(&fixture, &agent_id, "increment", (1..=3).map(T::from)).await?;
    let last_image = wait_for_full_image_and_link(&fixture.executor, &worker_id).await?;
    // The tail: an increment after the last image, which the restart replays. No image is due
    // after it.
    call_expecting(&fixture, &agent_id, "increment", [T::from(4)]).await?;

    let Restarted {
        executor,
        mut events,
    } = restart_and_start(fixture.executor, &worker_id).await?;
    let status = status(&executor, &fixture.component, &agent_id).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        last_image,
        "the start restores the last image and keeps it through the replayed tail"
    );
    assert_eq!(
        status.value, 4,
        "the image holds 3 and the replayed tail adds 1"
    );
    assert_eq!(
        status.load_calls_now, 0,
        "the restore does not run the guest's load-snapshot"
    );
    assert_eq!(
        status.constructor_calls_now, 1,
        "the constructor ran once, before the image, and the restore does not run it again"
    );
    assert_settled(&executor, &worker_id).await
}

/// A restart restores the agent from its last runtime image, a link on a full image, without
/// the guest's `load-snapshot` and without replaying the invocations before the image, and
/// replays only the invocation after it.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_restores_the_last_runtime_image_and_replays_only_the_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_image_fixture(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("RuntimeImageProbe", "image");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;

    increment(&fixture, &agent_id, 1, 3).await?;
    let last_image = wait_for_full_image_and_link(&fixture.executor, &worker_id).await?;
    // The tail: an increment after the last image, which the restart replays. No image is due
    // after it.
    increment(&fixture, &agent_id, 4, 4).await?;

    let Restarted {
        executor,
        mut events,
    } = restart_and_start(fixture.executor, &worker_id).await?;
    let status = status(&executor, &fixture.component, &agent_id).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        last_image,
        "the start restores the last image and keeps it through the replayed tail"
    );
    assert_eq!(
        status.value, 4,
        "the image holds 3 and the replayed tail adds 1"
    );
    assert_eq!(
        status.load_calls_now, 0,
        "the restore does not run the guest's load-snapshot"
    );
    assert_eq!(
        status.constructor_calls_now, 1,
        "the constructor ran once, before the image, and the restore does not run it again"
    );
    assert_settled(&executor, &worker_id).await
}

/// The kind chooses only what periodic snapshots hold. An agent of the runtime image kind with
/// snapshot hooks takes images periodically, and a manual snapshot-based update still saves its
/// state through the source revision's save hook and loads it with the target revision's load
/// hook.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_manual_update_of_a_runtime_image_agent_uses_its_snapshot_hooks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_image_fixture(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("RuntimeImageProbe", "update");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;

    increment(&fixture, &agent_id, 1, 3).await?;
    fixture
        .executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "a runtime image of the source revision",
            |oplog| !image_records(oplog).is_empty(),
        )
        .await?;

    let target = fixture
        .executor
        .update_component(&fixture.component.id, agent_sdk_rust.wasm_name.as_str())
        .await?;
    fixture
        .executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    fixture
        .executor
        .wait_for_component_revision(&worker_id, target.revision, STATUS_TIMEOUT)
        .await?;

    let status = status(&fixture.executor, &target, &agent_id).await?;
    assert_eq!(
        status.value, 3,
        "the save hook of the source saved 3 and the load hook of the target restored it"
    );
    assert_eq!(
        status.load_calls_now, 1,
        "the target revision ran the load hook once"
    );
    assert_eq!(
        status.constructor_calls_now, 0,
        "the target revision restored the state without running the constructor"
    );
    let oplog = fixture
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    let position = |what: &str, found: fn(&PublicOplogEntry) -> bool| {
        oplog
            .iter()
            .position(|entry| found(&entry.entry))
            .unwrap_or_else(|| panic!("the oplog has no {what}: {oplog:#?}"))
    };
    let pending_update = position("PendingUpdate", |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(_))
    });
    let successful_update = position("SuccessfulUpdate", |entry| {
        matches!(entry, PublicOplogEntry::SuccessfulUpdate(_))
    });
    let bootstrap = pending_update
        + 1
        + oplog[pending_update + 1..successful_update]
            .iter()
            .position(|entry| matches!(entry.entry, PublicOplogEntry::Start(_)))
            .unwrap_or_else(|| {
                panic!("the update has no bootstrap call before its SuccessfulUpdate: {oplog:#?}")
            });
    let PublicOplogEntry::Start(start) = &oplog[bootstrap].entry else {
        unreachable!()
    };
    assert_eq!(
        start.function_name, "random::insecure_seed::insecure_seed",
        "the bootstrap of the target instance is the initializer's seed call"
    );
    // The bootstrap of the target instance follows the last settled invocation of the source, so
    // each side of it is a settled history of its own.
    OplogShape::of(&oplog[..bootstrap]).assert_settled();
    OplogShape::of(&oplog[bootstrap..]).assert_settled();
    Ok(())
}

/// The host state that only the guest's host calls set survives a restore from an image, which
/// skips those calls: the retry policy that the guest set.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_from_an_image_keeps_the_retry_policies(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_image_fixture(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("RuntimeImageProbe", "host-state");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;
    let policy_names = async |executor: &TestWorkerExecutor| -> anyhow::Result<Vec<String>> {
        executor
            .invoke_and_await_typed::<Vec<String>>(
                &fixture.component,
                &agent_id,
                "retry_policy_names",
                data_value!(),
            )
            .await
    };

    // A full image after the second invocation, which holds the host state of a fresh agent,
    // and a link on it after the fourth, which holds the state that the third invocation set.
    // A restore that took the state of the full image fails both checks below.
    increment(&fixture, &agent_id, 1, 2).await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &agent_id,
            "set_host_state",
            data_value!(IMAGE_POLICY.to_string()),
        )
        .await?;
    let names_before = policy_names(&fixture.executor).await?;
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the full runtime image and the link on it",
            |oplog| image_records(oplog).len() == 2,
        )
        .await?;
    let last_image = image_records(&oplog)[1].0;
    assert!(
        names_before.contains(&IMAGE_POLICY.to_string()),
        "the guest set {IMAGE_POLICY}: {names_before:?}"
    );

    let executor = fixture.executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    let names_after = policy_names(&executor).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        last_image,
        "the start restores the link and replays nothing before it"
    );
    assert_eq!(
        names_after, names_before,
        "the restored agent has the retry policy that the guest set before the image"
    );
    assert_settled(&executor, &worker_id).await
}

/// An executor that did not capture an image restores it from the oplog alone, and its next
/// image is a link on the full image of the restored chain that a third executor restores in
/// turn. The first executor is released, so no memory base it built survives into the second.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_second_executor_restores_the_image_and_links_its_next_image_on_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_image_fixture(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("RuntimeImageProbe", "moved");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;

    increment(&fixture, &agent_id, 1, 4).await?;
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime images of the first executor",
            |oplog| image_records(oplog).len() == 2,
        )
        .await?;
    let first_executor_full = image_records(&oplog)[0].0;
    let first_executor_image = image_records(&oplog)[1].0;

    let ImageFixture {
        executor,
        component,
    } = fixture;
    let second = ImageFixture {
        executor: executor.restart(Teardown::Release).await?,
        component,
    };
    let mut events = second.executor.capture_output(&worker_id).await?;
    second.executor.resume(&worker_id, false).await?;
    increment(&second, &agent_id, 5, 6).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        first_executor_image,
        "the second executor restores the image of the first"
    );
    let oplog = second
        .executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image of the second executor",
            |oplog| image_records(oplog).len() == 3,
        )
        .await?;
    let second_executor_image = image_records(&oplog)[2].0;
    let base = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(params) if entry.oplog_index == second_executor_image => {
                match &params.state {
                    PublicSnapshotState::RuntimeImage(image) => Some(image.base.clone()),
                    PublicSnapshotState::Application(_) => None,
                }
            }
            _ => None,
        })
        .expect("the image record of the second executor");
    assert_eq!(
        base,
        RuntimeImageBase::Link(golem_common::model::oplog::RuntimeImageLink {
            base: first_executor_full
        }),
        "the second executor links its image on the full image of the chain it restored"
    );

    let third = second.executor.restart(Teardown::Release).await?;
    let mut events = third.capture_output(&worker_id).await?;
    third.resume(&worker_id, false).await?;
    third
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let status = status(&third, &second.component, &agent_id).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        second_executor_image,
        "the third executor restores the link that the second executor wrote"
    );
    assert_eq!(status.value, 6, "the link holds all six increments");
    assert_eq!(
        status.load_calls_now, 0,
        "no restore runs the guest's load-snapshot"
    );
    assert_eq!(
        status.constructor_calls_now, 1,
        "the constructor ran once, on the first executor"
    );
    assert_settled(&third, &worker_id).await
}

/// The scenario of [`a_restart_restores_the_last_runtime_image_and_replays_only_the_tail`] on
/// the MoonBit SDK's `ImageProbe`.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_moonbit_agent_restarts_from_its_last_runtime_image_and_replays_only_the_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] agent_sdk_moonbit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_sdk_image_fixture(deps, last_unique_id, agent_sdk_moonbit).await?;
    a_probe_restart_restores_the_last_image_and_replays_only_the_tail::<u64>(fixture, "ImageProbe")
        .await
}

/// The scenario of [`a_restart_restores_the_last_runtime_image_and_replays_only_the_tail`] on
/// the Scala SDK's `ScalaImageProbe`. Its `loadSnapshot` makes a new instance too, so one
/// instance in the restored agent also shows that the restore made none.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_scala_agent_restarts_from_its_last_runtime_image_and_replays_only_the_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] tool_streaming_scala: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_sdk_image_fixture(deps, last_unique_id, tool_streaming_scala).await?;
    a_probe_restart_restores_the_last_image_and_replays_only_the_tail::<i64>(
        fixture,
        "ScalaImageProbe",
    )
    .await
}

/// The scenario of [`a_restart_restores_the_last_runtime_image_and_replays_only_the_tail`] on
/// the Effect SDK's `EffectImageProbe`.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_effect_agent_restarts_from_its_last_runtime_image_and_replays_only_the_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_sqlite_effect")] snapshot_sqlite_effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_sdk_image_fixture(deps, last_unique_id, snapshot_sqlite_effect).await?;
    a_probe_restart_restores_the_last_image_and_replays_only_the_tail::<f64>(
        fixture,
        "EffectImageProbe",
    )
    .await
}

/// The scenario of [`a_restart_restores_the_last_runtime_image_and_replays_only_the_tail`] on
/// the TypeScript SDK's `ImageSnapshotMismatchAgent`. Its `add` returns `approx`, the sum of the
/// lengths of the added strings. Its custom `load` sets `approx` to the length of the items'
/// JSON instead, and its `init` sets it to 0, so `approx` after the restart shows whether
/// either of them ran.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_typescript_agent_restarts_from_its_last_runtime_image_and_replays_only_the_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_sdk_image_fixture(deps, last_unique_id, agent_sdk_ts).await?;
    let agent_id = agent_key!("ImageSnapshotMismatchAgent", "image");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;
    let add = async |executor: &TestWorkerExecutor, s: &str| -> anyhow::Result<f64> {
        executor
            .invoke_and_await_typed::<f64>(&fixture.component, &agent_id, "add", data_value!(s))
            .await
    };

    for (s, approx) in [("a", 1.0), ("bb", 3.0), ("ccc", 6.0)] {
        assert_eq!(add(&fixture.executor, s).await?, approx);
    }
    let last_image = wait_for_full_image_and_link(&fixture.executor, &worker_id).await?;
    // The tail: an add after the last image, which the restart replays. No image is due after it.
    assert_eq!(add(&fixture.executor, "dddd").await?, 10.0);

    let Restarted {
        executor,
        mut events,
    } = restart_and_start(fixture.executor, &worker_id).await?;
    let approx = add(&executor, "").await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        last_image,
        "the start restores the last image and keeps it through the replayed tail"
    );
    assert_eq!(
        approx, 10.0,
        "the image holds the running sum 6 and the replayed tail adds 4; the custom load of \
         the image's state would give 16 + 4, and a second init would give 4"
    );
    assert_settled(&executor, &worker_id).await
}

/// The scenario of [`a_restart_restores_the_last_runtime_image_and_replays_only_the_tail`] on
/// the Go SDK's `ImageSnapAgent`. Its constructor sets `origin` to `constructed;`, and its restore
/// hook, which the SDK's load-snapshot runs, appends `restored`. A second constructor would
/// reset the counter.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_go_agent_restarts_from_its_last_runtime_image_and_replays_only_the_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_sdk_image_fixture(deps, last_unique_id, agent_sdk_go).await?;
    let agent_id = agent_key!("ImageSnapAgent", "image");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;

    call_expecting(&fixture, &agent_id, "bump", 1..=3i64).await?;
    let last_image = wait_for_full_image_and_link(&fixture.executor, &worker_id).await?;
    // The tail: a bump after the last image, which the restart replays. No image is due after it.
    call_expecting(&fixture, &agent_id, "bump", [4i64]).await?;

    let Restarted {
        executor,
        mut events,
    } = restart_and_start(fixture.executor, &worker_id).await?;
    let value = executor
        .invoke_and_await_typed::<i64>(&fixture.component, &agent_id, "value", data_value!())
        .await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        last_image,
        "the start restores the last image and keeps it through the replayed tail"
    );
    assert_eq!(
        value, 4,
        "the image holds 3 and the replayed tail adds 1, so the constructor did not run again"
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<String>(
                &fixture.component,
                &agent_id,
                "origin",
                data_value!()
            )
            .await?,
        "constructed;",
        "the restore does not run the guest's load-snapshot and its restore hook"
    );
    assert_settled(&executor, &worker_id).await
}

/// An image whose bytes do not match the digest its record holds is a miss: the start rejects
/// the record and restores the image before it.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_image_whose_bytes_do_not_match_its_digest_falls_back_to_the_image_before_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_image_fixture(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("RuntimeImageProbe", "corrupt");
    let worker_id = fixture
        .executor
        .keyed_agent_id(fixture.component.environment_id, &agent_id)?;

    increment(&fixture, &agent_id, 1, 2).await?;
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the full runtime image after the second increment",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    let good_image = image_records(&oplog)[0].0;

    // A record that names the good image's payload with the digest of other bytes.
    let OplogEntry::Snapshot {
        state:
            SnapshotState::RuntimeImage {
                payload,
                size,
                base,
                binding,
                ..
            },
        active_cards,
        wallet_generation,
        bootstrap,
        ..
    } = fixture.executor.stored_oplog(&worker_id.agent_id).await[good_image.as_u64() as usize - 1]
        .clone()
    else {
        panic!("the entry at {good_image} is the runtime image");
    };
    let corrupt = fixture
        .executor
        .add_and_commit_oplog_entry(
            &worker_id.agent_id,
            OplogEntry::snapshot(
                SnapshotState::RuntimeImage {
                    payload,
                    size,
                    base,
                    binding,
                    digest: Box::new(golem_common::model::diff::Hash::new(blake3::hash(
                        b"other bytes",
                    ))),
                },
                active_cards,
                wallet_generation,
                None,
                bootstrap,
            ),
        )
        .await?;

    let executor = fixture.executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    let failed = within(SNAPSHOT_TIMEOUT, "the rejected image", async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::SnapshotRecoveryFailed {
                snapshot_index,
                error,
                ..
            }) = AgentEvent::try_from(event)
            {
                return (snapshot_index, error);
            }
        }
        panic!("Worker event stream ended before the rejected image")
    })
    .await?;
    assert_eq!(failed.0, corrupt, "the start rejects the corrupt record");
    assert!(
        failed.1.contains("do not match the recorded digest"),
        "the digest check rejects it: {}",
        failed.1
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let status = status(&executor, &fixture.component, &agent_id).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        good_image,
        "the start then restores the image before it and keeps it"
    );
    assert_eq!(status.value, 2);
    assert_eq!(status.load_calls_now, 0);
    assert_settled(&executor, &worker_id).await
}

/// An agent that holds both ends of a Component Model stream at idle cannot be imaged: the
/// capture declines, so no record is written while it holds the stream, and the next interval
/// after it drops the stream captures again. A restart restores that image.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_agent_holding_a_stream_at_idle_declines_the_capture_until_it_drops_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
            config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, snapshot_decline)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotDecline");
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;
    let call = async |method: &str| -> anyhow::Result<u32> {
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, method, data_value!())
            .await
    };

    assert_eq!(call("increment").await?, 1);
    assert_eq!(call("increment").await?, 2);
    executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the full runtime image after the second invocation",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    // The fourth and the fifth invocation end while the agent holds the stream, so both
    // intervals decline.
    assert_eq!(call("hold").await?, 2);
    assert_eq!(call("increment").await?, 3);
    assert_eq!(call("increment").await?, 4);
    assert_eq!(call("release").await?, 4);
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the agent drops the stream",
            |oplog| image_records(oplog).len() == 2,
        )
        .await?;
    let started = |method: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(invocation)
                        if invocation.method_name == method =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or_else(|| panic!("the oplog has the {method} invocation"))
    };
    let images = image_records(&oplog);
    assert!(
        images[0].0 < started("hold"),
        "the first image is from before the hold"
    );
    assert!(
        images[1].0 > started("release"),
        "no image is written while the agent holds the stream: {images:?}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
            .await?,
        4
    );
    assert_eq!(
        kept_recovery(&mut events).await,
        images[1].0,
        "the start restores the image after the release"
    );
    assert_settled(&executor, &worker_id).await
}

/// An agent type without a declared kind takes the kind of the server default. When an operator
/// changes that default to application snapshots, the agent keeps no bases of runtime images, but
/// its next start still restores the image that it took, and its later snapshots are application
/// snapshots.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_kind_less_agent_restores_its_image_after_the_server_default_changes_to_application(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let with_default_kind = |kind: SnapshotKind| {
        TestExecutorOverrides::configured(move |config| {
            config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
            config.oplog.default_snapshot_kind = kind;
        })
    };
    let executor = start_with_overrides(
        deps,
        &context,
        with_default_kind(SnapshotKind::RuntimeImage),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, snapshot_decline)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotDecline");
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;
    let call = async |executor: &TestWorkerExecutor, method: &str| -> anyhow::Result<u32> {
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, method, data_value!())
            .await
    };

    // The initialization is an invocation too, so the image is due after the first increment.
    assert_eq!(call(&executor, "increment").await?, 1);
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the first increment",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    let image = image_records(&oplog)[0].0;
    // The tail after the image, which the restart replays. No image is due after it.
    assert_eq!(call(&executor, "increment").await?, 2);
    // An agent settles after its last invocation returns. A restart before that recovers the
    // agent on its own, so the resume would find it running.
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    let executor = executor
        .restart_with(Teardown::Drop, with_default_kind(SnapshotKind::Application))
        .await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    assert_eq!(
        call(&executor, "get").await?,
        2,
        "the image holds 1 and the replayed tail adds 1"
    );
    assert_eq!(
        kept_recovery(&mut events).await,
        image,
        "the start restores the image without bases kept for captures"
    );

    // The component declines application saves until `allow`.
    assert_eq!(call(&executor, "allow").await?, 2);
    assert_eq!(call(&executor, "increment").await?, 3);
    executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "an application snapshot after the restart",
            |oplog| {
                oplog.iter().any(|entry| {
                    entry.oplog_index > image
                        && matches!(
                            &entry.entry,
                            PublicOplogEntry::Snapshot(params)
                                if matches!(params.state, PublicSnapshotState::Application(_))
                        )
                })
            },
        )
        .await?;
    assert_settled(&executor, &worker_id).await
}

/// The image of an agent with a wasm GC heap holds the heap: the GC arrays that the agent keeps
/// reachable before the image are back after a restart, which replays only the invocation after
/// the image.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_restores_the_gc_heap_from_the_runtime_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("gc_heap")] gc_heap: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
            config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, gc_heap)
        .store()
        .await?;
    let agent_id = agent_key!("GcHeapImageAgent", "image");
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;
    let retain = async |executor: &TestWorkerExecutor, kib: u32| -> anyhow::Result<u32> {
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "retain", data_value!(kib))
            .await
    };

    // The initialization is an invocation too, so the image is due after the first call.
    assert_eq!(retain(&executor, 96).await?, 96);
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the first call",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    let image = image_records(&oplog)[0].0;
    // The tail, which the restart replays on top of the restored heap. No image is due after it.
    assert_eq!(retain(&executor, 16).await?, 112);
    // An agent settles after its last invocation returns. A restart before that recovers the
    // agent on its own, so the resume would find it running.
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let live_memory = executor
        .get_worker_metadata(&worker_id)
        .await?
        .total_linear_memory_size;

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "retained_bytes", data_value!())
            .await?,
        112 * 1024,
        "walking the arrays finds the 96 KiB of the image and the 16 KiB of the replayed tail"
    );
    assert_eq!(kept_recovery(&mut events).await, image);
    assert_eq!(
        executor
            .get_worker_metadata(&worker_id)
            .await?
            .total_linear_memory_size,
        live_memory,
        "the restore and the replayed tail leave the GC heap as large as the live agent had it"
    );
    // The restored arrays are live GC objects: the agent keeps allocating on top of them.
    assert_eq!(retain(&executor, 8).await?, 120);
    assert_settled(&executor, &worker_id).await
}

/// A start that restores the image of a GC heap and replays an allocating tail leaves the heap
/// as large as a full replay of the same calls leaves it, and the restored arrays hold their
/// contents. The Wasmtime fork's `a_restored_gc_heap_grows_as_the_live_heap_does` test pins the
/// collector state that decides this growth.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restored_gc_heap_grows_as_a_full_replay_grows_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("gc_heap")] gc_heap: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    /// The initialization, one retain and two garbage allocations come before the image.
    const BEFORE_IMAGE: u16 = 4;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation {
                count: BEFORE_IMAGE,
            };
            config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, gc_heap)
        .store()
        .await?;
    let agent_id = agent_key!("GcHeapImageAgent", "growth");
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;
    let call = async |executor: &TestWorkerExecutor, method: &str, kib: Option<u32>| {
        let input = match kib {
            Some(kib) => data_value!(kib),
            None => data_value!(),
        };
        executor
            .invoke_and_await_agent(&component, &agent_id, method, input)
            .await
    };
    let memory = async |executor: &TestWorkerExecutor| -> anyhow::Result<u64> {
        Ok(executor
            .get_worker_metadata(&worker_id)
            .await?
            .total_linear_memory_size)
    };

    // A large retained array, then garbage.
    call(&executor, "retain", Some(410)).await?;
    for _ in 2..BEFORE_IMAGE {
        call(&executor, "garbage", Some(4)).await?;
    }
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the garbage",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    let image = image_records(&oplog)[0].0;
    let before_tail = memory(&executor).await?;

    // The tail, which grows the heap. Its two calls are fewer than the next image needs.
    call(&executor, "release", None).await?;
    call(&executor, "retain", Some(176)).await?;
    // An agent settles after its last invocation returns. A restart before that recovers the
    // agent on its own, so the resume would find it running.
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let live_memory = memory(&executor).await?;
    assert!(
        live_memory > before_tail,
        "the tail grows the live heap ({before_tail} to {live_memory} bytes), so a restore that \
         lost the measured live set would grow it differently"
    );

    // A start that restores the image and replays the tail.
    let executor = executor.restart(Teardown::Drop).await?;
    let restored_capacity = prepared_gc_heap_capacity(&executor, &worker_id);
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    let restored_capacity =
        within(STATUS_TIMEOUT, "the restored start", restored_capacity).await??;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "retained_bytes", data_value!())
            .await?,
        176 * 1024
    );
    assert_eq!(kept_recovery(&mut events).await, image);
    assert_settled(&executor, &worker_id).await?;

    // A control agent makes the same calls on an executor that takes no snapshots, so its
    // restart prepares once and replays its whole oplog, as the live agent ran it.
    let no_snapshots = || {
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        })
    };
    let executor = executor
        .restart_with(Teardown::Drop, no_snapshots())
        .await?;
    let control_id = agent_key!("GcHeapImageAgent", "growth-control");
    let control_worker = executor.keyed_agent_id(component.environment_id, &control_id)?;
    let garbage = (2..BEFORE_IMAGE).map(|_| ("garbage", Some(4u32)));
    let calls = std::iter::once(("retain", Some(410u32)))
        .chain(garbage)
        .chain([("release", None), ("retain", Some(176u32))]);
    for (method, kib) in calls {
        let input = match kib {
            Some(kib) => data_value!(kib),
            None => data_value!(),
        };
        executor
            .invoke_and_await_agent(&component, &control_id, method, input)
            .await?;
    }
    executor
        .wait_for_status(&control_worker, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let executor = executor
        .restart_with(Teardown::Drop, no_snapshots())
        .await?;
    let replayed_capacity = prepared_gc_heap_capacity(&executor, &control_worker);
    executor.resume(&control_worker, false).await?;
    let replayed_capacity = within(STATUS_TIMEOUT, "the full replay", replayed_capacity).await??;
    assert_eq!(
        restored_capacity, replayed_capacity,
        "the restore and the replayed tail grow the GC heap as a full replay grows it"
    );
    Ok(())
}

/// The GC heap capacity of the agent's Store right after its next start prepared the instance,
/// which includes the restore and the replay.
fn prepared_gc_heap_capacity(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> tokio::sync::oneshot::Receiver<u64> {
    let (capacity_tx, capacity_rx) = tokio::sync::oneshot::channel();
    executor.probe_next_instance_preparation(
        &worker_id.agent_id,
        |_| Box::pin(async { Ok(()) }),
        move |store| {
            Box::pin(async move {
                let _ = capacity_tx.send(store.gc_heap_capacity() as u64);
                Ok(())
            })
        },
    );
    capacity_rx
}

/// A `HeldResources` agent of `host-api-tests` on an executor whose server default snapshot kind
/// is the runtime image, with a snapshot after every invocation. The agent writes files, so its
/// images need the filesystem snapshots in `store`.
struct HeldResourcesFixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    /// After a restart, the events of the agent and the image that the start must restore and
    /// keep. The first invocation after the restart checks them.
    recovery: Option<(UnboundedReceiver<LogEvent>, OplogIndex)>,
}

impl HeldResourcesFixture {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
        store: &TestFilesystemSnapshotStore,
        name: &str,
    ) -> anyhow::Result<Self> {
        Self::start_agent_of(
            deps,
            last_unique_id,
            host_api_tests,
            store,
            "HeldResources",
            name,
        )
        .await
    }

    /// As [`Self::start`], for the agent `name` of the host API agent type `agent_type`.
    async fn start_agent_of(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        host_api_tests: &PrecompiledComponent,
        store: &TestFilesystemSnapshotStore,
        agent_type: &str,
        name: &str,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                filesystem_snapshot_store: Some((
                    store.clone(),
                    FilesystemSnapshotUploadConfig::default(),
                )),
                ..TestExecutorOverrides::configured(|config| {
                    config.oplog.default_snapshotting = EVERY_INVOCATION;
                    config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
                })
                .with_agent_sockets()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let agent_id = agent_key!(agent_type, name);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        Ok(Self {
            executor,
            component,
            agent_id,
            worker_id,
            recovery: None,
        })
    }

    /// Invokes `method`. The first invocation after a restart also checks that the start
    /// restored the expected image and kept it.
    async fn call<T: FromSchema>(
        &mut self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        let result = self
            .executor
            .invoke_and_await_agent(&self.component, &self.agent_id, method, params)
            .await?;
        if let Some((mut events, image)) = self.recovery.take() {
            assert_eq!(
                kept_recovery(&mut events).await,
                image,
                "the start restores the last image and keeps it"
            );
        }
        result.into_typed::<T>()
    }

    /// Waits until the runtime image after the last finished invocation is usable, and gives its
    /// index.
    async fn image_after_last_invocation(&self) -> anyhow::Result<OplogIndex> {
        image_after_last_invocation(&self.executor, &self.worker_id).await
    }

    /// Restarts the executor over the same storage and waits until the agent is idle. The next
    /// invocation checks that the start restored the image at `image` and kept it.
    async fn restart_from(self, image: OplogIndex) -> anyhow::Result<Self> {
        let (executor, events) = restart_and_resume(self.executor, &self.worker_id).await?;
        Ok(Self {
            executor,
            recovery: Some((events, image)),
            ..self
        })
    }
}

/// Waits until the runtime image after the last finished invocation is usable, and gives its
/// index. A start restores only a usable image: one whose filesystem snapshot is confirmed,
/// or one without a filesystem snapshot.
pub(crate) async fn image_after_last_invocation(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<OplogIndex> {
    let oplog = executor
        .wait_for_oplog(
            worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the last invocation",
            |oplog| {
                let finished = oplog.iter().rev().find_map(|entry| {
                    matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                        .then_some(entry.oplog_index)
                });
                let image = oplog.iter().rev().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Snapshot(params) => {
                        Some((entry.oplog_index, params.filesystem_snapshot.is_some()))
                    }
                    _ => None,
                });
                let confirmed = oplog.iter().rev().find_map(|entry| {
                    matches!(entry.entry, PublicOplogEntry::SnapshotConfirmed(_))
                        .then_some(entry.oplog_index)
                });
                // A record without a filesystem snapshot needs no confirmation.
                match (finished, image) {
                    (Some(finished), Some((image, named))) if image > finished => {
                        !named || confirmed.is_some_and(|confirmed| confirmed > image)
                    }
                    _ => false,
                }
            },
        )
        .await?;
    Ok(image_records(&oplog).last().expect("an image exists").0)
}

/// Restarts `executor` over the same storage, resumes the agent and waits until it is idle. The
/// events of the agent give the recovery to [`kept_recovery`].
pub(crate) async fn restart_and_resume(
    executor: TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<(TestWorkerExecutor, UnboundedReceiver<LogEvent>)> {
    // An agent settles after its last invocation returns. A restart before that recovers the
    // agent on its own, so the resume would find it running.
    executor
        .wait_for_status(worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let events = executor.capture_output(worker_id).await?;
    executor.resume(worker_id, false).await?;
    executor
        .wait_for_status(worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    Ok((executor, events))
}

/// An agent that keeps WASI resources restarts from its runtime image, and the restored resources
/// behave as replay leaves them: the file stream reads on from its offset, the sorted directory
/// listing gives only its unread entry, the clock pollable is not due yet while the others are
/// ready, and the TCP connection is lost without a new connection to the peer, so its first
/// write fails with `connection-reset`.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_restores_the_wasi_resources_an_agent_keeps_from_its_runtime_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_the_wasi_resources(last_unique_id, deps, host_api_tests, &store).await
    })
    .await
}

async fn restores_the_wasi_resources(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let mut tcp_peer = TcpPeer::start()?;
    let mut fixture =
        HeldResourcesFixture::start(deps, last_unique_id, host_api_tests, store, "wasi-restart")
            .await?;
    for (method, params) in [
        (
            "hold_files",
            data_value!("held".to_string(), "0123456789".to_string(), 3u64),
        ),
        ("hold_tcp", data_value!(tcp_peer.port)),
        ("hold_timer", data_value!(600_000u64)),
    ] {
        let held: Result<(), String> = fixture.call(method, params).await?;
        assert_eq!(held, Ok(()), "{method}");
    }
    tcp_peer.accept().await?;
    assert!(
        !tcp_peer.has_queued_connection()?,
        "the agent connects once"
    );
    let image = fixture.image_after_last_invocation().await?;

    let mut fixture = fixture.restart_from(image).await?;

    let read: Result<String, String> = fixture
        .call("read_held_input", data_value!(0u32, 4u64))
        .await?;
    assert_eq!(
        read,
        Ok("3456".to_string()),
        "the file stream reads on from offset 3"
    );
    let entries: Result<Vec<String>, String> =
        fixture.call("read_held_entries", data_value!()).await?;
    assert_eq!(
        entries,
        Ok(vec!["other.txt".to_string()]),
        "the sorted listing gave data.txt before the image, and gives only other.txt"
    );
    let ready: Vec<bool> = fixture.call("held_pollables_ready", data_value!()).await?;
    assert_eq!(
        ready,
        vec![true, true, true, true, false],
        "the pollables of the file stream, of the lost TCP streams and of the socket are ready, \
         and the clock pollable is due in ten minutes"
    );
    let written: Result<(), String> = fixture
        .call("write_held_output", data_value!(1u32, "x".to_string()))
        .await?;
    assert_eq!(
        written,
        Err("connection reset".to_string()),
        "the first write of a lost connection fails with connection-reset"
    );
    assert!(
        !tcp_peer.has_queued_connection()?,
        "the restore does not connect to the peer again"
    );
    assert_settled(&fixture.executor, &fixture.worker_id).await
}

/// The lost TCP streams of a restored agent fail their first operation with `connection-reset`.
/// An image taken after that failure restores streams that already failed, so a second restart
/// gives `closed` to both directions, as a full replay of the failures does.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_second_restart_restores_tcp_streams_that_already_failed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_failed_tcp_streams(last_unique_id, deps, host_api_tests, &store).await
    })
    .await
}

async fn restores_failed_tcp_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let mut tcp_peer = TcpPeer::start()?;
    let mut fixture =
        HeldResourcesFixture::start(deps, last_unique_id, host_api_tests, store, "tcp-twice")
            .await?;
    let held: Result<(), String> = fixture.call("hold_tcp", data_value!(tcp_peer.port)).await?;
    assert_eq!(held, Ok(()));
    tcp_peer.accept().await?;
    let image = fixture.image_after_last_invocation().await?;
    let mut fixture = fixture.restart_from(image).await?;

    let read: Result<String, String> = fixture
        .call("read_held_input", data_value!(0u32, 1u64))
        .await?;
    assert_eq!(
        read,
        Err("connection reset".to_string()),
        "the first read of a lost connection fails with connection-reset"
    );
    let written: Result<(), String> = fixture
        .call("write_held_output", data_value!(0u32, "x".to_string()))
        .await?;
    assert_eq!(
        written,
        Err("connection reset".to_string()),
        "the first write of a lost connection fails with connection-reset"
    );
    let image = fixture.image_after_last_invocation().await?;
    let mut fixture = fixture.restart_from(image).await?;

    let read: Result<String, String> = fixture
        .call("read_held_input", data_value!(0u32, 1u64))
        .await?;
    assert_eq!(
        read,
        Err("closed".to_string()),
        "the input stream failed before the image, so it is closed"
    );
    let written: Result<(), String> = fixture
        .call("write_held_output", data_value!(0u32, "x".to_string()))
        .await?;
    assert_eq!(
        written,
        Err("closed".to_string()),
        "the output stream failed before the image, so it is closed"
    );
    assert!(
        !tcp_peer.has_queued_connection()?,
        "no restore connects to the peer"
    );
    assert_settled(&fixture.executor, &fixture.worker_id).await
}

/// An agent that keeps Golem API resources restarts from its runtime image, twice, and uses them
/// after each restart. The kept RPC client calls the peer once per use: the peer counts one call
/// from `hold_golem` and one per use, so no restore repeats a call and none is lost. The kept span
/// and invocation context find their spans in the agent's invocation context, so the span starts
/// when it started, an attribute can be set on it, and the next RPC call finds the trace origin
/// of its connection span. The quota token, which split and merged with live credit before the
/// first image, takes a fresh lease for its reservation.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_restores_the_golem_api_resources_an_agent_keeps_from_its_runtime_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_the_golem_api_resources(last_unique_id, deps, host_api_tests, &store).await
    })
    .await
}

async fn restores_the_golem_api_resources(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let mut fixture =
        HeldResourcesFixture::start(deps, last_unique_id, host_api_tests, store, "golem-restart")
            .await?;
    let peer = agent_key!("HeldResources", "golem-restart-peer");
    let held: Result<(), String> = fixture
        .call(
            "hold_golem",
            data_value!(
                "golem-restart".to_string(),
                "golem-restart-peer".to_string()
            ),
        )
        .await?;
    assert_eq!(held, Ok(()));

    for restart in 1..=2u32 {
        let image = fixture.image_after_last_invocation().await?;
        fixture = fixture.restart_from(image).await?;

        let used: Result<(bool, bool, Option<String>, Option<String>), String> =
            fixture.call("use_held_golem", data_value!()).await?;
        let (started, context, kept, previous_use) = used.map_err(anyhow::Error::msg)?;
        assert!(
            started,
            "after restart {restart}, the span starts when it started"
        );
        assert!(
            context,
            "after restart {restart}, the invocation context keeps its trace and span"
        );
        assert_eq!(
            kept.as_deref(),
            Some("yes"),
            "after restart {restart}, the context gives the attribute set before the first image"
        );
        assert_eq!(
            previous_use.as_deref(),
            (restart > 1).then_some("yes"),
            "after restart {restart}, the context gives the attribute that the use before the \
             image set, and none before the first use"
        );
        let bumps = fixture
            .executor
            .invoke_and_await_typed::<u32>(&fixture.component, &peer, "bumps", data_value!())
            .await?;
        assert_eq!(
            bumps,
            1 + restart,
            "after restart {restart}, the peer counts the call of hold_golem and one call per use"
        );
    }

    let peer_id = fixture
        .executor
        .start_agent(&fixture.component.id, peer)
        .await?;
    assert_settled(&fixture.executor, &fixture.worker_id).await?;
    assert_settled(&fixture.executor, &peer_id).await
}

/// An agent that is not serial keeps an RPC client, an open span and the invocation context of
/// that span, which one invocation created while another ran, and the other invocation settles
/// last. The agent-level context then holds the spans of the invocation that settled last, which
/// started before them, so only the spans that the agent keeps for its guest resources have the
/// client's connection span and the open span. The image records them from there. After a restart
/// from it the client calls the peer again, so the peer counts the call of `hold` and the call
/// after the restart, and the context reads an attribute set through the span, so both handles
/// share the span as they did before the image.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_keeps_the_resource_spans_that_an_overlapping_invocation_created(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_the_resource_spans_of_an_overlapping_invocation(
            last_unique_id,
            deps,
            host_api_tests,
            &store,
        )
        .await
    })
    .await
}

async fn restores_the_resource_spans_of_an_overlapping_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let mut fixture = HeldResourcesFixture::start_agent_of(
        deps,
        last_unique_id,
        host_api_tests,
        store,
        "OverlappingResources",
        "overlap-restart",
    )
    .await?;
    let peer = agent_key!("HeldResources", "overlap-restart-peer");
    let release: PromiseId = fixture.call("create_release", data_value!()).await?;
    let waiting = fixture.executor.spawn_invoke_and_await(
        &fixture.component,
        &fixture.agent_id,
        "wait_for_release",
        data_value!(release.clone()),
    );
    poll_until(
        GATE_TIMEOUT,
        Duration::from_millis(50),
        "wait_for_release to start",
        || async {
            let entries = fixture
                .executor
                .get_oplog(&fixture.worker_id, OplogIndex::INITIAL)
                .await?;
            Ok(if entries.method_starts("wait_for_release").is_empty() {
                Err("no AgentInvocationStarted of wait_for_release".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    let held: Result<(), String> = fixture
        .call("hold", data_value!("overlap-restart-peer".to_string()))
        .await?;
    assert_eq!(held, Ok(()));
    // `wait_for_release` must settle last, so its promise completes only after `hold` settled.
    crate::non_serial::await_settled(&fixture.executor, &fixture.worker_id, "hold").await?;
    assert!(
        !waiting.is_finished(),
        "wait_for_release still waits when hold settles"
    );
    fixture
        .executor
        .complete_promise(&fixture.component.environment_id, &release, vec![1])
        .await?;
    waiting.await??;

    let image = fixture.image_after_last_invocation().await?;
    fixture = fixture.restart_from(image).await?;
    let used: Result<Option<String>, String> = fixture.call("use_held", data_value!()).await?;
    assert_eq!(
        used,
        Ok(Some("yes".to_string())),
        "after the restart, the kept client finds the trace origin of its connection span, and \
         the kept context reads the attribute set through the kept span"
    );
    let bumps = fixture
        .executor
        .invoke_and_await_typed::<u32>(&fixture.component, &peer, "bumps", data_value!())
        .await?;
    assert_eq!(
        bumps, 2,
        "the peer counts the call of hold and the call after the restart"
    );

    let peer_id = fixture
        .executor
        .start_agent(&fixture.component.id, peer)
        .await?;
    assert_settled(&fixture.executor, &fixture.worker_id).await?;
    assert_settled(&fixture.executor, &peer_id).await
}

/// A `HeldResources` agent keeps a scope card that a `ScopeCardAgent` lent to one of its
/// invocations. During that invocation a derivation from the card is permitted; the cleanup
/// after the invocation's drain retires the handle, and the retired card lends no authority, so
/// the derivation is refused. An image records the retired handle, and after a restart from it the
/// restored card is still refused, as replay leaves it. The restore recreates the card without
/// the schema value resolver, so no schema value test covers this path.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_retired_scope_card_restored_from_a_runtime_image_lends_no_authority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new({
                let authority = authority.clone();
                move || {
                    Arc::new(ScopeCardService {
                        authority: authority.clone(),
                    })
                }
            })),
            ..TestExecutorOverrides::configured(|config| {
                config.oplog.default_snapshotting = EVERY_INVOCATION;
                config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
            })
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant("ScopeCardAgent", scope_card_initial_permissions())
        .grant("HeldResources", scope_card_initial_permissions())
        .store()
        .await?;
    let lender = agent_key!("ScopeCardAgent", "retired-scope-lender");
    configure_scope_card_root(&authority, &component, &lender)?;
    executor.start_agent(&component.id, lender.clone()).await?;
    let agent_id = agent_key!("HeldResources", "retired-scope-holder");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut fixture = HeldResourcesFixture {
        executor,
        component,
        agent_id,
        worker_id,
        recovery: None,
    };

    let lent = fixture
        .executor
        .invoke_and_await_typed::<Result<bool, String>>(
            &fixture.component,
            &lender,
            "lend_scope_to_held_resources",
            data_value!("retired-scope-holder".to_string()),
        )
        .await?;
    assert_eq!(
        lent,
        Ok(true),
        "the lent card lends its authority during the lending invocation"
    );
    let derivable: Result<bool, String> = fixture
        .call("derive_from_held_scope_card", data_value!())
        .await?;
    assert_eq!(
        derivable,
        Ok(false),
        "the cleanup after the drain retired the kept handle"
    );

    let image = fixture.image_after_last_invocation().await?;
    let mut fixture = fixture.restart_from(image).await?;

    let derivable: Result<bool, String> = fixture
        .call("derive_from_held_scope_card", data_value!())
        .await?;
    assert_eq!(
        derivable,
        Ok(false),
        "the restored handle of the retired card lends no authority"
    );
    assert_settled(&fixture.executor, &fixture.worker_id).await
}

#[test_dep(scope = Shared)]
async fn image_postgres() -> DockerPostgresRdb {
    DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await
}

/// What `use_held_storage` reads: the next read of the result stream, the texts of the kept lazy
/// values and the shape of the kept column type, and the bytes of the key-value and blob storage
/// incoming values.
type HeldStorageReads = (String, Vec<String>, Vec<u8>, Vec<u8>);

/// An agent that keeps storage resources restarts from its runtime image and uses them, as
/// replay leaves them: the result stream is lost, so its next read reports `resource-lost`
/// instead of the rows after its first batch; the committed transaction refuses a rollback, as
/// on a live agent; the lazy values give their texts, whether the guest holds their children or
/// only the parent holds them; the lazy column type gives its shape; and the key-value and blob
/// incoming values give the stored bytes. The lazy array and the guest's handles of its children
/// share their table entries, as in live execution and replay: after the guest drops the handle
/// of the first child, a read of that child through the array traps on a live agent and on the
/// restored one alike. A restore that gave the array its own copies of the children would read
/// the dropped child.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_restores_the_storage_resources_an_agent_keeps_from_its_runtime_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    image_postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_the_storage_resources(last_unique_id, deps, host_api_tests, image_postgres, &store)
            .await
    })
    .await
}

async fn restores_the_storage_resources(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let value = b"held value".to_vec();
    let mut fixture = HeldResourcesFixture::start(
        deps,
        last_unique_id,
        host_api_tests,
        store,
        "storage-restart",
    )
    .await?;
    let held: Result<(), String> = fixture
        .call(
            "hold_storage",
            data_value!(postgres.public_connection_string(), value.clone()),
        )
        .await?;
    assert_eq!(held, Ok(()));
    let image = fixture.image_after_last_invocation().await?;

    let mut fixture = fixture.restart_from(image).await?;

    let used: Result<HeldStorageReads, String> =
        fixture.call("use_held_storage", data_value!()).await?;
    let (read, children, kv, blob) = used.map_err(anyhow::Error::msg)?;
    assert!(
        read.starts_with("Error::ResourceLost("),
        "the restored result stream is lost, as replay leaves it, so its read reports \
         resource-lost, not more rows: {read}"
    );
    assert_eq!(
        children,
        ["first", "second", "inner-a+inner-b", "own", "array(text)"].map(String::from),
        "the lazy values keep their held and their inline children, and the lazy column type its \
         nested children"
    );
    assert_eq!(
        kv, value,
        "the key-value incoming value gives the stored bytes"
    );
    assert_eq!(
        blob, value,
        "the blob incoming value gives the stored bytes"
    );
    let rolled_back: Result<(), String> = fixture
        .call("rollback_held_transaction", data_value!())
        .await?;
    let refused = rolled_back.expect_err("the restored transaction is committed");
    assert!(
        refused.contains("Transaction terminal is already selected"),
        "the restored transaction keeps its commit, so a rollback fails: {refused}"
    );
    assert_settled(&fixture.executor, &fixture.worker_id).await?;

    let live = agent_key!("HeldResources", "storage-live");
    let held = fixture
        .executor
        .invoke_and_await_typed::<Result<(), String>>(
            &fixture.component,
            &live,
            "hold_storage",
            data_value!(postgres.public_connection_string(), value.clone()),
        )
        .await?;
    assert_eq!(held, Ok(()));
    let on_live = fixture
        .executor
        .invoke_and_await_typed::<Result<(), String>>(
            &fixture.component,
            &live,
            "rollback_held_transaction",
            data_value!(),
        )
        .await?;
    assert_eq!(
        on_live,
        Err(refused),
        "a live agent refuses the rollback of the committed transaction in the same way"
    );
    for agent in [&live, &fixture.agent_id] {
        let trapped = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                agent,
                "drop_lazy_child_and_get",
                data_value!(),
            )
            .await
            .expect_err("the read of a dropped child through the array traps");
        assert_worker_error!(
            trapped,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::Unknown(details),
                ..
            } if details.contains("resource not present"),
            "the array of {agent:?} shares the child's entry with the dropped handle, so the \
             read finds no entry, on the live agent and on the restored one alike"
        );
    }

    Ok(())
}

/// An agent that keeps a cache vacancy it never filled and one that it filled restarts from its
/// runtime image. As after replay, only the vacancy it never filled accepts a fill: the fill
/// stores its value, and the fill of the other vacancy traps, as a second fill does on a live
/// agent. A restore that made every vacancy available would accept both fills, and one that made
/// every vacancy filled would refuse both.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_restores_which_kept_cache_vacancies_accept_a_fill(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        let available = format!("available-{}", Uuid::new_v4());
        let filled = format!("filled-{}", Uuid::new_v4());
        let mut fixture = HeldResourcesFixture::start(
            deps,
            last_unique_id,
            host_api_tests,
            &store,
            "vacancy-restart",
        )
        .await?;
        let held: Result<(), String> = fixture
            .call(
                "hold_vacancies",
                data_value!(available.clone(), filled.clone(), b"before".to_vec()),
            )
            .await?;
        assert_eq!(held, Ok(()));
        let image = fixture.image_after_last_invocation().await?;

        let mut fixture = fixture.restart_from(image).await?;

        let accepted: Result<(), String> = fixture
            .call(
                "fill_held_vacancy",
                data_value!(available.clone(), b"after".to_vec()),
            )
            .await?;
        assert_eq!(
            accepted,
            Ok(()),
            "the vacancy that was never filled accepts a fill"
        );
        let cached: Result<Option<Vec<u8>>, String> =
            fixture.call("cached", data_value!(available)).await?;
        assert_eq!(
            cached,
            Ok(Some(b"after".to_vec())),
            "the fill after the restore stores its value"
        );
        assert_settled(&fixture.executor, &fixture.worker_id).await?;

        let refused = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.component,
                &fixture.agent_id,
                "fill_held_vacancy",
                data_value!(filled, b"again".to_vec()),
            )
            .await
            .expect_err("the vacancy that was filled refuses a second fill");
        assert_worker_error!(
            refused,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::Unknown(details),
                ..
            } if details.contains("vacancy is already filled"),
            "the restored filled vacancy keeps its claim"
        );
        Ok(())
    })
    .await
}

/// Two lazy values that share a child that no handle holds decline the capture, because a restore
/// cannot give both of them one entry. Once the guest drops one of them, the next capture gives an
/// image.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn two_lazy_values_that_share_an_unheld_child_decline_the_capture_until_one_is_dropped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        let fixture = HeldResourcesFixture::start(
            deps,
            last_unique_id,
            host_api_tests,
            &store,
            "storage-shared",
        )
        .await?;
        for method in ["share_lazy_child", "release_shared_lazy_child"] {
            let result = fixture
                .executor
                .invoke_and_await_typed::<Result<(), String>>(
                    &fixture.component,
                    &fixture.agent_id,
                    method,
                    data_value!(),
                )
                .await?;
            assert_eq!(result, Ok(()), "{method}");
        }
        let started = |oplog: &[PublicOplogEntryWithIndex], method: &str| {
            oplog
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                        PublicAgentInvocation::AgentMethodInvocation(invocation)
                            if invocation.method_name == method =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_else(|| panic!("the oplog has the {method} invocation"))
        };
        let oplog = fixture
            .executor
            .wait_for_oplog(
                &fixture.worker_id,
                SNAPSHOT_TIMEOUT,
                "the runtime image after the agent drops one of the sharing values",
                |oplog| {
                    image_records(oplog).last().is_some_and(|(image, _)| {
                        *image > started(oplog, "release_shared_lazy_child")
                    })
                },
            )
            .await?;
        let (shared_at, released_at) = (
            started(&oplog, "share_lazy_child"),
            started(&oplog, "release_shared_lazy_child"),
        );
        assert!(
            image_records(&oplog)
                .iter()
                .all(|(image, _)| *image < shared_at || *image > released_at),
            "the interval that ends while two lazy values share a child that no handle holds \
             declines: {:?}",
            image_records(&oplog)
        );
        Ok(())
    })
    .await
}

/// What `use_held_http` reads: the entries of the kept fields after an append, whether the
/// response headers refuse an append, the connect timeout of the options, and the status and body
/// of the response.
type HeldHttpReads = (Vec<String>, bool, Option<u64>, u16, String);

/// An agent that keeps HTTP, websocket, durable stream and tool resources restarts from its
/// runtime image and uses them as replay leaves them. The unread response gives its recorded
/// status, and its first body read sends the recorded request again, so the peer sees a second
/// request with the recorded body, idempotency key and trace parent, and the body arrives. The fields keep their entry and accept an append, the response
/// headers refuse one, and the options keep their timeout. The websocket that reports a lost
/// connection reports a lost session without a new connection; the one that reconnects connects
/// again and sends.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_restores_the_http_and_websocket_resources_an_agent_keeps_from_its_runtime_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_the_http_and_websocket_resources(last_unique_id, deps, host_api_tests, &store)
            .await
    })
    .await
}

async fn restores_the_http_and_websocket_resources(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let http_peer = HttpPeer::start().await?;
    let websocket_peer = TestPeer::start(Accept::Concurrently, PeerScript::Drain).await;
    let mut fixture =
        HeldResourcesFixture::start(deps, last_unique_id, host_api_tests, store, "http-restart")
            .await?;
    for (method, params) in [
        ("hold_http", data_value!(http_peer.authority())),
        ("hold_websockets", data_value!(websocket_peer.url())),
        (
            "hold_streams_and_tools",
            data_value!(
                "http://localhost:1/held-stream".to_string(),
                "held-tool".to_string()
            ),
        ),
    ] {
        let held: Result<(), String> = fixture.call(method, params).await?;
        assert_eq!(held, Ok(()), "{method}");
    }
    let image = fixture.image_after_last_invocation().await?;

    let mut fixture = fixture.restart_from(image).await?;

    let used: Result<HeldHttpReads, String> = fixture.call("use_held_http", data_value!()).await?;
    let (entries, headers_refuse, connect_timeout, status, body) =
        used.map_err(anyhow::Error::msg)?;
    assert_eq!(
        entries,
        ["x-kept=first", "x-kept=second"].map(String::from),
        "the fields keep their entry and stay mutable"
    );
    assert!(headers_refuse, "the response headers stay immutable");
    assert_eq!(
        connect_timeout,
        Some(7_000_000_000),
        "the options keep their timeout"
    );
    assert_eq!(status, 200, "the response keeps its recorded status");
    assert_eq!(
        body, HTTP_PEER_BODY,
        "the first body read of the restored response sends the recorded request again"
    );
    let [original, resent] = http_peer
        .received()
        .try_into()
        .map_err(|received: Vec<_>| {
            anyhow::anyhow!(
                "the body read after the restore sends the request a second time: {received:?}"
            )
        })?;
    assert_eq!(
        (original.body.as_slice(), resent.body.as_slice()),
        (b"held request".as_slice(), b"held request".as_slice()),
        "the resend carries the recorded request body"
    );
    for header in ["idempotency-key", "traceparent"] {
        assert_eq!(
            original.header(header).len(),
            1,
            "the send has one {header}"
        );
        assert_eq!(
            resent.header(header),
            original.header(header),
            "the resend has the {header} of the send"
        );
    }
    let sent: (String, String) = fixture
        .call("use_held_websockets", data_value!("after".to_string()))
        .await?;
    assert!(
        sent.0.contains("SessionLost"),
        "the websocket that reports a lost connection reports a lost session: {}",
        sent.0
    );
    assert_eq!(sent.1, "sent", "the websocket that reconnects sends");
    assert_eq!(
        websocket_peer.accepted(),
        3,
        "only the websocket that reconnects connects again"
    );
    assert_settled(&fixture.executor, &fixture.worker_id).await
}

/// An agent that keeps an authenticated durable stream reader and writer restarts from its
/// runtime image and uses them. The read and the append after the restore send the credential
/// that `new` selected, and the append continues the producer sequence, so the peer takes it as a
/// new effect and gives the next offset.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_restores_the_authenticated_durable_streams_an_agent_keeps_from_its_runtime_image(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("external_durable_streams")] external_durable_streams: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        restores_the_authenticated_durable_streams(
            last_unique_id,
            deps,
            external_durable_streams,
            &store,
        )
        .await
    })
    .await
}

async fn restores_the_authenticated_durable_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    external_durable_streams: &PrecompiledComponent,
    store: &TestFilesystemSnapshotStore,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    secrets.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "image-credential",
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            filesystem_snapshot_store: Some((
                store.clone(),
                FilesystemSnapshotUploadConfig::default(),
            )),
            environment_state_service: Some(secrets.clone()),
            ..TestExecutorOverrides::configured(|config| {
                config.oplog.default_snapshotting = EVERY_INVOCATION;
                config.oplog.default_snapshot_kind = SnapshotKind::RuntimeImage;
            })
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, external_durable_streams)
        .store()
        .await?;
    let agent = agent_key!("ImageDurableStreams", "image-restart");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_reader",
            data_value!(server.url.clone()),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "keep_writer",
            data_value!(server.url.clone()),
        )
        .await?;
    let appended = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "append_kept_writer",
            data_value!("1".to_string()),
        )
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
    assert_eq!(appended, Ok(Some("receipt-1".to_string())));
    let image = image_after_last_invocation(&executor, &worker).await?;

    let (executor, mut events) = restart_and_resume(executor, &worker).await?;
    let read = executor
        .invoke_and_await_agent(&component, &agent, "read_open_reader", data_value!())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(
        kept_recovery(&mut events).await,
        image,
        "the start restores the image after the append and keeps it"
    );
    assert_eq!(read, Ok(json_lexemes()), "the restored reader reads");
    let appended = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "append_kept_writer",
            data_value!("2".to_string()),
        )
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
    assert_eq!(
        appended,
        Ok(Some("receipt-2".to_string())),
        "the restored writer appends a new effect at the next sequence"
    );
    for (authorizations, what) in [
        (&server.peer.read_authorization, "read"),
        (&server.peer.append_authorization, "append"),
    ] {
        assert_eq!(
            authorizations.lock().unwrap().last().map(String::as_str),
            Some("Bearer image-credential"),
            "the {what} after the restore sends the credential that `new` selected"
        );
    }
    assert_settled(&executor, &worker).await
}
