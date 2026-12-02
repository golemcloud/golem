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

use super::support::{unload_when_idle, wait_until_unloaded};
use super::*;
use golem_api_grpc::proto::golem::worker::v1::worker_execution_error;
use golem_api_grpc::proto::golem::worker::{
    InvocationRejectionReason, invocation_response, invocation_session_completion,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, invocation_handle_response, invocation_handle_success,
};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::caller::Caller;
use golem_common::model::oplog::{OplogEntry, PublicAgentInvocation};
use golem_common::model::{
    AgentInvocation, IdempotencyScope, InvocationRequestKey, OwnedInvocationId, ScheduleId,
    ScheduledAction, ShardAssignment, ShardId,
};
use golem_common::serialization::{deserialize, serialize};
use golem_test_framework::dsl::{
    SETTLE_TIMEOUT, original_native_method_input, poll_until, spin_until, within,
};
use golem_worker_executor::model::LookupResult;
use golem_worker_executor::services::worker_activator::ExactExistingDelivery;
use golem_worker_executor::services::{HasPromiseService, HasRpc, HasWorkerActivator, UsesAllDeps};
use golem_worker_executor::storage::scheduler::sqlite::SqliteSchedulerStorage;
use golem_worker_executor::storage::scheduler::{
    ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError,
};
use golem_worker_executor::worker::CancelInvocationOutcome;
use golem_worker_executor_test_utils::{Teardown, scheduler_sqlite_storage_config};
use pretty_assertions::assert_eq;
use std::sync::atomic::{AtomicBool, Ordering};
use test_r::{test, timeout};

