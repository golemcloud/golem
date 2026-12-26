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

//! The `environment-probe` tool that a publisher releases and a consumer deploys in its own
//! environments, shared by the owner-environment resolution tests.

use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
use golem_client::model::AgentSecretCreation;
use golem_common::data_value;
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::agent_secret::{AgentSecretPath, CanonicalAgentSecretPath};
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::Environment;
use golem_common::model::environment_tool_grant::{
    EnvironmentToolGrantCreation, EnvironmentToolGrantWithDetails,
};
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::quota::{
    EnforcementAction, ResourceCapacityLimit, ResourceDefinitionCreation, ResourceLimit,
    ResourceName,
};
use golem_common::model::tool::{
    ConfigKeyScope, RemoteToolDeployment, SecretKeyScope, ToolBindingInput, ToolName,
    ToolProvisionConfig,
};
use golem_common::model::tool_release::{
    ToolRelease, ToolReleaseByCoordinates, ToolReleaseReference,
};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_test_framework::config::dsl_impl::{TestUserContext, fixture_agent_secret_defaults};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{DeploymentBuilder, TestDsl, TestDslExtended};
use integration_tests::registry::config_entry;
use integration_tests::secrets::external;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

pub const TOOL: &str = "environment-probe";
pub const CALLER: &str = "EnvironmentProbeCaller";
pub const RESOURCE: &str = "owner-capacity";

/// What `observe_owner_environment` reports: the caller's `marker` config, the `secret` it can
/// reveal, and whether the named capacity reserved the requested amount.
#[derive(Debug, PartialEq, Eq, FromSchema)]
pub struct EnvironmentEvidence {
    pub marker: String,
    pub secret: String,
    pub reserved: bool,
}

/// The fields of an `EnvironmentEvidence` record.
const EVIDENCE_FIELDS: usize = 3;

impl EnvironmentEvidence {
    pub fn new(marker: &str, secret: &str, reserved: bool) -> Self {
        Self {
            marker: marker.to_string(),
            secret: secret.to_string(),
            reserved,
        }
    }
}

/// The publisher of the probe tool, its environment, and the published release.
pub struct PublishedProbe {
    pub publisher: TestUserContext<EnvBasedTestDependencies>,
    pub environment: Environment,
    pub release: ToolRelease,
}

impl PublishedProbe {
    /// Stores the provider component as `component_name` in a new environment of a new
    /// publisher with auto-deploy off, and publishes [`TOOL`] from it in the deployment
    /// `deployment_version`.
    pub async fn publish(
        deps: &EnvBasedTestDependencies,
        component_name: &str,
        deployment_version: &str,
    ) -> anyhow::Result<Self> {
        let publisher = deps.user().await?.with_auto_deploy(false);
        let client = publisher.registry_service_client().await;
        let (_, environment) = publisher.app_and_env().await?;
        publisher
            .component(
                &environment.id,
                "golem_it_tool_streaming_rust_provider_release",
            )
            .name(component_name)
            .store()
            .await?;
        let tool_name = ToolName::try_from(TOOL).map_err(anyhow::Error::msg)?;
        let plan = client
            .get_environment_deployment_plan(&environment.id.0)
            .await?;
        client
            .deploy_environment(
                &environment.id.0,
                &DeploymentBuilder::from_plan(&plan, deployment_version)
                    .publish_tool(&tool_name)
                    .build()?,
            )
            .await?;
        let release = client
            .list_account_tool_releases(&publisher.account_id.0)
            .await?
            .values
            .into_iter()
            .find(|release| release.name == tool_name)
            .expect("environment probe release is published");
        Ok(Self {
            publisher,
            environment,
            release,
        })
    }

    /// Grants the published release to `environment`, through the consumer's `client`.
    pub async fn grant(
        &self,
        client: &RegistryServiceClientLive,
        environment: &Environment,
    ) -> anyhow::Result<EnvironmentToolGrantWithDetails> {
        Ok(client
            .create_environment_tool_grant(
                &environment.id.0,
                &EnvironmentToolGrantCreation {
                    release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                        account: self.publisher.account_email.clone(),
                        name: self.release.name.clone(),
                        version: self.release.version.clone(),
                    }),
                    automatic: false,
                },
            )
            .await?)
    }
}

