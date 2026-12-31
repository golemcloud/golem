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

//! A TypeScript agent with default concurrency. Exercises `TsOverlap` in
//! `test-components/agent-sdk-ts/src/non-serial.ts`, whose invocations overlap in one instance
//! while the timers and promise jobs of each run on that invocation's own task.

use crate::Tracing;
use crate::agent_sdk_ts::permissions::{OVERLAP, start_scenario};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);

/// How long a test waits for the agent to reach a state before it fails.
const WAIT: Duration = Duration::from_secs(30);
/// How often a test reads the oplog or the agent while it waits for a state.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// The shared value that the gate test's calls raise A's loop to.
const GATE_TARGET: f64 = 3.0;

#[derive(Debug, FromSchema)]
struct LockState {
    held: f64,
    pending: f64,
}

#[test]
#[timeout("3m")]
async fn ts_web_locks_exclude_siblings_across_awaits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let probe = OverlapAgent::start(deps, &context, component, "web-locks").await?;
    let release: PromiseId = probe.call("createRelease", data_value!()).await?;
    let a = tokio::spawn({
        let executor = probe.executor.clone();
        let component = probe.component.clone();
        let agent = probe.agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_typed::<String>(
                    &component,
                    &agent,
                    "lock",
                    data_value!("A", release),
                )
                .await
        }
    });
    poll_until(WAIT, POLL_INTERVAL, "A to hold the lock", || async {
        let state: LockState = probe.call("lockState", data_value!()).await?;
        Ok(if state.held == 1.0 {
            Ok(())
        } else {
            Err(format!("{state:?}"))
        })
    })
    .await?;
    let b = tokio::spawn({
        let executor = probe.executor.clone();
        let component = probe.component.clone();
        let agent = probe.agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_typed::<String>(
                    &component,
                    &agent,
                    "lock",
                    data_value!("B", release),
                )
                .await
        }
    });
    poll_until(
        WAIT,
        POLL_INTERVAL,
        "B to queue behind A's held lock",
        || async {
            let state: LockState = probe.call("lockState", data_value!()).await?;
            Ok(if state.held == 1.0 && state.pending == 1.0 {
                Ok(())
            } else {
                Err(format!("{state:?}"))
            })
        },
    )
    .await?;
    assert_eq!(
        probe
            .call::<Vec<String>>("lockEvents", data_value!())
            .await?,
        ["A:entered"]
    );
    probe
        .executor
        .complete_promise(&probe.component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(
        within(WAIT, "A to leave its critical section", a).await???,
        "A"
    );
    assert_eq!(
        within(WAIT, "B to enter and leave after A", b).await???,
        "B"
    );
    let expected = [
        "A:entered",
        "A:left:anonymous",
        "B:entered",
        "B:left:anonymous",
    ];
    assert_eq!(
        probe
            .call::<Vec<String>>("lockEvents", data_value!())
            .await?,
        expected
    );
    let probe = probe.restart().await?;
    assert_eq!(
        probe
            .call::<Vec<String>>("lockEvents", data_value!())
            .await?,
        expected
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn ts_detached_callback_keeps_its_lock_until_settled_after_invocation_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let probe = OverlapAgent::start(deps, &context, component, "failed-web-lock").await?;
    let release: PromiseId = probe.call("createRelease", data_value!()).await?;
    let failure = probe
        .executor
        .invoke_and_await_agent(
            &probe.component,
            &probe.agent,
            "failWithLock",
            data_value!(release.clone()),
        )
        .await;
    assert!(failure.is_err_and(|error| error.to_string().contains("failed lock owner")));
    let sibling = probe.call::<String>("lock", data_value!("next", release.clone()));
    let release_holder = async {
        poll_until(
            WAIT,
            POLL_INTERVAL,
            "the sibling to queue behind the detached callback",
            || async {
                let state: LockState = probe.call("lockState", data_value!()).await?;
                Ok(if state.held == 1.0 && state.pending == 1.0 {
                    Ok(())
                } else {
                    Err(format!("{state:?}"))
                })
            },
        )
        .await?;
        probe
            .executor
            .complete_promise(&probe.component.environment_id, &release, vec![1])
            .await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, ()) = within(WAIT, "the sibling to acquire the released lock", async {
        tokio::try_join!(sibling, release_holder)
    })
    .await??;
    assert_eq!(result, "next");
    let state: LockState = probe.call("lockState", data_value!()).await?;
    assert_eq!(state.held, 0.0);
    assert_eq!(state.pending, 0.0);
    Ok(())
}

#[derive(Debug, Clone, FromSchema, PartialEq)]
struct Observation {
    invocation_id: String,
    caller: String,
    env: String,
}

/// What `PermissionCaller.lendToOverlapTimer` returns: the invocation that armed the timer, and
/// what its timer callback observed.
#[derive(Debug, FromSchema)]
struct TimerObservation {
    armed: String,
    observation: Observation,
}

/// One invocation of a method: its invocation id as the guest reports it
/// (`<agent id>.<uuid>`), and where its `AgentInvocationStarted`, `AgentInvocationFinished` and
/// `AgentInvocationSettled` lie in the oplog.
#[derive(Debug, Clone)]
struct Invocation {
    id: String,
    started: OplogIndex,
    finished: Option<OplogIndex>,
    settled: Option<OplogIndex>,
}

/// A started `TsOverlap` agent on a fresh executor.
struct OverlapAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    agent_id: OwnedAgentId,
}

