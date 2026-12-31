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
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_test_framework::dsl::AgentResult;
use golem_worker_executor_test_utils::TestWorkerExecutor;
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

/// An executor that stores every payload outside the oplog. The invocation loop then downloads
/// the request of the invocation it takes to hydrate it, and
/// `gate_next_oplog_payload_read_of_agent` can hold it there, before `AgentInvocationStarted`.
async fn start_with_external_payloads(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<TestWorkerExecutor> {
    golem_worker_executor_test_utils::start_with_overrides(
        deps,
        context,
        golem_worker_executor_test_utils::TestExecutorOverrides {
            configure: Some(Arc::new(|config| config.oplog.max_payload_size = 1)),
            ..Default::default()
        },
    )
    .await
}

/// A durable counter that ran one increment and is idle again: its component, its ID, and the
/// number of `AgentInvocationStarted` entries.
async fn idle_counter(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_counters: &PrecompiledComponent,
    name: &ParsedAgentKey,
) -> anyhow::Result<(ComponentDto, OwnedAgentId, usize)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let id = crate::agent::keyed_agent_id(component.environment_id, name);
    executor
        .invoke_and_await_agent(&component, name, "increment", data_value!())
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    Ok((component, id, invocation_starts(&oplog)))
}

fn spawn_increment(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &ParsedAgentKey,
    key: &IdempotencyKey,
) -> tokio::task::JoinHandle<anyhow::Result<AgentResult>> {
    let executor = executor.clone();
    let component = component.clone();
    let name = name.clone();
    let key = key.clone();
    tokio::spawn(async move {
        executor
            .invoke_and_await_agent_with_key(&component, &name, &key, "increment", data_value!())
            .await
    })
}

/// Waits until the interrupt has queued its terminal stop or has returned. The stop of an agent
/// whose loop is held cannot finish, so the interrupt may still be running.
async fn interrupt_queued(
    executor: &TestWorkerExecutor,
    id: &OwnedAgentId,
) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let worker = executor
        .active_agent(id)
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
            _ = terminal.wait_for(|pending| *pending) => {}
            _ = &mut interrupt => {}
        }
    })
    .await
    .context("the interrupt neither queued nor returned")?;
    Ok(interrupt)
}

/// Releases the permit that keeps the agents of the account from starting and takes it again for
/// the same holder. The scheduler grants permits in FIFO order, so a start attempt that still
/// waited for the released permit gets it first, and the re-acquisition waits until that attempt
/// returns it. The re-acquisition alone does not show that no attempt was left; the caller's
/// checks of the oplog show that no such attempt started the invocation.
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
    let executor = start_with_external_payloads(deps, &context).await?;
    let name = agent_key!("Counter", "interrupt-during-hydration");
    let (component, id, started_before) =
        idle_counter(&executor, &context, agent_counters, &name).await?;

    let (entered, release) = executor.gate_next_oplog_payload_read_of_agent(&id.agent_id);
    let taken = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;
    let queued = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if executor
                .get_worker_metadata(&id)
                .await?
                .pending_invocation_count
                == 2
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the second invocation was not queued")??;

    let mut interrupt = interrupt_queued(&executor, &id).await?;
    drop(release);
    if !interrupt.is_finished() {
        tokio::time::timeout(Duration::from_secs(10), &mut interrupt)
            .await
            .context("the interrupt did not complete")???;
    }
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    assert_interrupted(taken, "the taken invocation").await?;
    assert_interrupted(queued, "the queued invocation").await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    assert_eq!(metadata.pending_invocation_count, 2);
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

/// The router cancels the invocation and interrupts the agent at the same time when its HTTP
/// client leaves. Here the cancellation completes first, while the invocation loop hydrates the
/// invocation it took: it removes the pending entry before the loop rechecks it under the
/// instance lock, so the cancelled invocation must never start.
#[test]
#[timeout("60s")]
async fn cancel_then_interrupt_during_hydration_keeps_the_taken_invocation_from_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_external_payloads(deps, &context).await?;
    let name = agent_key!("Counter", "cancel-then-interrupt-during-hydration");
    let (component, id, started_before) =
        idle_counter(&executor, &context, agent_counters, &name).await?;

    let (entered, release) = executor.gate_next_oplog_payload_read_of_agent(&id.agent_id);
    let key = IdempotencyKey::fresh();
    let invocation = spawn_increment(&executor, &component, &name, &key);
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;

    let invocation_id = executor
        .external_invocation_key(&id.agent_id, &key, "increment")
        .await?;
    executor.cancel_invocation(&id, &invocation_id).await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(
        metadata.pending_invocation_count, 0,
        "the cancellation removes the pending entry of the taken invocation"
    );

    let mut interrupt = interrupt_queued(&executor, &id).await?;
    drop(release);
    if !interrupt.is_finished() {
        tokio::time::timeout(Duration::from_secs(10), &mut interrupt)
            .await
            .context("the interrupt did not complete")???;
    }
    invocation.abort();

    // The next invocation runs after whatever the agent still holds, so its result counts the
    // increments that ran: the cancelled one must not be among them.
    let result = executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        result, 2,
        "the cancelled invocation ran after the interrupt"
    );
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        started_before + 1,
        "only the follow-up invocation started"
    );
    Ok(())
}

