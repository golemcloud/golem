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
use golem_common::model::oplog::{LogLevel, OplogIndex, PublicOplogEntry};
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies, callers,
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
        .into_typed::<String>()?;

    assert_eq!(
        after, before,
        "the serial invocation must wake and join the parked goroutine"
    );
    Ok(())
}

/// A goroutine parked on a guest channel must retain its starting invocation
/// when another invocation wakes it after the first result.
#[test]
#[ignore = "Go S2: a parked goroutine resumes on the waking export's task and borrows its caller; keep Go agents serial until the async runtime preserves task ownership"]
#[tracing::instrument]
#[timeout("2m")]
async fn go_parked_goroutine_retains_invocation_attribution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let logger = go_agent(&test, "LogAgent", "go-task-attribution", HashMap::new()).await?;
    let alice = AccountId::new();
    let bob = AccountId::new();
    let before = test
        .executor
        .invoke_and_await_agent_as_caller(
            &test.component,
            &logger.key,
            callers::account(alice),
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
        .invoke_and_await_agent_as_caller(
            &test.component,
            &logger.key,
            callers::account(bob),
            "wake",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;

    assert!(before.contains(&alice.to_string()), "{before}");
    assert_eq!(
        after, before,
        "the resumed goroutine must call out as Alice, not Bob"
    );
    Ok(())
}
