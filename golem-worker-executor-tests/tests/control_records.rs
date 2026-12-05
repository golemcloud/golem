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

//! The records of the management controls: the `Control` entry of an accepted interrupt,
//! simulated crash, resume or cancel, and the requester of a revert, against restarts, refused
//! requests, concurrent requests and a concurrent revert.

use crate::Tracing;
use crate::never_live::{assert_successes, entry_kinds, tip, wait_for_update_outcomes};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ResumeWorkerRequest, resume_worker_response,
};
use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::caller::Caller;
use golem_common::model::oplog::{ControlAction, OplogEntry, ResumeControl};
use golem_common::model::regions::OplogRegion;
use golem_common::model::{AgentStatus, IdempotencyKey, OplogIndex, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::worker::ManagementControlHook;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, callers, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;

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

fn carol() -> Caller {
    callers::user("https://idp.example", "carol")
}

/// The index, requester and action of every `Control` entry.
fn controls(oplog: &[OplogEntry]) -> Vec<(usize, Caller, ControlAction)> {
    oplog
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            OplogEntry::Control {
                requester, action, ..
            } => Some((index, (**requester).clone(), action.clone())),
            _ => None,
        })
        .collect()
}

fn positions(oplog: &[OplogEntry], matches: impl Fn(&OplogEntry) -> bool) -> Vec<usize> {
    oplog
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches(entry))
        .map(|(index, _)| index)
        .collect()
}

fn is_interrupt(action: &ControlAction) -> bool {
    matches!(action, ControlAction::Interrupt(_))
}

fn is_simulate_crash(action: &ControlAction) -> bool {
    matches!(action, ControlAction::SimulateCrash(_))
}

fn is_resume(action: &ControlAction) -> bool {
    matches!(action, ControlAction::Resume(_))
}

/// The regions that the `Revert` entries of the oplog drop. An oplog index is the position in the
/// stored oplog plus one.
fn dropped(oplog: &[OplogEntry]) -> Vec<OplogRegion> {
    oplog
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::Revert { dropped_region, .. } => Some(dropped_region.clone()),
            _ => None,
        })
        .collect()
}

