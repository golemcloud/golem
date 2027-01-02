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
use axum::routing::get;
use golem_api_grpc::proto::golem::worker::{AgentInvocationMode, InvocationStart};
use golem_common::model::InterruptKind;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::{AgentInvocation, AgentInvocationResult, IdempotencyKey, InvocationId};
use golem_common::schema::SchemaValue;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{GATE_TIMEOUT, assert_pending, assert_pending_for, within};
use golem_worker_executor::worker::{
    ResultOrSubscription, WorkerDeletionHook, WorkerDeletionStage,
};
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::{assert_eq, assert_ne};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::JoinHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(UpdateV1);
inherit_test_dep!(UpdateV2);
inherit_test_dep!(UpdateV3);
inherit_test_dep!(UpdateV4);
inherit_test_dep!(CountersV2);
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

const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);
const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);
const TWO_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 2, 0);

/// The value at which the test server holds `blocking_stable` while an update is requested.
const BLOCKING_STABLE_HOLD: u64 = 2117;

/// How long a stop racing a manual update may take at each step. A step that does not come back
/// within it is the deadlock the test detects.
const DEADLOCK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the interrupt gets to reach the worker lifecycle lock that the held enqueue keeps.
const STOP_REACHES_LOCK_WINDOW: Duration = Duration::from_millis(200);
/// How long a failed agent whose update disabled its wakeup must stay without a new generation
/// after its old generation is released. It covers the rest of the unload, the stop and a start.
const NO_RESTART_WINDOW: Duration = Duration::from_secs(2);

/// The refusal of a manual update of a failed agent.
const FAILED_REFUSAL: &str =
    "Cannot manually update a failed worker. Use revert or an automatic update to recover it";
/// The refusal of a manual update of an exited agent.
const EXITED_REFUSAL: &str = "Cannot update an exited worker";

/// A `SnapshotUpdateTest` agent that completed one invocation, on an executor whose component
/// service the test can gate, and the stored revision that its updates target.
struct TerminalUpdateTest {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    outage: Arc<ComponentServiceOutage>,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    target: ComponentDto,
}

/// A method that ends the agent, and the status it leaves the agent in.
struct AgentEnd {
    method: &'static str,
    status: AgentStatus,
}

impl AgentEnd {
    /// Checks the error of the invocation that ended the agent.
    fn assert_ended(&self, error: &anyhow::Error) {
        match self.status {
            AgentStatus::Failed => {
                assert_worker_error!(*error, WorkerExecutorError::InvocationFailed { .. })
            }
            AgentStatus::Exited => assert_worker_error!(
                *error,
                WorkerExecutorError::Runtime { details } if details == "Process exited"
            ),
            other => panic!("{other} is not the status of an ended agent"),
        }
    }
}

impl TerminalUpdateTest {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        component: &PrecompiledComponent,
        v1: &UpdateV1,
    ) -> anyhow::Result<Self> {
        let outage = Arc::new(ComponentServiceOutage::default());
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(
            deps,
            last_unique_id,
            component,
            TestExecutorOverrides::default().with_component_service_outage(&outage),
        )
        .await?;
        let UpdateAgent {
            agent_id,
            worker_id,
        } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;
        executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
        let target = executor.update_component(&component.id, v1.0).await?;
        Ok(Self {
            executor,
            component,
            outage,
            agent_id,
            worker_id,
            target,
        })
    }

    /// Ends the agent with `end` and waits until it reports the end's status.
    async fn end_agent(&self, end: &AgentEnd) -> anyhow::Result<()> {
        let error = self
            .executor
            .invoke_and_await_agent(&self.component, &self.agent_id, end.method, data_value!())
            .await
            .expect_err("the method ends the agent");
        end.assert_ended(&error);
        self.executor
            .wait_for_status(&self.worker_id, end.status, STATUS_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Starts a manual update to the target in a background task.
    fn spawn_manual_update(&self, disable_wakeup: bool) -> JoinHandle<anyhow::Result<()>> {
        let executor = self.executor.clone();
        let worker_id = self.worker_id.clone();
        let target_revision = self.target.revision;
        spawn(async move {
            executor
                .manual_update_worker(&worker_id, target_revision, disable_wakeup)
                .await
        })
    }

    /// Checks that `error` is `refusal`, and that the refused update left the agent `status` on
    /// its revision, with `pending_invocations` pending invocations and no update.
    async fn assert_refused(
        &self,
        error: &anyhow::Error,
        status: AgentStatus,
        refusal: &str,
        pending_invocations: u64,
    ) -> anyhow::Result<()> {
        assert!(
            matches!(
                error.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::InvalidRequest { details }) if details == refusal
            ),
            "expected the refusal {refusal:?}, found {error:?}"
        );
        let after = self.executor.get_worker_metadata(&self.worker_id).await?;
        assert_eq!(after.status, status);
        assert_eq!(
            after.component_revision, self.component.revision,
            "a refused update keeps the revision"
        );
        assert_eq!(
            after.pending_invocation_count, pending_invocations,
            "a refused update queues no invocation"
        );
        assert_eq!(
            UpdateCounts::of(&after),
            UpdateCounts::new(0, 0, 0),
            "a refused update records no update"
        );
        Ok(())
    }
}

