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

use super::support::RustProviderFixture;
use crate::Tracing;
use crate::runtime_images_in_flight::{first_image_in_flight, first_recovery};
use golem_common::model::entity::{EntityInvocationDescriptor, EntityInvocationRequest};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{HostRequest, OplogEntry, OplogIndex};
use golem_common::model::{IdempotencyKey, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);

const AGENT_TYPE: &str = "ToolCallsAroundTimer";
const IMAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// The attempt ordinals of the tool calls in the oplog of the agent, in the order of the calls.
async fn tool_attempt_ordinals(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
) -> anyhow::Result<Vec<u64>> {
    let mut ordinals = Vec::new();
    for entry in executor.stored_oplog(&agent.agent_id).await {
        let OplogEntry::Start {
            function_name: HostFunctionName::GolemEntityInvoke,
            request: Some(request),
            ..
        } = entry
        else {
            continue;
        };
        let HostRequest::EntityInvocation(request) =
            executor.stored_payload(&agent.agent_id, request).await?
        else {
            panic!("the Start of a tool call holds an entity invocation request");
        };
        let request: EntityInvocationRequest = desert_rust::deserialize(&request.metadata)?;
        let EntityInvocationDescriptor::Tool(tool) = request.operation;
        ordinals.push(tool.attempt_ordinal);
    }
    Ok(ordinals)
}

/// An invocation calls a tool, and then waits for a timer when the image is taken. The tool call
/// that it makes after the start from the image is its second attempt, not another first one.
#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn a_tool_call_after_an_image_continues_the_attempt_ordinals(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.oplog.runtime_images_in_flight = true;
            config.oplog.default_snapshotting = SnapshotPolicy::Periodic {
                period: Duration::from_millis(200),
            };
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment_bound_to(AGENT_TYPE));
    let executor = &fixture.executor;
    let agent_id = agent_key!(AGENT_TYPE, "tools");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let calls = executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &agent_id,
        &IdempotencyKey::fresh(),
        "observe_twice",
        data_value!(4000u64),
    );
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            IMAGE_TIMEOUT,
            "an image between the tool calls",
            |oplog| first_image_in_flight(oplog, 1).is_some(),
        )
        .await?;
    let image = first_image_in_flight(&oplog, 1).expect("the awaited image");
    assert_eq!(tool_attempt_ordinals(executor, &worker_id).await?, [0]);
    let mut events = executor.capture_output(&worker_id).await?;
    executor.simulated_crash(&worker_id).await?;

    let observed = calls.await??.into_typed::<Vec<Option<String>>>()?;
    assert_eq!(observed, vec![Some(worker_id.agent_id.to_string()); 2]);
    assert!(first_recovery(&mut events).await? >= image);
    assert_eq!(tool_attempt_ordinals(executor, &worker_id).await?, [0, 1]);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}
