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

use super::standalone_fixture::{
    BaselineOwnerComponentService, BaselineOwnerPlugins, configure_standalone_declarations,
};
use super::support::{
    CALLER_AGENT_TYPE, ProbeEffectServer, RUST_MIDDLEWARE_RECORDED_NAME, RUST_MIDDLEWARE_WASM,
    ReorderedToolActivationService, empty_middleware_parameters, extracted_metadata,
    install_middleware_chain_from_source, parameterized_middleware_parameters,
    rust_provider_deployment, start_native_order_http_server,
};
use super::*;
use golem_api_grpc::proto::golem::worker::InvocationSessionResult;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ActivatePluginRequest, DeactivatePluginRequest, activate_plugin_response,
    deactivate_plugin_response,
};
use golem_common::model::agent::AgentInvocationPayload;
use golem_common::model::agent::extraction::ExtractedComponentMetadata;
use golem_common::model::component::{
    ComponentDto, ComponentId, InstalledPlugin, PluginInstallationId, PluginPriority,
};
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId;
use golem_common::model::plugin_registration::PluginRegistrationId;
use golem_common::model::tool::ToolActivationSnapshot;
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentInvocation, InvocationRequestOperation};
use golem_common::serialization::deserialize;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::oplog::OplogOps;
use golem_worker_executor_test_utils::standalone_tool::AttachedToolSession;
use golem_worker_executor_test_utils::{AgentInitializationEnqueueGateHandle, Teardown};
use std::collections::HashSet;
use test_r::test;

/// The tool of the Rust provider that the lifecycle middleware wraps.
const PROBE_TOOL_NAME: &str = "middleware-probe";

/// The effect server of the probe middleware and the promise checkpoints of the middleware.
struct MiddlewareServers {
    probe: ProbeEffectServer,
    promises: PromiseCheckpointServer,
}

impl MiddlewareServers {
    async fn start() -> anyhow::Result<Self> {
        let probe = ProbeEffectServer::start().await?;
        let promises = PromiseCheckpointServer::start().await?;
        Ok(Self { probe, promises })
    }
}

/// Installs on `deployment` a chain of `tool_name` of the middleware `name` of the stored Rust
/// middleware `middleware`, with empty parameters, on the canonical declaration chain.
fn install_baseline_chain(
    deployment: &mut ToolDeploymentState,
    middleware: &ComponentDto,
    metadata: &ExtractedComponentMetadata,
    tool_name: &ToolName,
    name: &str,
    _component_id: ComponentId,
) {
    let definition = metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == name)
        .unwrap_or_else(|| panic!("the Rust middleware exports `{name}`"));
    install_middleware_chain_from_source(
        deployment,
        &AgentTypeName(CALLER_AGENT_TYPE.into()),
        tool_name,
        middleware.id,
        middleware.revision,
        RUST_MIDDLEWARE_RECORDED_NAME,
        &metadata.tool_middlewares,
        vec![(
            definition.name.as_str(),
            empty_middleware_parameters(definition),
        )],
    );
}

/// Sets the declaration parameters of `tool_name` to `{"marker": marker}`.
fn set_binding_marker(
    deployment: &mut ToolDeploymentState,
    _owner: &ToolBindingOwner,
    tool_name: &ToolName,
    marker: &str,
) {
    deployment
        .registered_tools
        .get_mut(tool_name)
        .unwrap()
        .registration
        .configuration
        .binding
        .parameters = NormalizedJsonValue::new(serde_json::json!({ "marker": marker }));
}

/// The last oplog processor checkpoint of `installation_id` in `entries`.
fn latest_processor_checkpoint(
    entries: &[OplogEntry],
    installation_id: PluginInstallationId,
) -> Option<&OplogEntry> {
    entries.iter().rev().find(|entry| {
        matches!(entry,
            OplogEntry::OplogProcessorCheckpoint { installation_id: id, .. }
                if *id == installation_id
        )
    })
}

/// The caller component of the standalone middleware test, and the environment that deploys
/// its tools.
struct ChainScene<'a> {
    context: &'a TestContext,
    environment: &'a TestEnvironmentStateService,
    component: &'a ComponentDto,
}

impl ChainScene<'_> {
    fn deploy(&self, deployment: &ToolDeploymentState) {
        self.environment.set_tool_deployment(
            self.context.default_environment_id,
            self.component.id,
            self.component.revision,
            Some(deployment.clone()),
        );
    }
}

/// The components that the standalone middleware test stores, in store order.
struct StoredComponents {
    provider: ComponentDto,
    component: ComponentDto,
    middleware: ComponentDto,
}

/// The deployment of the standalone middleware test: the lifecycle middleware around
/// [`PROBE_TOOL_NAME`], reachable from the agent type for the hosted owner.
struct BaselineChain {
    deployment: ToolDeploymentState,
    baseline: ToolBindingOwner,
    tool_name: ToolName,
    type_id: TypeId,
    middleware_metadata: ExtractedComponentMetadata,
    /// The processor plugins `a`, `b`, `c`, `d` and `x`.
    plugins: Vec<InstalledPlugin>,
}

/// Builds the baseline chain: the tool provisions plugins `a` and `b`, the lifecycle occurrence
/// provisions a repeated `a`, `c` and `d`, and the declaration carries the marker
/// `accepted-before-redeploy`.
async fn build_baseline_and_hosted_deployment(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    provider: &PrecompiledComponent,
    stored: &StoredComponents,
    plugins: Vec<InstalledPlugin>,
    probe: &ProbeEffectServer,
    processor_effects: &ProcessorEffects,
) -> anyhow::Result<BaselineChain> {
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    let middleware_metadata = extracted_metadata(deps, RUST_MIDDLEWARE_WASM).await?;
    let tool_name = ToolName::try_from(PROBE_TOOL_NAME).unwrap();
    let mut deployment =
        rust_provider_deployment(context.account_id, &stored.provider, metadata.tools)
            .bound_to(CALLER_AGENT_TYPE)
            .build();
    install_baseline_chain(
        &mut deployment,
        &stored.middleware,
        &middleware_metadata,
        &tool_name,
        "streaming-lifecycle",
        stored.component.id,
    );
    let baseline = ToolBindingOwner::ComponentBaseline {
        component_id: stored.component.id,
    };
    configure_standalone_declarations(&mut deployment);
    let provision = &mut deployment
        .registered_tools
        .get_mut(&tool_name)
        .unwrap()
        .registration
        .configuration
        .provision;
    provision.plugins = plugins[..2].to_vec();
    provision.env.extend(probe.env());
    let mut repeated_a = plugins[0].clone();
    repeated_a.parameters.insert(
        "callback-url".into(),
        serde_json::json!(processor_effects.url("duplicate-a")).to_string(),
    );
    deployment
        .tool_declaration_middleware_chains
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[0]
        .provision
        .plugins = vec![repeated_a, plugins[2].clone(), plugins[3].clone()];
    set_binding_marker(
        &mut deployment,
        &baseline,
        &tool_name,
        "accepted-before-redeploy",
    );
    let type_id = deployment.registered_tools[&tool_name].type_id;
    let agent_owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName(CALLER_AGENT_TYPE.into()),
    };
    assert!(deployment.tool_bindings.contains_key(&agent_owner));
    Ok(BaselineChain {
        deployment,
        baseline,
        tool_name,
        type_id,
        middleware_metadata,
        plugins,
    })
}

