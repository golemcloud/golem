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

//! The Go SDK's saga helpers: a committed transaction runs only its forward
//! steps, while a failing one rolls back — running the compensation of every step
//! that had already succeeded. The agent records each step and compensation as it
//! runs, so the recorded order is the assertion.

use super::go_agent;
use crate::Tracing;
use crate::agent::keyed_agent_id;
use golem_common::model::oplog::payload::{
    HostRequestGolemRetryNextDelay, HostResponseGolemRetryNextDelay,
};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::retry_policy::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_common::schema::FromSchema;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashMap;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// The host function that asks the retry policy for the delay before the next attempt.
const NEXT_RETRY_DELAY: &str = "golem::api::retry::next_retry_delay";
/// The host function of the durable timer that a retry waits on.
const WAIT_UNTIL: &str = "clocks::monotonic-clock::wait-until";
/// The retries that the bounded saga policy allows after the first attempt.
const MAX_RETRIES: u32 = 2;
/// The attempts of the saga under the bounded policy: the first one and every retry.
const ATTEMPTS: u32 = MAX_RETRIES + 1;

/// The result of `exhaustRetries` in the `SagaAgent`.
#[derive(Debug, FromSchema)]
#[schema(rename_all = "camelCase")]
struct RetryOutcome {
    attempts: u32,
    compensations: u32,
    exhausted: bool,
    rolled_back_fully: bool,
    policy_error: bool,
    error: String,
    elapsed_nanos: u64,
}

/// A policy that retries the `saga` verb of the agent at `noun_uri` [`MAX_RETRIES`] times,
/// `delay` apart, and a lower-priority policy that never retries any other saga.
fn bounded_saga_policies(noun_uri: &str, delay: Duration) -> Vec<NamedRetryPolicy> {
    vec![
        NamedRetryPolicy {
            name: "bounded-saga".to_string(),
            priority: 100,
            predicate: Predicate::And(
                Box::new(Predicate::PropEq {
                    property: "verb".to_string(),
                    value: PredicateValue::Text("saga".to_string()),
                }),
                Box::new(Predicate::PropMatches {
                    property: "noun-uri".to_string(),
                    pattern: noun_uri.to_string(),
                }),
            ),
            policy: RetryPolicy::CountBox {
                max_retries: MAX_RETRIES,
                inner: Box::new(RetryPolicy::Periodic(delay)),
            },
        },
        NamedRetryPolicy {
            name: "unmatched-saga-must-not-retry".to_string(),
            priority: 0,
            predicate: Predicate::True,
            policy: RetryPolicy::Never,
        },
    ]
}

/// Asserts that between the `End` of one retry decision at `end_index` and the next decision
/// at `next_index`, a durable timer starts, ends and has its completion delivered.
fn assert_retry_waits_for_durable_timer(
    oplog: &[PublicOplogEntryWithIndex],
    end_index: OplogIndex,
    next_index: OplogIndex,
) {
    assert!(
        oplog.iter().any(|entry| {
            entry.oplog_index > end_index
                && entry.oplog_index < next_index
                && matches!(&entry.entry, PublicOplogEntry::Start(wait)
                    if wait.function_name == WAIT_UNTIL)
                && oplog.iter().any(|terminal| {
                    terminal.oplog_index < next_index
                        && matches!(&terminal.entry, PublicOplogEntry::End(end)
                            if end.start_index == entry.oplog_index)
                })
                && oplog.iter().any(|delivered| {
                    delivered.oplog_index < next_index
                        && matches!(&delivered.entry, PublicOplogEntry::CompletionDelivered(done)
                            if done.start_index == entry.oplog_index)
                })
        }),
        "retry must wait for a durable timer completion before the next attempt"
    );
}

/// All steps succeed: the transaction commits and no compensation runs.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_transaction_commits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let saga = go_agent(&test, "SagaAgent", "go-saga-ok", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let outcome = executor
        .invoke_and_await_typed::<String>(&component, &saga.key, "run", data_value!(false))
        .await?;
    let recorded = executor
        .invoke_and_await_typed::<Vec<String>>(&component, &saga.key, "log", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&saga.id).await?;
    drop(executor);

    assert_eq!(outcome, "committed");
    assert_eq!(recorded, vec!["charge".to_string(), "ship".to_string()]);
    Ok(())
}

