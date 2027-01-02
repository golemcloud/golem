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

use super::context::{TestContext, default_secrets, echoed_config};
use crate::Tracing;
use golem_client::api::RegistryServiceClient;
use golem_client::model::{AgentSecretCreation, AgentSecretUpdate};
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::api::error_code;
use golem_common::model::oplog::PublicOplogEntry;
use golem_common::model::oplog::payload::HostResponseSecretRevealed;
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::model::{AgentStatus, PromiseId};
use golem_common::schema::{FromSchema, IntoSchema, SchemaGraph, SchemaType};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::{
    SETTLE_TIMEOUT, TestDsl, TestDslExtended, deployment_from_plan, within,
};
use golem_test_framework::oplog::OplogView;
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::ManualDeployEnv;
use integration_tests::secrets::external;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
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

/// The value that the deployment gives the secret before the registry rotates it.
const SECRET_BEFORE_ROTATION: &str = "registry-before-rotation";
/// The value of the secret's revision that the registry rotation creates.
const SECRET_AFTER_ROTATION: &str = "registry-after-rotation";

/// Whether `entry` is the `End` of a reveal that returned a secret value.
fn is_successful_reveal(entry: &PublicOplogEntry) -> bool {
    match entry {
        PublicOplogEntry::End(end) => end
            .response
            .as_ref()
            .and_then(|response| HostResponseSecretRevealed::from_value(response.value()).ok())
            .is_some_and(|response| response.result.is_ok()),
        _ => false,
    }
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn one_held_secret_observes_registry_rotation_and_replays_both_revisions(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("rust")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;
    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;
    let path = vec![ctx.case_config_path_segment("secret-path")];
    user.deploy_environment_with(env.id, |deployment| {
        deployment.agent_secret_defaults = default_secrets(ctx, json!("fixture"));
        deployment
            .agent_secret_defaults
            .last_mut()
            .unwrap()
            .secret_value = json!(SECRET_BEFORE_ROTATION);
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
        .into_typed::<PromiseId>()?;

    // The invocation reveals the held secret once, then waits on `release` before it reveals the
    // secret again.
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
    // `within` also bounds an oplog read that hangs.
    within(
        SETTLE_TIMEOUT,
        "the first reveal of the held secret",
        user.wait_for_oplog(
            &worker,
            SETTLE_TIMEOUT,
            "the first reveal of the held secret",
            |oplog| oplog.first_index_of(is_successful_reveal).is_some(),
        ),
    )
    .await??;
    user.wait_for_status(&worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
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
                secret_value: OptionalFieldUpdate::Set(external(
                    SECRET_AFTER_ROTATION.to_string().to_value(),
                )),
                oauth: None,
            },
        )
        .await?;
    // Reconstruct while the invocation still holds its handle. Its first reveal
    // must replay historically; its second reveal must select the new revision.
    user.simulated_crash(&worker).await?;
    user.wait_for_status(&worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    user.complete_promise(&worker.environment_id, &release, vec![1])
        .await?;
    let revealed = invocation
        .await??
        .into_typed::<Vec<Result<String, String>>>()?;

    // The held handle replays the revision it revealed first and selects the rotated revision
    // for its second reveal.
    assert_eq!(
        revealed,
        vec![
            Ok(SECRET_BEFORE_ROTATION.to_string()),
            Ok(SECRET_AFTER_ROTATION.to_string())
        ]
    );

    user.simulated_crash(&worker).await?;
    let fresh = user
        .invoke_and_await_agent(&component, &agent, "reveal_secret_result", data_value!())
        .await?
        .into_typed::<Result<String, String>>()?;

    // A fresh reveal after another reconstruction reads the rotated revision.
    assert_eq!(fresh, Ok(SECRET_AFTER_ROTATION.to_string()));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_secret_created_from_default(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let ManualDeployEnv { user, env, .. } = ManualDeployEnv::new(deps).await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = default_secrets(ctx, json!("foo"));
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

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
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;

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
                oauth: None,
            },
        )
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = default_secrets(ctx, json!("foo"));
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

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
    let ManualDeployEnv {
        user, client, env, ..
    } = ManualDeployEnv::new(deps).await?;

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
                oauth: None,
            },
        )
        .await?;
    user.deploy_environment_with(env.id, |d| {
        let mut defaults = default_secrets(ctx, json!("not applied"));
        defaults.remove(0);
        d.agent_secret_defaults = defaults;
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    let response = user
        .try_start_agent(&component.id, agent_id.clone())
        .await?;

    assert_api_error(&response, 400, error_code::VALIDATION_ERROR);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_secret_at_exact_declared_path(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let ManualDeployEnv { user, env, .. } = ManualDeployEnv::new(deps).await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = default_secrets(ctx, json!("other"));
    })
    .await?;

    let agent_id = agent_key!("LocalCasingSharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed,
        json!({
            "secretPath": "fixture"
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn deploy_rejects_default_with_different_casing(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let fixture = ManualDeployEnv::new(deps).await?;

    fixture
        .user
        .component(&fixture.env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .store()
        .await?;

    let plan = fixture.plan().await?;
    let mut request = deployment_from_plan(&plan, "0.0.1");
    request.agent_secret_defaults = default_secrets(ctx, json!("other"));
    request.agent_secret_defaults.last_mut().unwrap().path =
        AgentSecretPath(vec!["SecretPath".into()]);
    let result = fixture.deploy(&request).await;
    assert_api_error(&result, 400, error_code::deployment_validation::FAILED);

    Ok(())
}