fn is_live(regions: &[OplogRegion], position: usize) -> bool {
    let index = OplogIndex::from_u64(position as u64 + 1);
    !regions.iter().any(|region| region.contains(index))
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

/// Every control records its requester before its effect, the records survive a real restart of
/// the executor, and recovery replays the agent across them.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn every_control_records_its_requester_before_its_effect_across_a_restart(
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

    // An interrupt during a call, and a resume that finishes it.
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
        "recovery replays across the records"
    );

    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    let controls = controls(&oplog);
    assert_eq!(
        controls
            .iter()
            .map(|(_, requester, action)| (requester.clone(), action.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                bob(),
                ControlAction::CancelInvocation(
                    golem_common::model::oplog::CancelInvocationControl {
                        invocation_id: queued,
                    }
                ),
            ),
            (
                alice(),
                ControlAction::SimulateCrash(golem_schema::Empty {})
            ),
            (alice(), ControlAction::Interrupt(golem_schema::Empty {})),
            (
                bob(),
                ControlAction::Resume(golem_common::model::oplog::ResumeControl { force: false }),
            ),
        ],
        "one record for each accepted control, in order, with its requester"
    );

    // The cancel and its effect are adjacent: they are one commit.
    let cancel = controls[0].0;
    assert!(
        matches!(
            &oplog[cancel + 1],
            OplogEntry::CancelPendingInvocation { invocation_id, .. } if *invocation_id == queued
        ),
        "{:?}",
        &oplog[cancel + 1]
    );
    let interrupted = positions(&oplog, |entry| {
        matches!(entry, OplogEntry::Interrupted { .. })
    });
    assert_eq!(interrupted.len(), 1, "{oplog:#?}");
    assert!(controls[2].0 < interrupted[0]);
    assert!(controls[1].0 < controls[2].0 && interrupted[0] < controls[3].0);
    let resumed = positions(&oplog, |entry| matches!(entry, OplogEntry::Resumed { .. }));
    assert!(
        resumed.iter().any(|index| *index > controls[3].0),
        "the resume's effect follows its record: {resumed:?}"
    );
    let reverts = oplog
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::Revert { requester, .. } => Some((**requester).clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reverts, vec![alice()]);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// A fork between a `Control` and its effect, and a fork at a `Revert`, recovers, and every effect
/// in the copied oplog has its record before it.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn a_fork_at_each_record_boundary_recovers_with_every_effect_after_its_record(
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
    let agent = agent_key!("Counter", "fork-records");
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

    // A call that counts 3, interrupted by alice and finished after bob's resume.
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
    let records = controls(&oplog);
    let record_of = |is_action: fn(&ControlAction) -> bool| {
        records
            .iter()
            .find(|(_, _, action)| is_action(action))
            .map(|(position, _, _)| *position)
            .expect("a record")
    };
    let cancel = record_of(|action| matches!(action, ControlAction::CancelInvocation(_)));
    let interrupt = record_of(is_interrupt);
    assert!(
        matches!(
            &oplog[cancel + 1],
            OplogEntry::CancelPendingInvocation { .. }
        ),
        "the cancel's effect follows its record"
    );
    assert!(
        positions(&oplog, |entry| matches!(
            entry,
            OplogEntry::Interrupted { .. }
        ))
        .iter()
        .any(|effect| *effect > interrupt),
        "the interrupt's effect follows its record"
    );
    let revert = positions(&oplog, |entry| matches!(entry, OplogEntry::Revert { .. }))[0];

    // The running call finishes in each fork, and a fork cancels the calls that are still queued
    // at its cut: the fork at the cancel's record counts 2, the others 3.
    for (name, position, expected) in [
        ("cancel", cancel, 2),
        ("interrupt", interrupt, 3),
        ("revert", revert, 3),
    ] {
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
        assert_eq!(counted, expected, "the fork at the {name}");

        let forked = executor.stored_oplog(&fork.agent_id).await;
        let copied = &forked[..=position];
        assert_eq!(
            std::mem::discriminant(&copied[position]),
            std::mem::discriminant(&oplog[position]),
            "the fork at the {name} copies the oplog up to the cut"
        );
        let copied_records = controls(copied);
        assert_eq!(
            copied_records,
            controls(&oplog[..=position]),
            "the fork at the {name} keeps every record with its requester and action"
        );
        for (effect, is_action) in [
            (
                positions(copied, |entry| {
                    matches!(entry, OplogEntry::Interrupted { .. })
                }),
                is_interrupt as fn(&ControlAction) -> bool,
            ),
            (
                positions(copied, |entry| {
                    matches!(entry, OplogEntry::CancelPendingInvocation { .. })
                }),
                |action: &ControlAction| matches!(action, ControlAction::CancelInvocation(_)),
            ),
        ] {
            for effect in effect {
                assert!(
                    copied_records
                        .iter()
                        .any(|(index, _, action)| *index < effect && is_action(action)),
                    "the fork at the {name}: the effect at {effect} has no record before it"
                );
            }
        }
        let copied_reverts = copied
            .iter()
            .filter_map(|entry| match entry {
                OplogEntry::Revert { requester, .. } => Some((**requester).clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            copied_reverts,
            if name == "revert" {
                vec![alice()]
            } else {
                vec![]
            },
            "the fork at the {name}"
        );
    }
    Ok(())
}

/// Refused and ignored controls write no record.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn refused_and_ignored_controls_write_no_record(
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

    // An idle agent: an interrupt and a simulated crash are ignored, and a cancel of an unknown
    // invocation finds nothing. A resume of an idle agent is accepted, so it is not here.
    let agent = agent_key!("Counter", "refused-controls");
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

    // A running invocation cannot be cancelled.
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
        controls(&executor.stored_oplog(&worker_id.agent_id).await),
        vec![],
        "no record for an ignored or refused control"
    );

    // A failed agent: a resume without `force` is refused.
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
        controls(&executor.stored_oplog(&failing_id.agent_id).await),
        vec![]
    );
    Ok(())
}