/// A hosted owner calls the tool through the agent type's chain: the leaf runs once, and only
/// the agent plugin `y` processes the owner.
async fn assert_hosted_owner_uses_agent_plugins(
    executor: &TestWorkerExecutor,
    scene: &ChainScene<'_>,
    chain: &BaselineChain,
    probe: &mut ProbeEffectServer,
    processor_effects: &mut ProcessorEffects,
    hosted_plugin: &InstalledPlugin,
) -> anyhow::Result<()> {
    let hosted = executor
        .start_agent_with(
            &scene.component.id,
            agent_key!(CALLER_AGENT_TYPE, "processor-hosted"),
            probe.env(),
            Vec::new(),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&hosted).await?.fingerprint;
    let hosted_key = IdempotencyKey::fresh();
    let hosted_call = executor
        .standalone_tool(
            scene.component,
            chain.type_id,
            PROBE_TOOL_NAME,
            "apply",
            &hosted_key,
            ToolValueInput {
                value: "lifecycle-effect(hosted)".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    let mut hosted_request = hosted_call.request;
    hosted_request.target = Some(id_target(&hosted));
    hosted_request.idempotency_key = Some(hosted_key.into());
    hosted_request.expected_callee_fingerprint = Some(fingerprint.0.into());
    hosted_request.external_tool.as_mut().unwrap().fresh_owner = false;
    let hosted_result = executor.invoke_agent_session(hosted_request).await?;
    assert_eq!(
        tool_result_value(hosted_result)?,
        SchemaValue::String("leaf(lifecycle-effect(hosted))".into())
    );
    assert_eq!(
        within(
            SETTLE_TIMEOUT,
            "the hosted leaf effect",
            probe.effects.recv()
        )
        .await?
        .expect("hosted leaf effect"),
        "lifecycle-effect(hosted)"
    );
    processor_effects.wait_for(&hosted, &["y"]).await?;
    let hosted_entries = executor.stored_oplog(&hosted.agent_id).await;
    let OplogEntry::Create { parameters, .. } = &hosted_entries[0] else {
        panic!("missing hosted Create");
    };
    assert_eq!(
        parameters.initial_active_plugins,
        [hosted_plugin.installation_id]
            .into_iter()
            .collect::<HashSet<_>>()
    );
    assert!(
        processor_effects
            .observed
            .iter()
            .filter(|(_, body)| body["source_worker_id"] == hosted.agent_id.to_string())
            .all(|(label, _)| label == "y")
    );
    Ok(())
}

/// Restarts the executor while the accepted middleware waits before and after its leaf. At the
/// first checkpoint the leaf has not run, and the baseline is redeployed with the
/// parameterized middleware, new processor callbacks, and no occurrence plugins; at the second
/// checkpoint the leaf effect ran once. Returns the last executor.
async fn survive_restarts_at_lifecycle_checkpoints(
    mut executor: TestWorkerExecutor,
    scene: &ChainScene<'_>,
    owner: &OwnedAgentId,
    chain: &mut BaselineChain,
    servers: &mut MiddlewareServers,
    processor_effects: &ProcessorEffects,
) -> anyhow::Result<TestWorkerExecutor> {
    for checkpoint_name in ["lifecycle-before-leaf", "lifecycle-after-leaf"] {
        let promise = wait_for_accepted_middleware_to_suspend(
            &executor,
            owner,
            &mut servers.promises,
            checkpoint_name,
        )
        .await?;
        executor = executor.restart(Teardown::Drop).await?;
        if checkpoint_name == "lifecycle-before-leaf" {
            // Before leaf, even after reconstruction → no external effect yet.
            assert!(
                servers.probe.effects.try_recv().is_err(),
                "leaf has not run at the before-leaf checkpoint"
            );
            redeploy_parameterized_middleware(
                &mut chain.deployment,
                &chain.baseline,
                &chain.tool_name,
                &chain.middleware_metadata,
            )?;
            let provision = &mut chain
                .deployment
                .registered_tools
                .get_mut(&chain.tool_name)
                .unwrap()
                .registration
                .configuration
                .provision;
            for plugin in &mut provision.plugins {
                plugin.parameters =
                    processor_effects.parameters(&format!("new-{}", plugin.installation_name));
            }
            chain
                .deployment
                .tool_declaration_middleware_chains
                .get_mut(&chain.tool_name)
                .unwrap()
                .occurrences[0]
                .provision
                .plugins
                .clear();
            scene.deploy(&chain.deployment);
        } else {
            // After leaf, even after reconstruction → exactly one observed effect.
            assert_eq!(
                servers.probe.effects.try_recv()?.as_str(),
                "lifecycle-effect(suspend(standalone-73))"
            );
        }
        executor
            .complete_promise(&scene.context.default_environment_id, &promise, vec![])
            .await?;
    }
    Ok(executor)
}

/// A new key after the redeployment uses the parameterized middleware, the new binding
/// parameters and only the tool plugins `a` and `b`, with their new callbacks; the original
/// owner keeps its pinned processors.
async fn assert_fresh_key_uses_redeployed_middleware(
    executor: &TestWorkerExecutor,
    scene: &ChainScene<'_>,
    chain: &BaselineChain,
    owner: &OwnedAgentId,
    input: TypedSchemaValue,
    probe: &mut ProbeEffectServer,
    processor_effects: &mut ProcessorEffects,
) -> anyhow::Result<()> {
    let new_key = IdempotencyKey::new("after-baseline-redeploy".into());
    let fresh_call = executor
        .standalone_tool(
            scene.component,
            chain.type_id,
            PROBE_TOOL_NAME,
            "apply",
            &new_key,
            input,
        )
        .await?;
    let new_owner = fresh_call.owned.clone();
    let fresh = fresh_call.result(executor).await?;
    // New key after redeployment → new middleware and parameters, no old lifecycle effect.
    assert_eq!(
        tool_result_value(fresh)?,
        SchemaValue::String("leaf(typed-prefix[first,second](suspend(standalone-73)))".into())
    );
    assert_eq!(
        accepted_activation(executor, &new_owner)
            .await?
            .binding
            .parameters
            .0,
        serde_json::json!({"marker": "fresh-after-redeploy"})
    );
    let fresh_permissions = accepted_activation(executor, &new_owner)
        .await?
        .registered_tool
        .configuration
        .initial_permissions;
    assert_eq!(
        fresh_permissions,
        chain.deployment.registered_tools[&chain.tool_name]
            .registration
            .configuration
            .initial_permissions
    );
    assert_ne!(
        fresh_permissions,
        accepted_activation(executor, owner)
            .await?
            .registered_tool
            .configuration
            .initial_permissions,
        "a new key uses the redeployed card while the restarted owner retains its accepted card"
    );
    assert!(
        probe.effects.try_recv().is_err(),
        "the new configuration does not execute the lifecycle effect"
    );
    assert_eq!(
        accepted_activation(executor, &new_owner)
            .await?
            .processor_plugins()
            .count(),
        2
    );
    let new_entries = executor.stored_oplog(&new_owner.agent_id).await;
    let OplogEntry::Create { parameters, .. } = &new_entries[0] else {
        panic!("missing new owner Create");
    };
    assert_eq!(
        parameters.initial_active_plugins,
        chain.plugins[..2]
            .iter()
            .map(|plugin| plugin.installation_id)
            .collect::<HashSet<_>>()
    );
    processor_effects
        .wait_for(&new_owner, &["new-a", "new-b"])
        .await?;
    assert!(
        processor_effects
            .observed
            .iter()
            .filter(|(_, body)| body["source_worker_id"] == new_owner.agent_id.to_string())
            .all(|(label, _)| label == "new-a" || label == "new-b")
    );
    assert!(
        processor_effects
            .observed
            .iter()
            .filter(|(_, body)| body["source_worker_id"] == owner.agent_id.to_string())
            .all(|(label, _)| ["a", "b", "c", "d"].contains(&label.as_str()))
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_middleware_waits_survive_restarts_before_and_after_leaf(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::for_context(&context));
    let baseline_plugins = Arc::new(std::sync::RwLock::new(BaselineOwnerPlugins::default()));
    let mut processor_effects = ProcessorEffects::start().await?;
    let mut servers = MiddlewareServers::start().await?;
    let extra_env: BTreeMap<String, String> = servers
        .promises
        .agent_env("MIDDLEWARE")
        .into_iter()
        .chain(servers.probe.env())
        .collect();
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new({
            let baseline_plugins = baseline_plugins.clone();
            let extra_env = extra_env.clone();
            move |inner| {
                Arc::new(BaselineOwnerComponentService {
                    inner,
                    owner_loads: Default::default(),
                    http_port: 0,
                    plugins: baseline_plugins.clone(),
                    extra_env: extra_env.clone(),
                })
            }
        })),
        ..TestExecutorOverrides::configured(|config| {
            config.oplog.plugin_max_commit_count = 1;
            config.oplog.plugin_max_elapsed_time = Duration::from_millis(100);
        })
    }
    .with_environment_state(&environment)
    .with_agent_sockets();
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let stored = StoredComponents {
        provider: executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?,
        component: executor
            .component_dep(&context.default_environment_id, caller)
            .name("virtual-native-policy")
            .store()
            .await?,
        middleware: executor
            .component(&context.default_environment_id, RUST_MIDDLEWARE_WASM)
            .store()
            .await?,
    };
    let processor = executor
        .component(&context.default_environment_id, "oplog_processor_release")
        .store()
        .await?;
    let plugins: Vec<_> = ["a", "b", "c", "d", "x"]
        .into_iter()
        .map(|name| processor_effects.plugin(&context, &processor, name))
        .collect();
    let hosted_plugin = processor_effects.plugin(&context, &processor, "y");
    *baseline_plugins.write().unwrap() = BaselineOwnerPlugins {
        baseline: vec![plugins[4].clone()],
        agent: vec![hosted_plugin.clone()],
    };
    let mut chain = build_baseline_and_hosted_deployment(
        deps,
        &context,
        provider,
        &stored,
        plugins,
        &servers.probe,
        &processor_effects,
    )
    .await?;
    for tool in chain.deployment.registered_tools.values_mut() {
        tool.registration
            .configuration
            .provision
            .env
            .extend(extra_env.clone());
    }
    let scene = ChainScene {
        context: &context,
        environment: &environment,
        component: &stored.component,
    };
    scene.deploy(&chain.deployment);

    assert_hosted_owner_uses_agent_plugins(
        &executor,
        &scene,
        &chain,
        &mut servers.probe,
        &mut processor_effects,
        &hosted_plugin,
    )
    .await?;

    // The standalone call pins the tool and occurrence plugins at acceptance.
    let key = IdempotencyKey::fresh();
    let input = ToolValueInput {
        value: "suspend(standalone-73)".into(),
    }
    .into_typed_schema_value()?;
    let call = executor
        .standalone_tool(
            &stored.component,
            chain.type_id,
            PROBE_TOOL_NAME,
            "apply",
            &key,
            input.clone(),
        )
        .await?;
    let owner = call.owned.clone();
    call.start(&executor).await?;
    let original_pin = accepted_activation(&executor, &owner).await?;
    assert_eq!(
        original_pin
            .processor_plugins()
            .cloned()
            .collect::<Vec<_>>(),
        chain.plugins[..4]
    );

    let executor = survive_restarts_at_lifecycle_checkpoints(
        executor,
        &scene,
        &owner,
        &mut chain,
        &mut servers,
        &processor_effects,
    )
    .await?;

    // Accepted middleware survives redeployment → original result/configuration, no repeated leaf.
    let completed = call.result(&executor).await?;
    assert_eq!(
        tool_result_value(completed)?,
        SchemaValue::String("lifecycle(leaf(lifecycle-effect(suspend(standalone-73))))".into())
    );
    assert!(
        servers.probe.effects.try_recv().is_err(),
        "replay must not repeat the leaf effect"
    );
    let oplog = executor.get_oplog(&owner, OplogIndex::INITIAL).await?;
    assert_eq!(oplog.invocation_starts().len(), 1);
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    OplogRules::of(&oplog)
        .calls(Calls::all())
        .each_has(Terminals::at_least(1).after_start())
        .check();
    OplogShape::of(&oplog).assert_settled();
    assert_eq!(accepted_activation(&executor, &owner).await?, original_pin);
    processor_effects
        .wait_for(&owner, &["a", "b", "c", "d"])
        .await?;
    assert!(
        processor_effects
            .observed
            .iter()
            .all(|(label, _)| label != "x" && label != "duplicate-a")
    );
    assert_standalone_plugin_mutation_refused(&executor, &owner).await?;
    assert_eq!(
        accepted_activation(&executor, &owner)
            .await?
            .binding
            .parameters
            .0,
        serde_json::json!({"marker": "accepted-before-redeploy"})
    );

    assert_fresh_key_uses_redeployed_middleware(
        &executor,
        &scene,
        &chain,
        &owner,
        input,
        &mut servers.probe,
        &mut processor_effects,
    )
    .await?;
    drop(servers);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn hosted_declaration_pin_survives_redeploy_and_agent_update_until_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut servers = MiddlewareServers::start().await?;
    let fixture = super::support::RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default().with_agent_sockets(),
    )
    .await?;
    let executor = &fixture.executor;
    let middleware = fixture
        .store_middleware(deps, "hosted-pin-middleware")
        .await?;
    let tool_name = ToolName::try_from(PROBE_TOOL_NAME).unwrap();
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName(CALLER_AGENT_TYPE.into()),
    };
    let mut deployment = fixture.provider_deployment();
    install_baseline_chain(
        &mut deployment,
        &middleware.component,
        &middleware.metadata,
        &tool_name,
        "streaming-lifecycle",
        fixture.caller.id,
    );
    set_binding_marker(
        &mut deployment,
        &owner,
        &tool_name,
        "accepted-before-redeploy",
    );
    fixture.deploy(deployment.clone());
    let env = servers
        .promises
        .agent_env("MIDDLEWARE")
        .into_iter()
        .chain(servers.probe.env())
        .collect();
    let hosted = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_key!(CALLER_AGENT_TYPE, "hosted-pin-lifetime"),
            env,
            Vec::new(),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&hosted).await?.fingerprint;
    let key = IdempotencyKey::fresh();
    let mut call = executor
        .standalone_tool(
            &fixture.caller,
            deployment.registered_tools[&tool_name].type_id,
            PROBE_TOOL_NAME,
            "apply",
            &key,
            ToolValueInput {
                value: "suspend(hosted-pin)".into(),
            }
            .into_typed_schema_value()?,
        )
        .await?;
    call.request.target = Some(id_target(&hosted));
    call.request.idempotency_key = Some(key.into());
    call.request.expected_callee_fingerprint = Some(fingerprint.0.into());
    call.request.external_tool.as_mut().unwrap().fresh_owner = false;
    call.start(executor).await?;
    let before = servers.promises.reach("lifecycle-before-leaf").await?;
    executor
        .wait_for_status(&hosted, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor
        .active_agent(&hosted)
        .await
        .expect("hosted owner")
        .execution()
        .oplog();
    let mut accepted = None;
    for entry in executor.stored_oplog(&hosted.agent_id).await {
        let OplogEntry::PendingAgentInvocation {
            operation, payload, ..
        } = entry
        else {
            continue;
        };
        if let AgentInvocationPayload::ExternalTool { activation, .. } = oplog
            .download_request(operation.as_ref().clone(), payload)
            .await
            .map_err(anyhow::Error::msg)?
        {
            accepted = Some(activation);
        }
    }
    let accepted = accepted.expect("accepted hosted activation");
    assert_eq!(
        accepted.binding.parameters.0,
        serde_json::json!({"marker": "accepted-before-redeploy"})
    );
    redeploy_parameterized_middleware(&mut deployment, &owner, &tool_name, &middleware.metadata)?;
    fixture.deploy(deployment.clone());
    let updated = executor
        .update_component(&fixture.caller.id, &caller.wasm_name)
        .await?;
    fixture.environment_state.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.caller.id,
        updated.revision,
        Some(deployment.clone()),
    );
    executor
        .auto_update_worker(&hosted, updated.revision, false)
        .await?;
    golem_test_framework::dsl::poll_until(
        SETTLE_TIMEOUT,
        Duration::from_millis(20),
        "hosting agent update",
        || async {
            let metadata = executor.get_worker_metadata(&hosted).await?;
            Ok(if metadata.component_revision == updated.revision {
                Ok(())
            } else {
                Err(format!(
                    "component revision {}",
                    metadata.component_revision
                ))
            })
        },
    )
    .await?;
    assert!(
        servers.probe.effects.try_recv().is_err(),
        "the leaf is still held after update"
    );
    executor
        .complete_promise(
            &fixture.context.default_environment_id,
            &PromiseId {
                agent_id: hosted.agent_id,
                fingerprint,
                oplog_idx: before.oplog_index,
            },
            Vec::new(),
        )
        .await?;
    servers.promises.reach("lifecycle-after-leaf").await?;
    assert_eq!(
        servers.probe.effects.try_recv()?,
        "lifecycle-effect(suspend(hosted-pin))"
    );
    assert!(
        servers.probe.effects.try_recv().is_err(),
        "update/replay must not repeat the leaf"
    );
    executor
        .wait_for_status(&hosted, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let mut attached = executor
        .open_unvalidated_session(call.request.clone())
        .await?;
    assert!(matches!(
        attached.next().await?,
        Some(invocation_response::Response::Accepted(_))
    ));
    executor.delete_worker(&hosted).await?;
    within(SETTLE_TIMEOUT, "hosted deletion terminal", async {
        while let Some(response) = attached.next().await? {
            match response {
                invocation_response::Response::Finished(completion) => {
                    let Some(invocation_session_completion::Outcome::Failure(failure)) =
                        completion.outcome
                    else {
                        anyhow::bail!("deleted invocation must fail");
                    };
                    let error = WorkerExecutorError::try_from(
                        failure.worker_error.expect("deletion worker error"),
                    )
                    .map_err(anyhow::Error::msg)?;
                    assert!(
                        match &error {
                            WorkerExecutorError::Interrupted { .. }
                            | WorkerExecutorError::AgentNotFound { .. } => true,
                            WorkerExecutorError::InvalidRequest { details } => {
                                details == "Worker is being deleted"
                            }
                            _ => false,
                        },
                        "unexpected deletion failure: {error:?}"
                    );
                    return Ok(());
                }
                invocation_response::Response::Ready(_) => {}
                other => anyhow::bail!("unexpected deleted invocation response: {other:?}"),
            }
        }
        anyhow::bail!("deleted invocation closed without its terminal")
    })
    .await??;
    assert!(executor.get_worker_metadata_opt(&hosted).await?.is_none());
    assert!(servers.probe.effects.try_recv().is_err());
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_concurrent_candidates_use_the_winning_create_for_body_and_processors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let discovery = Arc::new(ReorderedToolActivationService::default());
    let StandaloneSetup { fixture, executor } = StandaloneFixture::start_with_environment(
        last_unique_id,
        deps,
        provider,
        caller,
        Some(discovery.clone()),
    )
    .await?;
    discovery.use_context(&fixture.context).await;
    let mut callbacks = ProcessorEffects::start().await?;
    let processor = executor
        .component(
            &fixture.context.default_environment_id,
            "oplog_processor_release",
        )
        .store()
        .await?;
    let winner_plugin = callbacks.plugin(&fixture.context, &processor, "winner");
    let tool = ToolName::try_from("streaming").unwrap();
    let baseline = ToolBindingOwner::ComponentBaseline {
        component_id: fixture.tools.component.id,
    };
    let mut winner = fixture.tools.deployment.clone();
    set_binding_marker(&mut winner, &baseline, &tool, "winner");
    winner
        .registered_tools
        .get_mut(&tool)
        .unwrap()
        .registration
        .configuration
        .provision
        .plugins = vec![winner_plugin.clone()];
    let loser_server = start_native_order_http_server(None).await;
    let mut loser = winner.clone();
    set_binding_marker(&mut loser, &baseline, &tool, "loser");
    let provision = &mut loser
        .registered_tools
        .get_mut(&tool)
        .unwrap()
        .registration
        .configuration
        .provision;
    provision.env.insert(
        "NATIVE_ORDER_HTTP_PORT".into(),
        loser_server.port.to_string(),
    );
    provision.plugins[0].parameters.insert(
        "callback-url".into(),
        serde_json::json!(callbacks.url("loser")).to_string(),
    );
    *discovery.first_deployment.write().unwrap() = Some(Arc::new(loser));
    discovery.inner.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(winner),
    );

    // Client admission pins the winner. A delayed executor resolution must not substitute
    // another activation, even when the same-key owner already exists.
    discovery.client_admissions.store(1, Ordering::SeqCst);
    let call = fixture
        .call(&executor, "different-candidates-same-key", "native-order")
        .await?;
    let first = executor.invoke_agent_session(call.request.clone());
    tokio::pin!(first);
    tokio::select! {
        _ = discovery.wait_for_first_call_to_block() => {}
        _ = &mut first => panic!("the first candidate did not wait for the competing Create"),
    }
    let winning_result = call.result(&executor).await?;
    discovery.release_first_call();
    let error = first
        .await
        .expect_err("the changed candidate must be refused");
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::InvalidRequest { details }), ..
            }) if details == "standalone tool activation changed after admission; retry through the worker service"
        ),
        "{error:#}"
    );
    assert_eq!(call.result(&executor).await?, winning_result);

    // The body and the processors use the winning Create.
    let activation = accepted_activation(&executor, &call.owned).await?;
    assert_eq!(
        activation.binding.parameters.0,
        serde_json::json!({"marker": "winner"})
    );
    assert_eq!(
        activation.processor_plugins().cloned().collect::<Vec<_>>(),
        vec![winner_plugin]
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        loser_server.effects.load(Ordering::SeqCst),
        0,
        "the losing candidate must not select the body environment"
    );
    callbacks.wait_for(&call.owned, &["winner"]).await?;
    assert!(
        callbacks
            .observed
            .iter()
            .all(|(label, _)| label == "winner")
    );
    assert_eq!(discovery.activation_calls(), 3);
    let entries = executor.stored_oplog(&call.owned.agent_id).await;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::Create { .. }))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::PendingAgentInvocation { .. }))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_tool_processor_admitted_batch_survives_unconfirmed_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    admitted_processor_batch_survives_unconfirmed_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        "tool",
    )
    .await
}

