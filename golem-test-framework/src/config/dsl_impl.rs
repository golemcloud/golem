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

use crate::components::redis::Redis;
use crate::config::TestDependencies;
use crate::dsl::invocation_session::{InvocationSession, InvocationStartBuilder};
use crate::dsl::{
    AgentResult, EnvironmentOptions, StoreComponentBuilder, TestDsl, TestDslExtended,
    WorkerLogEventStream, build_ifs_archive, default_agent_initial_permissions_without_card_grants,
    default_agent_type_provision_config_creation_for_account,
    default_test_tool_initial_permissions, deployment_from_plan,
};
use crate::model::IFSEntry;
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::SplitStream;
use futures::{SinkExt, StreamExt};
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::{
    InvocationStart, LogEvent, ResumeAttach, invocation_request,
};
use golem_client::api::{
    AgentClient, InvocationClient, RegistryServiceClient, RegistryServiceClientLive, WorkerClient,
    WorkerClientLive, WorkerError,
};
use golem_client::model::{
    AgentFilesSourceKind, AgentKeyRequest, CompleteParameters, CreateAgentRequest,
    UpdateWorkerRequest, WorkersMetadataRequest,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentFileSystemNode, AgentMetadataDto, AgentUpdateMode, RevertWorkerTarget,
};
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::application::{
    Application, ApplicationCreation, ApplicationId, ApplicationName,
};
use golem_common::model::auth::TokenSecret;
use golem_common::model::card::ToolPermissionMonomorphizationContext;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::component::{
    AgentTypeProvisionConfigCreation, AgentTypeProvisionConfigUpdate, ComponentCreation,
    ComponentDto, ComponentId, ComponentName, ComponentRevision, ComponentUpdate,
    ToolDeploymentConfigCreation, ToolDeploymentConfigUpdate, ToolProvisionConfigCreation,
    ToolProvisionConfigUpdate,
};
use golem_common::model::deployment::{CurrentDeployment, DeploymentCreation};
use golem_common::model::deployment::{DeploymentAgentSecretDefault, DeploymentRevision};
use golem_common::model::environment::{
    Environment, EnvironmentCreation, EnvironmentId, EnvironmentName,
};
use golem_common::model::filesystem::FileReadSource;
use golem_common::model::oplog::{
    AgentLogLine, AgentLogPageEntry, OplogInclude, OplogRevisionScan, PublicOplogEntryWithIndex,
    PublicOplogPageEntry,
};
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::ToolMiddlewareName;
use golem_common::model::{
    AgentEvent, AgentFilter, AgentId, IdempotencyKey, OplogIndex, PromiseId, ScanCursor,
};
use golem_common::schema::{ExternalSchemaValue, TypedSchemaValue};
use golem_component_host::extraction::extract_component_metadata;
use golem_service_base::model::UpdateDrainOptions;
use golem_service_base::model::auth::AuthCtx;
use golem_service_support::cache::{
    BackgroundEvictionMode, Cache, FullCacheEvictionMode, SimpleCache,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::File;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use tracing::trace;
use uuid::Uuid;

/// Deployment values for shared WASM fixtures used by tests that do not exercise secret setup.
pub fn fixture_agent_secret_defaults(wasm_name: &str) -> Vec<DeploymentAgentSecretDefault> {
    use serde_json::json;

    let defaults = match wasm_name {
        "golem_it_agent_sdk_rust_release" | "golem_it_agent_sdk_ts" => vec![
            ("secret", json!("fixture")),
            ("complexSecret", json!({"foo": "fixture", "bar": 1})),
            ("nested.nestedSecret", json!(42)),
            ("secretPath", json!("fixture")),
        ],
        "golem_it_tool_streaming_rust_caller_release" => {
            vec![
                ("secret", json!("fixture")),
                ("toolSecret", json!("fixture")),
            ]
        }
        "it_agent_update_v2_release" => vec![("probe", json!(null))],
        "golem_it_external_durable_streams_release" => vec![("bearer", json!("fixture"))],
        _ => Vec::new(),
    };
    defaults
        .into_iter()
        .map(|(path, secret_value)| DeploymentAgentSecretDefault {
            path: AgentSecretPath(path.split('.').map(str::to_string).collect()),
            secret_value,
        })
        .collect()
}

fn default_tool_deployment_configs(
    tools: &[golem_common::schema::tool::Tool],
    account: &AccountEmail,
    application: &ApplicationName,
    environment: &EnvironmentName,
) -> anyhow::Result<BTreeMap<ToolName, ToolDeploymentConfigCreation>> {
    tools
        .iter()
        .map(|tool| {
            let name = tool
                .name()
                .ok_or_else(|| anyhow!("Discovered tool has no root command name"))?;
            Ok((
                ToolName::try_from(name).map_err(anyhow::Error::msg)?,
                ToolDeploymentConfigCreation {
                    tool: ToolName::try_from(name).map_err(anyhow::Error::msg)?,
                    provision: ToolProvisionConfigCreation {
                        config: serde_json::json!({}).into(),
                        env: BTreeMap::new(),
                        plugin_installations: Vec::new(),
                        files: BTreeMap::new(),
                    },
                    binding: Default::default(),
                    initial_permissions: default_test_tool_initial_permissions(
                        &ToolPermissionMonomorphizationContext {
                            account: account.clone(),
                            application: application.clone(),
                            environment: environment.clone(),
                            tool_name: ToolName::try_from(name).map_err(anyhow::Error::msg)?,
                        },
                    ),
                    components: BTreeSet::new(),
                    agents: BTreeSet::new(),
                },
            ))
        })
        .collect()
}

fn default_tool_middleware_provision_configs(
    middlewares: &[golem_common::schema::tool::ToolMiddleware],
) -> anyhow::Result<BTreeMap<ToolMiddlewareName, ToolProvisionConfigCreation>> {
    middlewares
        .iter()
        .map(|middleware| {
            Ok((
                ToolMiddlewareName::try_from(middleware.name.as_str())
                    .map_err(anyhow::Error::msg)?,
                ToolProvisionConfigCreation {
                    config: serde_json::json!({}).into(),
                    env: BTreeMap::new(),
                    plugin_installations: Vec::new(),
                    files: BTreeMap::new(),
                },
            ))
        })
        .collect()
}

fn default_tool_deployment_config_updates(
    tools: &[golem_common::schema::tool::Tool],
    previous: &BTreeMap<ToolName, golem_common::model::component_metadata::ComponentToolDto>,
    account: &AccountEmail,
    application: &ApplicationName,
    environment: &EnvironmentName,
) -> anyhow::Result<BTreeMap<ToolName, ToolDeploymentConfigUpdate>> {
    let defaults = default_tool_deployment_configs(tools, account, application, environment)?;
    let mut selected_sources = BTreeSet::new();
    let mut updates = BTreeMap::new();
    for (name, metadata) in previous {
        let source =
            ToolName::try_from(metadata.declaration.definition.name().ok_or_else(|| {
                anyhow!("Tool declaration {name} has no source root command name")
            })?)
            .map_err(anyhow::Error::msg)?;
        if defaults.contains_key(&source) {
            selected_sources.insert(source.clone());
            updates.insert(
                name.clone(),
                ToolDeploymentConfigUpdate {
                    tool: Some(source),
                    provision: None,
                    binding: None,
                    initial_permissions: None,
                    components: None,
                    agents: None,
                },
            );
        }
    }
    for (name, config) in defaults {
        if selected_sources.contains(&config.tool) {
            continue;
        }
        anyhow::ensure!(
            !updates.contains_key(&name),
            "New source tool {name} conflicts with an existing declaration alias"
        );
        updates.insert(
            name,
            ToolDeploymentConfigUpdate {
                tool: Some(config.tool),
                provision: Some(ToolProvisionConfigUpdate {
                    config: Some(config.provision.config),
                    env: Some(config.provision.env),
                    plugin_updates: Vec::new(),
                    files_to_add_or_update: config.provision.files,
                    files_to_remove: Vec::new(),
                    file_permission_updates: BTreeMap::new(),
                }),
                binding: Some(config.binding),
                initial_permissions: Some(config.initial_permissions),
                components: Some(config.components),
                agents: Some(config.agents),
            },
        );
    }
    Ok(updates)
}

pub struct NameResolutionCache {
    app_names: Cache<ApplicationId, (), ApplicationName, String>,
    env_names: Cache<EnvironmentId, (), EnvironmentName, String>,
    component_revisions: Cache<(ComponentId, ComponentRevision), (), ComponentDto, String>,
}

impl Default for NameResolutionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl NameResolutionCache {
    pub fn new() -> Self {
        Self {
            app_names: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "app_names",
            ),
            env_names: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "env_names",
            ),
            component_revisions: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "component_revisions",
            ),
        }
    }

    pub async fn resolve_app_name(
        &self,
        id: &ApplicationId,
        client: &RegistryServiceClientLive,
    ) -> anyhow::Result<ApplicationName> {
        self.app_names
            .get_or_insert_simple(id, async || {
                let app = client
                    .get_application(&id.0)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(app.name)
            })
            .await
            .map_err(|e| anyhow!(e))
    }

    pub async fn resolve_env_name(
        &self,
        id: &EnvironmentId,
        client: &RegistryServiceClientLive,
    ) -> anyhow::Result<EnvironmentName> {
        self.env_names
            .get_or_insert_simple(id, async || {
                let env = client
                    .get_environment(&id.0)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(env.name)
            })
            .await
            .map_err(|e| anyhow!(e))
    }

    pub async fn resolve_component_at_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
        client: &RegistryServiceClientLive,
    ) -> anyhow::Result<ComponentDto> {
        let key = (*component_id, revision);
        self.component_revisions
            .get_or_insert_simple(&key, async || {
                let component = client
                    .get_component_revision(&component_id.0, revision.get())
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(component)
            })
            .await
            .map_err(|e| anyhow!(e))
    }

    pub async fn pre_fill_app(&self, id: ApplicationId, name: ApplicationName) {
        let _ = self
            .app_names
            .get_or_insert_simple(&id, async || Ok(name))
            .await;
    }

    pub async fn pre_fill_env(&self, id: EnvironmentId, name: EnvironmentName) {
        let _ = self
            .env_names
            .get_or_insert_simple(&id, async || Ok(name))
            .await;
    }
}

