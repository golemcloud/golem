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
use anyhow::Context;
use golem_common::model::IdempotencyKey;
use golem_common::model::oplog::{ReplayStep, StartIdentityField};
use golem_test_framework::dsl::{CALL_TIMEOUT, within};
use golem_worker_executor_test_utils::{ReplayAdmissionStage, Teardown};
use pretty_assertions::{assert_eq, assert_ne};
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::{inherit_test_dep, test, timeout};
use tokio_util::task::AbortOnDropHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(HttpTimeout);
inherit_test_dep!(UpdateV2);
inherit_test_dep!(UpdateV3);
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

const ONE_PENDING: UpdateCounts = UpdateCounts::new(1, 0, 0);
const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);
const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);

/// The `f1` call value that the first run of a running `f1` holds at.
const HELD_F1_VALUE: u64 = 100;
/// The `f1` call value that `f1` holds at after the update restarted it.
const RESTARTED_F1_VALUE: u64 = 110;

/// The host function that writes a chunk of an outgoing request body.
const CONTENTS_WRITE: &str = "http::types::request::contents-write";
/// The host function that writes the trailers of an outgoing request body.
const TRAILERS_WRITE: &str = "http::types::request::trailers-write";

/// How long a test watches an interrupted agent for a wake-up that must not happen.
const NO_WAKEUP_WINDOW: Duration = Duration::from_secs(2);

#[test]
#[tracing::instrument]
async fn auto_update_on_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut http_server = TestHttpServer::start().await;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    // Update the agent while `f1` is held, then let the restarted `f1` run to its end.
    let mut control = http_server.f1_control(HELD_F1_VALUE).await;
    let fiber = executor.spawn_invoke_and_await(&component, &agent_id, "f1", data_value!(50u64));
    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    control.resume();
    let mut control2 = http_server.f1_control(RESTARTED_F1_VALUE).await;
    control2.await_reached().await;
    let _logs_after_restart = executor.log_output_scoped(&worker_id).await?;
    control2.resume();
    let result = fiber.await??;

    // Awaiting a result from f3 makes sure the metadata already contains the updates.
    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    // f1 is interrupted in the middle to update the worker, so it gets restarted and eventually
    // finishes with 150. The update is marked as a success.
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    // The invocation queues behind the update.
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let result = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "f2", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    // The worker has no history, so the update succeeds and f2 returns the current state, 0.
    assert_eq!(result, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}

/// An `UpdateTest` agent that is `Idle` and not loaded by `executor`, with a requested automatic
/// update to `target_revision`.
struct UnloadedIdleUpdate {
    executor: TestWorkerExecutor,
    worker_id: OwnedAgentId,
    target_revision: ComponentRevision,
}

/// Starts an `UpdateTest` agent that is `Idle` after an invocation of `f3`, which v2 replays,
/// restarts the executor so the agent is not loaded, and requests an automatic update of the
/// agent to v2.
async fn request_update_of_unloaded_idle_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    disable_wakeup: bool,
) -> anyhow::Result<UnloadedIdleUpdate> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Idle,
        "the restarted executor does not load the idle agent"
    );
    executor
        .auto_update_worker(&worker_id, updated_component.revision, disable_wakeup)
        .await?;
    Ok(UnloadedIdleUpdate {
        executor,
        worker_id,
        target_revision: updated_component.revision,
    })
}

/// An automatic update of an idle agent that the executor has not loaded starts the agent and
/// completes without another request.
#[test]
#[timeout("120s")]
async fn auto_update_on_unloaded_idle_agent_completes_without_an_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let UnloadedIdleUpdate {
        executor,
        worker_id,
        target_revision,
    } = request_update_of_unloaded_idle_agent(last_unique_id, deps, agent_update_v1, v2, false)
        .await?;

    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;

    assert_eq!(metadata.component_revision, target_revision);
    Ok(())
}

