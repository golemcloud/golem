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
use golem_client::Error;
use golem_client::api::RegistryServiceDeployEnvironmentError;
use golem_common::agent_key;
use golem_common::model::api::error_code;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, deployment_from_plan};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{ManualDeployEnv, config_entry};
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

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn rpc_provided_config_overrides_defaults(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .with_required_static_config(&["LocalConfigAgent", "RpcLocalConfigAgent"])
        .with_agent_config(
            "LocalConfigAgent",
            ctx.local_config(json!({
                "foo": 1,
                "bar": "bar",
                "nested": { "a": true, "b": [1, 2] },
                "aliasedNested": { "c": 3 }
            })),
        )
        .with_agent_config(
            "RpcLocalConfigAgent",
            vec![config_entry(&["foo"], json!(2))],
        )
        .store()
        .await?;

    let agent_id = agent_key!("RpcLocalConfigAgent", "test-agent");
    user.start_agent(&component.id, agent_id.clone()).await?;

    let parsed_agent_config = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed_agent_config,
        json!({
            "foo": 2,
            "bar": "bar",
            "nested": {
                "a": true,
                "b": [1, 2]
            },
            "aliasedNested": {
                "c": 3
            }
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn deployment_rejects_missing_required_rpc_callee_config(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let test = ManualDeployEnv::new(deps).await?;
    test.user
        .component(&test.env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .with_required_static_config(&["LocalConfigAgent", "RpcLocalConfigAgent"])
        .with_agent_config(
            "LocalConfigAgent",
            ctx.local_config(json!({
                "bar": "bar",
                "nested": { "a": true, "b": [1, 2] },
                "aliasedNested": { "c": 3 }
            })),
        )
        .with_agent_config(
            "RpcLocalConfigAgent",
            vec![config_entry(&["foo"], json!(2))],
        )
        .store()
        .await?;

    let plan = test.plan().await?;
    let mut deployment = deployment_from_plan(&plan, "0.0.1");
    deployment.agent_secret_defaults = default_secrets(ctx, json!("fixture"));
    let result = test.deploy(&deployment).await;
    assert_api_error(&result, 400, error_code::deployment_validation::FAILED);
    let Err(Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) = result else {
        unreachable!("assert_api_error checked the deployment error");
    };
    assert_eq!(
        body.errors,
        vec![format!(
            "DEPLOYMENT_VALIDATION_FAILED: Invalid static config in component {} for agent LocalConfigAgent: missing required static config 'foo'",
            ctx.test_component_name()
        )]
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn rpc_does_not_override_values_of_existing_agent(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .with_required_static_config(&["LocalConfigAgent", "RpcLocalConfigAgent"])
        .with_agent_config(
            "LocalConfigAgent",
            ctx.local_config(json!({
                "foo": 1,
                "bar": "bar",
                "nested": { "a": true, "b": [1, 2] },
                "aliasedNested": { "c": 3 }
            })),
        )
        .with_agent_config(
            "RpcLocalConfigAgent",
            vec![config_entry(&["foo"], json!(2))],
        )
        .store()
        .await?;

    user.start_agent(&component.id, agent_key!("LocalConfigAgent", "test-agent"))
        .await?;

    let agent_id = agent_key!("RpcLocalConfigAgent", "test-agent");
    user.start_agent(&component.id, agent_id.clone()).await?;

    let parsed_agent_config = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed_agent_config,
        json!({
            "foo": 1,
            "bar": "bar",
            "nested": {
                "a": true,
                "b": [1, 2]
            },
            "aliasedNested": {
                "c": 3
            }
        })
    );

    Ok(())
}
