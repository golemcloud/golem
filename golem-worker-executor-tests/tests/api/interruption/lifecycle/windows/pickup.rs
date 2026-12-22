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
use golem_common::model::agent::ParsedAgentId;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_common::schema::TypedSchemaValue;
use golem_test_framework::dsl::AgentResult;
use golem_worker_executor_test_utils::start_with_concurrent_agent_limit_and_overrides;
use pretty_assertions::assert_eq;
use test_r::test;

const USER_INTERRUPT: &str = "Interrupted via the Golem API";

fn invocation_starts(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count()
}

/// A durable counter that ran one increment and is idle again: its ID, the number of
/// `AgentInvocationStarted` entries, and the oplog index of the next invocation's
/// `PendingAgentInvocation`, which the invocation loop reads to hydrate the invocation it takes.
async fn idle_counter(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &ParsedAgentId,
) -> anyhow::Result<(AgentId, usize, OplogIndex)> {
    let id = AgentId::from_agent_id(component.id, name).map_err(anyhow::Error::msg)?;
    executor
        .invoke_and_await_agent(component, name, "increment", data_value!())
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let pending_index = OplogIndex::from_u64(oplog.len() as u64 + 1);
    Ok((id, invocation_starts(&oplog), pending_index))
}

fn spawn_invocation(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &ParsedAgentId,
    key: &IdempotencyKey,
    method: &'static str,
    params: TypedSchemaValue,
) -> tokio::task::JoinHandle<anyhow::Result<AgentResult>> {
    let executor = executor.clone();
    let component = component.clone();
    let name = name.clone();
    let key = key.clone();
    tokio::spawn(async move {
        executor
            .invoke_and_await_agent_with_key(&component, &name, &key, method, params)
            .await
    })
}

fn spawn_increment(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &ParsedAgentId,
    key: &IdempotencyKey,
) -> tokio::task::JoinHandle<anyhow::Result<AgentResult>> {
    spawn_invocation(executor, component, name, key, "increment", data_value!())
}

/// Starts an interrupt and waits until it has queued its terminal stop. The stop of an agent
/// whose loop is held cannot finish, so an interrupt that returns first fails the test with its
/// result. The caller joins the returned task and checks its result after it releases the loop.
async fn interrupt_queued(
    executor: &TestWorkerExecutor,
    environment_id: EnvironmentId,
    id: &AgentId,
) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let worker = executor
        .active_agent(&OwnedAgentId::new(environment_id, id))
        .await
        .expect("the agent is resident")
        .primary();
    let mut terminal = worker.terminal_interrupt();
    let mut interrupt = tokio::spawn({
        let executor = executor.clone();
        let id = id.clone();
        async move { executor.interrupt(&id).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            queued = terminal.wait_for(|pending| *pending) => {
                queued.context("the terminal interrupt signal closed")?;
                anyhow::Ok(())
            }
            returned = &mut interrupt => Err(anyhow::anyhow!(
                "the interrupt returned before it queued its terminal stop: {returned:?}"
            )),
        }
    })
    .await
    .context("the interrupt did not queue its terminal stop")??;
    Ok(interrupt)
}

async fn assert_interrupted(
    waiter: tokio::task::JoinHandle<anyhow::Result<AgentResult>>,
    what: &str,
) -> anyhow::Result<()> {
    let error = tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .with_context(|| format!("the waiter of {what} was not told"))??
        .err()
        .with_context(|| format!("{what} completed"))?;
    assert!(
        format!("{error:#}").contains(USER_INTERRUPT),
        "{what} ended with {error:#}"
    );
    Ok(())
}

/// A cancellation of an invocation that is not pending any more, because the invocation loop
/// took it or it already ran, is refused with this error. A transport or executor failure is not.
fn assert_not_withdrawn(cancelled: anyhow::Result<bool>, what: &str) {
    match cancelled {
        Err(error) => assert!(
            format!("{error:#}").contains("Invocation not found"),
            "the cancellation of {what} failed with {error:#}"
        ),
        Ok(withdrawn) => panic!("the cancellation of {what} answered {withdrawn}"),
    }
}

/// Releases the permit that keeps the agents of the account from starting and takes it again for
/// the same holder. The scheduler grants permits in FIFO order, so a start attempt that still
/// waited for the released permit would get it first; a re-acquisition that does not wait shows
/// that no such attempt is left.
async fn release_and_reacquire_permit(
    executor: &TestWorkerExecutor,
    held_permit: golem_worker_executor::services::active_agents::ConcurrentAgentPermit,
    holder: AgentId,
) -> anyhow::Result<golem_worker_executor::services::active_agents::ConcurrentAgentPermit> {
    drop(held_permit);
    tokio::time::timeout(
        Duration::from_secs(10),
        executor.acquire_account_concurrent_agent_permit(holder),
    )
    .await
    .context("a start attempt of the interrupted agent kept the released permit")
}