#[derive(Clone)]
pub struct TestUserContext<Deps> {
    pub deps: Deps,
    pub account_id: AccountId,
    pub account_email: AccountEmail,
    pub token: TokenSecret,
    pub auto_deploy_enabled: bool,
    pub name_cache: Arc<NameResolutionCache>,
    pub last_deployments: Arc<std::sync::RwLock<HashMap<EnvironmentId, DeploymentRevision>>>,
}

impl<Deps: TestDependencies> TestUserContext<Deps> {
    pub fn with_auto_deploy(self, enabled: bool) -> Self {
        Self {
            auto_deploy_enabled: enabled,
            ..self
        }
    }

    /// Starts an [`InvocationStartBuilder`] for `method` of an agent of `component`, with the
    /// system auth context of the worker service's trusted gRPC API. The worker service fills in
    /// the component owner. An ephemeral key target needs
    /// [`InvocationStartBuilder::agent_type_id`], because the registry assigns the type IDs.
    pub fn invocation<'a>(
        &self,
        component: &'a ComponentDto,
        method: &str,
    ) -> InvocationStartBuilder<'a> {
        InvocationStartBuilder::new(component, method, AuthCtx::System)
    }

    /// Sends `start` to the worker service's `InvocationSession` RPC and opens its session.
    /// Reads no response. The session validates every frame in both directions.
    pub async fn open_session(&self, start: InvocationStart) -> anyhow::Result<InvocationSession> {
        self.open_worker_service_session(invocation_request::Request::Start(start))
            .await
    }

    /// Sends `resume` to the worker service's `InvocationSession` RPC and opens its session.
    /// Reads no response. The session validates every frame in both directions.
    pub async fn resume_session(&self, resume: ResumeAttach) -> anyhow::Result<InvocationSession> {
        self.open_worker_service_session(invocation_request::Request::ResumeAttach(resume))
            .await
    }

    async fn open_worker_service_session(
        &self,
        first: invocation_request::Request,
    ) -> anyhow::Result<InvocationSession> {
        let worker_service = self.deps.worker_service();
        let address = format!(
            "http://{}:{}",
            worker_service.grpc_host(),
            worker_service.gprc_port()
        );
        InvocationSession::open(first, true, |requests| async move {
            let mut client = WorkerServiceClient::connect(address).await?;
            Ok(client.invoke_agent_session(requests).await?.into_inner())
        })
        .await
    }
}

