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

//! Background work that outlives its method's result: the caller gets the result at the
//! export's return, the background work continues, and a real executor restart in each crash
//! window neither computes the result again nor repeats a counted effect.
//! Exercises the `BackgroundWork` and `Tally` agents of the shared `agent_sdk_rust` component.

use crate::Tracing;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationLifecycleState, InvocationSummary,
};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{
    AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, PromiseId, RetryConfig,
};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::SETTLE_TIMEOUT;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::dsl::within;
use golem_test_framework::dsl::{AgentResult, TestDsl};
use golem_test_framework::oplog::{Count, OplogRules, OplogView};
use golem_worker_executor_test_utils::Teardown;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::Instrument;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long a caller waits for a result that must not wait for background work. The
/// background work in these tests waits for a promise that the test completes only after the
/// result arrived, so a result that waits for it never arrives.
const RESULT_WAIT: Duration = Duration::from_secs(30);

struct Agents {
    component: ComponentDto,
    worker: ParsedAgentKey,
    worker_id: OwnedAgentId,
    tally: ParsedAgentKey,
    tally_id: OwnedAgentId,
    tally_name: String,
}

impl Agents {
    async fn new(
        executor: &(impl TestDsl + Sync),
        component: ComponentDto,
        context: &TestContext,
        case: &str,
    ) -> anyhow::Result<Self> {
        let tally_name = format!("{case}-tally-{}", context.redis_prefix());
        let worker = agent_key!(
            "BackgroundWork",
            format!("{case}-{}", context.redis_prefix())
        );
        let tally = agent_key!("Tally", tally_name.clone());
        let worker_id = executor.start_agent(&component.id, worker.clone()).await?;
        let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
        Ok(Self {
            worker_id,
            tally_id,
            component,
            worker,
            tally,
            tally_name,
        })
    }

    /// Completes `promise`, which an agent of the component created.
    async fn complete(
        &self,
        executor: &(impl TestDsl + Sync),
        promise: &PromiseId,
    ) -> anyhow::Result<()> {
        executor
            .complete_promise(&self.component.environment_id, promise, vec![1])
            .await
    }

    async fn create_release(
        &self,
        executor: &(impl TestDsl + Sync),
        agent: &ParsedAgentKey,
    ) -> anyhow::Result<PromiseId> {
        executor
            .invoke_and_await_agent(&self.component, agent, "create_release", data_value!())
            .await?
            .into_typed::<PromiseId>()
    }

