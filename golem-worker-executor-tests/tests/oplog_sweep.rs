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

//! The oplog sweep on a real executor, where its residency probe meets `ActiveAgents` and the
//! unloaded-worker TTL.

use crate::Tracing;
use crate::persistent_storage::sqlite_scalar;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, AgentTarget, InvocationFreshnessDisposition, InvocationStart, agent_target,
};
use golem_common::model::agent::AgentKey;
use golem_common::model::oplog::OplogEntry;
use golem_common::model::{AgentId, IdempotencyKey, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, poll_until};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, callers, sqlite_storage_config, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// Twenty sweep intervals, so a probe that counted as an access would reach the worker many times
/// inside every TTL and the worker could never expire.
const TEST_TTL: Duration = Duration::from_secs(2);
const SWEEP_INTERVAL: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const RECONCILIATION_INTERVAL: Duration = Duration::from_millis(5);
/// Ten sweep ticks, all inside the TTL that the commit before them restarted.
const CACHED_WINDOW: Duration = Duration::from_millis(SWEEP_INTERVAL.as_millis() as u64 * 10);

/// Rows the ephemeral compressed layers hold for one agent, read from the executor's
/// indexed-storage database directly.
pub(super) async fn ephemeral_layer_rows(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    agent_id: &AgentId,
) -> anyhow::Result<i64> {
    // The executor names the indexed storage's file after the key-value one.
    let key_value = sqlite_storage_config(deps, context);
    let database = match key_value.database.strip_suffix(".db") {
        Some(stem) => format!("{stem}-indexed.db"),
        None => format!("{}-indexed", key_value.database),
    };
    sqlite_scalar(
        &database,
        "SELECT COUNT(*) FROM index_storage \
         WHERE namespace LIKE 'ephemeral-worker-c%-oplog' AND key = ?",
        Some(OwnedAgentId::new(context.default_environment_id, agent_id).storage_key()),
    )
    .await
}

/// A worker built by an invocation lookup can sit over an oplog a crash stranded. The sweep leaves
/// the oplog alone while the worker is cached and archives it once the TTL evicts the worker, which
/// only happens if the per-tick residency probe does not refresh the TTL.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_lookup_created_worker_expires_and_its_stranded_oplog_is_swept(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.active_agents.ttl = TEST_TTL;
                config.oplog.sweep.interval = SWEEP_INTERVAL;
                config.durable_stream.reconciliation_interval = RECONCILIATION_INTERVAL;
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let parsed_agent_id = agent_key!("EphemeralCounter", "swept-after-lookup");
    executor
        .create_unkeyed_agent(&component.id, None, parsed_agent_id.clone(), HashMap::new())
        .await?;
    let idempotency_key = IdempotencyKey::fresh();
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &parsed_agent_id,
            &idempotency_key,
            "increment",
            data_value!(),
        )
        .await?;
    // The DSL runs each ephemeral invocation on an instance whose ID derives from its key.
    let owned_agent_id = executor.ephemeral_invocation_agent_id(
        context.default_environment_id,
        &parsed_agent_id.agent_type,
        &idempotency_key,
        "increment",
    );
    let agent_id = owned_agent_id.agent_id;

    // Teardown removes the worker and drains its layer.
    poll_until(
        SETTLE_TIMEOUT,
        POLL_INTERVAL,
        "the invocation's teardown",
        || async {
            if executor.worker_is_cached(&owned_agent_id).await {
                return Ok(Err("the worker is still cached".to_string()));
            }
            let rows = ephemeral_layer_rows(deps, &context, &agent_id).await?;
            Ok(if rows == 0 {
                Ok(())
            } else {
                Err(format!("layer rows: {rows}"))
            })
        },
    )
    .await?;

    executor
        .invoke_agent_session(InvocationStart {
            streams_end_with_connection: false,
            ancestors: Default::default(),
            requires_own_record: false,
            awaited_rpc_proof: None,
            target: Some(AgentTarget {
                target: Some(agent_target::Target::Id(agent_id.into())),
            }),
            constructor: Some(
                AgentKey::new(
                    parsed_agent_id.agent_type.clone(),
                    parsed_agent_id.parameters.clone(),
                )
                .map_err(|err| anyhow::anyhow!("{err}"))?
                .try_into()
                .map_err(anyhow::Error::msg)?,
            ),
            component_id: Some(component.id.into()),
            method_name: None,
            allow_streams: false,
            captured_method_input: None,
            input: None,
            mode: AgentInvocationMode::Lookup as i32,
            schedule_at: None,
            idempotency_key: Some(idempotency_key.into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            context: None,
            caller: Some(callers::anonymous().into()),
            freshness_disposition: InvocationFreshnessDisposition::MayExist as i32,
            config: Vec::new(),
            attempt_id: None,
            expected_callee_fingerprint: None,
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            external_tool: None,
            request_key: None,
        })
        .await?;
    assert!(
        executor.worker_is_cached(&owned_agent_id).await,
        "the lookup should leave a suspended worker behind"
    );

    // No invocation runs on the suspended worker, so no teardown drains what it commits. That is
    // the state a crash leaves, with the worker already cached over it.
    executor
        .commit_oplog_entry_bypassing_worker_status(&agent_id, OplogEntry::suspend())
        .await?;
    assert!(
        ephemeral_layer_rows(deps, &context, &agent_id).await? > 0,
        "the committed entry should be in an ephemeral compressed layer"
    );

    tokio::time::sleep(CACHED_WINDOW).await;
    assert!(
        executor.worker_is_cached(&owned_agent_id).await,
        "the suspended worker should still be cached inside its TTL"
    );
    assert!(
        ephemeral_layer_rows(deps, &context, &agent_id).await? > 0,
        "the sweep should leave the entry alone while the worker is cached"
    );

    poll_until(
        SETTLE_TIMEOUT,
        POLL_INTERVAL,
        "the sweep to archive the stranded entry",
        || async {
            let rows = ephemeral_layer_rows(deps, &context, &agent_id).await?;
            Ok(if rows == 0 {
                Ok(())
            } else {
                Err(format!("layer rows: {rows}"))
            })
        },
    )
    .await?;
    Ok(())
}
