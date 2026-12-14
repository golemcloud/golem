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

//! The requesters of the management controls on the entries that record their effects:
//! `Interrupted`, `Resumed`, `CancelPendingInvocation`, `SimulatedCrash` and `Revert`, across
//! restarts and forks, for management and internal effects, and for requests with no effect.

use crate::Tracing;
use golem_common::model::agent::RevertWorkerTarget;
use golem_common::model::caller::Caller;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::{AgentStatus, IdempotencyKey, OplogIndex, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, callers, start,
};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

fn alice() -> Caller {
    callers::user("https://idp.example", "alice")
}

fn bob() -> Caller {
    callers::user("https://idp.example", "bob")
}

/// The index, name and requester of each entry that can record the effect of a control.
fn requesters(oplog: &[OplogEntry]) -> Vec<(usize, &'static str, Option<Caller>)> {
    oplog
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let (name, requester) = match entry {
                OplogEntry::Interrupted { requester, .. } => ("Interrupted", requester.as_deref()),
                OplogEntry::Resumed { requester, .. } => ("Resumed", requester.as_deref()),
                OplogEntry::CancelPendingInvocation { requester, .. } => {
                    ("CancelPendingInvocation", requester.as_deref())
                }
                OplogEntry::SimulatedCrash { requester, .. } => {
                    ("SimulatedCrash", Some(&**requester))
                }
                OplogEntry::ResumeRequested { requester, .. } => {
                    ("ResumeRequested", Some(&**requester))
                }
                OplogEntry::Revert { requester, .. } => ("Revert", Some(&**requester)),
                _ => return None,
            };
            Some((index, name, requester.cloned()))
        })
        .collect()
}

/// The name and requester of each entry of `requesters` that names a requester.
fn requested(oplog: &[OplogEntry]) -> Vec<(&'static str, Caller)> {
    requesters(oplog)
        .into_iter()
        .filter_map(|(_, name, requester)| requester.map(|requester| (name, requester)))
        .collect()
}

/// Starts `sleep_and_increment(millis)` and waits until the agent runs it.
async fn start_long_call(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: &golem_common::model::agent::ParsedAgentKey,
    worker_id: &OwnedAgentId,
    millis: u32,
) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<u32>>> {
    let call = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "sleep_and_increment",
                    data_value!(millis),
                )
                .await?
                .into_typed::<u32>()
        }
    });
    executor
        .wait_for_status(worker_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;
    Ok(call)
}

async fn count(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<u32> {
    executor
        .invoke_and_await_agent(component, agent, "count", data_value!())
        .await?
        .into_typed::<u32>()
}

/// Starts a `GolemHostApi` agent that awaits a promise that nobody completes, and waits until it
/// is suspended.
async fn suspended_agent(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    name: &str,
) -> anyhow::Result<OwnedAgentId> {
    let agent = agent_key!("GolemHostApi", name);
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let promise_id = executor
        .invoke_and_await_agent(component, &agent, "create_promise", data_value!())
        .await?
        .into_return_value()
        .expect("create_promise returns an id");
    executor
        .invoke_agent_with_key(
            component,
            &agent,
            &IdempotencyKey::fresh(),
            "await_promise",
            crate::raw_params(vec![promise_id]),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(20))
        .await?;
    Ok(worker_id)
}

/// Each control writes its requester on the entry of its effect. The entries survive a restart
/// of the executor, and recovery replays the agent across them.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn every_control_records_its_requester_on_its_effect_across_a_restart(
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
    let agent = agent_key!("Counter", "control-records");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let as_alice = executor.as_requester(alice());
    let as_bob = executor.as_requester(bob());

    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;

    // A simulated crash during a call, with a queued call that bob cancels.
    let call = start_long_call(&executor, &component, &agent, &worker_id, 3_000).await?;
    let queued_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &queued_key, "increment", data_value!())
        .await?;
    let queued = executor
        .external_invocation_key(&worker_id.agent_id, &queued_key, "increment")
        .await?;
    assert!(as_bob.cancel_invocation(&worker_id, &queued).await?);
    as_alice.simulated_crash(&worker_id).await?;
    assert_eq!(call.await??, 2);

    // An interrupt during a call, and a resume that continues it.
    let call = start_long_call(&executor, &component, &agent, &worker_id, 3_000).await?;
    as_alice.interrupt(&worker_id).await?;
    assert!(call.await?.is_err());
    as_bob.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    assert_eq!(count(&executor, &component, &agent).await?, 3);

    // A revert of the last invocation, the `count` above.
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    as_alice
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertLastInvocations(
                golem_common::model::agent::RevertLastInvocations {
                    number_of_invocations: 1,
                },
            ),
        )
        .await?;

    drop(as_alice);
    drop(as_bob);
    drop(executor);
    let executor = start(deps, &context).await?;
    assert_eq!(
        count(&executor, &component, &agent).await?,
        3,
        "recovery replays across the entries"
    );

    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    assert_eq!(
        requested(&oplog),
        vec![
            ("CancelPendingInvocation", bob()),
            ("SimulatedCrash", alice()),
            ("Interrupted", alice()),
            ("Resumed", bob()),
            ("Revert", alice()),
        ],
        "each effect of a control names its requester, in order"
    );
    let cancelled = oplog
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::CancelPendingInvocation {
                invocation_id,
                requester: Some(_),
                ..
            } => Some(*invocation_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cancelled, vec![queued]);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// An interrupt of a running agent is recorded by live execution, and an interrupt of a
