// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::AgentDeploymentDetails;
use super::agent_secret::AgentSecret;
use super::component::Component;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::CanonicalAgentSecretPath;
use golem_common::model::environment::EnvironmentIdentity;
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_common::model::tool::ToolDeploymentState;
use std::collections::HashMap;

impl From<&Component> for EnvironmentIdentity {
    fn from(component: &Component) -> Self {
        Self {
            environment_id: component.environment_id,
            account_id: component.account_id,
            account_email: component.account_email.clone(),
            application_id: component.application_id,
            application_name: component.application_name.clone(),
            environment_name: component.environment_name.clone(),
        }
    }
}

// The current, mutable state of the environment.
// The different fields in this struct are not guaranteed to come from the same snapshot.
#[derive(Debug)]
pub struct EnvironmentState {
    pub agent_deployment_details: HashMap<AgentTypeName, AgentDeploymentDetails>,
    pub agent_secrets: HashMap<CanonicalAgentSecretPath, AgentSecret>,
    pub retry_policies: Vec<NamedRetryPolicy>,
    pub tool_deployment: Option<ToolDeploymentState>,
}

impl TryFrom<EnvironmentState> for golem_api_grpc::proto::golem::registry::EnvironmentState {
    type Error = String;

    fn try_from(value: EnvironmentState) -> Result<Self, Self::Error> {
        Ok(Self {
            agent_deployment_details: value
                .agent_deployment_details
                .into_values()
                .map(Into::into)
                .collect(),
            agent_secrets: value
                .agent_secrets
                .into_values()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            retry_policies: value.retry_policies.into_iter().map(Into::into).collect(),
            tool_deployment: value.tool_deployment.map(Into::into),
        })
    }
}

impl TryFrom<golem_api_grpc::proto::golem::registry::EnvironmentState> for EnvironmentState {
    type Error = String;
    fn try_from(
        value: golem_api_grpc::proto::golem::registry::EnvironmentState,
    ) -> Result<Self, Self::Error> {
        let mut agent_secrets = HashMap::new();
        for entry in value.agent_secrets {
            let converted = AgentSecret::try_from(entry)?;
            agent_secrets.insert(converted.path.clone(), converted);
        }

        let retry_policies = value
            .retry_policies
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            agent_deployment_details: value
                .agent_deployment_details
                .into_iter()
                .map(AgentDeploymentDetails::from)
                .map(|v| (v.agent_type_name.clone(), v))
                .collect(),
            agent_secrets,
            retry_policies,
            tool_deployment: value.tool_deployment.map(TryInto::try_into).transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::deployment::DeploymentRevision;
    use std::collections::BTreeMap;
    use test_r::test;

    #[test]
    fn component_consumer_identity_contains_only_environment_ownership() {
        use golem_common::model::account::{AccountEmail, AccountId};
        use golem_common::model::application::{ApplicationId, ApplicationName};
        use golem_common::model::component::{ComponentId, ComponentName, ComponentRevision};
        use golem_common::model::environment::{EnvironmentId, EnvironmentName};

        let expected = EnvironmentIdentity {
            environment_id: EnvironmentId::new(),
            account_id: AccountId::new(),
            account_email: AccountEmail::new("owner@example.com"),
            application_id: ApplicationId::new(),
            application_name: ApplicationName("application".into()),
            environment_name: EnvironmentName("production".into()),
        };
        let mut component = Component {
            id: ComponentId::new(),
            revision: ComponentRevision::INITIAL,
            environment_id: expected.environment_id,
            component_name: ComponentName("host".into()),
            hash: Default::default(),
            application_id: expected.application_id,
            account_id: expected.account_id,
            account_email: expected.account_email.clone(),
            application_name: expected.application_name.clone(),
            environment_name: expected.environment_name.clone(),
            component_size: 0,
            metadata: Default::default(),
            created_at: jiff::Timestamp::now(),
            wasm_hash: Default::default(),
            package_metadata: None,
            object_store_key: String::new(),
        };
        assert_eq!(EnvironmentIdentity::from(&component), expected);
        component.id = ComponentId::new();
        component.component_name = ComponentName("another-host".into());
        assert_eq!(EnvironmentIdentity::from(&component), expected);
    }

    #[test]
    fn environment_state_proto_roundtrip_preserves_tool_snapshot() {
        let tool_deployment = ToolDeploymentState {
            deployment_revision: DeploymentRevision::try_from(3_u64).unwrap(),
            registered_tools: BTreeMap::new(),
            tool_bindings: BTreeMap::new(),
            mcp_imports: Vec::new(),
            registered_tool_middlewares: BTreeMap::new(),
            tool_declaration_middleware_chains: BTreeMap::new(),
            tool_middleware_configuration: Default::default(),
        };
        let state = EnvironmentState {
            agent_deployment_details: HashMap::new(),
            agent_secrets: HashMap::new(),
            retry_policies: Vec::new(),
            tool_deployment: Some(tool_deployment.clone()),
        };

        let proto: golem_api_grpc::proto::golem::registry::EnvironmentState =
            state.try_into().unwrap();
        let decoded = EnvironmentState::try_from(proto).unwrap();

        assert_eq!(decoded.tool_deployment, Some(tool_deployment));
    }
}
