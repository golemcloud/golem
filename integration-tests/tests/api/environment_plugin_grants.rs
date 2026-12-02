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

use golem_client::api::{RegistryServiceClient, RegistryServiceClientLive};
use golem_common::model::api::error_code;
use golem_common::model::base64::Base64;
use golem_common::model::environment::{Environment, EnvironmentId};
use golem_common::model::environment_plugin_grant::{
    EnvironmentPluginGrant, EnvironmentPluginGrantCreation, EnvironmentPluginGrantWithDetails,
};
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginRegistrationDto, PluginSpecDto,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{env_path, share_permissions};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

fn environment_view_grant(env_path: &str, recipient: &str) -> String {
    format!("environment({env_path}) @ {recipient} : view :")
}

fn environment_plugin_grant_grant(env_path: &str, recipient: &str, verb: &str) -> String {
    format!("environment.plugin-grant({env_path}) @ {recipient} : {verb} : *")
}

/// The plugin grants of `env` that `client` lists, without the grants of the built-in plugins.
async fn user_plugin_grants(
    deps: &EnvBasedTestDependencies,
    client: &RegistryServiceClientLive,
    env: &EnvironmentId,
) -> anyhow::Result<Vec<EnvironmentPluginGrantWithDetails>> {
    Ok(client
        .list_environment_environment_plugin_grants(&env.0)
        .await?
        .values
        .into_iter()
        .filter(|v| {
            v.plugin_account.id != deps.registry_service().builtin_plugin_owner_account_id()
        })
        .collect())
}

/// `user_2` shares `shared_env` with `user_1`, and `user_1` registers a plugin in `plugin_env`.
struct SharedEnvPlugin {
    user_1: TestUserContext<EnvBasedTestDependencies>,
    client_1: RegistryServiceClientLive,
    client_2: RegistryServiceClientLive,
    shared_env: Environment,
    plugin: PluginRegistrationDto,
}

impl SharedEnvPlugin {
    fn clients(&self) -> [&RegistryServiceClientLive; 2] {
        [&self.client_1, &self.client_2]
    }
}

#[test]
#[tracing::instrument]
async fn can_grant_plugin_to_shared_env(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let test = share_env_and_register_plugin(deps).await?;

    // user not owning the plugin cannot share it
    {
        let result = test
            .client_2
            .create_environment_plugin_grant(
                &test.shared_env.id.0,
                &EnvironmentPluginGrantCreation {
                    plugin_registration_id: test.plugin.id,
                },
            )
            .await;

        assert_api_error(&result, 400, error_code::REFERENCED_PLUGIN_NOT_FOUND);
    }

    let plugin_grant = test
        .client_1
        .create_environment_plugin_grant(
            &test.shared_env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: test.plugin.id,
            },
        )
        .await?;

    check_both_users_see_grant(deps, &test, &plugin_grant).await?;

    test.client_1
        .delete_environment_plugin_grant(&plugin_grant.id.0)
        .await?;

    // second delete fails with 404
    {
        let result = test
            .client_1
            .delete_environment_plugin_grant(&plugin_grant.id.0)
            .await;
        assert_api_error(&result, 404, error_code::RESOURCE_NOT_FOUND);
    }

    check_no_user_sees_deleted_grant(deps, &test, &plugin_grant).await?;

    Ok(())
}

