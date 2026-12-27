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

//! `invocation.await-tool`: a guest awaits a tool result with a decoder that names the result it
//! expects.

use super::super::support::{component_wasm_bytes, result_contracts};
use super::*;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, InvocationHandleSuccess, invocation_handle_success,
};
use golem_common::base_model::InvocationAncestors;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::oplog::{ReplayStep, UpdateFailureClass};
use golem_common::model::worker::{AgentMetadataDto, FailedUpdate};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{UpdateCounts, failed_updates};
use std::sync::Mutex;
use test_r::test;

const AWAIT_FN: &str = "golem::rpc::invocation::await";

/// Which part of a contract crossed the RPC boundary for one successful tool await.
#[derive(Debug, PartialEq, Eq)]
struct ObservedAwait {
    named_a_contract: bool,
    got_a_contract: bool,
}

const FIRST_AWAIT: ObservedAwait = ObservedAwait {
    named_a_contract: false,
    got_a_contract: true,
};
const REPEATED_AWAIT: ObservedAwait = ObservedAwait {
    named_a_contract: true,
    got_a_contract: false,
};

#[derive(Default)]
struct AwaitObserver {
    awaits: Mutex<Vec<ObservedAwait>>,
}

#[async_trait::async_trait]
impl RpcDecorator for AwaitObserver {
    async fn invocation_handle(
        &self,
        inner: &dyn Rpc,
        invocation_id: &OwnedInvocationId,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contract: Option<[u8; 32]>,
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        let answer = inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contract,
            )
            .await?;
        if let Some(invocation_handle_success::Result::ToolSuccess(success)) = &answer.result {
            self.awaits.lock().unwrap().push(ObservedAwait {
                named_a_contract: known_contract.is_some(),
                got_a_contract: success
                    .value
                    .as_ref()
                    .is_some_and(|value| value.contract.is_some()),
            });
        }
        Ok(answer)
    }
}

