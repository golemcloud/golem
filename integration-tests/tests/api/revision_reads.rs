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

//! A read of an exact `(entity ID, revision)` returns the revision that the registry retains, also
//! after the entity is deleted or recreated. A read of the latest or staged entity still hides a
//! deleted entity. A deletion tombstone, a read without the view grant, and a read in a deleted
//! environment or application stay not found.

use crate::audit_staging::AuditStaging;
use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::api::error_code;
use golem_common::model::authority::CatalogOperation;
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentUpdate,
};
use golem_common::model::mcp_deployment::{
    McpDeploymentAgentOptions, McpDeploymentCreation, McpDeploymentUpdate,
};
use golem_common::model::quota::{
    EnforcementAction, ResourceCapacityLimit, ResourceDefinitionCreation, ResourceDefinitionUpdate,
    ResourceLimit, ResourceName,
};
use golem_service_base::model::auth::audit::AuditResource;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{ManualDeployEnv, http_api_deployment_creation};
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

fn agents<T: Default>(names: &[&str]) -> BTreeMap<AgentTypeName, T> {
    names
        .iter()
        .map(|name| (AgentTypeName(name.to_string()), T::default()))
        .collect()
}

/// The registry client of a new user that has no grant on the other users' entities.
async fn stranger_client(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<RegistryServiceClientLive> {
    Ok(deps.user().await?.registry_service_client().await)
}

#[test]
#[tracing::instrument]
async fn http_api_deployment_revision_is_readable_after_deletion_and_recreation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (app, env) = user.app_and_env().await?;
    let domain = user.register_domain(&env.id).await?;
    let client = user.registry_service_client().await;

    let creation = http_api_deployment_creation(domain, &["test-api"]);
    let created = client
        .create_http_api_deployment(&env.id.0, &creation)
        .await?;
    let updated = client
        .update_http_api_deployment(
            &created.id.0,
            &HttpApiDeploymentUpdate {
                scheme: None,
                current_revision: created.revision,
                agents: Some(agents::<HttpApiDeploymentAgentOptions>(&[
                    "test-api",
                    "test-api-2",
                ])),
                webhook_prefix: None,
                openapi_endpoint_prefix: None,
            },
        )
        .await?;
    client
        .delete_http_api_deployment(&updated.id.0, updated.revision.into())
        .await?;
    let tombstone = updated.revision.next()?;

    assert_eq!(
        client
            .get_http_api_deployment_revision(&created.id.0, created.revision.into())
            .await?,
        created
    );
    assert_eq!(
        client
            .get_http_api_deployment_revision(&created.id.0, updated.revision.into())
            .await?,
        updated
    );
    assert_api_error(
        &client
            .get_http_api_deployment_revision(&created.id.0, tombstone.into())
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );
    assert_api_error(
        &client.get_http_api_deployment(&created.id.0).await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );
    assert_api_error(
        &client
            .get_environment_http_api_deployment(&env.id.0, &created.domain.0)
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );

    let recreated = client
        .create_http_api_deployment(&env.id.0, &creation)
        .await?;
    assert_eq!(recreated.id, created.id);
    assert_eq!(
        client
            .get_http_api_deployment_revision(&created.id.0, updated.revision.into())
            .await?,
        updated
    );
    assert_eq!(
        client
            .get_http_api_deployment_revision(&created.id.0, recreated.revision.into())
            .await?,
        recreated
    );

    let other_client = stranger_client(deps).await?;
    assert_api_error(
        &other_client
            .get_http_api_deployment_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );

    client
        .delete_application(&app.id.0, app.revision.into())
        .await?;
    assert_api_error(
        &client
            .get_http_api_deployment_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn mcp_deployment_revision_is_readable_after_deletion_and_recreation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let domain = user.register_domain(&env.id).await?;
    let client = user.registry_service_client().await;

    let creation = McpDeploymentCreation {
        domain,
        agents: agents::<McpDeploymentAgentOptions>(&["test-mcp"]),
        tools: BTreeMap::new(),
    };
    let created = client.create_mcp_deployment(&env.id.0, &creation).await?;
    let updated = client
        .update_mcp_deployment(
            &created.id.0,
            &McpDeploymentUpdate {
                current_revision: created.revision,
                agents: Some(agents::<McpDeploymentAgentOptions>(&[
                    "test-mcp",
                    "test-mcp-2",
                ])),
                tools: None,
            },
        )
        .await?;
    client
        .delete_mcp_deployment(&updated.id.0, updated.revision.into())
        .await?;
    let tombstone = updated.revision.next()?;

    assert_eq!(
        client
            .get_mcp_deployment_revision(&created.id.0, created.revision.into())
            .await?,
        created
    );
    assert_eq!(
        client
            .get_mcp_deployment_revision(&created.id.0, updated.revision.into())
            .await?,
        updated
    );
    assert_api_error(
        &client
            .get_mcp_deployment_revision(&created.id.0, tombstone.into())
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );
    assert_api_error(
        &client.get_mcp_deployment(&created.id.0).await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );
    assert_api_error(
        &client
            .get_environment_mcp_deployment(&env.id.0, &created.domain.0)
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );

    let recreated = client.create_mcp_deployment(&env.id.0, &creation).await?;
    assert_eq!(recreated.id, created.id);
    assert_eq!(
        client
            .get_mcp_deployment_revision(&created.id.0, updated.revision.into())
            .await?,
        updated
    );
    assert_eq!(
        client
            .get_mcp_deployment_revision(&created.id.0, recreated.revision.into())
            .await?,
        recreated
    );

    let other_client = stranger_client(deps).await?;
    assert_api_error(
        &other_client
            .get_mcp_deployment_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );

    client
        .delete_mcp_deployment(&recreated.id.0, recreated.revision.into())
        .await?;
    client
        .delete_environment(&env.id.0, env.revision.into())
        .await?;
    assert_api_error(
        &client
            .get_mcp_deployment_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::DEPLOYMENT_NOT_FOUND,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn resource_definition_revision_is_readable_after_deletion(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (app, env) = user.app_and_env().await?;
    let client = user.registry_service_client().await;

    let created = client
        .create_resource(
            &env.id.0,
            &ResourceDefinitionCreation {
                name: ResourceName("retained_resource".to_string()),
                limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 100 }),
                enforcement_action: EnforcementAction::Throttle,
                unit: "u".to_string(),
                units: "us".to_string(),
            },
        )
        .await?;
    let updated = client
        .update_resource(
            &created.id.0,
            &ResourceDefinitionUpdate {
                current_revision: created.revision,
                limit: Some(ResourceLimit::Capacity(ResourceCapacityLimit {
                    value: 200,
                })),
                enforcement_action: None,
                unit: None,
                units: None,
            },
        )
        .await?;
    client
        .delete_resource(&updated.id.0, updated.revision.into())
        .await?;
    let tombstone = updated.revision.next()?;

    assert_eq!(
        client
            .get_resource_revision(&created.id.0, created.revision.into())
            .await?,
        created
    );
    assert_eq!(
        client
            .get_resource_revision(&created.id.0, updated.revision.into())
            .await?,
        updated
    );
    assert_api_error(
        &client
            .get_resource_revision(&created.id.0, tombstone.into())
            .await,
        404,
        error_code::RESOURCE_DEFINITION_NOT_FOUND,
    );
    assert_api_error(
        &client.get_resource(&created.id.0).await,
        404,
        error_code::RESOURCE_DEFINITION_NOT_FOUND,
    );

    let other_client = stranger_client(deps).await?;
    assert_api_error(
        &other_client
            .get_resource_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::RESOURCE_DEFINITION_NOT_FOUND,
    );

    client
        .delete_application(&app.id.0, app.revision.into())
        .await?;
    assert_api_error(
        &client
            .get_resource_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::RESOURCE_DEFINITION_NOT_FOUND,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn component_revision_is_readable_after_deletion_and_recreation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user,
        client,
        app,
        env,
    } = ManualDeployEnv::new(deps).await?;

    let created = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    let wasm = client
        .get_component_wasm(&created.id.0, created.revision.into())
        .await?;
    client
        .delete_component(&created.id.0, created.revision.into())
        .await?;
    let tombstone = created.revision.next()?;

    assert_eq!(
        client
            .get_component_revision(&created.id.0, created.revision.into())
            .await?,
        created
    );
    assert_eq!(
        client
            .get_component_wasm(&created.id.0, created.revision.into())
            .await?,
        wasm
    );
    assert_api_error(
        &client
            .get_component_revision(&created.id.0, tombstone.into())
            .await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );
    assert_api_error(
        &client
            .get_component_wasm(&created.id.0, tombstone.into())
            .await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );
    assert_api_error(
        &client.get_component(&created.id.0).await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );

    let recreated = user
        .component(&env.id, "it_agent_update_v1_release")
        .store()
        .await?;
    assert_eq!(recreated.id, created.id);
    assert_eq!(
        client
            .get_component_revision(&created.id.0, created.revision.into())
            .await?,
        created
    );
    assert_eq!(
        client
            .get_component_wasm(&created.id.0, created.revision.into())
            .await?,
        wasm
    );
    assert_eq!(
        client
            .get_component_revision(&created.id.0, recreated.revision.into())
            .await?,
        recreated
    );

    let other_client = stranger_client(deps).await?;
    assert_api_error(
        &other_client
            .get_component_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );
    assert_api_error(
        &other_client
            .get_component_wasm(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );

    client
        .delete_component(&recreated.id.0, recreated.revision.into())
        .await?;
    client
        .delete_application(&app.id.0, app.revision.into())
        .await?;
    assert_api_error(
        &client
            .get_component_revision(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );
    assert_api_error(
        &client
            .get_component_wasm(&created.id.0, created.revision.into())
            .await,
        404,
        error_code::COMPONENT_NOT_FOUND,
    );

    Ok(())
}

/// A read of one revision names the resource that it reads in its audit record. Two HTTP API
/// deployments, two MCP deployments and two resource definitions of one environment are each at
/// the same revision. The record of each read keeps that revision and names its own resource.
#[test]
#[tracing::instrument]
async fn a_revision_read_names_its_resource_in_its_audit_record(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let client = user.registry_service_client().await;

    let mut http_api_deployments = Vec::new();
    for _ in 0..2 {
        let domain = user.register_domain(&env.id).await?;
        let created = client
            .create_http_api_deployment(
                &env.id.0,
                &http_api_deployment_creation(domain, &["test-api"]),
            )
            .await?;
        client
            .get_http_api_deployment_revision(&created.id.0, created.revision.into())
            .await?;
        http_api_deployments.push((created.domain.0, created.revision.get()));
    }
    let mut mcp_deployments = Vec::new();
    for _ in 0..2 {
        let domain = user.register_domain(&env.id).await?;
        let created = client
            .create_mcp_deployment(
                &env.id.0,
                &McpDeploymentCreation {
                    domain,
                    agents: agents::<McpDeploymentAgentOptions>(&["test-mcp"]),
                    tools: BTreeMap::new(),
                },
            )
            .await?;
        client
            .get_mcp_deployment_revision(&created.id.0, created.revision.into())
            .await?;
        mcp_deployments.push((created.domain.0, created.revision.get()));
    }
    let mut resource_definitions = Vec::new();
    for name in ["first_resource", "second_resource"] {
        let created = client
            .create_resource(
                &env.id.0,
                &ResourceDefinitionCreation {
                    name: ResourceName(name.to_string()),
                    limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 100 }),
                    enforcement_action: EnforcementAction::Throttle,
                    unit: "u".to_string(),
                    units: "us".to_string(),
                },
            )
            .await?;
        client
            .get_resource_revision(&created.id.0, created.revision.into())
            .await?;
        resource_definitions.push((created.name.0, created.revision.get()));
    }

    let staging = AuditStaging::connect(deps).await?;
    for (operation, kind, resources) in [
        (
            CatalogOperation::ViewHttpApiDeploymentRevision,
            "http-api-deployment",
            http_api_deployments,
        ),
        (
            CatalogOperation::ViewMcpDeploymentRevision,
            "mcp-deployment",
            mcp_deployments,
        ),
        (
            CatalogOperation::ViewResourceDefinitionRevision,
            "resource-definition",
            resource_definitions,
        ),
    ] {
        assert_eq!(resources[0].1, resources[1].1, "{kind}: one revision");
        let mut expected: Vec<_> = resources
            .into_iter()
            .map(|(name, revision)| (kind.to_string(), name, AuditResource::Revision { revision }))
            .collect();
        expected.sort_by(|a, b| a.1.cmp(&b.1));
        let mut recorded: Vec<_> = staging
            .rows_of(env.id, operation)
            .await?
            .into_iter()
            .map(|row| {
                let part = &row.record.parts[0];
                (
                    part.target.kind.clone(),
                    part.target.id.clone(),
                    part.resource.clone(),
                )
            })
            .collect();
        recorded.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(recorded, expected);
    }

    Ok(())
}
