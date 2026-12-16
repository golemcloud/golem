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
use golem_client::model::ComponentDto;
use golem_common::model::AgentStatus;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::quota::{EnforcementAction, TimePeriod};
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{AgentResult, TestDsl, TestDslExtended};
use integration_tests::agents::lookup_keyed_agent;
use integration_tests::quota::{CallCounter, provision_capacity_resource, provision_rate_resource};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::task::JoinSet;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

/// How long a test waits for the HTTP calls of its agents.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a test waits for an agent to become idle or suspended after its calls.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a test waits for an agent to fail after a `Terminate` enforcement.
const FAIL_TIMEOUT: Duration = Duration::from_secs(30);

/// The reserved and committed amounts that `reserve_and_commit` returns.
#[derive(Debug, PartialEq, FromSchema)]
struct ReserveCommitResult {
    reserved: u64,
    committed: u64,
}

const RESERVE_COMMIT_RESULT_FIELDS: usize = 2;
const SPLIT_RESULT_FIELDS: usize = 2;

/// Decodes a result record that must have exactly `field_count` fields, as the record's full
/// field list is part of the result.
fn into_report<T: FromSchema>(result: AgentResult, field_count: usize) -> anyhow::Result<T> {
    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected a result record: {result:?}");
    };
    assert_eq!(
        fields.len(),
        field_count,
        "the result record has exactly the expected fields: {fields:?}"
    );
    result.into_typed()
}

/// The amounts that `split_and_reserve` reserved from the parent and the child token.
#[derive(Debug, PartialEq, FromSchema)]
struct SplitResult {
    parent_reserved: u64,
    child_reserved: u64,
}

/// The resource that a quota test provisions in its environment.
enum Resource {
    Capacity {
        name: &'static str,
        capacity: u64,
        action: EnforcementAction,
    },
    Rate {
        name: &'static str,
        rate: u64,
        max_burst: u64,
        period: TimePeriod,
        action: EnforcementAction,
    },
}

/// A started `QuotaApi` agent of the host API test component, in an environment that has the
/// quota resource of the test.
struct QuotaFixture {
    user: TestUserContext<EnvBasedTestDependencies>,
    component: ComponentDto,
    agent: ParsedAgentKey,
    agent_id: OwnedAgentId,
}

async fn quota_agent(
    deps: &EnvBasedTestDependencies,
    resource: Resource,
    agent: &str,
) -> anyhow::Result<QuotaFixture> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let client = user.registry_service_client().await;
    match resource {
        Resource::Capacity {
            name,
            capacity,
            action,
        } => {
            provision_capacity_resource(&client, &env.id.0, name, capacity, action).await?;
        }
        Resource::Rate {
            name,
            rate,
            max_burst,
            period,
            action,
        } => {
            provision_rate_resource(&client, &env.id.0, name, rate, max_burst, period, action)
                .await?;
        }
    }
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;
    let agent = agent_key!("QuotaApi", agent);
    let agent_id = user.start_agent(&component.id, agent.clone()).await?;
    Ok(QuotaFixture {
        user,
        component,
        agent,
        agent_id,
    })
}

impl QuotaFixture {
    async fn invoke<T: FromSchema>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.user
            .invoke_and_await_agent(&self.component, &self.agent, method, params)
            .await?
            .into_typed::<T>()
    }

    /// Invokes `method` and decodes its result record, which must have exactly `field_count`
    /// fields, as the record's full field list is part of the result.
    async fn invoke_record<T: FromSchema>(
        &self,
        method: &str,
        params: TypedSchemaValue,
        field_count: usize,
    ) -> anyhow::Result<T> {
        let result = self
            .user
            .invoke_and_await_agent(&self.component, &self.agent, method, params)
            .await?;
        into_report(result, field_count)
    }

    /// Starts another `QuotaApi` agent of the same component.
    async fn start_agent(&self, agent: &str) -> anyhow::Result<(ParsedAgentKey, OwnedAgentId)> {
        let agent = agent_key!("QuotaApi", agent);
        let id = self
            .user
            .start_agent(&self.component.id, agent.clone())
            .await?;
        Ok((agent, id))
    }
}

