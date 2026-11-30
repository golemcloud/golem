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

use super::support::{describe_public_entry, incomplete_starts_before, start_with_agent_sockets};
use super::*;
use test_r::{test, timeout};

static SINGLE_STORE_PROBE_PERMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Which oplog prefix of the recorded single-Store probe history is retained before replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SingleStoreProbePrefix {
    /// The complete recorded history.
    Complete,
    /// The prefix ending with the first direct idempotency-key `Start` (its `End` is discarded).
    FirstDirectStart,
    /// The prefix ending with the first direct idempotency-key `End`; later calls are discarded.
    FirstDirectEnd,
}

/// Where the replayed consume-body admission is paused while the guest's direct calls proceed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SingleStoreProbeGate {
    None,
    Admission(ReplayAdmissionStage),
}

/// Records a single-Store history in which a host-side response body read (an accessor durable
/// call whose scope, `Start` and `End` are appended by a host task) interleaves with direct,
/// Store-holding guest durable calls (idempotency keys), reverts the worker to the requested
/// prefix, and replays it on a fresh executor while the replayed body admission is optionally
/// paused at `gate` until the direct call has started waiting for its recorded resolution.
///
/// A correct replay must neither consume the body scope or body `Start` for a direct call,
/// nor let the Store-holding direct call wait for progress that only the paused body task
/// can make.
async fn run_single_store_http_probe(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    agent_name: &str,
    prefix: SingleStoreProbePrefix,
    gate: SingleStoreProbeGate,
) -> anyhow::Result<()> {
    use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};

    let _single_store_probe_permit = SINGLE_STORE_PROBE_PERMIT
        .acquire()
        .await
        .expect("single-store probe semaphore is not closed");
    let context = TestContext::new(last_unique_id);
    let executor =
        start_with_agent_sockets(deps, &context, TestExecutorOverrides::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let env = checkpoints.agent_env("CALLER");
    // The shape under test has the host-side body scope complete before the guest's first
    // direct call, so that the gates below (not the recording) decide how the two interleave on
    // replay. The fixture only yields between dropping the body and the first direct call; a
    // body task that is still waiting on an oplog commit when the yields run out records its
    // remaining entries after the direct `Start`. The guest cannot wait for the scope itself
    // (awaiting the trailers replays identically and would park behind the paused body
    // admission), so the recording is checked against the precondition and repeated on a fresh
    // agent when it did not produce the shape. This re-records before any replay; it never
    // retries a replay.
    const RECORDING_ATTEMPTS: usize = 3;
    let mut attempt = 0;
    let (agent, worker_id, recorded, key_start, key_end) = loop {
        attempt += 1;
        let agent_name = if attempt == 1 {
            agent_name.to_string()
        } else {
            format!("{agent_name}-recording-{attempt}")
        };
        let agent = agent_key!("ToolStreamingCaller", agent_name);
        let worker_id = executor
            .start_agent_with(&component.id, agent.clone(), env.clone(), Vec::new())
            .await?;
        let invocation = executor.invoke_and_await_agent(
            &component,
            &agent,
            "single_store_http_atomic_probe",
            data_value!(),
        );
        let release = async {
            for ordinal in 1..=8 {
                let checkpoint = checkpoints
                    .reach("single-store-http-atomic")
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "recording attempt {attempt} checkpoint {ordinal}/8 failed: {error}"
                        )
                    })?;
                checkpoint.release().map_err(|_| {
                    anyhow::anyhow!(
                        "recording attempt {attempt} checkpoint {ordinal}/8 gate was dropped"
                    )
                })?;
            }
            anyhow::Ok(())
        };
        let (_result, ()) = tokio::try_join!(invocation, release)?;
        let recorded = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        for entry in &recorded {
            eprintln!(
                "SINGLE_STORE_PROBE_RECORDED {} {}",
                entry.oplog_index,
                describe_public_entry(&entry.entry)
            );
        }
        assert!(
            !recorded.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke"
            )),
            "the probe must not involve entity Stores"
        );
        let key_start = recorded
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::api::generate_idempotency-key" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .ok_or_else(|| {
                anyhow::anyhow!("recorded direct idempotency-key Start was not found")
            })?;
        let key_end = recorded
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::End(params) if params.start_index == key_start => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("recorded direct idempotency-key End was not found"))?;
        let body_read_before_key = recorded.iter().any(|entry| {
            entry.oplog_index < key_start
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name == "http::types::response::consume-body")
        });
        let incomplete_before_key = incomplete_starts_before(&recorded, key_start);
        if body_read_before_key && incomplete_before_key.is_empty() {
            break (agent, worker_id, recorded, key_start, key_end);
        }
        eprintln!(
            "SINGLE_STORE_PROBE_RECORDING attempt {attempt}: the body scope was not complete before the first direct idempotency-key Start {key_start} (body read recorded before it: {body_read_before_key}, incomplete Starts {incomplete_before_key:?}); recording again on a fresh agent"
        );
        if attempt == RECORDING_ATTEMPTS {
            return Err(anyhow::anyhow!(
                "the single-Store probe recording did not complete the body scope before the first direct call in {RECORDING_ATTEMPTS} attempts"
            ));
        }
    };
    let retained = match prefix {
        SingleStoreProbePrefix::Complete => None,
        SingleStoreProbePrefix::FirstDirectStart => Some(key_start),
        SingleStoreProbePrefix::FirstDirectEnd => Some(key_end),
    };
    if let Some(retained) = retained {
        executor
            .revert(
                &worker_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: retained,
                }),
            )
            .await?;
    }
    drop(executor);

    let executor =
        start_with_agent_sockets(deps, &context, TestExecutorOverrides::default()).await?;
    let mut admission_gate = match gate {
        SingleStoreProbeGate::None => None,
        SingleStoreProbeGate::Admission(stage) => Some(executor.gate_next_replay_access_admission(
            &worker_id.agent_id,
            "consume-body",
            stage,
        )),
    };
    // The direct idempotency-key call waits for replay progress while body admission is paused.
    let mut direct_wait =
        executor.signal_next_direct_replay_wait(&worker_id.agent_id, "generate_idempotency-key");
    let replay = async {
        let invoke = executor.invoke_and_await_agent(
            &component,
            &agent,
            "record_native_order",
            data_value!("R"),
        );
        let coordinate = async {
            if let Some(admission_gate) = admission_gate.as_mut() {
                tokio::time::timeout(std::time::Duration::from_secs(30), admission_gate.entered())
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("replayed consume-body admission was not reached")
                    })?;
                let (function, start_index) =
                    tokio::time::timeout(std::time::Duration::from_secs(30), direct_wait.fired())
                        .await
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "the guest's direct call did not reach its replay wait while consume-body admission was paused"
                            )
                        })?;
                eprintln!(
                    "direct replay wait entered for `{function}` at {start_index} while consume-body admission is paused"
                );
                // The direct call holds the Store while waiting; the body task can only be
                // admitted once the direct call finished, so releasing the gate here does not
                // change the interleaving under test.
                admission_gate.release();
            }
            if retained.is_some() {
                // The retained prefix cuts the probe invocation, so its remainder re-executes
                // live and reaches the crash checkpoint gate for every remaining checkpoint.
                for ordinal in 1..=8 {
                    checkpoints.reach("single-store-http-atomic")
                        .await
                        .map_err(|error| {
                            anyhow::anyhow!(
                                "replay checkpoint {ordinal}/8 failed for retained prefix {prefix:?}: {error}"
                            )
                        })?
                        .release()
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "replay checkpoint {ordinal}/8 gate was dropped for retained prefix {prefix:?}"
                            )
                        })?;
                }
            }
            anyhow::Ok(())
        };
        let (result, ()) = tokio::try_join!(invoke, coordinate)?;
        Ok::<_, anyhow::Error>(result)
    };
    let replay = tokio::time::timeout(std::time::Duration::from_secs(60), replay).await;
    let repeated_checkpoint = checkpoints.try_next();
    drop(checkpoints);
    let replay = match replay {
        Ok(replay) => replay,
        Err(_) => {
            for entry in executor.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
                eprintln!(
                    "SINGLE_STORE_PROBE_TIMEOUT_OPLOG {} {}",
                    entry.oplog_index,
                    describe_public_entry(&entry.entry)
                );
            }
            return Err(anyhow::anyhow!(
                "replay of the single-Store probe history did not make progress"
            ));
        }
    };
    let output: String = replay?.into_typed()?;
    assert_eq!(output, "R");
    assert!(
        repeated_checkpoint.is_none(),
        "replay must not repeat a recorded checkpoint"
    );
    let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let last_recorded = recorded
        .last()
        .map(|entry| entry.oplog_index)
        .ok_or_else(|| anyhow::anyhow!("the recorded history is empty"))?;
    let is_key_start = |entry: &PublicOplogEntry| {
        matches!(
            entry,
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::api::generate_idempotency-key"
        )
    };
    let recorded_keys = recorded
        .iter()
        .filter(|entry| is_key_start(&entry.entry))
        .count();
    let re_executed_keys = replayed
        .iter()
        .filter(|entry| entry.oplog_index > last_recorded && is_key_start(&entry.entry))
        .count();
    let expected_re_executed = match prefix {
        SingleStoreProbePrefix::Complete => 0,
        // The retained first key keeps its recorded `Start` (reused when incomplete, replayed
        // when complete); every discarded key re-executes with a fresh `Start`.
        SingleStoreProbePrefix::FirstDirectStart | SingleStoreProbePrefix::FirstDirectEnd => {
            recorded_keys - 1
        }
    };
    assert_eq!(
        re_executed_keys, expected_re_executed,
        "exactly the discarded direct calls re-execute after replaying the retained prefix"
    );
    let is_body_read = |entry: &PublicOplogEntry| {
        matches!(
            entry,
            PublicOplogEntry::Start(params)
                if params.function_name == "http::types::response::consume-body"
        )
    };
    let recorded_body_starts = recorded
        .iter()
        .filter(|entry| is_body_read(&entry.entry))
        .count();
    let re_executed_body_starts = replayed
        .iter()
        .filter(|entry| entry.oplog_index > last_recorded && is_body_read(&entry.entry))
        .count();
    let (retained_body_starts, discarded_checkpoints) = match retained {
        None => (recorded_body_starts, 0),
        Some(retained) => {
            let retained_body_starts = recorded
                .iter()
                .filter(|entry| entry.oplog_index <= retained && is_body_read(&entry.entry))
                .count();
            let retained_checkpoints = recorded
                .iter()
                .filter(|entry| {
                    entry.oplog_index <= retained
                        && matches!(&entry.entry, PublicOplogEntry::Start(params)
                            if params.function_name == "http::client::send")
                })
                .count();
            let recorded_checkpoints = recorded
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(params)
                        if params.function_name == "http::client::send")
                })
                .count();
            (
                retained_body_starts,
                recorded_checkpoints - retained_checkpoints,
            )
        }
    };
    // Every retained body read keeps its recorded `Start` (completed reads replay, incomplete
    // ones complete the existing `Start` live); only the checkpoints discarded by the cut open
    // new body reads.
    let discarded_body_starts = recorded_body_starts - retained_body_starts;
    assert_eq!(
        re_executed_body_starts, discarded_body_starts,
        "no retained body read may repeat its completed effect with a fresh Start (retained {retained_body_starts} of {recorded_body_starts} body Starts, {discarded_checkpoints} discarded checkpoints)"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn single_store_body_read_and_direct_calls_replay_complete_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-complete-control",
        SingleStoreProbePrefix::Complete,
        SingleStoreProbeGate::None,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn direct_call_waits_without_blocking_body_admission_paused_before_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-direct-before-scope",
        SingleStoreProbePrefix::Complete,
        SingleStoreProbeGate::Admission(ReplayAdmissionStage::BeforeScope),
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn direct_call_waits_without_blocking_body_admission_paused_after_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-direct-after-scope",
        SingleStoreProbePrefix::Complete,
        SingleStoreProbeGate::Admission(ReplayAdmissionStage::AfterScope),
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn retained_prefix_ending_at_direct_start_replays_with_paused_body_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-prefix-direct-start",
        SingleStoreProbePrefix::FirstDirectStart,
        SingleStoreProbeGate::Admission(ReplayAdmissionStage::AfterScope),
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn retained_prefix_ending_at_direct_end_replays_with_paused_body_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-prefix-direct-end",
        SingleStoreProbePrefix::FirstDirectEnd,
        SingleStoreProbeGate::Admission(ReplayAdmissionStage::AfterScope),
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn retained_prefix_ending_at_direct_start_replays_under_natural_scheduling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-prefix-direct-start-control",
        SingleStoreProbePrefix::FirstDirectStart,
        SingleStoreProbeGate::None,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn retained_prefix_ending_at_direct_end_replays_under_natural_scheduling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_single_store_http_probe(
        last_unique_id,
        deps,
        caller,
        "single-store-prefix-direct-end-control",
        SingleStoreProbePrefix::FirstDirectEnd,
        SingleStoreProbeGate::None,
    )
    .await
}
