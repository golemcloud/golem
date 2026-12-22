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

//! A tool body's own trap abandons its nested native result observer during owned repair
//! readiness. The primary handles the tool failure and remains usable.

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, RESTART_CALL_TIMEOUT, RustProviderFixture, StreamEvidence,
    TOOL_OUTPUT_WRITE_FN, assert_no_error_entries, nearest_entity_body,
};
use super::*;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use test_r::test;

const OBSERVER: &str = "golem::tool::internal::await-invoke-results";
const MODE: &str = "nested-observer-trap";

fn assert_retained_history(
    before: &[PublicOplogEntryWithIndex],
    after: &[PublicOplogEntryWithIndex],
) -> anyhow::Result<()> {
    assert!(after.len() >= before.len());
    assert_eq!(
        serde_json::to_value(before)?,
        serde_json::to_value(&after[..before.len()])?,
        "reconstruction changes no committed entry"
    );
    for function in [ENTITY_INVOKE_FN, TOOL_OUTPUT_WRITE_FN, OBSERVER] {
        assert_eq!(
            after.starts_of(function).len(),
            before.starts_of(function).len(),
            "reconstruction appended another {function}"
        );
    }
    assert_no_error_entries(after, "the isolated tool trap and its reconstruction");
    OplogRules::of(after)
        .calls(Calls::all())
        .each_has(Terminals::at_most(1))
        .check();
    Ok(())
}