impl OverlapAgent {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        agent_sdk_ts: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        let executor = start(deps, context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_ts)
            .store()
            .await?;
        let agent = agent_key!(OVERLAP, name);
        let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            executor,
            component,
            agent,
            agent_id,
        })
    }

    async fn call<T: FromSchema + Send>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.executor
            .invoke_and_await_typed(&self.component, &self.agent, method, params)
            .await
    }

    /// Stops the executor without a shutdown and starts a new one with the same context.
    async fn restart(self) -> anyhow::Result<Self> {
        Ok(Self {
            executor: self.executor.restart(Teardown::Drop).await?,
            ..self
        })
    }
}

/// The invocations of `method` in the agent's oplog, in the order they started.
async fn method_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<Vec<Invocation>> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    Ok(oplog
        .method_starts(method)
        .into_iter()
        .map(|start| {
            let PublicOplogEntry::AgentInvocationStarted(params) = &start.entry else {
                unreachable!("method_starts holds only AgentInvocationStarted entries")
            };
            let PublicAgentInvocation::AgentMethodInvocation(call) = &params.invocation else {
                unreachable!("method_starts holds only agent method invocations")
            };
            let record = oplog.invocation(&call.invocation_id);
            Invocation {
                id: format!("{}.{}", agent_id.agent_id, call.invocation_id),
                started: start.oplog_index,
                finished: record
                    .terminals
                    .iter()
                    .find(|entry| {
                        matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                    })
                    .map(|entry| entry.oplog_index),
                settled: record.settled.first().map(|entry| entry.oplog_index),
            }
        })
        .collect())
}

/// Waits until an invocation of `method` has started, or with `finished` has also finished, and
/// returns the first one.
async fn wait_for_invocation(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
    finished: bool,
) -> anyhow::Result<Invocation> {
    poll_until(
        WAIT,
        POLL_INTERVAL,
        format!("{method} to reach the expected state"),
        || async {
            let invocations = method_invocations(executor, agent_id, method).await?;
            Ok(invocations
                .iter()
                .find(|invocation| !finished || invocation.finished.is_some())
                .cloned()
                .ok_or_else(|| format!("{invocations:?}")))
        },
    )
    .await
}

/// The anchors of the host calls recorded after `after`, by the `AgentInvocationStarted` of the
/// invocation that made each call.
async fn host_call_anchors_after(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    after: OplogIndex,
) -> anyhow::Result<Vec<OplogIndex>> {
    Ok(executor
        .get_oplog(agent_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => start.invocation_id.map(|id| id.anchor),
            _ => None,
        })
        .collect())
}

/// The S1 scenario: A, which received a lent scope card, arms a timer whose callback waits for a
/// release promise; B runs and returns while it waits; then the release lets the callback observe.
struct S1Run {
    executor: TestWorkerExecutor,
    overlap_id: OwnedAgentId,
    /// A, after the callback observed.
    a: Invocation,
    lent: TimerObservation,
    b: Invocation,
    b_observation: Observation,
}

