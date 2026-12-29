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

//! The oplog processors of a standalone tool invocation: one on the tool, one on its middleware
//! and one on the calling component as the baseline that must receive nothing.

use crate::registry::OplogProcessorPlugin;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetOplogRequest, get_oplog_response, worker_executor_client::WorkerExecutorClient,
};
use golem_client::api::{InvocationClient, RegistryServiceClient};
use golem_client::model::{InvocationOutcome, InvocationState};
use golem_common::model::component::{
    ComponentDto, ComponentProvisionConfigCreation, ComponentUpdate, PluginGrantSource,
    PluginInstallation, PluginInstallationAction, PluginInstallationSource, PluginPriority,
    PluginUninstallation, ToolDeploymentConfigUpdate, ToolProvisionConfigUpdate,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::oplog::{
    PublicOplogEntry, PublicOplogEntryWithIndex, PublicOplogPageEntry,
};
use golem_common::model::tool::{ToolBindingInput, ToolFilesystemAccess};
use golem_common::model::tool_middleware::ToolMiddlewareInstallation;
use golem_common::model::{OplogIndex, OwnedAgentId, OwnedInvocationId};
use golem_common::schema::{ExternalTypedSchemaValue, IntoSchema, IntoTypedSchemaValue};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{
    TestDsl, TestDslExtended, component_update, default_test_agent_initial_permissions_for_account,
    poll_until,
};
use golem_test_framework::oplog_processor::OplogProcessorCallbacks;
use reqwest::StatusCode;
use std::collections::BTreeMap;
use std::time::Duration;

const MIDDLEWARE_NAME: &str = "streaming-universal-pass-through";

/// The tool that the caller component invokes.
const TOOL_NAME: &str = "streaming";

#[derive(IntoSchema)]
struct StandaloneProcessorInput {
    value: String,
}

/// What differs between the deployments of [`StandaloneToolProcessors`].
#[derive(Default)]
pub struct StandaloneToolOptions {
    /// The environment of the tool declaration.
    pub tool_env: BTreeMap<String, String>,
    /// The filesystem access of the tool binding and of its middleware.
    pub filesystem_access: ToolFilesystemAccess,
    /// Appended to each plugin name, for an account that registers the plugins more than once.
    pub plugin_name_suffix: String,
}

/// A deployed standalone tool with an oplog processor on the tool, on its middleware and on the
/// calling component. The caller invokes the `streaming` tool of the provider through the
/// middleware.
pub struct StandaloneToolProcessors {
    pub env: EnvironmentId,
    /// The processor installed on the tool.
    pub tool: OplogProcessorCallbacks,
    /// The processor installed on the middleware.
    pub middleware: OplogProcessorCallbacks,
    /// The processor installed on the calling component.
    pub baseline: OplogProcessorCallbacks,
    pub tool_installation: PluginInstallation,
    pub middleware_installation: PluginInstallation,
    pub caller: ComponentDto,
    pub provider: ComponentDto,
    pub middleware_component: ComponentDto,
}

/// The response of an `invoke-tool` request.
pub struct ToolInvocationResponse {
    pub status: StatusCode,
    /// The `Golem-Invocation-Id` header, or `None` when it is missing or malformed.
    pub invocation_id: Option<OwnedInvocationId>,
    pub body: String,
    pub final_result: Option<InvocationOutcome>,
}

impl StandaloneToolProcessors {
    /// Registers the three processors, installs them, and deploys `env`.
    pub async fn deploy(
        user: &TestUserContext<EnvBasedTestDependencies>,
        env: &EnvironmentId,
        options: StandaloneToolOptions,
    ) -> anyhow::Result<Self> {
        let client = user.registry_service_client().await;
        let tool = OplogProcessorCallbacks::start().await?;
        let middleware = OplogProcessorCallbacks::start().await?;
        let baseline = OplogProcessorCallbacks::start().await?;
        let processor = user
            .component(env, "oplog_processor_release")
            .store()
            .await?;
        let mut installations = Vec::new();
        for (name, callbacks) in [
            ("tool", &tool),
            ("middleware", &middleware),
            ("baseline", &baseline),
        ] {
            let plugin = OplogProcessorPlugin::register_component(
                user,
                env,
                processor.clone(),
                &format!("standalone-{name}{}", options.plugin_name_suffix),
            )
            .await?;
            installations.push(PluginInstallation {
                installation_name: name.to_string(),
                source: PluginInstallationSource::Grant(PluginGrantSource {
                    environment_plugin_grant_id: plugin.grant.id,
                }),
                priority: PluginPriority(0),
                parameters: callbacks.plugin_parameters(),
            });
        }
        let [
            tool_installation,
            middleware_installation,
            baseline_installation,
        ] = <[PluginInstallation; 3]>::try_from(installations)
            .expect("three processor installations");

        let caller = user
            .component(env, "golem_it_tool_streaming_rust_caller_release")
            .name("standalone-processors:caller")
            .store()
            .await?;
        let provider = user
            .component(env, "golem_it_tool_streaming_rust_provider_release")
            .name("standalone-processors:provider")
            .with_tool_agent_binding(TOOL_NAME, "ToolStreamingCaller")?
            .store()
            .await?;
        let middleware_component = user
            .component(env, "golem_it_tool_streaming_rust_middleware_release")
            .store()
            .await?;

        let middleware_component = client
            .update_component(
                &middleware_component.id.0,
                &ComponentUpdate {
                    tool_middleware_provision_config_updates: Some(BTreeMap::from([(
                        MIDDLEWARE_NAME.try_into().unwrap(),
                        tool_provision(PluginInstallationAction::Install(
                            middleware_installation.clone(),
                        )),
                    )])),
                    ..component_update(middleware_component.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        client
            .update_component(
                &caller.id.0,
                &ComponentUpdate {
                    component_provision_config: Some(ComponentProvisionConfigCreation {
                        initial_permissions: default_test_agent_initial_permissions_for_account(
                            user.account_email.clone(),
                        ),
                        plugin_installations: vec![baseline_installation],
                        ..Default::default()
                    }),
                    ..component_update(caller.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        let provider = client
            .update_component(
                &provider.id.0,
                &ComponentUpdate {
                    tool_deployment_config_updates: Some(BTreeMap::from([(
                        TOOL_NAME.try_into().unwrap(),
                        ToolDeploymentConfigUpdate {
                            tool: None,
                            provision: Some(ToolProvisionConfigUpdate {
                                env: Some(options.tool_env),
                                ..tool_provision(PluginInstallationAction::Install(
                                    tool_installation.clone(),
                                ))
                            }),
                            binding: Some(ToolBindingInput {
                                middleware: Some(vec![ToolMiddlewareInstallation {
                                    name: MIDDLEWARE_NAME.try_into().unwrap(),
                                    version: None,
                                    parameters: NormalizedJsonValue::new(serde_json::json!({})),
                                    account: None,
                                    secret_keys_readable: None,
                                    secret_keys_revealable: None,
                                    filesystem_access: options.filesystem_access,
                                }]),
                                filesystem_access: options.filesystem_access,
                                ..Default::default()
                            }),
                            initial_permissions: None,
                            components: Some([caller.component_name.clone()].into()),
                            agents: None,
                        },
                    )])),
                    ..component_update(provider.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        user.deploy_environment(*env).await?;

        Ok(Self {
            env: *env,
            tool,
            middleware,
            baseline,
            tool_installation,
            middleware_installation,
            caller,
            provider,
            middleware_component,
        })
    }

    /// Reads the internal standalone owner's oplog independently of the processor callbacks.
    /// Standalone owners are not exposed through the public component-agent management API.
    pub async fn source_oplog(
        deps: &EnvBasedTestDependencies,
        source: &OwnedAgentId,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let routing = deps.shard_manager().get_routing_table().await?;
        let pod = routing
            .lookup(&source.agent_id)
            .ok_or_else(|| anyhow::anyhow!("standalone source has no executor assignment"))?;
        let mut executor =
            WorkerExecutorClient::connect(format!("http://{}:{}", pod.ip, pod.port)).await?;
        let mut cursor = None;
        let mut entries = Vec::new();
        loop {
            let response = executor
                .get_oplog(GetOplogRequest {
                    agent_id: Some(source.agent_id.into()),
                    environment_id: Some(source.environment_id.into()),
                    auth_ctx: Some(AuthCtx::System.into()),
                    from_oplog_index: Some(OplogIndex::INITIAL.into()),
                    cursor,
                    count: 100,
                    ..Default::default()
                })
                .await?
                .into_inner();
            let Some(get_oplog_response::Result::Success(page)) = response.result else {
                anyhow::bail!("standalone source oplog read failed: {response:?}");
            };
            for entry in page.entries {
                match PublicOplogPageEntry::try_from(entry).map_err(anyhow::Error::msg)? {
                    PublicOplogPageEntry::Included(entry) => entries.push(entry),
                    PublicOplogPageEntry::Omitted(entry) => {
                        anyhow::bail!("standalone source oplog entry was omitted: {entry:?}");
                    }
                }
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    /// Invokes the tool declaration's `no-stream` command with the idempotency key
    /// `standalone-processors` and the invocation `mode` (`await` or `schedule`).
    pub async fn invoke_no_stream(
        &self,
        deps: &EnvBasedTestDependencies,
        user: &TestUserContext<EnvBasedTestDependencies>,
        value: &str,
        mode: &str,
    ) -> anyhow::Result<ToolInvocationResponse> {
        let mut response = self.start_no_stream(deps, user, value, mode).await?;
        let status = response.status;
        let body = &response.body;
        if status.is_success() && mode == "await" {
            let id = response
                .invocation_id
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing standalone invocation receipt: {body}"))?
                .to_string();
            let client = deps
                .worker_service()
                .invocation_http_client(&user.token)
                .await;
            let completed = poll_until(
                Duration::from_secs(60),
                Duration::from_millis(100),
                "the standalone tool result",
                || async {
                    let invocation = client.get_invocation(&self.env.0, &id, None).await?;
                    Ok(if invocation.summary.state == InvocationState::Completed {
                        Ok(invocation)
                    } else {
                        Err(format!("{:?}", invocation.summary.state))
                    })
                },
            )
            .await?;
            let receipt: serde_json::Value = serde_json::from_str(body)?;
            assert_eq!(receipt["invocationId"], id);
            assert_eq!(
                status.as_u16(),
                if receipt["result"].is_null() {
                    202
                } else {
                    200
                }
            );
            if !receipt["result"].is_null() {
                assert_eq!(
                    serde_json::to_value(&completed.result)?["result"],
                    receipt["result"]
                );
            }
            response.final_result = completed.result;
        }
        Ok(response)
    }

    /// Starts the invocation and returns its HTTP receipt without waiting for a final result.
    pub async fn start_no_stream(
        &self,
        deps: &EnvBasedTestDependencies,
        user: &TestUserContext<EnvBasedTestDependencies>,
        value: &str,
        mode: &str,
    ) -> anyhow::Result<ToolInvocationResponse> {
        let input: ExternalTypedSchemaValue = StandaloneProcessorInput {
            value: value.to_string(),
        }
        .into_typed_schema_value()?
        .try_into()
        .map_err(anyhow::Error::msg)?;
        let service = deps.worker_service();
        let response = service
            .base_http_client()
            .await
            .post(format!(
                "http://{}:{}/v1/runtime/envs/{}/tools/{TOOL_NAME}/invocations",
                service.http_host(),
                service.http_port(),
                self.env,
            ))
            .bearer_auth(user.token.secret())
            .header("Idempotency-Key", "standalone-processors")
            .json(&serde_json::json!({
                "commandPath": ["no-stream"],
                "input": input, "mode": mode,
            }))
            .send()
            .await?;
        let status = response.status();
        let invocation_id = response
            .headers()
            .get("Golem-Invocation-Id")
            .and_then(|header| header.to_str().ok()?.parse::<OwnedInvocationId>().ok());
        let body = response.text().await?;
        Ok(ToolInvocationResponse {
            status,
            invocation_id,
            body,
            final_result: None,
        })
    }

    /// Uninstalls the processors of the tool and of the middleware from the live components, and
    /// deploys `env` again. The calling component keeps its baseline processor.
    pub async fn uninstall_live_installations(
        &self,
        user: &TestUserContext<EnvBasedTestDependencies>,
    ) -> anyhow::Result<()> {
        let client = user.registry_service_client().await;
        let uninstall = |installation: &PluginInstallation| {
            tool_provision(PluginInstallationAction::Uninstall(PluginUninstallation {
                installation_name: installation.installation_name.clone(),
            }))
        };
        client
            .update_component(
                &self.provider.id.0,
                &ComponentUpdate {
                    tool_deployment_config_updates: Some(BTreeMap::from([(
                        TOOL_NAME.try_into().unwrap(),
                        ToolDeploymentConfigUpdate {
                            tool: None,
                            provision: Some(uninstall(&self.tool_installation)),
                            binding: None,
                            initial_permissions: None,
                            components: None,
                            agents: None,
                        },
                    )])),
                    ..component_update(self.provider.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        client
            .update_component(
                &self.middleware_component.id.0,
                &ComponentUpdate {
                    tool_middleware_provision_config_updates: Some(BTreeMap::from([(
                        MIDDLEWARE_NAME.try_into().unwrap(),
                        uninstall(&self.middleware_installation),
                    )])),
                    ..component_update(self.middleware_component.revision)
                },
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        user.deploy_environment(self.env).await?;
        Ok(())
    }
}

/// The oplog indexes of the `AgentInvocationFinished` entries of `oplog`.
pub fn finished_indices(oplog: &[PublicOplogEntryWithIndex]) -> Vec<u64> {
    oplog
        .iter()
        .filter_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                .then_some(entry.oplog_index.as_u64())
        })
        .collect()
}

fn tool_provision(action: PluginInstallationAction) -> ToolProvisionConfigUpdate {
    ToolProvisionConfigUpdate {
        config: None,
        env: None,
        plugin_updates: vec![action],
        files_to_add_or_update: BTreeMap::new(),
        files_to_remove: Vec::new(),
        file_permission_updates: BTreeMap::new(),
    }
}
