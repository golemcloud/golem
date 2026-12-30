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

//! The Go SDK's logging against the real host: slog, the standard log package
//! and `logging.Log` reach the oplog as log entries with their levels.

use super::go_agent;
use crate::Tracing;
use golem_common::data_value;
use golem_common::model::AgentStatus;
use golem_common::model::account::AccountId;
use golem_common::model::card::{CardId, ScopeCard, parse_polymorphic_permission};
use golem_common::model::oplog::{LogLevel, OplogIndex, PublicOplogEntry};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies,
    callers, start,
};
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// A guest log record as the oplog keeps it.
#[derive(Debug)]
struct LogRecord {
    level: LogLevel,
    context: String,
    message: String,
}

/// Each record lands as one oplog log entry at its level; a record below the
/// default Info level is not emitted, and slog attributes follow the message.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_log_records_reach_the_oplog_with_their_levels(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-log-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    executor
        .invoke_and_await_agent(&component, &logger.key, "emit", data_value!("x1"))
        .await?;

    let oplog = executor.get_oplog(&logger.id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&logger.id).await?;
    drop(executor);

    let records: Vec<LogRecord> = oplog
        .iter()
        .filter_map(|e| match &e.entry {
            PublicOplogEntry::Log(log)
                if log.level != LogLevel::Stdout && log.level != LogLevel::Stderr =>
            {
                Some(LogRecord {
                    level: log.level,
                    context: log.context.clone(),
                    message: log.message.clone(),
                })
            }
            _ => None,
        })
        .collect();
    let find = |message: &str| {
        records
            .iter()
            .find(|record| record.message == message)
            .unwrap_or_else(|| panic!("no log record {message:?} in {records:?}"))
    };

    assert_eq!(find("info x1 n=1").level, LogLevel::Info);
    assert_eq!(find("warn x1").level, LogLevel::Warn);
    assert_eq!(find("error x1").level, LogLevel::Error);
    assert_eq!(find("stdlog x1").level, LogLevel::Info);
    let trace = find("trace x1");
    assert_eq!(
        (trace.level, trace.context.as_str()),
        (LogLevel::Trace, "raw")
    );
    let critical = find("critical x1");
    assert_eq!(
        (critical.level, critical.context.as_str()),
        (LogLevel::Critical, "raw")
    );
    assert!(
        !records.iter().any(|record| record.message == "debug x1"),
        "a debug record is below the default level: {records:?}"
    );
    Ok(())
}

/// A timer-only wake must keep the receiving invocation alive until the
/// original task can arm its first clock wait and deliver the timer.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_timer_only_wakeup_keeps_the_receiving_invocation_alive(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-timer-wake", HashMap::new()).await?;
    test.executor
        .invoke_and_await_agent(&test.component, &logger.key, "park-timer", data_value!())
        .await?;
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    let received = test
        .executor
        .invoke_and_await_agent(&test.component, &logger.key, "wait-timer", data_value!())
        .await?
        .into_typed::<bool>()?;

    assert!(
        received,
        "the later invocation must receive the timer value"
    );
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    Ok(())
}

/// A timer callback remains live after its handler returns without a child
/// goroutine to keep the component task open.
#[test]
#[timeout("2m")]
async fn go_timer_callback_outlives_its_handler(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let logger = go_agent(&test, "LogAgent", "timer-callback", HashMap::new()).await?;
    test.executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "start-timer-callback",
            data_value!(),
        )
        .await?;
    let result = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "wait-timer-callback",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, vec!["timer-fired".to_string()]);
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn go_package_timer_completes_the_first_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let logger = go_agent(
        &test,
        "LogAgent",
        "package-timer",
        HashMap::from([("GOLEM_TEST_PACKAGE_TIMER".to_string(), "1".to_string())]),
    )
    .await?;
    let result = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "wait-package-timer",
            data_value!(),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(result, "the package timer must deliver its timestamp");
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    Ok(())
}

/// Once the awakened sibling exits without an acknowledgment, no task can
/// satisfy the receive. The waiting invocation must fail rather than stay idle.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_missing_result_is_rechecked_after_the_last_sibling_exits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-missing-ack", HashMap::new()).await?;
    test.executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "park-without-ack",
            data_value!(),
        )
        .await?;
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    let result = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "wake-without-ack",
            data_value!(),
        )
        .await;

    // The executor exposes the missing guest result through the trap message.
    assert_worker_error!(
        result.expect_err("the sibling exits without sending an acknowledgment"),
        WorkerExecutorError::InvocationFailed { error, .. }
            if error.message().contains("failed to produce a result")
    );
    Ok(())
}

