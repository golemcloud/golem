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

//! An agent that is updated to a revision which awaits another invocation than its history records.

use super::super::support::component_wasm_bytes;
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::oplog::{ReplayStep, UpdateFailureClass};
use golem_common::model::worker::AgentMetadataDto;
use golem_test_framework::dsl::{UpdateCounts, failed_updates};
use test_r::test;

const AWAIT_FN: &str = "golem::rpc::invocation::await";

/// The text of `BUILT_AWAIT` in the caller component, padded to its length.
fn built_await(invocation: &str) -> [u8; 32] {
    let mut text = [b'.'; 32];
    let invocation = format!("built-await:{invocation};");
    text[..invocation.len()].copy_from_slice(invocation.as_bytes());
    text
}

/// An agent that triggers commands of the `streaming` tool on itself and awaits their results.
struct AwaitingAgent {
    fixture: RustProviderFixture,
    deployment: ToolDeploymentState,
    key: ParsedAgentKey,
    id: OwnedAgentId,
}

impl AwaitingAgent {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let mut fixture = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides::default(),
        )
        .await?;
        // The update adds a revision, so the component is not shared with other tests.
        fixture.caller = fixture
            .executor
            .component_dep(&fixture.context.default_environment_id, caller)
            .unique()
            .name("updated-await")
            .store()
            .await?;
        let mut deployment = fixture.provider_deployment();
        set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
        let tool = ToolName::try_from("streaming").unwrap();
        fixture.environment_state.set_tool_type_id(
            fixture.context.default_environment_id,
            tool.clone(),
            deployment.registered_tools[&tool].type_id,
        );
        fixture.deploy(deployment.clone());
        let key = agent_key!("ToolStreamingCaller", "updated-await");
        let id = fixture
            .executor
            .start_agent(&fixture.caller.id, key.clone())
            .await?;
        Ok(Self {
            fixture,
            deployment,
            key,
            id,
        })
    }

    async fn trigger(&self, value: &str) -> anyhow::Result<String> {
        self.fixture
            .executor
            .invoke_and_await_agent(
                &self.fixture.caller,
                &self.key,
                "trigger_command",
                data_value!("no-stream", value),
            )
            .await?
            .into_typed::<Result<String, String>>()?
            .map_err(anyhow::Error::msg)
    }

    /// Updates the agent to a revision that awaits the second invocation, and waits until the
    /// update fails.
    async fn fail_update_to_the_second_invocation(
        &self,
        deps: &WorkerExecutorTestDependencies,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<AgentMetadataDto> {
        let original = built_await("first");
        let mut wasm = component_wasm_bytes(deps, caller).await?.to_vec();
        let positions: Vec<_> = wasm
            .windows(original.len())
            .enumerate()
            .filter_map(|(position, window)| (window == original).then_some(position))
            .collect();
        let [position] = positions[..] else {
            anyhow::bail!("expected one built await in the caller component: {positions:?}");
        };
        wasm[position..position + original.len()].copy_from_slice(&built_await("second"));
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("updated-await");
        tokio::fs::write(target.with_extension("wasm"), wasm).await?;
        let executor = &self.fixture.executor;
        let updated = executor
            .update_component(&self.fixture.caller.id, target.to_str().unwrap())
            .await?;
        self.fixture.environment_state.set_tool_deployment(
            self.fixture.context.default_environment_id,
            updated.id,
            updated.revision,
            Some(self.deployment.clone()),
        );
        executor
            .auto_update_worker(&self.id, updated.revision, false)
            .await?;
        executor
            .wait_for_update_counts(&self.id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
            .await
    }
}

#[test]
#[timeout("3m")]
async fn an_updated_client_that_awaits_another_invocation_diverges(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent = AwaitingAgent::start(last_unique_id, deps, provider, caller).await?;
    let first = agent.trigger("first").await?;
    let second = agent.trigger("second").await?;
    let value: String = agent
        .fixture
        .executor
        .invoke_and_await_agent(
            &agent.fixture.caller,
            &agent.key,
            "await_built_value",
            data_value!(first.clone(), second.clone()),
        )
        .await?
        .into_typed()?;
    assert_eq!(value, "no-stream:first");
    let history = settled_trigger_history(&agent.fixture.executor, &agent.id).await?;
    let [await_start] = history.starts_of(AWAIT_FN)[..] else {
        anyhow::bail!("expected one recorded await");
    };

    let metadata = agent
        .fail_update_to_the_second_invocation(deps, caller)
        .await?;
    let failure = failed_updates(&metadata).next().unwrap();
    assert_eq!(
        failure.failure_class,
        UpdateFailureClass::Divergence,
        "{failure:?}"
    );
    let divergence = failure.divergence.as_ref().expect("a divergence");
    assert_eq!(
        divergence.oplog_index, await_start.oplog_index,
        "{failure:?}"
    );
    let operation =
        |id: &str| ReplayStep::described(format!("a handle operation on invocation {id}"));
    assert_eq!(divergence.expected, operation(&first));
    assert_eq!(divergence.actual, operation(&second));
    Ok(())
}