/// Reserve `amount` units and commit the exact amount back.  The agent should
/// return the reserved and committed amounts as a record.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reserve_and_commit_succeeds(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 10_000,
            action: EnforcementAction::Throttle,
        },
        "reserve-and-commit-1",
    )
    .await?;

    let result: ReserveCommitResult = quota
        .invoke_record(
            "reserve_and_commit",
            data_value!("tokens".to_string(), 100u64, 50u64, 50u64),
            RESERVE_COMMIT_RESULT_FIELDS,
        )
        .await?;

    assert_eq!(
        result,
        ReserveCommitResult {
            reserved: 50,
            committed: 50
        }
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn metered_agent_keeps_capacity_across_bounded_batch_renewals(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 100,
            action: EnforcementAction::Reject,
        },
        "bounded-batch-renewal",
    )
    .await?;

    // The shard manager grants a baseline of 50. After the executor spends 40,
    // it must renew to reserve 35. The shard manager grants 52 on that renewal.
    // The executor has 17 units left after commit.
    // The final reservation of 22 also needs a renewal. Reacquisition alone
    // cannot recover unused capacity from a prior grant.
    let committed: Vec<u64> = quota
        .invoke(
            "try_reserve_and_commit_sequence",
            data_value!("tokens".to_string(), 100u64, vec![40u64, 35, 22, 4]),
        )
        .await?;
    assert_eq!(
        committed,
        [40, 35, 22, 0],
        "the metered agent must commit 97 units across renewals, then refuse 4 more"
    );
    Ok(())
}

/// Reserve `amount` and commit less than reserved.  The unused capacity should
/// be returned to the pool (verified by a second reservation succeeding).
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn partial_commit_returns_unused_capacity(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 100,
            action: EnforcementAction::Reject,
        },
        "partial-commit-1",
    )
    .await?;

    let result: ReserveCommitResult = quota
        .invoke_record(
            "reserve_and_commit",
            data_value!("tokens".to_string(), 100u64, 100u64, 20u64),
            RESERVE_COMMIT_RESULT_FIELDS,
        )
        .await?;

    assert_eq!(
        result,
        ReserveCommitResult {
            reserved: 100,
            committed: 20
        }
    );

    let second: bool = quota
        .invoke(
            "try_reserve",
            data_value!("tokens".to_string(), 100u64, 80u64),
        )
        .await?;

    assert!(second);
    Ok(())
}

/// Drop a reservation without calling commit. Dropping does not return any used capacity.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn drop_without_commit_is_zero_commit(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 100,
            action: EnforcementAction::Reject,
        },
        "drop-no-commit-1",
    )
    .await?;

    let reserved: u64 = quota
        .invoke(
            "reserve_and_drop",
            data_value!("tokens".to_string(), 100u64, 80u64),
        )
        .await?;

    assert_eq!(reserved, 80);

    let second: bool = quota
        .invoke(
            "try_reserve",
            data_value!("tokens".to_string(), 100u64, 30u64),
        )
        .await?;

    assert!(!second);

    Ok(())
}

/// When the enforcement policy is `Reject` and the resource has no remaining
/// capacity, `try_reserve` must return `false` without trapping.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reject_policy_returns_failed_reservation(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "limited",
            capacity: 0,
            action: EnforcementAction::Reject,
        },
        "reject-policy-1",
    )
    .await?;

    let result: bool = quota
        .invoke(
            "try_reserve",
            data_value!("limited".to_string(), 1u64, 1u64),
        )
        .await?;

    assert!(!result);
    Ok(())
}

/// Split a token into parent and child halves, reserve from each, and verify
/// both reservations succeed independently.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn split_tokens_are_independently_functional(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 10_000,
            action: EnforcementAction::Throttle,
        },
        "split-and-reserve-1",
    )
    .await?;

    let result: SplitResult = quota
        .invoke_record(
            "split_and_reserve",
            data_value!("tokens".to_string(), 100u64, 40u64, 10u64),
            SPLIT_RESULT_FIELDS,
        )
        .await?;

    assert_eq!(
        result,
        SplitResult {
            parent_reserved: 10,
            child_reserved: 10
        }
    );
    Ok(())
}

/// Merge two tokens for the same resource, then reserve from the merged token.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn merge_and_reserve_succeeds(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 10_000,
            action: EnforcementAction::Throttle,
        },
        "merge-and-reserve-1",
    )
    .await?;

    let result: u64 = quota
        .invoke(
            "merge_and_reserve",
            data_value!("tokens".to_string(), 60u64, 40u64, 20u64),
        )
        .await?;

    assert_eq!(result, 20);
    Ok(())
}