    /// Invokes `add_after_release` and returns its result. Fails when the result does not
    /// arrive within [`RESULT_WAIT`], which is what happens when the result waits for the
    /// background work.
    async fn add_after_release(
        &self,
        executor: &(impl TestDsl + Sync),
        key: &IdempotencyKey,
        release: &PromiseId,
        tally_release: Option<PromiseId>,
        amount: u64,
    ) -> anyhow::Result<String> {
        let result = within(
            RESULT_WAIT,
            "the result of add_after_release, which must not wait for the background work",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.worker,
                key,
                "add_after_release",
                data_value!(
                    release.clone(),
                    self.tally_name.clone(),
                    tally_release,
                    amount
                ),
            ),
        )
        .await??;
        result.into_typed::<String>()
    }

    /// Invokes `add_after_http` with `key`, adding 3, and returns its result within
    /// [`RESULT_WAIT`].
    async fn add_after_http(
        &self,
        executor: &(impl TestDsl + Sync),
        key: &IdempotencyKey,
        release: &PromiseId,
        url: &str,
    ) -> anyhow::Result<String> {
        within(
            RESULT_WAIT,
            "the result of add_after_http",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.worker,
                key,
                "add_after_http",
                data_value!(
                    release.clone(),
                    url.to_string(),
                    self.tally_name.clone(),
                    3u64
                ),
            ),
        )
        .await??
        .into_typed::<String>()
    }

    /// Waits until an invocation is queued on the worker.
    async fn await_queued(&self, executor: &(impl TestDsl + Sync)) -> anyhow::Result<()> {
        poll_until(
            Duration::from_secs(30),
            Duration::from_millis(50),
            "an invocation queued on the worker",
            || async {
                let pending = executor
                    .get_worker_metadata(&self.worker_id)
                    .await?
                    .pending_invocation_count;
                Ok(if pending == 0 {
                    Err("no invocation is queued".to_string())
                } else {
                    Ok(())
                })
            },
        )
        .await
    }

    /// Checks that `method` ran once and keeps its recorded result: nothing fails or cancels it.
    async fn assert_result_kept(
        &self,
        executor: &(impl TestDsl + Sync),
        method: &str,
    ) -> anyhow::Result<()> {
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        let started = method_starts(&oplog, method);
        assert_eq!(started.len(), 1, "{method} is started once");
        assert!(
            finished_of(&oplog, &started[0]).is_some(),
            "the result of {method} is recorded"
        );
        let replaced = oplog
            .iter()
            .filter(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationFailed(params) => {
                    params.invocation_id == started[0]
                }
                PublicOplogEntry::CancelPendingInvocation(params) => {
                    params.invocation_id == started[0]
                }
                _ => false,
            })
            .collect::<Vec<_>>();
        assert!(
            replaced.is_empty(),
            "nothing fails or cancels {method}: {replaced:?}"
        );
        Ok(())
    }

    /// Invokes `add_after_timer` and returns its result within [`RESULT_WAIT`].
    async fn add_after_timer(
        &self,
        executor: &(impl TestDsl + Sync),
        timer: Duration,
        amount: u64,
    ) -> anyhow::Result<String> {
        let millis = u64::try_from(timer.as_millis())?;
        let result = within(
            RESULT_WAIT,
            "the result of add_after_timer, which must not wait for the background work",
            executor.invoke_and_await_agent(
                &self.component,
                &self.worker,
                "add_after_timer",
                data_value!(millis, self.tally_name.clone(), amount),
            ),
        )
        .await??;
        result.into_typed::<String>()
    }

    /// Waits, without invoking the worker, until the invocation of `method` settled, and
    /// returns the worker's oplog.
    async fn await_settled(
        &self,
        executor: &(impl TestDsl + Sync),
        method: &str,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        poll_until(
            Duration::from_secs(60),
            Duration::from_millis(100),
            format!("the invocation of {method} to settle by itself"),
            || async {
                let oplog = executor
                    .get_oplog(&self.worker_id, OplogIndex::INITIAL)
                    .await?;
                Ok(
                    if method_starts(&oplog, method)
                        .first()
                        .is_some_and(|invocation| !settled_of(&oplog, invocation).is_empty())
                    {
                        Ok(oplog)
                    } else {
                        Err(format!("the invocation of {method} has not settled"))
                    },
                )
            },
        )
        .await
    }

    /// Invokes `trap_after_release` with `key` and returns its result within [`RESULT_WAIT`].
    async fn trap_after_release(
        &self,
        executor: &(impl TestDsl + Sync),
        key: &IdempotencyKey,
        release: &PromiseId,
    ) -> anyhow::Result<AgentResult> {
        let result = within(
            RESULT_WAIT,
            "the result of trap_after_release",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.worker,
                key,
                "trap_after_release",
                data_value!(release.clone()),
            ),
        )
        .await??;
        Ok(result)
    }

    /// The number of completed background runs. The worker admits this invocation only after
    /// the background work of the earlier invocations ended.
    async fn completions(&self, executor: &(impl TestDsl + Sync)) -> anyhow::Result<u64> {
        executor
            .invoke_and_await_agent(&self.component, &self.worker, "completions", data_value!())
            .await?
            .into_typed::<u64>()
    }

    async fn total(&self, executor: &(impl TestDsl + Sync)) -> anyhow::Result<u64> {
        executor
            .invoke_and_await_agent(&self.component, &self.tally, "total", data_value!())
            .await?
            .into_typed::<u64>()
    }

    /// Checks the oplogs after the background work ended: the worker started and finished
    /// `method` once, the tally executed `add_when_released` once, and every invocation of both
    /// agents settled once, after its result.
    async fn assert_executed_once(
        &self,
        executor: &(impl TestDsl + Sync),
        method: &str,
    ) -> anyhow::Result<()> {
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        let started = method_starts(&oplog, method);
        assert_eq!(started.len(), 1, "{method} is started once");
        let finished = oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationFinished(params)
                        if params.invocation_id == started[0]
                )
            })
            .count();
        assert_eq!(finished, 1, "{method} records its result once");

        let tally_oplog = executor
            .get_oplog(&self.tally_id, OplogIndex::INITIAL)
            .await?;
        assert_eq!(
            method_starts(&tally_oplog, "add_when_released").len(),
            1,
            "the tally executes the background call once"
        );
        assert_each_settled_once(executor, &self.worker_id).await?;
        assert_each_settled_once(executor, &self.tally_id).await?;
        Ok(())
    }

    /// Checks that `method` recorded its result and did not settle, and that the committed oplog
    /// ends with that result: the background work waits, and its first call is not committed.
    async fn assert_nothing_committed_after_result(
        &self,
        executor: &(impl TestDsl + Sync),
        method: &str,
    ) -> anyhow::Result<()> {
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        let started = method_starts(&oplog, method);
        assert_eq!(started.len(), 1, "{method} is started once");
        let finished = finished_of(&oplog, &started[0]);
        assert!(finished.is_some(), "the result of {method} is recorded");
        assert_eq!(
            oplog.last().map(|entry| entry.oplog_index),
            finished,
            "nothing is committed after the result of {method}"
        );
        Ok(())
    }

    /// Checks the oplog of the worker before a restart in a window after the result of
    /// `method`: the result is recorded, the invocation is not settled, and a durable call whose
    /// function name contains `open_call` has no terminal. With `open_after_result`, that call
    /// starts after the result.
    async fn assert_unsettled_after_result(
        &self,
        executor: &(impl TestDsl + Sync),
        method: &str,
        open_call: &str,
        open_after_result: bool,
    ) -> anyhow::Result<()> {
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        let started = method_starts(&oplog, method);
        assert_eq!(started.len(), 1, "{method} is started once");
        let finished = finished_of(&oplog, &started[0])
            .unwrap_or_else(|| panic!("the result of {method} is recorded before the restart"));
        assert_eq!(
            settled_of(&oplog, &started[0]),
            Vec::<OplogIndex>::new(),
            "{method} is not settled before the restart"
        );
        let open = open_starts(&oplog, open_call);
        assert!(
            open.iter()
                .any(|start| !open_after_result || *start > finished),
            "a {open_call} call of {method} is open{} before the restart; open: {open:?}, \
             result at {finished}",
            if open_after_result {
                " after the result"
            } else {
                ""
            }
        );
        Ok(())
    }
}

/// The index of the `AgentInvocationFinished` of `invocation`.
fn finished_of(
    oplog: &[PublicOplogEntryWithIndex],
    invocation: &InvocationId,
) -> Option<OplogIndex> {
    oplog.first_index_of(|entry| {
        matches!(
            entry,
            PublicOplogEntry::AgentInvocationFinished(params)
                if params.invocation_id == *invocation
        )
    })
}

/// The indexes of every `AgentInvocationSettled` of `invocation`.
fn settled_of(oplog: &[PublicOplogEntryWithIndex], invocation: &InvocationId) -> Vec<OplogIndex> {
    oplog
        .invocation(invocation)
        .settled
        .iter()
        .map(|entry| entry.oplog_index)
        .collect()
}

/// The indexes of the `Start`s whose function name contains `function` and that have no `End`
/// or `Cancelled`.
fn open_starts(oplog: &[PublicOplogEntryWithIndex], function: &str) -> Vec<OplogIndex> {
    let terminated = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) => Some(params.start_index),
            PublicOplogEntry::Cancelled(params) => Some(params.start_index),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name.contains(function)
            ) && !terminated.contains(&entry.oplog_index)
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// Waits until every invocation with a recorded result in `agent_id`'s oplog settled, then
/// checks that each one settled exactly once, after its own result. The last invocation can
/// settle after its caller got the result, so the check waits for it.
async fn assert_each_settled_once(
    executor: &(impl TestDsl + Sync),
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
        let results = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationFinished(params) => {
                    Some((params.invocation_id, entry.oplog_index))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let all_settled = results
            .iter()
            .all(|(invocation, _)| !settled_of(&oplog, invocation).is_empty());
        if all_settled || tokio::time::Instant::now() >= deadline {
            each_settled_once(&oplog).check();
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Each invocation with an `AgentInvocationFinished` has exactly one `AgentInvocationSettled`,
/// and it comes after the result.
fn each_settled_once(oplog: &[PublicOplogEntryWithIndex]) -> OplogRules<'_> {
    let finished: Vec<InvocationId> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params) => Some(params.invocation_id),
            _ => None,
        })
        .collect();
    finished.into_iter().fold(
        OplogRules::of(oplog).finished_then_settled(),
        |rules, id| {
            rules.count(
                format!("AgentInvocationSettled of {id}"),
                Count::exactly(1),
                move |entry| {
                    matches!(entry, PublicOplogEntry::AgentInvocationSettled(params)
                        if params.invocation_id == id)
                },
            )
        },
    )
}

