// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    MoonBitDualOutputEvidence, agent_caller_text, environment_string_secret, extracted_metadata,
    wait_for_no_active_tool_work,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_test_framework::dsl::GATE_TIMEOUT;
use test_r::{test, timeout};

/// The issuer of the users who call the MoonBit agents.
const USER_ISSUER: &str = "https://moonbit-sdk-acceptance.test";
/// The agent type of the MoonBit caller with the matrix-core and terminal methods.
const MATRIX_AGENT_TYPE: &str = "MoonBitToolStreamingCaller";
/// The agent type of the MoonBit caller with the resource methods.
const RESOURCE_AGENT_TYPE: &str = "MoonBitResourceToolStreamingCaller";
/// The agent type of the MoonBit lifecycle caller.
const LIFECYCLE_AGENT_TYPE: &str = "MoonBitLifecycleGol40Caller";

#[derive(Debug, FromSchema, PartialEq)]
struct MoonBitMatrixObservation {
    provider: String,
    command: String,
    normalized_source: String,
    weighted_size: i64,
    label_summary: String,
    principal: String,
    owner_agent_id: String,
    error_field: String,
    error_reason: String,
    error_retryable: bool,
}

#[derive(Debug, FromSchema)]
struct MoonBitMatrixReflectionObservation {
    generated_provider: String,
    generated_principal: String,
    generated_owner_agent_id: String,
    reflected_json: String,
    reflected_error_name: String,
    reflected_error_field: String,
    reflected_error_reason: String,
    reflected_error_retryable: bool,
}

#[derive(Debug, FromSchema)]
struct MoonBitResourceObservation {
    secret_first_provider: String,
    secret_second_provider: String,
    secret_first_revealed: bool,
    secret_second_revealed: bool,
    secret_principal: String,
    secret_owner_agent_id: String,
    quota_provider: String,
    quota_reserved: bool,
    quota_returned_usable: bool,
    quota_original_consumed: bool,
    quota_principal: String,
    quota_owner_agent_id: String,
    permission_supported: bool,
    permission_provider: String,
    permission_same_identity: bool,
    permission_original_consumed: bool,
    permission_principal: String,
    permission_owner_agent_id: String,
    typed_values: Vec<u32>,
}

#[derive(Debug, FromSchema)]
struct MoonBitLifecycleObservation {
    bytes: Vec<u8>,
    stream_terminal: String,
    result_terminal: String,
}

/// A MoonBit caller agent on its own executor, whose component has its own tools bound to the
/// agent type.
struct MoonBitAgent {
    context: TestContext,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

impl MoonBitAgent {
    /// Starts an executor over a fresh environment state service, which holds the environment
    /// secret `secret` when `secret` is set, stores `component`, deploys its tools bound to
    /// `agent_type`, and starts the agent `name`.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        component: &PrecompiledComponent,
        agent_type: &str,
        name: &str,
        secret: bool,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        if secret {
            environment_state.set_agent_secret(environment_string_secret(
                context.default_environment_id,
                "secret",
                "matrix-secret-value",
            ));
        }
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::default().with_environment_state(&environment_state),
        )
        .await?;
        let stored_component = executor
            .component_dep(&context.default_environment_id, component)
            .store()
            .await?;
        let tools = extracted_metadata(deps, &component.wasm_name).await?.tools;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            stored_component.id,
            stored_component.revision,
            Some(
                ToolDeployment::new(context.account_id, &stored_component)
                    .tools(tools)
                    .bound_to(agent_type)
                    .build(),
            ),
        );
        let agent_id = agent_key!(agent_type, name);
        let worker_id = executor
            .start_agent(&stored_component.id, agent_id.clone())
            .await?;
        Ok(Self {
            context,
            executor,
            component: stored_component,
            agent_id,
            worker_id,
        })
    }

    /// What a MoonBit provider reports as its caller when the user `subject` calls this agent
    /// and the agent calls the provider: the user as the original caller and the agent as the
    /// immediate one.
    async fn caller_text(&self, subject: &str) -> anyhow::Result<String> {
        Ok(format!(
            "{}|{}",
            callers::user_text(USER_ISSUER, subject),
            agent_caller_text(
                &self.executor,
                &self.worker_id,
                &self.agent_id.agent_type,
                self.context.default_environment_id,
            )
            .await?
        ))
    }

    /// Waits until the agent holds no tool work and is idle again. `scenario` names the wait.
    async fn assert_clean(&self, scenario: &str) -> anyhow::Result<()> {
        wait_for_no_active_tool_work(
            &self.executor,
            &self.worker_id,
            &format!("{scenario} cleanup"),
        )
        .await?;
        self.executor
            .wait_for_status(&self.worker_id, AgentStatus::Idle, GATE_TIMEOUT)
            .await?;
        Ok(())
    }
}

