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

use golem_client::Context;
use golem_client::api::RegistryServiceClient;
use golem_client::model::{AgentSecretCreation, AgentSecretDto, AgentSecretUpdate};
use golem_common::model::agent_secret::{
    AgentSecretPath, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::api::error_code;
use golem_common::model::environment::Environment;
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::model::permission_share::PermissionShare;
use golem_common::schema::{ExternalSchemaValue, SchemaGraph, SchemaType, SchemaValue};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::TestDslExtended;
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{ManualDeployEnv, env_path, share_permissions};
use integration_tests::secrets::{external, read_secret_value};
use pretty_assertions::assert_eq;
use reqwest::{StatusCode, Url};
use serde_json::{Value, json};
use test_r::{inherit_test_dep, test};

inherit_test_dep!(EnvBasedTestDependencies);

type User = TestUserContext<EnvBasedTestDependencies>;

const SECRET_MARKERS: [&str; 6] = [
    "private-api-secret-original",
    "private-api-secret-updated",
    "private-destination-path",
    "private-destination-query",
    "private-destination-user",
    "private-destination-password",
];
const REJECTED_DESTINATIONS: [&str; 3] = [
    "ftp://x.com",
    "https://api.example.com/private-destination-path?token=private-destination-query",
    "https://private-destination-user:private-destination-password@api.example.com",
];

async fn checked_secret_response(
    response: reqwest::Response,
    status: StatusCode,
) -> anyhow::Result<Value> {
    assert_eq!(response.status(), status);
    let body = response.text().await?;
    for marker in SECRET_MARKERS.into_iter().chain(REJECTED_DESTINATIONS) {
        assert!(!body.contains(marker), "Response leaked a secret marker");
    }
    let value: Value = serde_json::from_str(&body)?;
    assert_no_secret_value(&value);
    Ok(value)
}

fn assert_no_secret_value(value: &Value) {
    match value {
        Value::Object(fields) => {
            assert!(!fields.contains_key("secretValue"));
            for value in fields.values() {
                assert_no_secret_value(value);
            }
        }
        Value::Array(values) => {
            for value in values {
                assert_no_secret_value(value);
            }
        }
        _ => {}
    }
}

/// Asserts that `error` rejects the destination at `position` of the request.
#[track_caller]
fn assert_invalid_destination_at(error: &Value, position: usize) {
    assert_eq!(error["code"], error_code::AGENT_SECRET_INVALID_DESTINATION);
    let errors = error["errors"].to_string();
    assert!(errors.contains(&format!("position {position}")));
    assert!(errors.contains("expected * or an http, https, ws or wss origin"));
}

/// A `bool` secret at `path`, with no destinations.
fn secret_creation(path: &[&str], value: Option<bool>) -> AgentSecretCreation {
    AgentSecretCreation {
        destinations: Vec::new(),
        path: AgentSecretPath(path.iter().map(|segment| segment.to_string()).collect()),
        secret_type: SchemaGraph::anonymous(SchemaType::bool()),
        secret_value: value.map(|value| external(SchemaValue::Bool(value))),
        oauth: None,
    }
}

/// An update of a secret at `current_revision` that sets its value and keeps its destinations.
fn set_value(current_revision: AgentSecretRevision, value: SchemaValue) -> AgentSecretUpdate {
    AgentSecretUpdate {
        destinations: None,
        current_revision,
        secret_value: OptionalFieldUpdate::Set(external(value)),
        oauth: None,
    }
}

/// Shares the `verbs` of the agent secret at `path` in `owner`'s `env` with `grantee`, as the
/// share `name`.
async fn agent_secret_grant(
    owner: &User,
    grantee: &User,
    env: &Environment,
    name: &str,
    verbs: &[&str],
    path: &CanonicalAgentSecretPath,
) -> anyhow::Result<PermissionShare> {
    share_permissions(
        owner,
        grantee,
        name,
        verbs
            .iter()
            .map(|verb| {
                format!(
                    "environment.agent-secret({}) @ {} : {verb} : {}",
                    env_path(owner, env),
                    grantee.account_email.as_str(),
                    path.0.join("."),
                )
            })
            .collect(),
    )
    .await
}

/// Raw JSON requests of one user to the agent secret REST API. Every response goes through
/// [`checked_secret_response`].
struct SecretRest {
    context: Context,
    token: String,
    /// `/v1/envs/{env}/agent-secrets`
    collection: Url,
}

impl SecretRest {
    async fn new(
        deps: &EnvBasedTestDependencies,
        user: &User,
        env: &Environment,
    ) -> anyhow::Result<Self> {
        let context = deps.registry_service().client_context(&user.token).await;
        let collection = context
            .base_url
            .join(&format!("/v1/envs/{}/agent-secrets", env.id.0))?;
        Ok(Self {
            context,
            token: user.token.secret().to_string(),
            collection,
        })
    }

    fn by_id(&self, secret: &AgentSecretDto) -> anyhow::Result<Url> {
        Ok(self
            .context
            .base_url
            .join(&format!("/v1/agent-secrets/{}", secret.id.0))?)
    }

    /// Reads `secret` by its ID.
    async fn get(&self, secret: &AgentSecretDto) -> anyhow::Result<Value> {
        let request = self.context.client.get(self.by_id(secret)?);
        checked_secret_response(
            request.bearer_auth(&self.token).send().await?,
            StatusCode::OK,
        )
        .await
    }

    /// Reads the secret at the one-segment `path` of the environment.
    async fn get_by_path(&self, path: &str) -> anyhow::Result<Value> {
        let by_path = Url::parse(&format!("{}/by-path", self.collection))?;
        let request = self.context.client.get(by_path).query(&[("path", path)]);
        checked_secret_response(
            request.bearer_auth(&self.token).send().await?,
            StatusCode::OK,
        )
        .await
    }

    /// Lists the secrets of the environment.
    async fn list(&self) -> anyhow::Result<Vec<AgentSecretDto>> {
        let request = self.context.client.get(self.collection.clone());
        let body = checked_secret_response(
            request.bearer_auth(&self.token).send().await?,
            StatusCode::OK,
        )
        .await?;
        Ok(serde_json::from_value(body["values"].clone())?)
    }

    async fn post(&self, creation: &Value, status: StatusCode) -> anyhow::Result<Value> {
        let request = self
            .context
            .client
            .post(self.collection.clone())
            .json(creation);
        checked_secret_response(request.bearer_auth(&self.token).send().await?, status).await
    }

    async fn patch(
        &self,
        secret: &AgentSecretDto,
        update: &Value,
        status: StatusCode,
    ) -> anyhow::Result<Value> {
        let request = self.context.client.patch(self.by_id(secret)?).json(update);
        checked_secret_response(request.bearer_auth(&self.token).send().await?, status).await
    }

    async fn delete(
        &self,
        secret: &AgentSecretDto,
        current_revision: AgentSecretRevision,
    ) -> anyhow::Result<Value> {
        let url = self
            .context
            .base_url
            .join(&format!("/v1/agent-secret/{}", secret.id.0))?;
        let request = self
            .context
            .client
            .delete(url)
            .query(&[("current_revision", current_revision)]);
        checked_secret_response(
            request.bearer_auth(&self.token).send().await?,
            StatusCode::OK,
        )
        .await
    }
}

#[test]
#[tracing::instrument]
async fn create_agent_secret_with_value(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["foo", "bar"], Some(true));

    let result = client.create_agent_secret(&env.id.0, &creation).await?;

    assert_eq!(
        result.path,
        CanonicalAgentSecretPath(vec!["foo".to_string(), "bar".to_string()])
    );
    assert_eq!(result.secret_type, creation.secret_type);
    assert!(result.has_value);
    assert_eq!(
        read_secret_value(deps, &result).await?,
        creation.secret_value.map(ExternalSchemaValue::into_inner)
    );
    assert_eq!(result.revision, AgentSecretRevision::INITIAL);

    {
        let fetched_secret = client.get_agent_secret(&result.id.0).await?;
        assert_eq!(fetched_secret, result);
    }

    {
        let fetched_secret = client
            .get_environment_agent_secret(&env.id.0, &result.path.0)
            .await?;
        assert_eq!(fetched_secret, result);

        let other_user = deps.user().await?;
        let other_client = other_user.registry_service_client().await;
        let other_result = other_client
            .get_environment_agent_secret(&env.id.0, &result.path.0)
            .await;
        assert_api_error(&other_result, 404, error_code::AGENT_SECRET_NOT_FOUND);
    }

    {
        let all_environment_secrets = client.list_environment_agent_secrets(&env.id.0).await?;
        assert!(all_environment_secrets.values.contains(&result));
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn granted_secret_view_works_without_environment_view(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user: owner,
        client: owner_client,
        env,
        ..
    } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["foo", "bar"], Some(true));
    let secret = owner_client
        .create_agent_secret(&env.id.0, &creation)
        .await?;

    let grantee = deps.user().await?;
    let grantee_client = grantee.registry_service_client().await;

    // Before any grant the by-path lookup is not visible to the grantee.
    let before = grantee_client
        .get_environment_agent_secret(&env.id.0, &secret.path.0)
        .await;
    assert_api_error(&before, 404, error_code::AGENT_SECRET_NOT_FOUND);

    // Grant view on this ONE secret only — no environment-view permission.
    agent_secret_grant(
        &owner,
        &grantee,
        &env,
        "secret-view",
        &["view"],
        &secret.path,
    )
    .await?;

    // With only the resource grant the by-path lookup now succeeds, matching the by-id lookup.
    let fetched = grantee_client
        .get_environment_agent_secret(&env.id.0, &secret.path.0)
        .await?;
    assert_eq!(fetched, secret);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn secret_path_is_exact_when_reading(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(
        &[
            "firstPathSegment",
            "SecondPathSegment",
            "third_path_segment",
        ],
        Some(true),
    );

    let result = client.create_agent_secret(&env.id.0, &creation).await?;

    assert_eq!(
        result.path,
        CanonicalAgentSecretPath(vec![
            "firstPathSegment".to_string(),
            "SecondPathSegment".to_string(),
            "third_path_segment".to_string()
        ])
    );
    assert_eq!(result.secret_type, creation.secret_type);
    assert!(result.has_value);
    assert_eq!(
        read_secret_value(deps, &result).await?,
        creation.secret_value.map(ExternalSchemaValue::into_inner)
    );
    assert_eq!(result.revision, AgentSecretRevision::INITIAL);

    {
        let fetched_secret = client.get_agent_secret(&result.id.0).await?;
        assert_eq!(fetched_secret, result);
    }

    {
        let fetched_secret = client
            .get_environment_agent_secret(&env.id.0, &creation.path.0)
            .await?;
        assert_eq!(fetched_secret, result);
    }

    {
        let all_environment_secrets = client.list_environment_agent_secrets(&env.id.0).await?;
        assert!(all_environment_secrets.values.contains(&result));
    }

    Ok(())
}

#[test]
async fn create_agent_secret_without_value(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = AgentSecretCreation {
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        ..secret_creation(&["no", "value"], None)
    };

    let result = client.create_agent_secret(&env.id.0, &creation).await?;

    assert!(!result.has_value);
    assert_eq!(read_secret_value(deps, &result).await?, None);
    assert_eq!(result.revision, AgentSecretRevision::INITIAL);

    Ok(())
}

#[test]
async fn creating_same_path_twice_should_fail(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["dup"], Some(true));

    client.create_agent_secret(&env.id.0, &creation).await?;

    let result = client.create_agent_secret(&env.id.0, &creation).await;

    assert_api_error(&result, 409, error_code::AGENT_SECRET_ALREADY_EXISTS);

    Ok(())
}