#[async_trait]
impl<Deps: TestDependencies> TestDsl for TestUserContext<Deps> {
    type WorkerError = golem_client::Error<golem_client::api::AgentError>;

    fn redis(&self) -> Arc<dyn Redis> {
        self.deps.redis()
    }

    fn account_email(&self) -> AccountEmail {
        self.account_email.clone()
    }

    fn component(
        &self,
        environment_id: &EnvironmentId,
        name: &str,
    ) -> StoreComponentBuilder<'_, Self> {
        StoreComponentBuilder::new(self, *environment_id, name.to_string())
            .with_required_static_config(&[])
    }

    async fn store_component_with(
        &self,
        wasm_name: &str,
        environment_id: EnvironmentId,
        name: &str,
        unique: bool,
        mut agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfigCreation>,
        tool_agent_bindings: BTreeMap<
            ToolName,
            BTreeMap<AgentTypeName, golem_common::model::tool::ToolBindingInput>,
        >,
        files_for_archive: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto> {
        let component_directory = self.deps.component_directory();
        let source_path = component_directory.join(format!("{wasm_name}.wasm"));
        let component_name = if unique {
            let uuid = Uuid::new_v4();
            ComponentName(format!("{name}---{uuid}"))
        } else {
            ComponentName(name.to_string())
        };

        let client = self.deps.registry_service().client(&self.token).await;

        let extracted_metadata = extract_component_metadata(&source_path, false, true).await?;
        let agent_types = extracted_metadata.agent_types;
        let tools = extracted_metadata.tools;
        let tool_middlewares = extracted_metadata.tool_middlewares;
        let tool_middleware_provision_configs =
            default_tool_middleware_provision_configs(&tool_middlewares)?;
        for agent_type in &agent_types {
            agent_type_provision_configs
                .entry(agent_type.type_name.clone())
                .or_insert_with(|| {
                    default_agent_type_provision_config_creation_for_account(
                        self.account_email.clone(),
                    )
                });
        }

        trace!("Agent types in component {component_name}:\n{agent_types:#?}");

        let (_tmp_dir, maybe_files_archive) = if !files_for_archive.is_empty() {
            let (tmp_dir, files_archive) =
                build_ifs_archive(component_directory, &files_for_archive).await?;
            (Some(tmp_dir), Some(File::open(files_archive).await?))
        } else {
            (None, None)
        };

        let mut tool_deployment_configs = if tools.is_empty() {
            BTreeMap::new()
        } else {
            let environment = client.get_environment(&environment_id.0).await?;
            let application = self
                .name_cache
                .resolve_app_name(&environment.application_id, &client)
                .await?;
            default_tool_deployment_configs(
                &tools,
                &self.account_email,
                &application,
                &environment.name,
            )?
        };
        for (tool_name, agent_bindings) in tool_agent_bindings {
            let config = tool_deployment_configs
                .get_mut(&tool_name)
                .ok_or_else(|| anyhow!("Component does not declare tool {tool_name}"))?;
            let mut bindings = agent_bindings.into_iter();
            if let Some((agent, binding)) = bindings.next() {
                config.agents.insert(agent);
                for (agent, other) in bindings {
                    anyhow::ensure!(
                        other == binding,
                        "Tool declaration {tool_name} has conflicting per-agent configurations; use separate declarations for different policies"
                    );
                    config.agents.insert(agent);
                }
                config.binding = binding;
            }
        }

        let component = client
            .create_component(
                &environment_id.0,
                &ComponentCreation {
                    package_metadata: None,
                    component_name,
                    component_provision_config: Default::default(),
                    agent_types,
                    oplog_processor_config: extracted_metadata.oplog_processor_config,
                    agent_type_provision_configs,
                    tool_deployment_configs,
                    tools,
                    tool_middlewares,
                    tool_middleware_provision_configs,
                },
                File::open(source_path).await?,
                maybe_files_archive,
            )
            .await?;

        if self.auto_deploy_enabled {
            self.deploy_environment_with(component.environment_id, |deployment| {
                deployment.agent_secret_defaults = fixture_agent_secret_defaults(wasm_name);
            })
            .await?;
        }

        Ok(component)
    }

    async fn get_latest_component_revision(
        &self,
        component_id: &ComponentId,
    ) -> anyhow::Result<ComponentDto> {
        let client = self.deps.registry_service().client(&self.token).await;
        let component = client.get_component(&component_id.0).await?;
        Ok(component)
    }

    async fn get_component_at_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<ComponentDto> {
        let client = self.deps.registry_service().client(&self.token).await;
        let component = client
            .get_component_revision(&component_id.0, revision.get())
            .await?;
        Ok(component)
    }

    async fn update_component_with(
        &self,
        component_id: &ComponentId,
        previous_revision: ComponentRevision,
        wasm_name: Option<&str>,
        agent_type_provision_config_updates: Option<
            BTreeMap<AgentTypeName, AgentTypeProvisionConfigUpdate>,
        >,
        files_for_archive: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto> {
        let component_directory = self.deps.component_directory();
        let client = self.deps.registry_service().client(&self.token).await;

        let updated_wasm = if let Some(wasm_name) = wasm_name {
            let source_path: PathBuf = component_directory.join(format!("{wasm_name}.wasm"));

            let extracted_metadata = extract_component_metadata(&source_path, false, true).await?;

            Some((File::open(source_path).await?, extracted_metadata))
        } else {
            None
        };

        let mut tool_deployment_config_updates = None;
        let agent_type_provision_config_updates = if let Some((_wasm, metadata)) = &updated_wasm {
            let previous_component = client
                .get_component_revision(&component_id.0, previous_revision.get())
                .await?;
            tool_deployment_config_updates = Some(if metadata.tools.is_empty() {
                BTreeMap::new()
            } else {
                let environment = client
                    .get_environment(&previous_component.environment_id.0)
                    .await?;
                let application = self
                    .name_cache
                    .resolve_app_name(&environment.application_id, &client)
                    .await?;
                default_tool_deployment_config_updates(
                    &metadata.tools,
                    &previous_component.metadata.tools,
                    &self.account_email,
                    &application,
                    &environment.name,
                )?
            });
            let mut updates = agent_type_provision_config_updates.unwrap_or_default();

            for agent_type in &metadata.agent_types {
                if !previous_component
                    .metadata
                    .agent_type_provision_configs
                    .contains_key(&agent_type.type_name)
                {
                    let update = updates.entry(agent_type.type_name.clone()).or_default();
                    if update.initial_permissions.is_none() {
                        update.initial_permissions =
                            Some(default_agent_initial_permissions_without_card_grants(
                                RecipientPattern::Account {
                                    account: self.account_email.clone(),
                                },
                            ));
                    }
                }
            }

            (!updates.is_empty()).then_some(updates)
        } else {
            agent_type_provision_config_updates
        };

        let component = client
            .update_component(
                &component_id.0,
                &ComponentUpdate {
                    package_metadata: None,
                    current_revision: previous_revision,
                    component_provision_config: None,
                    agent_types: updated_wasm
                        .as_ref()
                        .map(|(_wasm, metadata)| metadata.agent_types.clone()),
                    oplog_processor_config: updated_wasm
                        .as_ref()
                        .and_then(|(_wasm, metadata)| metadata.oplog_processor_config.clone()),
                    agent_type_provision_config_updates,
                    tools: updated_wasm
                        .as_ref()
                        .map(|(_wasm, metadata)| metadata.tools.clone()),
                    tool_middlewares: updated_wasm
                        .as_ref()
                        .map(|(_wasm, metadata)| metadata.tool_middlewares.clone()),
                    tool_middleware_provision_config_updates: None,
                    tool_deployment_config_updates,
                    allow_incompatible_config: false,
                },
                updated_wasm.map(|(wasm, _metadata)| wasm),
                {
                    let (_tmp_dir, maybe_new_files_archive) = if !files_for_archive.is_empty() {
                        let (tmp_dir, new_files_archive) =
                            build_ifs_archive(component_directory, &files_for_archive).await?;
                        (Some(tmp_dir), Some(File::open(new_files_archive).await?))
                    } else {
                        (None, None)
                    };
                    maybe_new_files_archive
                },
            )
            .await?;

        if self.auto_deploy_enabled {
            self.deploy_environment_with(component.environment_id, |deployment| {
                deployment.agent_secret_defaults = wasm_name
                    .map(fixture_agent_secret_defaults)
                    .unwrap_or_default();
            })
            .await?;
        }

        Ok(component)
    }

    async fn try_start_agent_with(
        &self,
        component_id: &ComponentId,
        key: ParsedAgentKey,
        env: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
    ) -> anyhow::Result<Result<OwnedAgentId, Self::WorkerError>> {
        let component = self.get_latest_component_revision(component_id).await?;
        let environment_id = component.environment_id;
        let parameters = ExternalSchemaValue::try_from(key.parameters.value().clone())
            .map_err(anyhow::Error::msg)?;

        let client = self
            .deps
            .worker_service()
            .agent_http_client(&self.token)
            .await;
        let response = if env.is_empty() && config.is_empty() {
            client
                .upsert_agent(
                    &environment_id.0,
                    &key.agent_type.0,
                    &AgentKeyRequest { parameters },
                )
                .await
        } else {
            client
                .create_agent(
                    &environment_id.0,
                    &key.agent_type.0,
                    None,
                    &CreateAgentRequest {
                        parameters,
                        config: Some(config),
                        env: Some(env),
                        keyed: Some(true),
                    },
                )
                .await
        };

        Ok(response
            .map(|reference| OwnedAgentId::new(environment_id, &AgentId(reference.agent_id))))
    }

    async fn invoke_agent_with_key(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: &IdempotencyKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<()> {
        let method_parameters = params.into_parts().1;

        let client = self
            .deps
            .worker_service()
            .agent_http_client(&self.token)
            .await;
        client
            .invoke_agent(
                &component.environment_id.0,
                &agent_id.agent_type.0,
                Some(&idempotency_key.value),
                &golem_client::model::AgentInvocationRequest {
                    agent_id: None,
                    parameters: Some(
                        ExternalSchemaValue::try_from(agent_id.parameters.value().clone())
                            .map_err(anyhow::Error::msg)?,
                    ),
                    method: method_name.to_string(),
                    method_parameters: ExternalSchemaValue::try_from(method_parameters)
                        .map_err(anyhow::Error::msg)?,
                    mode: golem_client::model::AgentInvocationMode::Schedule,
                    schedule_at: None,
                    expected_fingerprint: None,
                },
            )
            .await
            .context("Agent invocation failed")?;
        Ok(())
    }

    async fn invoke_and_await_agent_impl(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: Option<&IdempotencyKey>,
        caller: Option<golem_common::model::caller::Caller>,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        if caller.is_some() {
            // The HTTP `AgentInvocationRequest` has no per-request `principal`
            // field — principal is derived from the request's auth headers.
            // Tests that need to override the principal must use the
            // worker-executor gRPC DSL instead of this HTTP-based config DSL.
            anyhow::bail!(
                "HTTP agent invocation DSL does not support overriding `principal`; \
                 use the worker-executor gRPC test DSL for principal-aware invocation"
            );
        }

        let key = idempotency_key
            .cloned()
            .unwrap_or_else(IdempotencyKey::fresh);

        let method_parameters = params.into_parts().1;

        let client = self
            .deps
            .worker_service()
            .agent_http_client(&self.token)
            .await;
        let result = client
            .invoke_agent(
                &component.environment_id.0,
                &agent_id.agent_type.0,
                Some(&key.value),
                &golem_client::model::AgentInvocationRequest {
                    agent_id: None,
                    parameters: Some(
                        ExternalSchemaValue::try_from(agent_id.parameters.value().clone())
                            .map_err(anyhow::Error::msg)?,
                    ),
                    method: method_name.to_string(),
                    method_parameters: ExternalSchemaValue::try_from(method_parameters)
                        .map_err(anyhow::Error::msg)?,
                    mode: golem_client::model::AgentInvocationMode::Await,
                    schedule_at: None,
                    expected_fingerprint: None,
                },
            )
            .await?;

        let agent_id = OwnedAgentId::new(component.environment_id, &AgentId(result.agent_id));
        let background_failure = result.background_failure.map(|failure| failure.error);
        let value = result
            .result
            .map(|typed_output| typed_output.into_inner().into_parts().1);
        Ok(AgentResult::new(value, agent_id).with_background_failure(background_failure))
    }

    async fn revert(
        &self,
        agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
    ) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .revert_worker(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                None,
                &target,
            )
            .await?;
        Ok(())
    }

    async fn get_oplog(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        read_full_oplog(&client, agent_id, from, None).await
    }

    async fn get_oplog_with_claims(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        read_full_oplog(&client, agent_id, from, Some(&OplogInclude::Claims)).await
    }

    async fn get_oplog_last_index(&self, agent_id: &OwnedAgentId) -> anyhow::Result<u64> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;

        let response = client
            .get_oplog(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                Some(OplogIndex::INITIAL.as_u64()),
                1,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .map_err(|e| anyhow!("get_oplog failed for agent {agent_id}: {e}"))?;

        Ok(response.last_index)
    }

    async fn search_oplog(
        &self,
        agent_id: &OwnedAgentId,
        query: &str,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;

        let mut result = Vec::new();
        let mut cursor: Option<golem_client::model::OplogCursor> = None;

        loop {
            let response = client
                .get_oplog(
                    &agent_id.environment_id.0,
                    &agent_id.agent_id.0,
                    None,
                    100,
                    cursor.as_ref(),
                    Some(query),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .map_err(|e| {
                    anyhow!("search_oplog failed for agent {agent_id}, query={query}: {e}")
                })?;

            result.extend(full_oplog_entries(&client, agent_id, response.entries, None).await?);
            match response.next {
                None => break,
                Some(next_cursor) => cursor = Some(next_cursor),
            }
        }

        Ok(result)
    }

    async fn get_agent_log(&self, agent_id: &OwnedAgentId) -> anyhow::Result<Vec<AgentLogLine>> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;

        let mut result = Vec::new();
        let mut cursor: Option<golem_client::model::OplogCursor> = None;
        loop {
            let response = client
                .get_agent_log(
                    &agent_id.environment_id.0,
                    &agent_id.agent_id.0,
                    100,
                    cursor.as_ref(),
                    None,
                )
                .await
                .map_err(|e| anyhow!("get_agent_log failed for agent {agent_id}: {e}"))?;

            for entry in response.entries {
                match entry {
                    AgentLogPageEntry::Line(line) => result.push(line),
                    AgentLogPageEntry::Omitted(omitted) => {
                        let entry =
                            read_oplog_entry(&client, agent_id, omitted.oplog_index, None, None)
                                .await?;
                        result.extend(AgentLogLine::from_oplog_entry(entry));
                    }
                }
            }
            match response.next {
                None => break,
                Some(next_cursor) => cursor = Some(next_cursor),
            }
        }

        Ok(result)
    }

    async fn simulated_crash(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .simulate_crash(&agent_id.environment_id.0, &agent_id.agent_id.0, None)
            .await?;
        Ok(())
    }

    async fn resume(&self, agent_id: &OwnedAgentId, _force: bool) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .resume_worker(&agent_id.environment_id.0, &agent_id.agent_id.0, None)
            .await?;
        Ok(())
    }

    async fn complete_promise(
        &self,
        environment_id: &EnvironmentId,
        promise_id: &PromiseId,
        data: Vec<u8>,
    ) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .complete_promise(
                &environment_id.0,
                &promise_id.agent_id.0,
                &CompleteParameters {
                    oplog_idx: promise_id.oplog_idx.as_u64(),
                    fingerprint: promise_id.fingerprint.0,
                    data,
                },
            )
            .await?;
        Ok(())
    }

    async fn make_worker_log_event_stream(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<impl WorkerLogEventStream> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        let stream = HttpWorkerLogEventStream::new(Arc::new(client), agent_id).await?;
        Ok(stream)
    }

    async fn auto_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .update_worker(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                None,
                &UpdateWorkerRequest {
                    mode: AgentUpdateMode::Automatic,
                    target_revision: target_revision.into(),
                    disable_wakeup: Some(disable_wakeup),
                    drain_timeout_nanos: None,
                    cancel_in_flight: None,
                },
            )
            .await?;
        Ok(())
    }

    async fn snapshot_assisted_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .update_worker(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                None,
                &UpdateWorkerRequest {
                    mode: AgentUpdateMode::Automatic,
                    target_revision: target_revision.into(),
                    disable_wakeup: Some(disable_wakeup),
                    drain_timeout_nanos: None,
                    cancel_in_flight: None,
                },
            )
            .await?;
        Ok(())
    }

    async fn manual_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        self.manual_update_worker_with_drain(
            agent_id,
            target_revision,
            disable_wakeup,
            UpdateDrainOptions::default(),
        )
        .await
        .map(|_| ())
    }

    async fn manual_update_worker_with_drain(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        drain: UpdateDrainOptions,
    ) -> anyhow::Result<OplogIndex> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        let response = client
            .update_worker(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                None,
                &UpdateWorkerRequest {
                    mode: AgentUpdateMode::Manual,
                    target_revision: target_revision.into(),
                    disable_wakeup: Some(disable_wakeup),
                    drain_timeout_nanos: drain.timeout_nanos,
                    cancel_in_flight: Some(drain.cancel_in_flight),
                },
            )
            .await?;
        Ok(OplogIndex::from_u64(response.update_attempt_index))
    }

    async fn update_worker_as_caller(
        &self,
        _agent_id: &OwnedAgentId,
        _mode: AgentUpdateMode,
        _target_revision: ComponentRevision,
        _disable_wakeup: bool,
        _caller: golem_common::model::caller::Caller,
    ) -> anyhow::Result<OplogIndex> {
        anyhow::bail!(
            "HTTP update DSL does not support overriding the caller; the requester is the \
             account of the request's token. Use the worker-executor gRPC test DSL instead"
        )
    }

    async fn delete_worker(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        client
            .delete_worker(&agent_id.environment_id.0, &agent_id.agent_id.0, None)
            .await?;
        Ok(())
    }

    async fn get_worker_metadata_opt(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<Option<AgentMetadataDto>> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        match client
            .get_worker_metadata(&agent_id.environment_id.0, &agent_id.agent_id.0, None)
            .await
        {
            Ok(worker_metadata) => Ok(Some(worker_metadata)),
            Err(golem_client::Error::Item(WorkerError::Error404(_))) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    async fn get_workers_metadata(
        &self,
        environment_id: &EnvironmentId,
        agent_type: &AgentTypeName,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
    ) -> anyhow::Result<(Option<ScanCursor>, Vec<AgentMetadataDto>)> {
        let client = self
            .deps
            .worker_service()
            .agent_http_client(&self.token)
            .await;
        let result = client
            .find_agents_metadata(
                &environment_id.0,
                &agent_type.0,
                None,
                &WorkersMetadataRequest {
                    filter,
                    cursor: Some(cursor),
                    count: Some(count),
                    precise: Some(precise),
                    page_scan: None,
                },
            )
            .await?;
        Ok((result.cursor, result.workers))
    }

    async fn cancel_invocation(
        &self,
        agent_id: &OwnedAgentId,
        idempotency_key: &golem_common::model::InvocationId,
    ) -> anyhow::Result<bool> {
        let client = self
            .deps
            .worker_service()
            .invocation_http_client(&self.token)
            .await;
        let invocation_id =
            golem_common::model::OwnedInvocationId::new(agent_id.agent_id, *idempotency_key);
        match client
            .cancel_invocation(&agent_id.environment_id.0, &invocation_id.to_string())
            .await
        {
            Ok(invocation) => Ok(invocation.state
                == golem_client::model::InvocationState::Cancelled
                || invocation.cancel_requested),
            Err(golem_client::Error::Item(
                golem_client::api::InvocationCancelInvocationError::Error202(_),
            )) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    async fn list_files(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        latest: bool,
    ) -> anyhow::Result<(FileReadSource, Vec<AgentFileSystemNode>)> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        let result = client
            .get_files(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                path,
                None,
                Some(latest),
            )
            .await?;
        let source = match (result.source.kind, result.source.oplog_index) {
            (AgentFilesSourceKind::Live, None) => FileReadSource::Live,
            (AgentFilesSourceKind::Snapshot, Some(index)) => FileReadSource::Snapshot {
                index: OplogIndex::from_u64(index),
            },
            _ => return Err(anyhow!("Invalid source of the listed files")),
        };
        Ok((source, result.nodes))
    }

    async fn read_file(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        latest: bool,
    ) -> anyhow::Result<(FileReadSource, Bytes)> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;
        let (bytes, headers) = client
            .get_file_content(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                path,
                None,
                Some(latest),
            )
            .await?;
        let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
        let source = FileReadSource::from_header_values(
            header(FileReadSource::SOURCE_HEADER),
            header(FileReadSource::SNAPSHOT_INDEX_HEADER),
        )
        .map_err(|error| anyhow!(error))?;
        Ok((source, bytes))
    }

    async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId> {
        let client = self
            .deps
            .worker_service()
            .worker_http_client(&self.token)
            .await;

        let response = client
            .fork_worker(
                &source_agent_id.environment_id.0,
                &source_agent_id.agent_id.0,
                None,
                &golem_client::model::ForkWorkerRequest {
                    oplog_index_cutoff: oplog_index.as_u64(),
                },
            )
            .await?;

        Ok(OwnedAgentId::new(
            source_agent_id.environment_id,
            &AgentId(response.agent_id),
        ))
    }
}

#[async_trait]
impl<Deps: TestDependencies> TestDslExtended for TestUserContext<Deps> {
    fn account_id(&self) -> &AccountId {
        &self.account_id
    }

    fn custom_request_port(&self) -> u16 {
        self.deps.worker_service().custom_request_port()
    }

    async fn registry_service_client(&self) -> RegistryServiceClientLive {
        self.deps.registry_service().client(&self.token).await
    }

    async fn app(&self) -> anyhow::Result<Application> {
        let client = self.registry_service_client().await;
        let app_name = ApplicationName(format!("app-{}", Uuid::new_v4()));
        let application = client
            .create_application(
                &self.account_id().0,
                &ApplicationCreation { name: app_name },
            )
            .await?;
        self.name_cache
            .pre_fill_app(application.id, application.name.clone())
            .await;
        Ok(application)
    }

    async fn env(&self, application_id: &ApplicationId) -> anyhow::Result<Environment> {
        let client = self.registry_service_client().await;
        let env_name = EnvironmentName(format!("env-{}", Uuid::new_v4()));
        let environment = client
            .create_environment(
                &application_id.0,
                &EnvironmentCreation {
                    name: env_name,
                    compatibility_check: false,
                    tool_compatibility_mode: Default::default(),
                    version_check: false,
                    security_overrides: false,
                },
            )
            .await?;
        self.name_cache
            .pre_fill_env(environment.id, environment.name.clone())
            .await;
        Ok(environment)
    }

    async fn app_and_env(&self) -> anyhow::Result<(Application, Environment)> {
        self.app_and_env_custom(&EnvironmentOptions {
            compatibility_check: false,
            version_check: false,
            security_overrides: false,
        })
        .await
    }

    async fn app_and_env_custom(
        &self,
        environment_options: &EnvironmentOptions,
    ) -> anyhow::Result<(Application, Environment)> {
        let client = self.registry_service_client().await;
        let prefix = self.deps.bench_name_prefix().unwrap_or_default();
        let app_name = ApplicationName(format!("{prefix}app-{}", Uuid::new_v4()));
        let env_name = EnvironmentName(format!("{prefix}env-{}", Uuid::new_v4()));

        let application = client
            .create_application(
                &self.account_id().0,
                &ApplicationCreation { name: app_name },
            )
            .await?;

        let environment = client
            .create_environment(
                &application.id.0,
                &EnvironmentCreation {
                    name: env_name,
                    compatibility_check: environment_options.compatibility_check,
                    tool_compatibility_mode: Default::default(),
                    version_check: environment_options.version_check,
                    security_overrides: environment_options.security_overrides,
                },
            )
            .await?;

        self.name_cache
            .pre_fill_app(application.id, application.name.clone())
            .await;
        self.name_cache
            .pre_fill_env(environment.id, environment.name.clone())
            .await;

        Ok((application, environment))
    }

    async fn deploy_environment_with(
        &self,
        environment_id: EnvironmentId,
        modify_deployment: impl for<'a> FnOnce(&'a mut DeploymentCreation) + Send,
    ) -> anyhow::Result<CurrentDeployment> {
        let client = self.registry_service_client().await;

        let plan = client
            .get_environment_deployment_plan(&environment_id.0)
            .await?;

        let mut deployment_creation = deployment_from_plan(&plan, &Uuid::new_v4().to_string());

        modify_deployment(&mut deployment_creation);

        let deployment = client
            .deploy_environment(&environment_id.0, &deployment_creation)
            .await?;

        self.last_deployments
            .write()
            .unwrap()
            .insert(environment_id, deployment.revision);

        Ok(deployment)
    }

    fn get_last_deployment_revision(
        &self,
        environment_id: &EnvironmentId,
    ) -> anyhow::Result<DeploymentRevision> {
        self.last_deployments
            .read()
            .unwrap()
            .get(environment_id)
            .copied()
            .ok_or_else(|| {
                anyhow!("No deployment revision recorded for environment {environment_id}")
            })
    }
}