/// Ends the agent, then requests a manual update with and without wakeup. No target can make an
/// ended agent run a manual update, so each request is refused before it fetches the target's
/// metadata, and leaves no pending work.
async fn manual_updates_of_an_ended_agent_are_refused(
    test: TerminalUpdateTest,
    end: AgentEnd,
    refusal: &str,
) -> anyhow::Result<()> {
    test.end_agent(&end).await?;
    let before = test.executor.get_worker_metadata(&test.worker_id).await?;
    // The gate is never released: a request that reaches it fails the test.
    let FetchGate {
        mut entered,
        release: _release,
    } = test.outage.gate_metadata(test.target.revision);

    for disable_wakeup in [false, true] {
        let error = tokio::select! {
            biased;
            _ = &mut entered => panic!("the manual update fetched target metadata before its refusal"),
            result = within(
                STATUS_TIMEOUT,
                "the refused manual update",
                test.executor.manual_update_worker(&test.worker_id, test.target.revision, disable_wakeup),
            ) => result?.expect_err("an ended agent cannot run a manual update"),
        };

        test.assert_refused(&error, end.status, refusal, before.pending_invocation_count)
            .await?;
    }
    Ok(())
}

/// A manual update request decides on the healthy status, and is held at its target metadata
/// fetch while `end` ends the agent. The terminal append is held as well.
///
/// A status read queued behind the held append must report the end: the append and the
/// publication of its status are one transaction of the state actor. The request is released
/// after the end, so only the recheck of its admission in the state actor can refuse it.
async fn a_manual_update_request_racing_the_end_is_refused_at_admission(
    test: TerminalUpdateTest,
    end: AgentEnd,
    refusal: &str,
) -> anyhow::Result<()> {
    let FetchGate {
        entered: deciding,
        release: release_decision,
    } = test.outage.gate_metadata(test.target.revision);
    let update = test.spawn_manual_update(false);
    within(GATE_TIMEOUT, "the update decision", deciding).await??;
    let (ending, release_end) = test
        .executor
        .gate_next_invocation_outcome_append(&test.worker_id.agent_id)
        .await;
    let invocation = test.executor.spawn_invoke_and_await(
        &test.component,
        &test.agent_id,
        end.method,
        data_value!(),
    );
    within(GATE_TIMEOUT, "the terminal append", ending).await??;

    let worker = test
        .executor
        .active_agent(&test.worker_id)
        .await
        .expect("the ending agent is resident")
        .primary();
    let mut status_read = pin!(worker.get_last_known_status());
    // The first poll queues the read in the state actor, behind the held append.
    let first_poll = futures::poll!(status_read.as_mut());
    release_end.send(false).unwrap();
    let published = match first_poll {
        Poll::Ready(status) => status,
        Poll::Pending => within(GATE_TIMEOUT, "the status read", status_read).await?,
    };
    let error = within(STATUS_TIMEOUT, "the ending invocation", invocation)
        .await??
        .expect_err("the method ends the agent");
    end.assert_ended(&error);
    release_decision.send(()).unwrap();
    let error = within(STATUS_TIMEOUT, "the refused manual update", update)
        .await??
        .expect_err("the admission must refuse an update of an ended agent");

    assert_eq!(
        published.status, end.status,
        "a status read queued behind the terminal append reports it"
    );
    test.assert_refused(&error, end.status, refusal, 0).await
}

#[test]
#[timeout("120s")]
async fn a_manual_update_of_a_failed_agent_is_rejected_without_pending_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = TerminalUpdateTest::start(deps, last_unique_id, agent_update_v2, v1).await?;
    let end = AgentEnd {
        method: "suffix_trap",
        status: AgentStatus::Failed,
    };
    manual_updates_of_an_ended_agent_are_refused(test, end, FAILED_REFUSAL).await
}

#[test]
#[timeout("120s")]
async fn a_manual_update_of_an_exited_agent_is_rejected_without_pending_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = TerminalUpdateTest::start(deps, last_unique_id, agent_update_v2, v1).await?;
    let end = AgentEnd {
        method: "suffix_exit",
        status: AgentStatus::Exited,
    };
    manual_updates_of_an_ended_agent_are_refused(test, end, EXITED_REFUSAL).await
}

#[test]
#[timeout("120s")]
async fn a_manual_update_request_racing_a_terminal_failure_is_refused_at_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = TerminalUpdateTest::start(deps, last_unique_id, agent_update_v2, v1).await?;
    let end = AgentEnd {
        method: "suffix_trap",
        status: AgentStatus::Failed,
    };
    a_manual_update_request_racing_the_end_is_refused_at_admission(test, end, FAILED_REFUSAL).await
}

#[test]
#[timeout("120s")]
async fn a_manual_update_request_racing_an_exit_is_refused_at_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = TerminalUpdateTest::start(deps, last_unique_id, agent_update_v2, v1).await?;
    let end = AgentEnd {
        method: "suffix_exit",
        status: AgentStatus::Exited,
    };
    a_manual_update_request_racing_the_end_is_refused_at_admission(test, end, EXITED_REFUSAL).await
}