/// suspended agent by the retirement fallback. Each `Interrupted` names its requester. The resume
/// of the suspended, interrupted agent continues its invocation, so startup writes `Resumed` with
/// the requester of the resume.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn each_interrupt_writer_names_the_requester(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let counters = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let host_api = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let as_alice = executor.as_requester(alice());
    let as_bob = executor.as_requester(bob());

    let agent = agent_key!("Counter", "interrupt-running");
    let running = executor.start_agent(&counters.id, agent.clone()).await?;
    let call = start_long_call(&executor, &counters, &agent, &running, 3_000).await?;
    as_alice.interrupt(&running).await?;
    assert!(call.await?.is_err());
    executor
        .wait_for_status(&running, AgentStatus::Interrupted, Duration::from_secs(20))
        .await?;
    assert_eq!(
        requested(&executor.stored_oplog(&running.agent_id).await),
        vec![("Interrupted", alice())],
        "live execution names the requester"
    );

    let suspended = suspended_agent(&executor, &host_api, "interrupt-suspended").await?;
    as_bob.interrupt(&suspended).await?;
    executor
        .wait_for_status(
            &suspended,
            AgentStatus::Interrupted,
            Duration::from_secs(20),
        )
        .await?;
    assert_eq!(
        requested(&executor.stored_oplog(&suspended.agent_id).await),
        vec![("Interrupted", bob())],
        "the retirement fallback names the requester"
    );
    as_alice.resume(&suspended, false).await?;
    executor
        .wait_for_status(&suspended, AgentStatus::Suspended, Duration::from_secs(20))
        .await?;
    assert_eq!(
        requested(&executor.stored_oplog(&suspended.agent_id).await),
        vec![("Interrupted", bob()), ("Resumed", alice())],
        "the resume that continues the interrupted invocation names its requester"
    );
    Ok(())
}