struct HttpWorkerLogEventStream {
    read: SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
}

/// Gives the URL of the WebSocket that streams the events of the agent.
fn worker_connect_url(base_url: &url::Url, agent_id: &OwnedAgentId) -> String {
    let scheme = if base_url.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    format!(
        "{scheme}://{}:{}/v1/runtime/envs/{}/agents/{}/connect",
        base_url.host().unwrap(),
        base_url.port_or_known_default().unwrap(),
        agent_id.environment_id,
        agent_id.agent_id,
    )
}

impl HttpWorkerLogEventStream {
    async fn new(client: Arc<WorkerClientLive>, agent_id: &OwnedAgentId) -> anyhow::Result<Self> {
        let url = worker_connect_url(&client.context.base_url, agent_id);

        let mut connection_request = url
            .as_str()
            .into_client_request()
            .context("Failed to create request")?;

        {
            let headers = connection_request.headers_mut();

            if let Some(bearer_token) = client.context.bearer_token() {
                headers.insert("Authorization", format!("Bearer {bearer_token}").parse()?);
            }
        }

        let (stream, _) = tokio_tungstenite::connect_async_tls_with_config(
            connection_request,
            None,
            false,
            if url.starts_with("ws://") {
                Some(Connector::Plain)
            } else {
                None
            },
        )
        .await?;
        let (mut write, read) = stream.split();

        static PING_HELLO: &str = "hello";
        tokio::task::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                match write
                    .send(Message::Ping(PING_HELLO.as_bytes().to_vec().into()))
                    .await
                {
                    Ok(_) => {}
                    Err(error) => break error,
                };
            }
        });

        Ok(Self { read })
    }
}