/// Acquire a token and immediately drop it.  The lease reference count should
/// decrement without a panic and the agent should remain healthy.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn acquire_and_drop_does_not_panic(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "tokens",
            capacity: 110,
            action: EnforcementAction::Throttle,
        },
        "acquire-and-drop-1",
    )
    .await?;

    quota
        .user
        .invoke_and_await_agent(
            &quota.component,
            &quota.agent,
            "acquire_and_drop",
            data_value!("tokens".to_string(), 100u64),
        )
        .await?;

    let result: bool = quota
        .invoke(
            "try_reserve",
            data_value!("tokens".to_string(), 100u64, 10u64),
        )
        .await?;

    assert!(result);
    Ok(())
}

/// Two agents in the same environment compete for the same resource.  The
/// total successfully reserved units across both agents must not exceed the
/// provisioned capacity.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn shared_quota_across_two_agents(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "shared",
            capacity: 10,
            action: EnforcementAction::Reject,
        },
        "shared-quota-a",
    )
    .await?;
    let (agent_b, _) = quota.start_agent("shared-quota-b").await?;

    let mut tasks = JoinSet::new();
    for (agent_id, expected_use) in [(quota.agent.clone(), 10u64), (agent_b, 20u64)] {
        let user = quota.user.clone();
        let component = quota.component.clone();
        tasks.spawn(async move {
            user.invoke_and_await_agent(
                &component,
                &agent_id,
                "try_reserve_and_commit",
                data_value!("shared".to_string(), expected_use, 8u64),
            )
            .await
        });
    }

    let mut total_reserved = 0u64;
    while let Some(res) = tasks.join_next().await {
        total_reserved += res??.into_typed::<u64>()?;
    }

    assert_eq!(total_reserved, 8);

    Ok(())
}

/// Reserving from a zero-capacity Terminate resource should transition the
/// agent to Failed status
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn terminate_enforcement_fails_agent(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = quota_agent(
        deps,
        Resource::Capacity {
            name: "fatal",
            capacity: 0,
            action: EnforcementAction::Terminate,
        },
        "terminate-enforcement-1",
    )
    .await?;
    let _ = quota
        .user
        .invoke_and_await_agent(
            &quota.component,
            &quota.agent,
            "reserve_and_commit",
            data_value!("fatal".to_string(), 1u64, 1u64, 1u64),
        )
        .await;

    quota
        .user
        .wait_for_status(&quota.agent_id, AgentStatus::Failed, FAIL_TIMEOUT)
        .await?;

    Ok(())
}

/// An agent loops making HTTP calls, reserving 1 unit per call against a
/// rate-limited resource with Reject enforcement. The loop stops when the
/// first rejection is returned. The HTTP server counts incoming requests.
/// The received count must equal the provisioned rate value.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn rate_limit_reject_stops_at_limit(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = CallCounter::start().await?;
    let quota = quota_agent(
        deps,
        Resource::Rate {
            name: "api-calls",
            rate: 5,
            max_burst: 5,
            period: TimePeriod::Minute,
            action: EnforcementAction::Reject,
        },
        "rate-reject-1",
    )
    .await?;

    let agent_count: u64 = quota
        .invoke(
            "reserve_in_loop",
            data_value!(
                "api-calls".to_string(),
                10u64,
                "localhost".to_string(),
                calls.port(),
                100u64
            ),
        )
        .await?;

    let server_count = calls.count();
    drop(calls);

    assert_eq!(agent_count, 5, "agent made {agent_count} calls, expected 5");
    assert_eq!(
        server_count, agent_count,
        "server saw {server_count} requests but agent reported {agent_count}"
    );

    Ok(())
}