#[test]
async fn creating_secrets_with_different_spellings_creates_distinct_secrets(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let mut ids = std::collections::HashSet::new();
    for path in ["MySecret", "mySecret", "my_secret"] {
        let creation = secret_creation(&[path], Some(true));
        let created = client.create_agent_secret(&env.id.0, &creation).await?;
        assert!(ids.insert(created.id));
        let fetched = client
            .get_environment_agent_secret(&env.id.0, &creation.path.0)
            .await?;
        assert_eq!(fetched, created);
    }
    let missing = client
        .get_environment_agent_secret(&env.id.0, &["MYSECRET".into()])
        .await;
    assert_api_error(&missing, 404, error_code::AGENT_SECRET_NOT_FOUND);
    let result = client
        .create_agent_secret(&env.id.0, &secret_creation(&["my_secret"], Some(true)))
        .await;

    assert_api_error(&result, 409, error_code::AGENT_SECRET_ALREADY_EXISTS);

    Ok(())
}

#[test]
async fn update_secret_increments_revision(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["rev"], Some(true));

    let created = client.create_agent_secret(&env.id.0, &creation).await?;

    let updated = client
        .update_agent_secret(
            &created.id.0,
            &set_value(created.revision, SchemaValue::Bool(false)),
        )
        .await?;

    assert!(updated.has_value);
    assert_eq!(
        read_secret_value(deps, &updated).await?,
        Some(SchemaValue::Bool(false))
    );
    assert!(updated.revision > created.revision);

    Ok(())
}

