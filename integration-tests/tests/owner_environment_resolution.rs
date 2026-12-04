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

use crate::Tracing;
use crate::environment_probe::{
    CALLER, ConsumerSpec, EnvironmentEvidence, PublishedProbe, invoke_probe, prepare_consumer,
};
use golem_common::agent_key;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::registry::config_entry;
use serde_json::json;
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

fn consumer(marker: &str, secret: &'static str, capacity: u64) -> ConsumerSpec<'static> {
    ConsumerSpec {
        component_name: format!("golem-it:owner-environment-caller-{marker}"),
        default_marker: "component-default".to_string(),
        deployment_version: format!("consumer-{marker}"),
        secret,
        capacity,
    }
}

#[test]
#[timeout("12m")]
#[tracing::instrument]
async fn granted_tool_uses_calling_owner_environment_for_config_secrets_and_named_quota(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let probe =
        PublishedProbe::publish(deps, "golem-it:owner-environment-provider", "publisher").await?;

    let consumer_user = deps.user().await?.with_auto_deploy(false);
    let (consumer_app, env1) = consumer_user.app_and_env().await?;
    let env2 = consumer_user.env(&consumer_app.id).await?;
    let consumer_client = consumer_user.registry_service_client().await;
    let grant1 = probe.grant(&consumer_client, &env1).await?;
    let grant2 = probe.grant(&consumer_client, &env2).await?;

    let component1 = prepare_consumer(
        &consumer_user,
        &env1,
        &grant1,
        consumer("e1", "secret-e1", 2),
    )
    .await?;
    let component2 = prepare_consumer(
        &consumer_user,
        &env2,
        &grant2,
        consumer("e2", "secret-e2", 4),
    )
    .await?;
    let agent1 = agent_key!(CALLER, "e1-caller");
    let agent2 = agent_key!(CALLER, "e2-caller");
    consumer_user
        .start_agent_with(
            &component1.id,
            agent1.clone(),
            HashMap::new(),
            vec![config_entry(&["marker"], json!("e1"))],
        )
        .await?;
    consumer_user
        .start_agent_with(
            &component2.id,
            agent2.clone(),
            HashMap::new(),
            vec![config_entry(&["marker"], json!("e2"))],
        )
        .await?;

    assert_eq!(
        invoke_probe(&consumer_user, &component1, &agent1, 2, 2, 2).await?,
        EnvironmentEvidence::new("e1", "secret-e1", true)
    );
    assert_eq!(
        invoke_probe(&consumer_user, &component2, &agent2, 3, 3, 3).await?,
        EnvironmentEvidence::new("e2", "secret-e2", true)
    );
    assert_eq!(
        invoke_probe(&consumer_user, &component1, &agent1, 1, 1, 1).await?,
        EnvironmentEvidence::new("e1", "secret-e1", false)
    );
    assert_eq!(
        invoke_probe(&consumer_user, &component2, &agent2, 1, 1, 1).await?,
        EnvironmentEvidence::new("e2", "secret-e2", true)
    );
    assert_eq!(
        invoke_probe(&consumer_user, &component2, &agent2, 1, 1, 1).await?,
        EnvironmentEvidence::new("e2", "secret-e2", false)
    );

    Ok(())
}