#[test]
#[timeout("3m")]
async fn standalone_middleware_processor_admitted_batch_survives_unconfirmed_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    admitted_processor_batch_survives_unconfirmed_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        "middleware",
    )
    .await
}

/// The processor plugins of the admitted-batch test, in installation order.
struct ProcessorPlugins {
    tool: InstalledPlugin,
    second_tool: InstalledPlugin,
    middleware: InstalledPlugin,
}

/// The baseline deployment of `streaming` wrapped by the universal middleware, with the tool
/// provisioning the `tool` and `tool-second` processors and the middleware occurrence the
/// `middleware` processor.
struct ProcessorDeployment {
    deployment: ToolDeploymentState,
    plugins: ProcessorPlugins,
}

/// Stores the processor and the middleware, in this order, builds the processor deployment,
/// and deploys it.
async fn deploy_processor_chain(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    effects: &ProcessorEffects,
) -> anyhow::Result<ProcessorDeployment> {
    let processor = executor
        .component(
            &fixture.context.default_environment_id,
            "oplog_processor_release",
        )
        .store()
        .await?;
    let middleware = executor
        .component(
            &fixture.context.default_environment_id,
            RUST_MIDDLEWARE_WASM,
        )
        .store()
        .await?;
    let metadata = extracted_metadata(deps, RUST_MIDDLEWARE_WASM).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let mut deployment = fixture.tools.deployment.clone();
    install_baseline_chain(
        &mut deployment,
        &middleware,
        &metadata,
        &tool,
        "streaming-universal-pass-through",
        fixture.tools.component.id,
    );
    let plugins = ProcessorPlugins {
        tool: effects.plugin(&fixture.context, &processor, "tool"),
        second_tool: effects.plugin(&fixture.context, &processor, "tool-second"),
        middleware: effects.plugin(&fixture.context, &processor, "middleware"),
    };
    deployment
        .registered_tools
        .get_mut(&tool)
        .unwrap()
        .registration
        .configuration
        .provision
        .plugins = vec![plugins.tool.clone(), plugins.second_tool.clone()];
    deployment
        .tool_declaration_middleware_chains
        .get_mut(&tool)
        .unwrap()
        .occurrences[0]
        .provision
        .plugins = vec![plugins.middleware.clone()];
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment.clone()),
    );
    Ok(ProcessorDeployment {
        deployment,
        plugins,
    })
}

