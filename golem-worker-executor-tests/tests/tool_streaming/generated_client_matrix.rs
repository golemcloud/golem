// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    RustProviderFixture, agent_caller_text, environment_string_secret, extracted_metadata,
};
use super::*;
use golem_common::model::component::ComponentDto;
use golem_common::schema::tool::Tool;
use golem_worker_executor_test_utils::Teardown;
use test_r::{test, timeout};

/// The OIDC issuer of the users that call the matrix agents.
pub(super) const MATRIX_OIDC_ISSUER: &str = "https://matrix-conformance.test";

/// A user of [`MATRIX_OIDC_ISSUER`] with the subject `subject` and no claims.
pub(super) fn matrix_user(subject: &str) -> Caller {
    callers::user_with_claims(MATRIX_OIDC_ISSUER, subject, "{}")
}

#[derive(Debug, FromSchema)]
struct MatrixObservation {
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

struct MatrixFixture<'a> {
    language: &'static str,
    component: &'a PrecompiledComponent,
    agent_type: &'static str,
    method: &'static str,
}

/// The executor of the matrix test and its environment state service.
struct MatrixHarness {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
}

fn assert_matrix_observation(
    observation: &MatrixObservation,
    caller: &str,
    provider: &str,
    expected_caller: &str,
    owner_agent_id: &str,
) {
    let path = format!("matrix[{caller}->{provider}]");
    assert_eq!(observation.provider, provider, "{path}.provider");
    assert_eq!(observation.command, "artifact/inspect", "{path}.command");
    assert_eq!(
        observation.normalized_source, "MATRIX.SAMPLE",
        "{path}.normalizedSource"
    );
    assert_eq!(observation.weighted_size, 108, "{path}.weightedSize");
    assert_eq!(
        observation.label_summary, "south|east|north",
        "{path}.labelSummary"
    );
    assert_eq!(observation.principal, expected_caller, "{path}.principal");
    assert_eq!(
        observation.owner_agent_id, owner_agent_id,
        "{path}.ownerAgentId"
    );
    assert_eq!(
        observation.error_field, "request.source",
        "{path}.errorField"
    );
    assert_eq!(
        observation.error_reason, "unsupported source",
        "{path}.errorReason"
    );
    assert!(
        !observation.error_retryable,
        "{path}.errorRetryable: expected false, got true"
    );
}

#[test]
#[tracing::instrument]
#[timeout("10m")]
async fn generated_clients_invoke_every_sdk_provider_and_preserve_runtime_identity(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] rust_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] rust_caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_ts_provider")] typescript_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_ts_caller")] typescript_caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_scala")] scala: &PrecompiledComponent,
    #[tagged_as("tool_streaming_moonbit")] moonbit: &PrecompiledComponent,
    #[tagged_as("tool_streaming_effect_provider")] effect_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_effect_caller")] effect_caller: &PrecompiledComponent,
    #[tagged_as("tool_streaming_go_provider")] go_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_go_caller")] go_caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    environment_state.set_agent_secret(environment_string_secret(
        context.default_environment_id,
        "secret",
        "matrix-secret-value",
    ));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_environment_state(&environment_state),
    )
    .await?;
    let harness = MatrixHarness {
        context,
        environment_state,
        executor,
    };

    let provider = |language, component| MatrixFixture {
        language,
        component,
        agent_type: "",
        method: "",
    };
    let providers = [
        provider("rust", rust_provider),
        provider("typescript", typescript_provider),
        provider("scala", scala),
        provider("moonbit", moonbit),
        provider("effect", effect_provider),
        provider("go", go_provider),
    ];
    let caller = |language, component, agent_type| MatrixFixture {
        language,
        component,
        agent_type,
        method: "matrix_core_observation",
    };
    let callers = [
        caller("rust", rust_caller, "ToolStreamingCaller"),
        caller("typescript", typescript_caller, "TsToolStreamingCaller"),
        caller("scala", scala, "ScalaToolStreamingCaller"),
        caller("moonbit", moonbit, "MoonBitToolStreamingCaller"),
        caller("effect", effect_caller, "EffectToolStreamingCaller"),
        caller("go", go_caller, "GoToolStreamingCaller"),
    ];

    let environment_id = harness.context.default_environment_id;
    let mut stored_providers = Vec::with_capacity(providers.len());
    let mut provider_tools = Vec::with_capacity(providers.len());
    for provider in &providers {
        stored_providers.push(
            harness
                .executor
                .component_dep(&environment_id, provider.component)
                .store()
                .await?,
        );
        provider_tools.push(
            extracted_metadata(deps, &provider.component.wasm_name)
                .await?
                .tools,
        );
    }
    let mut stored_callers = Vec::with_capacity(callers.len());
    for caller in &callers {
        stored_callers.push(
            harness
                .executor
                .component_dep(&environment_id, caller.component)
                .store()
                .await?,
        );
    }

    for (caller_index, caller) in callers.iter().enumerate() {
        for (provider_index, provider) in providers.iter().enumerate() {
            run_matrix_pair(
                &harness,
                caller,
                &stored_callers[caller_index],
                provider,
                &stored_providers[provider_index],
                provider_tools[provider_index].clone(),
                provider_index == (caller_index + 1) % providers.len(),
            )
            .await?;
        }
    }

    Ok(())
}

