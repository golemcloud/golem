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

//! An RPC denial is an outcome that the caller records. The text of an older denial names the
//! owner of the target. Replay of a caller whose oplog holds such a text returns the recorded text
//! to the guest. It does not decide the call again, and it does not render the text again.

use super::unreadable_card_replay::start_primary_only_executor;
use super::*;
use crate::unreadable_call_paths::{StoredOplogRows, decoded_after};
use golem_common::model::oplog::OplogPayload;
use golem_common::serialization::{decode, serialize};
use test_r::{test, timeout};

/// A denial text that names the owner of the target, in the form that the host recorded before
/// it rendered every denied agent permission as `Access denied`.
const OLD_DENIAL_TEXT: &str = "The permission target Agent(ClassPermissionTarget { verb: Some(Invoke), owner: Agent { account: AccountEmail(\"test@golem\"), application: ApplicationName(\"test-app\"), environment: EnvironmentName(\"test-env\"), component: ComponentName(\"golem-it:host-api-tests\"), agent: AgentTypeWildcard(AgentTypeName(\"GolemHostApi\")) }, resource: Any }) is not allowed";

/// The index of the stored `End` of the denied `upsert` call at `start_index`, and the bytes of
/// that `End` with `text` as its denial text.
fn upsert_end_with_denial_text(
    rows: &[(u64, Vec<u8>)],
    start_index: OplogIndex,
    text: &str,
) -> (u64, Vec<u8>) {
    let (index, mut end) = decoded_after(rows, start_index.as_u64())
        .into_iter()
        .find(|(_, entry)| {
            matches!(entry, OplogEntry::End { start_index: index, .. } if *index == start_index)
        })
        .expect("the denied upsert has a stored End");
    let OplogEntry::End {
        response: Some(payload),
        ..
    } = &mut end
    else {
        panic!("the upsert End has a response: {end:?}");
    };
    let OplogPayload::SerializedInline { bytes, .. } = payload else {
        panic!("the upsert response is stored inline: {payload:?}");
    };
    let HostResponse::GolemRpcCreate(mut response) =
        decode::<HostResponse>(bytes).expect("the stored response decodes")
    else {
        panic!("the upsert End holds an upsert response");
    };
    let Err(SerializableRpcError::Denied { details }) = &mut response.result else {
        panic!("the upsert End records a denial: {response:?}");
    };
    assert_rpc_denial_text(details, "the recorded upsert End");
    *details = text.to_string();
    *payload = OplogPayload::SerializedInline {
        bytes: serialize(&HostResponse::GolemRpcCreate(response)).expect("the response encodes"),
        cached: None,
    };
    (index, serialize(&end).expect("the entry encodes"))
}

/// A caller without an invoke grant records the denial of its `upsert`, and the stored `End` of
/// that call then holds the old text. A revert to that `End` makes the caller replay it and run
/// the rest of the invocation again. The guest must get the recorded old text, and the host must
/// not decide the creation again or create the target.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_recorded_rpc_denial_with_the_old_text_replays_unchanged(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_primary_only_executor(deps, &context, authority.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .without_default_host_permissions("GolemHostApi")
        .update_agent_provision_config("GolemHostApi", only_self_view)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "old-denial-caller");
    let target = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("GolemHostApi", "old-denial-target"),
    );
    let (_, caller_worker) = start_card_agent(&executor, &authority, &component, &caller).await?;
    let invocation_key = IdempotencyKey::fresh();
    let params = data_value!("GolemHostApi", "old-denial-target", "get_self_uri");
    let denied = executor
        .invoke_and_await_typed_with_key::<Result<(), String>>(
            &component,
            &caller,
            &invocation_key,
            "outbound_agent_rpc_invoke_and_await_result",
            params.clone(),
        )
        .await?;
    assert_guest_rpc_denial(&denied, "the denied creation");
    let denied_oplog = settled_oplog(&executor, &caller_worker).await?;
    let upsert_starts = denied_oplog.starts_of(RPC_UPSERT);
    assert_eq!(
        upsert_starts.len(),
        1,
        "the denied creation records one call"
    );
    let upsert_start = upsert_starts[0].oplog_index;
    executor
        .wait_for_status(&caller_worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.release().await?;

    let stored = StoredOplogRows::open(deps, &context, &caller_worker).await?;
    let (end_index, old_end) =
        upsert_end_with_denial_text(&stored.rows().await?, upsert_start, OLD_DENIAL_TEXT);
    stored.replace(end_index, &old_end).await?;

    let executor = start_primary_only_executor(deps, &context, authority.clone()).await?;
    executor
        .revert(
            &caller_worker,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: OplogIndex::from_u64(end_index),
            }),
        )
        .await?;
    let replayed = executor
        .invoke_and_await_typed_with_key::<Result<(), String>>(
            &component,
            &caller,
            &invocation_key,
            "outbound_agent_rpc_invoke_and_await_result",
            params,
        )
        .await?;

    assert_eq!(
        replayed,
        Err(format!("RpcError::Denied({OLD_DENIAL_TEXT:?})")),
        "the guest must get the recorded text of the denial"
    );
    assert!(
        executor.get_worker_metadata_opt(&target).await?.is_none(),
        "replay of the denial must not create the target"
    );
    assert_eq!(
        settled_oplog(&executor, &caller_worker)
            .await?
            .starts_of(RPC_UPSERT)
            .len(),
        1,
        "replay must use the recorded denial and not decide the creation again"
    );
    Ok(())
}
