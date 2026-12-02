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

//! HTTP calls made by Go transaction steps.

use super::{GoAgent, go_agent};
use crate::Tracing;
use crate::transactions::SagaPeer;
use golem_common::data_value;
use golem_common::model::IdempotencyKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl};
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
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

/// The host function of an outbound HTTP call.
const HTTP_SEND: &str = "http::client::send";
/// The peer events of a saga whose second step fails, in order.
const ROLLED_BACK_EFFECTS: [&str; 4] = ["step-1", "step-2", "undo-step-2", "undo-step-1"];
/// The HTTP sends that complete before the peer holds `undo-step-1`.
const COMPLETED_AT_HOLD: usize = 3;
/// The HTTP sends of the whole saga: the repair reuses the `Start` of the held one.
const SAGA_SENDS: usize = 4;

/// A fallible transaction whose two steps each make an outbound HTTP call.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_transaction_with_outgoing_http(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;

    let peer = SagaPeer::start("").await;

    let http = go_agent(
        &test,
        "HttpAgent",
        "go-transaction-http-1",
        HashMap::from([("PORT".to_string(), peer.port.to_string())]),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let body = executor
        .invoke_and_await_typed::<String>(
            &component,
            &http.key,
            "transaction-callback",
            data_value!("step"),
        )
        .await?;

    executor.check_oplog_is_queryable(&http.id).await?;
    drop(executor);

    assert_eq!(body, "step-1,step-2");
    let effects = peer.effects.lock().unwrap().clone();
    assert_eq!(
        effects.iter().map(|(e, _)| e.as_str()).collect::<Vec<_>>(),
        ["step-1", "step-2"]
    );
    assert_eq!(*peer.attempts.lock().unwrap(), effects);
    assert_ne!(effects[0].1, effects[1].1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn go_http_compensation_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let peer = SagaPeer::start("undo-step-1").await;
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let http = go_agent(
        &test,
        "HttpAgent",
        "go-http-compensation-owner-loss",
        HashMap::from([
            ("PORT".to_string(), peer.port.to_string()),
            ("SAGA_FAIL".to_string(), "true".to_string()),
        ]),
    )
    .await?;
    let ExecutorTest {
        context,
        executor,
        component,
    } = test;
    let key = IdempotencyKey::fresh();

    hold_at_compensation(executor, &component, &http, &key, &peer).await?;

    let executor = start(deps, &context).await?;
    recover_after_restart(&executor, &component, &http, &key, &peer).await
}

/// Runs the saga until the peer holds `undo-step-1`, checks the effects and the HTTP
/// checkpoint at the hold, then aborts the invocation, releases the executor and lets the
/// peer answer.
async fn hold_at_compensation(
    executor: TestWorkerExecutor,
    component: &ComponentDto,
    http: &GoAgent,
    key: &IdempotencyKey,
    peer: &SagaPeer,
) -> anyhow::Result<()> {
    let mut invocation = executor.spawn_invoke_and_await_with_key(
        component,
        &http.key,
        key,
        "transaction-callback",
        data_value!("step"),
    );
    tokio::select! {
        _ = peer.held.notified() => {}
        result = &mut invocation => panic!("saga finished before the compensation hold: {result:?}; attempts: {:?}", peer.attempts.lock().unwrap()),
        _ = tokio::time::sleep(SETTLE_TIMEOUT) => panic!("saga did not reach the compensation hold within 30s; attempts: {:?}", peer.attempts.lock().unwrap()),
    }
    assert_eq!(
        peer.effects
            .lock()
            .unwrap()
            .iter()
            .map(|(e, _)| e.clone())
            .collect::<Vec<_>>(),
        ROLLED_BACK_EFFECTS
    );
    SagaPeer::assert_checkpoint(
        &executor.get_oplog(&http.id, OplogIndex::INITIAL).await?,
        COMPLETED_AT_HOLD,
    );
    invocation.abort();
    let _ = invocation.await;
    executor.release().await?;
    peer.release.notify_one();
    Ok(())
}

/// Repeats the invocation under the same key on the restarted executor: the saga finishes
/// its rollback, the peer sees each effect once, and every `Start` has a terminal before the
/// invocation finishes.
async fn recover_after_restart(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    http: &GoAgent,
    key: &IdempotencyKey,
    peer: &SagaPeer,
) -> anyhow::Result<()> {
    let result = executor
        .invoke_and_await_typed_with_key::<String>(
            component,
            &http.key,
            key,
            "transaction-callback",
            data_value!("step"),
        )
        .await?;
    assert_eq!(result, "rolled-back");
    peer.assert_recovered(&ROLLED_BACK_EFFECTS, "undo-step-1");
    let oplog = executor.get_oplog(&http.id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.starts_of(HTTP_SEND).len(),
        SAGA_SENDS,
        "repair must reuse the interrupted HTTP Start"
    );
    callback_settled_once(&oplog).check();
    executor.check_oplog_is_queryable(&http.id).await?;
    Ok(())
}

fn is_callback_finished(entry: &PublicOplogEntry) -> bool {
    matches!(entry, PublicOplogEntry::AgentInvocationFinished(done)
        if done.method_name.as_deref() == Some("transaction-callback"))
}

/// The repaired `transaction-callback` invocation finishes once, and every `Start` comes before
/// its `AgentInvocationFinished` and has an `End` or `Cancelled`.
fn callback_settled_once(oplog: &[PublicOplogEntryWithIndex]) -> OplogRules<'_> {
    let rules = OplogRules::of(oplog)
        .count(
            "transaction-callback AgentInvocationFinished",
            Count::exactly(1),
            is_callback_finished,
        )
        .calls(Calls::all())
        .each_has(Terminals::at_least(1));
    match oplog.first_index_of(is_callback_finished) {
        Some(finished) => rules.calls(Calls::all()).each_before(finished),
        None => rules,
    }
}