fn moonbit_principal(subject: &str) -> Caller {
    callers::user_with_claims(USER_ISSUER, subject, "{}")
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn moonbit_generated_and_definition_owned_proxy_match_nested_error_principal_and_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent = MoonBitAgent::start(
        last_unique_id,
        deps,
        component,
        MATRIX_AGENT_TYPE,
        "moonbit-sdk-core",
        true,
    )
    .await?;
    let owner_agent_id = agent.worker_id.agent_id.to_string();

    for subject in ["proxy-caller-a", "proxy-caller-b"] {
        let observation: MoonBitMatrixObservation = agent
            .executor
            .invoke_and_await_agent_as_caller(
                &agent.component,
                &agent.agent_id,
                moonbit_principal(subject),
                "matrix_core_observation",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_eq!(observation.provider, "moonbit");
        assert_eq!(observation.command, "artifact/inspect");
        assert_eq!(observation.normalized_source, "MATRIX.SAMPLE");
        assert_eq!(observation.weighted_size, 108);
        assert_eq!(observation.label_summary, "south|east|north");
        assert_eq!(observation.principal, agent.caller_text(subject).await?);
        assert_eq!(observation.owner_agent_id, owner_agent_id);
        assert_eq!(observation.error_field, "request.source");
        assert_eq!(observation.error_reason, "unsupported source");
        assert!(!observation.error_retryable);
        let definition_observation: MoonBitMatrixObservation = agent
            .executor
            .invoke_and_await_agent_as_caller(
                &agent.component,
                &agent.agent_id,
                moonbit_principal(subject),
                "matrix_core_definition_observation",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_eq!(
            definition_observation, observation,
            "the definition-owned proxy observes what the generated proxy observes"
        );
        agent.assert_clean("MoonBit generated matrix-core").await?;
    }

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("90s")]
async fn moonbit_reflected_and_generated_runtime_match_success_error_principal_and_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent = MoonBitAgent::start(
        last_unique_id,
        deps,
        component,
        MATRIX_AGENT_TYPE,
        "moonbit-reflection",
        false,
    )
    .await?;
    let observation: MoonBitMatrixReflectionObservation = agent
        .executor
        .invoke_and_await_agent_as_caller(
            &agent.component,
            &agent.agent_id,
            moonbit_principal("reflection-caller"),
            "matrix_core_reflection_observation",
            data_value!(),
        )
        .await?
        .into_typed()?;

    assert_eq!(observation.generated_provider, "moonbit");
    assert_eq!(
        observation.generated_principal,
        agent.caller_text("reflection-caller").await?
    );
    assert_eq!(
        observation.generated_owner_agent_id,
        agent.worker_id.agent_id.to_string()
    );
    let reflected: serde_json::Value = serde_json::from_str(&observation.reflected_json)?;
    assert_eq!(reflected["provider"], "moonbit");
    assert_eq!(reflected["command"], "artifact/inspect");
    assert_eq!(reflected["normalizedSource"], "MATRIX.SAMPLE");
    assert_eq!(reflected["weightedSize"], "108");
    assert_eq!(reflected["labelSummary"], "south|east|north");
    assert_eq!(reflected["principal"], observation.generated_principal);
    assert_eq!(
        reflected["ownerAgentId"],
        observation.generated_owner_agent_id
    );
    assert_eq!(observation.reflected_error_name, "rejected");
    assert_eq!(observation.reflected_error_field, "request.source");
    assert_eq!(observation.reflected_error_reason, "unsupported source");
    assert!(!observation.reflected_error_retryable);
    agent.assert_clean("MoonBit reflected matrix-core").await?;

    Ok(())
}

async fn check_moonbit_resource_observation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
    scenario: &str,
    method: &str,
    check: impl FnOnce(&MoonBitResourceObservation, &str, &str),
) -> anyhow::Result<()> {
    let agent = MoonBitAgent::start(
        last_unique_id,
        deps,
        component,
        RESOURCE_AGENT_TYPE,
        "moonbit-sdk-resources",
        true,
    )
    .await?;
    let owner_agent_id = agent.worker_id.agent_id.to_string();
    let observation: MoonBitResourceObservation = agent
        .executor
        .invoke_and_await_agent_as_caller(
            &agent.component,
            &agent.agent_id,
            moonbit_principal("resource-caller"),
            method,
            data_value!(),
        )
        .await?
        .into_typed()?;
    // The MoonBit SDK has no permission-card resources.
    assert!(!observation.permission_supported);
    assert_eq!(observation.permission_provider, "");
    assert!(!observation.permission_same_identity);
    assert!(!observation.permission_original_consumed);
    assert_eq!(observation.permission_principal, "");
    assert_eq!(observation.permission_owner_agent_id, "");
    let principal = agent.caller_text("resource-caller").await?;
    check(&observation, &owner_agent_id, &principal);
    agent.assert_clean(scenario).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("90s")]
