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
use golem_common::model::api::error_code;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{StoreComponentBuilder, TestDsl, TestDslExtended};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::config_entry;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("ts")]
    Arc<dyn TestContext>
);

fn with_required_static_config<Dsl: TestDsl + ?Sized>(
    mut component: StoreComponentBuilder<'_, Dsl>,
) -> StoreComponentBuilder<'_, Dsl> {
    // Deployment validates required static config for every agent in the component.
    for (agent_type, config) in [
        (
            "NativeConfigAgent",
            vec![
                config_entry(&["maxChars"], json!(32)),
                config_entry(&["displayRecord"], json!({ "displayName": "fixture" })),
            ],
        ),
        (
            "ConfigAgent",
            vec![
                config_entry(&["foo"], json!(1)),
                config_entry(&["bar"], json!("fixture")),
                config_entry(&["nested", "a"], json!(true)),
                config_entry(&["nested", "b"], json!([])),
                config_entry(&["aliasedNested"], json!({})),
            ],
        ),
        (
            "LocalConfigAgent",
            vec![
                config_entry(&["foo"], json!(1)),
                config_entry(&["bar"], json!("fixture")),
                config_entry(&["nested"], json!({ "a": true, "b": [] })),
                config_entry(&["aliasedNested"], json!({})),
            ],
        ),
        (
            "RpcLocalConfigAgent",
            vec![config_entry(&["foo"], json!(1))],
        ),
        (
            "OptionalGroupConfigAgent",
            vec![config_entry(&["required"], json!("deployment"))],
        ),
    ] {
        component = component.with_agent_config(agent_type, config);
    }
    component
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn optional_group_present_with_all_fields(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("ts")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = with_required_static_config(
        user.component(&env.id, ctx.test_component_file())
            .name(ctx.test_component_name()),
    )
    .store()
    .await?;

    let agent_id = agent_key!("OptionalGroupConfigAgent", "test-agent");
    user.start_agent_with(
        &component.id,
        agent_id.clone(),
        HashMap::new(),
        vec![
            config_entry(&["required"], json!("hello")),
            config_entry(
                &[&ctx.case_config_path_segment("optional-group")],
                json!({ "a": 42, "b": "world" }),
            ),
        ],
    )
    .await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed,
        json!({
            "required": "hello",
            "optionalGroup": {
                "a": 42,
                "b": "world"
            }
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn optional_group_present_with_required_field_only(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("ts")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = with_required_static_config(
        user.component(&env.id, ctx.test_component_file())
            .name(ctx.test_component_name()),
    )
    .store()
    .await?;

    let agent_id = agent_key!("OptionalGroupConfigAgent", "test-agent");
    user.start_agent_with(
        &component.id,
        agent_id.clone(),
        HashMap::new(),
        vec![
            config_entry(&["required"], json!("hello")),
            config_entry(
                &[&ctx.case_config_path_segment("optional-group")],
                json!({ "a": 42 }),
            ),
        ],
    )
    .await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed,
        json!({
            "required": "hello",
            "optionalGroup": {
                "a": 42
            }
        })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn all_optional_group_is_absent_when_not_provided(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("ts")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = with_required_static_config(
        user.component(&env.id, ctx.test_component_file())
            .name(ctx.test_component_name()),
    )
    .store()
    .await?;

    let agent_id = agent_key!("AllOptionalGroupConfigAgent", "test-agent");
    user.start_agent_with(&component.id, agent_id.clone(), HashMap::new(), vec![])
        .await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(parsed, json!({ "allOptionalGroup": null }));

    Ok(())
}

// An optional group with only optional children is present with the provided child.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn all_optional_group_present_when_child_provided(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("ts")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = with_required_static_config(
        user.component(&env.id, ctx.test_component_file())
            .name(ctx.test_component_name()),
    )
    .store()
    .await?;

    let agent_id = agent_key!("AllOptionalGroupConfigAgent", "test-agent");
    user.start_agent_with(
        &component.id,
        agent_id.clone(),
        HashMap::new(),
        vec![config_entry(
            &[&ctx.case_config_path_segment("all-optional-group")],
            json!({ "x": 7 }),
        )],
    )
    .await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(parsed, json!({ "allOptionalGroup": { "x": 7 } }));

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn optional_group_rejects_a_record_missing_a_required_nested_field(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("ts")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = with_required_static_config(
        user.component(&env.id, ctx.test_component_file())
            .name(ctx.test_component_name()),
    )
    .store()
    .await?;

    let agent_id = agent_key!("NestedRequiredGroupConfigAgent", "test-agent");
    let result = user
        .try_start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::new(),
            vec![config_entry(
                &[&ctx.case_config_path_segment("outer")],
                json!({ "required": "hello" }),
            )],
        )
        .await?;

    assert_api_error(&result, 400, error_code::VALIDATION_ERROR);

    Ok(())
}

// An optional group with a required nested object: present when all required fields are provided.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn optional_group_present_when_required_nested_child_provided(
    deps: &EnvBasedTestDependencies,
    #[tagged_as("ts")] ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let component = with_required_static_config(
        user.component(&env.id, ctx.test_component_file())
            .name(ctx.test_component_name()),
    )
    .store()
    .await?;

    let agent_id = agent_key!("NestedRequiredGroupConfigAgent", "test-agent");
    user.start_agent_with(
        &component.id,
        agent_id.clone(),
        HashMap::new(),
        vec![config_entry(
            &[&ctx.case_config_path_segment("outer")],
            json!({ "required": "hello", "inner": { "a": 99 } }),
        )],
    )
    .await?;

    let parsed = echoed_config(&user, &component, &agent_id, ctx).await?;

    assert_eq!(
        parsed,
        json!({
            "outer": {
                "required": "hello",
                "inner": { "a": 99 }
            }
        })
    );

    Ok(())
}