async fn wait_for_pending_count(
    executor: &TestWorkerExecutor,
    id: &AgentId,
    count: u64,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(metadata) = executor.get_worker_metadata(id).await
                && metadata.pending_invocation_count == count
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("the agent never had {count} pending invocations"))
}

#[derive(Clone, Copy, Debug)]
enum CleanupOrder {
    InterruptOnly,
    CancelThenInterrupt,
    InterruptThenCancel,
}

/// The invocation loop has taken the pending invocation but has not yet appended its
/// `AgentInvocationStarted`, so the status folded from the oplog still says `Idle`. An interrupt
/// in this window must still stop the invocation: alone, or together with the cancellation that
/// the router sends at the same time on a client disconnect, in either order.
#[test]
#[timeout("90s")]
async fn interrupt_after_pickup_before_started_stops_the_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    for order in [
        CleanupOrder::InterruptOnly,
        CleanupOrder::CancelThenInterrupt,
        CleanupOrder::InterruptThenCancel,
    ] {
        let name = agent_id!("Counter", format!("interrupt-after-pickup-{order:?}"));
        let (id, _, _) = idle_counter(&executor, &component, &name).await?;

        let mut started = executor.gate_next_invocation_started_append(&id).await;
        let key = IdempotencyKey::fresh();
        let invocation = spawn_invocation(
            &executor,
            &component,
            &name,
            &key,
            "sleep_and_increment",
            data_value!(30_000u32),
        );
        tokio::time::timeout(Duration::from_secs(10), started.entered())
            .await
            .context("the invocation was not picked up")?;
        assert_eq!(
            executor.get_worker_metadata(&id).await?.status,
            AgentStatus::Idle,
            "the picked-up invocation has no Started entry yet"
        );

        // The loop took the invocation, so the cancellation waits until it starts or the loop
        // lets it go; meanwhile the pending entry shows the work to the interrupt.
        let cancel = matches!(order, CleanupOrder::CancelThenInterrupt).then(|| {
            let executor = executor.clone();
            let id = id.clone();
            let key = key.clone();
            tokio::spawn(async move { executor.cancel_invocation(&id, &key).await })
        });
        let mut interrupt =
            interrupt_queued(&executor, context.default_environment_id, &id).await?;
        if matches!(order, CleanupOrder::InterruptThenCancel) {
            assert!(
                !interrupt.is_finished(),
                "the interrupt returned before its stop of the held invocation loop"
            );
        }
        drop(started);
        tokio::time::timeout(Duration::from_secs(10), &mut interrupt)
            .await
            .context("the interrupt did not complete")???;
        // The held loop was past its last check before `Started`, so the invocation started and
        // the interrupt stopped it: a cancellation finds nothing pending to withdraw, whether it
        // waited for the start (`CancelThenInterrupt`) or is sent after the stop
        // (`InterruptThenCancel`).
        if let Some(cancel) = cancel {
            assert_not_withdrawn(
                tokio::time::timeout(Duration::from_secs(10), cancel)
                    .await
                    .context("the cancellation did not complete")??,
                "the started invocation",
            );
        }
        if matches!(order, CleanupOrder::InterruptThenCancel) {
            assert_not_withdrawn(
                executor.cancel_invocation(&id, &key).await,
                "the stopped invocation",
            );
        }

        let result = tokio::time::timeout(Duration::from_secs(10), invocation)
            .await
            .context("the invocation did not settle")??;
        assert!(
            result.is_err(),
            "{order:?}: the picked-up invocation ran to completion after the interrupt: {result:?}"
        );
        executor
            .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
            .await?;
        let finished = executor
            .get_oplog(&id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count();
        assert_eq!(
            finished, 2,
            "{order:?}: only the initialization and the first increment finish"
        );
    }
    Ok(())
}