/// The invocation IDs of every started `method` invocation, in order.
fn method_starts(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    method: &str,
) -> Vec<golem_common::model::InvocationId> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == method =>
                {
                    Some(call.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Waits until `agent_id`'s oplog records a started `method` invocation.
async fn await_method_start(
    executor: &(impl TestDsl + Sync),
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<()> {
    poll_until(
        RESULT_WAIT,
        Duration::from_millis(100),
        format!("{agent_id} to start {method}"),
        || async {
            let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
            Ok(if method_starts(&oplog, method).is_empty() {
                Err("no start".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_result_arrives_before_the_background_work_ends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "result-first").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;

    let result = agents
        .add_after_release(&executor, &IdempotencyKey::fresh(), &release, None, 5)
        .await?;
    assert_eq!(result, "returned");
    assert_eq!(
        agents.total(&executor).await?,
        0,
        "the background work has not added yet"
    );

    agents.complete(&executor, &release).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the next invocation runs after the background work ended"
    );
    assert_eq!(agents.total(&executor).await?, 5);
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let settled = settled_of(&oplog, &method_starts(&oplog, "add_after_release")[0]);
    let next_started = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                if call.method_name == "completions"))
        })
        .map(|entry| entry.oplog_index)
        .expect("the next invocation is started");
    assert_eq!(settled.len(), 1, "the background work settles once");
    assert!(
        next_started > settled[0],
        "the next invocation starts at {next_started}, after the background work settled at {}",
        settled[0]
    );
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// Crash window: the method waits for its release, so its result is not recorded yet.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_before_the_result_continues_the_method(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "before-result").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();
    let params = data_value!(release.clone(), agents.tally_name.clone(), 3u64);

    executor
        .invoke_agent_with_key(
            &agents.component,
            &agents.worker,
            &key,
            "add_before_return",
            params.clone(),
        )
        .await?;
    executor
        .wait_for_status(&agents.worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let started = method_starts(&oplog, "add_before_return");
    assert_eq!(started.len(), 1);
    assert_eq!(
        finished_of(&oplog, &started[0]),
        None,
        "the result is not recorded before the restart"
    );
    assert_eq!(settled_of(&oplog, &started[0]), Vec::<OplogIndex>::new());
    assert!(
        !open_starts(&oplog, "promise").is_empty(),
        "the method's wait for its release is open before the restart"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    agents.complete(&executor, &release).await?;
    let result = executor
        .invoke_and_await_agent_with_key(
            &agents.component,
            &agents.worker,
            &key,
            "add_before_return",
            params,
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(result, 3, "the method continues and returns its result");
    assert_eq!(agents.total(&executor).await?, 3);
    agents
        .assert_executed_once(&executor, "add_before_return")
        .await?;

    drop(executor);
    Ok(())
}

/// Crash window: the result is recorded, and the background work waits for its release.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_after_the_result_completes_the_pending_background_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "pending-work").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();

    let result = agents
        .add_after_release(&executor, &key, &release, None, 5)
        .await?;
    assert_eq!(result, "returned");
    executor
        .wait_for_status(&agents.worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    agents
        .assert_unsettled_after_result(&executor, "add_after_release", "promise", false)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    agents.complete(&executor, &release).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the background work completes after the restart"
    );
    assert_eq!(agents.total(&executor).await?, 5);
    assert_eq!(
        agents
            .add_after_release(&executor, &key, &release, None, 5)
            .await?,
        "returned",
        "the same key returns the recorded result"
    );
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// Executor overrides under which an agent whose work waits stays in memory and running, instead
/// of suspending.
fn never_suspending() -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.suspend.suspend_after = Duration::from_secs(600);
            config.suspend.rpc_suspend_after = Duration::from_secs(600);
            config.suspend.wait_suspend_grace = Duration::from_secs(600);
        })),
        ..Default::default()
    }
}

/// Checks that `queued`, an invocation queued behind the drain, failed because of the operator's
/// interrupt.
fn assert_failed_by_interrupt(queued: anyhow::Result<anyhow::Result<u64>>) {
    match queued {
        Ok(Err(error)) => assert!(
            format!("{error:#}").contains("Interrupted via the Golem API"),
            "the interrupt fails the invocation queued behind the drain: {error:#}"
        ),
        other => panic!("the interrupt fails the invocation queued behind the drain: {other:?}"),
    }
}