/// With `disable_wakeup`, an automatic update of an idle agent that the executor has not loaded
/// stays pending and does not start the agent. A rejected revert did not stop execution, so it
/// does not start the agent either.
#[test]
#[timeout("120s")]
async fn auto_update_with_disable_wakeup_keeps_unloaded_idle_agent_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let UnloadedIdleUpdate {
        executor,
        worker_id,
        target_revision,
    } = request_update_of_unloaded_idle_agent(last_unique_id, deps, agent_update_v1, v2, true)
        .await?;

    let rejected = executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: golem_common::model::OplogIndex::from_u64(1_000_000),
            }),
        )
        .await
        .expect_err("a cut after the end of the oplog is rejected");
    assert!(
        format!("{rejected:#}").contains("Revert must retain an earlier oplog prefix"),
        "unexpected revert error: {rejected:#}"
    );

    tokio::time::sleep(NO_WAKEUP_WINDOW).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(UpdateCounts::of(&metadata), ONE_PENDING);
    assert_ne!(metadata.component_revision, target_revision);
    Ok(())
}

/// The `/writes` route of `UpdateTest.http_write`. It answers every request and records its body.
struct WriteServer {
    server: LocalHttpServer,
    uploads: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
}

impl WriteServer {
    async fn start() -> anyhow::Result<Self> {
        let uploads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = uploads.clone();
        let router = Router::new().route(
            "/writes",
            post(move |body: Bytes| {
                received.lock().unwrap().push(body.to_vec());
                async { "accepted" }
            }),
        );
        let server = LocalHttpServer::serve(router).await?;
        Ok(Self { server, uploads })
    }

    fn uploads(&self) -> Vec<Vec<u8>> {
        self.uploads.lock().unwrap().clone()
    }
}

/// How `UpdateTest.http_write` of v1 and of v2 write the request body, chosen by the scenario
/// argument of the method.
#[derive(Clone, Copy, Debug)]
enum HttpWriteLayout {
    /// Both revisions write `abcd` in one write, so the update replays the history.
    Same,
    /// v1 writes `abcd` in one write and v2 in two writes of two bytes.
    Split,
    /// v1 writes no body, so it records only the trailers write, and v2 writes `abcd`.
    Added,
}

impl HttpWriteLayout {
    fn scenario(self) -> u8 {
        match self {
            Self::Split => 0,
            Self::Added => 1,
            Self::Same => 2,
        }
    }

    /// The body that v1 uploads.
    fn body(self) -> Vec<u8> {
        match self {
            Self::Added => Vec::new(),
            Self::Same | Self::Split => b"abcd".to_vec(),
        }
    }

    /// The host function of the first write that v1 records.
    fn recorded_function(self) -> &'static str {
        match self {
            Self::Added => TRAILERS_WRITE,
            Self::Same | Self::Split => CONTENTS_WRITE,
        }
    }

    fn update_succeeds(self) -> bool {
        matches!(self, Self::Same)
    }
}

#[test]
#[timeout("120s")]
async fn automatic_http_write_layout_updates_keep_indexed_divergence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for layout in [
        HttpWriteLayout::Same,
        HttpWriteLayout::Split,
        HttpWriteLayout::Added,
    ] {
        update_http_write_layout(deps, last_unique_id, agent_update_v1, v2, layout).await?;
    }
    Ok(())
}