/// Runs the S1 scenario. With `await_timer`, A returns only after its timer callback observed;
/// otherwise A returns first, and B starts after A's result.
async fn run_s1(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    agent_sdk_ts: &PrecompiledComponent,
    name: &str,
    await_timer: bool,
) -> anyhow::Result<S1Run> {
    let scenario = start_scenario(deps, context, agent_sdk_ts, &format!("lender-{name}")).await?;
    let executor = scenario.executor.clone();
    let component = scenario.component.clone();
    let overlap = agent_key!(OVERLAP, name);
    let overlap_id = executor.start_agent(&component.id, overlap.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_typed(&component, &overlap, "createRelease", data_value!())
        .await?;
    let a_method = if await_timer {
        "armAndAwaitTimer"
    } else {
        "armTimer"
    };

    let lender = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let caller = scenario.caller.clone();
        let release = release.clone();
        let name = name.to_string();
        async move {
            executor
                .invoke_and_await_typed::<TimerObservation>(
                    &component,
                    &caller,
                    "lendToOverlapTimer",
                    data_value!(name, release, await_timer),
                )
                .await
        }
    });
    wait_for_invocation(&executor, &overlap_id, a_method, !await_timer).await?;

    // B must not wait for A's timer callback: the callback waits for a promise that is completed
    // only after B returned.
    let b_observation: Observation = within(
        WAIT,
        "B, which must not wait for A's timer callback",
        executor.invoke_and_await_typed::<Observation>(
            &component,
            &overlap,
            "observe",
            data_value!(),
        ),
    )
    .await??;
    assert!(!lender.is_finished(), "A's timer callback did not wait");
    let b = wait_for_invocation(&executor, &overlap_id, "observe", true).await?;
    let a_before_release = method_invocations(&executor, &overlap_id, a_method).await?[0].clone();
    assert!(
        a_before_release.settled.is_none(),
        "A settled before its timer callback ran: {a_before_release:?}"
    );

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let lent = lender.await??;
    let a = wait_for_invocation(&executor, &overlap_id, a_method, true).await?;
    Ok(S1Run {
        executor,
        overlap_id,
        a,
        lent,
        b,
        b_observation,
    })
}

/// What holds for A's timer callback in both S1 cases (1.2 Rules 8 and 18): it runs as A, with A's
/// invocation id and caller, and records its host calls under A after B returned. B, which
/// overlaps A, runs as itself and never sees the variable that A's lent card grants.
async fn assert_callback_runs_as_a(run: &S1Run) -> anyhow::Result<()> {
    // The callback runs as A.
    assert_eq!(run.lent.armed, run.a.id);
    assert_eq!(run.lent.observation.invocation_id, run.a.id);
    assert_eq!(run.lent.observation.caller, "agent:PermissionCaller");

    // B runs as itself.
    assert_eq!(run.b_observation.invocation_id, run.b.id);
    assert_ne!(run.b_observation.caller, run.lent.observation.caller);
    assert_eq!(run.b_observation.env, "<absent>", "B uses A's lent card");

    // The callback's host calls after B returned are recorded under A, not B.
    let b_finished = run.b.finished.expect("B finished");
    let anchors = host_call_anchors_after(&run.executor, &run.overlap_id, b_finished).await?;
    assert!(
        anchors.contains(&run.a.started),
        "A's timer callback recorded no host call under A after B returned: {anchors:?}"
    );
    assert!(
        !anchors.contains(&run.b.started),
        "a host call after B returned is recorded under B: {anchors:?}"
    );
    Ok(())
}

/// S1, before A's result. A arms a timer and awaits its callback; B runs and returns while the
/// callback waits. Until A's final outcome, the card that A's caller lent to A authorizes the
/// callback (1.2 Done means: "inside a timer the invocation set").
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn ts_timer_callback_uses_the_lent_card_until_its_invocation_returns(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);

    let run = run_s1(deps, &context, agent_sdk_ts, "s1-awaited", true).await?;

    assert_callback_runs_as_a(&run).await?;
    let b_finished = run.b.finished.expect("B finished");
    assert!(
        run.a.finished.is_some_and(|finished| b_finished < finished),
        "B returned while A waited: A {:?}, B {:?}",
        run.a,
        run.b
    );
    assert_eq!(
        run.lent.observation.env, "visible",
        "the lent card authorizes A's timer callback before A's result"
    );
    Ok(())
}