/// Crash window: the result is recorded and the background work waits for its release, with no
/// oplog entry after the result. The agent is running until the invocation settles, so the
/// restarted executor recovers it by itself, and the completed release reaches the background
/// work, which completes without any invocation of the agent.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_while_the_drain_waits_recovers_the_agent_by_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, never_suspending()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "drain-recovery").await?;
    let owned_agent_id = agents.worker_id.clone();
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();

    assert_eq!(
        agents
            .add_after_release(&executor, &key, &release, None, 6)
            .await?,
        "returned"
    );
    agents
        .assert_nothing_committed_after_result(&executor, "add_after_release")
        .await?;
    executor
        .wait_for_status(
            &agents.worker_id,
            AgentStatus::Running,
            Duration::from_secs(5),
        )
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    poll_until(
        SETTLE_TIMEOUT,
        Duration::from_millis(50),
        "the restarted executor to recover the draining agent",
        || async {
            Ok(if executor.worker_is_loaded(&owned_agent_id).await {
                Ok(())
            } else {
                Err("the agent is not loaded".to_string())
            })
        },
    )
    .await?;
    agents.complete(&executor, &release).await?;
    agents.await_settled(&executor, "add_after_release").await?;
    assert_eq!(agents.total(&executor).await?, 6);
    assert_eq!(agents.completions(&executor).await?, 1);
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// An operator interrupt while the background work only waits for its release, with nothing
/// committed after the result, reaches the agent: the agent runs until the invocation settles.
/// The background work completes once after the agent resumes.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_interrupt_while_the_drain_only_waits_is_not_ignored(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, never_suspending()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "interrupt-waiting-drain").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();

    assert_eq!(
        agents
            .add_after_release(&executor, &key, &release, None, 2)
            .await?,
        "returned"
    );
    agents
        .assert_nothing_committed_after_result(&executor, "add_after_release")
        .await?;
    executor.interrupt(&agents.worker_id).await?;
    executor
        .wait_for_status(
            &agents.worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    agents
        .assert_result_kept(&executor, "add_after_release")
        .await?;

    executor.resume(&agents.worker_id, false).await?;
    executor
        .wait_for_status(
            &agents.worker_id,
            AgentStatus::Running,
            Duration::from_secs(10),
        )
        .await?;
    executor.interrupt(&agents.worker_id).await?;
    executor
        .wait_for_status(
            &agents.worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    executor.resume(&agents.worker_id, false).await?;
    executor
        .wait_for_status(
            &agents.worker_id,
            AgentStatus::Running,
            Duration::from_secs(10),
        )
        .await?;
    agents.complete(&executor, &release).await?;
    agents.await_settled(&executor, "add_after_release").await?;
    assert_eq!(agents.total(&executor).await?, 2);
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// Crash window: the background work's call to the tally is started and not completed, because
/// the tally waits for its own release.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_inside_a_background_call_completes_it_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "inside-call").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let tally_release = agents.create_release(&executor, &agents.tally).await?;

    let result = agents
        .add_after_release(
            &executor,
            &IdempotencyKey::fresh(),
            &release,
            Some(tally_release.clone()),
            7,
        )
        .await?;
    assert_eq!(result, "returned");
    agents.complete(&executor, &release).await?;
    await_method_start(&executor, &agents.tally_id, "add_when_released").await?;
    executor
        .wait_for_status(&agents.tally_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    agents
        .assert_unsettled_after_result(&executor, "add_after_release", "rpc", true)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    agents.complete(&executor, &tally_release).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the background call completes after the restart"
    );
    assert_eq!(
        agents.total(&executor).await?,
        7,
        "the background call adds once"
    );
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// Crash window: the background work ended, so nothing of the invocation runs again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_after_the_background_work_ended_repeats_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "work-ended").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;

    let result = agents
        .add_after_release(&executor, &IdempotencyKey::fresh(), &release, None, 5)
        .await?;
    assert_eq!(result, "returned");
    agents.complete(&executor, &release).await?;
    assert_eq!(agents.completions(&executor).await?, 1);
    assert_each_settled_once(&executor, &agents.worker_id).await?;
    let oplog_before = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "replay restores the completed background run"
    );
    assert_eq!(agents.total(&executor).await?, 5);
    let oplog_after = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let durable_calls = |oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Start(_)))
            .count()
    };
    assert_eq!(
        durable_calls(&oplog_after),
        durable_calls(&oplog_before),
        "the replayed background work makes no new durable call"
    );
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// A trap of the background work after the result is an ordinary trap of the agent: the caller
/// keeps the recorded success, the method does not run again, and the retry policy decides what
/// happens to the agent. A Rust panic is permanent, so the agent fails, and the invocation becomes
/// `background-failed`. While the background work waits, the invocation is `completed` and a
/// cancel request leaves its result unchanged: the background task does not cooperate with it.
/// The release comes only after a restart, so the trap and the
/// give-up happen in the reconstructed drain. A same-key retry then returns the recorded result
/// with the background failure, before and after another reconstruction, and a fresh key is
/// refused.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_trap_after_the_result_keeps_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    fn state_of(summary: &InvocationSummary) -> InvocationLifecycleState {
        InvocationLifecycleState::try_from(summary.state).unwrap()
    }

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let environment_id = component.environment_id;
    let agents = Agents::new(&executor, component, &context, "trap-after-result").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();

    let first = agents.trap_after_release(&executor, &key, &release).await?;
    assert_eq!(first.background_failure(), None);
    assert_eq!(first.into_typed::<String>()?, "returned");
    executor
        .wait_for_status(&agents.worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let started = method_starts(&oplog, "trap_after_release");
    assert_eq!(started.len(), 1, "the method runs once");
    let invocation = started[0];

    assert!(
        executor
            .cancel_invocation(&agents.worker_id, &invocation)
            .await?,
        "background work can still receive a cancellation request after the result"
    );
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let finished = finished_of(&oplog, &invocation).expect("the result is recorded");
    let requested = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::InvocationCancelRequested(params)
                if params.invocation_id == invocation =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(requested.len(), 1);
    assert!(requested[0] > finished);
    let draining = executor
        .get_invocation(&agents.worker_id.agent_id, environment_id, invocation)
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the draining invocation");
    assert_eq!(state_of(&draining), InvocationLifecycleState::Completed);

    let executor = executor.restart(Teardown::Release).await?;
    agents.complete(&executor, &release).await?;
    executor
        .wait_for_status(&agents.worker_id, AgentStatus::Failed, SETTLE_TIMEOUT)
        .await?;

    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        method_starts(&oplog, "trap_after_release"),
        vec![invocation],
        "the method does not run again"
    );
    let finished = finished_of(&oplog, &invocation).expect("the result is recorded");
    let errors = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(params) => Some((entry.oplog_index, params)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !errors.is_empty()
            && errors.iter().all(|(index, params)| *index > finished
                && params.invocation_id.is_none()
                && params.error.contains("trap_after_release")),
        "the trap is an error of the agent after the result, attributed to no invocation: \
         {errors:?}"
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_))),
        "the trap cancels no invocation"
    );

    let assert_background_failed = |result: AgentResult, when: &str| -> anyhow::Result<()> {
        let failure = result.background_failure().map(str::to_string);
        assert!(
            failure
                .as_deref()
                .is_some_and(|failure| failure.contains("background work trapped after the result")),
            "the same key reports the background failure {when}: {failure:?}"
        );
        assert_eq!(
            result.into_typed::<String>()?,
            "returned",
            "the same key returns the recorded result {when}"
        );
        Ok(())
    };
    let assert_listed_background_failed =
        async |executor: &TestWorkerExecutor, when: &str| -> anyhow::Result<()> {
            let got = executor
                .get_invocation(&agents.worker_id.agent_id, environment_id, invocation)
                .await?
                .map_err(|error| anyhow::anyhow!("{error:?}"))?
                .expect("the background-failed invocation");
            assert_eq!(
                state_of(&got),
                InvocationLifecycleState::BackgroundFailed,
                "get shows the background failure {when}"
            );
            let looked_up = executor
                .lookup_invocations(&agents.worker_id.agent_id, environment_id, &key, None)
                .await?
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert_eq!(
                looked_up.iter().map(state_of).collect::<Vec<_>>(),
                vec![InvocationLifecycleState::BackgroundFailed],
                "the key lookup shows the background failure {when}"
            );
            Ok(())
        };

    assert_background_failed(
        agents.trap_after_release(&executor, &key, &release).await?,
        "after the give-up",
    )?;
    assert_listed_background_failed(&executor, "after the give-up").await?;
    let error = agents
        .trap_after_release(&executor, &IdempotencyKey::fresh(), &release)
        .await
        .expect_err("the failed agent refuses a fresh key");
    assert!(
        format!("{error:#}").contains("background work trapped after the result"),
        "the agent stays failed with the trap of its background work: {error:#}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    assert_background_failed(
        agents.trap_after_release(&executor, &key, &release).await?,
        "after a reconstruction",
    )?;
    assert_listed_background_failed(&executor, "after a reconstruction").await?;
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        method_starts(&oplog, "trap_after_release"),
        vec![invocation],
        "the method does not run again"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(params)
                    if params.invocation_id == invocation
            ))
            .count(),
        1,
        "the reconstruction records no other result"
    );

    drop(executor);
    Ok(())
}

