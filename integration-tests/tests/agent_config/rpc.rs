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

use super::context::{TestContext, echoed_config};
use crate::Tracing;
use golem_common::agent_key;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::registry::config_entry;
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
        .with_agent_config(
            "LocalConfigAgent",
            vec![
                config_entry(&["foo"], json!(1)),
                config_entry(&["bar"], json!("bar")),
                config_entry(&["nested", "a"], json!(true)),
                config_entry(&["nested", "b"], json!([1, 2])),
                config_entry(
                    &[&ctx.case_config_path_segment("aliased-nested"), "c"],
                    json!(3),
                ),
            ],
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
async fn rpc_can_start_agent_by_providing_config_missing_in_defaults(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .with_agent_config(
            "LocalConfigAgent",
            vec![
                config_entry(&["bar"], json!("bar")),
                config_entry(&["nested", "a"], json!(true)),
                config_entry(&["nested", "b"], json!([1, 2])),
                config_entry(
                    &[&ctx.case_config_path_segment("aliased-nested"), "c"],
                    json!(3),
                ),
            ],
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
async fn rpc_does_not_override_values_of_existing_agent(
    deps: &EnvBasedTestDependencies,
    #[dimension(lang)] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, ctx.test_component_file())
        .name(ctx.test_component_name())
        .with_agent_config(
            "LocalConfigAgent",
            vec![
                config_entry(&["foo"], json!(1)),
                config_entry(&["bar"], json!("bar")),
                config_entry(&["nested", "a"], json!(true)),
                config_entry(&["nested", "b"], json!([1, 2])),
                config_entry(
                    &[&ctx.case_config_path_segment("aliased-nested"), "c"],
                    json!(3),
                ),
            ],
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
