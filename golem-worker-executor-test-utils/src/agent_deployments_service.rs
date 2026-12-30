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

use async_trait::async_trait;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::component::{ComponentDto, ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::{EnvironmentId, EnvironmentIdentity};
use golem_common::model::mcp_import::McpImportSource;
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_common::model::tool::{ToolBindingOwner, ToolDeploymentState, ToolName};
use golem_common::model::type_id::TypeId;
use golem_common::schema::schema_value::SecretOwner;
use golem_common::schema::tool::DiscoveredTool;
use golem_common::schema::{
    NamedFieldType, SchemaGraph, SchemaType, SchemaValue, SecretValuePayload, TypedSchemaValue,
};
use golem_service_base::clients::registry::RegistryServiceError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::AgentDeploymentDetails;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::mcp_import::McpImportObservation;
use golem_worker_executor::services::environment_state::{
    EnvironmentStateService, ToolActivationOutcome, ToolDiscoveryError, ToolDiscoverySnapshot,
    get_accessible_tool_from_snapshot, get_accessible_tools_from_snapshot,
    get_tool_activation_from_deployment,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

pub struct DisabledEnvironmentStateService;

#[async_trait]
impl EnvironmentStateService for DisabledEnvironmentStateService {
    async fn get_agent_deployment(
        &self,
        _environment: EnvironmentId,
        _agent_type: &AgentTypeName,
    ) -> Result<Option<AgentDeploymentDetails>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn get_agent_secrets(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<HashMap<CanonicalAgentSecretPath, AgentSecret>, WorkerExecutorError> {
        Ok(HashMap::new())
    }

    async fn get_agent_secret_revision(
        &self,
        _environment_id: EnvironmentId,
        _owner: AgentSecretOwner,
        _agent_secret_id: AgentSecretId,
        _path: CanonicalAgentSecretPath,
        _selector: AgentSecretRevisionSelector,
        _mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
        Ok(None)
    }

    async fn get_retry_policies(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<Vec<NamedRetryPolicy>, WorkerExecutorError> {
        Ok(vec![])
    }
}

/// Test-only `EnvironmentStateService` that returns a fixed list of
/// named retry policies regardless of environment.  Used by integration
/// tests that exercise manifest-defined retry policies (e.g. status-code
/// retries via `retryPolicyDefaults`).
pub struct ConfiguredRetryPoliciesEnvironmentStateService {
    pub policies: Vec<NamedRetryPolicy>,
}

#[async_trait]
impl EnvironmentStateService for ConfiguredRetryPoliciesEnvironmentStateService {
    async fn get_agent_deployment(
        &self,
        _environment: EnvironmentId,
        _agent_type: &AgentTypeName,
    ) -> Result<Option<AgentDeploymentDetails>, WorkerExecutorError> {
        unimplemented!()
    }

    async fn get_agent_secrets(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<HashMap<CanonicalAgentSecretPath, AgentSecret>, WorkerExecutorError> {
        Ok(HashMap::new())
    }

    async fn get_agent_secret_revision(
        &self,
        _environment_id: EnvironmentId,
        _owner: AgentSecretOwner,
        _agent_secret_id: AgentSecretId,
        _path: CanonicalAgentSecretPath,
        _selector: AgentSecretRevisionSelector,
        _mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
        Ok(None)
    }

    async fn get_retry_policies(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<Vec<NamedRetryPolicy>, WorkerExecutorError> {
        Ok(self.policies.clone())
    }
}

struct TestToolDeployment {
    state: ToolDeploymentState,
    discovery: Arc<ToolDiscoverySnapshot>,
}

#[derive(Default)]
pub struct TestEnvironmentStateService {
    retry_policies: RwLock<Vec<NamedRetryPolicy>>,
    environment_identities: RwLock<HashMap<EnvironmentId, EnvironmentIdentity>>,
    current_tool_deployments: RwLock<HashMap<EnvironmentId, Arc<ToolDeploymentState>>>,
    environment_owners: RwLock<HashMap<EnvironmentId, EnvironmentOwnerPattern>>,
    environment_owner_calls: AtomicUsize,
    environment_owner_failures: AtomicUsize,
    agent_deployments: RwLock<HashMap<(EnvironmentId, AgentTypeName), AgentDeploymentDetails>>,
    agent_deployment_calls: AtomicUsize,
    agent_deployment_gate: RwLock<Option<Arc<tokio::sync::Notify>>>,
    agent_secrets: RwLock<HashMap<EnvironmentId, HashMap<CanonicalAgentSecretPath, AgentSecret>>>,
    agent_secret_cache_calls: AtomicUsize,
    agent_secret_history:
        RwLock<HashMap<(EnvironmentId, AgentSecretId, AgentSecretRevision), AgentSecret>>,
    deleted_agent_secrets: RwLock<HashSet<(EnvironmentId, AgentSecretId)>>,
    tool_deployments:
        RwLock<HashMap<(EnvironmentId, ComponentId, ComponentRevision), TestToolDeployment>>,
    agent_secret_revision_calls: AtomicUsize,
    accessible_tools_calls: AtomicUsize,
    accessible_tool_calls: AtomicUsize,
    agent_secret_revision_lookups: RwLock<Vec<(AgentSecretRevisionSelector, AgentSecretReadMode)>>,
    tool_activation_lookups: RwLock<Vec<(EnvironmentId, ComponentId, ComponentRevision)>>,
    tool_deployment_calls: AtomicUsize,
    tool_deployment_lookups: RwLock<Vec<(EnvironmentId, ComponentId, ComponentRevision)>>,
    tool_deployment_revisions:
        RwLock<HashMap<(EnvironmentId, DeploymentRevision), Arc<ToolDeploymentState>>>,
    tool_deployment_revision_lookups: RwLock<Vec<(EnvironmentId, DeploymentRevision)>>,
    tool_type_ids: RwLock<HashMap<(EnvironmentId, ToolName), TypeId>>,
    mcp_observations: RwLock<
        Vec<(
            McpImportSource,
            Result<McpImportObservation, RegistryServiceError>,
        )>,
    >,
    mcp_observation_requests: RwLock<Vec<(McpImportSource, AuthCtx)>>,
    mcp_observation_refreshes: RwLock<Vec<bool>>,
    mcp_refresh_gate: RwLock<Option<Arc<tokio::sync::Notify>>>,
    mcp_credentials: RwLock<
        Vec<(
            McpImportSource,
            golem_service_base::clients::registry::McpRuntimeCredential,
        )>,
    >,
    mcp_credential_requests: RwLock<Vec<(McpImportSource, AuthCtx)>>,
    mcp_unauthorized_reports: RwLock<Vec<(McpImportSource, Option<uuid::Uuid>)>>,
}

impl TestEnvironmentStateService {
    pub fn for_context(context: &crate::TestContext) -> Self {
        let service = Self::default();
        service.set_environment_identity(EnvironmentIdentity {
            environment_id: context.default_environment_id,
            account_id: context.account_id,
            account_email: "test@golem".into(),
            application_id: context.application_id,
            application_name: "test-app".try_into().unwrap(),
            environment_name: "test-env".try_into().unwrap(),
        });
        service
    }

    pub fn set_environment_identity(&self, identity: EnvironmentIdentity) {
        self.set_environment_owner(identity.environment_id, identity.owner_pattern());
        self.environment_identities
            .write()
            .unwrap()
            .insert(identity.environment_id, identity);
    }

    pub fn set_retry_policies(&self, policies: Vec<NamedRetryPolicy>) {
        *self.retry_policies.write().unwrap() = policies;
    }

    pub fn set_agent_deployment(
        &self,
        environment: EnvironmentId,
        details: AgentDeploymentDetails,
    ) {
        self.agent_deployments
            .write()
            .unwrap()
            .insert((environment, details.agent_type_name.clone()), details);
    }

    pub fn agent_deployment_calls(&self) -> usize {
        self.agent_deployment_calls.load(Ordering::SeqCst)
    }

    pub fn pause_next_agent_deployment(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.agent_deployment_gate.write().unwrap() = Some(gate.clone());
        gate
    }

    pub fn set_environment_owner(&self, id: EnvironmentId, owner: EnvironmentOwnerPattern) {
        self.environment_owners.write().unwrap().insert(id, owner);
    }

    pub fn remove_environment_owner(&self, id: EnvironmentId) {
        self.environment_owners.write().unwrap().remove(&id);
    }

    pub fn fail_next_environment_owner_lookups(&self, count: usize) {
        self.environment_owner_failures
            .store(count, Ordering::SeqCst);
    }

    pub fn environment_owner_calls(&self) -> usize {
        self.environment_owner_calls.load(Ordering::SeqCst)
    }

    pub fn set_agent_secret(&self, secret: AgentSecret) {
        self.agent_secret_history.write().unwrap().insert(
            (secret.environment_id, secret.id, secret.revision),
            secret.clone(),
        );
        self.environment_owners
            .write()
            .unwrap()
            .entry(secret.environment_id)
            .or_insert_with(|| EnvironmentOwnerPattern::Environment {
                account: "test@golem".into(),
                application: "test-app".try_into().unwrap(),
                environment: "test-env".try_into().unwrap(),
            });
        self.agent_secrets
            .write()
            .unwrap()
            .entry(secret.environment_id)
            .or_default()
            .insert(secret.path.clone(), secret);
    }

    /// Removes the secret and its history entirely.
    pub fn remove_agent_secret(
        &self,
        environment_id: EnvironmentId,
        path: &CanonicalAgentSecretPath,
    ) {
        let removed = self
            .agent_secrets
            .write()
            .unwrap()
            .get_mut(&environment_id)
            .and_then(|secrets| secrets.remove(path));
        if let Some(secret) = removed {
            self.agent_secret_history
                .write()
                .unwrap()
                .retain(|(environment, id, _), _| {
                    *environment != environment_id || *id != secret.id
                });
        }
    }

    pub fn agent_secret_revision_calls(&self) -> usize {
        self.agent_secret_revision_calls.load(Ordering::SeqCst)
    }

    pub fn agent_secret_cache_calls(&self) -> usize {
        self.agent_secret_cache_calls.load(Ordering::SeqCst)
    }

    /// Hides a deleted identity from live reads while retaining its historical revisions.
    pub fn tombstone_agent_secret(
        &self,
        environment_id: EnvironmentId,
        path: &CanonicalAgentSecretPath,
    ) {
        let removed = self
            .agent_secrets
            .write()
            .unwrap()
            .get_mut(&environment_id)
            .and_then(|secrets| secrets.remove(path));
        if let Some(secret) = removed {
            self.deleted_agent_secrets
                .write()
                .unwrap()
                .insert((environment_id, secret.id));
        }
    }

    pub fn agent_secret_revision_lookups(
        &self,
    ) -> Vec<(AgentSecretRevisionSelector, AgentSecretReadMode)> {
        self.agent_secret_revision_lookups.read().unwrap().clone()
    }

    pub fn set_tool_deployment(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        deployment: Option<ToolDeploymentState>,
    ) {
        let mut deployments = self.tool_deployments.write().unwrap();
        let key = (environment_id, component_id, component_revision);
        match deployment {
            Some(deployment) => {
                for (name, tool) in &deployment.registered_tools {
                    self.set_tool_type_id(environment_id, name.clone(), tool.type_id);
                }
                self.current_tool_deployments
                    .write()
                    .unwrap()
                    .insert(environment_id, Arc::new(deployment.clone()));
                // The latest state set for a revision is the registry's answer for it, so a
                // test that changes a deployment in place also changes what an admitted
                // standalone start resolves at that revision.
                self.tool_deployment_revisions.write().unwrap().insert(
                    (environment_id, deployment.deployment_revision),
                    Arc::new(deployment.clone()),
                );
                deployments.insert(
                    key,
                    TestToolDeployment {
                        discovery: Arc::new(deployment.clone().into()),
                        state: deployment,
                    },
                );
            }
            None => {
                deployments.remove(&key);
                self.current_tool_deployments
                    .write()
                    .unwrap()
                    .remove(&environment_id);
            }
        }
    }

    /// Publishes `deployment` as the tool deployment of `component`: its environment, ID and
    /// revision.
    pub fn deploy_tools(&self, component: &ComponentDto, deployment: ToolDeploymentState) {
        self.set_tool_deployment(
            component.environment_id,
            component.id,
            component.revision,
            Some(deployment),
        );
    }

    /// Removes the tool deployment of `component`.
    pub fn remove_tools(&self, component: &ComponentDto) {
        self.set_tool_deployment(
            component.environment_id,
            component.id,
            component.revision,
            None,
        );
    }

    pub fn accessible_tools_calls(&self) -> usize {
        self.accessible_tools_calls.load(Ordering::SeqCst)
    }

    pub fn accessible_tool_calls(&self) -> usize {
        self.accessible_tool_calls.load(Ordering::SeqCst)
    }

    pub fn tool_activation_calls(&self) -> usize {
        self.tool_activation_lookups.read().unwrap().len()
    }

    pub fn tool_activation_lookups(&self) -> Vec<(EnvironmentId, ComponentId, ComponentRevision)> {
        self.tool_activation_lookups.read().unwrap().clone()
    }

    pub fn tool_deployment_calls(&self) -> usize {
        self.tool_deployment_calls.load(Ordering::SeqCst)
    }

    pub fn tool_deployment_lookups(&self) -> Vec<(EnvironmentId, ComponentId, ComponentRevision)> {
        self.tool_deployment_lookups.read().unwrap().clone()
    }

    pub fn tool_deployment_revision_lookups(&self) -> Vec<(EnvironmentId, DeploymentRevision)> {
        self.tool_deployment_revision_lookups
            .read()
            .unwrap()
            .clone()
    }

    pub fn remove_tool_deployment_revision(
        &self,
        environment: EnvironmentId,
        revision: DeploymentRevision,
    ) {
        self.tool_deployment_revisions
            .write()
            .unwrap()
            .remove(&(environment, revision));
    }

    pub fn set_mcp_observation(
        &self,
        source: McpImportSource,
        observation: Result<McpImportObservation, RegistryServiceError>,
    ) {
        let mut observations = self.mcp_observations.write().unwrap();
        if let Some((_, current)) = observations
            .iter_mut()
            .find(|(current, _)| current == &source)
        {
            *current = observation;
        } else {
            observations.push((source, observation));
        }
    }

    pub fn set_tool_type_id(&self, environment: EnvironmentId, name: ToolName, type_id: TypeId) {
        self.tool_type_ids
            .write()
            .unwrap()
            .insert((environment, name), type_id);
    }

    pub fn clear_mcp_observations(&self) {
        self.mcp_observations.write().unwrap().clear();
    }

    pub fn mcp_observation_requests(&self) -> Vec<(McpImportSource, AuthCtx)> {
        self.mcp_observation_requests.read().unwrap().clone()
    }

    pub fn mcp_observation_refreshes(&self) -> Vec<bool> {
        self.mcp_observation_refreshes.read().unwrap().clone()
    }

    pub fn set_mcp_refresh_gate(&self, gate: Arc<tokio::sync::Notify>) {
        *self.mcp_refresh_gate.write().unwrap() = Some(gate);
    }

    pub fn set_mcp_credential(
        &self,
        source: McpImportSource,
        credential: golem_service_base::clients::registry::McpRuntimeCredential,
    ) {
        self.mcp_credentials
            .write()
            .unwrap()
            .push((source, credential));
    }

    pub fn clear_mcp_credentials(&self) {
        self.mcp_credentials.write().unwrap().clear();
    }

    pub fn mcp_credential_requests(&self) -> Vec<(McpImportSource, AuthCtx)> {
        self.mcp_credential_requests.read().unwrap().clone()
    }

    pub fn mcp_unauthorized_reports(&self) -> Vec<(McpImportSource, Option<uuid::Uuid>)> {
        self.mcp_unauthorized_reports.read().unwrap().clone()
    }
}

#[async_trait]
impl EnvironmentStateService for TestEnvironmentStateService {
    async fn get_environment_identity(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<EnvironmentIdentity>, WorkerExecutorError> {
        Ok(self
            .environment_identities
            .read()
            .unwrap()
            .get(&environment_id)
            .cloned())
    }

    async fn get_current_tool_deployment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<Arc<ToolDeploymentState>>, ToolDiscoveryError> {
        self.tool_deployment_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .current_tool_deployments
            .read()
            .unwrap()
            .get(&environment_id)
            .cloned())
    }

    async fn get_environment_owner(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<EnvironmentOwnerPattern>, WorkerExecutorError> {
        self.environment_owner_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .environment_owner_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(WorkerExecutorError::runtime(
                "environment owner lookup outage",
            ));
        }
        Ok(self
            .environment_owners
            .read()
            .unwrap()
            .get(&environment_id)
            .cloned())
    }

    async fn get_mcp_runtime_credential(
        &self,
        source: &McpImportSource,
        auth: &AuthCtx,
    ) -> Result<golem_service_base::clients::registry::McpRuntimeCredential, RegistryServiceError>
    {
        self.mcp_credential_requests
            .write()
            .unwrap()
            .push((source.clone(), auth.clone()));
        self.mcp_credentials
            .read()
            .unwrap()
            .iter()
            .rev()
            .find(|(current, _)| current == source)
            .map(|(_, credential)| credential.clone())
            .ok_or_else(|| {
                RegistryServiceError::BadRequest(vec!["test MCP grant unavailable".into()])
            })
    }

    async fn report_mcp_resource_unauthorized(
        &self,
        source: &McpImportSource,
        _auth: &AuthCtx,
        generation: Option<uuid::Uuid>,
    ) -> Result<(), RegistryServiceError> {
        self.mcp_unauthorized_reports
            .write()
            .unwrap()
            .push((source.clone(), generation));
        Ok(())
    }

    async fn get_agent_deployment(
        &self,
        environment_id: EnvironmentId,
        agent_type: &AgentTypeName,
    ) -> Result<Option<AgentDeploymentDetails>, WorkerExecutorError> {
        let gate = self.agent_deployment_gate.write().unwrap().take();
        self.agent_deployment_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = gate {
            gate.notified().await;
        }
        Ok(self
            .agent_deployments
            .read()
            .unwrap()
            .get(&(environment_id, agent_type.clone()))
            .cloned())
    }

    async fn get_agent_secrets(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<HashMap<CanonicalAgentSecretPath, AgentSecret>, WorkerExecutorError> {
        Ok(self
            .agent_secrets
            .read()
            .unwrap()
            .get(&environment_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn get_agent_secret(
        &self,
        environment_id: EnvironmentId,
        path: &CanonicalAgentSecretPath,
    ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
        self.agent_secret_cache_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .agent_secrets
            .read()
            .unwrap()
            .get(&environment_id)
            .and_then(|secrets| secrets.get(path))
            .cloned())
    }

    async fn get_agent_secret_revision(
        &self,
        environment_id: EnvironmentId,
        owner: AgentSecretOwner,
        agent_secret_id: AgentSecretId,
        path: CanonicalAgentSecretPath,
        selector: AgentSecretRevisionSelector,
        mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
        self.agent_secret_revision_calls
            .fetch_add(1, Ordering::SeqCst);
        self.agent_secret_revision_lookups
            .write()
            .unwrap()
            .push((selector, mode));
        if mode == AgentSecretReadMode::Live
            && self
                .deleted_agent_secrets
                .read()
                .unwrap()
                .contains(&(environment_id, agent_secret_id))
        {
            return Ok(None);
        }
        let secret = match selector {
            AgentSecretRevisionSelector::Current => self
                .agent_secrets
                .read()
                .unwrap()
                .get(&environment_id)
                .and_then(|secrets| secrets.get(&path))
                .cloned(),
            AgentSecretRevisionSelector::Fixed(revision) => self
                .agent_secret_history
                .read()
                .unwrap()
                .get(&(environment_id, agent_secret_id, revision))
                .cloned(),
        };
        Ok(secret.filter(|secret| {
            secret.id == agent_secret_id && secret.owner == owner && secret.path == path
        }))
    }

    async fn get_retry_policies(
        &self,
        _environment_id: EnvironmentId,
    ) -> Result<Vec<NamedRetryPolicy>, WorkerExecutorError> {
        Ok(self.retry_policies.read().unwrap().clone())
    }

    async fn get_live_tool_deployment_state(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Option<Arc<ToolDeploymentState>>, ToolDiscoveryError> {
        self.tool_deployment_calls.fetch_add(1, Ordering::SeqCst);
        self.tool_deployment_lookups.write().unwrap().push((
            environment_id,
            component_id,
            component_revision,
        ));
        Ok(self
            .tool_deployments
            .read()
            .unwrap()
            .get(&(environment_id, component_id, component_revision))
            .map(|deployment| Arc::new(deployment.state.clone())))
    }

    async fn get_tool_deployment_state_at_revision(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
    ) -> Result<Arc<ToolDeploymentState>, ToolDiscoveryError> {
        self.tool_deployment_revision_lookups
            .write()
            .unwrap()
            .push((environment_id, deployment_revision));
        self.tool_deployment_revisions
            .read()
            .unwrap()
            .get(&(environment_id, deployment_revision))
            .cloned()
            .ok_or(ToolDiscoveryError::MissingDeploymentRevision {
                environment_id,
                deployment_revision,
            })
    }

    async fn resolve_mcp_import(
        &self,
        source: &McpImportSource,
        auth: &AuthCtx,
        refresh: bool,
    ) -> Result<McpImportObservation, RegistryServiceError> {
        self.mcp_observation_requests
            .write()
            .unwrap()
            .push((source.clone(), auth.clone()));
        self.mcp_observation_refreshes
            .write()
            .unwrap()
            .push(refresh);
        let gate = self.mcp_refresh_gate.read().unwrap().clone();
        if refresh && let Some(gate) = gate {
            gate.notified().await;
        }
        self.mcp_observations
            .read()
            .unwrap()
            .iter()
            .find(|(current, _)| current == source)
            .map(|(_, result)| result.clone())
            .unwrap_or_else(|| {
                Err(RegistryServiceError::internal_client_error(format!(
                    "no test MCP observation configured for {source:?}"
                )))
            })
    }

    async fn resolve_tool_type_id(
        &self,
        environment: EnvironmentId,
        name: &ToolName,
    ) -> Result<Option<TypeId>, ToolDiscoveryError> {
        Ok(self
            .tool_type_ids
            .read()
            .unwrap()
            .get(&(environment, name.clone()))
            .copied())
    }

    async fn get_tool_activation(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        owner: &ToolBindingOwner,
        tool_name: &ToolName,
    ) -> Result<ToolActivationOutcome, ToolDiscoveryError> {
        self.tool_activation_lookups.write().unwrap().push((
            environment_id,
            component_id,
            component_revision,
        ));
        let deployments = self.tool_deployments.read().unwrap();
        let deployment = deployments
            .get(&(environment_id, component_id, component_revision))
            .map(|deployment| &deployment.state);
        get_tool_activation_from_deployment(deployment, owner, tool_name)
    }

    async fn get_accessible_tools(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        owner: &ToolBindingOwner,
    ) -> Result<Vec<Arc<DiscoveredTool>>, ToolDiscoveryError> {
        self.accessible_tools_calls.fetch_add(1, Ordering::SeqCst);
        let snapshot = self
            .tool_deployments
            .read()
            .unwrap()
            .get(&(environment_id, component_id, component_revision))
            .map(|deployment| deployment.discovery.clone());
        get_accessible_tools_from_snapshot(snapshot.as_deref(), owner)
    }

    async fn get_accessible_tool(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        owner: &ToolBindingOwner,
        tool_name: &ToolName,
    ) -> Result<Option<Arc<DiscoveredTool>>, ToolDiscoveryError> {
        self.accessible_tool_calls.fetch_add(1, Ordering::SeqCst);
        let snapshot = self
            .tool_deployments
            .read()
            .unwrap()
            .get(&(environment_id, component_id, component_revision))
            .map(|deployment| deployment.discovery.clone());
        get_accessible_tool_from_snapshot(snapshot.as_deref(), owner, tool_name)
    }
}

/// The argument `{ secret }` of a test agent method that takes a handle of the environment
/// secret `secret`, such as `SecretHandleAgent::set_secret`.
pub fn environment_secret_argument(secret: &AgentSecret) -> TypedSchemaValue {
    TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
            name: "secret".into(),
            body: SchemaType::secret(Default::default()),
            metadata: Default::default(),
        }])),
        SchemaValue::Record {
            fields: vec![SchemaValue::Secret(SecretValuePayload {
                secret_id: secret.id.0,
                environment_id: secret.environment_id.0.into(),
                owner: SecretOwner::Environment,
                config_key: Some(secret.path.0.clone()),
                resolved_at: jiff::Timestamp::UNIX_EPOCH,
                category: None,
            })],
        },
    )
}
