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

//! The generated and reflected tool clients of the Rust SDK against the real Rust provider:
//! proxy parity, terminal rows, and a provider exception that fails the calling invocation.

use super::support::{
    CALLER_AGENT_TYPE, RustProviderFixture, agent_caller_text, provider_and_caller_env,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_worker_executor_test_utils::Teardown;
use test_r::{test, timeout};

/// The issuer of the user who calls the caller agent.
const USER_ISSUER: &str = "https://gol40.test";

/// The subject of the user who calls the caller agent.
const USER_SUBJECT: &str = "gol40-rust";

/// The file that the reflected client must be able to create through its filesystem capability.
const CAPABLE_PATH: &str = "/gol40-rust-reflection-capability";

#[derive(Debug, FromSchema)]
struct RustSdkTerminalObservation {
    success_bytes: Vec<u8>,
    success_result: bool,
    declared_bytes: Vec<u8>,
    declared_error: bool,
    failed_bytes: Vec<u8>,
    failed_terminal: String,
    failed_result: bool,
    cancellation_result: String,
    cancellation_closed_stdin: bool,
    abandoned_writer_bytes: Vec<u8>,
    abandoned_writer_result: bool,
    finish_failure_bytes: Vec<u8>,
    finish_failure_observed: bool,
    cancelled_reader_resumed_bytes: Vec<u8>,
    cancelled_reader_result: bool,
    dropped_observer_bytes: Vec<u8>,
}

/// A caller agent of the Rust caller fixture, called by one user.
struct ConformanceAgent<'a> {
    fixture: &'a RustProviderFixture,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    caller: Caller,
}

/// Starts the executor with agent sockets and deploys the provider's tools to the caller.
async fn start_rust_provider(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
) -> anyhow::Result<RustProviderFixture> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default().with_agent_sockets(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    Ok(fixture)
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn gol40_rust_sdk_proxy_reflection_and_terminal_rows_use_real_components(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_rust_provider(deps, last_unique_id, provider, caller).await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "gol40-rust-sdk-conformance");
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let agent = ConformanceAgent {
        fixture: &fixture,
        agent_id,
        worker_id,
        caller: callers::user_with_claims(USER_ISSUER, USER_SUBJECT, "{}"),
    };

    let unit_id: String = fixture
        .executor
        .invoke_and_await_agent_as_caller(
            &fixture.caller,
            &agent.agent_id,
            agent.caller.clone(),
            "start_unit_trigger",
            data_value!(),
        )
        .await?
        .into_typed()?;
    for reconstruct in [false, true] {
        if reconstruct {
            fixture.executor.simulated_crash(&agent.worker_id).await?;
        }
        fixture
            .executor
            .invoke_and_await_agent_as_caller(
                &fixture.caller,
                &agent.agent_id,
                agent.caller.clone(),
                "observe_unit_trigger",
                data_value!(unit_id.clone()),
            )
            .await?;
    }

    assert_generated_proxy_parity(&agent).await?;
    assert_reflected_generated_parity(&agent).await?;
    assert_terminal_rows(&agent).await?;

    if let Some(active) = fixture
        .executor
        .active_entity_metadata(&agent.worker_id)
        .await
    {
        assert!(
            active.tool_operations.operations.is_empty(),
            "no tool operation stays active after the terminal rows"
        );
        assert!(
            active.slots.iter().all(|slot| slot.invocations.is_empty()),
            "no slot invocation stays active after the terminal rows"
        );
    }

    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
    let exception_agent_id = agent_key!(CALLER_AGENT_TYPE, "gol40-rust-sdk-exception");
    let exception_worker_id = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            exception_agent_id.clone(),
            provider_and_caller_env(&provider_checkpoints, &caller_checkpoints),
            Vec::new(),
        )
        .await?;

    let exception_call = fixture.executor.invoke_and_await_agent(
        &fixture.caller,
        &exception_agent_id,
        "gol40_rust_sdk_exception",
        data_value!(),
    );
    // The native import starts before any result or output is observed, and the caller
    // observes the clean output bytes before the provider traps.
    let exception_gate = async {
        let unobserved_caller = caller_checkpoints.reach("native-unobserved-caller").await?;
        let started_provider = provider_checkpoints
            .reach("native-started-before-observation")
            .await?;
        started_provider.release()?;
        unobserved_caller.release()?;
        let provider_arrival = provider_checkpoints
            .reach("provider-clean-stdout-before-trap")
            .await?;
        let caller_arrival = caller_checkpoints
            .reach("gol40-rust-sdk-exception-bytes-observed")
            .await?;
        caller_arrival.release()?;
        provider_arrival.release()?;
        anyhow::Ok(())
    };
    let (exception, gate) = tokio::join!(exception_call, exception_gate);
    gate?;
    let exception = exception.expect_err("provider exception must fail the real caller invocation");
    assert!(
        format!("{exception:#}").contains("deterministic streaming tool trap"),
        "{exception:#}"
    );

    fixture.executor.delete_worker(&agent.worker_id).await?;
    fixture.executor.delete_worker(&exception_worker_id).await?;
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