#[test]
#[timeout("120s")]
async fn a_manual_update_racing_a_failed_reconstruction_returns_the_terminal_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = TerminalUpdateTest::start(deps, last_unique_id, agent_update_v2, v1).await?;
    test.executor
        .stop_when_idle(&test.worker_id, STATUS_TIMEOUT)
        .await?;
    let FetchGate { entered, release } = test.outage.gate_metadata(test.target.revision);
    let update = test.spawn_manual_update(true);
    within(GATE_TIMEOUT, "the update's target metadata fetch", entered).await??;

    test.outage.fail_next_get(
        test.component.revision,
        WorkerExecutorError::ComponentParseFailed {
            component_id: test.component.id,
            component_revision: test.component.revision,
            reason: "injected source reconstruction failure".into(),
        },
    );
    test.executor
        .invoke_and_await_agent(
            &test.component,
            &test.agent_id,
            "stable_value",
            data_value!(),
        )
        .await
        .expect_err("reconstruction must fail");
    // The reconstructing invocation stays pending; the refused updates must add nothing to it.
    let failed = test
        .executor
        .wait_for_status(&test.worker_id, AgentStatus::Failed, STATUS_TIMEOUT)
        .await?;
    within(
        STATUS_TIMEOUT,
        "the failed reconstruction to unload",
        async {
            while test.executor.worker_is_loaded(&test.worker_id).await {
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    release.send(()).unwrap();
    let original = within(STATUS_TIMEOUT, "the original manual update", update)
        .await??
        .expect_err("the original update must report the terminal refusal");
    let repeated = test
        .executor
        .manual_update_worker(&test.worker_id, test.target.revision, true)
        .await
        .expect_err("the repeated update must report the same refusal");

    for error in [original, repeated] {
        test.assert_refused(
            &error,
            AgentStatus::Failed,
            FAILED_REFUSAL,
            failed.pending_invocation_count,
        )
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_of_a_failed_agent_recovers_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = TerminalUpdateTest::start(deps, last_unique_id, agent_update_v2, v1).await?;
    test.end_agent(&AgentEnd {
        method: "suffix_trap",
        status: AgentStatus::Failed,
    })
    .await?;

    test.executor
        .auto_update_worker(&test.worker_id, test.target.revision, false)
        .await?;
    let recovered = test
        .executor
        .wait_for_update_counts(&test.worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;

    assert_eq!(recovered.component_revision, test.target.revision);
    assert_eq!(
        test.executor
            .invoke_and_await_typed::<u32>(
                &test.target,
                &test.agent_id,
                "stable_value",
                data_value!()
            )
            .await?,
        7
    );
    test.executor
        .wait_for_status(&test.worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    Ok(())
}

/// Holds the first unload of `owner` before its filesystem cleanup. The held generation has
/// stopped running and its failure is published, but it has not stopped yet: its lifecycle is
/// still `Running`, so a start then only wakes the loop that is exiting.
struct UnloadGate {
    owner: OwnedAgentId,
    entered: Semaphore,
    release: Semaphore,
    gated: AtomicBool,
}

#[async_trait::async_trait]
impl WorkerDeletionHook for UnloadGate {
    async fn before_filesystem_cleanup(&self, owner: &OwnedAgentId) {
        if owner == &self.owner && !self.gated.swap(true, Ordering::AcqRel) {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
    }

    async fn before_stage(
        &self,
        _owner: &OwnedAgentId,
        _stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }
}

/// A [`TerminalUpdateTest`] agent that failed, with its failed generation held in its unload by
/// `gate`, and `started`, which resolves when a later generation of the agent is constructed.
struct HeldFailedAgent {
    test: TerminalUpdateTest,
    gate: Arc<UnloadGate>,
    started: oneshot::Receiver<Result<(), WorkerExecutorError>>,
}

impl HeldFailedAgent {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        component: &PrecompiledComponent,
        v1: &UpdateV1,
    ) -> anyhow::Result<Self> {
        let test = TerminalUpdateTest::start(deps, last_unique_id, component, v1).await?;
        let gate = Arc::new(UnloadGate {
            owner: test.worker_id.clone(),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            gated: AtomicBool::new(false),
        });
        test.executor.set_worker_deletion_hook(gate.clone());
        test.end_agent(&AgentEnd {
            method: "suffix_trap",
            status: AgentStatus::Failed,
        })
        .await?;
        within(
            GATE_TIMEOUT,
            "the failed generation to reach its unload gate",
            gate.entered.acquire(),
        )
        .await??
        .forget();
        let started = test
            .executor
            .probe_next_primary_context(&test.worker_id.agent_id, |_| Box::pin(async { Ok(()) }));
        Ok(Self {
            test,
            gate,
            started,
        })
    }
}

/// The start of an automatic update that arrives while the failed generation unloads finds that
/// generation still running; the agent starts again once the generation has stopped.
#[test]
#[timeout("120s")]
async fn an_automatic_update_during_the_unload_of_a_failed_agent_recovers_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let HeldFailedAgent {
        test,
        gate,
        started,
    } = HeldFailedAgent::start(deps, last_unique_id, agent_update_v2, v1).await?;

    test.executor
        .auto_update_worker(&test.worker_id, test.target.revision, false)
        .await?;
    gate.release.add_permits(1);

    within(SETTLE_TIMEOUT, "a new generation for the update", started).await???;
    let recovered = test
        .executor
        .wait_for_update_counts(&test.worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(recovered.component_revision, test.target.revision);
    assert_eq!(
        test.executor
            .invoke_and_await_typed::<u32>(
                &test.target,
                &test.agent_id,
                "stable_value",
                data_value!()
            )
            .await?,
        7
    );
    Ok(())
}

/// An automatic update with `disable_wakeup` that arrives while the failed generation unloads
/// asks for no start, so the stop of that generation starts nothing: the update stays pending
/// and the agent stays failed until a start is requested.
#[test]
#[timeout("120s")]
async fn an_automatic_update_without_wakeup_during_the_unload_of_a_failed_agent_stays_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v1: &UpdateV1,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let held = HeldFailedAgent::start(deps, last_unique_id, agent_update_v2, v1).await?;
    let mut started = held.started;
    let test = &held.test;

    test.executor
        .auto_update_worker(&test.worker_id, test.target.revision, true)
        .await?;
    held.gate.release.add_permits(1);

    // A timing check: the released generation stops and nothing starts the agent meanwhile.
    assert_pending_for(
        &mut started,
        NO_RESTART_WINDOW,
        "a new generation of the failed agent for an update that disabled its wakeup",
    )
    .await;
    let pending = test.executor.get_worker_metadata(&test.worker_id).await?;
    assert_eq!(
        UpdateCounts::of(&pending),
        UpdateCounts::new(1, 0, 0),
        "the update stays pending"
    );
    assert_eq!(pending.component_revision, test.component.revision);
    assert!(
        !test.executor.worker_is_loaded(&test.worker_id).await,
        "the failed agent stays stopped"
    );

    // A requested start runs the queued update, so the probe above was armed for that start.
    test.executor.resume(&test.worker_id, false).await?;
    within(SETTLE_TIMEOUT, "a new generation for the resume", started).await???;
    test.executor
        .wait_for_update_counts(&test.worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn queued_methods_validate_against_the_selected_update_revision(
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
    let mut http_server = TestHttpServer::start().await;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(
                &component,
                &agent_id,
                "revision_one_only",
                data_value!()
            )
            .await?,
        1
    );
    let target = executor.update_component(&component.id, v2.0).await?;
    let mut control = http_server.f1_control(BLOCKING_STABLE_HOLD).await;
    let held = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "blocking_stable",
        data_value!(BLOCKING_STABLE_HOLD),
    );
    control.await_reached().await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let pending = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(1, 0, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, component.revision);

    // Raw invocations on the primary worker observe `Pending` and the revision each one ran on.
    let invocation = |method_name: &str| AgentInvocation::AgentMethod {
        ancestors: Default::default(),
        idempotency_key: InvocationId(uuid::Uuid::new_v4()),
        method_name: method_name.to_string(),
        allow_streams: false,
        input: data_value!().value().clone().try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: Caller::anonymous(),
        parent_invocation: None,
        scope_card: None,
        authority: None,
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
        assert_pending(read, "a cache miss cannot complete while the gate is held").await;
    }
    assert!(!held.is_finished());
    control.resume();
    assert_eq!(held.await??.into_typed::<u32>()?, 100);

    // The queued calls validate against revision two: the removed method is rejected and the
    // added one runs on the selected revision.
    assert!(matches!(
        worker.clone().invoke_and_await(removed).await,
        Err(WorkerExecutorError::InvalidRequest { details })
            if details.contains("revision_one_only") && details.contains("not found")
    ));
    let output = worker.clone().invoke_and_await(added).await?;
    assert_eq!(output.component_revision, Some(target.revision));
    assert!(matches!(
        output.result,
        AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(2)
        }
    ));

    // Each held read executes on revision two on its own.
    let mut values = Vec::new();
    for read in reads {
        let output = read.await?;
        assert_eq!(output.component_revision, Some(target.revision));
        let AgentInvocationResult::AgentMethod {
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
            .invoke_and_await_typed::<u32>(
                &component,
                &agent_id,
                "accumulated_value",
                data_value!()
            )
            .await?,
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
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let http_server = TestHttpServer::start().await;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    let key = IdempotencyKey::fresh();
    let (_, input) = data_value!().into_parts();
    let trigger = |method_name: &str| -> anyhow::Result<InvocationStart> {
        Ok({
            let mut start = executor
                .invocation(&component, method_name)
                .on_agent(&worker_id)
                .with_component_id()
                .idempotency_key(&key)
                .with_request_key()
                .mode(AgentInvocationMode::Schedule)
                .build()?;
            start.input = Some(input.clone().try_into().map_err(anyhow::Error::msg)?);
            start
        })
    };

    executor
        .invoke_agent_session(trigger("revision_one_only")?)
        .await?;
    // Invocations run in order, so this read returns after the trigger finished.
    executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    // Revision two cannot replay the removed method, so the update restores a snapshot.
    let target = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;

    executor
        .invoke_agent_session(trigger("revision_one_only")?)
        .await?;
    assert_eq!(
        executor
            .get_oplog(&worker_id, OplogIndex::INITIAL)
            .await?
            .method_starts("revision_one_only")
            .len(),
        1,
        "the repeated trigger must not execute the method again"
    );

    http_server.abort();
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
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::invocation_session_result;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InvocationHandleOperation as Operation, InvocationLifecycleState,
        invocation_handle_response as response, invocation_handle_success as success,
    };
    use golem_common::model::agent::AgentTypeName;

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let http_server = TestHttpServer::start().await;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    let key = InvocationId(uuid::Uuid::new_v4());
    worker
        .clone()
        .invoke(AgentInvocation::AgentMethod {
            ancestors: Default::default(),
            idempotency_key: key,
            method_name: "revision_one_only".to_string(),
            input: data_value!().into_parts().1.try_into().unwrap(),
            allow_streams: false,
            invocation_context: InvocationContextStack::fresh(),
            parent_invocation: None,
            caller: callers::agent_in(
                worker_id.agent_id,
                AgentTypeName("SnapshotUpdateTest".to_string()),
                worker.get_initial_worker_metadata().fingerprint,
                worker_id.environment_id,
            ),
            scope_card: None,
            authority: None,
        })
        .await?;
    drop(worker);
    // Invocations run in order, so this read returns after the invocation finished.
    executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    // Revision two has no `revision_one_only`, so the update restores a snapshot.
    let target = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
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
            SchemaValue::U32(1).try_into().unwrap()
        )),
        "the result recorded by revision one"
    );
    assert_eq!(
        executor
            .get_oplog(&worker_id, OplogIndex::INITIAL)
            .await?
            .method_starts("revision_one_only")
            .len(),
        1,
        "observing the result does not run the method again"
    );

    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v2).await?;
    let http_server = TestHttpServer::start().await;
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

    let updated_component = executor.update_component(&component.id, v3.0).await?;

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

    drop(executor);
    http_server.abort();

    // We can call 'get' on the updated component that does not exist in previous versions, and
    // it returns the previous global state which has been transferred to it using the v2
    // component's 'save' function through the v3 component's load function.
    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);

    // The requester of the update is recorded.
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
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v2).await?;
    let http_server = TestHttpServer::start().await;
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

    let updated_component = executor.update_component(&component.id, v3.0).await?;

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
    within(
        DEADLOCK_TIMEOUT,
        "the loop to reach the update's enqueue",
        gate.entered(),
    )
    .await?;
    let stop = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        spawn(async move { executor.interrupt(&worker_id).await }.in_current_span())
    };
    // The interrupt has to take the worker down while the loop holds the lock; a short wait
    // without a hook for "the stop is waiting on the loop", then the enqueue is released.
    tokio::time::sleep(STOP_REACHES_LOCK_WINDOW).await;
    drop(gate);

    let (update, stop) = within(
        DEADLOCK_TIMEOUT,
        "the update and the stop to come back; a stop racing a manual update deadlocked",
        async { tokio::join!(update, stop) },
    )
    .await?;
    // Either may fail on its own terms - the worker is being stopped - but neither may hang, and
    // the executor has to stay usable afterwards.
    let _ = update?;
    let _ = stop?;

    // The worker is still answerable, and on a revision that is one of the two legal outcomes -
    // the method set differs between them, so the probe is the metadata rather than a call.
    let metadata = within(
        DEADLOCK_TIMEOUT,
        "the agent to answer again after the race",
        executor.get_worker_metadata(&worker_id),
    )
    .await??;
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
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let http_server = TestHttpServer::start().await;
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

    let updated_component = executor.update_component(&component.id, v3.0).await?;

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

    // We are trying to update v1 to v3 using snapshots, but v1 does not export a save function,
    // so the update attempt fails and the worker continues running the original version which
    // we can invoke.
    // f3 returns args.len() + env_vars.len(): no args, PORT, and the GOLEM_AGENT_ID,
    // GOLEM_AGENT_KEY, GOLEM_AGENT_TYPE and GOLEM_COMPONENT_REVISION that Golem sets
    assert_eq!(result.into_typed::<u64>()?, 5);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);

    // The requester of the failed update is recorded.
    assert_requested_by(&requesters, attempt, &requester, 1);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_running_followed_by_manual(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let mut http_server = TestHttpServer::start().await;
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

    let updated_component_1 = executor.update_component(&component.id, v2.0).await?;
    let updated_component_2 = executor.update_component(&component.id, v3.0).await?;

    // f1 is held at 100 while both updates are requested, and at 110 after the update restarted
    // it.
    let mut control = http_server.f1_control(100).await;
    let fiber = executor.spawn_invoke_and_await(&component, &agent_id, "f1", data_value!(20u64));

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
    let _logs_after_restart = executor.log_output_scoped(&worker_id).await?;
    control2.resume();

    let result1 = fiber.await??;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // f1 is interrupted in the middle to update the worker, so it gets restarted and eventually
    // finishes with 150. The update is marked as a success, but immediately it gets updated again
    // to v3 on which we can call the previously non-existent 'get' function to get the same state
    // that was generated by 'v2'.
    assert_eq!(result1.into_typed::<u64>()?, 150);
    assert_eq!(result2.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component_2.revision);
    assert_eq!(UpdateCounts::of(&metadata), TWO_SUCCEEDED);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_with_failing_load(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v4: &UpdateV4,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v2).await?;
    let http_server = TestHttpServer::start().await;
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

    let updated_component = executor.update_component(&component.id, v4.0).await?;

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

    // We try to update v2 to v4, but v4's load function always fails. So the component must stay
    // on v2, on which we can invoke f3.
    // f3 returns args.len() + env_vars.len(): no args, PORT, and the GOLEM_AGENT_ID,
    // GOLEM_AGENT_KEY, GOLEM_AGENT_TYPE and GOLEM_COMPONENT_REVISION that Golem sets
    assert_eq!(result.into_typed::<u64>()?, 5);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);

    Ok(())
}