/// Records one `http_write` of `layout` on v1, updates the agent to v2 automatically, and restarts
/// the executor. A same-layout update succeeds; a changed layout fails with the divergence at the
/// recorded write. Neither the update nor the restart uploads the body again.
async fn update_http_write_layout(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    layout: HttpWriteLayout,
) -> anyhow::Result<()> {
    let server = WriteServer::start().await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            server.server.env(),
            Vec::new(),
        )
        .await?;

    // The source uploads the body once and records its write.
    let status = executor
        .invoke_and_await_typed::<u16>(
            &component,
            &agent_id,
            "http_write",
            data_value!(layout.scenario()),
        )
        .await?;
    assert_eq!(status, 200);
    assert_eq!(server.uploads(), vec![layout.body()]);
    let history = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let recorded_index = history
        .starts_of(layout.recorded_function())
        .first()
        .expect("the source must record its write")
        .oplog_index;

    let target = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let expected_counts = if layout.update_succeeds() {
        ONE_SUCCEEDED
    } else {
        ONE_FAILED
    };
    let metadata = executor
        .wait_for_update_counts(&worker_id, expected_counts, SETTLE_TIMEOUT)
        .await
        .with_context(|| format!("HTTP write update {layout:?} must settle"))?;

    // A same-layout update moves the agent to the target; a changed layout keeps the source.
    let expected_revision = if layout.update_succeeds() {
        target.revision
    } else {
        component.revision
    };
    assert_eq!(metadata.component_revision, expected_revision);

    // A failed update names the recorded write and both steps.
    let failure = failed_updates(&metadata).next();
    if let Some(failure) = failure {
        assert_eq!(failure.failure_class, UpdateFailureClass::Divergence);
        let divergence = failure.divergence.as_ref().expect("indexed divergence");
        assert_eq!(divergence.oplog_index, recorded_index);
        assert_ne!(divergence.expected, divergence.actual);
        let (expected, actual) = match layout {
            HttpWriteLayout::Split => ("offered 4", "offered 2"),
            HttpWriteLayout::Same | HttpWriteLayout::Added => ("trailers-write", "contents-write"),
        };
        assert!(
            divergence.expected.to_string().contains(expected),
            "the recorded step must be the source's write: {}",
            divergence.expected
        );
        assert!(
            divergence.actual.to_string().contains(actual),
            "the replayed step must be the target's write: {}",
            divergence.actual
        );
    }
    assert_eq!(
        server.uploads(),
        vec![layout.body()],
        "the update replays the write without uploading the body again"
    );

    // The restart keeps the update outcome and does not upload the body again; the next
    // invocation uploads it once more.
    let executor = executor.restart(Teardown::Drop).await?;
    let recovered = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(UpdateCounts::of(&recovered), UpdateCounts::of(&metadata));
    assert_eq!(recovered.component_revision, metadata.component_revision);
    let recovered_failure = failed_updates(&recovered).next();
    assert_eq!(
        recovered_failure.map(|failure| (&failure.failure_class, &failure.divergence)),
        failure.map(|failure| (&failure.failure_class, &failure.divergence))
    );
    let status = executor
        .invoke_and_await_typed::<u16>(
            &component,
            &agent_id,
            "http_write",
            data_value!(layout.scenario()),
        )
        .await?;
    assert_eq!(status, 200);
    assert_eq!(server.uploads(), vec![layout.body(), layout.body()]);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn incompatible_http_timeout_update_rejects_and_recovers_queued_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_update_effect")] baseline: &PrecompiledComponent,
    http_timeout: &HttpTimeout,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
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
    let server = LocalHttpServer::serve(router).await?;
    let url = server.url("/message");
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        baseline,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let id = agent_key!("HttpUpdateProbe", "http-history");
    let worker = executor.start_agent(&component.id, id.clone()).await?;
    let result = executor
        .invoke_and_await_typed::<String>(&component, &id, "run", data_value!(url.clone()))
        .await?;
    assert_eq!(result, "response-1");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // An agent without HTTP history takes the update.
    let control_id = agent_key!("HttpUpdateProbe", "no-http-history");
    let control = executor
        .start_agent(&component.id, control_id.clone())
        .await?;
    let updated = executor
        .update_component(&component.id, http_timeout.0)
        .await?;
    executor
        .auto_update_worker(&control, updated.revision, false)
        .await?;
    let result = executor
        .invoke_and_await_typed::<String>(&component, &control_id, "ping", data_value!())
        .await?;
    assert_eq!(result, "timeout");
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(&control).await?),
        ONE_SUCCEEDED
    );

    // A ping queues behind the update of the agent with HTTP history while the target fetch is
    // held.
    let FetchGate {
        entered: fetch_entered,
        release: release_fetch,
    } = outage.gate_component(updated.revision);
    executor
        .auto_update_worker(&worker, updated.revision, false)
        .await?;
    fetch_entered.await?;
    let ping_key = IdempotencyKey::fresh();
    let stored_ping_key = executor
        .external_invocation_key(&worker.agent_id, &ping_key, "ping")
        .await?;
    let mut result_wait = crate::invocation_waits::result_wait(&worker.agent_id, &stored_ping_key);
    let ping = AbortOnDropHandle::new(executor.spawn_invoke_and_await_with_key(
        &component,
        &id,
        &ping_key,
        "ping",
        data_value!(),
    ));
    result_wait.entered().await?;
    let queued = executor.get_worker_metadata(&worker).await?;
    assert_eq!(queued.pending_invocation_count, 1);
    assert_eq!(UpdateCounts::of(&queued), ONE_PENDING);

    // The update is rejected, and the queued ping runs on the source.
    release_fetch.send(()).unwrap();
    let result = within(CALL_TIMEOUT, "the queued ping", ping).await???;
    assert_eq!(result.into_typed::<String>()?, "baseline");
    let metadata = executor.get_worker_metadata(&worker).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.pending_invocation_count, 0);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
    assert!(failed_updates(&metadata).any(|update| {
        update
            .details
            .as_deref()
            .is_some_and(|details| details.starts_with("UPDATE_REPLAY_FAILED:"))
    }));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    drop(executor);

    // The restart uses the plain executor, without the component service outage.
    let executor = start(deps, &context).await?;
    let result = executor
        .invoke_and_await_typed::<String>(&component, &id, "ping", data_value!())
        .await?;
    assert_eq!(result, "baseline");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "completed replay must not repeat HTTP"
    );

    // The oplog orders the update request, the queued ping and the rejection.
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let queued_ping = oplog
        .first_index_of(|entry| {
            matches!(entry, PublicOplogEntry::PendingAgentInvocation(params)
                if matches!(&params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == stored_ping_key))
        })
        .expect("the ping must be durably queued");
    let pending_update = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update must be enqueued");
    let failed_update = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_)))
        .expect("the update must be rejected");
    assert!(pending_update < queued_ping && queued_ping < failed_update);
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_))),
        1
    );
    for (method_name, expected_completions) in [("run", 1), ("ping", 2)] {
        assert_eq!(
            oplog.count_of(|entry| matches!(entry,
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.method_name.as_deref() == Some(method_name))),
            expected_completions,
            "unexpected completion count for {method_name}"
        );
    }

    // A fresh call makes a new HTTP request.
    let fresh = executor
        .invoke_and_await_typed::<String>(&component, &id, "run", data_value!(url))
        .await?;
    assert_eq!(fresh, "response-2");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_without_snapshot_falls_back_to_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let stable = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(stable, 7);

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;

    // The update succeeds as a plain automatic update, without errors.
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let success = successful_updates(&metadata)
        .next()
        .expect("automatic fallback must record a successful terminal outcome");
    assert_eq!(success.mode, AgentUpdateMode::Automatic);
    assert!(success.snapshot_assisted_details.is_none());

    // The full replay rebuilt the state, and the oplog records one success and no error.
    let source = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(source, 2);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_))),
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
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let http_server = TestHttpServer::start().await;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "blocking_stable",
            data_value!(903u64),
        )
        .await?;
    let target = executor.update_component(&component.id, v2.0).await?;

    // Interrupt the agent while the update's replay is held at the HTTP call.
    let mut replaying = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        "client::send",
        ReplayAdmissionStage::BeforeScope,
    );
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the replay to reach the HTTP call",
        replaying.entered(),
    )
    .await?;
    let interrupted_while_held = within(
        STATUS_TIMEOUT,
        "the interrupt",
        executor.interrupt(&worker_id),
    )
    .await;
    let while_held = executor.get_worker_metadata(&worker_id).await?;
    replaying.release();
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    let updated = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let UpdateEntries { descriptions, .. } = update_entries(&executor, &worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let stable = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "stable_value", data_value!())
        .await?;

    // The interrupt returns at once and the idle agent stays idle with its update pending.
    assert!(
        matches!(interrupted_while_held, Ok(Ok(()))),
        "{interrupted_while_held:?}"
    );
    assert_eq!(while_held.status, AgentStatus::Idle);
    assert_eq!(UpdateCounts::of(&while_held), ONE_PENDING);
    assert_eq!(while_held.component_revision, component.revision);

    // The plain automatic update completes and the agent keeps working on the target.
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

