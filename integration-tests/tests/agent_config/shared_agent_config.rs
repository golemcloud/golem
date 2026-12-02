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

use super::TestContext;
use crate::Tracing;
use anyhow::anyhow;
use assert2::let_assert;
use golem_client::api::{AgentError, RegistryServiceClient};
use golem_client::model::{AgentSecretCreation, AgentSecretUpdate};
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::deployment::DeploymentAgentSecretDefault;
use golem_common::model::oplog::payload::HostResponseSecretRevealed;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::model::{AgentStatus, PromiseId};
use golem_common::schema::{ExternalSchemaValue, FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use pretty_assertions::assert_eq;
use pretty_assertions::assert_matches;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("ts")]
    Arc<dyn TestContext>
);
inherit_test_dep!(
    #[tagged_as("rust")]
    Arc<dyn TestContext>
);

define_matrix_dimension!(lang: Arc<dyn TestContext> -> "ts", "rust");

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn one_held_secret_observes_registry_rotation_and_replays_both_revisions(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("rust")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;
    let client = deps.registry_service().client(&user.token).await;
    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;
    let path = vec!["secretPath".to_string()];
    user.deploy_environment_with(env.id, |deployment| {
        deployment.agent_secret_defaults = vec![DeploymentAgentSecretDefault {
            path: AgentSecretPath(path.clone()),
            secret_value: json!("registry-before-rotation"),
        }];
    })
    .await?;
    let agent = agent_key!("SecretHandleAgent", "registry-rotation");
    let worker = user.start_agent(&component.id, agent.clone()).await?;
    let release = user
        .invoke_and_await_agent(
            &component,
            &agent,
            "disguise_cancellation_promise",
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected rotation gate"))?;
    let release = PromiseId::from_value(&release).map_err(|error| anyhow!("{error}"))?;
    let invocation = {
        let user = user.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        tokio::spawn(async move {
            user.invoke_and_await_agent(
                &component,
                &agent,
                "reveal_across_rotation",
                data_value!(release),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let history = user.get_oplog(&worker, OplogIndex::INITIAL).await?;
            if history.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end
                    .response
                    .as_ref()
                    .and_then(|response| {
                        HostResponseSecretRevealed::from_value(response.value()).ok()
                    })
                    .is_some_and(|response| response.result.is_ok()),
                _ => false,
            }) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    user.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;
    let secrets = client.list_environment_agent_secrets(&env.id.0).await?;
    let secret = secrets
        .values
        .iter()
        .find(|secret| secret.path.0 == path)
        .expect("environment secret");
    client
        .update_agent_secret(
            &secret.id.0,
            &AgentSecretUpdate {
                destinations: None,
                current_revision: secret.revision,
                secret_value: OptionalFieldUpdate::Set(
                    ExternalSchemaValue::try_from(SchemaValue::String(
                        "registry-after-rotation".into(),
                    ))
                    .map_err(anyhow::Error::msg)?,
                ),
            },
        )
        .await?;
    // Reconstruct while the invocation still holds its handle. Its first reveal
    // must replay historically; its second reveal must select the new revision.
    user.simulated_crash(&worker).await?;
    user.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;
    user.complete_promise(&worker.environment_id, &release, vec![1])
        .await?;
    let result = invocation
        .await??
        .into_return_value()
        .ok_or_else(|| anyhow!("expected rotation result"))?;
    let result =
        Vec::<Result<String, String>>::from_value(&result).map_err(|error| anyhow!("{error}"))?;
    assert_eq!(
        result,
        vec![
            Ok("registry-before-rotation".into()),
            Ok("registry-after-rotation".into())
        ]
    );
    user.simulated_crash(&worker).await?;
    let fresh = user
        .invoke_and_await_agent(&component, &agent, "reveal_secret_result", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected current secret"))?;
    assert_eq!(
        Result::<String, String>::from_value(&fresh).map_err(|error| anyhow!("{error}"))?,
        Ok("registry-after-rotation".into())
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_secret_created_from_default(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = vec![
            DeploymentAgentSecretDefault {
                path: AgentSecretPath(vec!["secret".into()]),
                secret_value: json!("foo"),
            },
            DeploymentAgentSecretDefault {
                path: AgentSecretPath(vec![ctx.case_config_path_segment("complex-secret")]),
                secret_value: json!({
                    "foo": "foo",
                    "bar": 1,
                }),
            },
        ];
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let response = user
        .invoke_and_await_agent(
            &component,
            &agent_id,
            ctx.agent_method_name(),
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let_assert!(SchemaValue::String(config) = response);

    let parsed: serde_json::Value = serde_json::from_str(&config)?;

    assert_eq!(
        parsed,
        json!({
            "secret": "foo",
            "complexSecret": {
                "foo": "foo",
                "bar": 1,
            }
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_secret_updated_from_default(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;
    let client = deps.registry_service().client(&user.token).await;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    client
        .create_agent_secret(
            &env.id.0,
            &AgentSecretCreation {
                destinations: Vec::new(),
                path: AgentSecretPath(vec!["secret".into()]),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: None,
            },
        )
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = vec![
            DeploymentAgentSecretDefault {
                path: AgentSecretPath(vec!["secret".into()]),
                secret_value: json!("foo"),
            },
            DeploymentAgentSecretDefault {
                path: AgentSecretPath(vec![ctx.case_config_path_segment("complex-secret")]),
                secret_value: json!({
                    "foo": "foo",
                    "bar": 1,
                }),
            },
        ];
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let response = user
        .invoke_and_await_agent(
            &component,
            &agent_id,
            ctx.agent_method_name(),
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let_assert!(SchemaValue::String(config) = response);

    let parsed: serde_json::Value = serde_json::from_str(&config)?;

    assert_eq!(
        parsed,
        json!({
            "secret": "foo",
            "complexSecret": {
                "foo": "foo",
                "bar": 1,
            }
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_fails_on_missing_environment_secret_value(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    user.deploy_environment(env.id).await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    let response = user
        .try_start_agent(&component.id, agent_id.clone())
        .await?;

    assert_matches!(
        response,
        Err(golem_client::Error::Item(AgentError::Error400(_)))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_secret_with_different_casing(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = vec![DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec!["secret_path".into()]),
            secret_value: json!("foo"),
        }];
    })
    .await?;

    let agent_id = agent_key!("LocalCasingSharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let response = user
        .invoke_and_await_agent(
            &component,
            &agent_id,
            ctx.agent_method_name(),
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let_assert!(SchemaValue::String(config) = response);

    let parsed: serde_json::Value = serde_json::from_str(&config)?;

    assert_eq!(
        parsed,
        json!({
            "secretPath": "foo"
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_secret_with_mixed_case_path(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?.with_auto_deploy(false);
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = vec![DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec!["SecretPath".into()]),
            secret_value: json!("foo"),
        }];
    })
    .await?;

    let agent_id = agent_key!("LocalCasingSharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let response = user
        .invoke_and_await_agent(
            &component,
            &agent_id,
            ctx.agent_method_name(),
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let_assert!(SchemaValue::String(config) = response);

    let parsed: serde_json::Value = serde_json::from_str(&config)?;

    assert_eq!(
        parsed,
        json!({
            "secretPath": "foo"
        })
    );

    Ok(())
}