/// Answers the read of the key `fault` in the bucket `save-fault`, which the save hook of
/// `SaveFaultAgent` makes, with `faults` in order and "ok" after them, and counts the reads.
struct SaveFaultKeyValueService {
    inner: Arc<dyn KeyValueService>,
    faults: &'static [&'static str],
    saves: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl KeyValueService for SaveFaultKeyValueService {
    async fn get(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if bucket == "save-fault" && key == "fault" {
            let save = self.saves.fetch_add(1, Ordering::SeqCst);
            let fault = self.faults.get(save).copied().unwrap_or("ok");
            return Ok(Some(fault.as_bytes().to_vec()));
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

/// Starts a resident `SaveFaultAgent` whose save hook reads whether to fail from the key-value
/// service: the service answers with `faults` in order and "ok" after them. Gives the agent, a new
/// revision of its component to update to, and the count of saves that read the service.
async fn start_save_fault_agent(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    constructor_parameter_echo: &PrecompiledComponent,
    faults: &'static [&'static str],
) -> anyhow::Result<SaveFaultAgent> {
    let saves = Arc::new(AtomicUsize::new(0));
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(256 * 1024 * 1024);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
            })),
            wrap_key_value_service: Some(Arc::new({
                let saves = saves.clone();
                move |inner| {
                    Arc::new(SaveFaultKeyValueService {
                        inner,
                        faults,
                        saves: saves.clone(),
                    })
                }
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
    })
}