/// An interrupt alone while the invocation loop hydrates the invocation it took stops the agent
/// before the invocation starts. The taken invocation and a second queued one stay pending, the
/// agent becomes `Interrupted` so that they do not run before a resume, and the waiters of both
/// are told about the interrupt, as for an interrupt of a running agent.
#[test]
#[timeout("60s")]
async fn interrupt_during_hydration_of_a_taken_invocation_keeps_it_from_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_id!("Counter", "interrupt-during-hydration");
    let (id, started_before, pending_index) = idle_counter(&executor, &component, &name).await?;

    let (entered, release) = executor.gate_next_oplog_read(&id, pending_index);
    let taken = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;
    let queued = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    wait_for_pending_count(&executor, &id, 2).await?;

    let mut interrupt = interrupt_queued(&executor, context.default_environment_id, &id).await?;
    drop(release);
    tokio::time::timeout(Duration::from_secs(10), &mut interrupt)
        .await
        .context("the interrupt did not complete")???;
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    assert_interrupted(taken, "the taken invocation").await?;
    assert_interrupted(queued, "the queued invocation").await?;
    assert_eq!(
        executor
            .get_worker_metadata(&id)
            .await?
            .pending_invocation_count,
        2
    );
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        started_before,
        "an invocation started before the resume"
    );

    executor.resume(&id, false).await?;
    let result = executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(result, 4, "both held increments run once, after the resume");
    Ok(())
}

/// An interrupt with `recover_immediately` while the invocation loop hydrates the invocation it
/// took restarts the agent instead of stopping it. The taken invocation stays pending through the
/// restart and then runs once, without a resume, and its waiter gets the result. A restart that
/// stops the agent like an interrupt, loses the taken invocation, or runs it twice fails the test.
/// A restart records no oplog entry, so the test does not tell a handled restart from an ignored
/// one.
#[test]
#[timeout("60s")]
async fn restart_during_hydration_of_a_taken_invocation_runs_it_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_id!("Counter", "restart-during-hydration");
    let (id, started_before, pending_index) = idle_counter(&executor, &component, &name).await?;

    let (entered, release) = executor.gate_next_oplog_read(&id, pending_index);
    let taken = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;

    let mut restart = tokio::spawn({
        let executor = executor.clone();
        let id = id.clone();
        async move { executor.interrupt_with_optional_recovery(&id, true).await }
    });
    // The agent has no running instance, so the restart answers once it is queued and does not
    // wait for the held loop. The loop handles it after the release.
    tokio::time::timeout(Duration::from_secs(10), &mut restart)
        .await
        .context("the restart did not answer while the loop held the invocation")???;
    drop(release);

    let result = tokio::time::timeout(Duration::from_secs(10), taken)
        .await
        .context("the waiter of the taken invocation was not told")???
        .into_typed::<u32>()?;
    assert_eq!(
        result, 2,
        "the taken invocation did not run once after the restart"
    );
    executor
        .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        started_before + 1,
        "the taken invocation did not start exactly once"
    );
    Ok(())
}

/// The router's cleanup on a client disconnect while the invocation loop hydrates the invocation
/// it took: the cancellation waits for the loop, the interrupt stops the loop before the
/// invocation starts, and the cancellation then withdraws the invocation, so it does not run
/// after a resume. The cancellation must still be unanswered a second after it is sent, while the
/// hydration is held, which catches a cancellation that answers at once for a taken invocation.
/// It does not show that the cancellation reached the wait; the unit test
/// `a_cancellation_waits_for_the_release_of_the_taken_invocation` covers the wait itself.
#[test]
#[timeout("60s")]
async fn cancel_and_interrupt_during_hydration_withdraw_the_taken_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_id!("Counter", "cancel-and-interrupt-during-hydration");
    let (id, started_before, pending_index) = idle_counter(&executor, &component, &name).await?;

    let (entered, release) = executor.gate_next_oplog_read(&id, pending_index);
    let key = IdempotencyKey::fresh();
    let invocation = spawn_increment(&executor, &component, &name, &key);
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;

    let mut cancel = tokio::spawn({
        let executor = executor.clone();
        let id = id.clone();
        let key = key.clone();
        async move { executor.cancel_invocation(&id, &key).await }
    });
    // The loop holds the key while hydration is held, so a cancellation that reached the executor
    // can only wait. An answer before the release means it did not wait.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut cancel)
            .await
            .is_err(),
        "the cancellation answered while the loop held the invocation"
    );
    let mut interrupt = interrupt_queued(&executor, context.default_environment_id, &id).await?;
    drop(release);
    tokio::time::timeout(Duration::from_secs(10), &mut interrupt)
        .await
        .context("the interrupt did not complete")???;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), cancel)
            .await
            .context("the cancellation did not complete")???,
        "the cancellation did not withdraw the invocation that never started"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(10), invocation)
            .await
            .context("the waiter of the taken invocation was not told")??
            .is_err(),
        "the cancelled invocation completed"
    );
    let metadata = executor.get_worker_metadata(&id).await?;
    assert_eq!(metadata.status, AgentStatus::Interrupted);
    assert_eq!(metadata.pending_invocation_count, 0);

    executor.resume(&id, false).await?;
    let result = executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(result, 2, "the cancelled invocation ran after the resume");
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        started_before + 1,
        "only the follow-up invocation started"
    );
    Ok(())
}

