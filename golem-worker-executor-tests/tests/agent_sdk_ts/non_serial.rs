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

//! A TypeScript agent with `serial: false`. Exercises `TsOverlap` in
//! `test-components/agent-sdk-ts/src/non-serial.ts`, whose invocations overlap in one instance
//! while the timers and promise jobs of each run on that invocation's own task.

use crate::Tracing;
use crate::agent_sdk_ts::permissions::{OVERLAP, start_scenario};
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{OwnedAgentId, PromiseId};
use golem_common::schema::FromSchema;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestWorkerExecutor,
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

/// The invocations of `method` in the agent's oplog, in the order they started.
async fn method_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<Vec<Invocation>> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    Ok(oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method =>
                {
                    Some((call.invocation_id, entry.oplog_index))
                }
                _ => None,
            },
            _ => None,
        })
        .map(|(invocation_id, started)| Invocation {
            id: format!("{}.{invocation_id}", agent_id.agent_id),
            started,
            finished: oplog.iter().find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationFinished(params)
                    if params.invocation_id == invocation_id =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            }),
            settled: oplog.iter().find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationSettled(params)
                    if params.invocation_id == invocation_id =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            }),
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
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let invocations = method_invocations(executor, agent_id, method).await?;
        if let Some(invocation) = invocations
            .iter()
            .find(|invocation| !finished || invocation.finished.is_some())
        {
            return Ok(invocation.clone());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{method} did not reach the expected state: {invocations:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
        .invoke_and_await_agent(&component, &overlap, "createRelease", data_value!())
        .await?
        .into_typed()?;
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
                .invoke_and_await_agent(
                    &component,
                    &caller,
                    "lendToOverlapTimer",
                    data_value!(name, release, await_timer),
                )
                .await?
                .into_typed::<TimerObservation>()
        }
    });
    wait_for_invocation(&executor, &overlap_id, a_method, !await_timer).await?;

    // B must not wait for A's timer callback: the callback waits for a promise that is completed
    // only after B returned.
    let b_observation: Observation = tokio::time::timeout(
        WAIT,
        executor.invoke_and_await_agent(&component, &overlap, "observe", data_value!()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("B waited for A's timer callback"))??
    .into_typed()?;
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
    assert_eq!(run.lent.armed, run.a.id);
    assert_eq!(run.lent.observation.invocation_id, run.a.id);
    assert_eq!(run.lent.observation.caller, "agent:PermissionCaller");
    assert_eq!(run.b_observation.invocation_id, run.b.id);
    assert_ne!(run.b_observation.caller, run.lent.observation.caller);
    assert_eq!(run.b_observation.env, "<absent>", "B uses A's lent card");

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
    const TARGET: f64 = 3.0;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent = agent_key!(OVERLAP, "gate");
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;

    let yielding = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &agent, "yieldUntil", data_value!(TARGET))
                .await?
                .into_typed::<f64>()
        }
    });
    let deadline = tokio::time::Instant::now() + WAIT;
    while method_invocations(&executor, &agent_id, "yieldUntil")
        .await?
        .is_empty()
    {
        anyhow::ensure!(tokio::time::Instant::now() < deadline, "A did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // A ends only after these calls, so each of them starts while A runs.
    for expected in 1..=TARGET as u64 {
        let shared: f64 = executor
            .invoke_and_await_agent(&component, &agent, "mutate", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(shared, expected as f64);
    }
    let rounds = tokio::time::timeout(WAIT, yielding)
        .await
        .map_err(|_| anyhow::anyhow!("A did not see B's calls"))???;
    assert!(rounds >= TARGET, "A yielded {rounds} times");

    let live: Vec<String> = executor
        .invoke_and_await_agent(&component, &agent, "log", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(
        live.iter().filter(|entry| entry.starts_with("b:")).count(),
        TARGET as usize,
        "{live:?}"
    );
    assert!(
        live.last()
            .is_some_and(|entry| entry.starts_with(&format!("a:{TARGET}@"))),
        "A sees the last value: {live:?}"
    );

    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<String> = executor
        .invoke_and_await_agent(&component, &agent, "log", data_value!())
        .await?
        .into_typed()?;
    // The log call after the restart adds no entry, so the replayed log is the live one.
    assert_eq!(replayed, live);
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
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent = agent_key!(OVERLAP, "crash");
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_agent(&component, &agent, "createRelease", data_value!())
        .await?
        .into_typed()?;
    let armed: String = executor
        .invoke_and_await_agent(&component, &agent, "armTimer", data_value!(release.clone()))
        .await?
        .into_typed()?;

    drop(executor);
    let executor = start(deps, &context).await?;
    let before: Vec<Observation> = executor
        .invoke_and_await_agent(&component, &agent, "observations", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(before, vec![]);
    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;

    let deadline = tokio::time::Instant::now() + WAIT;
    let observed = loop {
        let observed: Vec<Observation> = executor
            .invoke_and_await_agent(&component, &agent, "observations", data_value!())
            .await?
            .into_typed()?;
        if !observed.is_empty() {
            break observed;
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the timer callback did not run after the restart"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let a = method_invocations(&executor, &agent_id, "armTimer").await?;
    assert_eq!(a.len(), 1);
    assert_eq!(armed, a[0].id);
    assert_eq!(observed.len(), 1, "{observed:?}");
    assert_eq!(observed[0].invocation_id, a[0].id);

    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<Observation> = executor
        .invoke_and_await_agent(&component, &agent, "observations", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(replayed, observed);
    Ok(())
}