/// How long a test waits for the sleeping agent to suspend, and then to unload.
const SUSPEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `scheduled_invocation` polls for a scheduled call to run: the test's own timeout.
const SCHEDULED_RUN_TIMEOUT: Duration = Duration::from_secs(4 * 60);
/// How often `scheduled_invocation` reads the counter that a scheduled call increments.
const SCHEDULED_RUN_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long `scheduled_invocation` waits before it checks that a cancelled schedule did not run.
const CANCELLED_SCHEDULE_WAIT: Duration = Duration::from_millis(300);
/// How long a test waits for a due wake to run a scheduled invocation on an unloaded target.
const DUE_WAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a test waits for a wake restored by an owner load to run a scheduled invocation.
const RESTORED_WAKE_TIMEOUT: Duration = Duration::from_secs(90);
/// How often a test reads the target oplog while it waits for a woken invocation.
const WAKE_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// How long a test waits for each step of the arbitration between a cancellation and the start
/// of a scheduled invocation.
const ARBITRATION_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a test waits for the result of a scheduled invocation.
const SCHEDULED_RESULT_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a test looks up the result of a scheduled invocation.
const RESULT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scheduled_timer_completion_resumes_its_existing_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_millis(50);
                config.suspend.wait_suspend_grace = Duration::from_millis(20);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(20);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "scheduled-timer");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let boundary = executor.oplog_max_index(&worker_id).await?;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let counter_id = counter_id.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &counter_id,
                    "sleep_and_increment",
                    data_value!(3_000u32),
                )
                .await
        }
        .in_current_span()
    });
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SUSPEND_TIMEOUT)
        .await?;
    wait_until_unloaded(&executor, &worker_id, SUSPEND_TIMEOUT).await?;
    let result = within(
        SETTLE_TIMEOUT,
        "the sleeping invocation to finish",
        invocation,
    )
    .await???;
    assert_eq!(result.into_typed::<u32>()?, 2);
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        fingerprint
    );
    let oplog = executor.get_oplog(&worker_id, boundary).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "the agent suspended during the timer"
    );
    let (started, finished) = count_agent_invocation_pair_since(&oplog, boundary);
    assert_eq!((started, finished), (1, 1));
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        3
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stale_scheduled_actions_do_not_recreate_or_mutate_agents(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let storage =
        SqliteSchedulerStorage::configured(&scheduler_sqlite_storage_config(deps, &context))
            .await
            .map_err(anyhow::Error::msg)?;
    let assignment = ShardAssignment::unexpiring(1, [ShardId::new(0)]);
    for kind in ["wake-invocation", "resume", "complete-promise"] {
        for recreate in [false, true] {
            let counter_id = agent_key!("Counter", format!("stale-{kind}-{recreate}"));
            let worker_id = executor
                .start_agent(&component.id, counter_id.clone())
                .await?;
            let original = executor.get_worker_metadata(&worker_id).await?;
            let owned = worker_id.clone();
            let promises = executor
                .active_agent(&owned)
                .await
                .expect("started agent must be resident")
                .primary()
                .all()
                .promise_service();
            executor.delete_worker(&worker_id).await?;
            let (before, promise_fingerprint) = if recreate {
                executor
                    .start_agent(&component.id, counter_id.clone())
                    .await?;
                let replacement = executor.get_worker_metadata(&worker_id).await?.fingerprint;
                assert_ne!(replacement, original.fingerprint);
                executor
                    .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
                    .await?;
                executor
                    .wait_for_status(&worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
                    .await?;
                assert!(
                    executor.stop_worker_if_idle(&owned).await?,
                    "the idle replacement must stop"
                );
                wait_until_unloaded(&executor, &owned, SETTLE_TIMEOUT).await?;
                executor.retire_unloaded_worker(&owned).await?;
                assert!(!executor.worker_is_cached(&owned).await);
                (
                    Some(executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?),
                    replacement,
                )
            } else {
                (None, original.fingerprint)
            };
            // Reuse the public promise identity deliberately: stale delivery must not
            // complete a replacement's promise at the same oplog index.
            let promise_id = promises
                .create(&worker_id, promise_fingerprint, OplogIndex::from_u64(42))
                .await?;
            let promise = promises
                .poll(context.default_environment_id, promise_id.clone())
                .await?;
            let action = match kind {
                "wake-invocation" => ScheduledAction::WakeInvocation {
                    owned_agent_id: owned.clone(),
                    target_worker_fingerprint: original.fingerprint,
                    idempotency_key: InvocationId(uuid::Uuid::new_v4()),
                },
                "resume" => ScheduledAction::Resume {
                    agent_created_by: component.account_id,
                    owned_agent_id: owned.clone(),
                    target_worker_fingerprint: original.fingerprint,
                },
                _ => ScheduledAction::CompletePromise {
                    account_id: component.account_id,
                    environment_id: context.default_environment_id,
                    promise_id: promise_id.clone(),
                    target_worker_fingerprint: original.fingerprint,
                },
            };
            storage
                .insert(
                    ScheduleId::fresh(),
                    jiff::Timestamp::now(),
                    ShardId::new(0),
                    &serialize(&action).map_err(anyhow::Error::msg)?,
                )
                .await?;
            spin_until(
                SETTLE_TIMEOUT,
                format!("the stale {kind} action to leave the due schedule"),
                || async {
                    let due = storage
                        .count_due(jiff::Timestamp::now(), &assignment)
                        .await
                        .unwrap();
                    Ok(if due == 0 {
                        Ok(())
                    } else {
                        Err(format!("{due} due"))
                    })
                },
            )
            .await?;
            assert!(
                !promise.is_ready().await,
                "{kind} completed a stale promise"
            );
            assert!(
                !promises
                    .poll(context.default_environment_id, promise_id)
                    .await?
                    .is_ready()
                    .await,
                "{kind} completed the stale promise for a fresh poll"
            );
            assert!(
                !executor.worker_is_cached(&owned).await,
                "{kind} acquired a replacement"
            );
            if let Some(before) = before {
                let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                assert_eq!(
                    after.len(),
                    before.len(),
                    "{kind} changed the replacement's oplog"
                );
                let result = executor
                    .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
                    .await?;
                assert_eq!(result.into_typed::<u32>()?, 2);
            } else {
                assert!(
                    executor
                        .get_worker_metadata_opt(&worker_id)
                        .await?
                        .is_none(),
                    "{kind} recreated a deleted agent"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scheduled_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let server_agent_name = format!("scheduled-server-{}", context.redis_prefix());
    let client_agent_name = format!("scheduled-client-{}", context.redis_prefix());

    let server_agent_id = agent_key!("ScheduledInvocationServer", server_agent_name.clone());
    let client_agent_id = agent_key!("ScheduledInvocationClient", client_agent_name.clone());

    let server_worker = executor
        .start_agent(&component.id, server_agent_id.clone())
        .await?;
    let client_worker = executor
        .start_agent(&component.id, client_agent_id.clone())
        .await?;

    // The account that starts each schedule, and another account that calls the client before the
    // scheduled call runs.
    let scheduling_account = callers::account(AccountId::new());
    let other_account = callers::account(AccountId::new());

    let agents = ScheduledInvocationAgents {
        component: &component,
        server_agent_name: &server_agent_name,
        server_agent_id: &server_agent_id,
        server_worker: &server_worker,
        client_agent_id: &client_agent_id,
        scheduling_account: &scheduling_account,
    };
    schedule_and_poll_remote(&executor, &agents).await?;
    schedule_and_cancel_remote(&executor, &agents).await?;
    schedule_and_poll_self(&executor, &agents).await?;

    // fourth invocation: a schedule keeps the caller of the invocation that made it, also when
    // another caller invokes the scheduling agent before the scheduled call runs
    {
        let late_server_name = format!("scheduled-late-server-{}", context.redis_prefix());
        let late_server_agent_id =
            agent_key!("ScheduledInvocationServer", late_server_name.clone());
        let late_server = executor
            .start_agent(&component.id, late_server_agent_id.clone())
            .await?;
        let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3);
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &client_agent_id,
                scheduling_account.clone(),
                "schedule_at",
                data_value!(
                    late_server_name,
                    due.as_second() as u64,
                    due.subsec_nanosecond() as u32
                ),
            )
            .await?;
        executor
            .invoke_and_await_agent_as_caller(
                &component,
                &client_agent_id,
                other_account,
                "get_global_value",
                data_value!(),
            )
            .await?;
        assert!(
            jiff::Timestamp::now() < due,
            "the second caller must reach the client before the scheduled call runs"
        );
        poll_until(
            SCHEDULED_RUN_TIMEOUT,
            SCHEDULED_RUN_POLL_INTERVAL,
            "the scheduled increment of the late server",
            || async {
                let value = executor
                    .invoke_and_await_agent(
                        &component,
                        &late_server_agent_id,
                        "get_global_value",
                        data_value!(),
                    )
                    .await?
                    .into_typed::<u64>()?;
                Ok(if value == 17 {
                    Ok(())
                } else {
                    Err(format!("global value {value}"))
                })
            },
        )
        .await?;

        let client = callers::agent_in(
            client_worker.agent_id,
            client_agent_id.agent_type.clone(),
            executor
                .get_worker_metadata(&client_worker)
                .await?
                .fingerprint,
            component.environment_id,
        )
        .immediate;
        let expected = Caller {
            immediate: client,
            ..scheduling_account.clone()
        };
        let recorded = executor
            .recorded_callers(&late_server.agent_id)
            .await
            .into_iter()
            .filter(|(name, _)| name.ends_with("inc_global_by"))
            .collect::<Vec<_>>();
        assert_eq!(
            recorded
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["pending inc_global_by", "inc_global_by"]
        );
        for (name, recorded) in recorded {
            assert_eq!(recorded, expected, "{name}");
        }

        // The first schedule recorded the same caller.
        let first = executor
            .recorded_callers(&server_worker.agent_id)
            .await
            .into_iter()
            .filter(|(name, _)| name == "inc_global_by")
            .map(|(_, caller)| caller)
            .collect::<Vec<_>>();
        assert_eq!(first, [expected]);
    }

    executor.check_oplog_is_queryable(&client_worker).await?;
    executor.check_oplog_is_queryable(&server_worker).await?;
    Ok(())
}

/// The agents of `scheduled_invocation` that its phases share, and the account that starts the
/// schedules. The server's and the client's global values count every scheduled increment that
/// ran, so each phase sees the effects of the phases before it.
struct ScheduledInvocationAgents<'a> {
    component: &'a ComponentDto,
    server_agent_name: &'a str,
    server_agent_id: &'a ParsedAgentKey,
    server_worker: &'a OwnedAgentId,
    client_agent_id: &'a ParsedAgentKey,
    scheduling_account: &'a Caller,
}

/// The client schedules an increment of the server in the future; the server's value reaches 1.
async fn schedule_and_poll_remote(
    executor: &TestWorkerExecutor,
    agents: &ScheduledInvocationAgents<'_>,
) -> anyhow::Result<()> {
    executor
        .invoke_and_await_agent_as_caller(
            agents.component,
            agents.client_agent_id,
            agents.scheduling_account.clone(),
            "test1",
            data_value!(agents.server_agent_name.to_string()),
        )
        .await?;
    // The schedule is accepted only after the target committed it.
    assert!(
        executor
            .get_oplog(agents.server_worker, OplogIndex::INITIAL)
            .await?
            .iter()
            .any(|entry| matches!(&entry.entry,
                PublicOplogEntry::PendingAgentInvocation(pending)
                    if pending.not_before.is_some())),
        "the scheduled invocation must be in the target oplog when schedule returns"
    );

    poll_until(
        SCHEDULED_RUN_TIMEOUT,
        SCHEDULED_RUN_POLL_INTERVAL,
        "the scheduled increment of the server",
        || async {
            let value = executor
                .invoke_and_await_agent(
                    agents.component,
                    agents.server_agent_id,
                    "get_global_value",
                    data_value!(),
                )
                .await?
                .into_typed::<u64>()?;
            Ok(if value == 1 {
                Ok(())
            } else {
                Err(format!("global value {value}"))
            })
        },
    )
    .await
}

/// The client schedules an increment of the server in the future and cancels it beforehand; the
/// server's value stays 1.
async fn schedule_and_cancel_remote(
    executor: &TestWorkerExecutor,
    agents: &ScheduledInvocationAgents<'_>,
) -> anyhow::Result<()> {
    executor
        .invoke_and_await_agent(
            agents.component,
            agents.client_agent_id,
            "test2",
            data_value!(agents.server_agent_name.to_string()),
        )
        .await?;

    tokio::time::sleep(CANCELLED_SCHEDULE_WAIT).await;

    let result = executor
        .invoke_and_await_agent(
            agents.component,
            agents.server_agent_id,
            "get_global_value",
            data_value!(),
        )
        .await?;

    assert_eq!(result.into_typed::<u64>()?, 1);
    Ok(())
}

/// The client schedules an increment of itself in the future; the client's value reaches 1.
async fn schedule_and_poll_self(
    executor: &TestWorkerExecutor,
    agents: &ScheduledInvocationAgents<'_>,
) -> anyhow::Result<()> {
    executor
        .invoke_and_await_agent(
            agents.component,
            agents.client_agent_id,
            "test3",
            data_value!(),
        )
        .await?;

    poll_until(
        SCHEDULED_RUN_TIMEOUT,
        SCHEDULED_RUN_POLL_INTERVAL,
        "the scheduled increment of the client",
        || async {
            let value = executor
                .invoke_and_await_agent(
                    agents.component,
                    agents.client_agent_id,
                    "get_global_value",
                    data_value!(),
                )
                .await?
                .into_typed::<u64>()?;
            Ok(if value == 1 {
                Ok(())
            } else {
                Err(format!("global value {value}"))
            })
        },
    )
    .await
}

#[test]
#[timeout("4m")]
async fn invocation_identity_rejects_changed_payload_and_scope_after_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("ScheduledInvocationServer", "request-conflict");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    let owned = target.clone();
    drop(executor);

    let pending_key = InvocationId(uuid::Uuid::new_v4());
    let complete_key = InvocationId(uuid::Uuid::new_v4());
    let raced_key = InvocationId(uuid::Uuid::new_v4());
    let deadline = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    let request = |key: &InvocationId, value, scope_card| AgentInvocation::AgentMethod {
        idempotency_key: *key,
        method_name: "inc_global_by".to_string(),
        allow_streams: false,
        input: data_value!(value).into_parts().1.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: callers::anonymous(),
        scope_card,
    };
    let changed_card = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![],
        lower_positive: vec![],
        lower_negative: vec![],
        upper_positive: vec![],
        upper_negative: vec![],
        expires_at: None,
    };
    for round in 0..2 {
        let executor = start(deps, &context).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
                .await?
                .into_typed::<u64>()?,
            if round == 0 { 0 } else { 23 }
        );
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let (left, right) = tokio::join!(
            worker.schedule_invocation(request(&raced_key, 31u64, None), deadline),
            worker.schedule_invocation(request(&raced_key, 37u64, None), deadline),
        );
        let conflict = match (left, right) {
            (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
            other => panic!("concurrent changed requests must accept exactly one: {other:?}"),
        };
        assert!(
            matches!(conflict, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
        );
        let receipt = worker
            .schedule_invocation(request(&pending_key, 17u64, None), deadline)
            .await?;
        assert_eq!(
            worker
                .schedule_invocation(
                    request(&pending_key, 17u64, None),
                    deadline + jiff::SignedDuration::from_hours(1)
                )
                .await?,
            receipt,
        );
        worker
            .clone()
            .invoke_and_await(request(&complete_key, 23u64, None))
            .await?;
        worker
            .clone()
            .invoke_and_await(request(&complete_key, 23u64, None))
            .await?;

        for key in [&pending_key, &complete_key] {
            for changed in [
                request(key, 999u64, None),
                request(
                    key,
                    if key == &pending_key { 17u64 } else { 23 },
                    Some(changed_card.clone()),
                ),
            ] {
                let error = worker
                    .clone()
                    .invoke(changed)
                    .await
                    .err()
                    .expect("changed request must be rejected");
                assert!(
                    matches!(error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:")),
                    "round {round}"
                );
            }
        }
        let error = worker
            .schedule_invocation(request(&pending_key, 999u64, None), deadline)
            .await
            .unwrap_err();
        assert!(
            matches!(error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
        );
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
                .await?
                .into_typed::<u64>()?,
            23
        );
        let entries = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        let mut pending_count = 0;
        let mut raced_count = 0;
        let mut started_count = 0;
        for entry in entries {
            match entry.entry {
                PublicOplogEntry::PendingAgentInvocation(parameters) => {
                    raced_count += usize::from(
                        matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == raced_key),
                    );
                    if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == pending_key)
                    {
                        pending_count += 1;
                        assert_eq!(
                            parameters.not_before.unwrap().to_millis(),
                            deadline.as_millisecond() as u64
                                + u64::from(
                                    !(deadline.subsec_nanosecond() as u32)
                                        .is_multiple_of(1_000_000)
                                )
                        );
                    }
                }
                PublicOplogEntry::AgentInvocationStarted(parameters) => {
                    if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == complete_key)
                    {
                        started_count += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(pending_count, 1);
        assert_eq!(raced_count, 1);
        assert_eq!(started_count, 1);
    }
    Ok(())
}

#[test]
#[timeout("4m")]
async fn grpc_schedule_commits_pending_without_loading_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("ScheduledInvocationServer", "grpc-scheduled");
    let target = executor.start_agent(&component.id, agent.clone()).await?;
    let owned = target.clone();
    unload_when_idle(&executor, &owned, SETTLE_TIMEOUT).await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
    let raw_key = IdempotencyKey::new("scheduled-key-not-a-uuid".to_string());
    let scope = executor.idempotency_scope().unwrap();
    assert!(matches!(scope, IdempotencyScope::Pair { .. }));
    let request_key = InvocationRequestKey::external(Some(scope.clone()), Some(&raw_key));
    let key = OwnedInvocationId::external(
        target.agent_id,
        fingerprint,
        "inc_global_by",
        Some(scope),
        Some(&raw_key),
    )
    .id();
    assert_ne!(key.to_string(), raw_key.value);
    let future = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);

    for round in 0..2 {
        if round == 1 {
            executor = executor.restart(Teardown::Drop).await?;
        }
        // A repair may change its proposed deadline, but cannot change the accepted input.
        for (at, value) in [
            (future, 101u64),
            (future + jiff::SignedDuration::from_hours(1), 101),
            (future + jiff::SignedDuration::from_hours(1), 999),
        ] {
            let mut request_start = executor
                .invocation(&component, "inc_global_by")
                .on_agent(&target)
                .mode(AgentInvocationMode::Schedule)
                .expect_fingerprint(fingerprint.0)
                .input(data_value!(value))?
                .build()?;
            request_start.idempotency_key = Some(raw_key.clone().into());
            request_start.request_key = Some(request_key.clone().into());
            request_start.schedule_at = Some(prost_types::Timestamp {
                seconds: at.as_second(),
                nanos: at.subsec_nanosecond() as u32 as i32,
            });
            let mut session = executor.open_unvalidated_session(request_start).await?;
            let mut accepted = false;
            let mut conflict = false;
            while let Some(response) = session.message().await? {
                match response.response {
                    Some(invocation_response::Response::Accepted(acceptance)) => {
                        assert_eq!(acceptance.idempotency_key, Some(key.into()));
                        assert_eq!(acceptance.callee_fingerprint, None);
                        accepted = true;
                    }
                    Some(invocation_response::Response::Rejected(error)) => {
                        assert_eq!(value, 999, "unchanged schedule was rejected: {error:?}");
                        assert_eq!(
                            error.reason,
                            InvocationRejectionReason::IdempotencyConflict as i32,
                        );
                        let worker_error: WorkerExecutorError = error
                            .worker_error
                            .expect("conflict must retain its worker error")
                            .try_into()
                            .map_err(anyhow::Error::msg)?;
                        assert!(
                            matches!(worker_error, WorkerExecutorError::InvalidRequest { details } if details.starts_with("IdempotencyConflict:"))
                        );
                        conflict = true;
                    }
                    Some(invocation_response::Response::Finished(completion)) => {
                        assert!(
                            matches!(
                                completion.outcome,
                                Some(invocation_session_completion::Outcome::Success(_))
                            ),
                            "schedule failed: {completion:?}"
                        );
                    }
                    _ => {}
                }
            }
            assert_eq!(accepted, value == 101);
            assert_eq!(conflict, value == 999);
            assert!(
                !executor.worker_is_loaded(&owned).await,
                "the schedule must not load the target"
            );
            drop(session);
        }
        let entries = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        assert!(!entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::PendingAgentInvocation(parameters)
                if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id.to_string() == raw_key.value)
        )), "the raw external seed must not become a persisted invocation or alias");
        let pending = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(parameters)
                if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == key) => Some(parameters),
            _ => None,
        })
        .collect::<Vec<_>>();
        assert_eq!(pending.len(), 1);
        let expected_millis = future.as_millisecond() as u64
            + u64::from(!(future.subsec_nanosecond() as u32).is_multiple_of(1_000_000));
        assert_eq!(pending[0].not_before.unwrap().to_millis(), expected_millis);
        let PublicAgentInvocation::AgentMethodInvocation(method) = &pending[0].invocation else {
            unreachable!()
        };
        assert_eq!(
            original_native_method_input(&method.function_input)?,
            data_value!(101u64).into_parts().1
        );
    }
    assert_eq!(
        executor.get_worker_metadata(&target).await?.fingerprint,
        fingerprint
    );
    let value = executor
        .invoke_and_await_agent(&component, &agent, "get_global_value", data_value!())
        .await?;
    assert_eq!(value.into_typed::<u64>()?, 0);
    let status = executor.attached_agent_status(&target.agent_id).await?;
    assert!(
        status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&key) && pending.not_before.is_some())
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn due_wake_runs_scheduled_invocation_on_unloaded_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server_name = "unloaded-due-wake";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller = agent_key!("ScheduledInvocationClient", "unloaded-due-wake-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let owned = target.clone();
    unload_when_idle(&executor, &owned, SETTLE_TIMEOUT).await?;

    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3);
    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "schedule_at",
            data_value!(
                server_name.to_string(),
                due.as_second() as u64,
                due.subsec_nanosecond() as u32
            ),
        )
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);

    // Only the wake can start the target: nothing invokes it until the scheduled work finished.
    let (key, finished) = poll_until(
        DUE_WAKE_TIMEOUT,
        WAKE_POLL_INTERVAL,
        "the due wake to run the scheduled invocation on the unloaded target",
        || async {
            let mut key = None;
            let mut not_before = None;
            let mut started_at = Vec::new();
            let mut started = 0;
            let mut finished = 0;
            let mut current = false;
            for entry in executor.get_oplog(&target, OplogIndex::INITIAL).await? {
                match entry.entry {
                    PublicOplogEntry::PendingAgentInvocation(parameters)
                        if parameters.not_before.is_some() =>
                    {
                        if let PublicAgentInvocation::AgentMethodInvocation(method) =
                            parameters.invocation
                        {
                            key = Some(method.invocation_id);
                            not_before = parameters.not_before;
                        }
                    }
                    PublicOplogEntry::AgentInvocationStarted(parameters) => {
                        current = matches!(&parameters.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if Some(&method.invocation_id) == key.as_ref());
                        if current {
                            started += 1;
                            started_at.push(parameters.timestamp);
                        }
                    }
                    PublicOplogEntry::AgentInvocationFinished(_) if current => {
                        finished += 1;
                        current = false;
                    }
                    _ => {}
                }
            }
            if finished > 0 {
                assert_eq!(started, 1);
                assert!(
                    started_at[0].to_millis() >= not_before.unwrap().to_millis(),
                    "the scheduled invocation must not start before its deadline"
                );
                return Ok(Ok((key.unwrap(), finished)));
            }
            Ok(Err(format!("{started} started, {finished} finished")))
        },
    )
    .await?;
    assert_eq!(finished, 1);
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .all(|pending| !pending.has_idempotency_key(&key))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        17
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn owner_load_restores_lost_invocation_wake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    /// Loses the first wake insert, as if the scheduling call failed between the pending
    /// commit and the wake insert.
    #[derive(Debug)]
    struct LoseFirstWake {
        inner: Arc<dyn SchedulerStorage + Send + Sync>,
        lost: Arc<AtomicBool>,
    }

    #[async_trait]
    impl SchedulerStorage for LoseFirstWake {
        async fn reschedule(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            due: jiff::Timestamp,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.reschedule(id, owner, due, now).await
        }

        async fn insert(
            &self,
            id: ScheduleId,
            due: jiff::Timestamp,
            shard: ShardId,
            action: &[u8],
        ) -> Result<(), SchedulerStorageError> {
            if matches!(
                deserialize::<ScheduledAction>(action).unwrap(),
                ScheduledAction::WakeInvocation { .. }
            ) && !self.lost.swap(true, Ordering::AcqRel)
            {
                return Ok(());
            }
            self.inner.insert(id, due, shard, action).await
        }

        async fn cancel(&self, id: &ScheduleId) -> Result<(), SchedulerStorageError> {
            self.inner.cancel(id).await
        }

        async fn get_action(
            &self,
            id: &ScheduleId,
        ) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
            self.inner.get_action(id).await
        }

        async fn replace_action(
            &self,
            id: &ScheduleId,
            expected: &[u8],
            action: &[u8],
            due: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.replace_action(id, expected, action, due).await
        }

        async fn claim_due(
            &self,
            now: jiff::Timestamp,
            assignment: &ShardAssignment,
            limit: u32,
            ttl: Duration,
        ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
            self.inner.claim_due(now, assignment, limit, ttl).await
        }

        async fn count_due(
            &self,
            now: jiff::Timestamp,
            assignment: &ShardAssignment,
        ) -> Result<u64, SchedulerStorageError> {
            self.inner.count_due(now, assignment).await
        }

        async fn extend_lease(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            until: jiff::Timestamp,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.extend_lease(id, owner, until, now).await
        }

        async fn ack(
            &self,
            id: &ScheduleId,
            owner: uuid::Uuid,
            now: jiff::Timestamp,
        ) -> Result<bool, SchedulerStorageError> {
            self.inner.ack(id, owner, now).await
        }
    }

    let context = TestContext::new(last_unique_id);
    let lost = Arc::new(AtomicBool::new(false));
    let overrides = TestExecutorOverrides {
        wrap_scheduler_storage: Some(Arc::new({
            let lost = lost.clone();
            move |inner| {
                Arc::new(LoseFirstWake {
                    inner,
                    lost: lost.clone(),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server_name = "lost-wake-target";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller = agent_key!("ScheduledInvocationClient", "lost-wake-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    executor.start_agent(&component.id, caller.clone()).await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(20);
    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "schedule_at",
            data_value!(server_name.to_string(), due.as_second() as u64, 0u32),
        )
        .await?;
    assert!(
        lost.load(Ordering::Acquire),
        "the first wake insert must be lost"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    // Loading the owner before the deadline is the only chance to restore the wake: nothing
    // invokes the target after this read.
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    assert!(
        jiff::Timestamp::now() < due,
        "the owner load must precede the scheduled deadline"
    );

    poll_until(
        RESTORED_WAKE_TIMEOUT,
        WAKE_POLL_INTERVAL,
        "the restored wake to run the scheduled invocation",
        || async {
            let mut scheduled = None;
            let mut started = 0;
            let mut finished = false;
            let mut current = false;
            for entry in executor.get_oplog(&target, OplogIndex::INITIAL).await? {
                match entry.entry {
                    PublicOplogEntry::PendingAgentInvocation(parameters)
                        if parameters.not_before.is_some() =>
                    {
                        if let PublicAgentInvocation::AgentMethodInvocation(method) =
                            parameters.invocation
                        {
                            scheduled = Some(method.invocation_id);
                        }
                    }
                    PublicOplogEntry::AgentInvocationStarted(parameters) => {
                        current = matches!(&parameters.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if Some(&method.invocation_id) == scheduled.as_ref());
                        started += usize::from(current);
                    }
                    PublicOplogEntry::AgentInvocationFinished(_) if current => finished = true,
                    _ => {}
                }
            }
            if finished {
                assert_eq!(started, 1, "the restored wake must run the invocation once");
                return Ok(Ok(()));
            }
            Ok(Err(format!("{started} started, finished: {finished}")))
        },
    )
    .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        17
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn local_schedule_rejects_recreated_cached_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "stale-local-schedule");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let original = executor.get_worker_metadata(&target).await?.fingerprint;
    executor.delete_worker(&target).await?;
    executor.start_agent(&component.id, server).await?;
    let successor = executor.get_worker_metadata(&target).await?.fingerprint;
    assert_ne!(original, successor);
    let owned = target.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let key = IdempotencyKey::new("stale-incarnation-schedule".to_string());
    let accepted_id = InvocationRequestKey::Internal(key.clone())
        .finalize(target.agent_id, original, "inc_global_by")
        .id();
    let result = worker
        .all()
        .rpc()
        .schedule_invocation(
            &owned,
            original,
            InvocationRequestKey::Internal(key.clone()),
            AgentInvocation::AgentMethod {
                idempotency_key: accepted_id,
                method_name: "inc_global_by".to_string(),
                allow_streams: false,
                input: data_value!(91u64).into_parts().1.try_into().unwrap(),
                invocation_context: InvocationContextStack::fresh(),
                caller: callers::anonymous(),
                scope_card: None,
            },
            jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
            &target.agent_id,
            &AuthCtx::System,
        )
        .await;
    let successor_pending = executor
        .attached_agent_status(&target.agent_id)
        .await?
        .pending_invocations
        .iter()
        .any(|pending| pending.has_idempotency_key(&accepted_id));
    assert!(
        result.is_err() && !successor_pending,
        "an exact-existing schedule for {original:?} must reject its cached successor {successor:?} without pending work; result={result:?}, successor_pending={successor_pending}"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn scheduled_cancellation_linearizes_with_invocation_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "schedule-start-race");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "schedule-race-owner"),
        )
        .await?;
    let owned = target.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let cancelled_key = InvocationId(uuid::Uuid::new_v4());
    let started_key = InvocationId(uuid::Uuid::new_v4());

    for (key, value, cancel_wins) in [(cancelled_key, 71u64, true), (started_key, 29u64, false)] {
        let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
        worker
            .schedule_invocation(
                AgentInvocation::AgentMethod {
                    idempotency_key: key,
                    method_name: "inc_global_by".to_string(),
                    allow_streams: false,
                    input: data_value!(value).into_parts().1.try_into().unwrap(),
                    invocation_context: InvocationContextStack::fresh(),
                    caller: callers::agent(
                        owner.agent_id,
                        AgentTypeName("ScheduledInvocationClient".to_string()),
                    ),
                    scope_card: None,
                },
                due,
            )
            .await?;
        assert_eq!(
            within(
                ARBITRATION_TIMEOUT,
                "reading the counter before the scheduled deadline",
                executor.invoke_and_await_agent(
                    &component,
                    &server,
                    "get_global_value",
                    data_value!(),
                ),
            )
            .await??
            .into_typed::<u64>()?,
            0,
            "the scheduled mutation must not execute before its deadline"
        );
        let status = executor.attached_agent_status(&target.agent_id).await?;
        let pending = status
            .pending_invocations
            .iter()
            .find(|pending| pending.has_idempotency_key(&key))
            .expect("the future invocation must remain pending");

        if cancel_wins {
            let (selected, release_selection) =
                executor.gate_next_oplog_read(&target.agent_id, pending.oplog_index);
            assert!(
                jiff::Timestamp::now() < due,
                "the selection gate must precede the deadline"
            );
            within(
                ARBITRATION_TIMEOUT,
                "selected invocation hydration",
                selected,
            )
            .await??;
            // Hydration has selected the pending item, but cancellation can still remove it.
            assert_eq!(
                within(
                    ARBITRATION_TIMEOUT,
                    "cancelling the selected invocation before Started",
                    worker.cancel_invocation(key),
                )
                .await??,
                CancelInvocationOutcome::Withdrawn
            );
            release_selection.send(()).unwrap();
        } else {
            let mut started = executor
                .gate_next_invocation_started_append(&target.agent_id)
                .await;
            assert!(
                jiff::Timestamp::now() < due,
                "the Started gate must precede the deadline"
            );
            assert!(
                executor.worker_is_loaded(&owned).await,
                "the due wake must start work on a resident target"
            );
            within(
                ARBITRATION_TIMEOUT,
                "the scheduled invocation's Started append",
                started.entered(),
            )
            .await?;
            let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
            let cancel = tokio::spawn({
                let worker = worker.clone();
                async move {
                    let mut cancellation = Box::pin(worker.cancel_invocation(key));
                    assert!(futures::poll!(&mut cancellation).is_pending());
                    blocked_tx.send(()).unwrap();
                    cancellation.await
                }
            });
            within(
                ARBITRATION_TIMEOUT,
                "cancellation to block behind Started",
                blocked_rx,
            )
            .await??;
            // The Started append holds the instance lock; cancellation has already tried it.
            drop(started);
            assert_ne!(
                within(
                    ARBITRATION_TIMEOUT,
                    "cancellation to finish after releasing Started",
                    cancel,
                )
                .await???,
                CancelInvocationOutcome::Withdrawn
            );
        }

        assert_eq!(
            within(
                ARBITRATION_TIMEOUT,
                "reading the counter after cancellation/start arbitration",
                executor.invoke_and_await_agent(
                    &component,
                    &server,
                    "get_global_value",
                    data_value!(),
                ),
            )
            .await??
            .into_typed::<u64>()?,
            if cancel_wins { 0 } else { 29 }
        );

        let entries = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        let mut current_key = None;
        let mut pairs = HashMap::<InvocationId, (usize, usize)>::new();
        for entry in entries {
            match entry.entry {
                PublicOplogEntry::AgentInvocationStarted(parameters) => {
                    current_key = match parameters.invocation {
                        PublicAgentInvocation::AgentMethodInvocation(method) => {
                            pairs.entry(method.invocation_id).or_default().0 += 1;
                            Some(method.invocation_id)
                        }
                        _ => None,
                    };
                }
                PublicOplogEntry::AgentInvocationFinished(_) => {
                    if let Some(key) = current_key.take() {
                        pairs.entry(key).or_default().1 += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            pairs.get(&cancelled_key).copied().unwrap_or_default(),
            (0, 0)
        );
        if !cancel_wins {
            assert_eq!(pairs.get(&started_key), Some(&(1, 1)));
        }
    }
    drop(worker);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn cancelled_schedule_retry_stays_cancelled_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 1;
            config.invocation_results.hydrated_cache_capacity = 0;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "cancelled-schedule-retry");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "cancelled-schedule-owner"),
        )
        .await?;
    let invocation = |key: &InvocationId, value: u64| AgentInvocation::AgentMethod {
        idempotency_key: *key,
        method_name: "inc_global_by".to_string(),
        allow_streams: false,
        input: data_value!(value).into_parts().1.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: callers::agent(
            owner.agent_id,
            AgentTypeName("ScheduledInvocationClient".to_string()),
        ),
        scope_card: None,
    };
    let owned = target.clone();
    let key = InvocationId(uuid::Uuid::new_v4());
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let receipt = worker
        .schedule_invocation(invocation(&key, 71), due)
        .await?;
    assert_eq!(
        worker.cancel_invocation(key).await?,
        CancelInvocationOutcome::Withdrawn
    );
    assert_eq!(
        worker
            .schedule_invocation(invocation(&key, 71), due)
            .await?,
        receipt
    );
    drop(worker);

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    // The read evicts the cancellation from the one-entry recent index. The retry must find it
    // through the persisted index or oplog, not just a resident cancellation cache.
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    assert_eq!(
        worker
            .schedule_invocation(invocation(&key, 71), due)
            .await?,
        receipt
    );
    assert_eq!(
        worker.lookup_invocation_result(&key).await?,
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
    );
    let fresh_key = InvocationId(uuid::Uuid::new_v4());
    worker
        .schedule_invocation(invocation(&fresh_key, 29), due)
        .await?;
    let result = poll_until(
        SCHEDULED_RESULT_TIMEOUT,
        RESULT_POLL_INTERVAL,
        "the result of the fresh scheduled invocation",
        || async {
            Ok(match worker.lookup_invocation_result(&fresh_key).await? {
                LookupResult::Complete(result) => Ok(result),
                other => Err(format!("{other:?}")),
            })
        },
    )
    .await??;
    assert!(jiff::Timestamp::now() >= due);
    assert_eq!(
        worker
            .schedule_invocation(invocation(&key, 71), due)
            .await?,
        receipt
    );
    // A redundant cancellation must not replace a completed invocation's result.
    worker.cancel_invocation(fresh_key).await?;
    assert_eq!(
        worker.lookup_invocation_result(&fresh_key).await?,
        LookupResult::Complete(Ok(result))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        29
    );
    let history = executor.stored_oplog(&target.agent_id).await;
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(entry,
        OplogEntry::PendingAgentInvocation { invocation_id, .. } if invocation_id == &key))
            .count(),
        1
    );
    assert!(!history.iter().any(|entry| matches!(entry,
        OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == &key)));
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(entry,
        OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == &fresh_key))
            .count(),
        1
    );
    drop(worker);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn scheduled_cancellation_by_another_agent_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // Without management permission, only the recorded starter may cancel.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new(|| {
                Arc::new(crate::invocation_reads::HandleManagementAuth::new(
                    Arc::new(AtomicBool::new(false)),
                ))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server = agent_key!("ScheduledInvocationServer", "wrong-canceller");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let owner = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "wrong-canceller-owner"),
        )
        .await?;
    let other = executor
        .start_agent(
            &component.id,
            agent_key!("ScheduledInvocationClient", "wrong-canceller-other"),
        )
        .await?;
    let owned = target.clone();
    let key = InvocationId(uuid::Uuid::new_v4());
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    worker
        .schedule_invocation(
            AgentInvocation::AgentMethod {
                idempotency_key: key,
                method_name: "inc_global_by".to_string(),
                input: data_value!(37u64).into_parts().1.try_into().unwrap(),
                allow_streams: false,
                invocation_context: InvocationContextStack::fresh(),
                caller: callers::agent(
                    owner.agent_id,
                    AgentTypeName("ScheduledInvocationClient".to_string()),
                ),
                scope_card: None,
            },
            due,
        )
        .await?;

    // Another agent knows the invocation's ID, but it is not the recorded immediate caller and
    // has no management permission.
    let refused = crate::invocation_reads::handle_operation(
        &executor,
        &target,
        &other.agent_id,
        key,
        InvocationHandleOperation::Cancel,
    )
    .await?;
    assert!(
        matches!(
            &refused,
            invocation_handle_response::Result::Failure(error)
                if matches!(
                    error.error,
                    Some(worker_execution_error::Error::PermissionDenied(_))
                )
        ),
        "{refused:?}"
    );

    // The call completes with a successful result: it was not cancelled.
    poll_until(
        SCHEDULED_RESULT_TIMEOUT,
        RESULT_POLL_INTERVAL,
        "the result of the scheduled invocation",
        || async {
            Ok(match worker.lookup_invocation_result(&key).await? {
                LookupResult::Complete(result) => Ok(result),
                other => Err(format!("{other:?}")),
            })
        },
    )
    .await??;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        37
    );
    drop(worker);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn guest_schedule_cancellation_survives_restart_and_stale_wakes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let server_name = "guest-schedule-cancellation";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller = agent_key!("ScheduledInvocationClient", "schedule-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
    let owned = target.clone();
    unload_when_idle(&executor, &owned, SETTLE_TIMEOUT).await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "schedule_at",
            data_value!(server_name.to_string(), due.as_second() as u64, 0u32),
        )
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    let status = executor.attached_agent_status(&target.agent_id).await?;
    let scheduled = status
        .pending_invocations
        .iter()
        .filter(|pending| pending.not_before.is_some())
        .collect::<Vec<_>>();
    assert_eq!(scheduled.len(), 1);
    let key = *scheduled[0].idempotency_key().unwrap();
    assert_eq!(
        scheduled[0].not_before.unwrap().to_millis(),
        due.as_second() as u64 * 1000
    );
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
    let receipt = ScheduleId::for_invocation(fingerprint, &key);
    drop(status);

    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "cancel_scheduled", data_value!())
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .all(|pending| !pending.has_idempotency_key(&key))
    );
    // A wake already fetched before cancellation cannot restore the removed payload.
    {
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let activator = worker.all().worker_activator();
        for _ in 0..2 {
            assert!(
                !activator
                    .enqueue_exact_existing(
                        &owned,
                        fingerprint,
                        ExactExistingDelivery::WakeInvocation(key),
                    )
                    .await?
            );
        }
    }
    assert!(!executor.worker_is_loaded(&owned).await);

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    executor.delete_worker(&target).await?;

    // Completed caller replay must not look up or recreate the deleted schedule recipient.
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "get_global_value", data_value!())
        .await?;
    assert!(executor.get_worker_metadata(&target).await.is_err());
    executor.start_agent(&component.id, server.clone()).await?;
    let successor = executor.get_worker_metadata(&target).await?.fingerprint;
    assert_ne!(successor, fingerprint);
    // The successor's invocations get IDs derived from its own fingerprint, so the same request
    // key gives it another ID, and the old ID names nothing there: a cancel through it is not
    // found and leaves the successor's schedule alone.
    let request_key = InvocationRequestKey::Internal(IdempotencyKey::fresh());
    let derived = |fingerprint| {
        request_key
            .finalize(target.agent_id, fingerprint, "inc_global_by")
            .id()
    };
    let successor_key = derived(successor);
    assert_ne!(successor_key, derived(fingerprint));
    {
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let successor_receipt = worker
            .schedule_invocation(
                AgentInvocation::AgentMethod {
                    idempotency_key: successor_key,
                    method_name: "inc_global_by".to_string(),
                    allow_streams: false,
                    input: data_value!(91u64).into_parts().1.try_into().unwrap(),
                    invocation_context: InvocationContextStack::fresh(),
                    caller: callers::agent(caller_id.agent_id, caller.agent_type.clone()),
                    scope_card: None,
                },
                due,
            )
            .await?;
        assert_ne!(successor_receipt, receipt);
    }
    let stale = crate::invocation_reads::handle_operation(
        &executor,
        &target,
        &caller_id.agent_id,
        key,
        InvocationHandleOperation::Cancel,
    )
    .await?;
    assert!(
        matches!(
            &stale,
            invocation_handle_response::Result::Success(success)
                if matches!(
                    success.result,
                    Some(invocation_handle_success::Result::NotFound(_))
                )
        ),
        "{stale:?}"
    );
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&successor_key))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    Ok(())
}
