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
use golem_common::base_model::retry_policy::{
    ApiCountBoxPolicy, ApiPeriodicPolicy, ApiPredicate, ApiPredicateTrue, ApiPredicateValue,
    ApiPropertyComparison, ApiRetryPolicy, ApiTextValue,
};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::api::error_code;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::retry_policy::{
    RetryPolicyCreation, RetryPolicyRevision, RetryPolicyUpdate,
};
use golem_common::model::{Predicate, RetryPolicy, UntypedJsonBody};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until};
use integration_tests::api_error::assert_api_error;
use integration_tests::registry::{RegistryEnv, env_path, share_permissions};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test};

/// How long a running agent may take to see a created or deleted environment retry policy.
const VISIBILITY_TIMEOUT: Duration = Duration::from_secs(10);
const VISIBILITY_POLL_INTERVAL: Duration = Duration::from_millis(100);

inherit_test_dep!(EnvBasedTestDependencies);

fn predicate(predicate: ApiPredicate) -> UntypedJsonBody {
    UntypedJsonBody(
        serde_json::to_value(Predicate::from(predicate)).expect("API predicate must serialize"),
    )
}

fn policy(policy: ApiRetryPolicy) -> UntypedJsonBody {
    UntypedJsonBody(
        serde_json::to_value(RetryPolicy::from(policy)).expect("API retry policy must serialize"),
    )
}

fn simple_predicate() -> UntypedJsonBody {
    predicate(ApiPredicate::True(ApiPredicateTrue {}))
}

fn simple_policy() -> UntypedJsonBody {
    policy(ApiRetryPolicy::Periodic(ApiPeriodicPolicy {
        delay_ms: 1000,
    }))
}

/// A retry policy `name` with `priority` that matches every error and retries periodically.
fn create_policy(name: &str, priority: u32) -> RetryPolicyCreation {
    RetryPolicyCreation {
        name: name.to_string(),
        priority,
        predicate: simple_predicate(),
        policy: simple_policy(),
    }
}

/// A started `GolemHostApi` agent of the `golem-it:host-api-tests` component, which reports the
/// retry policies that it sees.
struct HostApiAgent {
    component: ComponentDto,
    key: ParsedAgentKey,
}

impl HostApiAgent {
    async fn start(
        user: &(impl TestDsl + Sync),
        env: &EnvironmentId,
        name: &str,
    ) -> anyhow::Result<Self> {
        let component = user
            .component(env, "golem_it_host_api_tests_release")
            .name("golem-it:host-api-tests")
            .store()
            .await?;
        let key = agent_key!("GolemHostApi", name);
        user.start_agent(&component.id, key.clone()).await?;
        Ok(Self { component, key })
    }

    async fn has_policy(&self, user: &(impl TestDsl + Sync), name: &str) -> anyhow::Result<bool> {
        user.invoke_and_await_agent(
            &self.component,
            &self.key,
            "has_retry_policy",
            data_value!(name.to_string()),
        )
        .await?
        .into_typed::<bool>()
    }