/// S1, after A's result. A arms a timer and returns; B runs and returns while the callback waits,
/// and A settles only after the callback. The callback is still A's work (1.2 Rule 8), but A's
/// lent card ended at A's result, so it no longer authorizes the callback (5.3 Rules 28 and 31).
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn ts_timer_callback_runs_as_its_invocation_without_the_lent_card_after_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);

    let run = run_s1(deps, &context, agent_sdk_ts, "s1-returned", false).await?;

    assert_callback_runs_as_a(&run).await?;
    let a_finished = run.a.finished.expect("A finished");
    assert!(
        a_finished < run.b.started,
        "A returned before B started: A {:?}, B {:?}",
        run.a,
        run.b
    );
    assert!(
        run.a
            .settled
            .is_some_and(|settled| settled > run.b.finished.expect("B finished")),
        "A settles after its timer callback: {:?}",
        run.a
    );
    assert_eq!(
        run.lent.observation.env, "<absent>",
        "A's lent card ended at A's result"
    );
    Ok(())
}

/// The TypeScript gate test. A yields to the host in a loop until B's calls have raised a shared
/// value, and logs each new value it sees with the round in which it saw it. B starts only where A
/// blocks, so the log depends on where the starts landed. A real restart replays the same log.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn ts_overlapping_invocations_replay_their_interleaving_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overlap = OverlapAgent::start(deps, &context, agent_sdk_ts, "gate").await?;

    let yielding = tokio::spawn({
        let executor = overlap.executor.clone();
        let component = overlap.component.clone();
        let agent = overlap.agent.clone();
        async move {
            executor
                .invoke_and_await_typed::<f64>(
                    &component,
                    &agent,
                    "yieldUntil",
                    data_value!(GATE_TARGET),
                )
                .await
        }
    });
    wait_for_invocation(&overlap.executor, &overlap.agent_id, "yieldUntil", false).await?;
    // A ends only after these calls, so each of them starts while A runs.
    for expected in 1..=GATE_TARGET as u64 {
        let shared: f64 = overlap.call("mutate", data_value!()).await?;
        assert_eq!(shared, expected as f64);
    }
    let rounds = within(WAIT, "A to see B's calls", yielding).await???;
    let live: Vec<String> = overlap.call("log", data_value!()).await?;

    assert!(rounds >= GATE_TARGET, "A yielded {rounds} times");
    assert_eq!(
        live.iter().filter(|entry| entry.starts_with("b:")).count(),
        GATE_TARGET as usize,
        "{live:?}"
    );
    assert!(
        live.last()
            .is_some_and(|entry| entry.starts_with(&format!("a:{GATE_TARGET}@"))),
        "A sees the last value: {live:?}"
    );

    let overlap = overlap.restart().await?;
    let replayed: Vec<String> = overlap.call("log", data_value!()).await?;
    assert_eq!(
        replayed, live,
        "the log call after the restart adds no entry, so the replayed log is the live one"
    );
    Ok(())
}

/// A crash while A's timer callback waits: after a real restart the callback runs once, as A.
#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn ts_pending_timer_callback_runs_once_as_its_invocation_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overlap = OverlapAgent::start(deps, &context, agent_sdk_ts, "crash").await?;
    let release: PromiseId = overlap.call("createRelease", data_value!()).await?;
    let armed: String = overlap
        .call("armTimer", data_value!(release.clone()))
        .await?;

    let overlap = overlap.restart().await?;
    let before: Vec<Observation> = overlap.call("observations", data_value!()).await?;
    assert_eq!(before, vec![], "the callback waits for the release");
    overlap
        .executor
        .complete_promise(&overlap.component.environment_id, &release, vec![1])
        .await?;
    let observed: Vec<Observation> = poll_until(
        WAIT,
        POLL_INTERVAL,
        "the timer callback to run after the restart",
        || async {
            let observed: Vec<Observation> = overlap.call("observations", data_value!()).await?;
            Ok(if observed.is_empty() {
                Err("no observation yet".to_string())
            } else {
                Ok(observed)
            })
        },
    )
    .await?;

    // The callback ran once, as A.
    let a = method_invocations(&overlap.executor, &overlap.agent_id, "armTimer").await?;
    assert_eq!(a.len(), 1);
    assert_eq!(armed, a[0].id);
    assert_eq!(observed.len(), 1, "{observed:?}");
    assert_eq!(observed[0].invocation_id, a[0].id);

    let overlap = overlap.restart().await?;
    let replayed: Vec<Observation> = overlap.call("observations", data_value!()).await?;
    assert_eq!(
        replayed, observed,
        "a second restart replays the one observation"
    );
    Ok(())
}
