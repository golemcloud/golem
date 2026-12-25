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

use golem_client::api::{
    RegistryServiceClient, RegistryServiceClientLive, RegistryServiceCreateHttpApiDeploymentError,
    RegistryServiceCreateMcpDeploymentError, RegistryServiceUpdateComponentError,
};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::api::error_code;
use golem_common::model::component::ComponentUpdate;
use golem_common::model::domain_registration::{Domain, DomainRegistrationCreation};
use golem_common::model::environment::Environment;
use golem_common::model::http_api_deployment::{
    HttpApiDeployment, HttpApiDeploymentAgentOptions, HttpApiDeploymentCreation,
    HttpApiDeploymentRevision, HttpApiDeploymentUpdate,
};
use golem_common::model::mcp_deployment::{McpDeploymentAgentOptions, McpDeploymentCreation};
use golem_common::schema::{AgentTypeSchema, InputSchema, NamedField, SchemaType};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, component_update};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{ManualDeployEnv, RegistryEnv, http_api_deployment_creation};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

/// A [`RegistryEnv`] with a domain registered in its environment.
struct DomainEnv {
    test: RegistryEnv,
    domain: Domain,
}

impl DomainEnv {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let test = RegistryEnv::new(deps).await?;
        let domain = test.user.register_domain(&test.env.id).await?;
        Ok(Self { test, domain })
    }

    /// An HTTP API deployment of the agent type `test-api` on the registered domain.
    fn creation(&self) -> HttpApiDeploymentCreation {
        http_api_deployment_creation(self.domain.clone(), &["test-api"])
    }
}

/// An update of an HTTP API deployment at `current_revision` that changes nothing; a base for
/// struct-update syntax.
fn deployment_update(current_revision: HttpApiDeploymentRevision) -> HttpApiDeploymentUpdate {
    HttpApiDeploymentUpdate {
        tools: None,
        scheme: None,
        current_revision,
        agents: None,
        webhook_prefix: None,
        openapi_endpoint_prefix: None,
    }
}

/// The agents `test-api` and `test-api-2`, with the default options.
fn two_agents() -> BTreeMap<AgentTypeName, HttpApiDeploymentAgentOptions> {
    BTreeMap::from_iter([
        (
            AgentTypeName("test-api".to_string()),
            HttpApiDeploymentAgentOptions::default(),
        ),
        (
            AgentTypeName("test-api-2".to_string()),
            HttpApiDeploymentAgentOptions::default(),
        ),
    ])
}

/// An MCP deployment of the agent type `test-mcp` on `domain`.
fn mcp_deployment_creation(domain: Domain) -> McpDeploymentCreation {
    McpDeploymentCreation {
        domain,
        agents: BTreeMap::from_iter([(
            AgentTypeName("test-mcp".to_string()),
            McpDeploymentAgentOptions::default(),
        )]),
        tools: BTreeMap::new(),
    }
}

/// Asserts that the read by ID, the read by domain and the environment listing all return
/// `expected`.
async fn assert_deployment_reads(
    client: &RegistryServiceClientLive,
    env: &Environment,
    expected: &HttpApiDeployment,
) -> anyhow::Result<()> {
    assert_eq!(
        &client.get_http_api_deployment(&expected.id.0).await?,
        expected
    );
    assert_eq!(
        &client
            .get_environment_http_api_deployment(&env.id.0, &expected.domain.0)
            .await?,
        expected
    );
    assert_eq!(
        client
            .list_environment_http_api_deployments(&env.id.0)
            .await?
            .values,
        vec![expected.clone()]
    );
    Ok(())
}

/// The agent types of the Rust SDK test component, with the `SelectedQueryAgent` changed by
/// `change`.
fn with_selected_query_agent_changed(
    agent_types: Vec<AgentTypeSchema>,
    change: impl FnOnce(&mut AgentTypeSchema),
) -> Vec<AgentTypeSchema> {
    let mut agents = agent_types;
    let agent = agents
        .iter_mut()
        .find(|agent| agent.type_name.0 == "SelectedQueryAgent")
        .unwrap();
    change(agent);
    agents
}

