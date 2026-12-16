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

//! Reverting a Go agent's invocations rolls its state back: the oplog is the
//! source of truth for Go state too, so undoing recorded invocations rebuilds the
//! earlier value.

use super::go_agent;
use crate::Tracing;
use golem_common::data_value;
use golem_common::model::agent::{RevertLastInvocations, RevertWorkerTarget};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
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

/// After three recorded increments the counter reads 6; reverting the last two
/// invocations (the `add` and the `value` read) rebuilds the state as of the
/// first increment.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_revert_last_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let counter = go_agent(&test, "CounterAgent", "go-revert-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    executor
        .invoke_and_await_agent(&component, &counter.key, "increment", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter.key, "add", data_value!(5i64))
        .await?;
    let before = executor
        .invoke_and_await_typed::<i64>(&component, &counter.key, "value", data_value!())
        .await?;

    // Undo the `value` read and the `add`, leaving only the first increment.
    executor
        .revert(
            &counter.id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 2,
            }),
        )
        .await?;

    let after = executor
        .invoke_and_await_typed::<i64>(&component, &counter.key, "value", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&counter.id).await?;
    drop(executor);

    assert_eq!(before, 6);
    assert_eq!(after, 1);
    Ok(())
}