/// The processor batch that the target admitted and committed.
struct AcceptedBatch {
    target: OwnedAgentId,
    invocation_id: InvocationId,
    /// The stored codec form of the target's `PendingAgentInvocation`.
    accepted_entry: OplogEntry,
    accepted_payload: AgentInvocationPayload,
    batch_start: OplogIndex,
    batch_end: OplogIndex,
    entry_count: u64,
}

/// The source call with a processor batch that the target admitted, with its receipt withheld,
/// so that the source cannot confirm it.
struct AdmittedBatch {
    call: StandaloneToolCall,
    /// The attached session of the source call.
    session: AttachedToolSession,
    /// The append gate that withholds the target's receipt.
    admission: AgentInitializationEnqueueGateHandle,
    /// The activation that the standalone Create pinned.
    pin: ToolActivationSnapshot,
    accepted: AcceptedBatch,
}

/// Holds the source in its native-order HTTP call until the processor owners exist, waits for
/// the confirmed checkpoint of `plugin`, then admits the next batch at the target and withholds
/// its receipt. Checks the pinned installations, that the acceptance is durable, that the
/// source keeps the exact unconfirmed checkpoint, and that the batch has not executed.
async fn admit_batch_without_receipt(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    effects: &mut ProcessorEffects,
    plugins: &ProcessorPlugins,
    plugin: &InstalledPlugin,
) -> anyhow::Result<AdmittedBatch> {
    // Keep the source in a real HTTP call until both processor owners exist. This lets the
    // next batch's admission receipt be gated without predicting a random processor identity.
    fixture.effect_gate.hold_next.store(true, Ordering::SeqCst);
    let call = fixture
        .call(executor, "processor-unconfirmed-restart", "native-order")
        .await?;
    let session = call.attach(executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the held native-order effect",
        fixture.effect_gate.arrived.notified(),
    )
    .await?;
    let pin = accepted_activation(executor, &call.owned).await?;
    assert_eq!(
        pin.processor_plugins().cloned().collect::<Vec<_>>(),
        vec![
            plugins.tool.clone(),
            plugins.second_tool.clone(),
            plugins.middleware.clone()
        ],
        "the standalone Create pins all installations, even when they use the same grant"
    );
    effects
        .wait_for_any_batch(&call.owned, &["tool", "tool-second", "middleware"])
        .await?;
    let what = "a confirmed processor checkpoint of the held recipient";
    let target = within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let entries = executor.stored_oplog(&call.owned.agent_id).await;
            if let Some(OplogEntry::OplogProcessorCheckpoint {
                target_agent_id,
                confirmed_up_to,
                sending_up_to,
                delivery,
                ..
            }) = latest_processor_checkpoint(&entries, plugin.installation_id)
                && confirmed_up_to == sending_up_to
                && delivery.is_none()
            {
                Ok(Ok(OwnedAgentId::new(
                    call.owned.environment_id,
                    target_agent_id,
                )))
            } else {
                Ok(Err("no confirmed checkpoint yet".to_string()))
            }
        }),
    )
    .await??;
    let mut admission = executor
        .gate_after_next_append(&target.agent_id, |entry| {
            matches!(entry, OplogEntry::PendingAgentInvocation { operation, .. }
            if **operation == InvocationRequestOperation::ProcessOplogEntries)
        })
        .await;
    fixture.effect_gate.release.notify_one();
    within(
        SETTLE_TIMEOUT,
        "the target's processor admission",
        admission.entered(),
    )
    .await?;

    // The existing append gate commits the target's Pending before withholding its receipt.
    // The real source forwarder is still awaiting enqueue, so it cannot confirm this batch.
    // Compare the stored codec form: oplog timestamps persist at millisecond precision.
    let encoded = serialize(&admission.entry()).map_err(anyhow::Error::msg)?;
    let accepted_entry: OplogEntry = deserialize(&encoded).map_err(anyhow::Error::msg)?;
    let OplogEntry::PendingAgentInvocation {
        invocation_id,
        operation,
        payload,
        ..
    } = accepted_entry.clone()
    else {
        panic!("processor acceptance")
    };
    let accepted = executor.stored_oplog(&target.agent_id).await;
    assert!(
        accepted.contains(&accepted_entry),
        "target acceptance must be durable before the crash"
    );
    let accepted_payload = executor
        .active_agent(&target)
        .await
        .expect("processor owner")
        .execution()
        .oplog()
        .download_request(*operation, payload)
        .await
        .map_err(anyhow::Error::msg)?;
    let AgentInvocationPayload::ProcessOplogEntries {
        first_entry_index,
        entries,
        ..
    } = &accepted_payload
    else {
        panic!("processor payload")
    };
    let batch_start = *first_entry_index;
    let entry_count = entries.len() as u64;
    let batch_end = batch_start.range_end(entry_count);
    let source_before = executor.stored_oplog(&call.owned.agent_id).await;
    let pending_checkpoint = latest_processor_checkpoint(&source_before, plugin.installation_id)
        .expect("source pre-send checkpoint")
        .clone();
    assert!(
        matches!(&pending_checkpoint,
            OplogEntry::OplogProcessorCheckpoint {
                target_agent_id, confirmed_up_to, sending_up_to, last_batch_start, delivery: Some(_), ..
            } if *target_agent_id == target.agent_id && *confirmed_up_to < *sending_up_to
                && *sending_up_to == batch_end && *last_batch_start == batch_start
        ),
        "the source must retain the exact unconfirmed target and delivery snapshot: {pending_checkpoint:?}"
    );
    assert!(
        !accepted.iter().any(|entry| matches!(entry,
            OplogEntry::AgentInvocationFinished { invocation_id: key, .. } if *key == invocation_id
        )),
        "the admitted batch has not executed yet"
    );
    Ok(AdmittedBatch {
        call,
        session,
        admission,
        pin,
        accepted: AcceptedBatch {
            target,
            invocation_id,
            accepted_entry,
            accepted_payload,
            batch_start,
            batch_end,
            entry_count,
        },
    })
}

