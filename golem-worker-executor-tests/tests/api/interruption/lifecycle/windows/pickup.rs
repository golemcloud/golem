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
use golem_worker_executor_test_utils::start_with_concurrent_agent_limit_and_overrides;
use pretty_assertions::assert_eq;
use test_r::test;

/// An interrupt alone while the invocation loop hydrates the invocation it took stops the agent
/// before the invocation starts. The invocation stays pending, and the agent becomes
/// `Interrupted` so that it does not run before a resume.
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
    let name = agent_key!("Counter", "interrupt-during-hydration");
    let id = crate::agent::keyed_agent_id(component.environment_id, &name);
    executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let pending_index = OplogIndex::from_u64(oplog.len() as u64 + 1);
    let started_before = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();

    let (entered, release) = executor.gate_next_oplog_read(&id.agent_id, pending_index);
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &name, "increment", data_value!())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .context("the taken invocation was not hydrated")??;

    let worker = executor
        .active_agent(&id)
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
    drop(release);
    if !interrupt.is_finished() {
        tokio::time::timeout(Duration::from_secs(10), &mut interrupt)
            .await
            .context("the interrupt did not complete")???;
    }

    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;
    let started_after = executor
        .get_oplog(&id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();
    assert_eq!(
        started_after, started_before,
        "the taken invocation started"
    );
    assert!(
        !invocation.is_finished(),
        "the invocation must stay pending until a resume"
    );
    invocation.abort();
    Ok(())
}

/// The router cancels the invocation and then interrupts the agent when its HTTP client leaves.
/// When both arrive while the invocation loop hydrates the invocation it took, the cancellation
/// removes the pending entry before the loop rechecks it under the instance lock, so the cancelled
/// invocation must never start.
#[test]
#[timeout("60s")]
async fn cancel_then_interrupt_during_hydration_keeps_the_taken_invocation_from_running(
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
    let name = agent_key!("Counter", "cancel-then-interrupt-during-hydration");
    let id = crate::agent::keyed_agent_id(component.environment_id, &name);
    executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let pending_index = OplogIndex::from_u64(oplog.len() as u64 + 1);
    let started_before = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();

    let (entered, release) = executor.gate_next_oplog_read(&id.agent_id, pending_index);
    let key = IdempotencyKey::fresh();
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "increment",
                    data_value!(),
                )
                .await
        }
    });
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

    let worker = executor
        .active_agent(&id)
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
    let started_after = executor
        .get_oplog(&id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();
    assert_eq!(
        started_after,
        started_before + 1,
        "only the follow-up invocation started"
    );
    Ok(())
}

/// An interrupt of an unloaded idle agent whose start waits for a concurrent-agent permit stops
/// it without an invocation loop. The pending invocation must not run when the permit is
/// granted, only after a resume.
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
    let name = agent_key!("Counter", "interrupt-unloaded-with-pending");
    let id = crate::agent::keyed_agent_id(component.environment_id, &name);
    let owned = id.clone();
    executor
        .invoke_and_await_agent(&component, &name, "increment", data_value!())
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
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
    let held_permit = tokio::time::timeout(
        Duration::from_secs(10),
        executor.acquire_account_concurrent_agent_permit(
            crate::agent::keyed_agent_id(
                component.environment_id,
                &agent_key!("Counter", "interrupt-unloaded-permit-holder"),
            )
            .agent_id,
        ),
    )
    .await
    .context("the unloaded agent kept its permit")?;
    let started_before = executor
        .get_oplog(&id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();

    executor
        .invoke_agent(&component, &name, "increment", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(metadata.pending_invocation_count, 1);
    executor.interrupt(&id).await?;
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, Duration::from_secs(10))
        .await?;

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
    let started_before_interrupted = oplog[..interrupted]
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();
    assert_eq!(
        started_before_interrupted, started_before,
        "the pending invocation started before the interrupt was recorded"
    );
    Ok(())
}