#[test]
async fn update_with_stale_revision_should_fail(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["stale"], Some(true));

    let created = client.create_agent_secret(&env.id.0, &creation).await?;

    client
        .update_agent_secret(
            &created.id.0,
            &set_value(created.revision, SchemaValue::Bool(false)),
        )
        .await?;

    let stale_update = client
        .update_agent_secret(
            &created.id.0,
            &set_value(created.revision, SchemaValue::Bool(true)),
        )
        .await;

    assert_api_error(&stale_update, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

#[test]
async fn unset_secret_value(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = AgentSecretCreation {
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(external(SchemaValue::String("hello".to_string()))),
        ..secret_creation(&["unset"], None)
    };

    let created = client.create_agent_secret(&env.id.0, &creation).await?;

    let updated = client
        .update_agent_secret(
            &created.id.0,
            &AgentSecretUpdate {
                destinations: None,
                current_revision: created.revision,
                secret_value: OptionalFieldUpdate::Unset,
                oauth: None,
            },
        )
        .await?;

    assert!(!updated.has_value);
    assert_eq!(read_secret_value(deps, &updated).await?, None);
    assert!(updated.revision > created.revision);

    Ok(())
}

#[test]
async fn delete_secret(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["delete"], Some(true));

    let created = client.create_agent_secret(&env.id.0, &creation).await?;

    client
        .delete_agent_secret(&created.id.0, created.revision.into())
        .await?;

    Ok(())
}