/// Recovery confirms the batch only after the real target accepts the resend, and an explicit
/// same-target, same-key, full-payload resend reuses the admitted key and executes once.
async fn assert_resend_reuses_admitted_key(
    executor: &TestWorkerExecutor,
    source: &OwnedAgentId,
    effects: &ProcessorEffects,
    batch: &AcceptedBatch,
    plugin: &InstalledPlugin,
    held_recipient: &str,
) -> anyhow::Result<()> {
    let target = &batch.target;
    let invocation_id = batch.invocation_id;
    let what = "the resent batch to be confirmed";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let confirmed = executor
                .stored_oplog(&source.agent_id)
                .await
                .iter()
                .any(|entry| {
                    matches!(entry,
                        OplogEntry::OplogProcessorCheckpoint {
                            installation_id, target_agent_id, confirmed_up_to, sending_up_to,
                            last_batch_start, delivery: None, ..
                        } if *installation_id == plugin.installation_id
                            && *target_agent_id == target.agent_id && *confirmed_up_to == batch.batch_end
                            && *sending_up_to == batch.batch_end && *last_batch_start == batch.batch_start
                    )
                });
            if confirmed {
                Ok(Ok(()))
            } else {
                Ok(Err("the batch is not confirmed yet".to_string()))
            }
        }),
    )
    .await??;

    // Recovery can confirm only after the real target accepts the resend. Its ordinary
    // request-equality check compares the entire payload, not just the idempotency key.
    // Also make an explicit same-target/key/full-payload resend through the production
    // Worker admission API used by local processor delivery, rather than inferring it from
    // equal results. The callback ranges and execution records below count its effects.
    let repeated = executor
        .active_agent(target)
        .await
        .expect("recovered processor")
        .primary()
        .invoke_and_await(AgentInvocation::from_parts(
            invocation_id,
            batch.accepted_payload.clone(),
            InvocationContextStack::fresh(),
            Default::default(),
        ))
        .await?;
    assert!(matches!(
        repeated.result,
        AgentInvocationResult::ProcessOplogEntries { error: None }
    ));
    let recovered = executor.stored_oplog(&target.agent_id).await;
    assert_eq!(recovered.iter().filter(|entry| matches!(entry,
        OplogEntry::PendingAgentInvocation { invocation_id: key, .. } if *key == invocation_id
    )).count(), 1, "the resend must reuse the target's admitted key");
    assert!(
        recovered.contains(&batch.accepted_entry),
        "the original target/key/payload must remain unchanged"
    );
    for is_finished in [false, true] {
        assert_eq!(
            recovered
                .iter()
                .filter(|entry| match entry {
                    OplogEntry::AgentInvocationStarted {
                        invocation_id: key, ..
                    } if !is_finished => *key == invocation_id,
                    OplogEntry::AgentInvocationFinished {
                        invocation_id: key, ..
                    } if is_finished => *key == invocation_id,
                    _ => false,
                })
                .count(),
            1,
            "one real processor execution and completion per admitted key"
        );
    }
    let OplogEntry::PendingAgentInvocation {
        operation, payload, ..
    } = batch.accepted_entry.clone()
    else {
        unreachable!()
    };
    let recovered_payload = executor
        .active_agent(target)
        .await
        .expect("recovered processor")
        .execution()
        .oplog()
        .download_request(*operation, payload)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(recovered_payload, batch.accepted_payload);
    assert_processor_ranges_once(effects, source);
    assert_eq!(
        effects
            .observed
            .iter()
            .filter(|(label, body)| {
                label == held_recipient
                    && body["source_worker_id"] == source.agent_id.to_string()
                    && body["first_entry_index"] == batch.batch_start.as_u64()
                    && body["entry_count"] == batch.entry_count
            })
            .count(),
        1,
        "the real processor posts exactly one callback for the resent range"
    );
    Ok(())
}

