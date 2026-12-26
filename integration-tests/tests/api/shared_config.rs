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

use golem_client::api::RegistryServiceClient;
use golem_client::model::{AgentSecretCreation, SharedConfigCreation};
use golem_common::model::agent_config::SharedConfigRevision;
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::api::error_code;
use golem_common::model::shared_config::SharedConfigPath;
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, SecretSpec};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDslExtended;
use integration_tests::api_error::{assert_api_error, assert_api_status};
use integration_tests::registry::{ManualDeployEnv, env_path, share_permissions};
use integration_tests::secrets::external;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

fn segments(path: &[&str]) -> Vec<String> {
    path.iter().map(|segment| segment.to_string()).collect()
}

fn creation(path: &[&str], schema: SchemaType, value: Option<SchemaValue>) -> SharedConfigCreation {
    SharedConfigCreation {
        path: SharedConfigPath(segments(path)),
        schema: SchemaGraph::anonymous(schema),
        value: value.map(external),
    }
}

fn bool_secret(path: &[&str]) -> AgentSecretCreation {
    AgentSecretCreation {
        path: AgentSecretPath(segments(path)),
        secret_type: SchemaGraph::anonymous(SchemaType::bool()),
        secret_value: Some(external(SchemaValue::Bool(true))),
        destinations: vec![],
    }
}