/// A never-live agent starts only for a pending update. So without one it refuses a resume, also
/// a forced one, with `AgentNeverLive`, and the refused resume records nothing. A resume that the
/// status refuses first, without `force` on a `Running` agent, records nothing either. The fork
/// that publishes the agent resumes nothing: the agent holds only the `Control` entries that the
/// fork copied from the source. With a pending update, a resume is accepted and recorded.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_never_live_agent_refuses_a_resume_and_records_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // The parked wait of `sleep_p3` must not suspend, so that a cut inside it folds to `Running`.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_grace = Duration::from_secs(300);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let source = agent_key!("Clock", "never-live-resume");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &source, "healthcheck", data_value!())
        .await?;
    executor
        .wait_for_status(&source_id, AgentStatus::Idle, Duration::from_secs(20))
        .await?;
    let idle_cut = last_index(&executor, &source_id).await;
    let sleeping = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let source = source.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &source, "sleep_p3", data_value!(60u64))
                .await
        }
    });
    executor
        .wait_for_status(&source_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;
    let running_cut = last_index(&executor, &source_id).await;
    executor.as_requester(carol()).interrupt(&source_id).await?;
    assert!(sleeping.await?.is_err());
    executor
        .wait_for_status(
            &source_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let interrupted_cut = last_index(&executor, &source_id).await;
    let source_oplog = executor.stored_oplog(&source_id.agent_id).await;

    for (name, cut) in [
        ("idle", idle_cut),
        ("running", running_cut),
        ("interrupted", interrupted_cut),
    ] {
        for force in [false, true] {
            let fork = executor.fork_worker_never_live(&source_id, cut).await?;
            let forked = executor.stored_oplog(&fork.agent_id).await;
            assert_eq!(
                requested(&controls(&forked)),
                requested(&controls(&source_oplog[..u64::from(cut) as usize])),
                "{name}: the fork records only the copied controls"
            );

            let refusal = resume_refusal(&executor.as_requester(alice()), &fork, force).await?;
            if name == "running" && !force {
                assert!(
                    matches!(refusal, WorkerExecutorError::InvalidRequest { .. }),
                    "{name}, force {force}: {refusal:?}"
                );
            } else {
                assert!(
                    matches!(
                        refusal,
                        WorkerExecutorError::AgentNeverLive { agent_id } if agent_id == fork.agent_id
                    ),
                    "{name}, force {force}: {refusal:?}"
                );
            }
            assert_eq!(
                executor.stored_oplog(&fork.agent_id).await,
                forked,
                "{name}, force {force}: a refused resume records nothing"
            );
        }
    }

    // With a pending update the agent may start, so a resume is accepted: it records its
    // requester, and the start applies the update and stops. After the outcome no update is
    // pending, and the next resume is refused again.
    let fork = executor
        .fork_worker_never_live(&source_id, idle_cut)
        .await?;
    let forked = executor.stored_oplog(&fork.agent_id).await;
    let forked_tip = tip(&executor, &fork).await?;
    executor
        .auto_update_worker(&fork, component.revision, true)
        .await?;
    executor.as_requester(bob()).resume(&fork, false).await?;
    let outcomes = wait_for_update_outcomes(&executor, &fork, forked_tip, 1, true).await?;
    assert_successes(&outcomes, 1);
    let updated = executor.stored_oplog(&fork.agent_id).await;
    assert_eq!(
        requested(&controls(&updated)[controls(&forked).len()..]),
        vec![(bob(), ControlAction::Resume(ResumeControl { force: false }))],
        "the accepted resume records its requester"
    );
    // The start writes the strategy that the update selects as a second `PendingUpdate`.
    let appended = entry_kinds(
        &executor.get_oplog(&fork, OplogIndex::INITIAL).await?,
        forked_tip,
    );
    assert!(
        appended.first().map(String::as_str) == Some("PendingUpdate")
            && appended.iter().filter(|kind| *kind == "Control").count() == 1
            && appended.last().map(String::as_str) == Some("SuccessfulUpdate")
            && appended.iter().all(|kind| {
                ["PendingUpdate", "Control", "SuccessfulUpdate"].contains(&kind.as_str())
            }),
        "the resume records once, after the admission and before the outcome, and nothing \
         runs live: {appended:?}"
    );
    let refusal = resume_refusal(&executor.as_requester(alice()), &fork, false).await?;
    assert!(
        matches!(refusal, WorkerExecutorError::AgentNeverLive { .. }),
        "{refusal:?}"
    );
    assert_eq!(executor.stored_oplog(&fork.agent_id).await, updated);
    Ok(())
}

/// The requester and action of each record of `controls`.
fn requested(records: &[(usize, Caller, ControlAction)]) -> Vec<(Caller, ControlAction)> {
    records
        .iter()
        .map(|(_, requester, action)| (requester.clone(), action.clone()))
        .collect()
}

async fn last_index(executor: &TestWorkerExecutor, worker_id: &OwnedAgentId) -> OplogIndex {
    OplogIndex::from_u64(executor.stored_oplog(&worker_id.agent_id).await.len() as u64)
}

/// The error of a resume of `worker_id` that the executor refuses.
async fn resume_refusal(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    force: bool,
) -> anyhow::Result<WorkerExecutorError> {
    let response = executor
        .client
        .clone()
        .resume_worker(ResumeWorkerRequest {
            agent_id: Some(worker_id.agent_id.into()),
            environment_id: Some(worker_id.environment_id.into()),
            force: Some(force),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(executor.requester().into()),
            expected_fingerprint: None,
        })
        .await?
        .into_inner();
    match response.result {
        Some(resume_worker_response::Result::Failure(error)) => {
            WorkerExecutorError::try_from(error).map_err(|error| anyhow::anyhow!(error))
        }
        other => Err(anyhow::anyhow!("the resume was not refused: {other:?}")),
    }
}

/// Concurrent interrupts give one record and one effect.
#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn concurrent_interrupts_record_once(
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

    for round in 0..6 {
        let agent = agent_key!("Counter", format!("concurrent-interrupts-{round}"));
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        let call = start_long_call(&executor, &component, &agent, &worker_id, 60_000).await?;
        let (first, second) = if round % 2 == 0 {
            (alice(), bob())
        } else {
            (bob(), alice())
        };
        let first = executor.as_requester(first);
        let second = executor.as_requester(second);
        let (a, b) = tokio::join!(first.interrupt(&worker_id), second.interrupt(&worker_id));
        a?;
        b?;
        assert!(call.await?.is_err());
        executor
            .wait_for_status(
                &worker_id,
                AgentStatus::Interrupted,
                Duration::from_secs(20),
            )
            .await?;
        executor.as_requester(carol()).interrupt(&worker_id).await?;

        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        let records = controls(&oplog);
        assert_eq!(records.len(), 1, "round {round}: {records:?}");
        let (record, requester, action) = &records[0];
        assert!(is_interrupt(action));
        assert!(
            *requester == alice() || *requester == bob(),
            "{requester:?}"
        );
        let interrupted = positions(&oplog, |entry| {
            matches!(entry, OplogEntry::Interrupted { .. })
        });
        assert_eq!(interrupted.len(), 1, "round {round}");
        assert!(*record < interrupted[0]);
    }
    Ok(())
}