/// Each owner dispatches to its processors in installation order, one worker per installation.
async fn assert_installation_order(
    executor: &TestWorkerExecutor,
    owners: [&OwnedAgentId; 2],
    plugins: &ProcessorPlugins,
) {
    let expected_order = [
        plugins.tool.installation_id,
        plugins.second_tool.installation_id,
        plugins.middleware.installation_id,
    ];
    for owner in owners {
        let mut targets = HashSet::new();
        let mut installations = HashSet::new();
        let actual_order: Vec<_> = executor
            .stored_oplog(&owner.agent_id)
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::OplogProcessorCheckpoint {
                    installation_id,
                    target_agent_id,
                    ..
                } if installations.insert(installation_id) => {
                    assert!(
                        targets.insert(target_agent_id),
                        "installations must not share workers"
                    );
                    Some(installation_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            actual_order, expected_order,
            "source must dispatch in installation order"
        );
    }
}

async fn admitted_processor_batch_survives_unconfirmed_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    held_recipient: &str,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut effects = ProcessorEffects::start().await?;
    let ProcessorDeployment {
        deployment,
        plugins,
    } = deploy_processor_chain(deps, &fixture, &executor, &effects).await?;
    let plugin = if held_recipient == "tool" {
        &plugins.tool
    } else {
        &plugins.middleware
    };

    let AdmittedBatch {
        call,
        session,
        admission,
        pin,
        accepted: batch,
    } = admit_batch_without_receipt(&fixture, &executor, &mut effects, &plugins, plugin).await?;

    // Restart while the batch is admitted but unconfirmed, with no tool deployment.
    drop(session);
    drop(executor);
    admission.abort();
    drop(admission);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        None,
    );
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    call.result(&executor).await?;
    assert_eq!(accepted_activation(&executor, &call.owned).await?, pin);
    effects
        .wait_for(&call.owned, &["tool", "tool-second", "middleware"])
        .await?;
    assert_resend_reuses_admitted_key(
        &executor,
        &call.owned,
        &effects,
        &batch,
        plugin,
        held_recipient,
    )
    .await?;

    // A fresh owner still makes progress through all independent pinned recipients.
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    let fresh = fixture
        .call(
            &executor,
            "processor-after-unconfirmed-restart",
            "native-order",
        )
        .await?;
    fresh.result(&executor).await?;
    effects
        .wait_for(&fresh.owned, &["tool", "tool-second", "middleware"])
        .await?;
    assert_installation_order(&executor, [&call.owned, &fresh.owned], &plugins).await;
    assert_processor_ranges_once(&effects, &call.owned);
    assert_processor_ranges_once(&effects, &fresh.owned);
    OplogShape::of(&executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?).assert_settled();
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 2);
    Ok(())
}

fn assert_processor_ranges_once(effects: &ProcessorEffects, source: &OwnedAgentId) {
    for label in ["tool", "tool-second", "middleware"] {
        let mut ranges: Vec<_> = effects
            .observed
            .iter()
            .filter(|(seen, body)| {
                seen == label && body["source_worker_id"] == source.agent_id.to_string()
            })
            .map(|(_, body)| {
                let start = body["first_entry_index"].as_u64().unwrap();
                let count = body["entry_count"].as_u64().unwrap();
                assert!(count > 0);
                (start, start + count - 1)
            })
            .collect();
        assert!(
            !ranges.is_empty(),
            "{label} must execute the real processor"
        );
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            assert!(
                pair[0].1 < pair[1].0,
                "{label} duplicated a processor effect range: {ranges:?}"
            );
        }
    }
}

async fn assert_standalone_plugin_mutation_refused(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
) -> anyhow::Result<()> {
    let before = executor.get_worker_metadata(owner).await?;
    let activated = executor
        .client
        .clone()
        .activate_plugin(ActivatePluginRequest {
            agent_id: Some(owner.agent_id.into()),
            environment_id: Some(owner.environment_id.into()),
            plugin_priority: 0,
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: Some(before.fingerprint.0.into()),
        })
        .await?
        .into_inner();
    let Some(activate_plugin_response::Result::Failure(error)) = activated.result else {
        anyhow::bail!("standalone activate unexpectedly succeeded");
    };
    assert!(matches!(
        WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        WorkerExecutorError::NotAnAgent { .. }
    ));
    let deactivated = executor
        .client
        .clone()
        .deactivate_plugin(DeactivatePluginRequest {
            agent_id: Some(owner.agent_id.into()),
            environment_id: Some(owner.environment_id.into()),
            plugin_priority: 0,
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: Some(before.fingerprint.0.into()),
        })
        .await?
        .into_inner();
    let Some(deactivate_plugin_response::Result::Failure(error)) = deactivated.result else {
        anyhow::bail!("standalone deactivate unexpectedly succeeded");
    };
    assert!(matches!(
        WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        WorkerExecutorError::NotAnAgent { .. }
    ));
    assert_eq!(
        executor.get_worker_metadata(owner).await?.active_plugins,
        before.active_plugins
    );
    assert!(
        executor
            .stored_oplog(&owner.agent_id)
            .await
            .iter()
            .all(|entry| !matches!(
                entry,
                OplogEntry::ActivatePlugin { .. } | OplogEntry::DeactivatePlugin { .. }
            ))
    );
    Ok(())
}

