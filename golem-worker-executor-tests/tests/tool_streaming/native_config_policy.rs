//! Native tool config reads use the effective config scope of each calling component.

use super::support::{CALLER_AGENT_TYPE, agent_type_owner, native_streaming_definition};
use super::*;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::component::ComponentDto;
use test_r::{test, timeout};

/// The `allowed` and `denied` config entries of a component or agent, with values that start with
/// `prefix`.
fn configured(prefix: &str) -> Vec<AgentConfigEntryDto> {
    vec![
        AgentConfigEntryDto {
            path: vec!["allowed".to_string()],
            value: serde_json::json!(format!("{prefix}-allowed")).into(),
        },
        AgentConfigEntryDto {
            path: vec!["denied".to_string()],
            value: serde_json::json!(format!("{prefix}-denied")).into(),
        },
    ]
}

/// Asserts that `native_config` of `agent` reads `expected` for each config key.
async fn assert_native_config(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    expected: &[(&str, &str)],
) -> anyhow::Result<()> {
    for (key, expected) in expected {
        assert_eq!(
            executor
                .invoke_and_await_agent(component, agent, "native_config", data_value!(*key))
                .await?
                .into_typed::<String>()?,
            *expected
        );
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn chunk_f_native_config_uses_each_callers_effective_policy_without_host_broadening(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let streaming = native_streaming_definition();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        }
        .with_environment_state(&environment_state),
    )
    .await?;
    let narrowed_component = executor
        .component_dep(&context.default_environment_id, caller)
        .unique()
        .name("chunk-f-native-config-narrowed")
        .with_agent_config(CALLER_AGENT_TYPE, configured("narrowed"))
        .store()
        .await?;
    let empty_component = executor
        .component_dep(&context.default_environment_id, caller)
        .unique()
        .name("chunk-f-native-config-empty")
        .with_agent_config(CALLER_AGENT_TYPE, configured("empty"))
        .store()
        .await?;
    let owner = agent_type_owner(CALLER_AGENT_TYPE);
    let tool_name = ToolName::try_from("native-streaming").unwrap();
    for (component, scope) in [
        (
            &narrowed_component,
            ConfigKeyScope::Keys(BTreeSet::from([CanonicalAgentConfigPath(vec![
                "allowed".to_string(),
            ])])),
        ),
        (&empty_component, ConfigKeyScope::Keys(BTreeSet::new())),
    ] {
        let mut deployment = native_deployment_state(
            context.account_id,
            CALLER_AGENT_TYPE,
            streaming.clone(),
            native_test_tool_metadata(),
        );
        deployment
            .tool_bindings
            .get_mut(&owner)
            .unwrap()
            .get_mut(&tool_name)
            .unwrap()
            .config_keys_readable = scope;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            component.id,
            component.revision,
            Some(deployment),
        );
    }

    let narrowed = agent_key!(CALLER_AGENT_TYPE, "chunk-f-native-config-narrowed");
    executor
        .start_agent_with(
            &narrowed_component.id,
            narrowed.clone(),
            HashMap::new(),
            configured("override"),
        )
        .await?;
    assert_native_config(
        &executor,
        &narrowed_component,
        &narrowed,
        &[("allowed", "override-allowed"), ("denied", "denied")],
    )
    .await?;

    let empty = agent_key!(CALLER_AGENT_TYPE, "chunk-f-native-config-empty");
    executor
        .start_agent_with(
            &empty_component.id,
            empty.clone(),
            HashMap::new(),
            configured("override"),
        )
        .await?;
    assert_native_config(
        &executor,
        &empty_component,
        &empty,
        &[("allowed", "denied"), ("denied", "denied")],
    )
    .await?;
    Ok(())
}