    async fn policy_names(&self, user: &(impl TestDsl + Sync)) -> anyhow::Result<Vec<String>> {
        user.invoke_and_await_agent(
            &self.component,
            &self.key,
            "list_retry_policy_names",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()
    }

    async fn policy_count(&self, user: &(impl TestDsl + Sync)) -> anyhow::Result<u64> {
        user.invoke_and_await_agent(
            &self.component,
            &self.key,
            "get_retry_policy_count",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()
    }

    /// Waits until the agent reports `expected` for `has_retry_policy(policy_name)`.
    async fn wait_for_policy_visibility(
        &self,
        user: &(impl TestDsl + Sync),
        policy_name: &str,
        expected: bool,
    ) -> anyhow::Result<()> {
        poll_until(
            VISIBILITY_TIMEOUT,
            VISIBILITY_POLL_INTERVAL,
            format!("has_retry_policy({policy_name}) to be {expected}"),
            || async {
                let has = self.has_policy(user, policy_name).await?;
                Ok(if has == expected {
                    Ok(())
                } else {
                    Err(format!("has_retry_policy({policy_name}) = {has}"))
                })
            },
        )
        .await
    }
}

#[test]
#[tracing::instrument]
async fn create_and_get_retry_policy(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = create_policy("test-policy", 10);

    let created = client.create_retry_policy(&env.id.0, &creation).await?;

    assert_eq!(created.name, "test-policy");
    assert_eq!(created.priority, 10);
    assert_eq!(created.predicate, creation.predicate);
    assert_eq!(created.policy, creation.policy);
    assert_eq!(created.revision, RetryPolicyRevision::INITIAL);

    {
        let fetched = client.get_retry_policy(&created.id.0).await?;
        assert_eq!(fetched, created);
    }

    {
        let fetched = client
            .get_environment_retry_policy(&env.id.0, &created.name)
            .await?;
        assert_eq!(fetched, created);

        let other_user = deps.user().await?;
        let other_client = other_user.registry_service_client().await;
        let other_result = other_client
            .get_environment_retry_policy(&env.id.0, &created.name)
            .await;
        assert_api_error(&other_result, 404, error_code::RETRY_POLICY_NOT_FOUND);
    }

    {
        let all = client.list_environment_retry_policies(&env.id.0).await?;
        assert!(all.values.contains(&created));
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn granted_retry_policy_view_works_without_environment_view(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv {
        user: owner,
        client: owner_client,
        env,
    } = RegistryEnv::new(deps).await?;

    let creation = create_policy("test-policy", 10);
    let created = owner_client
        .create_retry_policy(&env.id.0, &creation)
        .await?;

    let grantee = deps.user().await?;
    let grantee_client = grantee.registry_service_client().await;

    // Before any grant the by-name lookup is not visible to the grantee.
    let before = grantee_client
        .get_environment_retry_policy(&env.id.0, &created.name)
        .await;
    assert_api_error(&before, 404, error_code::RETRY_POLICY_NOT_FOUND);

    // Grant view on this ONE retry policy only — no environment-view permission.
    share_permissions(
        &owner,
        &grantee,
        "retry-policy-view",
        vec![format!(
            "environment.retry-policy({}) @ {} : view : {}",
            env_path(&owner, &env),
            grantee.account_email.as_str(),
            created.name,
        )],
    )
    .await?;

    // With only the resource grant the by-name lookup now succeeds, matching the by-id lookup.
    let fetched = grantee_client
        .get_environment_retry_policy(&env.id.0, &created.name)
        .await?;
    assert_eq!(fetched, created);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn update_retry_policy(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = create_policy("update-me", 5);

    let created = client.create_retry_policy(&env.id.0, &creation).await?;

    let new_predicate = predicate(ApiPredicate::PropEq(ApiPropertyComparison {
        property: "status".to_string(),
        value: ApiPredicateValue::Text(ApiTextValue {
            value: "error".to_string(),
        }),
    }));

    let new_policy = policy(ApiRetryPolicy::CountBox(ApiCountBoxPolicy {
        max_retries: 3,
        inner: Box::new(ApiRetryPolicy::Periodic(ApiPeriodicPolicy {
            delay_ms: 500,
        })),
    }));

    let update = RetryPolicyUpdate {
        current_revision: created.revision,
        priority: Some(20),
        predicate: Some(new_predicate.clone()),
        policy: Some(new_policy.clone()),
    };

    let updated = client.update_retry_policy(&created.id.0, &update).await?;

    assert_eq!(updated.priority, 20);
    assert_eq!(updated.predicate, new_predicate);
    assert_eq!(updated.policy, new_policy);
    assert!(updated.revision > created.revision);

    {
        let fetched = client.get_retry_policy(&updated.id.0).await?;
        assert_eq!(fetched, updated);
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn delete_retry_policy(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let creation = create_policy("delete-me", 1);

    let created = client.create_retry_policy(&env.id.0, &creation).await?;

    client
        .delete_retry_policy(&created.id.0, created.revision.into())
        .await?;

    let all = client.list_environment_retry_policies(&env.id.0).await?;
    assert!(
        !all.values.iter().any(|p| p.id == created.id),
        "deleted policy should not appear in environment list"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn create_multiple_policies_different_priorities(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { client, env, .. } = RegistryEnv::new(deps).await?;

    let mut created_ids = Vec::new();
    for (name, priority) in [("low", 1), ("medium", 50), ("high", 100)] {
        let creation = create_policy(name, priority);
        let created = client.create_retry_policy(&env.id.0, &creation).await?;
        created_ids.push(created.id);
    }

    let all = client.list_environment_retry_policies(&env.id.0).await?;

    for id in &created_ids {
        assert!(
            all.values.iter().any(|p| &p.id == id),
            "policy {id} should appear in environment list"
        );
    }
    assert_eq!(all.values.len(), 3);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn environment_policy_visible_to_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let creation = create_policy("env-visible", 10);
    client.create_retry_policy(&env.id.0, &creation).await?;

    let agent = HostApiAgent::start(&user, &env.id, "env-policy-visible").await?;

    assert!(agent.has_policy(&user, "env-visible").await?);

    let names = agent.policy_names(&user).await?;
    assert!(names.contains(&"env-visible".to_string()));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn multiple_environment_policies_visible_to_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    for (name, priority) in [("alpha", 1), ("beta", 50), ("gamma", 100)] {
        let creation = create_policy(name, priority);
        client.create_retry_policy(&env.id.0, &creation).await?;
    }

    let agent = HostApiAgent::start(&user, &env.id, "multi-env-policies").await?;

    let count = agent.policy_count(&user).await?;
    assert!(count >= 3, "expected at least 3 policies, got {count}");

    let names = agent.policy_names(&user).await?;
    for expected in ["alpha", "beta", "gamma"] {
        assert!(
            names.contains(&expected.to_string()),
            "expected {expected} in list"
        );
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn runtime_overlay_coexists_with_environment_policy(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let creation = create_policy("env-pol", 10);
    client.create_retry_policy(&env.id.0, &creation).await?;

    let agent = HostApiAgent::start(&user, &env.id, "rt-overlay-coexists").await?;

    user.invoke_and_await_agent(
        &agent.component,
        &agent.key,
        "set_simple_count_retry_policy",
        data_value!("rt-pol".to_string(), 5u32, 3u32),
    )
    .await?;

    let names = agent.policy_names(&user).await?;
    assert!(
        names.contains(&"env-pol".to_string()),
        "expected env-pol in list"
    );
    assert!(
        names.contains(&"rt-pol".to_string()),
        "expected rt-pol in list"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn runtime_overlay_overrides_environment_policy_same_name(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let creation = create_policy("shared-name", 10);
    client.create_retry_policy(&env.id.0, &creation).await?;

    let agent = HostApiAgent::start(&user, &env.id, "rt-override-same-name").await?;

    user.invoke_and_await_agent(
        &agent.component,
        &agent.key,
        "set_simple_count_retry_policy",
        data_value!("shared-name".to_string(), 99u32, 1u32),
    )
    .await?;

    let names = agent.policy_names(&user).await?;
    let occurrences = names.iter().filter(|name| *name == "shared-name").count();
    assert_eq!(occurrences, 1, "shared-name should appear exactly once");

    let count = agent.policy_count(&user).await?;
    assert_eq!(count, 2);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn environment_policy_created_while_agent_running(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let agent = HostApiAgent::start(&user, &env.id, "late-policy-creation").await?;

    let count = agent.policy_count(&user).await?;
    assert_eq!(count, 1);

    let creation = create_policy("late-arrival", 10);
    client.create_retry_policy(&env.id.0, &creation).await?;

    agent
        .wait_for_policy_visibility(&user, "late-arrival", true)
        .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn environment_policy_deleted_while_agent_running(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let creation = create_policy("to-delete", 10);
    let created = client.create_retry_policy(&env.id.0, &creation).await?;

    let agent = HostApiAgent::start(&user, &env.id, "policy-deletion").await?;

    assert!(agent.has_policy(&user, "to-delete").await?);

    client
        .delete_retry_policy(&created.id.0, created.revision.into())
        .await?;

    agent
        .wait_for_policy_visibility(&user, "to-delete", false)
        .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn environment_policy_updated_while_agent_running(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let RegistryEnv { user, client, env } = RegistryEnv::new(deps).await?;

    let creation = create_policy("updatable", 5);
    let created = client.create_retry_policy(&env.id.0, &creation).await?;

    let agent = HostApiAgent::start(&user, &env.id, "policy-update").await?;

    assert!(agent.has_policy(&user, "updatable").await?);

    let update = RetryPolicyUpdate {
        current_revision: created.revision,
        priority: Some(50),
        predicate: None,
        policy: None,
    };
    client.update_retry_policy(&created.id.0, &update).await?;

    assert!(agent.has_policy(&user, "updatable").await?);

    let count = agent.policy_count(&user).await?;
    assert_eq!(count, 2);

    Ok(())
}
