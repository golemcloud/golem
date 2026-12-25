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

pub mod debug_render;
mod fixture_config;
pub mod invocation_error;
pub mod invocation_session;
pub mod output_ledger;

pub use output_ledger::OutputLedger;

use self::debug_render::debug_render_oplog_entry;
use crate::components::redis::Redis;
use crate::model::IFSEntry;
use crate::oplog::OplogView;
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use bytes::Bytes;
use golem_api_grpc::proto::golem::worker::v1::agent_error::Error as WorkerGrpcError;
use golem_api_grpc::proto::golem::worker::v1::worker_execution_error;
use golem_api_grpc::proto::golem::worker::{LogEvent, StdErrLog, StdOutLog, log_event};
use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
use golem_common::base_model::PromiseId;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::application::{Application, ApplicationId};
use golem_common::model::card::owner::{EmptyOwnerPattern, PolymorphicEmptyOwnerPattern};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    NetworkResourcePattern, PolymorphicClassPermissionPattern, PolymorphicPermissionPattern,
    ResourcePattern, ToolPermissionMonomorphizationContext, default_tool_initial_permission_grants,
    parse_polymorphic_permission,
};
use golem_common::model::component::{
    AgentFilePermissions, AgentTypeInitialPermissions, AgentTypeProvisionConfigCreation,
    AgentTypeProvisionConfigUpdate, CanonicalFilePath, ComponentDto, ComponentId, ComponentName,
    ComponentRevision, ComponentUpdate, PluginComponentSource, PluginGrantSource,
    PluginInstallation, PluginInstallationSource, PluginPriority,
};
use golem_common::model::filesystem::FileReadSource;
use golem_common::schema::{
    FromSchema, IntoSchema, SchemaValue, TypedSchemaValue, try_into_typed_schema_value,
};

use golem_common::model::InterruptKind;
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentFileSystemNode, AgentMetadataDto, FailedUpdate, RevertWorkerTarget,
    SuccessfulUpdate, UpdateRecord,
};
use golem_common::model::deployment::{
    CurrentDeployment, DeploymentCreation, DeploymentPlan, DeploymentRevision, DeploymentVersion,
};
use golem_common::model::diff::{self, Hashable};
use golem_common::model::domain_registration::{Domain, DomainRegistrationCreation};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentUpdate};
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId;
use golem_common::model::environment_tool_grant::EnvironmentToolGrantWithDetails;
use golem_common::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantWithDetails;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_common::model::tool::{RemoteToolDeployment, ToolBindingInput, ToolName};
use golem_common::model::tool_middleware::{
    RemoteToolMiddlewareDeployment, ToolMiddlewareInstallation,
};
use golem_common::model::{AgentFilter, AgentStatus, IdempotencyKey, OplogIndex, ScanCursor};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::UpdateDrainOptions;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::fs::File;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot::Sender;
use tracing::{Instrument, debug, info};
use uuid::Uuid;

/// Reads the typed native request projection from a public method invocation.
/// Stream leaves remain ordinal placeholders, not executable endpoints.
pub fn original_native_method_input(input: &TypedSchemaValue) -> anyhow::Result<SchemaValue> {
    use golem_common::model::agent::PublicMethodInput;

    let PublicMethodInput::Native { value, .. } = PublicMethodInput::from_value(input.value())?
    else {
        anyhow::bail!("expected a native method request")
    };
    Ok(value)
}

/// Represents a test component whose analysis cache has been pre-warmed
/// during test-r dependency initialization. Tests that depend on a
/// `PrecompiledComponent` are guaranteed that the expensive `extract_agent_types`
/// and metadata analysis have already been performed.
#[derive(Clone, Debug)]
pub struct PrecompiledComponent {
    /// The WASM file name (without .wasm extension) in the test-components directory
    pub wasm_name: String,
    /// The WIT package name used as the component name (passed to `.name()`)
    pub package_name: String,
}

/// The value tree of `value`, for comparing with a decoded `SchemaValue`. It compares the exact
/// tree, so it accepts nothing that the literal it replaces would reject.
pub fn schema_value<T: IntoSchema + ?Sized>(value: &T) -> SchemaValue {
    try_into_typed_schema_value(value)
        .unwrap_or_else(|error| panic!("the test value has no schema: {error:?}"))
        .value()
        .clone()
}

/// A deployment of the environment that `plan` describes, at the plan's current revision and
/// with its hash, under `version`. It sets no secret, quota or retry defaults, no tools, no MCP
/// imports and no tool middlewares. Set those with struct-update syntax:
/// `DeploymentCreation { publish_tools, ..deployment_from_plan(&plan, "1.0.0") }`.
pub fn deployment_from_plan(plan: &DeploymentPlan, version: &str) -> DeploymentCreation {
    DeploymentCreation {
        current_revision: plan.current_revision,
        expected_deployment_hash: plan.deployment_hash,
        version: DeploymentVersion(version.to_string()),
        agent_secret_defaults: Vec::new(),
        quota_resource_defaults: Vec::new(),
        retry_policy_defaults: Vec::new(),
        publish_tools: Vec::new(),
        remote_tools: Vec::new(),
        mcp_imports: Vec::new(),
        publish_tool_middlewares: Vec::new(),
        remote_tool_middlewares: Vec::new(),
        universal_tool_middlewares: Vec::new(),
        environment_tool_middleware_bindings: Default::default(),
        agent_tool_middleware_bindings: Default::default(),
        replace_incompatible_agent_secrets: false,
    }
}

/// A deployment of the environment that `plan` describes, built together with its hash input:
/// each part goes into the request and into the hash input, so the expected hash matches the
/// request.
pub struct DeploymentBuilder {
    creation: DeploymentCreation,
    hash_input: diff::Deployment,
}

impl DeploymentBuilder {
    /// Starts from `deployment_from_plan(plan, version)` and `plan.to_diffable()`.
    pub fn from_plan(plan: &DeploymentPlan, version: &str) -> Self {
        Self {
            creation: deployment_from_plan(plan, version),
            hash_input: plan.to_diffable(),
        }
    }

    /// Publishes the tool: adds it to `publish_tools` and to the hash input's `published_tools`.
    pub fn publish_tool(mut self, name: &ToolName) -> Self {
        self.creation.publish_tools.push(name.clone());
        self.hash_input.published_tools.insert(name.to_string());
        self
    }

    /// Deploys the selected granted release with one shared declaration configuration and caller
    /// reachability. Panics if the request selects a different release than the supplied grant.
    pub fn remote_tool(
        mut self,
        grant: &EnvironmentToolGrantWithDetails,
        request: RemoteToolDeployment,
    ) -> Self {
        use golem_common::model::tool_release::ToolReleaseReference;
        let selects_grant = match &request.release {
            ToolReleaseReference::ById(reference) => reference.release_id == grant.release.id,
            ToolReleaseReference::ByCoordinates(reference) => {
                reference.account == grant.release_owner.email
                    && reference.name == grant.release.name
                    && reference.version == grant.release.version
            }
        };
        assert!(
            selects_grant,
            "Remote tool declaration must select the supplied granted release"
        );
        let hash_input = diff::RemoteToolDeployment {
            tool: grant.release.name.clone(),
            release_id: grant.release.id,
            version: grant.release.version.clone(),
            source_digest: grant.release.source_digest,
            owner_account_id: grant.release_owner.id,
            owner_account_email: grant.release_owner.email.clone(),
            metadata_version: grant.release.metadata_version.clone(),
            metadata_digest: grant.release.metadata_digest,
            provision: (&request.configuration.provision).into(),
            initial_permissions: request.configuration.initial_permissions.clone(),
            binding: request.configuration.binding.clone(),
            components: request.components.clone(),
            agents: request.agents.clone(),
        };
        self.hash_input
            .remote_tools
            .insert(request.name.to_string(), hash_input.into());
        self.creation.remote_tools.push(request);
        self
    }

    /// The hash of the remote tool `name` in the hash input: the hash that the deployment
    /// summary reports for the remote tool of that name.
    pub fn remote_tool_hash(&self, name: &ToolName) -> anyhow::Result<diff::Hash> {
        Ok(self
            .hash_input
            .remote_tools
            .get(name.as_str())
            .with_context(|| format!("the deployment has no remote tool {name}"))?
            .hash()?)
    }

    /// Deploys the granted middleware release.
    pub fn remote_middleware(
        mut self,
        grant: &EnvironmentToolMiddlewareGrantWithDetails,
        request: RemoteToolMiddlewareDeployment,
    ) -> Self {
        self.hash_input.remote_tool_middleware_deployments.insert(
            request.name.to_string(),
            diff::RemoteToolMiddlewareDeployment::from_metadata(
                &grant.release,
                grant.release_owner.id,
                grant.release_owner.email.clone(),
                request.provision.clone(),
            )
            .into(),
        );
        self.creation.remote_tool_middlewares.push(request);
        self
    }

