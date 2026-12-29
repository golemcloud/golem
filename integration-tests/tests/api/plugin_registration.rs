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

use crate::audit_staging::AuditStaging;
use golem_client::api::RegistryServiceClient;
use golem_common::model::api::error_code;
use golem_common::model::authority::CatalogOperation;
use golem_common::model::base64::Base64;
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginSpecDto,
};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{RegistryEnv, env_path, share_permissions};
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

#[test]
#[tracing::instrument]
async fn can_create_and_fetch_plugins(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    // check user can fetch plugin
    {
        let fetched_plugin = client.get_plugin_by_id(&plugin.id.0).await?;
        assert_eq!(fetched_plugin, plugin);
    }

    {
        let fetched_plugin = client
            .get_account_plugin(&user.account_id.0, &plugin.name, &plugin.version)
            .await?;
        assert_eq!(fetched_plugin, plugin);
    }

    // check other user cannot fetch plugin
    {
        let user_2 = deps.user().await?;
        let client_2 = user_2.registry_service_client().await;
        let result = client_2.get_plugin_by_id(&plugin.id.0).await;
        assert_api_error(&result, 404, error_code::PLUGIN_REGISTRATION_NOT_FOUND);

        let result = client_2
            .get_account_plugin(&user.account_id.0, &plugin.name, &plugin.version)
            .await;
        assert_api_error(&result, 404, error_code::PLUGIN_REGISTRATION_NOT_FOUND);

        // The by-email scope form (as used by the CLI `--account <email>`) is likewise not
        // visible before the grant.
        let result = client_2
            .get_account_plugin_by_email(user.account_email.as_str(), &plugin.name, &plugin.version)
            .await;
        assert_api_error(&result, 404, error_code::PLUGIN_REGISTRATION_NOT_FOUND);

        share_permissions(
            &user,
            &user_2,
            "plugin-view",
            vec![format!(
                "account.plugin({}) @ {} : view : {}",
                user.account_email.as_str(),
                user_2.account_email.as_str(),
                plugin.name,
            )],
        )
        .await?;

        let fetched_plugin = client_2.get_plugin_by_id(&plugin.id.0).await?;
        assert_eq!(fetched_plugin, plugin);

        let fetched_plugin = client_2
            .get_account_plugin(&user.account_id.0, &plugin.name, &plugin.version)
            .await?;
        assert_eq!(fetched_plugin, plugin);

        // With only the plugin grant (no account-view), the by-email scope form now behaves
        // like the account-id form — the CLI `--account <email>` path no longer needs
        // `AccountVerb::View`.
        let fetched_plugin = client_2
            .get_account_plugin_by_email(user.account_email.as_str(), &plugin.name, &plugin.version)
            .await?;
        assert_eq!(fetched_plugin, plugin);
    }

    // delete plugin
    client.delete_plugin(&plugin.id.0).await?;

    // fetching plugin after deletion fails with 404
    {
        let result = client.get_plugin_by_id(&plugin.id.0).await;
        assert_api_error(&result, 404, error_code::PLUGIN_REGISTRATION_NOT_FOUND);
    }

    Ok(())
}

/// Plugin registration reads the revision of its processor component with today's check, which
/// writes no audit record.
#[test]
#[tracing::instrument]
async fn registering_an_oplog_processor_plugin_writes_no_audit_record(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;
    let component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let staging = AuditStaging::connect(deps).await?;
    let revision_reads = async || {
        anyhow::Ok(
            staging
                .rows_of(env.id, CatalogOperation::ViewComponentRevision)
                .await?
                .len(),
        )
    };
    let before = revision_reads().await?;

    client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "audited-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    assert_eq!(revision_reads().await?, before);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn can_list_plugins(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin1 = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor-1".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    let plugin2 = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor-2".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    {
        let all_plugins = client.list_account_plugins(&user.account_id.0).await?;
        let plugin_ids = all_plugins
            .values
            .into_iter()
            .map(|p| p.id)
            .collect::<HashSet<_>>();
        assert_eq!(plugin_ids, HashSet::from_iter(vec![plugin1.id, plugin2.id]));
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fails_with_bad_request_if_user_creates_oplog_processor_from_invalid_component(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let result = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await;

    assert_api_error(
        &result,
        400,
        error_code::OPLOG_PROCESSOR_COMPONENT_NOT_FOUND,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fails_with_conflict_when_creating_two_plugins_with_same_name(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    let result = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await;

    assert_api_error(&result, 409, error_code::PLUGIN_REGISTRATION_ALREADY_EXISTS);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fails_with_bad_request_when_creating_plugin_if_component_user_does_not_have_access_to(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        user: user_1, env, ..
    } = RegistryEnv::new(deps).await?;
    let user_2 = deps.user().await?;

    let component = user_1
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let client = user_2.registry_service_client().await;

    let result = client
        .create_plugin(
            &user_2.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await;

    assert_api_error(
        &result,
        400,
        error_code::OPLOG_PROCESSOR_COMPONENT_NOT_FOUND,
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn should_allow_creating_plugin_with_component_in_share_environment(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        user: user_1, env, ..
    } = RegistryEnv::new(deps).await?;
    let user_2 = deps.user().await?;

    let component = user_1
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let user_1_env_path = env_path(&user_1, &env);
    share_permissions(
        &user_1,
        &user_2,
        "plugin-component-view",
        vec![
            format!(
                "environment({user_1_env_path}) @ {} : view :",
                user_2.account_email.as_str(),
            ),
            format!(
                "component({user_1_env_path}/*) @ {} : view : *",
                user_2.account_email.as_str(),
            ),
        ],
    )
    .await?;

    let client = user_2.registry_service_client().await;

    client
        .create_plugin(
            &user_2.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    Ok(())
}