async fn moonbit_resource_secret_returned_handle_runtime(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_moonbit_resource_observation(
        last_unique_id,
        deps,
        component,
        "MoonBit secret",
        "matrix_secret_observation",
        |o, owner, principal| {
            assert_eq!(o.secret_first_provider, "moonbit");
            assert_eq!(o.secret_second_provider, "moonbit");
            assert!(o.secret_first_revealed);
            assert!(o.secret_second_revealed);
            assert_eq!(o.secret_principal, principal);
            assert_eq!(o.secret_owner_agent_id, owner);
        },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("90s")]
async fn moonbit_resource_quota_returned_handle_runtime(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_moonbit_resource_observation(
        last_unique_id,
        deps,
        component,
        "MoonBit quota",
        "matrix_quota_observation",
        |o, owner, principal| {
            assert_eq!(o.quota_provider, "moonbit");
            assert!(o.quota_reserved);
            assert!(o.quota_returned_usable);
            assert!(o.quota_original_consumed);
            assert_eq!(o.quota_principal, principal);
            assert_eq!(o.quota_owner_agent_id, owner);
        },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("90s")]
async fn moonbit_resource_typed_stream_runtime(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_moonbit_resource_observation(
        last_unique_id,
        deps,
        component,
        "MoonBit typed stream",
        "matrix_typed_stream_observation",
        |o, _, _| {
            assert_eq!(o.typed_values, [7, 16, 28]);
        },
    )
    .await
}

enum MoonBitExistingTerminalCase {
    PartialSuccess,
    PartialDeclaredError,
    ExplicitFailure,
    DualOutput,
}

async fn check_moonbit_existing_terminal_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
    case: MoonBitExistingTerminalCase,
) -> anyhow::Result<()> {
    let agent = MoonBitAgent::start(
        last_unique_id,
        deps,
        component,
        MATRIX_AGENT_TYPE,
        "moonbit-sdk-terminals",
        true,
    )
    .await?;

    let scenario = match case {
        MoonBitExistingTerminalCase::PartialSuccess => {
            let payload = b"moonbit-terminal-success".to_vec();
            let payload_value = TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::binary(BinaryRestrictions::default())),
                SchemaValue::Binary(BinaryValuePayload {
                    bytes: payload.clone(),
                    mime_type: None,
                }),
            );
            let bytes_read: u64 = agent
                .executor
                .invoke_and_await_agent(
                    &agent.component,
                    &agent.agent_id,
                    "marker_before_eof",
                    build_input_record(vec![payload_value])?,
                )
                .await?
                .into_typed()?;
            assert_eq!(bytes_read, payload.len() as u64);
            "MoonBit partial-byte success"
        }
        MoonBitExistingTerminalCase::PartialDeclaredError => {
            let declared: String = agent
                .executor
                .invoke_and_await_agent(
                    &agent.component,
                    &agent.agent_id,
                    "declared_error_completion",
                    data_value!(),
                )
                .await?
                .into_typed()?;
            assert_eq!(declared, "finished:declared:expected");
            "MoonBit partial-byte declared error"
        }
        MoonBitExistingTerminalCase::ExplicitFailure => {
            let explicit_failure: String = agent
                .executor
                .invoke_and_await_agent(
                    &agent.component,
                    &agent.agent_id,
                    "explicit_stdout_failure",
                    data_value!(),
                )
                .await?
                .into_typed()?;
            assert_eq!(explicit_failure, "resource-exhausted:ok");
            "MoonBit explicit stdout failure"
        }
        MoonBitExistingTerminalCase::DualOutput => {
            let dual: MoonBitDualOutputEvidence = agent
                .executor
                .invoke_and_await_agent(
                    &agent.component,
                    &agent.agent_id,
                    "dual_output_declared_error",
                    data_value!(),
                )
                .await?
                .into_typed()?;
            assert_eq!(dual.stdout, b"moon-out:\x00\xff");
            assert_eq!(dual.stderr, b"moon-err:\x80!");
            assert_eq!(dual.result, "declared:dual-expected");
            "MoonBit dual-output declared error"
        }
    };
    agent.assert_clean(scenario).await?;

    Ok(())
}

macro_rules! moonbit_existing_terminal_test {
    ($name:ident, $case:expr) => {
        #[test]
        #[tracing::instrument]
        #[timeout("90s")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("tool_streaming_moonbit")] component: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            check_moonbit_existing_terminal_case(last_unique_id, deps, component, $case).await
        }
    };
}