/// An agent that triggers commands of the `streaming` tool on itself and awaits their results.
struct AwaitingAgent {
    fixture: RustProviderFixture,
    deployment: ToolDeploymentState,
    observer: Arc<AwaitObserver>,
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
        let observer = Arc::new(AwaitObserver::default());
        let mut fixture = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides {
                wrap_rpc: Some(observer.clone().wrap_rpc()),
                ..Default::default()
            },
        )
        .await?;
        // The update tests add a revision, so the component is not shared with other tests.
        fixture.caller = fixture
            .executor
            .component_dep(&fixture.context.default_environment_id, caller)
            .unique()
            .name("result-decoder")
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
        let key = agent_key!("ToolStreamingCaller", "result-decoder");
        let id = fixture
            .executor
            .start_agent(&fixture.caller.id, key.clone())
            .await?;
        Ok(Self {
            fixture,
            deployment,
            observer,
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

    async fn trigger_unit(&self) -> anyhow::Result<String> {
        self.fixture
            .executor
            .invoke_and_await_agent(
                &self.fixture.caller,
                &self.key,
                "start_unit_trigger",
                data_value!(),
            )
            .await?
            .into_typed()
    }

    /// Awaits `id` `times` times with one decoder, which expects the result that `expected` names.
    async fn await_values(
        &self,
        id: &str,
        expected: &str,
        times: u32,
    ) -> anyhow::Result<Vec<String>> {
        self.fixture
            .executor
            .invoke_and_await_agent(
                &self.fixture.caller,
                &self.key,
                "await_tool_values",
                data_value!(id, expected, times),
            )
            .await?
            .into_typed()
    }

    /// Restarts the executor and waits until the agent replayed its history.
    async fn restart(mut self) -> anyhow::Result<Self> {
        settled_trigger_history(&self.fixture.executor, &self.id).await?;
        self.fixture.executor = self.fixture.executor.restart(Teardown::Drop).await?;
        self.fixture
            .executor
            .invoke_and_await_agent(
                &self.fixture.caller,
                &self.key,
                "replay_probe",
                data_value!(),
            )
            .await?;
        Ok(self)
    }

    fn take_awaits(&self) -> Vec<ObservedAwait> {
        std::mem::take(&mut *self.observer.awaits.lock().unwrap())
    }
}

#[test]
#[timeout("3m")]
async fn one_decoder_gets_the_contract_of_a_repeated_result_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent = AwaitingAgent::start(last_unique_id, deps, provider, caller).await?;
    let id = agent.trigger("hello").await?;

    // The client documents its result differently from the tool, which must not matter.
    assert_eq!(
        agent.await_values(&id, "documented-string", 3).await?,
        ["value: no-stream:hello"; 3]
    );
    assert_eq!(
        agent.take_awaits(),
        [FIRST_AWAIT, REPEATED_AWAIT, REPEATED_AWAIT],
        "each await asks the target once"
    );

    let agent = agent.restart().await?;
    assert_eq!(agent.take_awaits(), [], "completed awaits replay locally");
    assert_eq!(
        agent.await_values(&id, "string", 1).await?,
        ["value: no-stream:hello"]
    );
    assert_eq!(agent.take_awaits(), [FIRST_AWAIT]);

    let contracts = result_contracts(&agent.fixture.executor, &agent.id.agent_id).await?;
    assert_eq!(contracts.schemas.len(), 1, "{:?}", contracts.schemas);
    let contract = *contracts.schemas.keys().next().unwrap();
    assert!(
        contracts
            .named_by_ends
            .iter()
            .all(|named| *named == contract),
        "{:?}",
        contracts.named_by_ends
    );
    let oplog = settled_trigger_history(&agent.fixture.executor, &agent.id).await?;
    let awaits = oplog.starts_of(AWAIT_FN);
    assert_eq!(awaits.len(), 4);
    let shown: Vec<_> = awaits
        .iter()
        .map(|start| match &oplog.call(start.oplog_index).ends[..] {
            [end] => match &end.entry {
                PublicOplogEntry::End(end) => end.response.clone().expect("a recorded response"),
                other => panic!("expected an End: {other:?}"),
            },
            ends => panic!("expected one End: {ends:?}"),
        })
        .collect();
    assert!(
        shown.iter().all(|response| response == &shown[0]),
        "the public oplog shows the result of a repeated await like the first one: {shown:?}"
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn a_decoder_refuses_another_declared_result_but_keeps_the_error_of_the_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent = AwaitingAgent::start(last_unique_id, deps, provider, caller).await?;
    let text = agent.trigger("hello").await?;
    let no_result = agent.trigger_unit().await?;
    let failed = agent.trigger("native-error").await?;

    // A refused contract is not a known contract, so the second await must not name it.
    assert_eq!(
        agent.await_values(&text, "u64", 2).await?,
        ["protocol error"; 2]
    );
    assert_eq!(agent.take_awaits(), [FIRST_AWAIT, FIRST_AWAIT]);
    assert_eq!(
        agent.await_values(&text, "no-result", 1).await?,
        ["protocol error"]
    );
    assert_eq!(
        agent.await_values(&no_result, "no-result", 1).await?,
        ["no result"]
    );
    assert_eq!(
        agent.await_values(&no_result, "unit", 1).await?,
        ["protocol error"],
        "a declared empty result differs from no result"
    );
    assert_eq!(
        agent.await_values(&failed, "u64", 1).await?,
        ["tool error: declared"]
    );

    agent.take_awaits();
    let agent = agent.restart().await?;
    assert_eq!(agent.take_awaits(), [], "recorded refusals replay locally");
    assert_eq!(
        agent.await_values(&text, "string", 1).await?,
        ["value: no-stream:hello"],
        "a refusal does not consume the result"
    );
    Ok(())
}

/// The text of `BUILT_AWAIT` in the caller component, padded to its length.
fn built_await(choice: &str) -> [u8; 48] {
    let mut text = [b'.'; 48];
    let choice = format!("built-await:{choice};");
    text[..choice.len()].copy_from_slice(choice.as_bytes());
    text
}

/// An await that the caller component is built with, and its outcome.
#[derive(Clone, Copy, Debug)]
struct RecordedAwait {
    built: &'static str,
    outcome: &'static str,
}

const EXPECTED_STRING: RecordedAwait = RecordedAwait {
    built: "first,string",
    outcome: "value: no-stream:first",
};
const UNDECODED_STRING: RecordedAwait = RecordedAwait {
    built: "first,any",
    outcome: "value: no-stream:first",
};
const REFUSED_STRING: RecordedAwait = RecordedAwait {
    built: "first,u64",
    outcome: "protocol error",
};
const UNDECODED_AGENT_RESULT: RecordedAwait = RecordedAwait {
    built: "agent,any",
    outcome: "agent value: replayed",
};

/// An update of an agent whose history holds one await.
struct UpdatedAwait {
    metadata: AgentMetadataDto,
    await_start: OplogIndex,
    first: String,
    second: String,
}

impl AwaitingAgent {
    /// Updates the agent to a revision that is built with the await `choice`, and waits until its
    /// updates have the outcomes `expected`.
    async fn update_built_await(
        &self,
        deps: &WorkerExecutorTestDependencies,
        caller: &PrecompiledComponent,
        choice: &str,
        expected: UpdateCounts,
    ) -> anyhow::Result<AgentMetadataDto> {
        let original = built_await(EXPECTED_STRING.built);
        let mut wasm = component_wasm_bytes(deps, caller).await?.to_vec();
        let positions: Vec<_> = wasm
            .windows(original.len())
            .enumerate()
            .filter_map(|(position, window)| (window == original).then_some(position))
            .collect();
        let [position] = positions[..] else {
            anyhow::bail!("expected one built await in the caller component: {positions:?}");
        };
        wasm[position..position + original.len()].copy_from_slice(&built_await(choice));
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
        let metadata = executor
            .wait_for_update_counts(&self.id, expected, SETTLE_TIMEOUT)
            .await?;
        if expected.failed == 0 {
            assert_eq!(metadata.component_revision, updated.revision);
        }
        Ok(metadata)
    }

    /// The ID of an ended invocation of this agent, which returned `replayed`.
    async fn ended_agent_invocation(&self) -> anyhow::Result<String> {
        self.fixture
            .executor
            .invoke_and_await_agent(
                &self.fixture.caller,
                &self.key,
                "replay_probe",
                data_value!(),
            )
            .await?;
        let history = settled_trigger_history(&self.fixture.executor, &self.id).await?;
        let invocation = history
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name.replace('-', "_") == "replay_probe" =>
                    {
                        Some(method.invocation_id)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the start of the agent invocation");
        Ok(OwnedInvocationId::new(self.id.agent_id, invocation).to_string())
    }
}

/// Records the await `recorded`, then updates the agent to a revision that awaits `choice` on the
/// same history. The update must succeed exactly when `replays`.
async fn update_after_await(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    recorded: RecordedAwait,
    choice: &str,
    replays: bool,
) -> anyhow::Result<UpdatedAwait> {
    let agent = AwaitingAgent::start(last_unique_id, deps, provider, caller).await?;
    let first = agent.trigger("first").await?;
    let second = agent.trigger("second").await?;
    let agent_invocation = agent.ended_agent_invocation().await?;
    agent
        .update_built_await(deps, caller, recorded.built, UpdateCounts::new(0, 1, 0))
        .await?;
    let outcome: String = agent
        .fixture
        .executor
        .invoke_and_await_agent(
            &agent.fixture.caller,
            &agent.key,
            "await_built_value",
            data_value!(first.clone(), second.clone(), agent_invocation),
        )
        .await?
        .into_typed()?;
    assert_eq!(outcome, recorded.outcome, "{recorded:?}");
    let history = settled_trigger_history(&agent.fixture.executor, &agent.id).await?;
    let awaits = history.starts_of(AWAIT_FN);
    assert_eq!(awaits.len(), 1);
    let await_start = awaits[0].oplog_index;

    agent.take_awaits();
    let expected = if replays {
        UpdateCounts::new(0, 2, 0)
    } else {
        UpdateCounts::new(0, 1, 1)
    };
    let metadata = agent
        .update_built_await(deps, caller, choice, expected)
        .await?;
    assert_eq!(
        agent.take_awaits(),
        [],
        "the replay for the update does not ask the target"
    );
    Ok(UpdatedAwait {
        metadata,
        await_start,
        first,
        second,
    })
}

/// The update failed because its replay diverged at the recorded await: the oplog holds
/// `recorded` there, and the replay did `replayed`.
fn assert_diverged_at_the_await(updated: &UpdatedAwait, recorded: String, replayed: String) {
    let failure: &FailedUpdate = failed_updates(&updated.metadata).next().unwrap();
    assert_eq!(
        failure.failure_class,
        UpdateFailureClass::Divergence,
        "{failure:?}"
    );
    let divergence = failure.divergence.as_ref().expect("a divergence");
    assert_eq!(divergence.oplog_index, updated.await_start, "{failure:?}");
    assert_eq!(divergence.expected, ReplayStep::described(recorded));
    assert_eq!(divergence.actual, ReplayStep::described(replayed));
}

#[test]
#[timeout("6m")]
async fn an_updated_client_replays_a_recorded_await_that_its_decoder_accepts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (recorded, choice) in [
        (EXPECTED_STRING, "first,documented-string"),
        (EXPECTED_STRING, "first,any"),
        (UNDECODED_STRING, "first,string"),
        // A recorded refusal is an error, which no decoder checks again.
        (REFUSED_STRING, "first,string"),
    ] {
        update_after_await(
            last_unique_id,
            deps,
            provider,
            caller,
            recorded,
            choice,
            true,
        )
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("6m")]
async fn an_updated_client_diverges_at_a_recorded_result_that_its_decoder_refuses(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let other_type = "the tool declares another result than the client expects";
    let other_kind = "the awaited invocation is not a tool invocation";
    for (recorded, choice, refusal) in [
        (EXPECTED_STRING, "first,u64", other_type),
        (UNDECODED_STRING, "first,u64", other_type),
        (UNDECODED_AGENT_RESULT, "agent,string", other_kind),
    ] {
        let updated = update_after_await(
            last_unique_id,
            deps,
            provider,
            caller,
            recorded,
            choice,
            false,
        )
        .await?;
        assert_diverged_at_the_await(
            &updated,
            "an awaited result of another kind or declared type".to_string(),
            format!("an await whose result decoder refuses it: {refusal}"),
        );
    }
    Ok(())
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
    let updated = update_after_await(
        last_unique_id,
        deps,
        provider,
        caller,
        EXPECTED_STRING,
        "second,string",
        false,
    )
    .await?;
    let operation = |id: &str| format!("a handle operation on invocation {id}");
    assert_diverged_at_the_await(
        &updated,
        operation(&updated.first),
        operation(&updated.second),
    );
    Ok(())
}