    /// Installs the middleware for every tool.
    pub fn universal_middleware(mut self, installation: ToolMiddlewareInstallation) -> Self {
        self.creation.universal_tool_middlewares.push(installation);
        self
    }

    /// The request, with `expected_deployment_hash` set to the hash of the hash input. The hash
    /// input's universal middlewares become exactly the request's. Remote tools and remote
    /// middlewares are inserted over the plan's entries of the same name.
    pub fn build(mut self) -> anyhow::Result<DeploymentCreation> {
        self.hash_input.universal_tool_middlewares =
            self.creation.universal_tool_middlewares.clone();
        self.creation.expected_deployment_hash = self.hash_input.hash()?;
        Ok(self.creation)
    }
}

/// A component update at `current_revision` that changes nothing; a base for struct-update
/// syntax.
pub fn component_update(current_revision: ComponentRevision) -> ComponentUpdate {
    ComponentUpdate {
        current_revision,
        package_metadata: None,
        component_provision_config: None,
        agent_types: None,
        oplog_processor_config: None,
        agent_type_provision_config_updates: None,
        tools: None,
        tool_deployment_config_updates: None,
        tool_middlewares: None,
        tool_middleware_provision_config_updates: None,
        allow_incompatible_config: false,
    }
}

/// An update of `environment` at its current revision that changes nothing; a base for
/// struct-update syntax.
pub fn environment_update(environment: &Environment) -> EnvironmentUpdate {
    EnvironmentUpdate {
        current_revision: environment.revision,
        name: None,
        compatibility_check: None,
        tool_compatibility_mode: None,
        version_check: None,
        security_overrides: None,
    }
}

/// Default permissions for tests that predate host-call enforcement and exercise host APIs.
pub fn default_test_agent_initial_permissions_for_account(
    account_email: AccountEmail,
) -> AgentTypeInitialPermissions {
    default_test_agent_initial_permissions(RecipientPattern::Account {
        account: account_email,
    })
}

/// The default initial card of agents without its `card` grant.
///
/// Test agents manage no cards by default. A test whose agent derives, inspects, installs or
/// revokes a card names those verbs in that agent's own initial card, so that no test depends on
/// the default card's `card` grant.
pub(crate) fn default_agent_initial_permissions_without_card_grants(
    recipient: RecipientPattern,
) -> AgentTypeInitialPermissions {
    let mut permissions = AgentTypeInitialPermissions::default_for_recipient(recipient);
    permissions
        .lower_bound
        .positive
        .retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Card(_)));
    permissions
}

/// The default initial card of agents without its `card` grant, plus grants that name the
/// loopback addresses: test peers listen there, and the default `network` wildcard reaches only
/// public addresses over raw sockets.
pub fn default_test_agent_initial_permissions(
    recipient: RecipientPattern,
) -> AgentTypeInitialPermissions {
    let mut permissions = default_agent_initial_permissions_without_card_grants(recipient.clone());
    add_loopback_network_permissions(&mut permissions, recipient);
    permissions
}

pub(crate) fn default_test_tool_initial_permissions(
    context: &ToolPermissionMonomorphizationContext,
) -> AgentTypeInitialPermissions {
    let grants = default_tool_initial_permission_grants(context)
        .into_iter()
        .filter(|grant| !matches!(grant, PolymorphicPermissionPattern::Card(_)))
        .collect();
    let mut permissions =
        AgentTypeInitialPermissions::from_patterns(grants, Vec::new(), Vec::new(), Vec::new());
    add_loopback_network_permissions(&mut permissions, context.recipient());
    permissions
}

fn add_loopback_network_permissions(
    permissions: &mut AgentTypeInitialPermissions,
    recipient: RecipientPattern,
) {
    for loopback in ["127.0.0.1", "[::1]"] {
        permissions
            .lower_bound
            .positive
            .push(PolymorphicPermissionPattern::Network(
                PolymorphicClassPermissionPattern {
                    owner: PolymorphicEmptyOwnerPattern::Concrete(EmptyOwnerPattern),
                    recipient: recipient.clone(),
                    verb: None,
                    resource: NetworkResourcePattern::parse_resource(loopback)
                        .expect("loopback network grants are valid"),
                },
            ));
    }
}

pub(crate) fn default_agent_type_provision_config_creation_for_account(
    account_email: AccountEmail,
) -> AgentTypeProvisionConfigCreation {
    AgentTypeProvisionConfigCreation {
        initial_permissions: default_test_agent_initial_permissions_for_account(account_email),
        env: BTreeMap::new(),
        config: Vec::new(),
        plugin_installations: Vec::new(),
        files: BTreeMap::new(),
    }
}

impl PrecompiledComponent {
    pub fn new(wasm_name: &str, package_name: &str) -> Self {
        Self {
            wasm_name: wasm_name.to_string(),
            package_name: package_name.to_string(),
        }
    }
}

pub struct EnvironmentOptions {
    pub compatibility_check: bool,
    pub version_check: bool,
    pub security_overrides: bool,
}

pub struct LogOutputGuard {
    abort_tx: Option<Sender<()>>,
}

impl LogOutputGuard {
    fn new(abort_tx: Sender<()>) -> Self {
        Self {
            abort_tx: Some(abort_tx),
        }
    }
}

impl Drop for LogOutputGuard {
    fn drop(&mut self) {
        if let Some(abort_tx) = self.abort_tx.take() {
            let _ = abort_tx.send(());
        }
    }
}

/// Schema-native result of an agent invocation.
///
/// Wraps the decoded output [`SchemaValue`], which is absent for
/// [`OutputSchema::Unit`](golem_common::schema::OutputSchema::Unit) methods.
/// Prefer the typed [`into_typed`](AgentResult::into_typed) accessor; fall back
/// to the raw [`into_return_value`](AgentResult::into_return_value) /
/// [`value`](AgentResult::value) only where a value cannot be decoded into a
/// Rust type.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentResult {
    value: Option<SchemaValue>,
    agent_id: OwnedAgentId,
    background_failure: Option<String>,
}

impl AgentResult {
    pub fn new(value: Option<SchemaValue>, agent_id: OwnedAgentId) -> Self {
        Self {
            value,
            agent_id,
            background_failure: None,
        }
    }

    /// The result with the background failure that the result lookup reported.
    pub fn with_background_failure(self, background_failure: Option<String>) -> Self {
        Self {
            background_failure,
            ..self
        }
    }

    /// The failure of the agent during the background work of the invocation, after it
    /// recorded this result. Only a later lookup of the result reports it.
    pub fn background_failure(&self) -> Option<&str> {
        self.background_failure.as_deref()
    }

    pub fn agent_id(&self) -> &OwnedAgentId {
        &self.agent_id
    }

    /// The raw decoded output value, if the method returned one.
    pub fn value(&self) -> Option<&SchemaValue> {
        self.value.as_ref()
    }

    /// `true` when the method returned no value (unit-returning method).
    pub fn is_empty(&self) -> bool {
        self.value.is_none()
    }

    /// Consume the result, returning the raw output [`SchemaValue`] if present.
    ///
    /// Schema-native replacement for the legacy `DataValue::into_return_value`.
    pub fn into_return_value(self) -> Option<SchemaValue> {
        self.value
    }

    /// Decode the output value into a Rust type via [`FromSchema`].
    ///
    /// Errors if the method returned no value or the value does not match `T`.
    pub fn into_typed<T: FromSchema>(self) -> anyhow::Result<T> {
        let value = self
            .value
            .ok_or_else(|| anyhow!("agent method returned no value to decode"))?;
        T::from_value(&value).map_err(|err| anyhow!("failed to decode agent result: {err}"))
    }
}

#[async_trait]
// TestDsl for everything needed by the worker-executor tests
pub trait TestDsl {
    type WorkerError: std::error::Error + Sync + Send + 'static;

    fn redis(&self) -> Arc<dyn Redis>;

    fn account_email(&self) -> AccountEmail;

