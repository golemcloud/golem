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

//! The Go SDK's `invocation` package against the real host invocation context.

use super::go_agent;
use crate::Tracing;
use golem_common::data_value;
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

/// A custom span from the `invocation` package is part of the invocation
/// context while it is open: an attribute set on it reads back through the
/// current context, which has a trace and a parent, and is gone once the span
/// finishes.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_custom_span_attributes_read_back_through_the_context(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let http = go_agent(&test, "HttpAgent", "go-span-1", HashMap::new()).await?;

    let report = test
        .executor
        .invoke_and_await_typed::<String>(
            &test.component,
            &http.key,
            "span-context",
            data_value!("order", "o-1"),
        )
        .await?;
    assert_eq!(
        report,
        "trace=true value=o-1 parent=true started=true after=false"
    );
    Ok(())
}