/// Internal interrupts and cancels name nobody: the interrupt of an environment deletion, and
/// the interrupt and the cancel that the worker service sends without a caller for its own work.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn an_internal_interrupt_names_no_requester(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        CancelInvocationRequest, InterruptWorkerRequest, cancel_invocation_response,
        interrupt_worker_response,
    };
    use golem_service_base::model::auth::AuthCtx;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent = agent_key!("Counter", "service-cleanup");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let call = start_long_call(&executor, &component, &agent, &worker_id, 3_000).await?;
    let queued_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &queued_key, "increment", data_value!())
        .await?;
    let queued = executor
        .external_invocation_key(&worker_id.agent_id, &queued_key, "increment")
        .await?;
    let cancel = executor
        .client
        .clone()
        .cancel_invocation(CancelInvocationRequest {
            agent_id: Some(worker_id.agent_id.into()),
            idempotency_key: Some(queued.into()),
            environment_id: Some(worker_id.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
            caller: None,
            expected_fingerprint: None,
        })
        .await?
        .into_inner();
    assert!(
        matches!(
            cancel.result,
            Some(cancel_invocation_response::Result::Success(true))
        ),
        "{cancel:?}"
    );
    let interrupt = executor
        .client
        .clone()
        .interrupt_worker(InterruptWorkerRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            recover_immediately: false,
            auth_ctx: Some(AuthCtx::System.into()),
            caller: None,
            expected_fingerprint: None,
        })
        .await?
        .into_inner();
    assert!(
        matches!(
            interrupt.result,
            Some(interrupt_worker_response::Result::Success(_))
        ),
        "{interrupt:?}"
    );
    assert!(call.await?.is_err());
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(20),
        )
        .await?;
    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    assert_eq!(
        requesters(&oplog)
            .into_iter()
            .map(|(_, name, requester)| (name, requester))
            .collect::<Vec<_>>(),
        vec![("CancelPendingInvocation", None), ("Interrupted", None)],
        "{oplog:#?}"
    );

    let agent = agent_key!("Counter", "internal-interrupt");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let call = start_long_call(&executor, &component, &agent, &worker_id, 3_000).await?;
    executor
        .active_agents()
        .unload_environment(context.default_environment_id)
        .await;
    assert!(call.await?.is_err());

    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    let interrupted = requesters(&oplog)
        .into_iter()
        .filter(|(_, name, _)| *name == "Interrupted")
        .map(|(_, _, requester)| requester)
        .collect::<Vec<_>>();
    assert_eq!(interrupted, vec![None], "{oplog:#?}");
    Ok(())
}

/// A simulated crash always names its requester: without a caller it is refused before the
/// agent is looked up, for a running, an idle and a missing agent alike.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_simulated_crash_without_a_caller_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InterruptWorkerRequest, interrupt_worker_response,
    };
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_service_base::model::auth::AuthCtx;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let crash_without_caller = |worker_id: OwnedAgentId| {
        let executor = executor.clone();
        async move {
            let response = executor
                .client
                .clone()
                .interrupt_worker(InterruptWorkerRequest {
                    agent_id: Some(worker_id.agent_id.into()),
                    environment_id: Some(worker_id.environment_id.into()),
                    recover_immediately: true,
                    auth_ctx: Some(AuthCtx::System.into()),
                    caller: None,
                    expected_fingerprint: None,
                })
                .await?
                .into_inner();
            let Some(interrupt_worker_response::Result::Failure(failure)) = response.result else {
                anyhow::bail!("a simulated crash without a caller was accepted: {response:?}");
            };
            let error = WorkerExecutorError::try_from(failure).map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                matches!(&error, WorkerExecutorError::InvalidRequest { details } if details == "caller is missing"),
                "unexpected failure: {error:?}"
            );
            anyhow::Ok(())
        }
    };

    let agent = agent_key!("Counter", "crash-without-caller-running");
    let running = executor.start_agent(&component.id, agent.clone()).await?;
    let call = start_long_call(&executor, &component, &agent, &running, 2_000).await?;
    crash_without_caller(running.clone()).await?;
    assert_eq!(call.await??, 1);

    let agent = agent_key!("Counter", "crash-without-caller-idle");
    let idle = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    crash_without_caller(idle.clone()).await?;

    let missing = OwnedAgentId::new(
        context.default_environment_id,
        &golem_common::model::AgentId::from_parts(7, 0x1405),
    );
    crash_without_caller(missing).await?;

    for worker_id in [&running, &idle] {
        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        assert!(
            !oplog.iter().any(|entry| matches!(
                entry,
                OplogEntry::SimulatedCrash { .. } | OplogEntry::Restart { .. }
            )),
            "{oplog:#?}"
        );
    }
    Ok(())
}

