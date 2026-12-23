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

//! Native nested tool cancellation after body reconstruction, while the owned result observer
//! classifies history or waits for incomplete-call repair readiness.

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, RESTART_CALL_TIMEOUT, RustProviderFixture,
    TOOL_OUTPUT_WRITE_FN, assert_no_error_entries,
};
use super::*;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use test_r::test;

const OBSERVER: &str = "golem::tool::internal::await-invoke-results";
const METHOD: &str = "cancel_principal_after_checkpoint";

#[derive(Clone, Copy, Debug)]
enum Window {
    TerminalResolution,
    IncompleteResolution,
    IncompleteReadiness,
    TeardownAtReadiness,
}

impl Window {
    fn incomplete(self) -> bool {
        !matches!(self, Self::TerminalResolution)
    }

    fn stage(self) -> ReplayAdmissionStage {
        match self {
            Self::TerminalResolution | Self::IncompleteResolution => {
                ReplayAdmissionStage::BeforeToolObserverReplayResolution
            }
            Self::IncompleteReadiness | Self::TeardownAtReadiness => {
                ReplayAdmissionStage::BeforeToolObserverRepairReadiness
            }
        }
    }
}

fn assert_prefix(
    before: &[PublicOplogEntryWithIndex],
    after: &[PublicOplogEntryWithIndex],
) -> anyhow::Result<()> {
    assert!(after.len() >= before.len(), "history was truncated");
    assert_eq!(
        serde_json::to_value(before)?,
        serde_json::to_value(&after[..before.len()])?,
        "reconstruction must retain the entries, not just their indices"
    );
    Ok(())
}

fn assert_no_repeated_body_effects(
    before: &[PublicOplogEntryWithIndex],
    after: &[PublicOplogEntryWithIndex],
) {
    for function in [ENTITY_INVOKE_FN, TOOL_OUTPUT_WRITE_FN, OBSERVER] {
        assert_eq!(
            after.starts_of(function).len(),
            before.starts_of(function).len(),
            "reconstruction appended another {function}"
        );
    }
    assert_no_error_entries(after, "owned observer reconstruction");
    OplogRules::of(after)
        .calls(Calls::all())
        .each_has(Terminals::at_most(1))
        .check();
}