#[test]
async fn delete_with_stale_revision_should_fail(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["delete-stale"], Some(true));

    let created = client.create_agent_secret(&env.id.0, &creation).await?;

    client
        .update_agent_secret(
            &created.id.0,
            &set_value(created.revision, SchemaValue::Bool(false)),
        )
        .await?;

    let stale_delete = client
        .delete_agent_secret(&created.id.0, created.revision.into())
        .await;

    assert_api_error(&stale_delete, 409, error_code::CONCURRENT_UPDATE);

    Ok(())
}

#[test]
async fn delete_and_recreate_same_path(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["recreate"], Some(true));

    let created = client.create_agent_secret(&env.id.0, &creation).await?;
    client
        .delete_agent_secret(&created.id.0, created.revision.into())
        .await?;

    let recreated = client.create_agent_secret(&env.id.0, &creation).await?;

    assert_eq!(recreated.path, creation.path.into());
    assert_ne!(recreated.id, created.id);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_agent_secret_with_value_type_mismatch_should_fail(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = AgentSecretCreation {
        secret_value: Some(external(SchemaValue::String("not-a-bool".to_string()))),
        ..secret_creation(&["type", "creation-mismatch"], None)
    };

    let result = client.create_agent_secret(&env.id.0, &creation).await;

    assert_api_error(&result, 400, error_code::AGENT_SECRET_VALUE_TYPE_MISMATCH);

    let all = client.list_environment_agent_secrets(&env.id.0).await?;

    assert_eq!(all.values, Vec::new());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_agent_secret_with_wrong_type_should_fail(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { client, env, .. } = ManualDeployEnv::new(deps).await?;

    let creation = secret_creation(&["update", "type-mismatch"], Some(true));

    let created = client.create_agent_secret(&env.id.0, &creation).await?;

    let update = set_value(
        created.revision,
        SchemaValue::String("not-a-bool".to_string()),
    );

    let result = client.update_agent_secret(&created.id.0, &update).await;

    assert_api_error(&result, 400, error_code::AGENT_SECRET_VALUE_TYPE_MISMATCH);

    Ok(())
}

/// A secret that the REST API creates, reads, updates and deletes.
struct RestCase {
    path: &'static str,
    secret_type: SchemaType,
    value: Option<SchemaValue>,
    has_value: bool,
}

#[test]
async fn secret_rest_responses_hide_values_and_report_presence(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { user, env, .. } = ManualDeployEnv::new(deps).await?;
    let rest = SecretRest::new(deps, &user, &env).await?;

    for RestCase {
        path,
        secret_type,
        value,
        has_value,
    } in [
        RestCase {
            path: "marker",
            secret_type: SchemaType::string(),
            value: Some(SchemaValue::String(SECRET_MARKERS[0].into())),
            has_value: true,
        },
        RestCase {
            path: "false",
            secret_type: SchemaType::bool(),
            value: Some(SchemaValue::Bool(false)),
            has_value: true,
        },
        RestCase {
            path: "empty",
            secret_type: SchemaType::string(),
            value: Some(SchemaValue::String(String::new())),
            has_value: true,
        },
        RestCase {
            path: "optional",
            secret_type: SchemaType::option(SchemaType::string()),
            value: Some(SchemaValue::Option { inner: None }),
            has_value: true,
        },
        RestCase {
            path: "absent",
            secret_type: SchemaType::string(),
            value: None,
            has_value: false,
        },
    ] {
        let body = rest
            .post(
                &json!({"path": [path], "secretType": SchemaGraph::anonymous(secret_type),
                "secretValue": value.clone().map(external)}),
                StatusCode::OK,
            )
            .await?;
        assert_eq!(body["hasValue"], json!(has_value));
        assert_eq!(body["destinations"], json!([]));
        let created: AgentSecretDto = serde_json::from_value(body)?;
        assert_eq!(created.has_value, has_value);
        assert_eq!(read_secret_value(deps, &created).await?, value);
        for body in [rest.get(&created).await?, rest.get_by_path(path).await?] {
            let fetched: AgentSecretDto = serde_json::from_value(body)?;
            assert_eq!(fetched, created);
        }
        assert!(rest.list().await?.contains(&created));

        let replacement = (path == "marker").then(|| SchemaValue::String(SECRET_MARKERS[1].into()));
        let value_update = match &replacement {
            Some(value) => json!({"op": "set", "value": external(value.clone())}),
            None => json!({"op": "unset"}),
        };
        let body = rest
            .patch(
                &created,
                &json!({"currentRevision": created.revision, "secretValue": value_update}),
                StatusCode::OK,
            )
            .await?;
        let updated: AgentSecretDto = serde_json::from_value(body)?;
        assert_eq!(updated.has_value, replacement.is_some());
        assert_eq!(read_secret_value(deps, &updated).await?, replacement);
        let body = rest.delete(&created, updated.revision).await?;
        let deleted: AgentSecretDto = serde_json::from_value(body)?;
        assert_eq!(deleted.id, created.id);
        assert!(!deleted.has_value);
        assert!(deleted.destinations.is_empty());
    }
    Ok(())
}

/// An accepted update of the destinations, the value, or both. `None` leaves the field out.
struct UpdateCase {
    destinations: Option<Value>,
    value: Option<SchemaValue>,
}

/// An update that the registry rejects with `status`.
struct RejectedUpdate {
    update: Value,
    status: StatusCode,
    invalid_destination: bool,
}

/// A creation of a secret at `path` that the registry rejects.
struct RejectedCreation {
    path: &'static str,
    destinations: Value,
    invalid_destination: bool,
}

/// Creates the `destinations` secret with two destinations, and checks that both reads return
/// them sorted.
async fn create_with_destinations(
    rest: &SecretRest,
    original: &SchemaValue,
) -> anyhow::Result<AgentSecretDto> {
    let initial_destinations = json!(["https://api.example.com", "https://*.example.org"]);
    let body = rest
        .post(
            &json!({"path": ["destinations"], "secretType": SchemaGraph::anonymous(SchemaType::string()),
            "secretValue": external(original.clone()), "destinations": initial_destinations}),
            StatusCode::OK,
        )
        .await?;
    assert_eq!(
        body["destinations"],
        json!(["https://*.example.org", "https://api.example.com"])
    );
    let created: AgentSecretDto = serde_json::from_value(body)?;
    for body in [
        rest.get(&created).await?,
        rest.get_by_path("destinations").await?,
    ] {
        let fetched: AgentSecretDto = serde_json::from_value(body)?;
        assert_eq!(fetched, created);
    }
    Ok(created)
}

/// Applies a destination-only, a combined, a value-only and an emptying update. Each one takes
/// the next revision, and keeps the fields it leaves out.
async fn apply_accepted_updates(
    deps: &EnvBasedTestDependencies,
    rest: &SecretRest,
    mut current: AgentSecretDto,
    original: &SchemaValue,
    replacement: &SchemaValue,
) -> anyhow::Result<AgentSecretDto> {
    for UpdateCase {
        destinations,
        value,
    } in [
        UpdateCase {
            destinations: Some(json!(["https://destination-only.example.com"])),
            value: None,
        },
        UpdateCase {
            destinations: Some(json!([
                "https://combined.example.com",
                "https://*.combined.example.org"
            ])),
            value: Some(replacement.clone()),
        },
        UpdateCase {
            destinations: None,
            value: Some(original.clone()),
        },
        UpdateCase {
            destinations: Some(json!([])),
            value: None,
        },
    ] {
        let mut update = json!({"currentRevision": current.revision});
        if let Some(destinations) = &destinations {
            update["destinations"] = destinations.clone();
        }
        if let Some(value) = &value {
            update["secretValue"] = json!({"op": "set", "value": external(value.clone())});
        }
        let body = rest.patch(&current, &update, StatusCode::OK).await?;
        let mut expected_destinations: Vec<String> = match destinations {
            Some(destinations) => serde_json::from_value(destinations)?,
            None => current.destinations.clone(),
        };
        expected_destinations.sort();
        assert_eq!(body["destinations"], json!(expected_destinations));
        let updated: AgentSecretDto = serde_json::from_value(body)?;
        assert_eq!(updated.revision, current.revision.next()?);
        assert!(updated.has_value);
        assert_eq!(
            read_secret_value(deps, &updated).await?,
            Some(value.unwrap_or(original.clone()))
        );
        current = updated;
        let mut repeated = current.destinations.clone();
        repeated.reverse();
        repeated.extend(current.destinations.first().cloned());
        let same = rest
            .patch(
                &current,
                &json!({"currentRevision": current.revision, "destinations": repeated}),
                StatusCode::OK,
            )
            .await?;
        let same: AgentSecretDto = serde_json::from_value(same)?;
        assert_eq!(same, current);
    }
    Ok(current)
}

/// Updates with an invalid destination, a mistyped value or a stale revision fail, and leave the
/// destinations and the value of `current` unchanged.
async fn rejected_updates_leave_secret_unchanged(
    deps: &EnvBasedTestDependencies,
    rest: &SecretRest,
    current: &AgentSecretDto,
    stale_revision: AgentSecretRevision,
    original: &SchemaValue,
    replacement: &SchemaValue,
) -> anyhow::Result<()> {
    let destination_update = |rejected: &str| RejectedUpdate {
        update: json!({"currentRevision": current.revision, "destinations": ["https://valid.example.com", rejected],
        "secretValue": {"op": "set", "value": external(replacement.clone())}}),
        status: StatusCode::BAD_REQUEST,
        invalid_destination: true,
    };
    for RejectedUpdate {
        update,
        status,
        invalid_destination,
    } in [
        destination_update(REJECTED_DESTINATIONS[0]),
        destination_update(REJECTED_DESTINATIONS[1]),
        destination_update(REJECTED_DESTINATIONS[2]),
        RejectedUpdate {
            update: json!({"currentRevision": current.revision, "destinations": ["https://rejected.example.com"],
            "secretValue": {"op": "set", "value": external(SchemaValue::List { elements: vec![original.clone()] })}}),
            status: StatusCode::BAD_REQUEST,
            invalid_destination: false,
        },
        RejectedUpdate {
            update: json!({"currentRevision": stale_revision, "destinations": ["https://stale.example.com"],
            "secretValue": {"op": "set", "value": external(replacement.clone())}}),
            status: StatusCode::CONFLICT,
            invalid_destination: false,
        },
        RejectedUpdate {
            update: json!({"currentRevision": stale_revision, "destinations": current.destinations}),
            status: StatusCode::CONFLICT,
            invalid_destination: false,
        },
    ] {
        let error = rest.patch(current, &update, status).await?;
        if invalid_destination {
            assert_invalid_destination_at(&error, 2);
        }
        let fetched: AgentSecretDto = serde_json::from_value(rest.get(current).await?)?;
        assert_eq!(&fetched, current);
        assert_eq!(
            read_secret_value(deps, &fetched).await?,
            Some(original.clone())
        );
    }
    Ok(())
}

/// Creations with an invalid destination or a mistyped value fail, and the environment keeps
/// only `current`.
async fn rejected_creations_store_nothing(
    rest: &SecretRest,
    current: AgentSecretDto,
    original: &SchemaValue,
) -> anyhow::Result<()> {
    let destination_creation = |path, rejected: &str| RejectedCreation {
        path,
        destinations: json!(["https://valid.example.com", rejected]),
        invalid_destination: true,
    };
    for RejectedCreation {
        path,
        destinations,
        invalid_destination,
    } in [
        destination_creation("invalid-destination", REJECTED_DESTINATIONS[0]),
        destination_creation("invalid-query-destination", REJECTED_DESTINATIONS[1]),
        destination_creation("invalid-userinfo-destination", REJECTED_DESTINATIONS[2]),
        RejectedCreation {
            path: "invalid-value",
            destinations: json!(["https://valid.example.com"]),
            invalid_destination: false,
        },
    ] {
        let secret_type = if invalid_destination {
            SchemaType::string()
        } else {
            SchemaType::bool()
        };
        let error = rest
            .post(
                &json!({"path": [path], "secretType": SchemaGraph::anonymous(secret_type),
                "secretValue": external(original.clone()), "destinations": destinations}),
                StatusCode::BAD_REQUEST,
            )
            .await?;
        if invalid_destination {
            assert_invalid_destination_at(&error, 2);
        }
    }
    assert_eq!(rest.list().await?, vec![current]);
    Ok(())
}

#[test]
async fn secret_destinations_roundtrip_and_updates_are_atomic(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv { user, env, .. } = ManualDeployEnv::new(deps).await?;
    let rest = SecretRest::new(deps, &user, &env).await?;
    let original = SchemaValue::String(SECRET_MARKERS[0].into());
    let replacement = SchemaValue::String(SECRET_MARKERS[1].into());

    let created = create_with_destinations(&rest, &original).await?;
    let stale_revision = created.revision;
    let current = apply_accepted_updates(deps, &rest, created, &original, &replacement).await?;
    rejected_updates_leave_secret_unchanged(
        deps,
        &rest,
        &current,
        stale_revision,
        &original,
        &replacement,
    )
    .await?;
    rejected_creations_store_nothing(&rest, current, &original).await
}

/// A grant of `verbs` on one secret, and the status of the grantee's updates under it.
struct GrantCase {
    name: &'static str,
    verbs: &'static [&'static str],
    status: StatusCode,
}