/// A stopped timer cannot keep an invocation alive through an obsolete host
/// clock wait when no goroutine can produce the result.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_stopped_timer_does_not_defer_missing_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-stopped-timer", HashMap::new()).await?;
    let gate_index = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "create-stop-gate",
            data_value!(),
        )
        .await?
        .into_typed::<i64>()?;

    let invocation = test.executor.spawn_invoke_and_await(
        &test.component,
        &logger.key,
        "stop-timer-without-result",
        data_value!(),
    );
    test.executor
        .wait_for_committed_oplog(
            &logger.id,
            GATE_TIMEOUT,
            "the host wait for the callback timer",
            |entries| {
                entries.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(start)
                            if start.function_name.ends_with("monotonic-clock::wait-until")
                    )
                })
            },
        )
        .await?;
    let promise = test
        .executor
        .promise_id(&logger.id, OplogIndex::from_u64(gate_index as u64))
        .await?;
    test.executor
        .complete_promise(
            &test.executor.context.default_environment_id,
            &promise,
            b"\"stop\"".to_vec(),
        )
        .await?;
    let result = invocation.await?;

    // The executor exposes the missing guest result through the trap message.
    assert_worker_error!(
        result.expect_err("the stopped timer cannot close the awaited channel"),
        WorkerExecutorError::InvocationFailed { error, .. }
            if error.message().contains("failed to produce a result")
    );
    Ok(())
}

/// A sibling can stop the last timer after its owner has armed a host wait.
/// The owner must be rechecked even though it was timer-backed at its last idle.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_sibling_stopping_the_last_timer_rechecks_missing_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-sibling-stops-timer", HashMap::new()).await?;
    let gate_index = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "create-stop-gate",
            data_value!(),
        )
        .await?
        .into_typed::<i64>()?;
    test.executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "park-timer-stopper",
            data_value!(),
        )
        .await?;
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    let invocation = test.executor.spawn_invoke_and_await(
        &test.component,
        &logger.key,
        "wait-stopped-timer",
        data_value!(),
    );
    test.executor
        .wait_for_committed_oplog(
            &logger.id,
            GATE_TIMEOUT,
            "the host wait before the sibling stops its timer",
            |entries| {
                entries.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(start)
                            if start.function_name.ends_with("monotonic-clock::wait-until")
                    )
                })
            },
        )
        .await?;
    let promise = test
        .executor
        .promise_id(&logger.id, OplogIndex::from_u64(gate_index as u64))
        .await?;
    test.executor
        .complete_promise(
            &test.executor.context.default_environment_id,
            &promise,
            b"\"stop\"".to_vec(),
        )
        .await?;
    let result = invocation.await?;

    // The executor exposes the missing guest result through the trap message.
    assert_worker_error!(
        result.expect_err("the sibling stopped the only timer that could produce a result"),
        WorkerExecutorError::InvocationFailed { error, .. }
            if error.message().contains("failed to produce a result")
    );
    Ok(())
}

/// A guest-only waiter permits exact idle and a later serial invocation can
/// wake it without an all-goroutines-asleep panic.
#[test]
#[timeout("2m")]
async fn go_parked_goroutine_permits_idle_and_serial_wake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-task-idle", HashMap::new()).await?;
    let before = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &logger.key,
            "park",
            data_value!("go-idle-peer"),
        )
        .await?
        .into_typed::<String>()?;

    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    let after = test
        .executor
        .invoke_and_await_agent(&test.component, &logger.key, "wake", data_value!())
        .await?
        .into_typed::<Vec<String>>()?;

    assert_eq!(
        after,
        vec![before; 4],
        "the serial invocation must wake and join the parked goroutine"
    );
    Ok(())
}

/// A goroutine parked on a guest channel must retain its starting invocation
/// when another invocation wakes it after the first result.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_parked_goroutine_retains_invocation_attribution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_go)
        .grant(
            "LogAgent",
            [parse_polymorphic_permission("card(*) @ * : inspect : *")?],
        )
        .store()
        .await?;
    let test = ExecutorTest {
        context,
        executor,
        component,
    };
    let logger = go_agent(&test, "LogAgent", "go-task-attribution", HashMap::new()).await?;
    let alice = AccountId::new();
    let bob = AccountId::new();
    let scope = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![CardId::new()],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };
    let before = test
        .executor
        .invoke_and_await_agent_with_scope_card(
            &test.component,
            &logger.key,
            callers::account(alice),
            &scope,
            "park",
            data_value!("go-attribution-peer"),
        )
        .await?
        .into_typed::<String>()?;
    test.executor
        .wait_for_status(&logger.id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    let after = test
        .executor
        .invoke_and_await_agent_with_scope_card(
            &test.component,
            &logger.key,
            callers::account(bob),
            &ScopeCard {
                scope_card_id: CardId::new(),
                ..scope
            },
            "wake",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;

    assert!(before.contains(&alice.to_string()), "{before}");
    assert_eq!(
        after,
        vec![before; 4],
        "the resumed goroutine, its child, timer callback and iterator must call out as Alice, not Bob"
    );
    let oplog = test
        .executor
        .get_oplog(&logger.id, OplogIndex::INITIAL)
        .await?;
    let authority: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log)
                if log.context == "park-authority" || log.context == "wake-authority" =>
            {
                Some((log.context.as_str(), log.message.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        authority,
        vec![
            ("park-authority", "1"),
            ("wake-authority", "1"),
            ("park-authority", "0")
        ],
        "a settled child must not borrow the waking invocation's scope card"
    );
    Ok(())
}