#[async_trait]
impl WorkerLogEventStream for HttpWorkerLogEventStream {
    async fn message(&mut self) -> anyhow::Result<Option<LogEvent>> {
        loop {
            match self.read.next().await {
                Some(Ok(message)) => match message {
                    Message::Text(payload) => {
                        return Ok(Some(
                            serde_json::from_str::<AgentEvent>(payload.as_str())?
                                .try_into()
                                .map_err(|error: String| anyhow!(error))?,
                        ));
                    }
                    Message::Binary(payload) => {
                        return Ok(Some(
                            serde_json::from_slice::<AgentEvent>(payload.as_ref())?
                                .try_into()
                                .map_err(|error: String| anyhow!(error))?,
                        ));
                    }
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(_) => return Ok(None),
                    Message::Frame(_) => {
                        panic!("Raw frames should not be received")
                    }
                },
                Some(Err(error)) => return Err(anyhow!(error)),
                None => return Ok(None),
            }
        }
    }
}

/// Reads the whole oplog from `from` page by page, with each omitted entry read in full.
async fn read_full_oplog(
    client: &impl WorkerClient,
    agent_id: &OwnedAgentId,
    from: OplogIndex,
    include: Option<&OplogInclude>,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let mut result = Vec::new();
    let mut cursor: Option<golem_client::model::OplogCursor> = None;

    loop {
        let response = client
            .get_oplog(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                Some(from.as_u64()),
                100,
                cursor.as_ref(),
                None,
                include,
                None,
                None,
                None,
                None,
            )
            .await
            .map_err(|e| anyhow!("get_oplog failed for agent {agent_id}: {e}"))?;

        result.extend(full_oplog_entries(client, agent_id, response.entries, include).await?);
        match response.next {
            None => break,
            Some(next_cursor) => cursor = Some(next_cursor),
        }
    }

    Ok(result)
}

