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

use golem_client::api::{RegistryServiceClient, RegistryServiceDeployEnvironmentError};
use golem_common::model::api::error_code;
use golem_common::model::quota::{
    EnforcementAction, ResourceCapacityLimit, ResourceConcurrencyLimit, ResourceDefinitionCreation,
    ResourceDefinitionRevision, ResourceDefinitionUpdate, ResourceLimit, ResourceName,
    ResourceRateLimit, TimePeriod,
};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDslExtended;
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{ManualDeployEnv, RegistryEnv};
use pretty_assertions::{assert_eq, assert_ne};
use test_r::inherit_test_dep;
use test_r::test;

inherit_test_dep!(EnvBasedTestDependencies);

/// A throttled capacity resource `name` of `value` units `u`/`us`.
fn capacity_resource(name: &str, value: u64) -> ResourceDefinitionCreation {
    ResourceDefinitionCreation {
        name: ResourceName(name.to_string()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value }),
        enforcement_action: EnforcementAction::Throttle,
        unit: "u".to_string(),
        units: "us".to_string(),
    }
}

/// An update at `current_revision` that sets only the capacity limit to `value`.
fn capacity_update(
    current_revision: ResourceDefinitionRevision,
    value: u64,
) -> ResourceDefinitionUpdate {
    ResourceDefinitionUpdate {
        current_revision,
        limit: Some(ResourceLimit::Capacity(ResourceCapacityLimit { value })),
        enforcement_action: None,
        unit: None,
        units: None,
    }
}