#[test]
#[tracing::instrument]
async fn uninitialized_null_false_and_empty_values_are_distinct(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;
    let optional = || SchemaType::option(SchemaType::bool());

    for creation in [
        creation(&["states", "uninitialized"], optional(), None),
        creation(
            &["states", "null"],
            optional(),
            Some(SchemaValue::Option { inner: None }),
        ),
        creation(
            &["states", "false"],
            optional(),
            Some(SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::Bool(false))),
            }),
        ),
        creation(
            &["states", "emptyList"],
            SchemaType::list(SchemaType::bool()),
            Some(SchemaValue::List { elements: vec![] }),
        ),
    ] {
        let created = client.create_shared_config(&env.id.0, &creation).await?;
        assert_eq!(created.environment_id, env.id);
        assert_eq!(created.path, creation.path);
        assert_eq!(created.revision, SharedConfigRevision::INITIAL);
        assert_eq!(created.schema, creation.schema);
        assert_eq!(created.value, creation.value);

        assert_eq!(client.get_shared_config(&created.id.0).await?, created);
        assert_eq!(
            client
                .get_environment_shared_config(&env.id.0, &creation.path.0)
                .await?,
            created
        );
    }

    let other_case = client
        .get_environment_shared_config(&env.id.0, &segments(&["states", "Null"]))
        .await;
    assert_api_error(&other_case, 404, error_code::SHARED_CONFIG_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_secret_in_a_value_is_its_id_and_never_its_payload(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;
    let secret = client
        .create_agent_secret(&env.id.0, &bool_secret(&["credential"]))
        .await?;
    let schema = SchemaType::record_from_fields([
        ("endpoint", SchemaType::string()),
        (
            "credential",
            SchemaType::secret(SecretSpec {
                inner: Box::new(SchemaType::bool()),
                category: None,
            }),
        ),
    ]);
    let record = |credential| {
        Some(SchemaValue::Record {
            fields: vec![SchemaValue::String("https://a.test".into()), credential],
        })
    };

    let with_payload = client
        .create_shared_config(
            &env.id.0,
            &creation(&["model"], schema.clone(), record(SchemaValue::Bool(true))),
        )
        .await;
    assert_api_error(
        &with_payload,
        400,
        error_code::SHARED_CONFIG_VALUE_TYPE_MISMATCH,
    );

    let with_id = creation(&["model"], schema, record(SchemaValue::Uuid(secret.id.0)));
    let created = client.create_shared_config(&env.id.0, &with_id).await?;
    assert_eq!(created.schema, with_id.schema);
    assert_eq!(created.value, with_id.value);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn invalid_shared_configs_are_rejected(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    for (creation, code) in [
        (
            creation(&[], SchemaType::bool(), None),
            error_code::SHARED_CONFIG_INVALID_PATH,
        ),
        (
            creation(&["a.b"], SchemaType::bool(), None),
            error_code::SHARED_CONFIG_INVALID_PATH,
        ),
        (
            creation(&["stream"], SchemaType::stream(None), None),
            error_code::SHARED_CONFIG_INVALID_TYPE,
        ),
        (
            creation(
                &["mismatch"],
                SchemaType::bool(),
                Some(SchemaValue::String("true".to_string())),
            ),
            error_code::SHARED_CONFIG_VALUE_TYPE_MISMATCH,
        ),
    ] {
        let rejected = client.create_shared_config(&env.id.0, &creation).await;
        assert_api_error(&rejected, 400, code);

        let stored = client
            .get_environment_shared_config(&env.id.0, &creation.path.0)
            .await;
        assert!(stored.is_err(), "{:?} must not be stored", creation.path);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_shared_config_and_a_secret_cannot_have_the_same_path(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;
    let public = |path| creation(&[path], SchemaType::bool(), Some(SchemaValue::Bool(true)));

    client
        .create_agent_secret(&env.id.0, &bool_secret(&["secretFirst"]))
        .await?;
    let result = client
        .create_shared_config(&env.id.0, &public("secretFirst"))
        .await;
    assert_api_error(&result, 409, error_code::SHARED_CONFIG_PATH_ALREADY_EXISTS);

    client
        .create_shared_config(&env.id.0, &public("publicFirst"))
        .await?;
    let result = client
        .create_agent_secret(&env.id.0, &bool_secret(&["publicFirst"]))
        .await;
    assert_api_error(&result, 409, error_code::AGENT_SECRET_ALREADY_EXISTS);

    let secret_as_public = client
        .get_environment_shared_config(&env.id.0, &segments(&["secretFirst"]))
        .await;
    assert_api_error(&secret_as_public, 404, error_code::SHARED_CONFIG_NOT_FOUND);

    Ok(())
}

/// A user who may see the environment needs a shared config grant for the verb and the path. A
/// secret grant for the same path does not help, and a shared config grant does not open secrets.
#[test]
#[tracing::instrument]
async fn shared_config_grants_cover_only_their_verb_path_and_kind(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user: owner,
        client: owner_client,
        env,
        ..
    } = ManualDeployEnv::new(deps).await?;
    let grantee = deps.user().await?;
    let client = grantee.registry_service_client().await;
    let grant = |class: &str, rest: &str| {
        format!(
            "{class}({}) @ {} : {rest}",
            env_path(&owner, &env),
            grantee.account_email.as_str()
        )
    };
    let public = |path: &[&str]| creation(path, SchemaType::bool(), Some(SchemaValue::Bool(true)));

    let existing = owner_client
        .create_shared_config(&env.id.0, &public(&["team", "existing"]))
        .await?;
    let secret = owner_client
        .create_agent_secret(&env.id.0, &bool_secret(&["team", "secret"]))
        .await?;

    share_permissions(
        &owner,
        &grantee,
        "environment-and-secrets",
        vec![
            grant("environment", "view :"),
            grant("environment.agent-secret", "* : team.existing"),
            grant("environment.agent-secret", "* : team.created"),
        ],
    )
    .await?;

    let denied = client
        .create_shared_config(&env.id.0, &public(&["team", "created"]))
        .await;
    assert_api_status(&denied, 403);
    let stored = owner_client
        .get_environment_shared_config(&env.id.0, &segments(&["team", "created"]))
        .await;
    assert_api_error(&stored, 404, error_code::SHARED_CONFIG_NOT_FOUND);
    let by_id = client.get_shared_config(&existing.id.0).await;
    assert_api_error(&by_id, 404, error_code::SHARED_CONFIG_NOT_FOUND);
    let by_path = client
        .get_environment_shared_config(&env.id.0, &existing.path.0)
        .await;
    assert_api_error(&by_path, 404, error_code::SHARED_CONFIG_NOT_FOUND);

    share_permissions(
        &owner,
        &grantee,
        "shared-configs",
        vec![
            grant("environment.shared-config", "create : team.created"),
            grant("environment.shared-config", "view : team.existing"),
            grant("environment.shared-config", "* : team.secret"),
        ],
    )
    .await?;

    let created = client
        .create_shared_config(&env.id.0, &public(&["team", "created"]))
        .await?;
    assert_eq!(
        owner_client.get_shared_config(&created.id.0).await?,
        created
    );
    assert_eq!(client.get_shared_config(&existing.id.0).await?, existing);

    let other_path = client
        .create_shared_config(&env.id.0, &public(&["other", "created"]))
        .await;
    assert_api_status(&other_path, 403);
    let other_verb = client.get_shared_config(&created.id.0).await;
    assert_api_error(&other_verb, 404, error_code::SHARED_CONFIG_NOT_FOUND);
    let secret_by_id = client.get_agent_secret(&secret.id.0).await;
    assert_api_error(&secret_by_id, 404, error_code::AGENT_SECRET_NOT_FOUND);

    Ok(())
}
