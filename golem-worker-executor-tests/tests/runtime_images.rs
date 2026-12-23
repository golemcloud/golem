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
use axum::Router;
use axum::routing::post;
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::account::AccountId;
use golem_common::model::agent::SnapshotKind;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogEntry, OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
    PublicSnapshotState, RuntimeImageBase, SnapshotState,
};
use golem_common::model::{AgentEvent, AgentStatus, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use http::HeaderMap;
use pretty_assertions::assert_eq;
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;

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
    #[tagged_as("gc_heap")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long a test waits for automatic snapshots and for snapshot recovery events.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an agent to reach a status.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
/// A snapshot after every second invocation: increments 1 and 2 give a full image, 3 and 4 a
/// link on it, and a fifth increment is the tail that a restart replays.
const EVERY_SECOND_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };
/// The retry policy that the guest sets before an image.
const IMAGE_POLICY: &str = "set-before-the-image";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeStatus {
    value: u64,
    constructor_calls_now: u32,
    load_calls_now: u32,
}

/// An executor whose server default snapshot kind is the application snapshot, and the Rust SDK
/// test component, whose `RuntimeImageProbe` declares runtime images, so the declared kind wins.
struct ImageFixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
}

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

/// The runtime image records of `oplog`, in order, with whether each is a link.
fn image_records(oplog: &[PublicOplogEntryWithIndex]) -> Vec<(OplogIndex, bool)> {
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
async fn kept_recovery(events: &mut UnboundedReceiver<LogEvent>) -> OplogIndex {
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
async fn assert_settled(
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

    increment(&fixture, &agent_id, 1, 4).await?;
    let oplog = fixture
        .executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime images after the second and the fourth increment",
            |oplog| image_records(oplog).len() == 2,
        )
        .await?;
    let images = image_records(&oplog);
    assert_eq!(
        images.iter().map(|(_, link)| *link).collect::<Vec<_>>(),
        vec![false, true],
        "the first image is full and the second is a link on it"
    );
    let last_image = images[1].0;
    // The tail: an increment after the last image, which the restart replays.
    increment(&fixture, &agent_id, 5, 5).await?;

    let executor = fixture.executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    let status = status(&executor, &fixture.component, &agent_id).await?;
    assert_eq!(
        kept_recovery(&mut events).await,
        last_image,
        "the start restores the last image and keeps it through the replayed tail"
    );
    assert_eq!(
        status.value, 5,
        "the image holds 4 and the replayed tail adds 1"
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
            "the runtime image after the second increment",
            |oplog| image_records(oplog).len() == 1,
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
/// skips those calls: the retry policy that the guest set and its choice not to forward trace
/// context headers.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_from_an_image_keeps_the_retry_policies_and_the_trace_header_setting(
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
    let traceparents = Arc::new(Mutex::new(Vec::new()));
    let recorded = traceparents.clone();
    let server = LocalHttpServer::serve(Router::new().route(
        "/",
        post(move |headers: HeaderMap| async move {
            recorded
                .lock()
                .unwrap()
                .push(headers.contains_key("traceparent"));
        }),
    ))
    .await?;
    let post_to_server = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        executor
            .invoke_and_await_agent(
                &fixture.component,
                &agent_id,
                "post",
                data_value!(server.url("/")),
            )
            .await?;
        Ok(())
    };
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
    post_to_server(&fixture.executor).await?;
    increment(&fixture, &agent_id, 1, 1).await?;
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
    post_to_server(&executor).await?;
    assert_eq!(
        *traceparents.lock().unwrap(),
        vec![true, false],
        "the request before set-host-state carries a traceparent header; the request after the \
         restore carries none, because the guest turned the forwarding off before the image"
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

    assert_eq!(call(&executor, "increment").await?, 1);
    assert_eq!(call(&executor, "increment").await?, 2);
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the second invocation",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    let image = image_records(&oplog)[0].0;
    // The tail after the image, which the restart replays.
    assert_eq!(call(&executor, "increment").await?, 3);

    let executor = executor
        .restart_with(Teardown::Drop, with_default_kind(SnapshotKind::Application))
        .await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    assert_eq!(
        call(&executor, "get").await?,
        3,
        "the image holds 2 and the replayed tail adds 1"
    );
    assert_eq!(
        kept_recovery(&mut events).await,
        image,
        "the start restores the image without bases kept for captures"
    );

    // The component declines application saves until `allow`.
    assert_eq!(call(&executor, "allow").await?, 3);
    assert_eq!(call(&executor, "increment").await?, 4);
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

    assert_eq!(retain(&executor, 64).await?, 64);
    assert_eq!(retain(&executor, 32).await?, 96);
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the runtime image after the second invocation",
            |oplog| image_records(oplog).len() == 1,
        )
        .await?;
    let image = image_records(&oplog)[0].0;
    // The tail, which the restart replays on top of the restored heap.
    assert_eq!(retain(&executor, 16).await?, 112);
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
    /// One retain and two garbage allocations come before the image.
    const BEFORE_IMAGE: u16 = 3;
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
    for _ in 1..BEFORE_IMAGE {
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

    // The tail, which grows the heap.
    call(&executor, "release", None).await?;
    call(&executor, "retain", Some(176)).await?;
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
    let garbage = (1..BEFORE_IMAGE).map(|_| ("garbage", Some(4u32)));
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
