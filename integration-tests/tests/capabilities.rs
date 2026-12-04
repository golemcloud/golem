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

//! End-to-end RPC round-trip of host-managed capabilities, asserting that
//! received capabilities remain usable while external operation logs redact them.

use crate::Tracing;
use anyhow::anyhow;
use golem_common::model::AgentStatus;
use golem_common::model::oplog::public_oplog_entry::AgentInvocationStartedParams;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::quota::{EnforcementAction, TimePeriod};
use golem_common::schema::SchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{
    TestDsl, TestDslExtended, original_native_method_input, poll_until,
};
use integration_tests::agents::lookup_keyed_agent;
use integration_tests::quota::{CallCounter, provision_rate_resource};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

const QUOTA_TOKEN_PLACEHOLDER: &str = "<redacted: quota-token>";

/// How long the test waits for the HTTP calls of both agents.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the test waits for an agent to become idle or suspended after its calls.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the final call-count check reads the count.
const CALL_COUNT_POLL: Duration = Duration::from_millis(10);

/// Returns the externally redacted argument record of the first
/// `AgentInvocationStarted` entry of the given agent method.
fn started_input_fields(oplog: &[PublicOplogEntryWithIndex], method: &str) -> Vec<SchemaValue> {
    let typed = oplog
        .iter()
        .find_map(|e| match &e.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::AgentMethodInvocation(params),
                ..
            }) if params.method_name == method => Some(&params.function_input),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no AgentInvocationStarted entry for {method}"));
    match original_native_method_input(typed).unwrap() {
        SchemaValue::Record { fields } => fields,
        other => panic!("expected record input value for {method}, got {other:?}"),
    }
}

/// A `QuotaToken` capability split off and sent to a second agent over RPC must
/// be reconstructed into a live lease on the receiver side (proven by the
/// receiver successfully reserving and making HTTP calls), while the external
/// operation log redacts the live token snapshot.
#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn quota_token_capability_round_trips_and_is_redacted(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let client = user.registry_service_client().await;

    provision_rate_resource(
        &client,
        &env.id.0,
        "cap-rpc-rate",
        4,
        4,
        TimePeriod::Hour,
        EnforcementAction::Throttle,
    )
    .await?;

    let calls = CallCounter::start().await?;

    let component = user
        .component(&env.id, "golem_it_agent_sdk_rust_release")
        .name("golem-it:agent-sdk-rust")
        .store()
        .await?;

    let sender = agent_key!("QuotaRpcSender", "cap-rpc-sender");
    let sender_sys = user.start_agent(&component.id, sender.clone()).await?;

    user.invoke_agent(
        &component,
        &sender,
        "split_and_loop",
        data_value!(
            "cap-rpc-rate".to_string(),
            4u64,
            2u64,
            "localhost".to_string(),
            calls.port(),
            // Each agent can make at most two calls, so reaching four requires
            // the receiver to use the transferred token. Expected-use is not a call cap.
            2u64
        ),
    )
    .await?;

    calls.wait_for(4, CALL_TIMEOUT).await?;

    user.wait_for_statuses(
        &sender_sys,
        &[AgentStatus::Idle, AgentStatus::Suspended],
        IDLE_TIMEOUT,
    )
    .await?;

    let receiver = lookup_keyed_agent(
        &user,
        &component,
        &agent_key!("QuotaRpcReceiver", "cap-rpc-sender-receiver"),
    )
    .await?;
    user.wait_for_statuses(
        &receiver,
        &[AgentStatus::Idle, AgentStatus::Suspended],
        IDLE_TIMEOUT,
    )
    .await?;

    poll_until(
        CALL_TIMEOUT,
        CALL_COUNT_POLL,
        "all quota-token HTTP calls",
        || async {
            let count = calls.count();
            Ok(if count >= 4 {
                Ok(())
            } else {
                Err(format!("received {count}"))
            })
        },
    )
    .await?;

    // Reconstruction on the receiver side: the split token was rebuilt into a
    // live lease, so the receiver could reserve and issue its HTTP calls. The
    // burst capacity of 4 is shared across both agents.
    let total = calls.count();
    drop(calls);
    assert_eq!(
        total, 4,
        "expected 4 total HTTP calls from the shared, reconstructed quota token"
    );

    // The external operation log must not expose the authoritative snapshot
    // even though the receiver successfully used the transferred token.
    let receiver_oplog = user.get_oplog(&receiver, OplogIndex::INITIAL).await?;
    let input_fields = started_input_fields(&receiver_oplog, "reserve_and_call_in_loop");
    let token_value = input_fields
        .first()
        .ok_or_else(|| anyhow!("reserve_and_call_in_loop: missing token argument"))?;
    assert_eq!(
        token_value,
        &SchemaValue::String(QUOTA_TOKEN_PLACEHOLDER.to_string()),
        "reserve_and_call_in_loop: external operation log must redact the quota token"
    );

    Ok(())
}
