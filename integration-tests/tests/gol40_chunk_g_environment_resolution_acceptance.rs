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
use golem_common::model::agent::{AgentMetadataDto, OwnedAgentId, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::Environment;
use golem_common::model::environment_tool_grant::EnvironmentToolGrantWithDetails;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::registry::config_entry;
use serde_json::json;
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

struct ChunkGEnvironmentFixture {
    user: TestUserContext<EnvBasedTestDependencies>,
    publisher_environment: Environment,
    e1: ChunkGConsumer,
    e2: ChunkGConsumer,
}

struct ChunkGConsumer {
    environment: Environment,
    component: ComponentDto,
    parsed_agent_id: ParsedAgentKey,
    agent_id: OwnedAgentId,
}

impl ChunkGConsumer {
    async fn probe(
        &self,
        user: &TestUserContext<EnvBasedTestDependencies>,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> anyhow::Result<EnvironmentEvidence> {
        invoke_probe(
            user,
            &self.component,
            &self.parsed_agent_id,
            expected_use,
            amount,
            commit_amount,
        )
        .await
    }
}

#[test]
#[timeout("12m")]
#[tracing::instrument]
async fn env_config_1_interleaved_e0_release_uses_each_reconstructed_callers_environment(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = chunk_g_environment_fixture(deps, 8, 8).await?;
    assert_ne!(fixture.publisher_environment.id, fixture.e1.environment.id);
    assert_ne!(fixture.publisher_environment.id, fixture.e2.environment.id);
    assert_ne!(fixture.e1.environment.id, fixture.e2.environment.id);
    let before_e1 = identity(&fixture.user, &fixture.e1).await?;
    let before_e2 = identity(&fixture.user, &fixture.e2).await?;

    let (e1_first, e2_first) = tokio::join!(
        fixture.e1.probe(&fixture.user, 1, 0, 0),
        fixture.e2.probe(&fixture.user, 1, 0, 0),
    );
    assert_eq!(
        e1_first?,
        EnvironmentEvidence::new("e1-creation", "secret-e1", true)
    );
    assert_eq!(
        e2_first?,
        EnvironmentEvidence::new("e2-creation", "secret-e2", true)
    );

    fixture.user.simulated_crash(&fixture.e1.agent_id).await?;
    fixture.user.simulated_crash(&fixture.e2.agent_id).await?;

    let (e2_second, e1_second) = tokio::join!(
        fixture.e2.probe(&fixture.user, 1, 0, 0),
        fixture.e1.probe(&fixture.user, 1, 0, 0),
    );
    assert_eq!(
        e2_second?,
        EnvironmentEvidence::new("e2-creation", "secret-e2", true)
    );
    assert_eq!(
        e1_second?,
        EnvironmentEvidence::new("e1-creation", "secret-e1", true)
    );

    assert_identity_survived_reconstruction(&fixture.user, &fixture.e1, &before_e1).await?;
    assert_identity_survived_reconstruction(&fixture.user, &fixture.e2, &before_e2).await?;
    Ok(())
}

#[test]
#[timeout("12m")]
#[tracing::instrument]
async fn env_quota_1_named_capacity_is_selected_by_reconstructed_callers_environment(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = chunk_g_environment_fixture(deps, 2, 4).await?;
    let before_e1 = identity(&fixture.user, &fixture.e1).await?;
    let before_e2 = identity(&fixture.user, &fixture.e2).await?;

    let (e1_full, e2_partial) = tokio::join!(
        fixture.e1.probe(&fixture.user, 2, 2, 2),
        fixture.e2.probe(&fixture.user, 3, 3, 3),
    );
    assert!(e1_full?.reserved);
    assert!(e2_partial?.reserved);

    fixture.user.simulated_crash(&fixture.e1.agent_id).await?;
    fixture.user.simulated_crash(&fixture.e2.agent_id).await?;

    let (e2_last, e1_exhausted) = tokio::join!(
        fixture.e2.probe(&fixture.user, 1, 1, 1),
        fixture.e1.probe(&fixture.user, 1, 1, 1),
    );
    assert!(
        e2_last?.reserved,
        "E1 exhaustion contaminated E2 quota state"
    );
    assert!(
        !e1_exhausted?.reserved,
        "E1 capacity was not durably exhausted"
    );
    assert!(
        !fixture.e2.probe(&fixture.user, 1, 1, 1).await?.reserved,
        "E2 committed capacity was not tracked independently"
    );

    assert_identity_survived_reconstruction(&fixture.user, &fixture.e1, &before_e1).await?;
    assert_identity_survived_reconstruction(&fixture.user, &fixture.e2, &before_e2).await?;
    Ok(())
}

async fn identity(
    user: &TestUserContext<EnvBasedTestDependencies>,
    consumer: &ChunkGConsumer,
) -> anyhow::Result<AgentMetadataDto> {
    let metadata = user.get_worker_metadata(&consumer.agent_id).await?;
    assert_eq!(metadata.environment_id, consumer.environment.id);
    assert_eq!(metadata.agent_id, consumer.agent_id.agent_id);
    Ok(metadata)
}

async fn assert_identity_survived_reconstruction(
    user: &TestUserContext<EnvBasedTestDependencies>,
    consumer: &ChunkGConsumer,
    before: &AgentMetadataDto,
) -> anyhow::Result<()> {
    let after = identity(user, consumer).await?;
    assert_eq!(after.fingerprint, before.fingerprint);
    assert!(
        after.last_oplog_index > before.last_oplog_index,
        "tool effects did not durably advance the calling owner's oplog"
    );
    Ok(())
}

async fn chunk_g_environment_fixture(
    deps: &EnvBasedTestDependencies,
    e1_capacity: u64,
    e2_capacity: u64,
) -> anyhow::Result<ChunkGEnvironmentFixture> {
    let probe = PublishedProbe::publish(
        deps,
        "golem-it:gol40-chunk-g-environment-provider",
        "gol40-chunk-g-publisher",
    )
    .await?;

    let user = deps.user().await?.with_auto_deploy(false);
    let (application, e1_environment) = user.app_and_env().await?;
    let e2_environment = user.env(&application.id).await?;
    let client = user.registry_service_client().await;
    let e1_grant = probe.grant(&client, &e1_environment).await?;
    let e2_grant = probe.grant(&client, &e2_environment).await?;
    let e1 = prepare_chunk_g_consumer(
        &user,
        e1_environment,
        &e1_grant,
        "e1",
        "secret-e1",
        e1_capacity,
    )
    .await?;
    let e2 = prepare_chunk_g_consumer(
        &user,
        e2_environment,
        &e2_grant,
        "e2",
        "secret-e2",
        e2_capacity,
    )
    .await?;
    Ok(ChunkGEnvironmentFixture {
        user,
        publisher_environment: probe.environment,
        e1,
        e2,
    })
}

/// Prepares the consumer environment and starts its caller agent with the `marker` config
/// `{label}-creation`.
async fn prepare_chunk_g_consumer(
    user: &TestUserContext<EnvBasedTestDependencies>,
    environment: Environment,
    grant: &EnvironmentToolGrantWithDetails,
    label: &str,
    secret: &str,
    capacity: u64,
) -> anyhow::Result<ChunkGConsumer> {
    let component = prepare_consumer(
        user,
        &environment,
        grant,
        ConsumerSpec {
            component_name: format!("golem-it:gol40-chunk-g-caller-{label}"),
            default_marker: format!("{label}-component-default"),
            deployment_version: format!("gol40-chunk-g-consumer-{label}"),
            secret,
            capacity,
        },
    )
    .await?;
    let parsed_agent_id = agent_key!(CALLER, &format!("gol40-chunk-g-{label}"));
    let agent_id = user
        .start_agent_with(
            &component.id,
            parsed_agent_id.clone(),
            HashMap::new(),
            vec![config_entry(
                &["marker"],
                json!(format!("{label}-creation")),
            )],
        )
        .await?;
    Ok(ChunkGConsumer {
        environment,
        component,
        parsed_agent_id,
        agent_id,
    })
}
