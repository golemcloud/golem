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
use golem_common::model::oplog::types::RecordedRpcResult;
use golem_common::serialization::{decode, serialize};
use test_r::{test, timeout};

/// A denial text that names the owner of the target, in the form that the host recorded before
/// it rendered every denied agent permission as `Access denied`.
const OLD_DENIAL_TEXT: &str = "The permission target Agent(ClassPermissionTarget { verb: Some(Invoke), owner: Agent { account: AccountEmail(\"test@golem\"), application: ApplicationName(\"test-app\"), environment: EnvironmentName(\"test-env\"), component: ComponentName(\"golem-it:host-api-tests\"), agent: AgentTypeWildcard(AgentTypeName(\"GolemHostApi\")) }, resource: Any }) is not allowed";

/// The index of the stored `End` of the denied RPC call at `start_index`, and the bytes of that
/// `End` with `text` as its denial text. The `End` holds the response of `upsert`,
/// `invoke-and-await` or `schedule`.
fn end_with_denial_text(
    rows: &[(u64, Vec<u8>)],
    start_index: OplogIndex,
    text: &str,
) -> (u64, Vec<u8>) {
    let (index, mut end) = decoded_after(rows, start_index.as_u64())
        .into_iter()
        .find(|(_, entry)| {
            matches!(entry, OplogEntry::End { start_index: index, .. } if *index == start_index)
        })
        .expect("the denied call has a stored End");
    let OplogEntry::End {
        response: Some(payload),
        ..
    } = &mut end
    else {
        panic!("the End has a response: {end:?}");
    };
    let OplogPayload::SerializedInline { bytes, .. } = payload else {
        panic!("the response is stored inline: {payload:?}");
    };
    let mut response = decode::<HostResponse>(bytes).expect("the stored response decodes");
    let details = match &mut response {
        HostResponse::GolemRpcCreate(created) => match &mut created.result {
            Err(SerializableRpcError::Denied { details }) => details,
            result => panic!("the upsert End records a denial: {result:?}"),
        },
        HostResponse::GolemRpcInvokeAndAwait(awaited) => match &mut awaited.result {
            RecordedRpcResult::Inline(Err(SerializableRpcError::Denied { details })) => details,
            result => panic!("the invoke-and-await End records a denial: {result:?}"),
        },
        HostResponse::GolemRpcInvocationAccepted(accepted) => match &mut accepted.result {
            Err(SerializableRpcError::Denied { details }) => details,
            result => panic!("the schedule End records a denial: {result:?}"),
        },
        other => panic!("the End holds an RPC response: {other:?}"),
    };
    assert_rpc_denial_text(details, "the recorded End");
    *details = text.to_string();
    *payload = OplogPayload::SerializedInline {
        bytes: serialize(&response).expect("the response encodes"),
        cached: None,
    };
    (index, serialize(&end).expect("the entry encodes"))
}

/// The bytes of the stored `Start` at `start_index`, with `text` as its denial text.
fn start_with_denial_text(rows: &[(u64, Vec<u8>)], start_index: OplogIndex, text: &str) -> Vec<u8> {
    let (_, bytes) = rows
        .iter()
        .find(|(index, _)| *index == start_index.as_u64())
        .expect("the denied call has a stored Start");
    let mut start = decode::<OplogEntry>(bytes).expect("the stored Start decodes");
    let OplogEntry::Start {
        denial: Some(denial),
        ..
    } = &mut start
    else {
        panic!("the Start records a denial: {start:?}");
    };
    assert_rpc_denial_text(denial, "the recorded Start");
    *denial = text.to_string();
    serialize(&start).expect("the entry encodes")
}

/// A caller that keeps an RPC handle, after the replay of a denied call through that handle. The
/// stored `Start` and `End` of the call held the old text when the replay ran.
struct ReplayedKeptHandleDenial {
    executor: TestWorkerExecutor,
    caller_worker: OwnedAgentId,
    target_worker: OwnedAgentId,
    caller_before: Vec<PublicOplogEntryWithIndex>,
    target_before: Vec<PublicOplogEntryWithIndex>,
    /// What the guest gets when the replayed invocation runs to its end.
    replayed: Result<(), String>,
}