/// Updates the Rust SDK test component with its `SelectedQueryAgent` changed by `change`, and
/// asserts that the registry rejects it with a 400 whose diagnostic contains `message`.
async fn assert_selected_query_agent_change_rejected(
    deps: &EnvBasedTestDependencies,
    change: impl FnOnce(&mut AgentTypeSchema),
    message: &str,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let component = test
        .user
        .component(&test.env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .store()
        .await?;
    let agents = with_selected_query_agent_changed(
        component
            .metadata
            .agent_types
            .iter()
            .map(|registered| registered.declaration.clone())
            .collect(),
        change,
    );
    let error = test
        .client
        .update_component(
            &component.id.0,
            &ComponentUpdate {
                agent_types: Some(agents),
                ..component_update(component.revision)
            },
            None::<Vec<u8>>,
            None::<Vec<u8>>,
        )
        .await
        .unwrap_err();
    let golem_client::Error::Item(RegistryServiceUpdateComponentError::Error400(body)) = &error
    else {
        panic!("expected a 400 error item, got {error:?}")
    };
    let diagnostic = format!("{body:?}");
    assert!(diagnostic.contains(message), "{diagnostic}");
    Ok(())
}

#[test]
#[test_r::timeout("180s")]
async fn registry_rejects_a_raw_id_mount_with_a_phantom_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    assert_selected_query_agent_change_rejected(
        deps,
        |agent| agent.http_mount.as_mut().unwrap().phantom_agent = true,
        "ID binding cannot be combined with phantomAgent",
    )
    .await
}

#[test]
#[test_r::timeout("180s")]
async fn registry_rejects_an_implicit_query_collision(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    assert_selected_query_agent_change_rejected(
        deps,
        |agent| {
            let state = agent
                .methods
                .iter_mut()
                .find(|method| method.name == "state")
                .unwrap();
            state.input_schema = InputSchema::parameters([NamedField::user_supplied(
                "instance",
                SchemaType::string(),
            )]);
        },
        "query selector conflicts with an application query parameter",
    )
    .await
}