/// A test hook that pauses a management control after its claim, or a revert after its claim,
/// and signals when a control found the shell retiring.
#[derive(Default)]
struct ControlGates {
    pause_control: AtomicBool,
    control_claimed: Notify,
    release_control: Notify,
    pause_revert: AtomicBool,
    revert_claimed: Notify,
    release_revert: Notify,
    superseded: Notify,
}

#[async_trait::async_trait]
impl ManagementControlHook for ControlGates {
    async fn after_control_claim(&self, _owned_agent_id: &OwnedAgentId, _action: &ControlAction) {
        if self.pause_control.swap(false, Ordering::SeqCst) {
            self.control_claimed.notify_one();
            self.release_control.notified().await;
        }
    }

    async fn after_revert_claim(&self, _owned_agent_id: &OwnedAgentId) {
        if self.pause_revert.swap(false, Ordering::SeqCst) {
            self.revert_claimed.notify_one();
            self.release_revert.notified().await;
        }
    }

    async fn superseded(&self, _owned_agent_id: &OwnedAgentId, _action: &ControlAction) {
        self.superseded.notify_one();
    }
}

async fn signalled(notify: &Notify, what: &str) {
    tokio::time::timeout(Duration::from_secs(20), notify.notified())
        .await
        .unwrap_or_else(|_| panic!("{what} was not signalled"));
}