    fn component(
        &self,
        environment_id: &EnvironmentId,
        name: &str,
    ) -> StoreComponentBuilder<'_, Self> {
        StoreComponentBuilder::new(self, *environment_id, name.to_string())
    }

    /// Creates a `StoreComponentBuilder` from a `PrecompiledComponent`, automatically
    /// setting both the WASM file name and the package name.
    fn component_dep(
        &self,
        environment_id: &EnvironmentId,
        precompiled: &PrecompiledComponent,
    ) -> StoreComponentBuilder<'_, Self> {
        self.component(environment_id, &precompiled.wasm_name)
            .name(&precompiled.package_name)
    }

    async fn store_component_with(
        &self,
        wasm_name: &str,
        environment_id: EnvironmentId,
        name: &str,
        unique: bool,
        agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfigCreation>,
        tool_agent_bindings: BTreeMap<ToolName, BTreeMap<AgentTypeName, ToolBindingInput>>,
        files_for_archive: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto>;

    async fn get_latest_component_revision(
        &self,
        component_id: &ComponentId,
    ) -> anyhow::Result<ComponentDto>;

    async fn get_component_at_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<ComponentDto>;

    async fn update_component(
        &self,
        component_id: &ComponentId,
        name: &str,
    ) -> anyhow::Result<ComponentDto> {
        let latest_revision = self.get_latest_component_revision(component_id).await?;
        self.update_component_with(
            component_id,
            latest_revision.revision,
            Some(name),
            None,
            Vec::new(),
        )
        .await
    }

    async fn update_component_with_files(
        &self,
        component_id: &ComponentId,
        agent_type: &str,
        name: &str,
        files: Vec<IFSEntry>,
    ) -> anyhow::Result<ComponentDto> {
        use golem_common::model::component::{AgentFileOptions, AgentFilePath, ArchiveFilePath};
        let latest_revision = self.get_latest_component_revision(component_id).await?;
        // Collect all existing file paths for this agent type to remove them first
        let files_to_remove = latest_revision
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName(agent_type.to_string()))
            .map(|c| c.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>())
            .unwrap_or_default();
        let files_to_add_or_update = files
            .iter()
            .map(|f| {
                (
                    ArchiveFilePath(f.target_path.clone()),
                    AgentFileOptions {
                        target_path: AgentFilePath(f.target_path.clone()),
                        permissions: f.permissions,
                    },
                )
            })
            .collect();
        let update = AgentTypeProvisionConfigUpdate {
            files_to_remove,
            files_to_add_or_update,
            ..Default::default()
        };
        self.update_component_with(
            component_id,
            latest_revision.revision,
            Some(name),
            Some(BTreeMap::from([(
                AgentTypeName(agent_type.to_string()),
                update,
            )])),
            files,
        )
        .await
    }

    async fn update_component_with_env(
        &self,
        component_id: &ComponentId,
        agent_type: &str,
        name: &str,
        env: &[(String, String)],
    ) -> anyhow::Result<ComponentDto> {
        let latest_revision = self.get_latest_component_revision(component_id).await?;
        let update = AgentTypeProvisionConfigUpdate {
            env: Some(BTreeMap::from_iter(env.iter().cloned())),
            ..Default::default()
        };
        self.update_component_with(
            component_id,
            latest_revision.revision,
            Some(name),
            Some(BTreeMap::from([(
                AgentTypeName(agent_type.to_string()),
                update,
            )])),
            Vec::new(),
        )
        .await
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
    ) -> anyhow::Result<ComponentDto>;

    async fn try_start_agent(
        &self,
        component_id: &ComponentId,
        key: ParsedAgentKey,
    ) -> anyhow::Result<Result<OwnedAgentId, Self::WorkerError>> {
        self.try_start_agent_with(
            component_id,
            key,
            HashMap::new(),
            Vec::<AgentConfigEntryDto>::new(),
        )
        .await
    }

    /// Starts the keyed agent of `key`, which the component implements, and returns its ID in
    /// the component's environment. Without `env` and `config` overrides it upserts the agent,
    /// so an existing agent is returned as it is. With an override it creates the keyed agent
    /// with the overrides, which fails when the agent already exists.
    async fn try_start_agent_with(
        &self,
        component_id: &ComponentId,
        key: ParsedAgentKey,
        env: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
    ) -> anyhow::Result<Result<OwnedAgentId, Self::WorkerError>>;

    async fn start_agent(
        &self,
        component_id: &ComponentId,
        key: ParsedAgentKey,
    ) -> anyhow::Result<OwnedAgentId> {
        self.start_agent_with(
            component_id,
            key,
            HashMap::new(),
            Vec::<AgentConfigEntryDto>::new(),
        )
        .await
    }

    async fn start_agent_with(
        &self,
        component_id: &ComponentId,
        key: ParsedAgentKey,
        env: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
    ) -> anyhow::Result<OwnedAgentId> {
        let result = self
            .try_start_agent_with(component_id, key, env, config)
            .await?;
        Ok(result?)
    }

    async fn invoke_agent(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<()> {
        self.invoke_agent_with_key(
            component,
            agent_id,
            &IdempotencyKey::fresh(),
            method_name,
            params,
        )
        .await
    }

    async fn invoke_agent_with_key(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: &IdempotencyKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<()>;

    async fn invoke_and_await_agent(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        self.invoke_and_await_agent_impl(component, agent_id, None, None, method_name, params)
            .await
    }

    async fn invoke_and_await_agent_with_key(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: &IdempotencyKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        self.invoke_and_await_agent_impl(
            component,
            agent_id,
            Some(idempotency_key),
            None,
            method_name,
            params,
        )
        .await
    }

    /// Invokes an agent method, waits for its result and decodes the returned value into `T`
    /// with [`AgentResult::into_typed`].
    async fn invoke_and_await_typed<T: FromSchema + Send>(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.invoke_and_await_agent(component, agent_id, method_name, params)
            .await?
            .into_typed()
    }

    /// As [`TestDsl::invoke_and_await_typed`], with the idempotency key of the invocation.
    async fn invoke_and_await_typed_with_key<T: FromSchema + Send>(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: &IdempotencyKey,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.invoke_and_await_agent_with_key(
            component,
            agent_id,
            idempotency_key,
            method_name,
            params,
        )
        .await?
        .into_typed()
    }

    /// Invokes an agent as the given caller, as the read-only cache tests do: two callers
    /// never share a cached result.
    async fn invoke_and_await_agent_as_caller(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        caller: golem_common::model::caller::Caller,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult> {
        self.invoke_and_await_agent_impl(
            component,
            agent_id,
            None,
            Some(caller),
            method_name,
            params,
        )
        .await
    }

    async fn invoke_and_await_agent_impl(
        &self,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        idempotency_key: Option<&IdempotencyKey>,
        caller: Option<golem_common::model::caller::Caller>,
        method_name: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<AgentResult>;

    async fn revert(
        &self,
        agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
    ) -> anyhow::Result<()>;

    async fn get_oplog(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>>;

    /// Reads the oplog like [`TestDsl::get_oplog`], and asks for the verified claims of the users
    /// among the callers.
    async fn get_oplog_with_claims(
        &self,
        agent_id: &OwnedAgentId,
        from: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>>;

    async fn get_oplog_last_index(&self, agent_id: &OwnedAgentId) -> anyhow::Result<u64>;

    async fn search_oplog(
        &self,
        agent_id: &OwnedAgentId,
        query: &str,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>>;

    /// Reads every page of the agent's recorded output, its lines in oplog order. A line that a
    /// page omits is read in full from the oplog.
    async fn get_agent_log(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<Vec<golem_common::model::oplog::AgentLogLine>>;

    async fn check_oplog_is_queryable(&self, agent_id: &OwnedAgentId) -> crate::Result<()> {
        let entries = self.get_oplog(agent_id, OplogIndex::INITIAL).await?;

        for entry in entries {
            debug!(
                "#{}:\n{}",
                entry.oplog_index,
                debug_render_oplog_entry(&entry.entry)
            );
        }

        Ok(())
    }

    /// Returns the current maximum oplog index for an agent, or
    /// `OplogIndex::INITIAL` if the oplog is empty.
    ///
    /// Used together with [`count_oplog_entries_since`] to assert that the
    /// oplog grew by exactly N entries of a given kind between two points in
    /// the test (covers the "oplog grew by exactly N" assertions in the
    /// read-only test suite, e.g. issue #3393 T3 / T8 / T10 / T11 / R1 / R3 /
    /// H2 / H3).
    async fn oplog_max_index(&self, agent_id: &OwnedAgentId) -> anyhow::Result<OplogIndex> {
        let entries = self.get_oplog(agent_id, OplogIndex::INITIAL).await?;
        Ok(entries
            .last()
            .map(|e| e.oplog_index)
            .unwrap_or(OplogIndex::INITIAL))
    }

    async fn simulated_crash(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()>;

    async fn resume(&self, agent_id: &OwnedAgentId, force: bool) -> anyhow::Result<()>;

    /// Completes the promise of an agent of `environment_id`. A [`PromiseId`] names the agent
    /// only by its agent ID, so the environment is given alongside it.
    async fn complete_promise(
        &self,
        environment_id: &EnvironmentId,
        promise_id: &PromiseId,
        data: Vec<u8>,
    ) -> anyhow::Result<()>;

    /// The ID of the promise that the agent's current incarnation created at `oplog_idx`.
    ///
    /// It reads the fingerprint of the current incarnation, not the one the guest received. A test
    /// that deletes and re-creates the agent must use the promise ID that the guest returned.
    async fn promise_id(
        &self,
        agent_id: &OwnedAgentId,
        oplog_idx: OplogIndex,
    ) -> anyhow::Result<PromiseId> {
        Ok(PromiseId {
            agent_id: agent_id.agent_id,
            fingerprint: self.get_worker_metadata(agent_id).await?.fingerprint,
            oplog_idx,
        })
    }

    /// Completes, with no data, the promise that the agent's current incarnation created at
    /// `oplog_idx`: the promise of [`TestDsl::promise_id`], in the agent's environment.
    async fn complete_promise_at(
        &self,
        agent_id: &OwnedAgentId,
        oplog_idx: OplogIndex,
    ) -> anyhow::Result<()> {
        let promise_id = self.promise_id(agent_id, oplog_idx).await?;
        self.complete_promise(&agent_id.environment_id, &promise_id, Vec::new())
            .await
    }

    async fn make_worker_log_event_stream(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<impl WorkerLogEventStream>;

    async fn capture_output(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<UnboundedReceiver<LogEvent>> {
        let mut stream = self.make_worker_log_event_stream(agent_id).await?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(
            async move {
                while let Some(event) = stream.message().await.expect("Failed to get message") {
                    debug!("Received event: {:?}", event);
                    let _ = tx.send(event);
                }

                debug!("Finished receiving events");
            }
            .in_current_span(),
        );
        Ok(rx)
    }

    async fn capture_output_with_termination(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<(UnboundedReceiver<Option<LogEvent>>, Sender<()>)> {
        let mut stream = self.make_worker_log_event_stream(agent_id).await?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (abort_tx, mut abort_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(
            async move {
                loop {
                    tokio::select! {
                        msg = stream.message() => {
                            match msg {
                                Ok(Some(event)) =>  {
                                    debug!("Received event: {:?}", event);
                                    tx.send(Some(event)).expect("Failed to send event");
                                }
                                Ok(None) => {
                                    break;
                                }
                                Err(e) => {
                                    panic!("Failed to get message: {e:?}");
                                }
                            }
                        }
                        _ = (&mut abort_rx) => {
                            break;
                        }
                    }
                }

                debug!("Finished receiving events");

                let _ = tx.send(None);
            }
            .in_current_span(),
        );

        Ok((rx, abort_tx))
    }

    async fn log_output(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()> {
        let mut stream = self.make_worker_log_event_stream(agent_id).await?;
        tokio::spawn(
            async move {
                loop {
                    match stream.message().await {
                        Ok(Some(event)) => {
                            info!("Received event: {:?}", event);
                        }
                        Ok(None) => {
                            debug!("Finished receiving events");
                            break;
                        }
                        Err(err) => {
                            debug!("Log output stream closed: {err}");
                            break;
                        }
                    }
                }
            }
            .in_current_span(),
        );
        Ok(())
    }

    async fn log_output_scoped(&self, agent_id: &OwnedAgentId) -> anyhow::Result<LogOutputGuard> {
        let mut stream = self.make_worker_log_event_stream(agent_id).await?;
        let (abort_tx, mut abort_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(
            async move {
                loop {
                    tokio::select! {
                        msg = stream.message() => {
                            match msg {
                                Ok(Some(event)) => {
                                    info!("Received event: {:?}", event);
                                }
                                Ok(None) => {
                                    debug!("Finished receiving events");
                                    break;
                                }
                                Err(err) => {
                                    debug!("Log output stream closed: {err}");
                                    break;
                                }
                            }
                        }
                        _ = (&mut abort_rx) => {
                            debug!("Aborting log output stream");
                            break;
                        }
                    }
                }
            }
            .in_current_span(),
        );

        Ok(LogOutputGuard::new(abort_tx))
    }

    async fn auto_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()>;

    async fn snapshot_assisted_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()>;

    async fn manual_update_worker(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
    ) -> anyhow::Result<()>;

    /// Like [`Self::manual_update_worker`], with the options of the update's drain. Gives the
    /// index of the update attempt.
    async fn manual_update_worker_with_drain(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        drain: UpdateDrainOptions,
    ) -> anyhow::Result<OplogIndex>;

    /// Updates an agent as the given caller, which the agent records as the requester of the
    /// update, and gives the index of the update attempt. Only the worker-executor gRPC DSL can
    /// send a caller: the REST DSL refuses one, because REST takes the caller from the request's
    /// credentials.
    async fn update_worker_as_caller(
        &self,
        agent_id: &OwnedAgentId,
        mode: golem_common::model::agent::AgentUpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        caller: golem_common::model::caller::Caller,
    ) -> anyhow::Result<OplogIndex>;

    async fn delete_worker(&self, agent_id: &OwnedAgentId) -> anyhow::Result<()>;

    async fn get_worker_metadata_opt(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<Option<AgentMetadataDto>>;

    async fn get_worker_metadata(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<AgentMetadataDto> {
        match self.get_worker_metadata_opt(agent_id).await? {
            Some(worker_metadata) => Ok(worker_metadata),
            None => Err(anyhow!("Worker not found: {}", agent_id)),
        }
    }

    /// Lists the agents of one agent type of the environment. The listing is per agent type,
    /// so the cursor pages through the agents of `agent_type` only.
    async fn get_workers_metadata(
        &self,
        environment_id: &EnvironmentId,
        agent_type: &AgentTypeName,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
    ) -> anyhow::Result<(Option<ScanCursor>, Vec<AgentMetadataDto>)>;

    /// Lists the agents of `agent_type` that match `filter`, following the cursors from
    /// `ScanCursor::default()` until the listing ends, and returns every page in order.
    async fn agent_metadata_pages(
        &self,
        environment_id: &EnvironmentId,
        agent_type: &AgentTypeName,
        filter: Option<AgentFilter>,
        count: u64,
        precise: bool,
    ) -> anyhow::Result<Vec<Vec<AgentMetadataDto>>> {
        let mut pages = Vec::new();
        let mut cursor = ScanCursor::default();
        loop {
            let (next_cursor, page) = self
                .get_workers_metadata(
                    environment_id,
                    agent_type,
                    filter.clone(),
                    cursor,
                    count,
                    precise,
                )
                .await?;
            pages.push(page);
            match next_cursor {
                Some(next) => cursor = next,
                None => break,
            }
        }
        Ok(pages)
    }

    async fn wait_for_status(
        &self,
        agent_id: &OwnedAgentId,
        status: AgentStatus,
        timeout: Duration,
    ) -> anyhow::Result<AgentMetadataDto> {
        self.wait_for_statuses(agent_id, &[status], timeout).await
    }

    #[tracing::instrument(level = "info", skip(self, statuses, timeout), fields(%agent_id))]
    async fn wait_for_statuses(
        &self,
        agent_id: &OwnedAgentId,
        statuses: &[AgentStatus],
        timeout: Duration,
    ) -> anyhow::Result<AgentMetadataDto> {
        let start = Instant::now();
        let mut last_known = None;
        while start.elapsed() < timeout {
            let metadata = self.get_worker_metadata(agent_id).await?;

            if statuses.contains(&metadata.status) {
                return Ok(metadata);
            }

            last_known = Some(metadata.clone());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Err(anyhow!(
            "Timeout waiting for worker status {} (last known: {last_known:?})",
            statuses
                .iter()
                .map(|s| format!("{s:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    /// Reads the agent's metadata until `predicate` holds, and returns that metadata. Fails after
    /// `timeout` with `what` and the last metadata read.
    async fn wait_for_metadata(
        &self,
        agent_id: &OwnedAgentId,
        timeout: Duration,
        what: impl Display + Send + Sync,
        predicate: impl for<'m> Fn(&'m AgentMetadataDto) -> bool + Send + Sync,
    ) -> anyhow::Result<AgentMetadataDto> {
        within(timeout, what, async {
            loop {
                let metadata = self.get_worker_metadata(agent_id).await?;
                if predicate(&metadata) {
                    return Ok(metadata);
                }
                tokio::time::sleep(METADATA_POLL_INTERVAL).await;
            }
        })
        .await?
    }

    /// Reads the agent's public oplog until `predicate` holds, and returns that oplog. Fails
    /// after `timeout` with `what` and the last oplog read.
    async fn wait_for_oplog(
        &self,
        agent_id: &OwnedAgentId,
        timeout: Duration,
        what: impl Display + Send + Sync,
        predicate: impl for<'o> Fn(&'o [PublicOplogEntryWithIndex]) -> bool + Send + Sync,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let deadline = Instant::now() + timeout;
        loop {
            let oplog = self.get_oplog(agent_id, OplogIndex::INITIAL).await?;
            if predicate(&oplog) {
                return Ok(oplog);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "timed out after {timeout:?} waiting for {what}; the oplog: {}",
                oplog.describe()
            );
            tokio::time::sleep(OPLOG_POLL_INTERVAL).await;
        }
    }

    /// Reads the agent's metadata until its update counts equal `expected`, and returns that
    /// metadata.
    async fn wait_for_update_counts(
        &self,
        agent_id: &OwnedAgentId,
        expected: UpdateCounts,
        timeout: Duration,
    ) -> anyhow::Result<AgentMetadataDto> {
        self.wait_for_metadata(
            agent_id,
            timeout,
            format!("{agent_id} to have the update counts {expected:?}"),
            |metadata| UpdateCounts::of(metadata) == expected,
        )
        .await
    }

    #[tracing::instrument(level = "info", skip(self, timeout), fields(%agent_id))]
    async fn wait_for_component_revision(
        &self,
        agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        timeout: Duration,
    ) -> anyhow::Result<AgentMetadataDto> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            let metadata = self.get_worker_metadata(agent_id).await?;

            if metadata.component_revision >= target_revision {
                return Ok(metadata);
            }

            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Err(anyhow!(
            "Timeout waiting for agent {agent_id} to reach component revision {target_revision}"
        ))
    }

    async fn cancel_invocation(
        &self,
        agent_id: &OwnedAgentId,
        idempotency_key: &golem_common::model::InvocationId,
    ) -> anyhow::Result<bool>;

    /// Lists the node at `path` of the agent and gives where the listing found the files. Without
    /// `latest`, an unloaded or failed agent lists its newest filesystem snapshot; with `latest`,
    /// an agent that can run is loaded and lists its live files.
    async fn list_files(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        latest: bool,
    ) -> anyhow::Result<(FileReadSource, Vec<AgentFileSystemNode>)>;

    async fn get_file_system_node(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
    ) -> anyhow::Result<Vec<AgentFileSystemNode>> {
        Ok(self.list_files(agent_id, path, false).await?.1)
    }

    /// Reads the file at `path` of the agent and gives where the read found it. Without `latest`,
    /// an unloaded agent gives the file of its newest filesystem snapshot; with `latest`, an agent
    /// that can run is loaded and gives its live file. An agent that cannot run (failed, exited or
    /// never-live) gives the file of its newest filesystem snapshot in both modes.
    async fn read_file(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
        latest: bool,
    ) -> anyhow::Result<(FileReadSource, Bytes)>;

    async fn get_file_contents(
        &self,
        agent_id: &OwnedAgentId,
        path: &str,
    ) -> anyhow::Result<Bytes> {
        Ok(self.read_file(agent_id, path, false).await?.1)
    }

    /// Forks the agent at `oplog_index` into a new agent of the same type and environment.
    /// Golem issues the ID of the new agent.
    async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        oplog_index: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId>;

    /// Forks the agent at `oplog_index` into a new never-live sandbox fork. Only the executor
    /// test DSL can request the mark; the public fork API does not carry it yet.
    async fn fork_worker_never_live(
        &self,
        _source_agent_id: &OwnedAgentId,
        _oplog_index: OplogIndex,
    ) -> anyhow::Result<OwnedAgentId> {
        Err(anyhow::anyhow!(
            "never-live forks are only available through the executor test DSL"
        ))
    }
}

#[async_trait]
// TestDsl for multi service tests and benchmarks
pub trait TestDslExtended: TestDsl {
    fn account_id(&self) -> &AccountId;
    fn custom_request_port(&self) -> u16;

    async fn registry_service_client(&self) -> RegistryServiceClientLive;

    async fn app(&self) -> anyhow::Result<Application>;

    async fn env(&self, application_id: &ApplicationId) -> anyhow::Result<Environment>;

    async fn app_and_env(&self) -> anyhow::Result<(Application, Environment)>;

    async fn app_and_env_custom(
        &self,
        environment_options: &EnvironmentOptions,
    ) -> anyhow::Result<(Application, Environment)>;

    async fn register_domain(&self, environment_id: &EnvironmentId) -> anyhow::Result<Domain> {
        let client = self.registry_service_client().await;

        let domain = Domain(format!(
            "{}.api.golem.cloud",
            Uuid::new_v4().to_string().to_lowercase()
        ));

        let domain_registration = client
            .create_domain_registration(&environment_id.0, &DomainRegistrationCreation { domain })
            .await?;

        Ok(domain_registration.domain)
    }

    async fn get_environment(&self, environment_id: &EnvironmentId) -> anyhow::Result<Environment> {
        let client = self.registry_service_client().await;
        let environment = client.get_environment(&environment_id.0).await?;
        Ok(environment)
    }

    async fn deploy_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> anyhow::Result<CurrentDeployment> {
        self.deploy_environment_with(environment_id, |_| {}).await
    }

    async fn deploy_environment_with(
        &self,
        environment_id: EnvironmentId,
        modify_deployment: impl for<'a> FnOnce(&'a mut DeploymentCreation) + Send,
    ) -> anyhow::Result<CurrentDeployment>;

    fn get_last_deployment_revision(
        &self,
        environment_id: &EnvironmentId,
    ) -> anyhow::Result<DeploymentRevision>;
}

pub struct StoreComponentBuilder<'a, Dsl: TestDsl + ?Sized> {
    dsl: &'a Dsl,
    environment_id: EnvironmentId,
    name: String,
    wasm_name: String,
    unique: bool,
    agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfigCreation>,
    tool_agent_bindings: BTreeMap<ToolName, BTreeMap<AgentTypeName, ToolBindingInput>>,
    files_for_archive: Vec<IFSEntry>,
}

impl<'a, Dsl: TestDsl + ?Sized> StoreComponentBuilder<'a, Dsl> {
    pub fn new(dsl: &'a Dsl, environment_id: EnvironmentId, name: String) -> Self {
        Self {
            dsl,
            environment_id,
            wasm_name: name.clone(),
            name,
            unique: false,
            agent_type_provision_configs: BTreeMap::new(),
            tool_agent_bindings: BTreeMap::new(),
            files_for_archive: Vec::new(),
        }
    }

    /// Set the name of the component.
    pub fn name(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    /// Upload another WASM file (without its extension) with this fixture's configuration.
    pub fn wasm_name(mut self, wasm_name: &str) -> Self {
        self.wasm_name = wasm_name.to_string();
        self
    }

    /// Always create as a new component - otherwise, if the same component was already uploaded, it will be reused
    // TODO: CHECK IF WE CAN GET RID OF THIS FEATURE COMPLETELY IN THE FIRST CLASS AGENTS EPIC
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Reuse an existing component of the same WASM if it exists
    pub fn reused(mut self) -> Self {
        self.unique = false;
        self
    }

    /// Starts an agent type without default host permissions except Golem-provided runtime
    /// metadata.
    pub fn without_default_host_permissions(mut self, agent_type: &str) -> Self {
        let recipient = RecipientPattern::Account {
            account: self.dsl.account_email(),
        }
        .render();
        let runtime_metadata = [
            "GOLEM_AGENT_ID",
            "GOLEM_AGENT_KEY",
            "GOLEM_AGENT_TYPE",
            "GOLEM_COMPONENT_REVISION",
        ]
        .into_iter()
        .map(|name| {
            parse_polymorphic_permission(&format!("env(?agent) @ {recipient} : read : {name}"))
                .expect("valid Golem-provided runtime metadata permission")
        })
        .collect();
        self.agent_type_provision_configs.insert(
            AgentTypeName(agent_type.to_string()),
            AgentTypeProvisionConfigCreation {
                initial_permissions: AgentTypeInitialPermissions::from_patterns(
                    runtime_metadata,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ),
                env: BTreeMap::new(),
                config: Vec::new(),
                plugin_installations: Vec::new(),
                files: BTreeMap::new(),
            },
        );
        self
    }

    fn provision_config_entry_mut(
        &mut self,
        agent_type: &str,
    ) -> &mut AgentTypeProvisionConfigCreation {
        let account_email = self.dsl.account_email();
        self.agent_type_provision_configs
            .entry(AgentTypeName(agent_type.to_string()))
            .or_insert_with(|| {
                default_agent_type_provision_config_creation_for_account(account_email)
            })
    }

    /// Set the initial files for an agent type.
    /// Populates both the provision config files map and the archive source list.
    pub fn with_files(mut self, agent_type: &str, files: &[IFSEntry]) -> Self {
        use golem_common::model::component::{AgentFileOptions, AgentFilePath, ArchiveFilePath};
        // Populate provision config: archive_path -> options
        let entry = self.provision_config_entry_mut(agent_type);
        for f in files {
            entry.files.insert(
                ArchiveFilePath(f.target_path.clone()),
                AgentFileOptions {
                    target_path: AgentFilePath(f.target_path.clone()),
                    permissions: f.permissions,
                },
            );
        }
        // Also accumulate source files for archive building
        self.files_for_archive.extend_from_slice(files);
        self
    }

    /// Adds an initial file to the component for a specific agent type.
    /// Populates both the provision config files map and the archive source list.
    pub fn add_file(
        mut self,
        agent_type: &str,
        target: &str,
        source: &str,
        permissions: AgentFilePermissions,
    ) -> anyhow::Result<Self> {
        use golem_common::model::component::{AgentFileOptions, AgentFilePath, ArchiveFilePath};
        let target_path = CanonicalFilePath::from_abs_str(target).map_err(|e| anyhow!(e))?;
        let entry = self.provision_config_entry_mut(agent_type);
        entry.files.insert(
            ArchiveFilePath(target_path.clone()),
            AgentFileOptions {
                target_path: AgentFilePath(target_path.clone()),
                permissions,
            },
        );
        self.files_for_archive.push(IFSEntry {
            source_path: std::path::PathBuf::from(source),
            target_path,
            permissions,
        });
        Ok(self)
    }

    pub fn add_ro_file(self, agent_type: &str, target: &str, source: &str) -> anyhow::Result<Self> {
        self.add_file(agent_type, target, source, AgentFilePermissions::ReadOnly)
    }

    pub fn add_rw_file(self, agent_type: &str, target: &str, source: &str) -> anyhow::Result<Self> {
        self.add_file(agent_type, target, source, AgentFilePermissions::ReadWrite)
    }

    pub fn with_env(mut self, agent_type: &str, env: Vec<(String, String)>) -> Self {
        let entry = self.provision_config_entry_mut(agent_type);
        entry.env = env.into_iter().collect();
        self
    }

    pub fn with_agent_config(mut self, agent_type: &str, config: Vec<AgentConfigEntryDto>) -> Self {
        let entry = self.provision_config_entry_mut(agent_type);
        entry.config = config
            .into_iter()
            .map(|value| golem_common::model::component::ConfigBindingDto {
                path: value.path,
                value: value.value,
                origins: None,
            })
            .collect();
        self
    }

    pub fn add_agent_config(mut self, agent_type: &str, config_entry: AgentConfigEntryDto) -> Self {
        let entry = self.provision_config_entry_mut(agent_type);
        entry
            .config
            .push(golem_common::model::component::ConfigBindingDto {
                path: config_entry.path,
                value: config_entry.value,
                origins: None,
            });
        self
    }

    pub fn with_plugin(
        self,
        agent_type: &str,
        environment_plugin_id: &EnvironmentPluginGrantId,
        priority: i32,
    ) -> Self {
        self.with_parametrized_plugin(agent_type, environment_plugin_id, priority, BTreeMap::new())
    }

    pub fn with_parametrized_plugin(
        mut self,
        agent_type: &str,
        environment_plugin_id: &EnvironmentPluginGrantId,
        priority: i32,
        parameters: BTreeMap<String, String>,
    ) -> Self {
        let entry = self.provision_config_entry_mut(agent_type);
        entry.plugin_installations.push(PluginInstallation {
            installation_name: format!("processor-{priority}"),
            source: PluginInstallationSource::Grant(PluginGrantSource {
                environment_plugin_grant_id: *environment_plugin_id,
            }),
            priority: PluginPriority(priority),
            parameters,
        });
        self
    }

    /// Installs the processor component of the environment under the installation name, at
    /// the priority, for the agent type.
    pub fn with_processor_component(
        mut self,
        agent_type: &str,
        installation_name: &str,
        component_name: &ComponentName,
        priority: i32,
        parameters: BTreeMap<String, String>,
    ) -> Self {
        let entry = self.provision_config_entry_mut(agent_type);
        entry.plugin_installations.push(PluginInstallation {
            installation_name: installation_name.to_string(),
            source: PluginInstallationSource::Component(PluginComponentSource {
                component_name: component_name.clone(),
            }),
            priority: PluginPriority(priority),
            parameters,
        });
        self
    }

    pub fn update_agent_provision_config(
        mut self,
        agent_type: &str,
        f: impl FnOnce(&mut AgentTypeProvisionConfigCreation),
    ) -> Self {
        f(self.provision_config_entry_mut(agent_type));
        self
    }

    /// Adds permission patterns to the lower bound of the agent type's initial card.
    pub fn grant(
        self,
        agent_type: &str,
        patterns: impl IntoIterator<Item = PolymorphicPermissionPattern>,
    ) -> Self {
        self.update_agent_provision_config(agent_type, |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .extend(patterns);
        })
    }

    pub fn try_update_agent_provision_config<E>(
        mut self,
        agent_type: &str,
        f: impl FnOnce(&mut AgentTypeProvisionConfigCreation) -> Result<(), E>,
    ) -> Result<Self, E> {
        f(self.provision_config_entry_mut(agent_type))?;
        Ok(self)
    }

    /// Makes a discovered tool declaration available to one agent type with its shared default
    /// binding parameters.
    pub fn with_tool_agent_binding(
        mut self,
        tool_name: &str,
        agent_type: &str,
    ) -> anyhow::Result<Self> {
        let tool_name = ToolName::try_from(tool_name).map_err(anyhow::Error::msg)?;
        self.tool_agent_bindings
            .entry(tool_name)
            .or_default()
            .insert(
                AgentTypeName(agent_type.to_string()),
                ToolBindingInput::default(),
            );
        Ok(self)
    }

    /// Stores the component and returns the final component name too which is useful when used
    /// together with unique
    pub async fn store(self) -> anyhow::Result<ComponentDto> {
        self.dsl
            .store_component_with(
                &self.wasm_name,
                self.environment_id,
                &self.name,
                self.unique,
                self.agent_type_provision_configs,
                self.tool_agent_bindings,
                self.files_for_archive,
            )
            .await
    }
}

/// The numbers of pending, successful and failed update records in an agent's metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateCounts {
    pub pending: usize,
    pub successful: usize,
    pub failed: usize,
}

impl UpdateCounts {
    pub const fn new(pending: usize, successful: usize, failed: usize) -> Self {
        Self {
            pending,
            successful,
            failed,
        }
    }

    pub fn of(metadata: &AgentMetadataDto) -> Self {
        let mut counts = Self::new(0, 0, 0);
        for update in &metadata.updates {
            match update {
                UpdateRecord::PendingUpdate(_) => counts.pending += 1,
                UpdateRecord::SuccessfulUpdate(_) => counts.successful += 1,
                UpdateRecord::FailedUpdate(_) => counts.failed += 1,
            }
        }
        counts
    }
}

/// The successful update records of the agent's metadata, in order.
pub fn successful_updates(
    metadata: &AgentMetadataDto,
) -> impl DoubleEndedIterator<Item = &SuccessfulUpdate> {
    metadata.updates.iter().filter_map(|update| match update {
        UpdateRecord::SuccessfulUpdate(update) => Some(update),
        _ => None,
    })
}

/// The failed update records of the agent's metadata, in order.
pub fn failed_updates(
    metadata: &AgentMetadataDto,
) -> impl DoubleEndedIterator<Item = &FailedUpdate> {
    metadata.updates.iter().filter_map(|update| match update {
        UpdateRecord::FailedUpdate(update) => Some(update),
        _ => None,
    })
}

pub fn stdout_events(events: impl Iterator<Item = LogEvent>) -> Vec<String> {
    events
        .flat_map(|event| match event {
            LogEvent {
                event: Some(log_event::Event::Stdout(StdOutLog { message, .. })),
            } => Some(message),
            _ => None,
        })
        .collect()
}

/// How long a test waits for a gate or signal it armed itself; such a wait ends almost at once.
pub const GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often [`TestDsl::wait_for_metadata`] reads the metadata again.
const METADATA_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How often [`TestDsl::wait_for_oplog`] reads the oplog again.
const OPLOG_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long a test waits for one executor call, a status change or a gate entry that the
/// executor reaches on its own.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a test waits for an agent or oplog state that needs a reconstruction or a full
/// invocation to reach.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Awaits `future` for at most `timeout`. On a timeout the error names `what` the test waited
/// for, as in `timed out after 10s waiting for the receive End gate`.
pub async fn within<F: Future>(
    timeout: Duration,
    what: impl Display,
    future: F,
) -> anyhow::Result<F::Output> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| anyhow!("timed out after {timeout:?} waiting for {what}"))
}

/// Runs `check` every `interval` until it returns `Ok(Ok(value))`, and returns that value. `check`
/// returns `Ok(Err(state))` while the condition does not hold, with a description of what is still
/// missing. An `Err` from `check` fails at once. After `timeout`, fails with
/// "timed out after {timeout:?} waiting for {what}; last: {state}".
pub async fn poll_until<T, F, Fut>(
    timeout: Duration,
    interval: Duration,
    what: impl Display,
    mut check: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Result<T, String>>>,
{
    let start = tokio::time::Instant::now();
    loop {
        match check().await? {
            Ok(value) => return Ok(value),
            Err(state) => {
                if start.elapsed() > timeout {
                    return Err(anyhow!(
                        "timed out after {timeout:?} waiting for {what}; last: {state}"
                    ));
                }
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// Runs `check` repeatedly, with [`tokio::task::yield_now`] between checks, until it returns
/// `Ok(Ok(value))`, and returns that value. The contract of `check` and the timeout error are
/// those of [`poll_until`]. It yields instead of sleeping because it watches transient states,
/// such as an owner replay that is settling, which a sleep between checks could miss.
pub async fn spin_until<T, F, Fut>(
    timeout: Duration,
    what: impl Display,
    mut check: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Result<T, String>>>,
{
    let start = tokio::time::Instant::now();
    loop {
        match check().await? {
            Ok(value) => return Ok(value),
            Err(state) => {
                if start.elapsed() > timeout {
                    return Err(anyhow!(
                        "timed out after {timeout:?} waiting for {what}; last: {state}"
                    ));
                }
            }
        }
        tokio::task::yield_now().await;
    }
}

/// How long [`assert_pending`] watches a future. A pending future proves only "not yet", so
/// the window is short.
pub const PENDING_WINDOW: Duration = Duration::from_millis(100);

/// Asserts that `future` does not finish within [`PENDING_WINDOW`]. Panics with `what` when it
/// does. The future stays usable afterwards.
pub async fn assert_pending<F: Future + Unpin>(future: &mut F, what: impl Display) {
    assert_pending_for(future, PENDING_WINDOW, what).await;
}

/// As [`assert_pending`], over `window`.
pub async fn assert_pending_for<F: Future + Unpin>(
    future: &mut F,
    window: Duration,
    what: impl Display,
) {
    assert!(
        tokio::time::timeout(window, future).await.is_err(),
        "{what}: finished within {window:?}"
    );
}

pub fn stdout_event_matching(event: &LogEvent, s: &str) -> bool {
    if let LogEvent {
        event: Some(log_event::Event::Stdout(StdOutLog { message, .. })),
    } = event
    {
        message == s
    } else {
        false
    }
}

pub fn stdout_event_starting_with(event: &LogEvent, s: &str) -> bool {
    if let LogEvent {
        event: Some(log_event::Event::Stdout(StdOutLog { message, .. })),
    } = event
    {
        message.starts_with(s)
    } else {
        false
    }
}

pub fn stderr_events(events: impl Iterator<Item = LogEvent>) -> Vec<String> {
    events
        .flat_map(|event| match event {
            LogEvent {
                event: Some(log_event::Event::Stderr(StdErrLog { message, .. })),
            } => Some(message),
            _ => None,
        })
        .collect()
}

pub fn log_event_to_string(event: &LogEvent) -> String {
    match &event.event {
        Some(log_event::Event::Stdout(stdout)) => stdout.message.clone(),
        Some(log_event::Event::Stderr(stderr)) => stderr.message.clone(),
        Some(log_event::Event::Log(log)) => log.message.clone(),
        Some(log_event::Event::InvocationFinished(_)) => "".to_string(),
        Some(log_event::Event::InvocationStarted(_)) => "".to_string(),
        Some(log_event::Event::ClientLagged { .. }) => "".to_string(),
        Some(log_event::Event::PluginError(err)) => err.message.clone(),
        Some(log_event::Event::SnapshotRecoverySucceeded(event)) => {
            format!("snapshot recovery loaded {}", event.snapshot_index)
        }
        Some(log_event::Event::SnapshotRecoveryFailed(event)) => {
            format!(
                "snapshot recovery failed {}: {}",
                event.snapshot_index, event.error
            )
        }
        None => std::panic!("Unexpected event type"),
    }
}

pub async fn drain_connection(rx: UnboundedReceiver<Option<LogEvent>>) -> Vec<Option<LogEvent>> {
    let mut rx = rx;
    let mut events = vec![];
    rx.recv_many(&mut events, 100).await;

    if !events.contains(&None) {
        loop {
            match rx.recv().await {
                Some(Some(event)) => events.push(Some(event)),
                Some(None) => break,
                None => break,
            }
        }
    }
    events
}

pub async fn events_to_lines(rx: &mut UnboundedReceiver<LogEvent>) -> Vec<String> {
    let mut events = vec![];
    rx.recv_many(&mut events, 100).await;
    let full_output = events
        .iter()
        .map(log_event_to_string)
        .collect::<Vec<_>>()
        .join("");

    full_output
        .lines()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
}

pub fn is_worker_execution_error(
    got: &WorkerGrpcError,
    expected: &worker_execution_error::Error,
) -> bool {
    matches!(got, WorkerGrpcError::InternalError(error) if error.error.as_ref() == Some(expected))
}

pub fn worker_error_message(error: &WorkerExecutorError) -> String {
    match error {
        WorkerExecutorError::NotAnAgent { agent_id } => format!("Not an agent: {agent_id}"),
        WorkerExecutorError::InvalidRequest { details } => details.clone(),
        WorkerExecutorError::PermissionDenied { details } => details.clone(),
        WorkerExecutorError::OplogFenced {
            agent_id,
            expected_epoch,
            actual_epoch,
        } => format!(
            "Oplog write for {agent_id:?} fenced: asserted epoch {expected_epoch}, stored {actual_epoch:?}"
        ),
        WorkerExecutorError::AgentAlreadyExists { agent_id } => {
            format!("Worker already exists: {:?}", agent_id)
        }
        WorkerExecutorError::CreateIdempotencyKeyConflict { agent_id } => {
            format!("Create idempotency key conflict: {agent_id}")
        }
        WorkerExecutorError::AgentCreationFailed { agent_id, details } => {
            format!("Worker creation failed: {:?}: {}", agent_id, details)
        }
        WorkerExecutorError::FailedToResumeAgent { agent_id, .. } => {
            format!("Failed to resume worker: {:?}", agent_id)
        }
        WorkerExecutorError::ComponentNotFound { component_id } => {
            format!("Component for id {} not found", component_id)
        }
        WorkerExecutorError::ComponentDownloadFailed {
            component_id,
            component_revision,
            reason,
        } => format!(
            "Failed to download component: {:?} revision {}: {}",
            component_id, component_revision, reason
        ),
        error @ (WorkerExecutorError::ComponentServiceUnavailable { .. }
        | WorkerExecutorError::ComponentServiceRefused { .. }
        | WorkerExecutorError::OplogFailed { .. }
        | WorkerExecutorError::StaleCursor { .. }) => error.to_string(),
        WorkerExecutorError::ComponentParseFailed {
            component_id,
            component_revision,
            reason,
        } => format!(
            "Failed to parse component: {:?} revision {}: {}",
            component_id, component_revision, reason
        ),
        WorkerExecutorError::GetCurrentVersionOfComponentFailed {
            component_id,
            reason,
        } => format!(
            "Failed to get current version of component: {:?}: {}",
            component_id, reason
        ),
        error @ (WorkerExecutorError::AgentNeverLive { .. }
        | WorkerExecutorError::NeverLiveEffectRefused { .. }) => error.to_string(),
        WorkerExecutorError::PromiseNotFound { promise_id } => {
            format!("Promise not found: {:?}", promise_id)
        }
        WorkerExecutorError::PromiseDropped { promise_id } => {
            format!("Promise dropped: {:?}", promise_id)
        }
        WorkerExecutorError::PromiseAlreadyCompleted { promise_id } => {
            format!("Promise already completed: {:?}", promise_id)
        }
        WorkerExecutorError::Interrupted { kind } => {
            if *kind == InterruptKind::Restart {
                "Simulated crash".to_string()
            } else {
                "Interrupted via the Golem API".to_string()
            }
        }
        WorkerExecutorError::ParamTypeMismatch { .. } => "Parameter type mismatch".to_string(),
        WorkerExecutorError::NoValueInMessage => "No value in message".to_string(),
        WorkerExecutorError::ValueMismatch { details } => {
            format!("Value mismatch: {}", details)
        }
        WorkerExecutorError::UnexpectedOplogEntry { divergence } => divergence.to_string(),
        WorkerExecutorError::Runtime { details } => {
            format!("Runtime error: {}", details)
        }
        WorkerExecutorError::RecoveryRequired { details, .. } => {
            format!("Runtime reconstruction required: {}", details)
        }
        WorkerExecutorError::InvalidShardId {
            shard_id,
            shard_ids,
        } => format!("Invalid shard id: {:?}; ids: {:?}", shard_id, shard_ids),
        WorkerExecutorError::PreviousInvocationFailed { .. } => {
            "Previous invocation failed".to_string()
        }
        WorkerExecutorError::Unknown { details } => {
            format!("Unknown error: {}", details)
        }
        WorkerExecutorError::PreviousInvocationExited => "Previous invocation exited".to_string(),
        WorkerExecutorError::InvalidAccount => "Invalid account id".to_string(),
        WorkerExecutorError::AgentNotFound { agent_id } => {
            format!("Worker not found: {:?}", agent_id)
        }
        WorkerExecutorError::AgentKeyCollision {
            agent_id,
            requested_key,
        } => format!("Agent {agent_id} has another key than the requested {requested_key}"),
        WorkerExecutorError::ShardingNotReady => "Sharing not ready".to_string(),
        error @ (WorkerExecutorError::InvocationCancelled
        | WorkerExecutorError::PendingBoundFull { .. }
        | WorkerExecutorError::ReentrantCall { .. }
        | WorkerExecutorError::AwaitedRpcReservationLost { .. }) => error.to_string(),
        WorkerExecutorError::FileSystemError { reason, .. } => {
            format!("File system error: {}", reason)
        }
        WorkerExecutorError::InvocationFailed { .. } => "Invocation failed".to_string(),
        WorkerExecutorError::ReadOnlyViolation {
            method,
            host_function,
        } => {
            format!("Read-only agent method '{method}' attempted side effect via '{host_function}'")
        }
    }
}

pub fn worker_error_underlying_error(
    error: &WorkerExecutorError,
) -> Option<golem_common::model::oplog::AgentError> {
    match error {
        WorkerExecutorError::InvocationFailed { error, .. } => Some(error.clone()),
        WorkerExecutorError::PreviousInvocationFailed { error, .. } => Some(error.clone()),
        _ => None,
    }
}

pub fn worker_error_logs(error: &WorkerExecutorError) -> Option<String> {
    match error {
        WorkerExecutorError::InvocationFailed { stderr, .. } => Some(stderr.clone()),
        WorkerExecutorError::PreviousInvocationFailed { stderr, .. } => Some(stderr.clone()),
        _ => None,
    }
}

/// Count `PublicOplogEntry` entries matching `predicate` that come *strictly
/// after* the supplied snapshot index.
///
/// Pair this with [`TestDsl::oplog_max_index`] to assert that the oplog grew
/// by exactly N entries of a given kind between two points in the test:
///
/// ```ignore
/// use golem_common::model::oplog::PublicOplogEntry;
///
/// let snapshot = executor.oplog_max_index(&agent_id).await?;
/// /* ... action under test ... */
/// let entries = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
/// let started = count_oplog_entries_since(&entries, snapshot, |e| {
///     matches!(e, PublicOplogEntry::AgentInvocationStarted(_))
/// });
/// assert_eq!(started, 1);
/// ```
pub fn count_oplog_entries_since(
    entries: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    since_exclusive: OplogIndex,
    predicate: impl Fn(&golem_common::model::oplog::PublicOplogEntry) -> bool,
) -> usize {
    entries
        .iter()
        .filter(|e| e.oplog_index > since_exclusive)
        .filter(|e| predicate(&e.entry))
        .count()
}

/// Convenience helper for the common "Started/Finished pair" assertion
///
/// Returns `(started, finished)` agent-invocation entry counts strictly after
/// `since_exclusive`.
pub fn count_agent_invocation_pair_since(
    entries: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    since_exclusive: OplogIndex,
) -> (usize, usize) {
    let started = count_oplog_entries_since(entries, since_exclusive, |e| {
        matches!(
            e,
            golem_common::model::oplog::PublicOplogEntry::AgentInvocationStarted(_)
        )
    });
    let finished = count_oplog_entries_since(entries, since_exclusive, |e| {
        matches!(
            e,
            golem_common::model::oplog::PublicOplogEntry::AgentInvocationFinished(_)
        )
    });
    (started, finished)
}

pub async fn build_ifs_archive(
    component_directory: &Path,
    ifs_files: &[IFSEntry],
) -> anyhow::Result<(TempDir, PathBuf)> {
    static ARCHIVE_NAME: &str = "ifs.zip";

    let temp_dir = tempfile::Builder::new()
        .prefix("golem-test-framework-ifs-zip")
        .tempdir()?;
    let temp_file = File::create(temp_dir.path().join(ARCHIVE_NAME)).await?;
    let mut zip_writer = ZipFileWriter::with_tokio(temp_file);

    for ifs_file in ifs_files {
        zip_writer
            .write_entry_whole(
                ZipEntryBuilder::new(
                    ifs_file.target_path.to_string().into(),
                    Compression::Deflate,
                ),
                &(tokio::fs::read(&component_directory.join(&ifs_file.source_path))
                    .await
                    .with_context(|| {
                        format!("source file path: {}", ifs_file.source_path.display())
                    })?),
            )
            .await?;
    }

    zip_writer.close().await?;
    let file_path = temp_dir.path().join(ARCHIVE_NAME);
    Ok((temp_dir, file_path))
}

#[async_trait]
pub trait WorkerLogEventStream: 'static + Send {
    async fn message(&mut self) -> anyhow::Result<Option<LogEvent>>;

    /// Reads events until one is the stdout line `line`, as [`stdout_event_matching`] decides,
    /// for at most `timeout`. The events before it are consumed. Fails when the stream ends
    /// first or the timeout elapses.
    async fn wait_for_stdout(&mut self, line: &str, timeout: Duration) -> anyhow::Result<()> {
        within(timeout, format!("the stdout line {line:?}"), async {
            while let Some(event) = self.message().await? {
                if stdout_event_matching(&event, line) {
                    return Ok(());
                }
            }
            Err(anyhow!(
                "the output stream ended before the stdout line {line:?}"
            ))
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use super::{default_test_agent_initial_permissions, poll_until, schema_value};
    use golem_common::model::card::PolymorphicPermissionPattern;
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::component::AgentTypeInitialPermissions;
    use golem_common::schema::SchemaValue;
    use std::time::Duration;

    fn is_card_grant(grant: &PolymorphicPermissionPattern) -> bool {
        matches!(grant, PolymorphicPermissionPattern::Card(_))
    }

    #[test]
    fn test_agent_default_card_has_no_card_grant() {
        let permissions = default_test_agent_initial_permissions(RecipientPattern::Any);

        assert!(
            !permissions.lower_bound.positive.iter().any(is_card_grant),
            "a test agent must name the card verbs it uses in its own initial card"
        );
    }

    #[test]
    fn test_agent_default_card_keeps_every_other_default_grant() {
        let permissions = default_test_agent_initial_permissions(RecipientPattern::Any);
        let default = AgentTypeInitialPermissions::default_for_recipient(RecipientPattern::Any);

        for grant in default
            .lower_bound
            .positive
            .iter()
            .filter(|grant| !is_card_grant(grant))
        {
            assert!(
                permissions.lower_bound.positive.contains(grant),
                "missing default grant {grant:?}"
            );
        }
    }

    #[test]
    fn schema_value_is_the_value_tree() {
        assert_eq!(
            schema_value(&vec![1u32, 2]),
            SchemaValue::List {
                elements: vec![SchemaValue::U32(1), SchemaValue::U32(2)]
            }
        );
    }

    #[test]
    async fn poll_until_returns_the_value_of_the_first_ready_check() {
        let mut calls = 0;
        let value = poll_until(
            Duration::from_secs(10),
            Duration::from_millis(1),
            "the third call",
            || {
                calls += 1;
                let calls = calls;
                async move {
                    if calls == 3 {
                        Ok(Ok(calls))
                    } else {
                        Ok(Err(format!("call {calls}")))
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(value, 3);
        assert_eq!(calls, 3, "no check runs after the ready one");
    }

    #[test]
    async fn poll_until_names_what_and_the_last_state_on_timeout() {
        let mut calls = 0;
        let error =
            poll_until(
                Duration::from_millis(20),
                Duration::from_millis(1),
                "a condition that never holds",
                || {
                    calls += 1;
                    let calls = calls;
                    async move {
                        Ok::<Result<(), String>, _>(Err(format!("still waiting at call {calls}")))
                    }
                },
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("waiting for a condition that never holds"),
            "{error}"
        );
        assert!(
            error.contains(&format!("last: still waiting at call {calls}")),
            "{error}"
        );
    }
}