async fn share_env_and_register_plugin(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<SharedEnvPlugin> {
    let user_1 = deps.user().await?;
    let client_1 = user_1.registry_service_client().await;

    let user_2 = deps.user().await?;
    let client_2 = user_2.registry_service_client().await;

    let (_, plugin_env) = user_1.app_and_env().await?;
    let (_, shared_env) = user_2.app_and_env().await?;
    let shared_env_path = env_path(&user_2, &shared_env);
    let recipient = user_1.account_email.as_str();
    share_permissions(
        &user_2,
        &user_1,
        "grant-plugin-to-shared-env",
        vec![
            environment_view_grant(&shared_env_path, recipient),
            environment_plugin_grant_grant(&shared_env_path, recipient, "create"),
            environment_plugin_grant_grant(&shared_env_path, recipient, "view"),
            environment_plugin_grant_grant(&shared_env_path, recipient, "delete"),
        ],
    )
    .await?;

    let plugin_component = user_1
        .component(&plugin_env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client_1
        .create_plugin(
            &user_1.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;

    Ok(SharedEnvPlugin {
        user_1,
        client_1,
        client_2,
        shared_env,
        plugin,
    })
}

async fn check_both_users_see_grant(
    deps: &EnvBasedTestDependencies,
    test: &SharedEnvPlugin,
    plugin_grant: &EnvironmentPluginGrant,
) -> anyhow::Result<()> {
    // both users can see the plugin grant when listing
    for client in test.clients() {
        let grants = user_plugin_grants(deps, client, &test.shared_env.id).await?;

        assert_eq!(grants.len(), 1);
        let grant = &grants[0];

        assert_eq!(grant.id, plugin_grant.id);
        assert_eq!(grant.environment_id, test.shared_env.id);
        assert_eq!(grant.plugin.id, test.plugin.id);
        assert_eq!(grant.plugin_account.id, test.user_1.account_id);
    }

    // both users can see the plugin grant when getting by id
    for client in test.clients() {
        let fetched = client
            .get_environment_plugin_grant(&plugin_grant.id.0)
            .await?;

        assert_eq!(fetched.id, plugin_grant.id);
        assert_eq!(fetched.environment_id, test.shared_env.id);
        assert_eq!(fetched.plugin.id, test.plugin.id);
        assert_eq!(fetched.plugin_account.id, test.user_1.account_id);
    }

    Ok(())
}

async fn check_no_user_sees_deleted_grant(
    deps: &EnvBasedTestDependencies,
    test: &SharedEnvPlugin,
    plugin_grant: &EnvironmentPluginGrant,
) -> anyhow::Result<()> {
    // both users do not see plugin grant anymore when listing
    for client in test.clients() {
        let grants = user_plugin_grants(deps, client, &test.shared_env.id).await?;

        assert!(grants.is_empty());
    }

    // both users cannot get the plugin grant by id anymore
    for client in test.clients() {
        let result = client
            .get_environment_plugin_grant(&plugin_grant.id.0)
            .await;
        assert_api_error(&result, 404, error_code::RESOURCE_NOT_FOUND);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn fail_with_404_when_sharing_plugin_to_env_you_are_not_member_of(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user_1 = deps.user().await?;
    let client_1 = user_1.registry_service_client().await;

    let user_2 = deps.user().await?;

    let (_, plugin_env) = user_1.app_and_env().await?;
    let (_, unrelated_env) = user_2.app_and_env().await?;

    let plugin_component = user_1
        .component(&plugin_env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client_1
        .create_plugin(
            &user_1.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;

    {
        let result = client_1
            .create_environment_plugin_grant(
                &unrelated_env.id.0,
                &EnvironmentPluginGrantCreation {
                    plugin_registration_id: plugin.id,
                },
            )
            .await;

        assert_api_error(&result, 404, error_code::ENVIRONMENT_NOT_FOUND);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn member_of_env_cannot_see_plugin_or_plugin_component(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user_1 = deps.user().await?;
    let client_1 = user_1.registry_service_client().await;

    let user_2 = deps.user().await?;
    let client_2 = user_2.registry_service_client().await;

    let (_, plugin_env) = user_1.app_and_env().await?;
    let (_, shared_env) = user_2.app_and_env().await?;
    let shared_env_path = env_path(&user_2, &shared_env);
    share_permissions(
        &user_2,
        &user_1,
        "plugin-member-view-env",
        vec![
            environment_view_grant(&shared_env_path, user_1.account_email.as_str()),
            environment_plugin_grant_grant(
                &shared_env_path,
                user_1.account_email.as_str(),
                "create",
            ),
        ],
    )
    .await?;

    let plugin_component = user_1
        .component(&plugin_env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client_1
        .create_plugin(
            &user_1.account_id.0,
            &PluginRegistrationCreation {
                name: "test-oplog-processor".to_string(),
                version: "1.0.0".to_string(),
                description: "description".to_string(),
                icon: Base64(Vec::new()),
                homepage: "https://golem.cloud".to_string(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: plugin_component.id,
                    component_revision: plugin_component.revision,
                }),
            },
        )
        .await?;

    let plugin_grant = client_1
        .create_environment_plugin_grant(
            &shared_env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await?;

    // User 2 cannot directly see plugin
    {
        let result = client_2.get_plugin_by_id(&plugin.id.0).await;
        assert_api_error(&result, 404, error_code::PLUGIN_REGISTRATION_NOT_FOUND);
    }

    // But can see it via the grant
    {
        let fetched = client_2
            .get_environment_plugin_grant(&plugin_grant.id.0)
            .await?;

        assert_eq!(fetched.plugin.id, plugin.id);
        assert_eq!(fetched.plugin_account.id, user_1.account_id);
    }

    // User 2 cannot see the underlying component
    {
        let result = client_2.get_component(&plugin_component.id.0).await;
        assert_api_error(&result, 404, error_code::COMPONENT_NOT_FOUND);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn cannot_grant_deleted_plugin(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let client = user.registry_service_client().await;

    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client
        .create_plugin(
            &user.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".into(),
                version: "1.0.0".into(),
                description: "desc".into(),
                icon: Base64(vec![]),
                homepage: "https://golem.cloud".into(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    client.delete_plugin(&plugin.id.0).await?;

    let result = client
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await;

    assert_api_error(&result, 400, error_code::REFERENCED_PLUGIN_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn environment_owner_cannot_grant_foreign_plugin(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user_env_owner = deps.user().await?;
    let client_env_owner = user_env_owner.registry_service_client().await;

    let user_plugin_owner = deps.user().await?;
    let client_plugin_owner = user_plugin_owner.registry_service_client().await;

    let (_, env) = user_env_owner.app_and_env().await?;
    let (_, plugin_env) = user_plugin_owner.app_and_env().await?;

    let component = user_plugin_owner
        .component(&plugin_env.id, "oplog_processor_release")
        .store()
        .await?;

    let plugin = client_plugin_owner
        .create_plugin(
            &user_plugin_owner.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".into(),
                version: "1.0.0".into(),
                description: "desc".into(),
                icon: Base64(vec![]),
                homepage: "https://golem.cloud".into(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    let result = client_env_owner
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await;

    assert_api_error(&result, 400, error_code::REFERENCED_PLUGIN_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn shared_user_with_readonly_role_cannot_grant_plugin(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user_owner = deps.user().await?;
    let client_owner = user_owner.registry_service_client().await;

    let user_shared = deps.user().await?;

    let (_, plugin_env) = user_owner.app_and_env().await?;
    let (_, shared_env) = user_shared.app_and_env().await?;

    share_permissions(
        &user_shared,
        &user_owner,
        "readonly-plugin-grant-access",
        vec![environment_view_grant(
            &env_path(&user_shared, &shared_env),
            user_owner.account_email.as_str(),
        )],
    )
    .await?;

    let component = user_owner
        .component(&plugin_env.id, "oplog_processor_release")
        .store()
        .await?;
    let plugin = client_owner
        .create_plugin(
            &user_owner.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".into(),
                version: "1.0.0".into(),
                description: "desc".into(),
                icon: Base64(vec![]),
                homepage: "https://golem.cloud".into(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    let result = client_owner
        .create_environment_plugin_grant(
            &shared_env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await;

    assert_api_error(&result, 403, error_code::AUTH_FORBIDDEN);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn shared_user_cannot_list_grants_after_share_revoked(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let shared = deps.user().await?;

    let client_owner = owner.registry_service_client().await;
    let client_shared = shared.registry_service_client().await;

    let (_, env) = owner.app_and_env().await?;
    let (_, plugin_env) = owner.app_and_env().await?;

    let owner_env_path = env_path(&owner, &env);
    let permission_share = share_permissions(
        &owner,
        &shared,
        "list-grants-revoked-access",
        vec![
            environment_view_grant(&owner_env_path, shared.account_email.as_str()),
            environment_plugin_grant_grant(&owner_env_path, shared.account_email.as_str(), "view"),
        ],
    )
    .await?;

    let comp = owner
        .component(&plugin_env.id, "oplog_processor_release")
        .store()
        .await?;
    let plugin = client_owner
        .create_plugin(
            &owner.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".into(),
                version: "1.0.0".into(),
                description: "desc".into(),
                icon: Base64(vec![]),
                homepage: "https://golem.cloud".into(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: comp.id,
                    component_revision: comp.revision,
                }),
            },
        )
        .await?;

    let grant = client_owner
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await?;

    client_owner
        .delete_permission_share(&permission_share.id.0, permission_share.revision.into())
        .await?;

    let result_shared = client_shared
        .list_environment_environment_plugin_grants(&env.id.0)
        .await;
    assert_api_error(&result_shared, 404, error_code::ENVIRONMENT_NOT_FOUND);

    // Environment owner can still list plugin grants
    let result_owner = client_owner
        .list_environment_environment_plugin_grants(&env.id.0)
        .await?;
    assert!(
        result_owner
            .values
            .iter()
            .map(|epg| epg.id)
            .collect::<Vec<_>>()
            .contains(&grant.id)
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn revoked_user_cannot_fetch_grant(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let revoked_user = deps.user().await?;

    let client_owner = owner.registry_service_client().await;
    let client_revoked = revoked_user.registry_service_client().await;

    let (_, env) = owner.app_and_env().await?;
    let owner_env_path = env_path(&owner, &env);
    let permission_share = share_permissions(
        &owner,
        &revoked_user,
        "revoked-fetch-grant-access",
        vec![
            environment_view_grant(&owner_env_path, revoked_user.account_email.as_str()),
            environment_plugin_grant_grant(
                &owner_env_path,
                revoked_user.account_email.as_str(),
                "view",
            ),
        ],
    )
    .await?;

    let component = owner
        .component(&env.id, "oplog_processor_release")
        .store()
        .await?;
    let plugin = client_owner
        .create_plugin(
            &owner.account_id.0,
            &PluginRegistrationCreation {
                name: "plugin".into(),
                version: "1.0.0".into(),
                description: "desc".into(),
                icon: Base64(vec![]),
                homepage: "https://golem.cloud".into(),
                spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                    component_id: component.id,
                    component_revision: component.revision,
                }),
            },
        )
        .await?;

    let grant = client_owner
        .create_environment_plugin_grant(
            &env.id.0,
            &EnvironmentPluginGrantCreation {
                plugin_registration_id: plugin.id,
            },
        )
        .await?;

    client_owner
        .delete_permission_share(&permission_share.id.0, permission_share.revision.into())
        .await?;

    let result = client_revoked
        .get_environment_plugin_grant(&grant.id.0)
        .await;
    assert_api_error(&result, 404, error_code::RESOURCE_NOT_FOUND);

    Ok(())
}