/// The index of the last `AgentInvocationStarted` entry.
fn last_started(oplog: &[OplogEntry]) -> OplogIndex {
    let position = positions(oplog, |entry| {
        matches!(entry, OplogEntry::AgentInvocationStarted { .. })
    })
    .pop()
    .expect("an invocation");
    OplogIndex::from_u64(position as u64 + 1)
}

fn revert_to(index: OplogIndex) -> RevertWorkerTarget {
    RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
        last_oplog_index: index,
    })
}

/// Interrupts the agent during a long call, resumes it and interrupts it again. Returns the cut
/// right after the first `Interrupted`, so the agent after a revert to it is still interrupted
/// and a resume of it is accepted.
async fn interrupted_twice(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: &golem_common::model::agent::ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<OplogIndex> {
    let call = start_long_call(executor, component, agent, worker_id, 60_000).await?;
    executor.interrupt(worker_id).await?;
    let _ = call.await?;
    let first_interrupt = positions(&executor.stored_oplog(&worker_id.agent_id).await, |entry| {
        matches!(entry, OplogEntry::Interrupted { .. })
    })[0];
    executor.resume(worker_id, false).await?;
    executor
        .wait_for_status(worker_id, AgentStatus::Running, Duration::from_secs(20))
        .await?;
    executor.interrupt(worker_id).await?;
    executor
        .wait_for_status(worker_id, AgentStatus::Interrupted, Duration::from_secs(20))
        .await?;
    Ok(OplogIndex::from_u64(first_interrupt as u64 + 1))
}

/// A revert against an interrupt, a simulated crash and a resume, in both orders. A control that
/// claimed first wins against the revert; a control that comes while the revert holds the shell
/// is decided on the reverted agent, after the `Revert`.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn a_revert_and_a_control_claim_the_shell_one_after_the_other(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let gates = Arc::new(ControlGates::default());
    executor.set_management_control_hook(gates.clone());
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let as_alice = executor.as_requester(alice());
    let as_bob = executor.as_requester(bob());

    // Control first: the interrupt claims the shell, the revert is refused.
    {
        let agent = agent_key!("Counter", "control-first");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        let call = start_long_call(&executor, &component, &agent, &worker_id, 60_000).await?;
        let cut = last_started(&executor.stored_oplog(&worker_id.agent_id).await);
        gates.pause_control.store(true, Ordering::SeqCst);
        let interrupt = tokio::spawn({
            let as_alice = as_alice.clone();
            let worker_id = worker_id.clone();
            async move { as_alice.interrupt(&worker_id).await }
        });
        signalled(&gates.control_claimed, "the interrupt's claim").await;
        let revert = as_bob.revert(&worker_id, revert_to(cut)).await;
        assert!(
            format!("{revert:?}").contains("Worker owner is retiring"),
            "{revert:?}"
        );
        gates.release_control.notify_one();
        interrupt.await??;
        assert!(call.await?.is_err());
        executor
            .wait_for_status(
                &worker_id,
                AgentStatus::Interrupted,
                Duration::from_secs(20),
            )
            .await?;
        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        assert!(dropped(&oplog).is_empty(), "the revert wrote nothing");
        let records = controls(&oplog);
        assert_eq!(records.len(), 1);
        let interrupted = positions(&oplog, |entry| {
            matches!(entry, OplogEntry::Interrupted { .. })
        });
        assert_eq!(interrupted.len(), 1);
        assert!(records[0].0 < interrupted[0]);
    }

    // Revert first: each control waits for the revert, and acts on the reverted agent.
    for (name, is_action) in [
        ("interrupt", is_interrupt as fn(&ControlAction) -> bool),
        ("simulate-crash", is_simulate_crash),
        ("resume", is_resume),
    ] {
        let agent = agent_key!("Counter", format!("revert-first-{name}"));
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        let cut = if name == "resume" {
            interrupted_twice(&executor, &component, &agent, &worker_id).await?
        } else {
            let _call = start_long_call(&executor, &component, &agent, &worker_id, 60_000).await?;
            last_started(&executor.stored_oplog(&worker_id.agent_id).await)
        };
        let before = controls(&executor.stored_oplog(&worker_id.agent_id).await).len();

        gates.pause_revert.store(true, Ordering::SeqCst);
        let revert = tokio::spawn({
            let as_bob = as_bob.clone();
            let worker_id = worker_id.clone();
            async move { as_bob.revert(&worker_id, revert_to(cut)).await }
        });
        signalled(&gates.revert_claimed, "the revert's claim").await;
        let control = tokio::spawn({
            let as_alice = as_alice.clone();
            let worker_id = worker_id.clone();
            let name = name.to_string();
            async move {
                match name.as_str() {
                    "interrupt" => as_alice.interrupt(&worker_id).await,
                    "simulate-crash" => as_alice.simulated_crash(&worker_id).await,
                    _ => as_alice.resume(&worker_id, false).await,
                }
            }
        });
        signalled(&gates.superseded, "the superseded control").await;
        assert!(!control.is_finished(), "{name} returned before the revert");
        gates.release_revert.notify_one();
        revert.await??;
        tokio::time::timeout(Duration::from_secs(30), control).await???;

        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        let revert_position = positions(&oplog, |entry| matches!(entry, OplogEntry::Revert { .. }));
        assert_eq!(revert_position.len(), 1, "{name}");
        let records = controls(&oplog);
        assert_eq!(records.len(), before + 1, "{name}: {records:?}");
        let (record, requester, action) = records.last().unwrap();
        assert!(is_action(action), "{name}: {action:?}");
        assert_eq!(*requester, alice());
        assert!(
            *record > revert_position[0],
            "{name}: the record follows the revert"
        );
        let effect = match name {
            "interrupt" => Some(positions(&oplog, |entry| {
                matches!(entry, OplogEntry::Interrupted { .. })
            })),
            "resume" => Some(positions(&oplog, |entry| {
                matches!(entry, OplogEntry::Resumed { .. })
            })),
            _ => None,
        };
        if let Some(effect) = effect {
            executor
                .wait_for_status(
                    &worker_id,
                    if name == "interrupt" {
                        AgentStatus::Interrupted
                    } else {
                        AgentStatus::Running
                    },
                    Duration::from_secs(20),
                )
                .await?;
            let oplog = executor.stored_oplog(&worker_id.agent_id).await;
            let effect_after = positions(&oplog, |entry| match name {
                "interrupt" => matches!(entry, OplogEntry::Interrupted { .. }),
                _ => matches!(entry, OplogEntry::Resumed { .. }),
            });
            assert!(
                effect_after.iter().any(|index| index > record),
                "{name}: the effect follows the record: {effect:?} {effect_after:?}"
            );
        }
    }
    Ok(())
}