/// Deploys the tools of `provider` to `caller` and checks the observation of `caller` as one
/// user. With `rotate_user`, a second user calls too: the principal follows the runtime caller,
/// and the owner agent does not.
async fn run_matrix_pair(
    harness: &MatrixHarness,
    caller: &MatrixFixture<'_>,
    caller_component: &ComponentDto,
    provider: &MatrixFixture<'_>,
    provider_component: &ComponentDto,
    provider_tools: Vec<Tool>,
    rotate_user: bool,
) -> anyhow::Result<()> {
    let executor = &harness.executor;
    let context = &harness.context;
    harness.environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            ToolDeployment::new(context.account_id, provider_component)
                .tools(provider_tools)
                .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
                .bound_to(caller.agent_type)
                .build(),
        ),
    );

    let agent_id = agent_key!(
        caller.agent_type,
        format!("matrix-{}-{}", caller.language, provider.language)
    );
    let calling_agent = crate::agent::keyed_agent_id(caller_component.environment_id, &agent_id);
    let owner_agent_id = calling_agent.agent_id.to_string();
    let observation: MatrixObservation = executor
        .invoke_and_await_agent_as_caller(
            caller_component,
            &agent_id,
            matrix_user("matrix-caller-a"),
            caller.method,
            data_value!(),
        )
        .await?
        .into_typed()?;
    // The provider sees the user as the original caller and the calling agent as the
    // immediate one.
    let calling_agent_text = agent_caller_text(
        executor,
        &calling_agent,
        &agent_id.agent_type,
        context.default_environment_id,
    )
    .await?;
    assert_matrix_observation(
        &observation,
        caller.language,
        provider.language,
        &format!(
            "{}|{calling_agent_text}",
            callers::user_text(MATRIX_OIDC_ISSUER, "matrix-caller-a")
        ),
        &owner_agent_id,
    );

    if matches!(caller.language, "typescript" | "scala" | "effect" | "go") {
        let ids: Vec<String> = executor
            .invoke_and_await_agent_as_caller(
                caller_component,
                &agent_id,
                matrix_user("matrix-caller-a"),
                "accepted_matrix_start",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_eq!(ids.len(), 3);
        for id in &ids {
            let id: golem_common::model::OwnedInvocationId = id.parse().unwrap();
            assert_eq!(id.agent_id(), Some(&calling_agent.agent_id));
        }
        for reconstruct in [false, true] {
            if reconstruct {
                executor.simulated_crash(&calling_agent).await?;
            }
            let accepted: MatrixObservation = executor
                .invoke_and_await_agent_as_caller(
                    caller_component,
                    &agent_id,
                    matrix_user("matrix-caller-a"),
                    "accepted_matrix_observe",
                    data_value!(ids.clone()),
                )
                .await?
                .into_typed()?;
            assert_matrix_observation(
                &accepted,
                caller.language,
                provider.language,
                &format!(
                    "{}|{calling_agent_text}",
                    callers::user_text(MATRIX_OIDC_ISSUER, "matrix-caller-a")
                ),
                &owner_agent_id,
            );
        }
    }

    if rotate_user {
        let second_observation: MatrixObservation = executor
            .invoke_and_await_agent_as_caller(
                caller_component,
                &agent_id,
                matrix_user("matrix-caller-b"),
                caller.method,
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_matrix_observation(
            &second_observation,
            caller.language,
            provider.language,
            &format!(
                "{}|{calling_agent_text}",
                callers::user_text(MATRIX_OIDC_ISSUER, "matrix-caller-b")
            ),
            &owner_agent_id,
        );
        let original = |principal: &str| principal.split('|').next().unwrap().to_string();
        assert_ne!(
            original(&observation.principal),
            original(&second_observation.principal),
            "matrix[{}->{}].principal must follow the runtime caller",
            caller.language,
            provider.language
        );
        assert_eq!(
            observation.owner_agent_id, second_observation.owner_agent_id,
            "matrix[{}->{}].ownerAgentId must not follow the runtime caller",
            caller.language, provider.language
        );
    }
    Ok(())
}

/// A Go caller gives a tool a pipe nobody writes as its stdin, and the tool
/// returns without reading it. The stream closing tells the caller's stdin
/// pump that nobody consumes the pipe, so the pump closes it and releases the
/// call's handles instead of waiting in a Read forever.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn go_caller_closes_the_stdin_a_tool_does_not_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_go_provider")] go_provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_go_caller")] go_caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        go_provider,
        go_caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(
        ToolDeployment::new(fixture.context.account_id, &fixture.provider)
            .tools(fixture.provider_metadata.tools.clone())
            .bound_to("GoToolStreamingCaller")
            .build(),
    );

    let agent_id = agent_key!("GoToolStreamingCaller", "stdin-released");
    let released: bool = fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &agent_id, "stdin_released", data_value!())
        .await?
        .into_typed()?;
    assert!(
        released,
        "the caller's stdin pipe stayed open after the tool returned without reading it"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn go_native_tool_calls_preserve_cancellation_streams_and_accepted_handles(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_go_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture
        .environment_state
        .set_agent_secret(environment_string_secret(
            fixture.context.default_environment_id,
            "secret",
            "native-lifecycle-secret",
        ));
    fixture.deploy(fixture.provider_deployment_bound_to("GoToolNativeLifecycleCaller"));
    let agent_id = agent_key!("GoToolNativeLifecycleCaller", "native-lifecycle");
    for after_start in [false, true] {
        let observation: String = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &agent_id,
                "native_cancel_stream",
                data_value!(after_start),
            )
            .await?
            .into_typed()?;
        assert_eq!(observation, "cancelled:control");
    }
    let owned: String = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "native_cancel_owned",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert!(matches!(
        owned.as_str(),
        "cancelled:control" | "completed:control"
    ));
    for fail in [false, true] {
        let observation: String = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &agent_id,
                "native_detach_owned",
                data_value!(fail),
            )
            .await?
            .into_typed()?;
        assert_eq!(observation, "detached:control");
    }
    let streams: String = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "native_concurrent_streams",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(streams, "cancelled|marker:sibling|control");
    let accepted: Vec<String> = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "native_accepted_handles",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(accepted.len(), 4);
    let owner = crate::agent::keyed_agent_id(fixture.caller.environment_id, &agent_id);
    for id in &accepted {
        let id: golem_common::model::OwnedInvocationId = id.parse().unwrap();
        assert_eq!(id.agent_id(), Some(&owner.agent_id));
    }
    let mut executor = fixture.executor;
    for reconstruct in [false, true] {
        if reconstruct {
            executor = executor.restart(Teardown::Drop).await?;
        }
        let rebuilt: Vec<String> = executor
            .invoke_and_await_agent(
                &fixture.caller,
                &agent_id,
                "native_accepted_rebuild",
                data_value!(
                    accepted[0].clone(),
                    accepted[2].clone(),
                    accepted[3].clone()
                ),
            )
            .await?
            .into_typed()?;
        assert_eq!(
            rebuilt,
            [
                "no-stream:accepted",
                "no-stream:scheduled-accepted",
                "rejected|request.source|unsupported source|false"
            ]
        );
    }
    Ok(())
}