moonbit_existing_terminal_test!(
    moonbit_terminal_partial_success_runtime,
    MoonBitExistingTerminalCase::PartialSuccess
);
moonbit_existing_terminal_test!(
    moonbit_terminal_partial_declared_error_runtime,
    MoonBitExistingTerminalCase::PartialDeclaredError
);
moonbit_existing_terminal_test!(
    moonbit_terminal_explicit_failure_runtime,
    MoonBitExistingTerminalCase::ExplicitFailure
);
moonbit_existing_terminal_test!(
    moonbit_terminal_dual_output_runtime,
    MoonBitExistingTerminalCase::DualOutput
);

async fn check_moonbit_lifecycle_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
    method: &str,
    bytes: &[u8],
    stream: &str,
    result: &str,
) -> anyhow::Result<()> {
    let agent = MoonBitAgent::start(
        last_unique_id,
        deps,
        component,
        LIFECYCLE_AGENT_TYPE,
        "runtime-tuples",
        false,
    )
    .await?;

    if method == "complete" {
        let ids: Vec<String> = agent
            .executor
            .invoke_and_await_agent(
                &agent.component,
                &agent.agent_id,
                "accepted_start",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_eq!(ids.len(), 5);
        for reconstruct in [false, true] {
            if reconstruct {
                agent.executor.simulated_crash(&agent.worker_id).await?;
            }
            agent
                .executor
                .invoke_and_await_agent(
                    &agent.component,
                    &agent.agent_id,
                    "accepted_observe",
                    data_value!(ids.clone()),
                )
                .await?;
        }
    }

    let response = agent
        .executor
        .invoke_and_await_agent(&agent.component, &agent.agent_id, method, data_value!())
        .await;
    let observation: MoonBitLifecycleObservation = response?.into_typed()?;
    assert_eq!(observation.bytes, bytes, "{method} bytes");
    if method == "exception" {
        let details = observation
            .stream_terminal
            .strip_prefix(stream)
            .expect("guest trap must fail the stream");
        assert!(details.contains("wasm `unreachable` instruction executed"));
    } else {
        assert_eq!(observation.stream_terminal, stream, "{method} terminal");
    }
    assert_eq!(observation.result_terminal, result, "{method} result");
    agent
        .assert_clean(&format!("MoonBit lifecycle {method}"))
        .await?;

    if method == "exception" {
        let subsequent: MoonBitLifecycleObservation = agent
            .executor
            .invoke_and_await_agent(&agent.component, &agent.agent_id, "complete", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(subsequent.bytes, b"complete:\x00\xff");
        assert_eq!(subsequent.stream_terminal, "finished");
        assert_eq!(subsequent.result_terminal, "ok:41");
        agent
            .assert_clean("MoonBit lifecycle invocation after exception")
            .await?;
    }

    Ok(())
}

macro_rules! moonbit_lifecycle_test {
    ($name:ident, $method:literal, $bytes:expr, $stream:literal, $result:literal) => {
        #[test]
        #[tracing::instrument]
        #[timeout("45s")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("tool_streaming_moonbit_lifecycle_gol40")] component: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            check_moonbit_lifecycle_case(
                last_unique_id,
                deps,
                component,
                $method,
                $bytes,
                $stream,
                $result,
            )
            .await
        }
    };
}

moonbit_lifecycle_test!(
    moonbit_lifecycle_complete_runtime,
    "complete",
    b"complete:\x00\xff",
    "finished",
    "ok:41"
);
moonbit_lifecycle_test!(
    moonbit_lifecycle_declared_error_runtime,
    "declared",
    b"declared:\x80",
    "finished",
    "declared:planned"
);
moonbit_lifecycle_test!(
    moonbit_lifecycle_writer_abandonment_runtime,
    "writer_abandonment",
    b"abandoned:",
    "abandoned",
    "ok:43"
);

#[test]
#[tracing::instrument]
#[timeout("45s")]
async fn moonbit_lifecycle_exception_runtime(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_moonbit_lifecycle_gol40")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_moonbit_lifecycle_case(
        last_unique_id,
        deps,
        component,
        "exception",
        b"exception:",
        "failed:",
        "remote-internal",
    )
    .await
}

moonbit_lifecycle_test!(
    moonbit_lifecycle_explicit_invocation_cancellation_runtime,
    "explicit_cancellation",
    b"",
    "cancelled",
    "cancelled"
);
moonbit_lifecycle_test!(
    moonbit_lifecycle_finish_failure_runtime,
    "finish_failure",
    b"finish:",
    "consumer-cancelled",
    "consumer-cancelled"
);
moonbit_lifecycle_test!(
    moonbit_lifecycle_output_reader_cancellation_runtime,
    "output_reader_cancellation",
    b"",
    "reader-cancelled",
    "ok:53"
);
moonbit_lifecycle_test!(
    moonbit_lifecycle_dropped_observer_runtime,
    "dropped_observer",
    b"complete:\x00\xff",
    "finished",
    "observer-dropped"
);