/// Controls and reverts without a pause, on many agents: no call hangs, every control succeeds,
/// a revert loses only to an interrupt that claimed first, an accepted interrupt leaves the agent
/// interrupted, every accepted resume has its record, and every surviving effect has its record
/// before it.
#[test]
#[tracing::instrument]
#[timeout("10m")]
async fn racing_controls_and_reverts_keep_every_effect_with_its_record(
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
    let as_bob = executor.as_requester(bob());
    let mut interrupted_agents = Vec::new();
    let mut resumed_agents = Vec::new();
    let mut agents = Vec::new();

    for round in 0..20 {
        for name in ["interrupt", "simulate-crash", "resume"] {
            let agent = agent_key!("Counter", format!("race-{name}-{round}"));
            let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
            // For a resume, the cut keeps the agent interrupted, so the resume is accepted in
            // either order and its record and effect must survive.
            let cut = if name == "resume" {
                interrupted_twice(&executor, &component, &agent, &worker_id).await?
            } else {
                let _call =
                    start_long_call(&executor, &component, &agent, &worker_id, 60_000).await?;
                last_started(&executor.stored_oplog(&worker_id.agent_id).await)
            };
            let control = {
                let as_alice = as_alice.clone();
                let worker_id = worker_id.clone();
                async move {
                    match name {
                        "interrupt" => as_alice.interrupt(&worker_id).await,
                        "simulate-crash" => as_alice.simulated_crash(&worker_id).await,
                        _ => as_alice.resume(&worker_id, false).await,
                    }
                }
            };
            let revert = as_bob.revert(&worker_id, revert_to(cut));
            let (control, revert) = tokio::time::timeout(Duration::from_secs(60), async {
                if round % 2 == 0 {
                    tokio::join!(control, revert)
                } else {
                    let (revert, control) = tokio::join!(revert, control);
                    (control, revert)
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{name} round {round}: a call hung"));
            control.unwrap_or_else(|error| panic!("{name} round {round}: {error:?}"));
            if let Err(error) = &revert {
                assert!(
                    format!("{error:?}").contains("Worker owner is retiring"),
                    "{name} round {round}: {error:?}"
                );
                let oplog = executor.stored_oplog(&worker_id.agent_id).await;
                let regions = dropped(&oplog);
                assert!(
                    controls(&oplog).iter().any(|(index, _, action)| is_interrupt(action)
                        && is_live(&regions, *index)),
                    "{name} round {round}: a revert lost without a live interrupt record"
                );
            }
            if name == "interrupt" {
                interrupted_agents.push(worker_id.clone());
            }
            if name == "resume" {
                resumed_agents.push(worker_id.clone());
            }
            agents.push(worker_id);
        }
    }

    drop(as_alice);
    drop(as_bob);
    drop(executor);
    let executor = start(deps, &context).await?;
    for worker_id in &interrupted_agents {
        executor
            .wait_for_status(worker_id, AgentStatus::Interrupted, Duration::from_secs(20))
            .await?;
    }
    // Each accepted resume has alice's record. A revert before it leaves the record live, and
    // then its `Resumed` follows it; a revert after it drops both.
    for worker_id in &resumed_agents {
        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        let regions = dropped(&oplog);
        let records = controls(&oplog)
            .into_iter()
            .filter(|(_, requester, action)| is_resume(action) && *requester == alice())
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1, "{worker_id}: {records:?}");
        let (record, _, _) = &records[0];
        if is_live(&regions, *record) {
            assert!(
                positions(&oplog, |entry| matches!(entry, OplogEntry::Resumed { .. }))
                    .into_iter()
                    .any(|index| index > *record && is_live(&regions, index)),
                "{worker_id}: the live resume record at {record} has no live effect: {oplog:#?}"
            );
        }
    }
    for worker_id in &agents {
        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        let regions = dropped(&oplog);
        let live_controls = controls(&oplog)
            .into_iter()
            .filter(|(index, _, _)| is_live(&regions, *index))
            .collect::<Vec<_>>();
        for (effect, is_action) in [
            (
                positions(&oplog, |entry| {
                    matches!(entry, OplogEntry::Interrupted { .. })
                }),
                is_interrupt as fn(&ControlAction) -> bool,
            ),
            (
                positions(&oplog, |entry| matches!(entry, OplogEntry::Resumed { .. })),
                is_resume,
            ),
        ] {
            let live_effects = effect
                .into_iter()
                .filter(|index| is_live(&regions, *index))
                .collect::<Vec<_>>();
            for (nth, effect) in live_effects.iter().enumerate() {
                let records_before = live_controls
                    .iter()
                    .filter(|(index, _, action)| index < effect && is_action(action))
                    .count();
                assert!(
                    records_before > nth,
                    "{worker_id}: the live effect at {effect} has no live record before it: {oplog:#?}"
                );
            }
        }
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
