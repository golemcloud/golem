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

//! Runtime tests for the Go SDK, driven through the `agent-sdk-go` guest (built
//! by `test-components/build-components.sh go`). This is the foundational suite —
//! more scenarios (durability/replay, RPC, config, …) build on this wiring.

pub mod blobstore;
pub mod concurrency;
pub mod config;
pub mod custom_durability_concurrency;
pub mod durability;
pub mod failed_update;
pub mod http;
pub mod invocation;
pub mod keyvalue;
pub mod logging;
pub mod permissions;
pub mod promise;
pub mod rdbms;
pub mod retry;
pub mod revert;
pub mod rich_types;
pub mod rpc;
pub mod schedule;
pub mod snapshot;
pub mod transaction_http;
pub mod transactions;
pub mod websocket;

use crate::Tracing;
use golem_common::model::IdempotencyKey;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::OplogIndex;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestWorkerExecutor,
    WorkerExecutorTestDependencies,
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

/// A started agent of the `agent_sdk_go` component: the key to invoke it with and its ID.
pub(crate) struct GoAgent {
    pub key: ParsedAgentKey,
    pub id: OwnedAgentId,
}

/// Starts the agent of `agent_type` whose single constructor parameter is `name`, with the
/// environment variables `env` and no agent config.
pub(crate) async fn go_agent(
    test: &ExecutorTest,
    agent_type: &str,
    name: &str,
    env: HashMap<String, String>,
) -> anyhow::Result<GoAgent> {
    let key = agent_key!(agent_type, name);
    let id = test
        .executor
        .start_agent_with(&test.component.id, key.clone(), env, Vec::new())
        .await?;
    Ok(GoAgent { key, id })
}

/// A `PromiseAgent` and the oplog index of the promise its `create` returned, which addresses
/// the promise for completion.
pub(crate) struct PromiseTarget {
    pub agent: GoAgent,
    pub oplog_idx: i64,
}

/// Starts the `PromiseAgent` named `name` and creates its promise.
pub(crate) async fn create_promise(
    test: &ExecutorTest,
    name: &str,
) -> anyhow::Result<PromiseTarget> {
    let agent = go_agent(test, "PromiseAgent", name, HashMap::new()).await?;
    let oplog_idx = test
        .executor
        .invoke_and_await_typed::<i64>(&test.component, &agent.key, "create", data_value!())
        .await?;
    Ok(PromiseTarget { agent, oplog_idx })
}

impl PromiseTarget {
    /// Completes the promise with the JSON string `"approved"`, which the Go wrapper decodes
    /// for a string `T`.
    pub(crate) async fn approve(&self, executor: &TestWorkerExecutor) -> anyhow::Result<()> {
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &executor
                    .promise_id(&self.agent.id, OplogIndex::from_u64(self.oplog_idx as u64))
                    .await?,
                b"\"approved\"".to_vec(),
            )
            .await
    }
}

/// A durable Go counter agent registers, dispatches its methods, and keeps state
/// across invocations — the smoke test that proves the agent-sdk-go guest builds
/// and runs under the worker executor.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_counter_basic_invoke(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let counter = go_agent(&test, "CounterAgent", "go-counter-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let v1 = executor
        .invoke_and_await_typed::<i64>(&component, &counter.key, "increment", data_value!())
        .await?;
    assert_eq!(v1, 1);

    let v2 = executor
        .invoke_and_await_typed::<i64>(&component, &counter.key, "add", data_value!(5i64))
        .await?;
    assert_eq!(v2, 6);

    let v3 = executor
        .invoke_and_await_typed::<i64>(&component, &counter.key, "value", data_value!())
        .await?;
    assert_eq!(v3, 6);

    Ok(())
}

/// A handler panic fails its invocation without discarding preceding mutations
/// or preventing a later invocation on the same durable agent.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_handler_panic_fails_only_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let counter = go_agent(&test, "CounterAgent", "go-counter-panic-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;
    let key = IdempotencyKey::fresh();

    let before = fail_live(&executor, &component, &counter, &key).await?;
    let executor = executor.restart(Teardown::Release).await?;
    look_up_failure_after_restart(&executor, &component, &counter, &key, before).await
}

/// Fails `fail` under `key` on the live agent, checks that the counter keeps the mutation
/// made before the panic and goes on counting, and returns the last oplog index.
async fn fail_live(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    counter: &GoAgent,
    key: &IdempotencyKey,
) -> anyhow::Result<u64> {
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<i64, String>>(
                component,
                &counter.key,
                "declaredError",
                data_value!()
            )
            .await?,
        Err("declared error".to_string())
    );
    let result = executor
        .invoke_and_await_agent_with_key(component, &counter.key, key, "fail", data_value!())
        .await;
    let err = format!(
        "{:#}",
        result.expect_err("a panicking handler must not return")
    );
    assert!(err.contains("counter gave up"), "unexpected error: {err}");
    assert!(
        err.contains("fail"),
        "the failure must retain the method name: {err}"
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(component, &counter.key, "value", data_value!())
            .await?,
        7
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(component, &counter.key, "increment", data_value!())
            .await?,
        8
    );
    executor.get_oplog_last_index(&counter.id).await
}

/// After a restart, repeating `fail` under `key` is a cold lookup of the retained failure: it
/// writes nothing to the oplog, and the counter goes on from its state before the restart.
async fn look_up_failure_after_restart(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    counter: &GoAgent,
    key: &IdempotencyKey,
    before: u64,
) -> anyhow::Result<()> {
    let failure = executor
        .invoke_and_await_agent_with_key(component, &counter.key, key, "fail", data_value!())
        .await
        .expect_err("cold lookup must retain the handler failure");
    assert!(
        format!("{failure:#}").contains("counter gave up"),
        "{failure:#}"
    );
    assert_eq!(executor.get_oplog_last_index(&counter.id).await?, before);
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(component, &counter.key, "value", data_value!())
            .await?,
        8
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(component, &counter.key, "increment", data_value!())
            .await?,
        9
    );
    Ok(())
}