/// An interrupt while the background work drains is not the outcome of the invocation: the
/// caller keeps the recorded success, before and after a reconstruction, and the background
/// work completes once after the agent resumes. The interrupt fails the invocation queued behind
/// the drain. The background work only waits for its release when the interrupt arrives, and
/// nothing follows the result in the oplog: the agent runs until the invocation settles, so the
/// interrupt is not ignored.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_interrupt_during_the_drain_keeps_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, never_suspending()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "interrupt-drain").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();

    assert_eq!(
        agents
            .add_after_release(&executor, &key, &release, None, 7)
            .await?,
        "returned"
    );
    agents
        .assert_nothing_committed_after_result(&executor, "add_after_release")
        .await?;
    let queued = within(
        RESULT_WAIT,
        "the invocation queued behind the drain",
        agents.completions(&executor),
    );
    let (queued, interrupted) = tokio::join!(queued, async {
        agents.await_queued(&executor).await?;
        executor.interrupt(&agents.worker_id).await
    });
    interrupted?;
    assert_failed_by_interrupt(queued);
    executor
        .wait_for_status(&agents.worker_id, AgentStatus::Interrupted, SETTLE_TIMEOUT)
        .await?;
    agents
        .assert_result_kept(&executor, "add_after_release")
        .await?;
    assert_eq!(
        agents
            .add_after_release(&executor, &key, &release, None, 7)
            .await?,
        "returned",
        "the same key returns the recorded success after the interrupt"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        agents
            .add_after_release(&executor, &key, &release, None, 7)
            .await?,
        "returned",
        "the same key returns the recorded success after a reconstruction"
    );
    executor.resume(&agents.worker_id, false).await?;
    agents.complete(&executor, &release).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the background work completes once after the agent resumes"
    );
    assert_eq!(agents.total(&executor).await?, 7);
    agents
        .assert_executed_once(&executor, "add_after_release")
        .await?;

    drop(executor);
    Ok(())
}

/// The URL of a [`FlakyHttpServer`] and what it saw.
pub struct FlakyHttpServer {
    pub url: String,
    pub connections: Arc<AtomicUsize>,
    pub answered: Arc<AtomicUsize>,
}

/// Starts an HTTP server that drops each of the first `failures` connections without a response,
/// which is a transient failure of the request, and answers every later request with `200 OK`.
pub async fn start_flaky_http_server(failures: usize) -> FlakyHttpServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let answered = Arc::new(AtomicUsize::new(0));
    let accepted = connections.clone();
    let served = answered.clone();
    tokio::spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                if accepted.fetch_add(1, Ordering::SeqCst) < failures {
                    drop(stream);
                    continue;
                }
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let response =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                if stream.write_all(response).await.is_ok() {
                    served.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        .in_current_span(),
    );
    FlakyHttpServer {
        url: format!("http://127.0.0.1:{port}/"),
        connections,
        answered,
    }
}

/// A fixed retry delay of `delay`, above the in-function retry limit, so that every transient
/// failure falls back to a trap and a reconstruction.
pub fn trap_retry_overrides(delay: Duration) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.retry = RetryConfig {
                max_attempts: 5,
                min_delay: delay,
                max_delay: delay,
                multiplier: 1.0,
                max_jitter_factor: None,
            };
            config.max_in_function_retry_delay = Duration::from_millis(1);
        })),
        ..Default::default()
    }
}

/// A transient failure of the background work after the result is retried, and the result stays
/// recorded. The background work's HTTP request fails twice. Its retry delay is above the
/// in-function retry limit, so each failure waits out the backoff in the call, on a runtime timer
/// of the background work, and sends again under the same Start. Each retry records an
/// in-function retry `Error` after the result; the agent does not trap and the method does not run
/// again.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_transient_failure_in_the_drain_is_retried_and_keeps_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        trap_retry_overrides(Duration::from_millis(100)),
    )
    .await?;
    let server = start_flaky_http_server(2).await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "transient-drain").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();
    let add_after_http = || agents.add_after_http(&executor, &key, &release, &server.url);

    assert_eq!(add_after_http().await?, "returned");
    agents.complete(&executor, &release).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the background work completes once after the retries"
    );
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        3,
        "the request is sent once per attempt"
    );
    assert_eq!(
        server.answered.load(Ordering::SeqCst),
        1,
        "the server answers the request once"
    );
    assert_eq!(agents.total(&executor).await?, 3);
    assert_eq!(
        add_after_http().await?,
        "returned",
        "the same key returns the recorded result"
    );
    agents
        .assert_executed_once(&executor, "add_after_http")
        .await?;

    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let started = method_starts(&oplog, "add_after_http");
    let finished = finished_of(&oplog, &started[0]).expect("the result is recorded");
    let state = executor
        .get_invocation(
            &agents.worker_id.agent_id,
            agents.component.environment_id,
            started[0],
        )
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the invocation")
        .state;
    assert_eq!(
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::try_from(
            state
        )?,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Completed,
        "retries that recover leave the invocation completed, with no background failure"
    );
    let errors = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(params) => Some((entry.oplog_index, params)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let requests = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) => params.function_name == "http::client::send",
            _ => false,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requests.len(),
        1,
        "the retries send again under the send's own Start: {requests:?}"
    );
    assert_eq!(
        errors.len(),
        2,
        "each transient failure is one retry of the send: {errors:?}"
    );
    assert!(
        errors.iter().all(|(index, params)| *index > finished
            && params.error.contains("in-function retry")
            && params.retry_at.is_some()
            && params.retrying_start_index == Some(requests[0].oplog_index)),
        "the failures are in-function retries of the send after the result: {errors:?}"
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_))),
        "the failures cancel no invocation"
    );
    assert_eq!(
        open_starts(&oplog, "http::"),
        Vec::<OplogIndex>::new(),
        "every HTTP call of the request is completed"
    );

    drop(executor);
    Ok(())
}