fn assert_trapped_body_and_abandoned_observer(
    entries: &[PublicOplogEntryWithIndex],
    body: OplogIndex,
    observer: OplogIndex,
    child: OplogIndex,
) -> anyhow::Result<()> {
    let body_call = entries.call(body);
    assert_eq!(body_call.terminal_count(), 1);
    let terminal: PublicToolOperationTerminal = body_call.end_response()?;
    assert_eq!(
        terminal.body_execution,
        SerializableEntityBodyExecution::Trapped
    );
    assert!(matches!(
        terminal.result,
        Err(SerializableToolRpcError::RemoteInternalError(ref details))
            if details.contains("unreachable")
    ));
    let observer_call = entries.call(observer);
    assert_eq!(
        observer_call.terminal_count(),
        0,
        "tool-trap abandonment must not synthesize either End or Cancelled"
    );
    assert!(observer_call.deliveries.is_empty());
    assert!(observer_call.discards.is_empty());
    let child_call = entries.call(child);
    assert_eq!(child_call.terminal_count(), 1);
    let child_terminal: PublicToolOperationTerminal = child_call.end_response()?;
    assert_eq!(
        child_terminal.body_execution,
        SerializableEntityBodyExecution::Executed
    );
    assert!(
        child_terminal.result.is_ok(),
        "the nested principal body succeeded"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn tool_body_trap_abandons_owned_observer_at_repair_readiness(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
            .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "owned-observer-tool-trap");
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let live_executor = executor.clone();
    let live_caller = fixture.caller.clone();
    let live_agent = agent.clone();
    let live_key = key.clone();
    let live = tokio::spawn(async move {
        live_executor
            .invoke_and_await_agent_with_key(
                &live_caller,
                &live_agent,
                &live_key,
                "collect",
                data_value!(MODE, Vec::<u8>::new(), 1_u32),
            )
            .await
    });

    // The caller's observer already owns its Start. Arm the targeted End gate only now, so
    // it selects the nested observer's next Start, not the primary's outer observer.
    let before_child = checkpoints.reach("observer-trap-before-child").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &before_child).await?;
    let initial = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let body = nearest_entity_body(&initial, before_child.oplog_index)
        .expect("the checkpoint belongs to the outer tool body");
    assert_eq!(initial.starts_of(OBSERVER).len(), 1);
    let (end_entered, end_release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemToolAwaitInvokeResults,
        true,
    );
    executor
        .complete_promise_at(&worker, before_child.oplog_index)
        .await?;
    let before_panic = checkpoints.reach("observer-trap-before-panic").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &before_panic).await?;
    within(
        SETTLE_TIMEOUT,
        "the nested observer's held End",
        end_entered,
    )
    .await??;
    executor.commit_oplog(&worker.agent_id).await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(history.starts_of(OBSERVER).len(), 2);
    assert_eq!(history.starts_of(ENTITY_INVOKE_FN).len(), 2);
    assert_eq!(history.starts_of(TOOL_OUTPUT_WRITE_FN).len(), 1);
    let invocations = history.method_starts("collect");
    assert_eq!(invocations.len(), 1);
    let invocation_start = invocations[0].oplog_index;
    assert_eq!(
        nearest_entity_body(&history, before_panic.oplog_index),
        Some(body)
    );
    let nested_observers = history
        .starts_of(OBSERVER)
        .into_iter()
        .filter(|entry| nearest_entity_body(&history, entry.oplog_index) == Some(body))
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let [observer] = nested_observers.as_slice() else {
        anyhow::bail!("expected one observer inside the outer tool: {nested_observers:?}");
    };
    let observer = *observer;
    let children = history
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .filter(|entry| nearest_entity_body(&history, entry.oplog_index) == Some(body))
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let [child] = children.as_slice() else {
        anyhow::bail!("expected one native nested tool body: {children:?}");
    };
    let child = *child;
    assert_eq!(
        history.call(observer).terminal_count(),
        0,
        "the fail=true End gate holds before enqueueing the nested observer End"
    );
    assert_eq!(history.call(child).ends.len(), 1);
    assert_eq!(history.call(body).terminal_count(), 0);
    assert_no_error_entries(&history, "the nested observer crash prefix");

    let crash = executor.signal_simulated_crash(&worker.agent_id).await?;
    drop(end_release);
    within(
        RESTART_CALL_TIMEOUT,
        "discarding the live tool Stores",
        crash,
    )
    .await??;
    live.abort();

    let mut disposals = executor.probe_entity_store_disposal(&worker.agent_id);
    let mut readiness = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "await-invoke-results",
        ReplayAdmissionStage::BeforeToolObserverRepairReadiness,
    );
    let replay = executor.invoke_and_await_agent_with_key(
        &fixture.caller,
        &agent,
        &key,
        "collect",
        data_value!(MODE, Vec::<u8>::new(), 1_u32),
    );
    tokio::pin!(replay);
    within(RESTART_CALL_TIMEOUT, "the child's owned observer repair readiness", async {
        tokio::select! {
            _ = readiness.entered() => Ok(()),
            result = &mut replay => anyhow::bail!("invocation returned before owned repair readiness: {result:?}"),
        }
    }).await??;
    executor.commit_oplog(&worker.agent_id).await?;
    let held = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_retained_history(&history, &held)?;
    assert_eq!(held.call(observer).terminal_count(), 0);
    assert_eq!(held.call(body).terminal_count(), 0);

    // No native cancellation is requested. The provider body panics inside its own Store;
    // normal trapped-body disposal must classify its pending owned observer as abandoned.
    executor
        .complete_promise_at(&worker, before_panic.oplog_index)
        .await?;
    let result: StreamEvidence = within(
        RESTART_CALL_TIMEOUT,
        "the isolated tool trap with observer readiness still held",
        &mut replay,
    )
    .await??
    .into_typed()?;
    assert_ne!(result.completion, "ok");
    within(
        RESTART_CALL_TIMEOUT,
        "physical disposal of the trapped tool Store",
        async {
            while let Some(disposed) = disposals.recv().await {
                if disposed == body {
                    return Ok(());
                }
            }
            anyhow::bail!("the disposal probe ended without the trapped body");
        },
    )
    .await??;
    executor.commit_oplog(&worker.agent_id).await?;
    let trapped = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_retained_history(&held, &trapped)?;
    assert_trapped_body_and_abandoned_observer(&trapped, body, observer, child)?;
    assert!(
        trapped
            .iter()
            .any(|entry| entry.oplog_index > invocation_start
                && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))),
        "the primary handled the tool trap rather than trapping itself"
    );
    readiness.release();

    let mut previous = trapped;
    for reconstruction in 1..=2 {
        let (prepared, release) = executor.gate_next_prepared_instance(&worker.agent_id);
        let crash = executor.signal_simulated_crash(&worker.agent_id).await?;
        within(RESTART_CALL_TIMEOUT, "discarding the settled Store", crash).await??;
        let probe =
            executor.invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!());
        tokio::pin!(probe);
        within(RESTART_CALL_TIMEOUT, "reconstructing the trapped body", async {
            tokio::select! {
                biased;
                result = prepared => { result?; Ok(()) },
                result = &mut probe => anyhow::bail!("probe bypassed trapped-body reconstruction: {result:?}"),
            }
        }).await??;
        drop(release);
        let result: String = within(
            RESTART_CALL_TIMEOUT,
            format!("the live probe after trapped-body reconstruction {reconstruction}"),
            &mut probe,
        )
        .await??
        .into_typed()?;
        assert_eq!(result, "replayed");
        executor.commit_oplog(&worker.agent_id).await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_retained_history(&previous, &entries)?;
        assert_trapped_body_and_abandoned_observer(&entries, body, observer, child)?;
        assert!(
            checkpoints.try_next().is_none(),
            "trapped-body replay repeated checkpoint HTTP effects"
        );
        previous = entries;
    }
    executor.delete_worker(&worker).await?;
    Ok(())
}