struct SaveFaultAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    target_revision: ComponentRevision,
    saves: Arc<AtomicUsize>,
}

impl SaveFaultAgent {
    /// Requests a manual update, waits until it fails, and gives the details of the failure.
    async fn failed_update(&self) -> anyhow::Result<String> {
        self.executor
            .manual_update_worker(&self.worker_id, self.target_revision, false)
            .await?;
        let failed = self
            .executor
            .wait_for_update_counts(&self.worker_id, ONE_FAILED, SETTLE_TIMEOUT)
            .await?;
        Ok(failed_updates(&failed)
            .find_map(|update| update.details.clone())
            .unwrap_or_default())
    }

    /// Requests the manual update again at once and checks that it succeeds with the second save.
    async fn retried_update_succeeds(self) -> anyhow::Result<()> {
        self.executor
            .manual_update_worker(&self.worker_id, self.target_revision, false)
            .await?;
        let settled = self
            .executor
            .wait_for_metadata(
                &self.worker_id,
                SETTLE_TIMEOUT,
                "both manual updates to settle",
                |metadata| {
                    let UpdateCounts {
                        pending,
                        successful,
                        failed,
                    } = UpdateCounts::of(metadata);
                    pending == 0 && successful + failed == 2
                },
            )
            .await?;
        let failures: Vec<_> = failed_updates(&settled)
            .filter_map(|update| update.details.clone())
            .collect();
        let saves = self.saves.load(Ordering::SeqCst);
        assert_eq!(
            UpdateCounts::of(&settled),
            UpdateCounts::new(0, 1, 1),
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

/// A save hook that traps fails the manual update, and it traps on every save: a restart would not
/// heal it. So the agent keeps its instance after the failed update, and a second update requested
/// right after it fails without running the hook again, as before the out-of-memory restart. The
/// key-value service counts each save that reached the hook.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_manual_update_whose_save_hook_trapped_keeps_the_instance(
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
        &["trap", "trap"],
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
    let settled = agent
        .executor
        .wait_for_update_counts(&agent.worker_id, UpdateCounts::new(0, 0, 2), SETTLE_TIMEOUT)
        .await?;

    // The second update failed without running the save hook again.
    let saves = agent.saves.load(Ordering::SeqCst);
    assert_eq!(saves, 1, "{:?}", settled.updates);
    assert_ne!(settled.component_revision, agent.target_revision);
    Ok(())
}

/// A `SnapshotSaveProbe` agent of the read-only test: the call its save hook makes, the host
/// function that the read-only check names when it refuses that call, and the lines of stderr
/// the save hook writes before it.
struct SaveHookSideEffect {
    mode: &'static str,
    stderr_lines: u32,
    host_function: &'static str,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// The save hook of a manual update runs read-only: a write, an HTTP request and an RPC call in
/// it are refused before they reach their peer, so the update fails and the agent keeps its
/// revision and its state. The save's stderr stays out of the failed update's details, also when
/// the event history still holds the save's start.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_manual_update_whose_save_hook_makes_a_side_effect_fails_as_read_only(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let requests = Arc::new(AtomicUsize::new(0));
    let http_peer = LocalHttpServer::serve(Router::new().route(
        "/",
        get({
            let requests = requests.clone();
            move || {
                requests.fetch_add(1, Ordering::SeqCst);
                async { "ok" }
            }
        }),
    ))
    .await?;

    let mut agents = Vec::new();
    // Three lines keep the save's start in the event history; 256 lines evict it.
    for stderr_lines in [3u32, 256] {
        for (mode, peer, host_function) in [
            ("write", String::new(), "golem::api::create_promise"),
            ("http", http_peer.url("/"), "http::client::send"),
            (
                "rpc",
                "manual-update-save-rpc-peer".to_string(),
                "golem::rpc::wasm-rpc::upsert",
            ),
        ] {
            let agent_id = agent_key!("SnapshotSaveProbe", mode, peer, stderr_lines);
            let worker_id = executor
                .start_agent(&component.id, agent_id.clone())
                .await?;
            executor
                .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
                .await?;
            agents.push(SaveHookSideEffect {
                mode,
                stderr_lines,
                host_function,
                agent_id,
                worker_id,
            });
        }
    }
    let target = executor
        .update_component(&component.id, &agent_sdk_rust.wasm_name)
        .await?;

    for SaveHookSideEffect {
        mode,
        stderr_lines,
        host_function,
        agent_id,
        worker_id,
    } in agents
    {
        executor
            .manual_update_worker(&worker_id, target.revision, false)
            .await?;
        let failed = executor
            .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
            .await?;
        let details = failed_updates(&failed)
            .find_map(|update| update.details.clone())
            .unwrap_or_default();
        assert!(
            details.starts_with("failed to get a snapshot for manual update: ")
                && details.contains(&format!(
                    "Read-only agent method 'save-snapshot' attempted side effect via '{host_function}'"
                )),
            "{mode}, {stderr_lines} lines: {details}"
        );
        assert!(
            !details.contains("periodic snapshot save stderr"),
            "{mode}, {stderr_lines} lines: the failed update keeps the save's stderr out: {details}"
        );
        assert_ne!(
            failed.component_revision, target.revision,
            "{mode}, {stderr_lines} lines: the agent keeps its revision"
        );
        let value = executor
            .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
            .await?;
        assert_eq!(
            value.into_typed::<u64>()?,
            1,
            "{mode}, {stderr_lines} lines: the agent keeps its state"
        );
    }

    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "the HTTP request must not reach the peer"
    );
    let rpc_peer_count = executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("ReadonlyAgent", "manual-update-save-rpc-peer"),
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(
        rpc_peer_count.into_typed::<u64>()?,
        0,
        "the RPC call must not reach the peer"
    );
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

/// An `UpdateTest` agent on revision 2, with revision 3 uploaded as the update target.
struct SnapshotEnvAgent {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    target: ComponentDto,
}

/// The update agent of a manual update test, on revision 2 with `f1` called once, so its state is
/// 150. The env variable `snapshot_env` of the agent steers the save of revision 2
/// (`SAVE_SNAPSHOT`) or the load of the target revision 3 (`LOAD_SNAPSHOT`).
async fn manual_update_agent_with_snapshot_env(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    http_server: &TestHttpServer,
    snapshot_env: (&str, &str),
) -> anyhow::Result<SnapshotEnvAgent> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let mut env = http_server.env();
    env.insert(snapshot_env.0.to_string(), snapshot_env.1.to_string());
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let target = executor.update_component(&component.id, v3.0).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;
    Ok(SnapshotEnvAgent {
        component,
        agent_id,
        worker_id,
        target,
    })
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
    v3: &UpdateV3,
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
    let SnapshotEnvAgent {
        component,
        agent_id,
        worker_id,
        target,
    } = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        v3,
        &http_server,
        ("LOAD_SNAPSHOT", "read-key"),
    )
    .await?;
    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // The first snapshot load is held at its read and interrupted.
    let snapshot_key = before_update.clone().into_typed::<u64>()?.to_string();
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    assert_eq!(
        within(
            SETTLE_TIMEOUT,
            "the first snapshot load to read its key",
            loads.recv()
        )
        .await?,
        Some(snapshot_key.clone())
    );
    executor
        .interrupt_loaded_worker(
            &worker_id.agent_id,
            InterruptKind::Interrupt(Timestamp::now_utc()),
        )
        .await?;
    release.add_permits(1);
    let interrupted = executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, SETTLE_TIMEOUT)
        .await?;
    within(SETTLE_TIMEOUT, "the interrupted agent to unload", async {
        while executor.worker_is_loaded(&worker_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    // The resumed start loads the snapshot again and applies the update.
    executor.resume(&worker_id, false).await?;
    assert_eq!(
        within(
            SETTLE_TIMEOUT,
            "the second snapshot load to read its key",
            loads.recv()
        )
        .await?,
        Some(snapshot_key)
    );
    release.add_permits(1);
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    let updated = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();

    // The interrupted load left the update pending on the source revision.
    assert_eq!(interrupted.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&interrupted), UpdateCounts::new(1, 0, 0));

    // The next load applied the update with the agent's state, and no update failed.
    assert_eq!(before_update, after_update);
    assert_eq!(updated.component_revision, target.revision);
    assert_eq!(UpdateCounts::of(&updated), ONE_SUCCEEDED);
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
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let SnapshotEnvAgent {
        component,
        agent_id,
        worker_id,
        target,
    } = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        v3,
        &http_server,
        ("LOAD_SNAPSHOT", "exit"),
    )
    .await?;

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let state = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "f2", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();

    // The failed update names the exit and is classed as an interruption.
    let (details, class) = failed_updates(&failed)
        .next()
        .map(|update| {
            (
                update.details.clone().unwrap_or_default(),
                update.failure_class,
            )
        })
        .expect("the exit must record a failed update");
    assert_eq!(
        details,
        "Manual update failed to load snapshot: the agent exited during the snapshot load"
    );
    assert_eq!(class, UpdateFailureClass::Interrupted);

    // The agent stays on its source revision with its state.
    assert_eq!(state, 150);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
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
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let SnapshotEnvAgent {
        component,
        worker_id,
        target,
        ..
    } = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        v3,
        &http_server,
        ("SAVE_SNAPSHOT", "exit"),
    )
    .await?;

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    http_server.abort();

    let (details, class) = failed_updates(&failed)
        .next()
        .map(|update| {
            (
                update.details.clone().unwrap_or_default(),
                update.failure_class,
            )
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
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    manual_update_on_idle_transfers_the_state(last_unique_id, deps, agent_update_v2, v3).await
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_using_golem_rust_sdk(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    manual_update_on_idle_transfers_the_state(last_unique_id, deps, agent_update_v2, v3).await
}

/// Updates an idle `UpdateTest` agent manually from revision 2 to revision 3, and checks that
/// revision 3 answers with the state that revision 2 saved.
async fn manual_update_on_idle_transfers_the_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v2).await?;
    let http_server = TestHttpServer::start().await;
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

    let updated_component = executor.update_component(&component.id, v3.0).await?;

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

    drop(executor);
    http_server.abort();

    // We can call 'get' on the updated component that does not exist in previous versions, and
    // it returns the previous global state which has been transferred to it using the v2
    // component's 'save' function through the v3 component's load function.
    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_can_be_invoked_after_manual_snapshot_update_and_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v2).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let _logs = executor.log_output_scoped(&worker_id).await?;

    let updated_component = executor.update_component(&component.id, v3.0).await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    // restart and force the agent to reload the last snapshot
    let executor = executor.restart(Teardown::Drop).await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // The restarted agent answers on the updated revision.
    assert_eq!(result.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);

    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_))),
        "routine recovery must not append a recovery-success marker"
    );

    Ok(())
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
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    // A suffix between the two snapshots for the second update to account for.
    let initial = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    // Both revisions carry the same build, so nothing depends on a behaviour change.
    let first = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, first.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, first.revision, SETTLE_TIMEOUT)
        .await?;

    let after_first = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    let second = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, second.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, second.revision, SETTLE_TIMEOUT)
        .await?;

    let after_second = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    // Each update made its own snapshot round-trip.
    assert_ne!(second.revision, first.revision);
    assert_eq!(initial, 0);
    assert_eq!(after_first, 1);
    assert_eq!(after_second, 2);
    assert_eq!(metadata.component_revision, second.revision);
    assert_eq!(UpdateCounts::of(&metadata), TWO_SUCCEEDED);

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
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    let forward = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, forward.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, forward.revision, SETTLE_TIMEOUT)
        .await?;

    let after_forward = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    // Re-uploading the original build as a new revision is what a rollback is.
    let back = executor
        .update_component(&component.id, &agent_update_v1.wasm_name)
        .await?;
    executor
        .manual_update_worker(&worker_id, back.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, back.revision, SETTLE_TIMEOUT)
        .await?;

    let after_rollback = executor
        .invoke_and_await_typed::<u32>(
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
    assert_eq!(after_forward, 1);
    assert_eq!(after_rollback, 2);
    assert_eq!(metadata.component_revision, back.revision);
    assert_eq!(UpdateCounts::of(&metadata), TWO_SUCCEEDED);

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
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let counter_id = agent_key!("SnapshotCounter", "auto-after-manual");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    // Recorded under the original build, and unreplayable under any other one.
    let version_before = executor
        .invoke_and_await_typed::<u32>(&component, &counter_id, "component_version", data_value!())
        .await?;

    let migrated = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .manual_update_worker(&worker_id, migrated.revision, false)
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Same build again, so nothing after the snapshot can diverge.
    let later = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .auto_update_worker(&worker_id, later.revision, false)
        .await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &counter_id, "get", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    // The automatic update replayed only the suffix after the manual update's snapshot.
    assert_eq!(version_before, 1);
    assert_eq!(count, 2);
    assert_eq!(metadata.component_revision, later.revision);
    assert_eq!(UpdateCounts::of(&metadata), TWO_SUCCEEDED);

    Ok(())
}