/// A management resume that continues no interrupted invocation writes no `Resumed`, so the
/// agent keeps its status. It records its requester on a `ResumeRequested` instead: the resume of
/// a suspended agent that is not loaded, of a loaded idle agent, and a forced resume of a running
/// agent. The records stay after a restart of the executor.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_resume_that_continues_no_interrupted_invocation_records_resume_requested(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let counters = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let host_api = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let as_alice = executor.as_requester(alice());
    let as_bob = executor.as_requester(bob());

    let suspended = suspended_agent(&executor, &host_api, "resume-suspended").await?;
    as_alice.resume(&suspended, false).await?;
    // The resumed agent replays and waits for the promise again.
    executor
        .wait_for_status(&suspended, AgentStatus::Suspended, Duration::from_secs(20))
        .await?;

    let agent = agent_key!("Counter", "resume-idle");
    let idle = executor.start_agent(&counters.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&counters, &agent, "increment", data_value!())
        .await?;
    as_alice.resume(&idle, false).await?;
    executor
        .wait_for_status(&idle, AgentStatus::Idle, Duration::from_secs(20))
        .await?;

    let busy = agent_key!("Counter", "force-resume-running");
    let running = executor.start_agent(&counters.id, busy.clone()).await?;
    let call = start_long_call(&executor, &counters, &busy, &running, 2_000).await?;
    as_bob.resume(&running, true).await?;
    assert_eq!(call.await??, 1);
    executor
        .wait_for_status(&running, AgentStatus::Idle, Duration::from_secs(20))
        .await?;

    drop(as_alice);
    drop(as_bob);
    drop(executor);
    let executor = start(deps, &context).await?;
    for (name, worker_id, status, requester) in [
        ("suspended", &suspended, AgentStatus::Suspended, alice()),
        ("idle", &idle, AgentStatus::Idle, alice()),
        ("forced", &running, AgentStatus::Idle, bob()),
    ] {
        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        assert_eq!(
            requested(&oplog),
            vec![("ResumeRequested", requester)],
            "{name}: the resume names its requester, and writes no `Resumed`: {oplog:#?}"
        );
        assert_eq!(
            executor.get_worker_metadata(worker_id).await?.status,
            status,
            "{name}: the resume keeps the status"
        );
    }
    Ok(())
}

/// Controls that have no effect write no entry: an interrupt and a simulated crash of an idle
/// agent, a cancel of an unknown or a running invocation, and a refused resume of a failed agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn controls_without_an_effect_write_no_requester(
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
    let as_alice = executor.as_requester(alice());

    let agent = agent_key!("Counter", "no-effect");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    as_alice.interrupt(&worker_id).await?;
    as_alice.simulated_crash(&worker_id).await?;
    let _ = as_alice
        .cancel_invocation(
            &worker_id,
            &golem_common::model::InvocationId(uuid::Uuid::new_v4()),
        )
        .await;

    let call = start_long_call(&executor, &component, &agent, &worker_id, 2_000).await?;
    let running = executor
        .active_agent(&worker_id)
        .await
        .expect("an active agent")
        .primary()
        .get_last_known_status()
        .await
        .running
        .executing()
        .next()
        .map(|running| *running.key())
        .expect("a running invocation");
    assert!(
        as_alice
            .cancel_invocation(&worker_id, &running)
            .await
            .is_err()
    );
    call.await??;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(20))
        .await?;
    assert_eq!(
        requested(&executor.stored_oplog(&worker_id.agent_id).await),
        vec![]
    );

    let failing = agent_key!("FailingCounter", "refused-resume");
    let failing_id = executor.start_agent(&component.id, failing.clone()).await?;
    let _ = executor
        .invoke_and_await_agent(&component, &failing, "add", data_value!(50u64))
        .await;
    executor
        .wait_for_status(&failing_id, AgentStatus::Failed, Duration::from_secs(20))
        .await?;
    assert!(as_alice.resume(&failing_id, false).await.is_err());
    assert_eq!(
        requested(&executor.stored_oplog(&failing_id.agent_id).await),
        vec![]
    );
    Ok(())
}