/// Denies the call `function_name` that the guest method `method` makes through a kept RPC
/// handle. Then it writes the old text into the stored `Start` and `End` of that call, reverts
/// the caller to that `End`, and invokes the denied invocation again with its idempotency key.
async fn replay_a_kept_handle_denial_with_the_old_text(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    method: &str,
    function_name: &str,
) -> anyhow::Result<ReplayedKeptHandleDenial> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let executor = start_primary_only_executor(deps, &context, authority.clone()).await?;
    let RevokedKeptRpcHandle {
        test:
            ScopeCardTest {
                context,
                authority,
                executor,
            },
        component,
        caller,
        caller_worker,
        target_worker,
        caller_before,
        target_before,
        ..
    } = revoke_a_caller_that_keeps_an_rpc_handle(
        ScopeCardTest {
            context,
            authority,
            executor,
        },
        host_api_tests,
    )
    .await?;
    let invocation_key = IdempotencyKey::fresh();
    let denied = executor
        .invoke_and_await_typed_with_key::<Result<(), String>>(
            &component,
            &caller,
            &invocation_key,
            method,
            data_value!("get_self_uri"),
        )
        .await?;
    assert_guest_rpc_denial(&denied, "the denied call");
    let denied_oplog = settled_oplog(&executor, &caller_worker).await?;
    let starts = denied_oplog[caller_before.len()..].starts_of(function_name);
    assert_eq!(starts.len(), 1, "the denied call records one call");
    let start_index = starts[0].oplog_index;
    executor
        .wait_for_status(&caller_worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.release().await?;

    let stored = StoredOplogRows::open(deps, &context, &caller_worker).await?;
    let rows = stored.rows().await?;
    let old_start = start_with_denial_text(&rows, start_index, OLD_DENIAL_TEXT);
    let (end_index, old_end) = end_with_denial_text(&rows, start_index, OLD_DENIAL_TEXT);
    stored.replace(start_index.as_u64(), &old_start).await?;
    stored.replace(end_index, &old_end).await?;

    let executor = start_primary_only_executor(deps, &context, authority).await?;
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
            method,
            data_value!("get_self_uri"),
        )
        .await?;
    Ok(ReplayedKeptHandleDenial {
        executor,
        caller_worker,
        target_worker,
        caller_before,
        target_before,
        replayed,
    })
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
        end_with_denial_text(&stored.rows().await?, upsert_start, OLD_DENIAL_TEXT);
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

/// A caller records the denial of an `invoke-and-await` through a kept RPC handle, and the stored
/// `Start` and `End` of that call then hold the old text. The replay of that call must give the
/// guest the recorded old text. It must not decide the call again or invoke the target.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_recorded_kept_handle_call_denial_with_the_old_text_replays_unchanged(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let replay = replay_a_kept_handle_denial_with_the_old_text(
        deps,
        last_unique_id,
        host_api_tests,
        "kept_agent_rpc_invoke_and_await_result",
        RPC_INVOKE_AND_AWAIT,
    )
    .await?;

    assert_eq!(
        replay.replayed,
        Err(format!("RpcError::Denied({OLD_DENIAL_TEXT:?})")),
        "the guest must get the recorded text of the call denial"
    );
    let caller_after = settled_oplog(&replay.executor, &replay.caller_worker).await?;
    assert_eq!(
        caller_after[replay.caller_before.len()..]
            .starts_of(RPC_INVOKE_AND_AWAIT)
            .len(),
        1,
        "replay must use the recorded call and not open the call again"
    );
    let target_after = settled_oplog(&replay.executor, &replay.target_worker).await?;
    assert_eq!(
        target_after[replay.target_before.len()..].count_of(|entry| matches!(
            entry,
            PublicOplogEntry::PendingAgentInvocation(_)
                | PublicOplogEntry::AgentInvocationStarted(_)
        )),
        0,
        "the replayed call denial must not enqueue or start a target invocation"
    );
    Ok(())
}

/// A caller records the denial of a `schedule` through a kept RPC handle, and the stored `Start`
/// and `End` of that call then hold the old text. The replay of that call must give the guest the
/// recorded old text. It must not decide the call again or schedule an invocation of the target.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_recorded_kept_handle_schedule_denial_with_the_old_text_replays_unchanged(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let replay = replay_a_kept_handle_denial_with_the_old_text(
        deps,
        last_unique_id,
        host_api_tests,
        "kept_agent_rpc_schedule_result",
        RPC_SCHEDULE,
    )
    .await?;

    assert_eq!(
        replay.replayed,
        Err(format!("RpcError::Denied({OLD_DENIAL_TEXT:?})")),
        "the guest must get the recorded text of the schedule denial"
    );
    let caller_after = settled_oplog(&replay.executor, &replay.caller_worker).await?;
    assert_eq!(
        caller_after[replay.caller_before.len()..]
            .starts_of(RPC_SCHEDULE)
            .len(),
        1,
        "replay must use the recorded schedule and not open the call again"
    );
    let target_after = settled_oplog(&replay.executor, &replay.target_worker).await?;
    assert_eq!(
        target_after[replay.target_before.len()..].count_of(|entry| matches!(
            entry,
            PublicOplogEntry::PendingAgentInvocation(_)
                | PublicOplogEntry::AgentInvocationStarted(_)
        )),
        0,
        "the replayed schedule denial must not enqueue or start a target invocation"
    );
    Ok(())
}