/// A later step fails: the transaction rolls back, running the compensation of
/// the step that had already succeeded (charge → refund). The failed step is not
/// compensated, since it never took effect.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_transaction_rolls_back_with_compensation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let saga = go_agent(&test, "SagaAgent", "go-saga-fail", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let outcome = executor
        .invoke_and_await_typed::<String>(&component, &saga.key, "run", data_value!(true))
        .await?;
    let recorded = executor
        .invoke_and_await_typed::<Vec<String>>(&component, &saga.key, "log", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&saga.id).await?;
    drop(executor);

    assert_eq!(outcome, "rolled-back");
    assert_eq!(
        recorded,
        vec![
            "charge".to_string(),
            "ship".to_string(),
            "refund".to_string()
        ]
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_infallible_saga_exhausts_after_durable_waits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let saga_key = agent_key!("SagaAgent", "go-saga-exhaustion");
    let saga_agent = keyed_agent_id(context.default_environment_id, &saga_key);
    let noun_uri = format!(
        "urn:agent:{}/{}",
        saga_agent.environment_id, saga_agent.agent_id
    );
    let delay = Duration::from_millis(50);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(bounded_saga_policies(&noun_uri, delay)),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_go)
        .store()
        .await?;
    let test = ExecutorTest {
        context,
        executor,
        component,
    };
    let saga = go_agent(&test, "SagaAgent", "go-saga-exhaustion", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let outcome = executor
        .invoke_and_await_typed::<RetryOutcome>(
            &component,
            &saga.key,
            "exhaustRetries",
            data_value!(),
        )
        .await?;
    assert_eq!(outcome.attempts, ATTEMPTS);
    assert_eq!(outcome.compensations, ATTEMPTS);
    assert!(outcome.exhausted && outcome.rolled_back_fully);
    assert!(!outcome.policy_error);
    assert_eq!(outcome.error, "retryable saga failure");
    assert!(outcome.elapsed_nanos >= MAX_RETRIES as u64 * delay.as_nanos() as u64);
    let recorded = executor
        .invoke_and_await_typed::<Vec<String>>(&component, &saga.key, "log", data_value!())
        .await?;
    assert_eq!(
        recorded,
        ["attempt", "compensate"].repeat(ATTEMPTS as usize)
    );

    let oplog = executor.get_oplog(&saga.id, OplogIndex::INITIAL).await?;
    let decisions = oplog.starts_of(NEXT_RETRY_DELAY);
    assert_eq!(decisions.len(), ATTEMPTS as usize);
    let mut state = Vec::new();
    for (attempt, decision) in decisions.iter().enumerate() {
        let PublicOplogEntry::Start(start) = &decision.entry else {
            unreachable!("starts_of selects Start entries")
        };
        let request = HostRequestGolemRetryNextDelay::from_value(
            start.request.as_ref().expect("retry request").value(),
        )?;
        assert_eq!(request.verb, "saga");
        assert_eq!(request.noun_uri, noun_uri);
        assert_eq!(request.state, state);
        let call = oplog.call(decision.oplog_index);
        let end = call.ends.first().expect("durable retry decision completed");
        let end_index = end.oplog_index;
        let PublicOplogEntry::End(end) = &end.entry else {
            unreachable!("CallRecord::ends holds only End entries")
        };
        let response = HostResponseGolemRetryNextDelay::from_value(
            end.response.as_ref().expect("retry response").value(),
        )?;
        let (next_state, next_delay) = response.result.expect("valid retry policy");
        assert_eq!(
            next_delay,
            (attempt < MAX_RETRIES as usize).then_some(delay.as_nanos() as u64)
        );
        state = next_state;

        if let Some(next) = decisions.get(attempt + 1) {
            assert_retry_waits_for_durable_timer(&oplog, end_index, next.oplog_index);
        }
    }
    Ok(())
}