/// An interrupt while the drain waits for its delayed retry gives what an interrupt of the
/// running drain gives: it fails the invocation queued behind the drain and keeps the recorded
/// result. The background work's HTTP request fails once, and the retry waits 10 seconds.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_interrupt_while_the_drain_waits_to_retry_fails_the_queued_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        trap_retry_overrides(Duration::from_secs(10)),
    )
    .await?;
    let server = start_flaky_http_server(1).await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "interrupt-retry").await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let key = IdempotencyKey::fresh();

    assert_eq!(
        agents
            .add_after_http(&executor, &key, &release, &server.url)
            .await?,
        "returned"
    );
    let queued = within(
        RESULT_WAIT,
        "the invocation queued behind the drain",
        agents.completions(&executor),
    );
    let (queued, interrupted) = tokio::join!(queued, async {
        agents.await_queued(&executor).await?;
        agents.complete(&executor, &release).await?;
        executor
            .wait_for_status(
                &agents.worker_id,
                AgentStatus::Retrying,
                Duration::from_secs(5),
            )
            .await?;
        // The failure is committed before the Store stops; this aims the interrupt at the
        // delayed retry that follows. An earlier interrupt reaches the stopping Store instead.
        tokio::time::sleep(Duration::from_millis(500)).await;
        executor.interrupt(&agents.worker_id).await
    });
    interrupted?;
    assert_failed_by_interrupt(queued);
    executor
        .wait_for_status(&agents.worker_id, AgentStatus::Interrupted, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        1,
        "the interrupt comes before the retry"
    );
    agents
        .assert_result_kept(&executor, "add_after_http")
        .await?;

    drop(executor);
    Ok(())
}

/// Suspension during the drain, while the background work waits only for a timer: the agent
/// suspends, the wake that the suspension persisted reconstructs it without any other call, the
/// replay consumes the recorded result at the export's return, and the background work completes
/// once after its timer.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_timer_in_the_drain_resumes_the_suspended_agent_by_itself(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.suspend.suspend_after = Duration::from_secs(1);
            config.suspend.wait_suspend_grace = Duration::from_millis(200);
            config.suspend.wait_suspend_check_interval = Duration::from_millis(200);
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "timer-drain").await?;

    assert_eq!(
        agents
            .add_after_timer(&executor, Duration::from_secs(10), 4)
            .await?,
        "returned"
    );
    executor
        .wait_for_status(
            &agents.worker_id,
            AgentStatus::Suspended,
            Duration::from_secs(8),
        )
        .await?;
    let oplog = agents.await_settled(&executor, "add_after_timer").await?;
    let started = method_starts(&oplog, "add_after_timer");
    let finished = finished_of(&oplog, &started[0]).expect("the result is recorded");
    let settled = settled_of(&oplog, &started[0]);
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_))
                && entry.oplog_index > finished
                && entry.oplog_index < settled[0]),
        "the agent suspends during the drain"
    );

    assert_eq!(agents.completions(&executor).await?, 1);
    assert_eq!(agents.total(&executor).await?, 4);
    agents
        .assert_executed_once(&executor, "add_after_timer")
        .await?;

    drop(executor);
    Ok(())
}

/// The maximum invocation duration bounds an invocation until its result, and the tail-work
/// settlement timeout bounds the cleanup of an invocation that does not record its result at the
/// export's return. Neither bounds the background work after the result: the background work
/// waits for a timer longer than both limits, and completes without a failure.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_invocation_and_tail_work_limits_do_not_bound_the_drain(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // The worker stays resident while its timer waits, so the timer runs under the limit.
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_invocation_duration = Some(Duration::from_secs(2));
            config.limits.tail_work_settle_timeout = Duration::from_secs(1);
            config.suspend.wait_suspend_grace = Duration::from_secs(600);
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "deadline-drain").await?;

    assert_eq!(
        agents
            .add_after_timer(&executor, Duration::from_secs(4), 6)
            .await?,
        "returned"
    );
    let oplog = agents.await_settled(&executor, "add_after_timer").await?;
    let started = method_starts(&oplog, "add_after_timer");
    let finished = finished_of(&oplog, &started[0]).expect("the result is recorded");
    let settled = settled_of(&oplog, &started[0]);
    let stops = oplog
        .iter()
        .filter(|entry| {
            entry.oplog_index > finished
                && entry.oplog_index < settled[0]
                && matches!(
                    entry.entry,
                    PublicOplogEntry::Error(_)
                        | PublicOplogEntry::Interrupted(_)
                        | PublicOplogEntry::Suspend(_)
                )
        })
        .collect::<Vec<_>>();
    assert!(
        stops.is_empty(),
        "the drain runs to its end without a timeout: {stops:?}"
    );
    agents
        .assert_result_kept(&executor, "add_after_timer")
        .await?;
    assert_ne!(
        executor
            .get_worker_metadata(&agents.worker_id)
            .await?
            .status,
        AgentStatus::Failed,
        "the agent does not fail after its drain"
    );

    assert_eq!(agents.completions(&executor).await?, 1);
    assert_eq!(agents.total(&executor).await?, 6);
    agents
        .assert_executed_once(&executor, "add_after_timer")
        .await?;

    drop(executor);
    Ok(())
}

/// A method whose export can no longer make progress before it returns fails with the async
/// deadlock of its event loop instead of hanging.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_method_that_deadlocks_before_its_return_fails(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "deadlock").await?;

    let result = within(
        Duration::from_secs(120),
        "the deadlocked method to fail or return",
        executor.invoke_and_await_agent(
            &agents.component,
            &agents.worker,
            "deadlock_before_return",
            data_value!(),
        ),
    )
    .await?;
    let error = result.expect_err("the deadlocked method fails");
    assert!(
        format!("{error:#}").contains("deadlock detected"),
        "the method fails with the async deadlock: {error:#}"
    );

    drop(executor);
    Ok(())
}