#[test]
#[tracing::instrument]
async fn create_http_api_deployment_for_nonexitant_domain(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let test = RegistryEnv::new(deps).await?;

    let result = test
        .client
        .create_http_api_deployment(
            &test.env.id.0,
            &http_api_deployment_creation(Domain("testdomain.com".to_string()), &["test-api"]),
        )
        .await;

    assert_api_error(&result, 409, error_code::DOMAIN_NOT_REGISTERED);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_http_api_deployment(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let DomainEnv { test, domain } = DomainEnv::new(deps).await?;
    let client = &test.client;

    let http_api_deployment = client
        .create_http_api_deployment(
            &test.env.id.0,
            &http_api_deployment_creation(domain.clone(), &["test-api"]),
        )
        .await?;

    assert_eq!(http_api_deployment.domain, domain);

    assert_deployment_reads(client, &test.env, &http_api_deployment).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_http_api_deployment_normalizes_webhooks_url(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;

    let http_api_deployment = test
        .client
        .create_http_api_deployment(
            &test.env.id.0,
            &HttpApiDeploymentCreation {
                webhooks_prefix: "webhooks".to_string(),
                ..domain_env.creation()
            },
        )
        .await?;

    assert_eq!(
        http_api_deployment.webhooks_prefix,
        "/webhooks/".to_string()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_http_api_deployment(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let client = &test.client;

    let http_api_deployment = client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    let http_api_deployment_update = HttpApiDeploymentUpdate {
        agents: Some(two_agents()),
        webhook_prefix: Some("/webhooks2/".to_string()),
        ..deployment_update(http_api_deployment.revision)
    };

    let updated_http_api_deployment = client
        .update_http_api_deployment(&http_api_deployment.id.0, &http_api_deployment_update)
        .await?;

    assert_eq!(updated_http_api_deployment.id, http_api_deployment.id);
    assert_eq!(
        updated_http_api_deployment.revision,
        http_api_deployment.revision.next()?
    );
    assert_eq!(
        updated_http_api_deployment.webhooks_prefix,
        http_api_deployment_update.webhook_prefix.unwrap()
    );
    assert_eq!(
        updated_http_api_deployment.agents,
        http_api_deployment_update.agents.unwrap()
    );

    {
        let fetched_http_api_deployment = client
            .get_http_api_deployment_revision(
                &http_api_deployment.id.0,
                http_api_deployment.revision.into(),
            )
            .await?;
        assert_eq!(fetched_http_api_deployment, http_api_deployment);
    }

    {
        let fetched_http_api_deployment = client
            .get_http_api_deployment_revision(
                &http_api_deployment.id.0,
                updated_http_api_deployment.revision.into(),
            )
            .await?;
        assert_eq!(fetched_http_api_deployment, updated_http_api_deployment);
    }

    assert_deployment_reads(client, &test.env, &updated_http_api_deployment).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_http_api_deployment_normalizes_webhooks_url(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let client = &test.client;

    let http_api_deployment = client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    let updated_http_api_deployment = client
        .update_http_api_deployment(
            &http_api_deployment.id.0,
            &HttpApiDeploymentUpdate {
                webhook_prefix: Some("webhooks2".to_string()),
                ..deployment_update(http_api_deployment.revision)
            },
        )
        .await?;

    assert_eq!(
        updated_http_api_deployment.webhooks_prefix,
        "/webhooks2/".to_string()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_http_api_deployment_openapi_endpoint_can_be_set_and_cleared(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let client = &test.client;

    let http_api_deployment = client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    let updated_http_api_deployment = client
        .update_http_api_deployment(
            &http_api_deployment.id.0,
            &HttpApiDeploymentUpdate {
                openapi_endpoint_prefix: Some("/docs/".to_string()),
                ..deployment_update(http_api_deployment.revision)
            },
        )
        .await?;

    assert_eq!(
        updated_http_api_deployment.openapi_endpoint_prefix,
        "/docs/".to_string()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_http_api_deployment(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let client = &test.client;

    let http_api_deployment = client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    client
        .delete_http_api_deployment(
            &http_api_deployment.id.0,
            http_api_deployment.revision.into(),
        )
        .await?;

    {
        let result = client
            .get_http_api_deployment(&http_api_deployment.id.0)
            .await;
        assert_api_error(&result, 404, error_code::DEPLOYMENT_NOT_FOUND);
    }

    {
        let result = client
            .get_environment_http_api_deployment(&test.env.id.0, &http_api_deployment.domain.0)
            .await;
        assert_api_error(&result, 404, error_code::DEPLOYMENT_NOT_FOUND);
    }

    {
        let result = client
            .list_environment_http_api_deployments(&test.env.id.0)
            .await?;
        assert_eq!(result.values, vec![]);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cannot_create_two_http_api_deployments_for_same_domain(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let http_api_deployment_creation = domain_env.creation();

    test.client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await?;

    let result = test
        .client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await;

    assert_api_error(&result, 409, error_code::HTTP_API_DEPLOYMENT_ALREADY_EXISTS);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn updates_with_wrong_revision_number_are_rejected(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let client = &test.client;

    let http_api_deployment = client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    let http_api_deployment_update = HttpApiDeploymentUpdate {
        agents: Some(two_agents()),
        ..deployment_update(http_api_deployment.revision.next()?)
    };

    let result = client
        .update_http_api_deployment(&http_api_deployment.id.0, &http_api_deployment_update)
        .await;

    assert_api_error(&result, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn http_api_deployment_recreation(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;
    let client = &test.client;
    let http_api_deployment_creation = domain_env.creation();

    let http_api_deployment_1 = client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await?;

    client
        .delete_http_api_deployment(
            &http_api_deployment_1.id.0,
            http_api_deployment_1.revision.into(),
        )
        .await?;

    let http_api_deployment_2 = client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await?;

    assert_eq!(http_api_deployment_2.id, http_api_deployment_1.id);
    assert_eq!(
        http_api_deployment_2.revision,
        http_api_deployment_1.revision.next()?.next()?
    );

    client
        .delete_http_api_deployment(
            &http_api_deployment_2.id.0,
            http_api_deployment_2.revision.into(),
        )
        .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fetch_in_deployment(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    let domain = test.user.register_domain(&test.env.id).await?;
    let client = &test.client;

    test.user
        .component(&test.env.id, "golem_it_agent_sdk_ts")
        .name("golem-it:agent-sdk-ts")
        .store()
        .await?;

    let http_api_deployment = client
        .create_http_api_deployment(
            &test.env.id.0,
            &http_api_deployment_creation(domain.clone(), &["HttpAgent"]),
        )
        .await?;

    let deployment = test
        .user
        .deploy_environment_with(test.env.id, |deployment| {
            deployment.agent_secret_defaults =
                golem_test_framework::config::dsl_impl::fixture_agent_secret_defaults(
                    "golem_it_agent_sdk_ts",
                );
        })
        .await?;

    {
        let fetched_http_api_deployment = client
            .get_deployment_http_api_deployment(
                &test.env.id.0,
                deployment.revision.into(),
                &domain.0,
            )
            .await?;
        assert_eq!(fetched_http_api_deployment, http_api_deployment);
    }

    {
        let fetched_http_api_deployments = client
            .list_deployment_http_api_deployments(&test.env.id.0, deployment.revision.into())
            .await?;
        assert_eq!(
            fetched_http_api_deployments.values,
            vec![http_api_deployment]
        );
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cannot_access_http_api_deployment_from_another_user(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = DomainEnv::new(deps).await?;

    let deployment = owner
        .test
        .client
        .create_http_api_deployment(&owner.test.env.id.0, &owner.creation())
        .await?;

    let other_user = deps.user().await?;
    let other_client = other_user.registry_service_client().await;

    let result = other_client.get_http_api_deployment(&deployment.id.0).await;

    assert_api_error(&result, 404, error_code::DEPLOYMENT_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cannot_delete_http_api_deployment_from_another_user(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = DomainEnv::new(deps).await?;

    let deployment = owner
        .test
        .client
        .create_http_api_deployment(&owner.test.env.id.0, &owner.creation())
        .await?;

    let other_user = deps.user().await?;
    let other_client = other_user.registry_service_client().await;

    let result = other_client
        .delete_http_api_deployment(&deployment.id.0, deployment.revision.into())
        .await;

    assert_api_error(&result, 404, error_code::DEPLOYMENT_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_with_wrong_revision_is_rejected(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;

    let deployment = test
        .client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    let wrong_revision = deployment.revision.next()?;

    let result = test
        .client
        .delete_http_api_deployment(&deployment.id.0, wrong_revision.into())
        .await;

    assert_api_error(&result, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deleting_twice_returns_404(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let domain_env = DomainEnv::new(deps).await?;
    let test = &domain_env.test;

    let deployment = test
        .client
        .create_http_api_deployment(&test.env.id.0, &domain_env.creation())
        .await?;

    test.client
        .delete_http_api_deployment(&deployment.id.0, deployment.revision.into())
        .await?;

    let result = test
        .client
        .delete_http_api_deployment(&deployment.id.0, deployment.revision.into())
        .await;

    assert_api_error(&result, 404, error_code::DEPLOYMENT_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_domain_holds_an_http_api_deployment_or_an_mcp_deployment_not_both(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let DomainEnv { test, domain } = DomainEnv::new(deps).await?;
    let client = &test.client;

    let http_api_deployment_creation = http_api_deployment_creation(domain.clone(), &["test-api"]);
    let mcp_deployment_creation = mcp_deployment_creation(domain.clone());

    let http_api_deployment = client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await?;

    let error = client
        .create_mcp_deployment(&test.env.id.0, &mcp_deployment_creation)
        .await
        .unwrap_err();
    let golem_client::Error::Item(RegistryServiceCreateMcpDeploymentError::Error409(body)) = error
    else {
        panic!("expected a domain kind conflict, got {error:?}")
    };
    assert_eq!(body.code, error_code::DOMAIN_HAS_HTTP_API_DEPLOYMENT);

    client
        .delete_http_api_deployment(
            &http_api_deployment.id.0,
            http_api_deployment.revision.into(),
        )
        .await?;

    client
        .create_mcp_deployment(&test.env.id.0, &mcp_deployment_creation)
        .await?;

    let error = client
        .create_http_api_deployment(&test.env.id.0, &http_api_deployment_creation)
        .await
        .unwrap_err();
    let golem_client::Error::Item(RegistryServiceCreateHttpApiDeploymentError::Error409(body)) =
        error
    else {
        panic!("expected a domain kind conflict, got {error:?}")
    };
    assert_eq!(body.code, error_code::DOMAIN_HAS_MCP_DEPLOYMENT);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn equivalent_domain_spellings_cannot_hold_another_deployment_kind(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let DomainEnv { test, domain } = DomainEnv::new(deps).await?;
    let client = &test.client;

    client
        .create_http_api_deployment(
            &test.env.id.0,
            &http_api_deployment_creation(domain.clone(), &["test-api"]),
        )
        .await?;

    for spelling in [domain.0.to_uppercase(), format!("{}.", domain.0)] {
        // The equivalent spelling cannot be registered, so it cannot hold an MCP deployment.
        let result = client
            .create_domain_registration(
                &test.env.id.0,
                &DomainRegistrationCreation {
                    domain: Domain(spelling.clone()),
                },
            )
            .await;
        assert_api_error(&result, 400, error_code::DOMAIN_NOT_CANONICAL);
        let error = client
            .create_mcp_deployment(
                &test.env.id.0,
                &mcp_deployment_creation(Domain(spelling.clone())),
            )
            .await
            .unwrap_err();
        let golem_client::Error::Item(RegistryServiceCreateMcpDeploymentError::Error409(body)) =
            error
        else {
            panic!("expected the domain to be unregistered for {spelling}, got {error:?}")
        };
        assert_eq!(body.code, error_code::DOMAIN_NOT_REGISTERED, "{spelling}");
    }

    Ok(())
}