async fn observer_replay_window(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    window: Window,
) -> anyhow::Result<()> {
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
            .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, format!("observer-{window:?}"));
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;

    // enqueue_add with fail=false reserves the End before holding its receipt. With fail=true
    // it holds before enqueueing anything. Neither receipt is released into the live Store.
    let (end_entered, end_release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemToolAwaitInvokeResults,
        window.incomplete(),
    );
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
                METHOD,
                data_value!(),
            )
            .await
    });
    let before_cancel = checkpoints.reach("observer-before-cancel").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &before_cancel).await?;
    within(SETTLE_TIMEOUT, "the live observer End receipt", end_entered).await??;
    executor.commit_oplog(&worker.agent_id).await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts = history.starts_of(OBSERVER);
    assert_eq!(starts.len(), 1, "one native nested result observer");
    let observer = starts[0].oplog_index;
    let record = history.call(observer);
    assert_eq!(record.ends.len(), usize::from(!window.incomplete()));
    assert!(record.cancellations.is_empty());
    assert!(record.deliveries.is_empty());
    assert!(record.discards.is_empty());
    assert_eq!(history.starts_of(ENTITY_INVOKE_FN).len(), 1);
    assert_eq!(history.starts_of(TOOL_OUTPUT_WRITE_FN).len(), 1);
    assert_no_error_entries(&history, "the committed crash prefix");

    let crash = executor.signal_simulated_crash(&worker.agent_id).await?;
    drop(end_release);
    within(
        RESTART_CALL_TIMEOUT,
        "discarding the live Store after signalling loss at the held receipt",
        crash,
    )
    .await??;
    live.abort();

    let mut gate = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "await-invoke-results",
        window.stage(),
    );
    let replay = executor.invoke_and_await_agent_with_key(
        &fixture.caller,
        &agent,
        &key,
        METHOD,
        data_value!(),
    );
    tokio::pin!(replay);
    within(RESTART_CALL_TIMEOUT, "the owned observer replay boundary", async {
        tokio::select! {
            _ = gate.entered() => Ok(()),
            result = &mut replay => anyhow::bail!("replay returned before the owned boundary: {result:?}"),
        }
    }).await??;
    executor.commit_oplog(&worker.agent_id).await?;
    let held = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_prefix(&history, &held)?;
    assert_no_repeated_body_effects(&history, &held);
    assert_eq!(
        held.call(observer).terminal_count(),
        record.terminal_count()
    );

    if matches!(window, Window::TeardownAtReadiness) {
        // This Store never receives guest cancellation. Its pending owned wait is abandoned
        // during teardown, which cannot manufacture a Cancelled for an incomplete observer.
        let crash = executor.signal_simulated_crash(&worker.agent_id).await?;
        gate.release();
        within(
            RESTART_CALL_TIMEOUT,
            "discarding the replay Store signalled at repair readiness",
            crash,
        )
        .await??;
        executor.commit_oplog(&worker.agent_id).await?;
        let abandoned = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_prefix(&held, &abandoned)?;
        assert_no_repeated_body_effects(&history, &abandoned);
        assert_eq!(abandoned.call(observer).terminal_count(), 0);
        // A fresh reconstruction repairs this same Start; it must not need the old gate.
        executor
            .complete_promise_at(&worker, before_cancel.oplog_index)
            .await?;
        let resumed = executor.invoke_and_await_agent_with_key(
            &fixture.caller,
            &agent,
            &key,
            METHOD,
            data_value!(),
        );
        tokio::pin!(resumed);
        let after_cancel = within(RESTART_CALL_TIMEOUT, "the repaired invocation checkpoint", async {
            tokio::select! {
                checkpoint = checkpoints.reach("observer-after-cancel") => checkpoint,
                result = &mut resumed => anyhow::bail!("returned before the result checkpoint: {result:?}"),
            }
        }).await??;
        executor
            .complete_promise_at(&worker, after_cancel.oplog_index)
            .await?;
        within(
            RESTART_CALL_TIMEOUT,
            "the repaired invocation",
            &mut resumed,
        )
        .await??;
    } else {
        executor
            .complete_promise_at(&worker, before_cancel.oplog_index)
            .await?;
        // This checkpoint follows cancellation of the real native import and observation of
        // its cancelled result. The owned task is still held at the selected boundary.
        let after_cancel = within(RESTART_CALL_TIMEOUT, "guest cancellation with the owned gate held", async {
            tokio::select! {
                checkpoint = checkpoints.reach("observer-after-cancel") => checkpoint,
                result = &mut replay => anyhow::bail!("returned before the cancellation checkpoint: {result:?}"),
            }
        }).await??;
        wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &after_cancel).await?;
        executor.commit_oplog(&worker.agent_id).await?;
        let cancelled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_prefix(&history, &cancelled)?;
        assert_no_repeated_body_effects(&history, &cancelled);
        match window {
            Window::TerminalResolution | Window::IncompleteResolution => {
                assert_eq!(
                    cancelled.call(observer).terminal_count(),
                    record.terminal_count(),
                    "disposal cannot choose a terminal before historical classification"
                );
            }
            Window::IncompleteReadiness => {
                poll_until(
                    SETTLE_TIMEOUT,
                    Duration::from_millis(20),
                    "the cancellation without releasing readiness",
                    || async {
                        executor.commit_oplog(&worker.agent_id).await?;
                        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                        let call = entries.call(observer);
                        assert!(call.ends.is_empty());
                        assert!(call.cancellations.len() <= 1);
                        Ok(if call.cancellations.len() == 1 {
                            Ok(())
                        } else {
                            Err("owned cancellation has not drained".to_string())
                        })
                    },
                )
                .await?;
            }
            Window::TeardownAtReadiness => unreachable!(),
        }
        if !matches!(window, Window::IncompleteReadiness) {
            gate.release();
        }
        executor
            .complete_promise_at(&worker, after_cancel.oplog_index)
            .await?;
        let cancelled: bool = within(
            RESTART_CALL_TIMEOUT,
            "the cancelled nested call",
            &mut replay,
        )
        .await??
        .into_typed()?;
        assert!(
            cancelled,
            "the guest cancelled the native import while its observer was held"
        );
        if matches!(window, Window::IncompleteReadiness) {
            gate.release();
        }
    }

    executor.commit_oplog(&worker.agent_id).await?;
    let settled = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_prefix(&history, &settled)?;
    assert_no_repeated_body_effects(&history, &settled);
    let terminal = settled.call(observer);
    assert_eq!(terminal.terminal_count(), 1);
    if matches!(window, Window::TerminalResolution) {
        assert_eq!(terminal.ends.len(), 1);
        assert!(terminal.cancellations.is_empty());
    } else if !matches!(window, Window::TeardownAtReadiness) {
        assert!(terminal.ends.is_empty());
        assert_eq!(terminal.cancellations.len(), 1);
    }

    // Each fresh primary reconstruction preserves the observer history without appending
    // another terminal. The second reconstruction also checks the first replay's new history.
    let mut previous = settled;
    for _ in 0..2 {
        let (prepared, release) = executor.gate_next_prepared_instance(&worker.agent_id);
        let crash = executor.signal_simulated_crash(&worker.agent_id).await?;
        within(RESTART_CALL_TIMEOUT, "discarding the settled Store", crash).await??;
        let probe =
            executor.invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!());
        tokio::pin!(probe);
        within(RESTART_CALL_TIMEOUT, "reconstructing the settled observer", async {
            tokio::select! {
                biased;
                result = prepared => { result?; Ok(()) },
                result = &mut probe => anyhow::bail!("probe bypassed observer reconstruction: {result:?}"),
            }
        }).await??;
        drop(release);
        let result: String = within(
            RESTART_CALL_TIMEOUT,
            "the live reconstruction probe",
            &mut probe,
        )
        .await??
        .into_typed()?;
        assert_eq!(result, "replayed");
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_prefix(&previous, &entries)?;
        assert_no_repeated_body_effects(&history, &entries);
        assert_eq!(entries.call(observer).terminal_count(), 1);
        assert_eq!(
            entries.call(observer).ends.len(),
            previous.call(observer).ends.len()
        );
        assert_eq!(
            entries.call(observer).cancellations.len(),
            previous.call(observer).cancellations.len()
        );
        assert!(
            checkpoints.try_next().is_none(),
            "reconstruction repeated checkpoint HTTP effects"
        );
        previous = entries;
    }
    executor.delete_worker(&worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn owned_tool_observer_preserves_terminal_while_cancelled_during_resolution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    observer_replay_window(
        last_unique_id,
        deps,
        provider,
        caller,
        Window::TerminalResolution,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn owned_tool_observer_cancels_incomplete_only_after_resolution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    observer_replay_window(
        last_unique_id,
        deps,
        provider,
        caller,
        Window::IncompleteResolution,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn owned_tool_observer_cancels_without_releasing_repair_readiness(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    observer_replay_window(
        last_unique_id,
        deps,
        provider,
        caller,
        Window::IncompleteReadiness,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn owned_tool_observer_teardown_retains_incomplete_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    observer_replay_window(
        last_unique_id,
        deps,
        provider,
        caller,
        Window::TeardownAtReadiness,
    )
    .await
}