pub(super) async fn accepted_activation(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
) -> anyhow::Result<ToolActivationSnapshot> {
    let oplog = executor
        .active_agent(owner)
        .await
        .expect("active owner")
        .execution()
        .oplog();
    let entries = executor.stored_oplog(&owner.agent_id).await;
    let OplogEntry::Create { parameters, .. } = &entries[0] else {
        anyhow::bail!("missing Create");
    };
    let pin = &parameters
        .standalone_tool
        .as_ref()
        .expect("standalone owner")
        .activation;
    let mut accepted = false;
    for entry in entries.iter().cloned() {
        if let OplogEntry::PendingAgentInvocation {
            operation, payload, ..
        } = entry
        {
            let AgentInvocationPayload::ExternalTool { activation, .. } = oplog
                .download_request(operation.as_ref().clone(), payload)
                .await
                .map_err(anyhow::Error::msg)?
            else {
                anyhow::bail!("expected external-tool acceptance");
            };
            assert_eq!(
                activation.as_ref(),
                pin,
                "every Pending uses the winning Create pin"
            );
            accepted = true;
        }
    }
    anyhow::ensure!(accepted, "missing accepted invocation");
    Ok(pin.clone())
}

struct ProcessorEffects {
    address: std::net::SocketAddr,
    callbacks: tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    observed: Vec<(String, serde_json::Value)>,
    _server: tokio_util::task::AbortOnDropHandle<()>,
}

impl ProcessorEffects {
    async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (send, callbacks) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/{label}", post(
                move |Path(label): Path<String>, axum::Json(body): axum::Json<serde_json::Value>| {
                    let send = send.clone();
                    async move { send.send((label, body)).unwrap(); }
                }
            ))).await.unwrap();
        });
        Ok(Self {
            address,
            callbacks,
            observed: Vec::new(),
            _server: tokio_util::task::AbortOnDropHandle::new(server),
        })
    }

    fn url(&self, name: &str) -> String {
        format!("http://{}/{name}", self.address)
    }

    fn parameters(&self, name: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "callback-url".into(),
                serde_json::json!(self.url(name)).to_string(),
            ),
            (
                "settings".into(),
                serde_json::json!({"batchLimit": 23, "labels": ["installation", name]}).to_string(),
            ),
        ])
    }

    fn plugin(
        &self,
        context: &TestContext,
        processor: &ComponentDto,
        name: &str,
    ) -> InstalledPlugin {
        InstalledPlugin {
            installation_id: Default::default(),
            installation_name: name.to_string(),
            environment_plugin_grant_id: Some(EnvironmentPluginGrantId(processor.id.0)),
            priority: PluginPriority(0),
            parameters: self.parameters(name),
            plugin_registration_id: Some(PluginRegistrationId(processor.id.0)),
            plugin_name: "processor".into(),
            plugin_version: "1".into(),
            oplog_processor_component_id: Some(processor.id),
            oplog_processor_component_revision: Some(processor.revision),
            installed_by: context.account_id,
        }
    }

    async fn wait_for(&mut self, owner: &OwnedAgentId, labels: &[&str]) -> anyhow::Result<()> {
        let source = owner.agent_id.to_string();
        within(
            SETTLE_TIMEOUT,
            format!("processor callbacks {labels:?}"),
            async {
                while !labels.iter().all(|label| {
                    self.observed.iter().any(|(seen, body)| {
                        seen == label
                            && body["source_worker_id"] == source
                            && body["invocations"].as_array().is_some_and(|invocations| {
                                invocations
                                    .iter()
                                    .any(|invocation| invocation["fn_name"] == "external-tool")
                            })
                    })
                }) {
                    self.observed
                        .push(self.callbacks.recv().await.expect("processor callbacks"));
                }
            },
        )
        .await?;
        while let Ok(callback) = self.callbacks.try_recv() {
            self.observed.push(callback);
        }
        for (label, body) in &self.observed {
            if labels.contains(&label.as_str()) && body["source_worker_id"] == source {
                assert_eq!(
                    body["settings"],
                    serde_json::json!({"batch_limit": 23, "labels": ["installation", label]}),
                    "processor installation {label} read another installation's config"
                );
            }
        }
        Ok(())
    }

    async fn wait_for_any_batch(
        &mut self,
        owner: &OwnedAgentId,
        labels: &[&str],
    ) -> anyhow::Result<()> {
        within(
            SETTLE_TIMEOUT,
            format!("processor batches {labels:?}"),
            async {
                while !labels.iter().all(|label| {
                    self.observed.iter().any(|(seen, body)| {
                        seen == label && body["source_worker_id"] == owner.agent_id.to_string()
                    })
                }) {
                    self.observed
                        .push(self.callbacks.recv().await.expect("processor callbacks"));
                }
            },
        )
        .await?;
        Ok(())
    }
}

fn redeploy_parameterized_middleware(
    deployment: &mut ToolDeploymentState,
    baseline: &ToolBindingOwner,
    tool_name: &ToolName,
    metadata: &ExtractedComponentMetadata,
) -> anyhow::Result<()> {
    set_binding_marker(deployment, baseline, tool_name, "fresh-after-redeploy");
    deployment
        .registered_tools
        .get_mut(tool_name)
        .unwrap()
        .registration
        .configuration
        .initial_permissions
        .lower_bound
        .negative
        .push(golem_common::model::card::parse_polymorphic_permission(
            "secret(test@golem/test-app/test-env) @ * : hold : redeployed-only",
        )?);
    let parameterized = metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-parameterized")
        .unwrap();
    let occurrence = &mut deployment
        .tool_declaration_middleware_chains
        .get_mut(tool_name)
        .unwrap()
        .occurrences[0];
    occurrence.middleware = deployment.registered_tool_middlewares
        [&ToolMiddlewareName::try_from("streaming-parameterized").unwrap()]
        .clone();
    occurrence.parameters = parameterized_middleware_parameters(parameterized);
    deployment.deployment_revision = deployment.deployment_revision.next()?;
    let revision = deployment.deployment_revision;
    for registered in deployment.registered_tools.values_mut() {
        registered.registration.deployment_revision = revision;
    }
    for middleware in deployment.registered_tool_middlewares.values_mut() {
        middleware.deployment_revision = revision;
    }
    for chain in deployment.tool_declaration_middleware_chains.values_mut() {
        chain.deployment_revision = revision;
        for occurrence in &mut chain.occurrences {
            occurrence.middleware.deployment_revision = revision;
        }
    }
    Ok(())
}

async fn wait_for_accepted_middleware_to_suspend(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
    promises: &mut PromiseCheckpointServer,
    checkpoint_name: &str,
) -> anyhow::Result<PromiseId> {
    let checkpoint = promises.reach(checkpoint_name).await?;
    executor
        .wait_for_status(owner, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let fingerprint = executor.get_worker_metadata(owner).await?.fingerprint;
    // Before each restart → acceptance pins the original baseline parameters.
    assert_eq!(
        accepted_activation(executor, owner)
            .await?
            .binding
            .parameters
            .0,
        serde_json::json!({"marker": "accepted-before-redeploy"})
    );
    Ok(PromiseId {
        agent_id: owner.agent_id,
        fingerprint,
        oplog_idx: checkpoint.oplog_index,
    })
}

fn tool_result_value(result: InvocationSessionResult) -> anyhow::Result<SchemaValue> {
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected a tool result");
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("expected a successful tool result: {result:?}");
    };
    Ok(result.result.expect("tool value").value().clone())
}