fn caller_binding() -> ToolBindingInput {
    let secret = SecretKeyScope::Keys(BTreeSet::from([CanonicalAgentSecretPath(vec![
        "secret".to_string(),
    ])]));
    ToolBindingInput {
        config_keys_readable: ConfigKeyScope::All,
        secret_keys_readable: secret.clone(),
        secret_keys_revealable: secret,
        ..ToolBindingInput::default()
    }
}

fn remote_tool(grant: &EnvironmentToolGrantWithDetails) -> RemoteToolDeployment {
    RemoteToolDeployment {
        name: ToolName::try_from(TOOL).unwrap(),
        release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
            account: grant.release_owner.email.clone(),
            name: grant.release.name.clone(),
            version: grant.release.version.clone(),
        }),
        configuration: golem_common::model::tool::ToolDeclarationConfig {
            tools: Default::default(),
            provision: ToolProvisionConfig {
                config: NormalizedJsonValue::new(json!({"marker": "publisher"})),
                env: BTreeMap::from([("OWNER_MARKER".to_string(), "publisher".to_string())]),
                plugins: Vec::new(),
                files: Vec::new(),
            },
            binding: caller_binding(),
            initial_permissions: Default::default(),
        },
        components: Default::default(),
        agents: [AgentTypeName(CALLER.to_string())].into(),
    }
}

/// What a consumer environment of the probe tool contains.
pub struct ConsumerSpec<'a> {
    /// The name of the caller component.
    pub component_name: String,
    /// The caller's `marker` config in the component.
    pub default_marker: String,
    /// The version of the deployment of the environment.
    pub deployment_version: String,
    /// The value of the `secret` agent secret.
    pub secret: &'a str,
    /// The capacity of the [`RESOURCE`] resource, in operations.
    pub capacity: u64,
}

/// Stores the caller component in `environment`, creates the `secret` agent secret and the
/// [`RESOURCE`] capacity as `spec` describes, and deploys the granted probe tool for the caller
/// agent type.
pub async fn prepare_consumer(
    user: &TestUserContext<EnvBasedTestDependencies>,
    environment: &Environment,
    grant: &EnvironmentToolGrantWithDetails,
    spec: ConsumerSpec<'_>,
) -> anyhow::Result<ComponentDto> {
    let client = user.registry_service_client().await;
    let component = user
        .component(
            &environment.id,
            "golem_it_tool_streaming_rust_caller_release",
        )
        .name(&spec.component_name)
        .with_agent_config(
            CALLER,
            vec![config_entry(&["marker"], json!(spec.default_marker))],
        )
        .store()
        .await?;
    client
        .create_agent_secret(
            &environment.id.0,
            &AgentSecretCreation {
                destinations: Vec::new(),
                path: AgentSecretPath(vec!["secret".to_string()]),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(external(SchemaValue::String(spec.secret.to_string()))),
                oauth: None,
            },
        )
        .await?;
    client
        .create_resource(
            &environment.id.0,
            &ResourceDefinitionCreation {
                name: ResourceName(RESOURCE.to_string()),
                limit: ResourceLimit::Capacity(ResourceCapacityLimit {
                    value: spec.capacity,
                }),
                enforcement_action: EnforcementAction::Reject,
                unit: "operation".to_string(),
                units: "operations".to_string(),
            },
        )
        .await?;
    let plan = client
        .get_environment_deployment_plan(&environment.id.0)
        .await?;
    let mut deployment = DeploymentBuilder::from_plan(&plan, &spec.deployment_version)
        .remote_tool(grant, remote_tool(grant))
        .build()?;
    deployment.agent_secret_defaults =
        fixture_agent_secret_defaults("golem_it_tool_streaming_rust_caller_release");
    client
        .deploy_environment(&environment.id.0, &deployment)
        .await?;
    Ok(component)
}

/// Calls the probe tool through the caller `agent` with the quota arguments `expected_use`,
/// `amount` and `commit_amount`, and returns what the tool observed of the caller's environment.
pub async fn invoke_probe(
    user: &TestUserContext<EnvBasedTestDependencies>,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    expected_use: u64,
    amount: u64,
    commit_amount: u64,
) -> anyhow::Result<EnvironmentEvidence> {
    let result = user
        .invoke_and_await_agent(
            component,
            agent,
            "observe_owner_environment",
            data_value!(expected_use, amount, commit_amount),
        )
        .await?;
    // The record's full field list is part of the evidence.
    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected an evidence record: {result:?}");
    };
    assert_eq!(
        fields.len(),
        EVIDENCE_FIELDS,
        "the evidence record has exactly the expected fields: {fields:?}"
    );
    result.into_typed()
}