/// A method whose background work waits only on in-guest state settles when the agent is idle,
/// instead of failing with the async deadlock of its drain, and the next invocation of the
/// serial agent starts. A later invocation wakes the waiter, which then calls the host. The waker
/// settles at its own end, while the waiter's timer still runs: the waiter is the work of the
/// invocation that spawned it. The serial gate waits for the waiter before the next invocation
/// starts. A restart replays all of it.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn background_work_waiting_on_guest_state_settles_at_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "guest-waiter").await?;
    let invoke = async |executor: &TestWorkerExecutor, method: &str| {
        within(
            RESULT_WAIT,
            format!("the result of {method}"),
            executor.invoke_and_await_agent(
                &agents.component,
                &agents.worker,
                method,
                data_value!(),
            ),
        )
        .await?
    };

    assert_eq!(
        invoke(&executor, "leave_waiter")
            .await?
            .into_typed::<String>()?,
        "returned"
    );
    let oplog = agents.await_settled(&executor, "leave_waiter").await?;
    let left = method_starts(&oplog, "leave_waiter")[0];
    assert_eq!(
        agents.completions(&executor).await?,
        0,
        "the next invocation starts while the waiter waits"
    );

    assert_eq!(
        invoke(&executor, "wake_waiters")
            .await?
            .into_typed::<u64>()?,
        1
    );
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the woken waiter ran to its end before the next invocation started"
    );
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let started_of = |invocation_id| {
        oplog
            .iter()
            .find(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(params) if matches!(
                        &params.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.invocation_id == invocation_id
                    )
                )
            })
            .map(|entry| entry.oplog_index)
            .expect("the invocation is started")
    };
    let woke = method_starts(&oplog, "wake_waiters")[0];
    let woke_started = started_of(woke);
    let counted_started = started_of(*method_starts(&oplog, "completions").last().unwrap());
    assert!(
        settled_of(&oplog, &left)[0] < woke_started,
        "leave_waiter settles before the next invocation starts"
    );
    assert!(
        open_starts(&oplog, "monotonic-clock").is_empty(),
        "the timer of the woken waiter has its terminal"
    );
    let woke_settled = settled_of(&oplog, &woke)[0];
    let timer_starts = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) => params.function_name.contains("monotonic-clock"),
            _ => false,
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let timer_ends = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => timer_starts.contains(&end.start_index),
            _ => false,
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert!(
        !timer_starts.is_empty()
            && timer_starts
                .iter()
                .chain(&timer_ends)
                .all(|index| *index > woke_started && *index < counted_started),
        "the woken waiter's calls lie after the start of wake_waiters and before the next \
         invocation starts at {counted_started}: {timer_starts:?}, {timer_ends:?}"
    );
    assert!(
        timer_ends.iter().all(|end| woke_settled < *end),
        "wake_waiters settles at its own end, before the waiter's timer ends: settled at \
         {woke_settled}, timer ends at {timer_ends:?}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        agents.completions(&executor).await?,
        1,
        "the restarted agent replays the waiter and its timer"
    );
    assert_each_settled_once(&executor, &agents.worker_id).await?;

    drop(executor);
    Ok(())
}

/// Every cancelled `get_promise_result` `Start`, which is the wait that `drop_unfinished_wait`
/// dropped, with the indexes of all of its `Cancelled` entries.
fn cancelled_promise_waits(
    oplog: &[PublicOplogEntryWithIndex],
) -> Vec<(OplogIndex, Vec<OplogIndex>)> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name.contains("get_promise_result")
            )
        })
        .map(|start| {
            let cancelled = oplog
                .iter()
                .filter(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::Cancelled(params) if params.start_index == start.oplog_index
                    )
                })
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            (start.oplog_index, cancelled)
        })
        .filter(|(_, cancelled)| !cancelled.is_empty())
        .collect()
}