/// The quota-token RPC scenario of one SDK's test component: the `QuotaRpcSender` agent
/// `sender` splits half the expected use of a token off to its `QuotaRpcReceiver` agent
/// `{sender}-receiver` with `method`, and both agents make HTTP calls in parallel. The
/// combined call count must not exceed the burst capacity of the original token.
async fn quota_token_rpc(
    deps: &EnvBasedTestDependencies,
    wasm: &str,
    component_name: &str,
    resource: &str,
    sender: &str,
    method: &str,
    params: impl FnOnce(u16) -> TypedSchemaValue,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let client = user.registry_service_client().await;

    provision_rate_resource(
        &client,
        &env.id.0,
        resource,
        4,
        4,
        TimePeriod::Hour,
        EnforcementAction::Throttle,
    )
    .await?;

    let calls = CallCounter::start().await?;

    let component = user
        .component(&env.id, wasm)
        .name(component_name)
        .store()
        .await?;

    let sender_key = agent_key!("QuotaRpcSender", sender);
    let sender_sys = user.start_agent(&component.id, sender_key.clone()).await?;

    user.invoke_agent(&component, &sender_key, method, params(calls.port()))
        .await?;

    calls.wait_for(4, CALL_TIMEOUT).await?;

    user.wait_for_statuses(
        &sender_sys,
        &[AgentStatus::Idle, AgentStatus::Suspended],
        IDLE_TIMEOUT,
    )
    .await?;

    user.wait_for_statuses(
        &lookup_keyed_agent(
            &user,
            &component,
            &agent_key!("QuotaRpcReceiver", format!("{sender}-receiver")),
        )
        .await?,
        &[AgentStatus::Idle, AgentStatus::Suspended],
        IDLE_TIMEOUT,
    )
    .await?;

    let total = calls.count();
    drop(calls);

    assert_eq!(total, 4);

    Ok(())
}

/// Verifies that a quota token can be split and sent to a second Rust agent
/// over RPC. The sender creates a token, splits half the expected-use to a
/// `QuotaRpcReceiver` agent, and both agents make HTTP calls in parallel.
/// The combined call count must not exceed the burst capacity of the original
/// token.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn quota_token_rpc_rust(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    quota_token_rpc(
        deps,
        "golem_it_agent_sdk_rust_release",
        "golem-it:agent-sdk-rust",
        "rpc-shared-rate",
        "rpc-sender",
        "split_and_loop",
        |port| {
            data_value!(
                "rpc-shared-rate".to_string(),
                4u64,
                2u64,
                "localhost".to_string(),
                port,
                4u64
            )
        },
    )
    .await
}

/// Same as `quota_token_rpc_rust` but using the TypeScript SDK test component.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn quota_token_rpc_ts(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    quota_token_rpc(
        deps,
        "golem_it_agent_sdk_ts",
        "golem-it:agent-sdk-ts",
        "rpc-shared-rate-ts",
        "rpc-sender-ts",
        "splitAndLoop",
        |port| {
            data_value!(
                "rpc-shared-rate-ts".to_string(),
                4u64,
                2u64,
                "localhost".to_string(),
                port as f64,
                4f64
            )
        },
    )
    .await
}

#[test]
#[timeout("8m")]
async fn rate_limit_throttle_two_agents(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = CallCounter::start().await?;
    let quota = quota_agent(
        deps,
        Resource::Rate {
            name: "shared-rate",
            rate: 4,
            max_burst: 4,
            period: TimePeriod::Hour,
            action: EnforcementAction::Throttle,
        },
        "rate-throttle-a",
    )
    .await?;
    let (agent_b, agent_b_sys) = quota.start_agent("rate-throttle-b").await?;

    let port = calls.port();
    let mut tasks = JoinSet::new();
    for agent_id in [quota.agent.clone(), agent_b] {
        let user = quota.user.clone();
        let component = quota.component.clone();
        tasks.spawn(async move {
            user.invoke_agent(
                &component,
                &agent_id,
                "reserve_in_loop",
                data_value!(
                    "shared-rate".to_string(),
                    10u64,
                    "localhost".to_string(),
                    port,
                    4u64
                ),
            )
            .await
        });
    }

    while let Some(r) = tasks.join_next().await {
        r??;
    }

    calls.wait_for(4, CALL_TIMEOUT).await?;

    for agent_system_id in [&quota.agent_id, &agent_b_sys] {
        quota
            .user
            .wait_for_statuses(
                agent_system_id,
                &[AgentStatus::Idle, AgentStatus::Suspended],
                IDLE_TIMEOUT,
            )
            .await?;
    }

    let total = calls.count();
    drop(calls);

    assert_eq!(total, 4);

    Ok(())
}