/// The other order of the router's cleanup: the interrupt is accepted while the invocation loop
/// hydrates the invocation it took, and the cancellation of that invocation follows the stop.
/// The interrupt alone keeps the taken invocation pending without starting it, and the
/// cancellation then withdraws it. A cancellation that arrives while the stop is outstanding
/// waits for it (`lock_non_stopping_worker`). One that arrives after the interrupt is accepted
/// but before the instance is `Stopping` can withdraw the entry under the instance lock, before
/// or after the loop's recheck declines the start for the retiring owner. Either way the
/// invocation does not start. This test does not force those orders.
#[test]
#[timeout("60s")]
async fn interrupt_then_cancel_during_hydration_keeps_the_taken_invocation_from_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_external_payloads(deps, &context).await?;
    let name = agent_key!("Counter", "interrupt-then-cancel-during-hydration");
    let (component, id, started_before) =
        idle_counter(&executor, &context, agent_counters, &name).await?;

    let (entered, release) = executor.gate_next_oplog_payload_read_of_agent(&id.agent_id);
    let key = IdempotencyKey::fresh();
    let invocation = spawn_increment(&executor, &component, &name, &key);
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;
    let invocation_id = executor
        .external_invocation_key(&id.agent_id, &key, "increment")
        .await?;

    let interrupt = interrupt_queued(&executor, &id).await?;
    assert!(
        !interrupt.is_finished(),
        "the interrupt returned before its stop of the held invocation loop"
    );
    drop(release);
    tokio::time::timeout(Duration::from_secs(10), interrupt)
        .await
        .context("the interrupt did not complete")???;
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    assert_interrupted(invocation, "the taken invocation").await?;
    assert_eq!(
        executor
            .get_worker_metadata(&id)
            .await?
            .pending_invocation_count,
        1,
        "the interrupt keeps the taken invocation pending"
    );

    assert!(
        executor.cancel_invocation(&id, &invocation_id).await?,
        "the cancellation did not withdraw the taken invocation"
    );
    assert_eq!(
        executor
            .get_worker_metadata(&id)
            .await?
            .pending_invocation_count,
        0
    );

    let result = executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        result, 2,
        "the cancelled invocation ran after the interrupt"
    );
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
    let name = agent_key!("Counter", "interrupt-unloaded-with-pending");
    let (component, id, started_before) =
        idle_counter(&executor, &context, agent_counters, &name).await?;
    let worker = executor
        .production_active_agent(&id)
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
    let holder = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "interrupt-unloaded-permit-holder"),
    )
    .agent_id;
    let held_permit = tokio::time::timeout(
        Duration::from_secs(10),
        executor.acquire_account_concurrent_agent_permit(holder),
    )
    .await
    .context("the unloaded agent kept its permit")?;

    let waiter = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if executor
                .get_worker_metadata(&id)
                .await?
                .pending_invocation_count
                == 1
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the invocation was not queued")??;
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
    let holder = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "ephemeral-interrupt-permit-holder"),
    )
    .agent_id;
    let held_permit = tokio::time::timeout(
        Duration::from_secs(10),
        executor.acquire_account_concurrent_agent_permit(holder),
    )
    .await
    .context("the permit was not free")?;

    let name = agent_key!("EphemeralCounter", "never-started-interrupt");
    let key = IdempotencyKey::fresh();
    let id = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &name,
        &key,
        "increment",
    );
    let waiter = spawn_increment(&executor, &component, &name, &key);
    // The constructor and the method wait for the first permit; nothing has begun executing.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(metadata) = executor.get_worker_metadata(&id).await
                && metadata.pending_invocation_count == 2
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the ephemeral invocation was not queued")?;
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

/// An interrupt while the invocation loop waits for the delayed retry of an invocation it took
/// but could not hydrate. The request payload of the invocation does not download, so the loop
/// records an infrastructure failure and sleeps before the retry. The agent is `Retrying` with the
/// invocation pending and no running invocation. The interrupt must make the agent `Interrupted` and tell the waiter,
/// as for an interrupt of a running agent. Once the payload downloads again, the invocation must
/// run once after a resume.
#[test]
#[timeout("2m")]
async fn interrupt_during_the_retry_delay_of_an_unhydrated_invocation_tells_its_waiter(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = golem_worker_executor_test_utils::TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.max_payload_size = 1;
            config.retry = golem_common::model::retry_policy::RetryConfig {
                max_attempts: 100,
                min_delay: Duration::from_secs(60),
                max_delay: Duration::from_secs(60),
                multiplier: 1.0,
                max_jitter_factor: None,
            };
        })),
        ..Default::default()
    };
    let executor =
        golem_worker_executor_test_utils::start_with_overrides(deps, &context, overrides).await?;
    let name = agent_key!("Counter", "interrupt-during-retry-delay");
    let (component, id, started_before) =
        idle_counter(&executor, &context, agent_counters, &name).await?;

    executor.set_oplog_download_outage(&id.agent_id, true);
    let taken = spawn_increment(&executor, &component, &name, &IdempotencyKey::fresh());
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.oplog_download_outage_hits(&id.agent_id).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the loop did not try to hydrate the invocation")?;
    // The loop records the failure and then sleeps for the whole retry delay of a minute, so the
    // interrupt reaches it in the delay.
    tokio::time::sleep(Duration::from_millis(500)).await;

    tokio::time::timeout(Duration::from_secs(10), executor.interrupt(&id))
        .await
        .context("the interrupt did not complete")??;
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    assert_interrupted(taken, "the invocation that did not hydrate").await?;
    assert_eq!(
        executor
            .get_worker_metadata(&id)
            .await?
            .pending_invocation_count,
        1
    );
    assert_eq!(
        invocation_starts(&executor.get_oplog(&id, OplogIndex::INITIAL).await?),
        started_before,
        "an invocation started before the resume"
    );

    executor.set_oplog_download_outage(&id.agent_id, false);
    executor.resume(&id, false).await?;
    let result = executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(result, 3, "the held increment runs once, after the resume");
    Ok(())
}