/// The generated proxy reaches the provider with the user as the original caller and the agent
/// as the immediate one.
/// A tool's declared error that returns the caller's quota token gives each observation of the
/// invocation its own token: the caller awaits one handle twice and keeps both errors, live and
/// when a new executor replays that history.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn each_observation_of_a_custom_tool_error_keeps_its_own_quota_token(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = start_rust_provider(deps, last_unique_id, provider, caller).await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "custom-error-quota-token-observations");
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let caller = callers::user_with_claims(USER_ISSUER, USER_SUBJECT, "{}");

    let invocation: String = fixture
        .executor
        .invoke_and_await_agent_as_caller(
            &fixture.caller,
            &agent_id,
            caller.clone(),
            "trigger_quota_refusal",
            data_value!(),
        )
        .await?
        .into_typed()?;
    let errors: Vec<String> = fixture
        .executor
        .invoke_and_await_agent_as_caller(
            &fixture.caller,
            &agent_id,
            caller.clone(),
            "observe_quota_refusal_twice",
            data_value!(invocation),
        )
        .await?
        .into_typed()?;
    assert_eq!(errors, vec!["returned".to_string(); 2]);

    // The new executor reconstructs the agent from its oplog, so the next call replays both
    // observations first.
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    assert_eq!(fixture.executor.instance_load_count(&worker_id.agent_id), 0);
    let probe: String = fixture
        .executor
        .invoke_and_await_agent_as_caller(
            &fixture.caller,
            &agent_id,
            caller,
            "replay_probe",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        probe, "replayed",
        "the replay of both observations keeps their custom errors and reaches the next call"
    );
    assert!(
        fixture.executor.instance_load_count(&worker_id.agent_id) > 0,
        "the call after the restart reconstructs the agent"
    );
    Ok(())
}

async fn assert_generated_proxy_parity(agent: &ConformanceAgent<'_>) -> anyhow::Result<()> {
    let executor = &agent.fixture.executor;
    let proxy: Vec<String> = executor
        .invoke_and_await_agent_as_caller(
            &agent.fixture.caller,
            &agent.agent_id,
            agent.caller.clone(),
            "rust_proxy_generated_parity",
            data_value!(),
        )
        .await?
        .into_typed()?;
    let principal = format!(
        "{}|{}",
        callers::user_text(USER_ISSUER, USER_SUBJECT),
        agent_caller_text(
            executor,
            &agent.worker_id,
            &agent.agent_id.agent_type,
            agent.fixture.context.default_environment_id,
        )
        .await?
    );
    assert_eq!(
        proxy,
        [
            "rust",
            "artifact/inspect",
            "MATRIX.SAMPLE",
            "108",
            "south|east|north",
            principal.as_str(),
            "request.source",
            "unsupported source",
            "false",
        ]
    );
    Ok(())
}

/// The reflected client returns what the generated client returns, reaches the tool as the
/// calling agent, and receives the named filesystem capability.
async fn assert_reflected_generated_parity(agent: &ConformanceAgent<'_>) -> anyhow::Result<()> {
    let executor = &agent.fixture.executor;
    let reflection: Vec<String> = executor
        .invoke_and_await_agent_as_caller(
            &agent.fixture.caller,
            &agent.agent_id,
            agent.caller.clone(),
            "rust_reflected_generated_parity",
            data_value!(CAPABLE_PATH),
        )
        .await?
        .into_typed()?;
    assert_eq!(reflection[0], "no-stream:reflection-parity");
    assert_eq!(reflection[1], reflection[0]);
    assert!(reflection[2].contains("Declared"), "{reflection:?}");
    assert!(reflection[3].contains("declared"), "{reflection:?}");
    assert_eq!(
        &reflection[4..],
        ["agent", "agent", "0", "0"],
        "the generated and the reflected client both reach the tool as the calling agent"
    );
    assert_eq!(
        executor
            .get_file_contents(&agent.worker_id, CAPABLE_PATH)
            .await?,
        Vec::<u8>::new(),
        "generated and reflected clients must receive the named filesystem capability"
    );
    Ok(())
}

/// Each terminal row of the SDK reports its bytes and its result.
async fn assert_terminal_rows(agent: &ConformanceAgent<'_>) -> anyhow::Result<()> {
    let terminals: RustSdkTerminalObservation = agent
        .fixture
        .executor
        .invoke_and_await_agent_as_caller(
            &agent.fixture.caller,
            &agent.agent_id,
            agent.caller.clone(),
            "gol40_rust_sdk_terminal_observation",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(terminals.success_bytes, b"marker:");
    assert!(terminals.success_result);
    assert_eq!(terminals.declared_bytes, b"marker:");
    assert!(terminals.declared_error);
    assert_eq!(terminals.failed_bytes, b"marker:");
    assert_eq!(terminals.failed_terminal, "stream producer failed");
    assert!(terminals.failed_result);
    assert_eq!(terminals.cancellation_result, "Err(Rpc(Cancelled))");
    assert!(terminals.cancellation_closed_stdin);
    assert_eq!(terminals.abandoned_writer_bytes, b"marker:");
    assert!(terminals.abandoned_writer_result);
    assert_eq!(terminals.finish_failure_bytes, b"marker:");
    assert!(terminals.finish_failure_observed);
    assert_eq!(terminals.cancelled_reader_resumed_bytes, b"resumed");
    assert!(terminals.cancelled_reader_result);
    assert_eq!(terminals.dropped_observer_bytes, b"marker:detached");
    Ok(())
}