/// A fork at each entry that names a requester recovers, and keeps every requester of the
/// copied entries.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn a_fork_at_each_requester_recovers_and_keeps_the_requesters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "fork-requesters");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let as_alice = executor.as_requester(alice());
    let as_bob = executor.as_requester(bob());

    // Count 1, then a call that counts 2 while bob cancels a queued call.
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    let call = start_long_call(&executor, &component, &agent, &worker_id, 3_000).await?;
    let queued_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &queued_key, "increment", data_value!())
        .await?;
    let queued = executor
        .external_invocation_key(&worker_id.agent_id, &queued_key, "increment")
        .await?;
    assert!(as_bob.cancel_invocation(&worker_id, &queued).await?);
    assert_eq!(call.await??, 2);

    // A call that counts 3, interrupted by alice and continued after bob's resume.
    let call = start_long_call(&executor, &component, &agent, &worker_id, 3_000).await?;
    as_alice.interrupt(&worker_id).await?;
    assert!(call.await?.is_err());
    as_bob.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    assert_eq!(count(&executor, &component, &agent).await?, 3);

    // Alice reverts a fourth increment.
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    as_alice
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertLastInvocations(
                golem_common::model::agent::RevertLastInvocations {
                    number_of_invocations: 1,
                },
            ),
        )
        .await?;

    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    let named = requesters(&oplog)
        .into_iter()
        .filter(|(_, _, requester)| requester.is_some())
        .map(|(position, name, _)| (position, name))
        .collect::<Vec<_>>();
    assert_eq!(
        named.iter().map(|(_, name)| *name).collect::<Vec<_>>(),
        vec![
            "CancelPendingInvocation",
            "Interrupted",
            "Resumed",
            "Revert"
        ]
    );

    for (position, name) in named {
        let fork = executor
            .fork_worker(&worker_id, OplogIndex::from_u64(position as u64 + 1))
            .await?;
        let counted = crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &fork,
            None,
            "count",
            data_value!(),
        )
        .await
        .unwrap_or_else(|error| panic!("the fork at the {name} does not recover: {error:?}"))
        .into_typed::<u32>()?;
        assert_eq!(
            counted,
            if name == "CancelPendingInvocation" {
                2
            } else {
                3
            },
            "the fork at the {name}"
        );
        let forked = executor.stored_oplog(&fork.agent_id).await;
        assert_eq!(
            requesters(&forked[..=position]),
            requesters(&oplog[..=position]),
            "the fork at the {name} copies every requester unchanged"
        );
    }
    Ok(())
}

/// An agent that reverts another agent through `revert-agent` is the immediate requester of the
/// revert, and the caller of its invocation the original one.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_revert_by_an_agent_records_the_invocation_caller_and_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // `revert-agent` reaches this executor's `revert_worker` as through worker-service.
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let reverter = agent_key!("GolemHostApi", "agent-revert-requester");
    let target = agent_key!("GolemHostApi", "agent-revert-target");
    let reverter_id = executor
        .start_agent(&component.id, reverter.clone())
        .await?;
    let target_id = executor.start_agent(&component.id, target.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &target, "get_self_uri", data_value!())
        .await?;
    let cut = executor.stored_oplog(&target_id.agent_id).await.len() as u64;
    executor
        .invoke_and_await_agent(&component, &target, "get_self_uri", data_value!())
        .await?;

    let reverted = executor
        .invoke_and_await_agent_impl(
            &component,
            &reverter,
            None,
            Some(alice()),
            "revert_agent_result",
            data_value!(target_id.agent_id, cut),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(reverted, Ok(()));

    let requesters = executor
        .stored_oplog(&target_id.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            OplogEntry::Revert { requester, .. } => Some(*requester),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(requesters.len(), 1, "{requesters:?}");
    assert!(
        requesters[0].original.equals(&alice().original),
        "{:?}",
        requesters[0]
    );
    assert!(
        matches!(
            &requesters[0].immediate,
            golem_common::model::caller::Principal::Agent(agent)
                if agent.address == reverter_id.agent_id
        ),
        "{:?}",
        requesters[0]
    );
    Ok(())
}