#[test]
#[tracing::instrument]
async fn create_resource_definition(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = ResourceDefinitionCreation {
        name: ResourceName("resource_name".to_string()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 1000 }),
        enforcement_action: EnforcementAction::Throttle,
        unit: "foo".to_string(),
        units: "foos".to_string(),
    };

    let result = client.create_resource(&env.id.0, &creation).await?;

    assert_eq!(result.name, creation.name);
    assert_eq!(result.limit, creation.limit);
    assert_eq!(result.enforcement_action, creation.enforcement_action);
    assert_eq!(result.unit, creation.unit);
    assert_eq!(result.units, creation.units);

    assert_eq!(result.revision, ResourceDefinitionRevision::INITIAL);

    {
        let fetched_secret = client.get_resource(&result.id.0).await?;
        assert_eq!(fetched_secret, result);
    }

    {
        let all_environment_resources = client.list_environment_resources(&env.id.0).await?;
        assert!(all_environment_resources.values.contains(&result));
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cannot_create_duplicate_resource_name(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("dup_resource", 100);

    client.create_resource(&env.id.0, &creation).await?;

    let result = client.create_resource(&env.id.0, &creation).await;

    assert_api_error(&result, 409, error_code::RESOURCE_DEFINITION_ALREADY_EXISTS);

    Ok(())
}
#[test]
#[tracing::instrument]
async fn update_resource_definition(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("update_resource", 100);

    let resource = client.create_resource(&env.id.0, &creation).await?;

    let update = capacity_update(resource.revision, 200);

    let updated = client.update_resource(&resource.id.0, &update).await?;

    assert_eq!(updated.id, resource.id);
    assert_eq!(updated.revision, resource.revision.next()?);
    assert_eq!(
        updated.limit,
        ResourceLimit::Capacity(ResourceCapacityLimit { value: 200 })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_replaces_whole_rate_limit(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = ResourceDefinitionCreation {
        name: ResourceName("update_rate_resource".to_string()),
        limit: ResourceLimit::Rate(ResourceRateLimit {
            value: 1000,
            period: TimePeriod::Minute,
            max: 100000,
        }),
        enforcement_action: EnforcementAction::Throttle,
        unit: "row".to_string(),
        units: "rows".to_string(),
    };

    let resource = client.create_resource(&env.id.0, &creation).await?;

    let new_limit = ResourceLimit::Rate(ResourceRateLimit {
        value: 60,
        period: TimePeriod::Second,
        max: 60,
    });
    let update = ResourceDefinitionUpdate {
        current_revision: resource.revision,
        limit: Some(new_limit.clone()),
        enforcement_action: None,
        unit: None,
        units: None,
    };

    let updated = client.update_resource(&resource.id.0, &update).await?;
    assert_eq!(updated.revision, resource.revision.next()?);
    assert_eq!(updated.limit, new_limit);

    let fetched = client.get_resource(&resource.id.0).await?;
    assert_eq!(fetched, updated);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_with_wrong_revision_is_rejected(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("rev_resource", 100);

    let resource = client.create_resource(&env.id.0, &creation).await?;

    let wrong_revision = resource.revision.next()?;

    let update = capacity_update(wrong_revision, 200);

    let result = client.update_resource(&resource.id.0, &update).await;

    assert_api_error(&result, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_resource_definition(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("delete_resource", 100);

    let resource = client.create_resource(&env.id.0, &creation).await?;

    client
        .delete_resource(&resource.id.0, resource.revision.into())
        .await?;

    {
        let fetched_resource = client.get_resource(&resource.id.0).await;
        assert_api_error(
            &fetched_resource,
            404,
            error_code::RESOURCE_DEFINITION_NOT_FOUND,
        );
    }

    {
        let all_environment_resources = client.list_environment_resources(&env.id.0).await?;
        assert_eq!(all_environment_resources.values, Vec::new());
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_with_wrong_revision_is_rejected(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("delete_rev_resource", 100);

    let resource = client.create_resource(&env.id.0, &creation).await?;

    let wrong_revision = resource.revision.next()?;

    let result = client
        .delete_resource(&resource.id.0, wrong_revision.into())
        .await;

    assert_api_error(&result, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deleting_twice_returns_404(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("delete_twice", 100);

    let resource = client.create_resource(&env.id.0, &creation).await?;

    client
        .delete_resource(&resource.id.0, resource.revision.into())
        .await?;

    let result = client
        .delete_resource(&resource.id.0, resource.revision.into())
        .await;

    assert_api_error(&result, 404, error_code::RESOURCE_DEFINITION_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn resource_recreation_with_same_type(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("resurrect_me", 100);

    let r1 = client.create_resource(&env.id.0, &creation).await?;

    client.delete_resource(&r1.id.0, r1.revision.into()).await?;

    let r2 = client.create_resource(&env.id.0, &creation).await?;

    assert_ne!(r1.id, r2.id);
    assert_eq!(r2.revision, ResourceDefinitionRevision::INITIAL);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn resource_recreation_with_different_types(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let mut creation = capacity_resource("resurrect_me", 100);

    let r1 = client.create_resource(&env.id.0, &creation).await?;

    client.delete_resource(&r1.id.0, r1.revision.into()).await?;

    creation.limit = ResourceLimit::Concurrency(ResourceConcurrencyLimit { value: 100 });

    let r2 = client.create_resource(&env.id.0, &creation).await?;

    assert_ne!(r1.id, r2.id);
    assert_eq!(r2.revision, ResourceDefinitionRevision::INITIAL);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cannot_access_resource_from_another_user(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        client: client_a,
        env: env_a,
        ..
    } = RegistryEnv::new(deps).await?;

    let creation = capacity_resource("private_resource", 100);

    let resource = client_a.create_resource(&env_a.id.0, &creation).await?;

    let user_b = deps.user().await?;
    let client_b = user_b.registry_service_client().await;

    let result = client_b.get_resource(&resource.id.0).await;

    assert_api_error(&result, 404, error_code::RESOURCE_DEFINITION_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn deployment_creates_resource_defaults(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;

    let creation = capacity_resource("from_deployment", 123);

    user.deploy_environment_with(env.id, |d| {
        d.quota_resource_defaults = vec![creation.clone()];
    })
    .await?;

    let resources = client.list_environment_resources(&env.id.0).await?;

    assert!(resources.values.iter().any(|r| r.name == creation.name));

    Ok(())
}

#[test]
async fn deployment_with_duplicate_resources_should_fail(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { user, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = capacity_resource("dup", 100);

    let result = user
        .deploy_environment_with(env.id, |d| {
            d.quota_resource_defaults = vec![creation.clone(), creation.clone()];
        })
        .await
        .map_err(|error| {
            error
                .downcast::<golem_client::Error<RegistryServiceDeployEnvironmentError>>()
                .unwrap()
        });

    assert_api_error(&result, 400, error_code::deployment_validation::FAILED);

    Ok(())
}

#[test]
async fn deployment_does_not_modify_existing_resource(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;

    let original = capacity_resource("no_overwrite", 100);

    let created = client.create_resource(&env.id.0, &original).await?;

    let different = ResourceDefinitionCreation {
        name: ResourceName("no_overwrite".into()),
        limit: ResourceLimit::Capacity(ResourceCapacityLimit { value: 999 }),
        enforcement_action: EnforcementAction::Reject,
        unit: "x".into(),
        units: "xs".into(),
    };

    user.deploy_environment_with(env.id, |d| {
        d.quota_resource_defaults = vec![different];
    })
    .await?;

    let fetched = client.get_resource(&created.id.0).await?;
    assert_eq!(fetched, created);

    Ok(())
}