#[test]
#[timeout("120s")]
async fn automatic_full_replay_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_automatic_update_rejects_agent_mode_change(
        last_unique_id,
        deps,
        agent_update_v1,
        v3,
        SnapshotPolicy::Disabled,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn failing_auto_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let http_server = TestHttpServer::start().await;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    // The invocation queues behind the update.
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let result = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "f2", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    // f1 finished with 300. The updated f1 would return 150, which is detected as a divergence,
    // so the update fails. After this f2's original version runs, which returns a random u64.
    assert_ne!(result, 150);
    assert_ne!(result, 300);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle_with_non_diverging_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    // The invocation queues behind the update.
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let result = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "f4", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    // f3 does not change between the versions, so the update succeeds, and f4, which only
    // exists in the new version, can be called.
    assert_eq!(result, 11);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn failing_auto_update_on_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut http_server = TestHttpServer::start().await;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // Update the agent while `f1` is held, then let the restarted `f1` run to its end.
    let mut control = http_server.f1_control(HELD_F1_VALUE).await;
    let fiber = executor.spawn_invoke_and_await(&component, &agent_id, "f1", data_value!(20u64));
    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    control.resume();
    let mut control2 = http_server.f1_control(RESTARTED_F1_VALUE).await;
    control2.await_reached().await;
    let _logs_after_restart = executor.log_output_scoped(&worker_id).await?;
    control2.resume();
    let result = fiber.await??;

    // Awaiting a result from f3 makes sure the metadata already contains the updates.
    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    // f1 is interrupted in the middle to update the worker, so it gets restarted and tries to
    // get updated, but the update fails because the earlier f2 diverges from the new version.
    // The invocation continues with the original version, resulting in 300.
    assert_eq!(result.into_typed::<u64>()?, 300);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle_to_non_existing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    // The invocation queues behind the update.
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let result1 = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "f2", data_value!())
        .await?;

    // The next revision does not exist. The update to it fails, and the agent stays on the
    // first target and keeps answering invocations.
    executor
        .auto_update_worker(&worker_id, updated_component.revision.next()?, false)
        .await?;
    let result2 = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "f2", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    // The worker has no history, so the first update succeeds and f2 returns the current
    // state, 0.
    assert_eq!(result1, 0);
    assert_eq!(result2, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 1));
    let failed = failed_updates(&metadata)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();
    assert!(failed.starts_with("UPDATE_TARGET_NOT_FOUND: "), "{failed}");
    Ok(())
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("RevisionEnvAgent");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let revision = executor
        .invoke_and_await_typed::<String>(
            &component,
            &agent_id,
            "get_revision_from_env_var",
            data_value!(),
        )
        .await?;
    assert_eq!(revision, "0");

    // After an automatic update, the agent still sees the revision of its creation.
    let updated_component_1 = executor
        .update_component(&component.id, &agent_update_v1.wasm_name)
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component_1.revision, false)
        .await?;
    let revision = executor
        .invoke_and_await_typed::<String>(
            &component,
            &agent_id,
            "get_revision_from_env_var",
            data_value!(),
        )
        .await?;
    assert_eq!(revision, "0");
    // FIXME: broken as get-environment during the replay is getting cached
    // assert_eq!(result, data_value!("1"));

    // An agent created on the new revision sees that revision.
    let worker2 =
        crate::agent::create_unkeyed_agent(&executor, &component, &agent_key!("RevisionEnvAgent"))
            .await?;
    let revision = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &worker2,
        None,
        "get_revision_from_env_var",
        data_value!(),
    )
    .await?
    .into_typed::<String>()?;
    assert_eq!(revision, "1");

    // After a manual update, the agent sees the new revision.
    let updated_component_2 = executor
        .update_component(&component.id, &agent_update_v1.wasm_name)
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component_2.revision, false)
        .await?;
    let revision = executor
        .invoke_and_await_typed::<String>(
            &component,
            &agent_id,
            "get_revision_from_env_var",
            data_value!(),
        )
        .await?;
    assert_eq!(revision, "2");

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_with_disable_wakeup_keeps_worker_interrupted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut http_server = TestHttpServer::start().await;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;

    // Interrupt the agent while `f1` is held, so it is `Interrupted`.
    let control = http_server.f1_control(HELD_F1_VALUE).await;
    let fiber = executor.spawn_invoke_and_await(&component, &agent_id, "f1", data_value!(50u64));
    interrupt_held_invocation(&executor, &worker_id, control, fiber).await?;

    // Request an automatic update with disable_wakeup=true, and give an unintended wake-up time
    // to happen.
    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, true)
        .await?;
    tokio::time::sleep(NO_WAKEUP_WINDOW).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    // The agent is not woken up, and the update stays pending.
    assert_eq!(metadata.status, AgentStatus::Interrupted);
    assert_eq!(UpdateCounts::of(&metadata), ONE_PENDING);
    Ok(())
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
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let source_result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "suffix_host_value", data_value!())
        .await?;
    assert_eq!(source_result, 7);
    let updated = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let from_metadata = failed_updates(&metadata).next().expect("the update fails");
    let from_oplog = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::FailedUpdate(params) => Some(params),
            _ => None,
        })
        .expect("the oplog records the failed update");

    // The metadata and the oplog keep the class and the divergence.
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