/// An interrupt of an unloaded idle agent whose start waits for a concurrent-agent permit stops
/// it without an invocation loop. The waiter is told, and the pending invocation must not run
/// when the permit is granted, only after a resume.
#[test]
#[timeout("60s")]
async fn interrupt_of_an_unloaded_agent_with_pending_invocations_keeps_them_from_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit_and_overrides(
        deps,
        &context,
        1,
        TestExecutorOverrides::default(),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_id!("Counter", "interrupt-unloaded-with-pending");
    let (id, started_before, _) = idle_counter(&executor, &component, &name).await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &id);
    let worker = executor
        .production_active_agent(&owned)
        .await
        .context("the agent is not resident")?
        .primary();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !worker.stop_if_idle().await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the idle agent was not unloaded")?;
    let holder = AgentId {
        component_id: component.id,
        agent_id: agent_id!("Counter", "interrupt-unloaded-permit-holder").to_string(),
    };
    let held_permit = tokio::time::timeout(
        Duration::from_secs(10),
        executor.acquire_account_concurrent_agent_permit(holder.clone()),
    )
    .await
    .context("the unloaded agent kept its permit")?;

    let waiter = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    wait_for_pending_count(&executor, &id, 1).await?;
    assert_eq!(
        executor.get_worker_metadata(&id).await?.status,
        AgentStatus::Idle
    );
    executor.interrupt(&id).await?;
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    assert_interrupted(waiter, "the pending invocation").await?;

    let held_permit = release_and_reacquire_permit(&executor, held_permit, holder).await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    assert_eq!(metadata.status, AgentStatus::Interrupted);
    assert_eq!(metadata.pending_invocation_count, 1);
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        started_before,
        "the pending invocation started before the resume"
    );
    drop(held_permit);
    executor.resume(&id, false).await?;
    let result = executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        result, 3,
        "the pending increment runs once, after the resume"
    );
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let interrupted = oplog
        .iter()
        .position(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_)))
        .context("no Interrupted entry")?;
    assert_eq!(
        invocation_starts(&oplog[..interrupted]),
        started_before,
        "the pending invocation started before the interrupt was recorded"
    );
    Ok(())
}

/// An ephemeral agent is fail-stop. An interrupt of one that never began executing, here while
/// it waits for its first concurrent-agent permit, is terminal: its waiter is told, the invocation
/// never starts, and the agent cannot be resumed.
#[test]
#[timeout("60s")]
async fn interrupt_of_a_never_started_ephemeral_agent_is_terminal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit_and_overrides(
        deps,
        &context,
        1,
        TestExecutorOverrides::default(),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let holder = AgentId {
        component_id: component.id,
        agent_id: agent_id!("Counter", "ephemeral-interrupt-permit-holder").to_string(),
    };
    let held_permit = tokio::time::timeout(
        Duration::from_secs(10),
        executor.acquire_account_concurrent_agent_permit(holder.clone()),
    )
    .await
    .context("the permit was not free")?;

    let name = agent_id!("EphemeralCounter", "never-started-interrupt");
    let key = IdempotencyKey::fresh();
    let physical_name = name
        .clone()
        .with_ephemeral_invocation_phantom(&key)
        .map_err(anyhow::Error::msg)?;
    let id = AgentId::from_agent_id(component.id, &physical_name).map_err(anyhow::Error::msg)?;
    let waiter = spawn_increment(&executor, &component, &name, &key);
    // The initialization and the method wait for the first permit; nothing has started.
    wait_for_pending_count(&executor, &id, 2).await?;
    assert_eq!(
        executor.get_worker_metadata(&id).await?.status,
        AgentStatus::Idle
    );

    executor.interrupt(&id).await?;
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    assert_interrupted(waiter, "the ephemeral invocation").await?;

    let held_permit = release_and_reacquire_permit(&executor, held_permit, holder).await?;
    drop(held_permit);
    assert!(
        executor.resume(&id, false).await.is_err(),
        "an interrupted ephemeral agent was resumed"
    );
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        0,
        "the invocation of the interrupted ephemeral agent started"
    );
    assert_eq!(
        executor.get_worker_metadata(&id).await?.status,
        AgentStatus::Interrupted
    );
    Ok(())
}