/// Reads each entry that an oplog page omitted in full. Tests then see the full oplog, like
/// `golem agent oplog` without `--omit-payloads`.
async fn full_oplog_entries(
    client: &impl WorkerClient,
    agent_id: &OwnedAgentId,
    page_entries: Vec<PublicOplogPageEntry>,
    include: Option<&OplogInclude>,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let mut result = Vec::with_capacity(page_entries.len());
    for page_entry in page_entries {
        match page_entry {
            PublicOplogPageEntry::Included(entry) => result.push(entry),
            PublicOplogPageEntry::Omitted(omitted) => result.push(
                read_oplog_entry(
                    client,
                    agent_id,
                    omitted.oplog_index,
                    Some(omitted.component_revision),
                    include,
                )
                .await?,
            ),
        }
    }
    Ok(result)
}

/// Reads one oplog entry in full. A read whose scan for the component revision spends the
/// server's allowance gives no entry; the next read continues the scan where it stopped.
async fn read_oplog_entry(
    client: &impl WorkerClient,
    agent_id: &OwnedAgentId,
    oplog_index: OplogIndex,
    component_revision: Option<ComponentRevision>,
    include: Option<&OplogInclude>,
) -> anyhow::Result<PublicOplogEntryWithIndex> {
    let mut revision_scan: Option<OplogRevisionScan> = None;
    loop {
        let point = revision_scan.map(|point| point.to_string());
        let read = client
            .get_oplog_entry(
                &agent_id.environment_id.0,
                &agent_id.agent_id.0,
                oplog_index.as_u64(),
                component_revision.map(Into::into),
                include,
                None,
                point.as_deref(),
                None,
                None,
            )
            .await
            .map_err(|e| {
                anyhow!(
                    "get_oplog_entry failed for agent {agent_id}, oplog index {oplog_index}: {e}"
                )
            })?;
        match read.entry {
            Some(entry) => return Ok(entry),
            None => revision_scan = Some(read.revision_scan),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::worker_connect_url;
    use golem_common::model::AgentId;
    use golem_common::model::agent::OwnedAgentId;
    use golem_common::model::environment::EnvironmentId;
    use test_r::test;
    use uuid::Uuid;

    #[test]
    fn the_connect_url_uses_wss_for_an_https_gateway() {
        let environment_id = EnvironmentId(Uuid::nil());
        let agent_id = AgentId::from_parts(7, 42);

        assert_eq!(
            worker_connect_url(
                &url::Url::parse("https://release.dev-api.golem.cloud").unwrap(),
                &OwnedAgentId::new(environment_id, &agent_id)
            ),
            "wss://release.dev-api.golem.cloud:443/v1/runtime/envs/00000000-0000-0000-0000-000000000000/agents/00000007-0000-8000-8000-00000000002a/connect"
        );
    }
}