#[test]
async fn secret_destination_updates_require_view_and_update(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user: owner, env, ..
    } = ManualDeployEnv::new(deps).await?;
    let owner_rest = SecretRest::new(deps, &owner, &env).await?;
    let original = SchemaValue::String(SECRET_MARKERS[0].into());
    let body = owner_rest
        .post(
            &json!({"path": ["permissions"], "secretType": SchemaGraph::anonymous(SchemaType::string()),
            "secretValue": external(original.clone()), "destinations": ["https://original.example.com"]}),
            StatusCode::OK,
        )
        .await?;
    let mut current: AgentSecretDto = serde_json::from_value(body)?;

    for GrantCase {
        name,
        verbs,
        status,
    } in [
        GrantCase {
            name: "view-only",
            verbs: &["view"],
            status: StatusCode::FORBIDDEN,
        },
        GrantCase {
            name: "view-create",
            verbs: &["view", "create"],
            status: StatusCode::FORBIDDEN,
        },
        GrantCase {
            name: "update-only",
            verbs: &["update"],
            status: StatusCode::NOT_FOUND,
        },
        GrantCase {
            name: "view-update",
            verbs: &["view", "update"],
            status: StatusCode::OK,
        },
    ] {
        let grantee = deps.user().await?;
        agent_secret_grant(&owner, &grantee, &env, name, verbs, &current.path).await?;
        let grantee_rest = SecretRest::new(deps, &grantee, &env).await?;
        if verbs.contains(&"view") {
            let body = grantee_rest.get(&current).await?;
            assert_eq!(
                body["destinations"],
                serde_json::to_value(&current.destinations)?
            );
            let viewed: AgentSecretDto = serde_json::from_value(body)?;
            assert_eq!(viewed, current);
        }
        for change_value in [false, true] {
            let destinations = if change_value {
                json!(["https://combined-grant.example.com"])
            } else {
                json!(["https://destination-grant.example.com"])
            };
            let mut update =
                json!({"currentRevision": current.revision, "destinations": destinations});
            if change_value {
                update["secretValue"] = json!({"op": "set", "value": external(SchemaValue::String(SECRET_MARKERS[1].into()))});
            }
            let body = grantee_rest.patch(&current, &update, status).await?;
            if status == StatusCode::OK {
                assert_eq!(body["destinations"], destinations);
                let updated: AgentSecretDto = serde_json::from_value(body)?;
                assert_eq!(updated.revision, current.revision.next()?);
                current = updated;
            }
            let fetched: AgentSecretDto = serde_json::from_value(owner_rest.get(&current).await?)?;
            assert_eq!(fetched, current);
            let expected_value = if status == StatusCode::OK && change_value {
                SchemaValue::String(SECRET_MARKERS[1].into())
            } else {
                original.clone()
            };
            assert_eq!(
                read_secret_value(deps, &fetched).await?,
                Some(expected_value)
            );
        }
    }
    Ok(())
}