#[test]
#[timeout("3m")]
async fn standalone_nested_call_pins_the_current_callee_declaration_independently(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::entity::{
        EntityActivationPolicy, EntityInvocationPlanReference, EntityInvocationRequest,
    };
    use golem_common::model::oplog::payload::HostRequest;

    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let tool = ToolName::try_from("capable-streaming").unwrap();
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName(CALLER_AGENT_TYPE.into()),
    };
    let mut deployment = fixture.tools.deployment.clone();
    let parent_name = ToolName::try_from("capable-alias").unwrap();
    let mut parent = deployment.registered_tools[&tool].clone();
    parent.type_id = 202u32.try_into().unwrap();
    parent.registration.name = parent_name.clone();
    deployment
        .registered_tools
        .insert(parent_name.clone(), parent);
    let mut chain = deployment.tool_declaration_middleware_chains[&tool].clone();
    chain.tool_name = parent_name.clone();
    deployment
        .tool_declaration_middleware_chains
        .insert(parent_name.clone(), chain);
    set_binding_marker(&mut deployment, &owner, &parent_name, "accepted-parent");
    let consumer = fixture
        .environment
        .get_environment_identity(fixture.context.default_environment_id)
        .await?
        .expect("consumer environment");
    let context = golem_common::model::card::ToolPermissionMonomorphizationContext {
        account: consumer.account_email,
        application: consumer.application_name,
        environment: consumer.environment_name,
        tool_name: parent_name.clone(),
    };
    support::set_declaration_initial_permissions(
        &mut deployment
            .registered_tools
            .get_mut(&parent_name)
            .unwrap()
            .registration,
        golem_common::model::component::AgentTypeInitialPermissions::from_patterns(
            golem_common::model::card::default_tool_initial_permission_grants(&context),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ),
    );
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment.clone()),
    );
    let mut call = executor
        .standalone_tool(
            &fixture.tools.component,
            deployment.registered_tools[&parent_name].type_id,
            parent_name.as_str(),
            "run-capable",
            &IdempotencyKey::fresh(),
            support::canonical_command_input(
                &deployment.registered_tools[&tool].registration.definition,
                "run-capable",
                vec![(
                    "path",
                    SchemaValue::String("nested-capable:/nested-parent.bin".into()),
                )],
            )?,
        )
        .await?;
    let request = call.request.external_tool.as_mut().unwrap();
    request.stdin = true;
    request.stdout = true;
    let mut session = executor.open_session(call.request.clone()).await?;
    let Some(invocation_response::Response::Accepted(accepted)) = session.next().await? else {
        anyhow::bail!("standalone parent was not accepted");
    };
    // The real provider consumes all stdin before starting its nested call.
    let pin = accepted_activation(&executor, &call.owned).await?;
    assert!(pin.registered_tool.configuration.tools.contains(&tool));
    set_binding_marker(&mut deployment, &owner, &parent_name, "unaccepted-parent");
    set_binding_marker(&mut deployment, &owner, &tool, "current-callee");
    for name in [&parent_name, &tool] {
        deployment
            .registered_tools
            .get_mut(name)
            .unwrap()
            .registration
            .configuration
            .tools
            .clear();
    }
    deployment.tool_bindings.clear();
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment.clone()),
    );
    let input = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("parent stdin");
    session
        .send_request(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: input.transport_stream_id,
                producer_sequence: 0,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    StreamTerminal::Finished
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                ),
                durable_stream_id: input.handle.as_ref().unwrap().stream_id,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        })
        .await?;
    let mut result = None;
    while let Some(response) = session.next().await? {
        if let invocation_response::Response::Result(value) = response {
            assert!(result.replace(value).is_none());
        }
    }
    let result = result.expect("nested parent result");
    tool_result_value(result.clone())?;
    let handle = crate::invocation_reads::handle_request(
        &executor,
        &call.owned,
        &Caller::entry(callers::tool_principal(
            call.owned.environment_id,
            parent_name.as_str(),
        )),
        call.invocation_id,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Await,
        &golem_service_base::model::auth::AuthCtx::System,
    )
    .await?;
    let golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_response::Result::Success(handle) = handle else {
        anyhow::bail!("nested tool handle failed: {handle:?}");
    };
    let Some(
        golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_success::Result::Output(
            output,
        ),
    ) = handle.result
    else {
        anyhow::bail!("nested tool handle returned no output");
    };
    assert_eq!(output.result, result.result);
    assert_eq!(
        output.component_revision,
        Some(fixture.tools.provider.revision.get())
    );
    let worker = &call.owned;
    assert_eq!(
        executor
            .get_file_contents(worker, "/capable-order.log")
            .await?,
        b"NO".as_slice()
    );

    let entries = executor.stored_oplog(&worker.agent_id).await;
    let active = executor.active_agent(&call.owned).await.unwrap();
    let mut markers = Vec::new();
    for entry in &entries {
        if let OplogEntry::Start {
            function_name,
            request: Some(payload),
            ..
        } = entry
            && function_name.to_string() == support::ENTITY_INVOKE_FN
        {
            let HostRequest::EntityInvocation(request) = active
                .execution()
                .oplog()
                .download_payload(payload.clone())
                .await
                .map_err(anyhow::Error::msg)?
            else {
                anyhow::bail!("expected entity request");
            };
            let request = desert_rust::deserialize::<EntityInvocationRequest>(&request.metadata)?;
            let EntityInvocationPlanReference::Root { plan } = request.plan else {
                anyhow::bail!("each tool call pins its own root plan");
            };
            let EntityActivationPolicy::Tool { binding, .. } = plan
                .layer(0)
                .map_err(anyhow::Error::msg)?
                .activation()
                .policy()
            else {
                anyhow::bail!("expected tool policy");
            };
            markers.push(binding.parameters.0.clone());
        }
    }
    assert_eq!(
        markers,
        vec![
            serde_json::json!({"marker": "accepted-parent"}),
            serde_json::json!({"marker": "current-callee"}),
        ]
    );
    drop(active);
    set_binding_marker(&mut deployment, &owner, &tool, "later-declaration");
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(deployment),
    );
    drop(session);
    let executor = executor.restart(Teardown::Drop).await?;
    let mut resume =
        golem_test_framework::dsl::invocation_session::resume_attach(&call.request, &accepted);
    resume.expected_callee_fingerprint = accepted.callee_fingerprint;
    let mut recovered = executor.resume_session(resume).await?;
    let mut recovered_result = None;
    while let Some(response) = within(
        SETTLE_TIMEOUT,
        "the next resumed nested-call frame or transport EOF",
        recovered.next(),
    )
    .await??
    {
        if let invocation_response::Response::Result(value) = response {
            assert!(recovered_result.replace(value).is_none());
        }
    }
    assert_eq!(recovered_result, Some(result));
    assert_eq!(
        within(
            SETTLE_TIMEOUT,
            "read the restored parent activation",
            accepted_activation(&executor, &call.owned)
        )
        .await??,
        pin
    );
    assert_eq!(
        executor
            .stored_oplog(&worker.agent_id)
            .await
            .iter()
            .filter(|entry| {
                matches!(entry, OplogEntry::Start { function_name, .. }
            if function_name.to_string() == support::ENTITY_INVOKE_FN)
            })
            .count(),
        2
    );
    assert_eq!(fixture.owner_loads(), 0);
    Ok(())
}
