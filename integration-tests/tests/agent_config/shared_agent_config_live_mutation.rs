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
use anyhow::anyhow;
use assert2::let_assert;
use golem_client::api::{AgentError, RegistryServiceClient, RegistryServiceClientLive};
use golem_client::model::{AgentSecretCreation, AgentSecretDto, AgentSecretUpdate};
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::api::error_code;
use golem_common::model::deployment::DeploymentAgentSecretDefault;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::model::{AgentStatus, OplogIndex, PromiseId};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use golem_test_framework::oplog::OplogView;
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::ManualDeployEnv;
use integration_tests::secrets::external;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};

/// How long the pinned-secret agent takes to suspend on its replay gate.
const PINNED_GATE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the held-secret agent takes to reach and suspend on each of its replay gates.
const HELD_GATE_TIMEOUT: Duration = Duration::from_secs(30);
const PROMISE_WAIT_FUNCTION: &str = "golem::api::get_promise_result";
const SECRET_REVEAL_FUNCTION: &str = "golem::secrets::reveal::reveal";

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
async fn agent_reads_updated_environment_secret(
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

    let secret = find_secret(&client, &env.id, &["secret"]).await?;

    set_secret_string(&client, &secret, "bar").await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed,
        json!({
            "secret": "bar",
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
async fn repeated_secret_reveal_invocation_replays_pinned_original_value(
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

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = default_secrets(ctx, json!("foo"));
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent-pinned-secret");
    let worker = user.start_agent(&component.id, agent_id.clone()).await?;

    let promise_id_value = user
        .invoke_and_await_agent(
            &component,
            &agent_id,
            ctx.create_replay_gate_method_name(),
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected replay gate promise id"))?;
    let promise_id =
        <PromiseId as FromSchema>::from_value(&promise_id_value).map_err(|e| anyhow!("{e}"))?;

    let invocation = {
        let user = user.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let promise_id = promise_id.clone();
        let method_name = ctx
            .reveal_secret_then_await_replay_gate_method_name()
            .to_string();

        tokio::spawn(async move {
            user.invoke_and_await_agent(
                &component,
                &agent_id,
                &method_name,
                data_value!(promise_id),
            )
            .await
        })
    };

    user.wait_for_status(&worker, AgentStatus::Suspended, PINNED_GATE_TIMEOUT)
        .await?;

    let secret = find_secret(&client, &env.id, &["secret"]).await?;

    set_secret_string(&client, &secret, "bar").await?;

    user.simulated_crash(&worker).await?;
    user.wait_for_status(&worker, AgentStatus::Suspended, PINNED_GATE_TIMEOUT)
        .await?;
    user.complete_promise(&worker.environment_id, &promise_id, b"resume".to_vec())
        .await?;

    let replayed = invocation
        .await??
        .into_return_value()
        .ok_or_else(|| anyhow!("expected replayed return value"))?;
    assert_eq!(replayed, SchemaValue::String("foo".to_string()));

    let fresh = echoed_config(&user, &component, &agent_id, ctx).await?;
    assert_eq!(fresh["secret"], json!("bar"));

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn held_secret_reveal_after_delete_replays_value_and_version_not_found(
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
    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = default_secrets(ctx, json!("before-delete"));
    })
    .await?;
    let secret = find_secret(&client, &env.id, &["secret"]).await?;
    let agent_id = agent_key!("SharedConfigAgent", "held-secret-delete");
    let worker = user.start_agent(&component.id, agent_id.clone()).await?;
    let mut gates = Vec::new();
    for _ in 0..2 {
        let value = user
            .invoke_and_await_agent(
                &component,
                &agent_id,
                ctx.create_replay_gate_method_name(),
                data_value!(),
            )
            .await?
            .into_return_value()
            .ok_or_else(|| anyhow!("expected replay gate promise id"))?;
        gates.push(PromiseId::from_value(&value).map_err(|error| anyhow!("{error}"))?);
    }
    let invocation = {
        let user = user.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let gates = gates.clone();
        let method = ctx
            .reveal_held_secret_across_replay_gates_method_name()
            .to_string();
        tokio::spawn(async move {
            user.invoke_and_await_agent(
                &component,
                &agent_id,
                &method,
                data_value!(gates[0].clone(), gates[1].clone()),
            )
            .await
        })
    };
    user.wait_for_status(&worker, AgentStatus::Suspended, HELD_GATE_TIMEOUT)
        .await?;
    client
        .delete_agent_secret(&secret.id.0, secret.revision.into())
        .await?;
    user.complete_promise(&worker.environment_id, &gates[0], b"deleted".to_vec())
        .await?;

    // Wait for the second gate, not a stale Suspended status from the first gate.
    user.wait_for_oplog(
        &worker,
        HELD_GATE_TIMEOUT,
        "the agent to wait on the second replay gate",
        |oplog| oplog.starts_of(PROMISE_WAIT_FUNCTION).len() == 2,
    )
    .await?;
    user.wait_for_status(&worker, AgentStatus::Suspended, HELD_GATE_TIMEOUT)
        .await?;
    user.simulated_crash(&worker).await?;
    user.wait_for_status(&worker, AgentStatus::Suspended, HELD_GATE_TIMEOUT)
        .await?;
    user.complete_promise(&worker.environment_id, &gates[1], b"replayed".to_vec())
        .await?;
    let replayed = invocation
        .await??
        .into_return_value()
        .ok_or_else(|| anyhow!("expected replayed result"))?;
    let_assert!(SchemaValue::String(replayed) = replayed);
    let replayed: serde_json::Value = serde_json::from_str(&replayed)?;
    assert_eq!(
        replayed,
        json!({
            "before": "before-delete",
            "error": "version-not-found",
            "version": secret.revision.get().to_be_bytes(),
        })
    );
    let entries = user.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(entries.starts_of(SECRET_REVEAL_FUNCTION).len(), 2);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_fails_on_deleted_environment_secret(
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

    let secret = find_secret(&client, &env.id, &["secret"]).await?;

    client
        .delete_agent_secret(&secret.id.0, secret.revision.into())
        .await?;

    let response = user
        .invoke_and_await_agent(
            &component,
            &agent_id,
            ctx.agent_method_name(),
            data_value!(),
        )
        .await;

    let Err(error) = response else {
        panic!("expected failed request")
    };

    let result: Result<(), golem_client::Error<AgentError>> = Err(error.downcast().unwrap());

    assert_api_error(&result, 500, error_code::INTERNAL_AGENT_EXECUTION_FAILED);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn agent_reads_recreated_environment_secret(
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

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = default_secrets(ctx, json!("foo"));
    })
    .await?;

    let agent_id = agent_key!("SharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let secret = find_secret(&client, &env.id, &["secret"]).await?;

    client
        .delete_agent_secret(&secret.id.0, secret.revision.into())
        .await?;

    client
        .create_agent_secret(
            &env.id.0,
            &AgentSecretCreation {
                destinations: Vec::new(),
                path: AgentSecretPath(vec!["secret".to_string()]),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(external(SchemaValue::String("bar".to_string()))),
            },
        )
        .await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed,
        json!({
            "secret": "bar",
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
async fn agent_reads_secret_after_canonicalized_update(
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

    user.deploy_environment_with(env.id, |d| {
        d.agent_secret_defaults = vec![DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec!["secret_path".to_string()]),
            secret_value: json!("foo"),
        }];
    })
    .await?;

    let agent_id = agent_key!("LocalCasingSharedConfigAgent", "test-agent");

    user.start_agent(&component.id, agent_id.clone()).await?;

    let secret = find_secret(&client, &env.id, &["secretPath"]).await?;

    set_secret_string(&client, &secret, "bar").await?;

    // There is a race here between the updated agent secret becoming visible and the invocation,
    // so poll until we see the new value
    let parsed_config = loop {
        let config = echoed_config(&user, &component, &agent_id, ctx).await?;
        if config.to_string().contains("bar") {
            break config;
        }
    };

    assert_eq!(
        parsed_config,
        json!({
            "secretPath": "bar"
        })
    );

    Ok(())
}

/// The environment's agent secret at `path`.
pub async fn find_secret(
    client: &RegistryServiceClientLive,
    env: &EnvironmentId,
    path: &[&str],
) -> anyhow::Result<AgentSecretDto> {
    client
        .list_environment_agent_secrets(&env.0)
        .await?
        .values
        .into_iter()
        .find(|secret| secret.path.0 == path)
        .ok_or_else(|| anyhow!("no agent secret at {path:?}"))
}

/// Sets the string value of `secret`, based on its current revision.
pub async fn set_secret_string(
    client: &RegistryServiceClientLive,
    secret: &AgentSecretDto,
    value: &str,
) -> anyhow::Result<()> {
    client
        .update_agent_secret(
            &secret.id.0,
            &AgentSecretUpdate {
                destinations: None,
                current_revision: secret.revision,
                secret_value: OptionalFieldUpdate::Set(external(SchemaValue::String(
                    value.to_string(),
                ))),
            },
        )
        .await?;
    Ok(())
}