/// Runs `drop_unfinished_wait` and restarts the executor for real after its result. The method
/// drops an unfinished durable call and returns with no further host call, so its `Cancelled`
/// lies before its result. Replay must record that `Cancelled` before it reads the result: the
/// agent then replays, the next invocation runs, and the call keeps exactly one `Cancelled`.
/// With `with_background_work`, background work of the method waits for a promise that the test
/// completes only after the restart.
async fn a_dropped_call_replays_before_the_result(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    agent_sdk_rust: &PrecompiledComponent,
    case: &str,
    with_background_work: bool,
) -> anyhow::Result<()> {
    let executor = start(deps, context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, context, case).await?;
    let release = agents.create_release(&executor, &agents.worker).await?;
    let background = if with_background_work {
        Some(agents.create_release(&executor, &agents.worker).await?)
    } else {
        None
    };

    let result = within(
        RESULT_WAIT,
        "the result of drop_unfinished_wait",
        executor.invoke_and_await_agent(
            &agents.component,
            &agents.worker,
            "drop_unfinished_wait",
            data_value!(release.clone(), background.clone()),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(result, "timed out");

    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    let started = method_starts(&oplog, "drop_unfinished_wait");
    assert_eq!(started.len(), 1, "drop_unfinished_wait is started once");
    let finished = finished_of(&oplog, &started[0]).expect("the result is recorded");
    let dropped = cancelled_promise_waits(&oplog);
    assert_eq!(
        dropped.len(),
        1,
        "one dropped wait is cancelled: {dropped:?}"
    );
    let (dropped_start, cancelled) = dropped[0].clone();
    assert_eq!(cancelled.len(), 1, "the dropped wait is cancelled once");
    assert!(
        cancelled[0] < finished,
        "the dropped wait is cancelled at {} before the result at {finished}",
        cancelled[0]
    );
    if !with_background_work {
        assert_each_settled_once(&executor, &agents.worker_id).await?;
    }

    let executor = executor.restart(Teardown::Drop).await?;
    if let Some(background) = &background {
        agents.complete(&executor, background).await?;
    }
    let completions = within(
        RESULT_WAIT,
        "the replay of drop_unfinished_wait",
        agents.completions(&executor),
    )
    .await??;
    assert_eq!(completions, u64::from(with_background_work));

    assert_each_settled_once(&executor, &agents.worker_id).await?;
    let oplog = executor
        .get_oplog(&agents.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        cancelled_promise_waits(&oplog),
        vec![(dropped_start, cancelled)],
        "replay records no other cancellation of the dropped wait"
    );
    assert_eq!(
        method_starts(&oplog, "drop_unfinished_wait"),
        started,
        "replay does not run drop_unfinished_wait again"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_dropped_before_the_return_replays_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    a_dropped_call_replays_before_the_result(deps, &context, agent_sdk_rust, "dropped-call", false)
        .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_call_dropped_before_the_return_replays_while_background_work_waits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    a_dropped_call_replays_before_the_result(
        deps,
        &context,
        agent_sdk_rust,
        "dropped-call-background",
        true,
    )
    .await
}

/// Invocations queued behind each other store the `AgentInvocationSettled` of each one in the
/// commit that stores the `AgentInvocationStarted` of the next one, and the agent that becomes
/// idle stores its last `AgentInvocationSettled` on its own. The first invocation waits for a
/// promise until the others are queued, without suspending: a resumed first invocation would
/// settle at the replay tail, which commits its `AgentInvocationSettled` on its own.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn queued_invocations_store_each_settlement_with_the_next_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const QUEUED: usize = 8;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, never_suspending()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "queued-settlement").await?;
    let release = agents.create_release(&executor, &agents.tally).await?;
    executor
        .invoke_agent(
            &agents.component,
            &agents.tally,
            "add_when_released",
            data_value!(Some(release.clone()), 1u64),
        )
        .await?;
    for _ in 0..QUEUED {
        executor
            .invoke_agent(
                &agents.component,
                &agents.tally,
                "add_when_released",
                data_value!(None::<PromiseId>, 1u64),
            )
            .await?;
    }
    let deadline = tokio::time::Instant::now() + RESULT_WAIT;
    poll_until(
        RESULT_WAIT,
        Duration::from_millis(20),
        "the invocations to be queued",
        || async {
            let pending = executor
                .get_worker_metadata(&agents.tally_id)
                .await?
                .pending_invocation_count;
            Ok(if pending < QUEUED as u64 {
                Err(format!("{pending} invocations are queued"))
            } else {
                Ok(())
            })
        },
    )
    .await?;
    let writes_before = executor
        .oplog_commit_writes(&agents.tally_id.agent_id)
        .len();
    agents.complete(&executor, &release).await?;
    poll_until(
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        Duration::from_millis(20),
        "the queued invocations to finish",
        || async {
            let metadata = executor.get_worker_metadata(&agents.tally_id).await?;
            Ok(
                if metadata.status == AgentStatus::Idle && metadata.pending_invocation_count == 0 {
                    Ok(())
                } else {
                    Err(format!("{metadata:?}"))
                },
            )
        },
    )
    .await?;
    let writes = executor.oplog_commit_writes(&agents.tally_id.agent_id)[writes_before..].to_vec();
    let oplog = executor
        .get_oplog(&agents.tally_id, OplogIndex::INITIAL)
        .await?;
    let invocations = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == "add_when_released" =>
                {
                    Some((call.invocation_id, entry.oplog_index))
                }
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(invocations.len(), QUEUED + 1);
    let settled = invocations
        .iter()
        .map(|(invocation, _)| {
            let settled = settled_of(&oplog, invocation);
            assert_eq!(settled.len(), 1, "every invocation settles once");
            settled[0]
        })
        .collect::<Vec<_>>();
    let write_of = |index: OplogIndex| writes.iter().position(|write| write.contains(&index));
    tracing::info!(
        writes = writes.len(),
        invocations = QUEUED + 1,
        ?writes,
        ?invocations,
        ?settled,
        "commits that stored entries while the queued invocations ran"
    );
    for (previous, (_, started)) in settled.iter().zip(invocations.iter().skip(1)) {
        assert_eq!(
            write_of(*started),
            write_of(*previous),
            "the Started at {started} is stored with the Settled at {previous}"
        );
        assert!(
            write_of(*started).is_some(),
            "the Started at {started} is stored"
        );
    }
    assert!(
        write_of(*settled.last().unwrap()).is_some(),
        "the last Settled is stored when the agent becomes idle"
    );
    Ok(())
}

/// The executor is lost after an invocation's drain appended its `AgentInvocationSettled`, which
/// waits for the commit of the next queued invocation's `AgentInvocationStarted`, and before that
/// start is stored. No commit before the restart stored that `AgentInvocationSettled`. After the
/// restart each invocation runs once and settles once, and the queued invocation runs after the
/// first. The agent does not suspend while the first invocation waits, so its settlement is the
/// live one that waits for the next start.
#[test]
#[timeout("240s")]
#[tracing::instrument]
async fn a_restart_before_the_next_start_settles_each_invocation_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = never_suspending();
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agents = Agents::new(&executor, component, &context, "restart-before-start").await?;
    let release = agents.create_release(&executor, &agents.tally).await?;
    executor
        .invoke_agent(
            &agents.component,
            &agents.tally,
            "add_when_released",
            data_value!(Some(release.clone()), 1u64),
        )
        .await?;
    executor
        .invoke_agent(
            &agents.component,
            &agents.tally,
            "add_when_released",
            data_value!(None::<PromiseId>, 2u64),
        )
        .await?;
    poll_until(
        RESULT_WAIT,
        Duration::from_millis(20),
        "the first invocation to start with the second queued",
        || async {
            let metadata = executor.get_worker_metadata(&agents.tally_id).await?;
            Ok(
                if metadata.status == AgentStatus::Running && metadata.pending_invocation_count == 1
                {
                    Ok(())
                } else {
                    Err(format!("{metadata:?}"))
                },
            )
        },
    )
    .await?;
    let mut started = executor
        .gate_next_invocation_started_append(&agents.tally_id.agent_id)
        .await;
    agents.complete(&executor, &release).await?;
    within(RESULT_WAIT, "the started gate", started.entered()).await?;
    let writes_before_restart = executor.oplog_commit_writes(&agents.tally_id.agent_id);
    started.abort();
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(agents.total(&executor).await?, 3);
    let oplog = executor
        .get_oplog(&agents.tally_id, OplogIndex::INITIAL)
        .await?;
    let started = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == "add_when_released" =>
                {
                    Some((call.invocation_id, entry.oplog_index))
                }
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started.len(), 2, "each invocation starts once");
    for (invocation, _) in &started {
        assert!(
            finished_of(&oplog, invocation).is_some(),
            "the result of {invocation} is recorded"
        );
        assert_eq!(
            settled_of(&oplog, invocation).len(),
            1,
            "{invocation} settles once"
        );
    }
    let first_settled = settled_of(&oplog, &started[0].0)[0];
    assert!(
        writes_before_restart
            .iter()
            .all(|write| !write.contains(&first_settled)),
        "the Settled at {first_settled} waited for the next start: {writes_before_restart:?}"
    );
    assert!(
        started[0].1 < first_settled && first_settled < started[1].1,
        "the first invocation starts at {}, settles at {first_settled}, and the second starts at {}",
        started[0].1,
        started[1].1
    );
    Ok(())
}
