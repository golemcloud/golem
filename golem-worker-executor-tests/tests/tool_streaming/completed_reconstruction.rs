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

//! Reconstruction of completed and incomplete tool streams across crashes, restarts and
//! replays: completion limits, attachment pressure, admission boundaries, recorded clocks,
//! the deterministic crash-checkpoint matrix and idempotent entity HTTP keys.

use super::support::{
    ATTACHMENT_PRESSURE_TEST_PERMIT, CALLER_AGENT_TYPE, ELECTION_PENDING_WINDOW, ENTITY_INVOKE_FN,
    IDEMPOTENCY_KEY_FN, RustProviderFixture, StreamEvidence, TOOL_OUTPUT_WRITE_FN, assert_evidence,
    assert_no_active_tool_work, assert_no_transient_stream_identity, configure_attachment_pool,
    fast_retry, is_start_of, provider_and_caller_env, reach_awaiting_promise,
    wait_for_active_tool_operations, wait_for_completed_entity_terminal,
};
use super::*;
use crate::active_agents::{ComponentLoadGate, GatedComponentService};
use crate::tool_runtime_bypass::permission_admission::{PermissionCardService, PermissionCards};
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InvocationFreshnessDisposition, InvocationStart,
    invocation_session_result, log_event,
};
use golem_common::model::agent::{ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::card::{Card, CardId, ScopeCard, StoredCard};
use golem_common::model::oplog::attachment::{
    ByteStreamCloseCause, ByteStreamFailure, StreamWriteError,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome;
use golem_common::model::oplog::{
    HostResponseToolAttachmentWrite, OplogEntry, PublicAttributeValue,
};
use golem_common::model::{AgentId, InterruptKind, InvocationRequestKey};
use golem_test_framework::dsl::{assert_pending_for, poll_until};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    CrashCheckpoint, EntityReconstructionBodyGateHandle, Teardown,
};
use test_r::{test, timeout};
use tokio_util::task::AbortOnDropHandle;

/// The host function that reads the monotonic clock.
const MONOTONIC_CLOCK_NOW_FN: &str = "monotonic_clock::now";
/// How long a checkpoint or effect that must not arrive is watched.
const NO_CHECKPOINT_WINDOW: Duration = Duration::from_millis(200);
/// How often the caller-initialization and parent-settlement waits read again.
const CALLER_INIT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a call that replays after a restart may take.
const RESTART_CALL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, FromSchema)]
struct ClockedStreamEvidence {
    before_tool_nanos: u64,
    after_tool_nanos: u64,
    stream: StreamEvidence,
}

#[derive(Clone)]
struct IdempotencyEffectState {
    keys: Arc<tokio::sync::Mutex<Vec<String>>>,
    effects: Arc<tokio::sync::Mutex<BTreeSet<String>>>,
    attempts: tokio::sync::mpsc::UnboundedSender<String>,
}

async fn idempotency_effect(
    State(state): State<IdempotencyEffectState>,
    request: Request,
) -> Response<Body> {
    let key = request
        .headers()
        .get("idempotency-key")
        .expect("outgoing effect has an idempotency key")
        .to_str()
        .expect("idempotency key is text")
        .to_string();
    let attempt = {
        let mut keys = state.keys.lock().await;
        keys.push(key.clone());
        keys.len()
    };
    state.effects.lock().await.insert(key.clone());
    state
        .attempts
        .send(key)
        .expect("record idempotent effect attempt");
    if attempt == 1 {
        std::future::pending::<()>().await;
    }
    Response::builder()
        .status(200)
        .body(Body::empty())
        .expect("build idempotent effect response")
}

/// An HTTP server whose `/effect` route records the `idempotency-key` header of every attempt.
/// It never answers the first attempt and answers later attempts with 200.
struct IdempotencyEffectServer {
    port: u16,
    task: tokio::task::JoinHandle<()>,
    /// The key of each attempt, in arrival order.
    attempts: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// The keys of all attempts, in arrival order.
    keys: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// The distinct keys: one per applied effect.
    effects: Arc<tokio::sync::Mutex<BTreeSet<String>>>,
}

impl IdempotencyEffectServer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind idempotency effect server");
        let port = listener.local_addr().expect("effect server address").port();
        let (attempts, attempt_rx) = tokio::sync::mpsc::unbounded_channel();
        let keys = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let effects = Arc::new(tokio::sync::Mutex::new(BTreeSet::new()));
        let app = Router::new()
            .route("/effect", post(idempotency_effect))
            .with_state(IdempotencyEffectState {
                keys: keys.clone(),
                effects: effects.clone(),
                attempts,
            });
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve idempotency effects");
        });
        IdempotencyEffectServer {
            port,
            task,
            attempts: attempt_rx,
            keys,
            effects,
        }
    }
}

async fn wait_for_owner_replay_settling(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let what = "owner replay to enter settlement";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            if executor.owner_replay_is_settling(agent_id).await? {
                return Ok(Ok(()));
            }
            if executor.owner_replay_is_live(agent_id).await? {
                anyhow::bail!("owner published live before reconstruction validation");
            }
            Ok(Err("owner replay is neither settling nor live".to_string()))
        }),
    )
    .await??;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn capable_streams_enforce_completion_limits_without_leaks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.limits.max_tool_attachment_bytes = 64;
            config.retry.max_attempts = 0;
        })
        .with_agent_sockets(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "capable-limits");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    check_exact_and_over_limit_streams(&fixture, &agent_id, &worker_id).await?;
    let cancelled_worker = check_cancelled_overflow(&fixture).await?;
    check_stdin_overflow_crash_replay(&fixture, &agent_id, &worker_id).await?;
    check_overflow_replay_repair(&fixture).await?;

    for owner in [owned_agent_id, cancelled_worker.clone()] {
        assert_no_active_tool_work(executor, &owner).await;
    }

    Ok(())
}

/// A stdout of exactly the attachment limit completes; one byte more fails the operation with
/// the exhaustion terminal, which only the first rejected write selects.
async fn check_exact_and_over_limit_streams(
    fixture: &RustProviderFixture,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let exact_input = vec![b'i'; 64];
    let exact: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "collect_capable",
            data_value!("stdout-exact:/capable-exact.bin", exact_input.clone()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&exact, &[b'x'; 64], 1, 64);
    assert_eq!(
        executor
            .get_file_contents(worker_id, "/capable-exact.bin")
            .await?,
        exact_input
    );

    let stdout_over: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "collect_capable",
            data_value!("stdout-over:/capable-stdout-over.bin", vec![b'o']),
        )
        .await?
        .into_typed()?;
    assert!(
        stdout_over.completion.contains("ResourceExhausted"),
        "stdout overflow must stay operation-fatal even when the provider catches the write error: {stdout_over:#?}"
    );
    let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let writes: Vec<_> = entries
        .starts_of(TOOL_OUTPUT_WRITE_FN)
        .iter()
        .map(|entry| entry.oplog_index)
        .collect();
    let outcomes: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if writes.contains(&end.start_index) => Some(
                HostResponseToolAttachmentWrite::from_value(
                    end.response.as_ref().expect("write response").value(),
                )
                .expect("decode output write outcome")
                .outcome,
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ToolAttachmentWriteOutcome::Accepted,
            ToolAttachmentWriteOutcome::HostResourceExhausted,
            ToolAttachmentWriteOutcome::Rejected(StreamWriteError::Closed(
                ByteStreamCloseCause::Failed(ByteStreamFailure::ResourceExhausted),
            )),
        ],
        "only the first rejection selects the exhaustion terminal"
    );
    Ok(())
}

/// A write rejected by exhaustion and then dropped by the provider keeps its one End, is
/// discarded before the tool's End, and the tool fails with `ResourceExhausted`. Returns the
/// agent.
async fn check_cancelled_overflow(fixture: &RustProviderFixture) -> anyhow::Result<OwnedAgentId> {
    let executor = &fixture.executor;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let cancelled_agent = agent_key!(CALLER_AGENT_TYPE, "capable-cancelled-overflow");
    let cancelled_worker = executor
        .start_agent_with(
            &fixture.caller.id,
            cancelled_agent.clone(),
            checkpoints.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let (accepted, release) = executor.gate_next_oplog_function_end(
        &cancelled_worker.agent_id,
        HostFunctionName::GolemToolOutputWrite,
        false,
    );
    let mut completion = executor
        .gate_next_live_entity_body_completion(&cancelled_worker.agent_id, "capable-streaming");
    let mut output = executor.capture_output(&cancelled_worker).await?;
    let invoke = executor.invoke_and_await_agent(
        &fixture.caller,
        &cancelled_agent,
        "collect_capable",
        data_value!("cancel-stdout-over", vec![b'c']),
    );
    let synchronize = async {
        let checkpoint = reach_awaiting_promise(
            &mut checkpoints,
            executor,
            &cancelled_worker.agent_id,
            "exhaustion-before-write-drop",
        )
        .await?;
        accepted.await?;
        let entries = executor
            .get_oplog(&cancelled_worker, OplogIndex::INITIAL)
            .await?;
        let entity_start = entries
            .first_index_of(|entry| is_start_of(entry, ENTITY_INVOKE_FN))
            .expect("capable tool entity Start");
        executor
            .complete_promise_at(&cancelled_worker, checkpoint.oplog_index)
            .await?;
        let dropped = async {
            while let Some(event) = output.recv().await {
                if matches!(event.event,
                    Some(log_event::Event::Stdout(log))
                        if log.message.contains("exhaustion-write-dropped"))
                {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            anyhow::bail!("the guest log stream ended before the write was dropped")
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(10), dropped) => {
                result??;
                release.send(()).expect("dropped write retains its End receipt");
            }
            _ = completion.entered() => {
                anyhow::bail!("tool response classified before dropped-write cleanup");
            }
        }
        completion.entered().await;
        completion.release();
        Ok::<_, anyhow::Error>(entity_start)
    };
    let (cancelled, entity_start) = tokio::try_join!(invoke, synchronize)?;
    drop(checkpoints);
    let cancelled: StreamEvidence = cancelled.into_typed()?;
    assert!(
        cancelled.completion.contains("ResourceExhausted"),
        "{cancelled:#?}"
    );
    assert!(cancelled.output.is_empty());
    let entries = executor
        .get_oplog(&cancelled_worker, OplogIndex::INITIAL)
        .await?;
    let write_start = entries
        .first_index_of(|entry| is_start_of(entry, TOOL_OUTPUT_WRITE_FN))
        .expect("exhaustion write Start");
    let write_ends: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == write_start => {
                let response = HostResponseToolAttachmentWrite::from_value(
                    end.response.as_ref().expect("write response").value(),
                )
                .expect("decode exhaustion write outcome");
                assert_eq!(
                    response.outcome,
                    ToolAttachmentWriteOutcome::HostResourceExhausted
                );
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(write_ends.len(), 1);
    let discards: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::CompletionDiscarded(marker) if marker.start_index == write_start => {
                Some(entry.oplog_index)
            }
            PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == write_start => {
                panic!("cancelled write acknowledgment was delivered")
            }
            PublicOplogEntry::Cancelled(cancel) if cancel.start_index == write_start => {
                panic!("accepted exhaustion was cancelled")
            }
            _ => None,
        })
        .collect();
    assert_eq!(discards.len(), 1);
    let (entity_end, terminal_response) = entries
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == entity_start => Some((
                entry.oplog_index,
                end.response.as_ref().expect("tool response"),
            )),
            _ => None,
        })
        .expect("tool entity End");
    assert!(write_ends[0] < discards[0] && discards[0] < entity_end);
    let terminal = PublicToolOperationTerminal::from_value(terminal_response.value())?;
    assert!(matches!(
        terminal.result,
        Err(SerializableToolRpcError::ResourceExhausted(_))
    ));
    Ok(cancelled_worker)
}

/// A stdin over the limit settles without a sidecar, and the completed output failures
/// validate on replay after a crash.
async fn check_stdin_overflow_crash_replay(
    fixture: &RustProviderFixture,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let stdin_over: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "collect_capable",
            data_value!("/capable-stdin-over.bin", vec![b'i'; 65]),
        )
        .await?
        .into_typed()?;
    assert!(
        stdin_over.completion.contains("ResourceExhausted"),
        "stdin overflow must settle without launching a sidecar: {stdin_over:#?}"
    );
    executor.simulated_crash(worker_id).await?;
    let replayed: String = executor
        .invoke_and_await_agent(&fixture.caller, agent_id, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(
        replayed, "replayed",
        "completed output failures must validate on replay"
    );
    Ok(())
}

/// A stdin overflow held at its terminal replays with its one no-body Start and terminal, and
/// a revert that cuts the owner terminal controls repairs only the missing ones.
async fn check_overflow_replay_repair(fixture: &RustProviderFixture) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let mut checkpoint_arrivals = CrashCheckpointServer::start().await?;
    let overflow_agent = agent_key!(CALLER_AGENT_TYPE, "capable-overflow-replay");
    let overflow_worker = executor
        .start_agent_with(
            &fixture.caller.id,
            overflow_agent.clone(),
            checkpoint_arrivals.agent_env(""),
            Vec::new(),
        )
        .await?;
    let overflow_owner = overflow_worker.clone();
    executor
        .invoke_agent(
            &fixture.caller,
            &overflow_agent,
            "hold_capable_overflow_terminal",
            data_value!(vec![b'i'; 65]),
        )
        .await?;
    let original_gate = checkpoint_arrivals
        .reach("capable-stdin-overflow-terminal")
        .await?;
    let what = "the capable overflow to settle without a sidecar";
    let original_start = within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            if let Some(active) = executor.active_entity_metadata(&overflow_owner).await
                && active.tool_operations.operations.is_empty()
                && matches!(active.lane.holder, Some(OwnerInvocationId::Agent(_)))
                && active.lane.active_invocation_count == 1
                && active.slots.iter().all(|slot| slot.invocations.is_empty())
            {
                let oplog = executor
                    .get_oplog(&overflow_worker, OplogIndex::INITIAL)
                    .await?;
                if let Some(start) =
                    oplog.first_index_of(|entry| is_start_of(entry, ENTITY_INVOKE_FN))
                {
                    return Ok(Ok(start));
                }
                return Ok(Err("the owner has no entity Start".to_string()));
            }
            Ok(Err(
                "the owner holds a body or no single lane invocation".to_string()
            ))
        }),
    )
    .await??;

    executor.simulated_crash(&overflow_worker).await?;
    drop(original_gate);
    let mut replayed_gate = checkpoint_arrivals
        .reach("capable-stdin-overflow-terminal")
        .await?;
    let what = "the replayed capable overflow to hold its lane without a body";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            if let Some(active) = executor.active_entity_metadata(&overflow_owner).await
                && active.tool_operations.operations.is_empty()
                && matches!(active.lane.holder, Some(OwnerInvocationId::Agent(_)))
                && active.lane.active_invocation_count == 1
                && active.slots.iter().all(|slot| slot.invocations.is_empty())
            {
                return Ok(Ok(()));
            }
            Ok(Err(
                "the owner holds a body or no single lane invocation".to_string()
            ))
        }),
    )
    .await??;
    let overflow_oplog = executor
        .get_oplog(&overflow_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        overflow_oplog.starts_of(ENTITY_INVOKE_FN).len(),
        1,
        "capable overflow replay must reuse its one no-body Start"
    );
    assert_eq!(
        overflow_oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == original_start
                )
            })
            .count(),
        1,
        "capable overflow replay must retain exactly one no-body terminal"
    );
    let end = overflow_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if params.start_index == original_start => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("no-body End");
    let first_control = overflow_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::ToolAttachmentControl(_) if entry.oplog_index > end => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("owner terminal control");
    assert!(
        end < first_control,
        "owner attachment controls follow the no-body End"
    );
    let owner_controls = |entries: &[OplogEntry]| {
        entries
            .iter()
            .filter_map(|entry| match entry {
                OplogEntry::ToolAttachmentControl {
                    entity_parent_start_index: Some(parent),
                    attachment,
                    ..
                } if *parent == original_start => Some(*attachment),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let stored = executor.stored_oplog(&overflow_worker.agent_id).await;
    let original_controls = owner_controls(&stored);
    for attachment in &original_controls {
        assert_eq!(
            original_controls
                .iter()
                .filter(|id| *id == attachment)
                .count(),
            1,
            "completed replay must not duplicate an effective terminal"
        );
    }
    for (cut, retained_controls) in [(first_control, 1), (end, 0)] {
        let before_repair = executor.stored_oplog(&overflow_worker.agent_id).await.len();
        executor
            .revert(
                &overflow_worker,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cut,
                }),
            )
            .await?;
        drop(replayed_gate);
        executor.resume(&overflow_worker, true).await?;
        replayed_gate = checkpoint_arrivals
            .reach("capable-stdin-overflow-terminal")
            .await?;
        let repaired = executor.stored_oplog(&overflow_worker.agent_id).await;
        assert_eq!(
            owner_controls(&repaired[before_repair..]).len(),
            original_controls.len() - retained_controls,
            "repair must append only the missing owner terminal controls"
        );
    }
    replayed_gate
        .release()
        .expect("release replayed capable overflow gate");
    assert!(
        executor
            .get_file_contents(&overflow_worker, "/must-not-run-after-overflow.bin")
            .await
            .is_err(),
        "replayed capable stdin overflow must not run a body"
    );
    drop(checkpoint_arrivals);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn completed_tool_replay_bypasses_current_attachment_memory_pressure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const SYSTEM_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
    const ATTACHMENT_BYTES: usize = 2 * 1024 * 1024;
    const DESIRED_REPLAY_HEADROOM_BYTES: u64 = 3 * 1024 * 1024;

    let _attachment_pressure_test_permit = ATTACHMENT_PRESSURE_TEST_PERMIT
        .acquire()
        .await
        .expect("attachment-pressure test semaphore is not closed");
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            configure_attachment_pool(config, 2 * ATTACHMENT_BYTES, SYSTEM_MEMORY_BYTES)
        })
        .with_agent_sockets(),
    )
    .await?;
    let memory_component = fixture
        .executor
        .component_dep(
            &fixture.context.default_environment_id,
            large_dynamic_memory,
        )
        .store()
        .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "completed-replay-memory-pressure");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();
    let input = vec![b'i'; ATTACHMENT_BYTES];
    executor
        .invoke_agent(
            &fixture.caller,
            &agent_id,
            "hold_completed_attachment_reconstruction_under_pressure",
            data_value!("/completed-under-pressure.bin", ATTACHMENT_BYTES as u64),
        )
        .await?;
    let original_checkpoint = checkpoints.reach("completed-attachment-pressure").await?;
    let target_memory = executor.worker_memory_requirement(&owned_agent_id).await?;

    let pressure_agent = agent_key!("LargeDynamicMemoryAgent", "attachment-replay-pressure");
    let pressure_worker = executor
        .start_agent(&memory_component.id, pressure_agent.clone())
        .await?;
    let pressure_owned = pressure_worker.clone();
    let initial_pressure_memory = executor.worker_memory_requirement(&pressure_owned).await?;
    let growth_budget = SYSTEM_MEMORY_BYTES
        .checked_sub(target_memory + initial_pressure_memory + DESIRED_REPLAY_HEADROOM_BYTES)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "initial workers leave no room for calibrated pressure: target={target_memory}, pressure={initial_pressure_memory}"
            )
        })?;
    let growth_mib = growth_budget / (1024 * 1024);
    anyhow::ensure!(growth_mib > 0, "calibrated pressure growth is empty");
    executor
        .invoke_agent(
            &memory_component,
            &pressure_agent,
            "run_with_memory_and_work",
            data_value!(growth_mib, 120_000_u64),
        )
        .await?;
    let what = "the pressure worker to consume the attachment headroom";
    let pressure_memory = within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let memory = executor
                .worker_memory_requirement(&pressure_owned)
                .await
                .expect("read pressure worker memory");
            if memory + target_memory + 2 * ATTACHMENT_BYTES as u64 > SYSTEM_MEMORY_BYTES {
                Ok(Ok(memory))
            } else {
                Ok(Err(format!("pressure memory {memory}")))
            }
        }),
    )
    .await??;
    assert!(
        pressure_memory + target_memory <= SYSTEM_MEMORY_BYTES,
        "pressure must still leave room to restart the owner: pressure={pressure_memory}, target={target_memory}, pool={SYSTEM_MEMORY_BYTES}"
    );
    assert!(
        pressure_memory + target_memory + ATTACHMENT_BYTES as u64 <= SYSTEM_MEMORY_BYTES,
        "either output must fit independently so combined dual-output attachment admission is decisive"
    );

    let mut reconstruction =
        executor.gate_next_completed_entity_reconstruction(&worker_id.agent_id);
    executor.simulated_crash(&worker_id).await?;
    drop(original_checkpoint);
    within(
        SETTLE_TIMEOUT,
        "the completed tool body to reexecute under attachment memory pressure",
        reconstruction.entered(),
    )
    .await?;
    assert!(!executor.owner_replay_is_live(&owned_agent_id).await?);
    reconstruction.release();

    let replayed_checkpoint = checkpoints.reach("completed-attachment-pressure").await?;
    replayed_checkpoint
        .release()
        .expect("release replayed completed-attachment checkpoint");
    wait_for_idle(
        executor,
        &worker_id,
        "the replayed owner invocation to settle",
    )
    .await?;
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/completed-under-pressure.bin")
            .await?,
        input,
        "completed replay must preserve the body-reconstructed filesystem state"
    );
    drop(checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn incomplete_tool_replay_persists_attachment_upgrade_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const SYSTEM_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
    const ATTACHMENT_BYTES: u64 = 8 * 1024 * 1024;
    const DESIRED_REPLAY_HEADROOM_BYTES: u64 = 12 * 1024 * 1024;

    let _attachment_pressure_test_permit = ATTACHMENT_PRESSURE_TEST_PERMIT
        .acquire()
        .await
        .expect("attachment-pressure test semaphore is not closed");
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            configure_attachment_pool(config, 2 * ATTACHMENT_BYTES as usize, SYSTEM_MEMORY_BYTES)
        })
        .with_agent_sockets(),
    )
    .await?;
    let memory_component = fixture
        .executor
        .component_dep(
            &fixture.context.default_environment_id,
            large_dynamic_memory,
        )
        .store()
        .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "incomplete-upgrade-rejection");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();

    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "reject_incomplete_attachment_upgrade_under_pressure",
        data_value!(),
    );
    let prepare_replay = async {
        let original_checkpoint = within(
            SETTLE_TIMEOUT,
            "the original incomplete-attachment checkpoint",
            checkpoints.recv(),
        )
        .await?
        .expect("checkpoint server stopped");
        assert_eq!(
            original_checkpoint.name,
            "after-dual-output-before-terminal"
        );
        let operation = executor
            .active_entity_metadata(&owned_agent_id)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("incomplete tool operation is active at the crash checkpoint");
        let original_start = operation.start_index.expect("durable tool Start index");
        let stdout = operation.stdout.expect("incomplete tool stdout metadata");
        assert_eq!(stdout.buffered_bytes as u64, ATTACHMENT_BYTES);
        assert_eq!(stdout.delivered_bytes, 0);
        let stderr = operation.stderr.expect("incomplete tool stderr metadata");
        assert_eq!(stderr.buffered_bytes as u64, ATTACHMENT_BYTES);
        assert_eq!(stderr.delivered_bytes, 0);
        let reconstructed_entity_memory = executor
            .active_entity_metadata(&owned_agent_id)
            .await
            .expect("incomplete tool entity remains active at the crash checkpoint")
            .slots
            .into_iter()
            .flat_map(|slot| slot.invocations)
            .map(|invocation| invocation.linear_memory_bytes)
            .sum::<u64>();
        anyhow::ensure!(
            reconstructed_entity_memory > 0,
            "incomplete tool entity has no reconstructed linear-memory charge"
        );

        let mut reconstructed_body = executor.gate_next_entity_body_start(&worker_id.agent_id);
        executor.simulated_crash(&worker_id).await?;
        drop(original_checkpoint);
        executor.resume(&worker_id, true).await?;
        within(
            SETTLE_TIMEOUT,
            "the reconstructed entity body start gate",
            reconstructed_body.entered(),
        )
        .await?;

        let target_memory = executor.worker_memory_requirement(&owned_agent_id).await?;
        let restart_memory = target_memory
            .checked_add(reconstructed_entity_memory)
            .ok_or_else(|| anyhow::anyhow!("reconstructed memory requirement overflow"))?;
        let pressure_agent =
            agent_key!("LargeDynamicMemoryAgent", "incomplete-attachment-pressure");
        let pressure_worker = executor
            .start_agent(&memory_component.id, pressure_agent.clone())
            .await?;
        let pressure_owned = pressure_worker.clone();
        let initial_pressure_memory = executor.worker_memory_requirement(&pressure_owned).await?;
        let growth_budget = SYSTEM_MEMORY_BYTES
            .checked_sub(restart_memory + initial_pressure_memory + DESIRED_REPLAY_HEADROOM_BYTES)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "initial workers leave no room for calibrated pressure: owner={target_memory}, entity={reconstructed_entity_memory}, pressure={initial_pressure_memory}"
                )
            })?;
        let growth_mib = growth_budget / (1024 * 1024);
        anyhow::ensure!(growth_mib > 0, "calibrated pressure growth is empty");
        executor
            .invoke_agent(
                &memory_component,
                &pressure_agent,
                "run_with_memory_and_work",
                data_value!(growth_mib, 120_000_u64),
            )
            .await?;
        let pressure_memory = {
            let deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
            let mut maximum_observed = 0;
            loop {
                let memory = executor
                    .worker_memory_requirement(&pressure_owned)
                    .await
                    .expect("read pressure worker memory");
                maximum_observed = maximum_observed.max(memory);
                if memory + restart_memory + 2 * ATTACHMENT_BYTES > SYSTEM_MEMORY_BYTES {
                    break memory;
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "pressure worker did not consume attachment-upgrade headroom: owner={target_memory}, entity={reconstructed_entity_memory}, initial_pressure={initial_pressure_memory}, requested_growth_mib={growth_mib}, maximum_pressure={maximum_observed}, attachment={ATTACHMENT_BYTES}, pool={SYSTEM_MEMORY_BYTES}"
                );
                tokio::task::yield_now().await;
            }
        };
        assert!(
            pressure_memory + restart_memory <= SYSTEM_MEMORY_BYTES,
            "pressure must fit beside the reconstructed owner and entity: pressure={pressure_memory}, owner={target_memory}, entity={reconstructed_entity_memory}, pool={SYSTEM_MEMORY_BYTES}"
        );
        assert!(
            pressure_memory + restart_memory + ATTACHMENT_BYTES <= SYSTEM_MEMORY_BYTES,
            "either output upgrade must fit independently so combined dual-output attachment admission is decisive"
        );

        reconstructed_body.release();
        Ok::<_, anyhow::Error>(original_start)
    };
    let (result, original_start) = tokio::join!(invocation, prepare_replay);
    let evidence = result?.into_typed::<Vec<String>>()?;
    let original_start = original_start?;
    assert_eq!(
        evidence,
        vec![
            "resource-exhausted",
            "stdout-resource-exhausted",
            "stderr-resource-exhausted"
        ]
    );
    let durable_file = executor
        .get_file_contents(&worker_id, "/incomplete-attachment-upgrade-rejected")
        .await?;
    assert!(
        durable_file.iter().all(|byte| *byte == b'i')
            && durable_file.len() as u64 == ATTACHMENT_BYTES,
        "dual-pressure provider body effect must be preserved"
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "attachment admission rejection must be an ordinary durable tool outcome"
    );
    let terminal_response = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if params.start_index == original_start => {
                params.response.clone()
            }
            _ => None,
        })
        .expect("incomplete attachment upgrade rejection has one durable terminal");
    let terminal = PublicToolOperationTerminal::from_value(terminal_response.value())?;
    assert_eq!(
        terminal.body_execution,
        SerializableEntityBodyExecution::Executed
    );
    assert!(matches!(
        terminal.result,
        Err(SerializableToolRpcError::ResourceExhausted(_))
    ));
    assert_eq!(oplog.starts_of(ENTITY_INVOKE_FN).len(), 1);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == original_start
                )
            })
            .count(),
        1
    );
    assert_no_active_tool_work(executor, &owned_agent_id).await;

    assert_pending_for(
        &mut Box::pin(checkpoints.recv()),
        NO_CHECKPOINT_WINDOW,
        "rejected live repair must not reach the provider's live checkpoint",
    )
    .await;
    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    wait_for_idle(
        executor,
        &worker_id,
        "the stable rejection replay to settle",
    )
    .await?;
    assert_pending_for(
        &mut Box::pin(checkpoints.recv()),
        NO_CHECKPOINT_WINDOW,
        "recorded rejection must reconstruct the body without repeating its live checkpoint",
    )
    .await;
    let replayed_file = executor
        .get_file_contents(&worker_id, "/incomplete-attachment-upgrade-rejected")
        .await?;
    assert!(
        replayed_file.iter().all(|byte| *byte == b'i')
            && replayed_file.len() as u64 == ATTACHMENT_BYTES,
        "completed rejection replay must reconstruct the executed provider body prefix"
    );
    let replayed_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed_oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == original_start
                )
            })
            .count(),
        1,
        "replay must retain the original attachment rejection terminal"
    );
    drop(checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn capable_stdout_poll_does_not_launch_before_result_await(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "capable-stdout-before-result");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    executor
        .invoke_agent(
            &fixture.caller,
            &agent_id,
            "hold_capable_stdout_before_result",
            data_value!("/must-not-start-before-result.bin", b"staged".to_vec()),
        )
        .await?;

    let what = "the capable operation to finish eager input staging";
    let operation = within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            match executor
                .active_entity_metadata(&owned_agent_id)
                .await
                .and_then(|active| active.tool_operations.operations.into_iter().next())
            {
                Some(operation) if operation.admission == ToolBodyAdmissionMetadata::Ready => {
                    Ok(Ok(operation))
                }
                other => Ok(Err(format!(
                    "admission: {:?}",
                    other.map(|operation| operation.admission)
                ))),
            }
        }),
    )
    .await??;
    assert_eq!(operation.lane, ToolOperationLaneMetadata::None);
    assert_eq!(operation.attachment_count, 2);

    executor.interrupt(&worker_id).await?;
    assert_no_active_tool_work(executor, &owned_agent_id).await;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn gol838_accepted_scope_interest_survives_observer_detachment_before_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let cards = Arc::new(PermissionCards::default());
    let load = Arc::new(ComponentLoadGate::new());
    let wrapped_load = load.clone();
    let registry = cards.clone();
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            create_card_service: Some(Arc::new(move || {
                Arc::new(PermissionCardService {
                    cards: registry.clone(),
                })
            })),
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(GatedComponentService {
                    inner,
                    gate: wrapped_load.clone(),
                })
            })),
            ..Default::default()
        }
        .with_agent_sockets(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    let agent = agent_key!(CALLER_AGENT_TYPE, "scope-interest-before-store");
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
            agent,
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owner = worker.clone();
    let trigger = CardId::new();
    let marker = CardId::new();
    for id in [trigger, marker] {
        cards.register(StoredCard::Concrete(Card {
            card_id: id,
            parent_ids: Vec::new(),
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        }));
    }
    let scope = ScopeCard {
        scope_card_id: CardId::new(),
        root_card_ids: vec![trigger, marker],
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        expires_at: None,
    };
    let input = b"retained-before-store".to_vec();
    let (_, value) = data_value!(input.clone()).into_parts();
    let request = InvocationStart {
        target: Some(id_target(&worker)),
        constructor: None,
        component_id: Some(fixture.caller.id.into()),
        method_name: Some("hold_fire_and_forget_capable_staging".to_string()),
        allow_streams: false,
        captured_method_input: None,
        input: Some(value.try_into().map_err(anyhow::Error::msg)?),
        mode: AgentInvocationMode::Await as i32,
        schedule_at: None,
        idempotency_key: Some(IdempotencyKey::fresh().into()),
        component_owner_account_id: Some(fixture.caller.account_id.into()),
        environment_id: Some(fixture.caller.environment_id.into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        context: None,
        caller: Some(callers::anonymous().into()),
        freshness_disposition: InvocationFreshnessDisposition::MayExist as i32,
        config: Vec::new(),
        attempt_id: None,
        expected_callee_fingerprint: None,
        durable_input_mappings: Vec::new(),
        scope_card: Some((&scope).try_into().map_err(anyhow::Error::msg)?),
        origin_invocation: None,
        external_tool: None,
        request_key: Some(InvocationRequestKey::external(None, None).into()),
    };
    let observer = tokio::spawn({
        let executor = executor.clone();
        async move { executor.invoke_agent_session(request).await }
    });
    let evidence = async {
        let staging = checkpoints.reach("fire-capable-staging").await?;
        cards.revoke(trigger);
        executor.queue_card_revocation(&worker.agent_id, trigger).await?;
        staging.release().unwrap();
        let parent_open = checkpoints.reach("fire-capable-ready-parent-open").await?;
        executor.commit_oplog(&worker.agent_id).await?;
        assert!(executor.stored_oplog(&worker.agent_id).await.iter().any(|entry| matches!(entry,
            OplogEntry::CardRevokedCascade { revoked_card_ids, .. } if revoked_card_ids.contains(&trigger))));
        let operation = executor.active_entity_metadata(&owner).await.unwrap().tool_operations.operations.into_iter().next().unwrap();
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Ready);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::None);
        load.arm();
        parent_open.release().unwrap();
        within(SETTLE_TIMEOUT, "the gated component load", load.entered()).await?;
        // Executable fetch precedes context/Store creation. The parent's next checkpoint
        // authorization invalidated its whole scope; only the accepted child retains marker.
        assert!(executor.active_agents().tracked_card_ids().await.contains(&marker));
        // The parent records its result at its export's return and admits the staged
        // fire-and-forget body only at the end of its drain, so the observer may already have
        // its result here. Either way it detaches before the body's Store exists.
        observer.abort();
        match observer.await {
            Err(error) => assert!(error.is_cancelled()),
            Ok(result) => assert!(matches!(
                result?.result,
                Some(invocation_session_result::Result::MethodResult(_))
            )),
        }
        assert!(executor.active_agents().tracked_card_ids().await.contains(&marker),
            "detaching the invocation observer must not drop accepted pre-Store interest");
        load.release();
        let body = checkpoints.reach("capable-body").await?;
        assert!(!executor.active_agents().tracked_card_ids().await.contains(&marker),
            "the child's own authorization must invalidate its inherited revoked-root scope");
        body.release().unwrap();
        let what = "the staged tool operation to finish";
        within(SETTLE_TIMEOUT, what, spin_until(SETTLE_TIMEOUT, what, || async {
            if executor.active_entity_metadata(&owner).await.is_some_and(|metadata| metadata.tool_operations.operations.is_empty()) {
                return Ok(Ok(()));
            }
            Ok(Err("the owner is not resident or still has a tool operation".to_string()))
        })).await??;
        assert_eq!(executor.get_file_contents(&worker, "/fire-capable-staging.bin").await?, input);

        // The parent stages the call before its result; the staged body runs and the call ends
        // after the result and before the parent's settlement.
        let parent = executor.get_oplog(&worker, OplogIndex::INITIAL).await?.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name.replace('-', "_") == "hold_fire_and_forget_capable_staging" => Some(method.invocation_id),
                _ => None,
            },
            _ => None,
        }).expect("the parent invocation started");
        let settled_of = |oplog: &[PublicOplogEntryWithIndex]| oplog.iter().filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationSettled(settled) if settled.invocation_id == parent))
            .map(|entry| entry.oplog_index).collect::<Vec<_>>();
        let what = "the parent's settlement";
        let oplog = within(SETTLE_TIMEOUT, what, poll_until(SETTLE_TIMEOUT, CALLER_INIT_POLL_INTERVAL, what, || async {
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            if !settled_of(&oplog).is_empty() {
                return Ok(Ok(oplog));
            }
            Ok(Err("the parent has not settled".to_string()))
        })).await??;
        let finished = oplog.iter().filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationFinished(finished) if finished.invocation_id == parent))
            .map(|entry| entry.oplog_index).collect::<Vec<_>>();
        let settled = settled_of(&oplog);
        assert_eq!(finished.len(), 1, "the parent records one result");
        assert_eq!(settled.len(), 1, "the parent settles once");
        let (finished, settled) = (finished[0], settled[0]);
        let calls = oplog.iter().filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::Start(parameters) if parameters.function_name == ENTITY_INVOKE_FN)
                && matches!(&entry.attribution, PublicOplogEntryAttribution::Entity(entity)
                    if entity.invocation.entity.kind == PublicAgentEntityKind::Tool))
            .map(|entry| entry.oplog_index).collect::<Vec<_>>();
        assert_eq!(calls.len(), 1, "the fire-and-forget tool call starts once");
        let call = calls[0];
        assert!(call < finished, "the parent stages the call at {call} before its result at {finished}");
        let body = oplog.iter().filter(|entry| entry.oplog_index != call && matches!(&entry.attribution,
                PublicOplogEntryAttribution::Entity(entity) if entity.invocation.start_index == call))
            .map(|entry| entry.oplog_index).collect::<Vec<_>>();
        assert!(oplog.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::Start(parameters) if parameters.parent_start_index == Some(call))),
            "the staged body records its own work");
        assert!(body.iter().all(|index| finished < *index && *index < settled),
            "the staged body runs between the result at {finished} and the settlement at {settled}: {body:?}");
        let ends = oplog.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == call))
            .map(|entry| entry.oplog_index).collect::<Vec<_>>();
        assert!(ends.len() == 1 && finished < ends[0] && ends[0] < settled,
            "the staged call ends once between the result at {finished} and the settlement at {settled}: {ends:?}");
        Ok::<_, anyhow::Error>(())
    }.await;
    load.release();
    evidence
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn capable_admission_publication_and_clean_stdout_trap_preserve_boundaries(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| config.retry = fast_retry(0))
            .with_agent_sockets(),
    )
    .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    fixture.deploy(fixture.provider_deployment());
    let env = checkpoints.agent_env("");

    check_sync_admission(&fixture, &mut checkpoints, &env).await?;
    let fire_agent = check_fire_and_forget_admission(&fixture, &mut checkpoints, &env).await?;
    check_capable_publication(&fixture, &mut checkpoints, &env).await?;
    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
    check_clean_stdout_trap(&fixture, &mut provider_checkpoints, &mut caller_checkpoints).await?;

    // The fire-and-forget body ran at its parent's end, after the parent's result and before
    // its settlement. Replay reads that result first and admits the body at the parent's end
    // too, after the drain.
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    check_fire_replay_after_restart(&fixture, &fire_agent).await?;

    drop(checkpoints);
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

/// A synchronous capable call stages its stdin eagerly, without a lane, then runs its body
/// on a granted lane with a completion-staged stdout.
async fn check_sync_admission(
    fixture: &RustProviderFixture,
    checkpoints: &mut CrashCheckpointServer,
    env: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let sync_agent = agent_key!(CALLER_AGENT_TYPE, "sync-capable-staging-boundary");
    let sync_worker = executor
        .start_agent_with(
            &fixture.caller.id,
            sync_agent.clone(),
            env.clone(),
            Vec::new(),
        )
        .await?;
    let sync_owner = sync_worker.clone();
    let sync_input = b"sync-staged".to_vec();
    let sync_call = executor.invoke_and_await_agent(
        &fixture.caller,
        &sync_agent,
        "hold_synchronous_capable_staging",
        data_value!(sync_input.clone()),
    );
    let sync_gates = async {
        let staging_gate = checkpoints
            .reach("sync-capable-staging")
            .await
            .expect("the gate is reached");
        let operation = executor
            .active_entity_metadata(&sync_owner)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("synchronous capable operation is eagerly staged");
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Staging);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::None);
        let stdin = operation.stdin.expect("synchronous capable stdin metadata");
        assert_eq!(stdin.accepted_bytes, sync_input.len() as u64);
        assert!(!stdin.terminal_selected);
        staging_gate
            .release()
            .expect("release synchronous capable staging gate");

        let body_gate = checkpoints
            .reach("capable-body")
            .await
            .expect("the gate is reached");
        let operation = executor
            .active_entity_metadata(&sync_owner)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("synchronous capable body is active");
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Running);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::Granted);
        let stdout = operation
            .stdout
            .expect("synchronous capable stdout metadata");
        assert_eq!(stdout.mode, ToolAttachmentModeMetadata::CompletionStaged);
        assert_eq!(stdout.delivered_bytes, 0);
        body_gate
            .release()
            .expect("release synchronous capable body gate");
    };
    let (sync_result, ()) = tokio::join!(sync_call, sync_gates);
    sync_result?;
    assert_eq!(
        executor
            .get_file_contents(&sync_worker, "/sync-capable-staging.bin")
            .await?,
        sync_input
    );
    Ok(())
}

/// A fire-and-forget capable call stages eagerly, becomes ready while its parent is open, and
/// runs its body only after the parent's end. Returns the agent, which the restart replays.
async fn check_fire_and_forget_admission(
    fixture: &RustProviderFixture,
    checkpoints: &mut CrashCheckpointServer,
    env: &HashMap<String, String>,
) -> anyhow::Result<ParsedAgentKey> {
    let executor = &fixture.executor;
    let fire_agent = agent_key!(CALLER_AGENT_TYPE, "fire-capable-staging-boundary");
    let fire_worker = executor
        .start_agent_with(
            &fixture.caller.id,
            fire_agent.clone(),
            env.clone(),
            Vec::new(),
        )
        .await?;
    let fire_owner = fire_worker.clone();
    let fire_input = b"fire-staged".to_vec();
    let fire_call = executor.invoke_and_await_agent(
        &fixture.caller,
        &fire_agent,
        "hold_fire_and_forget_capable_staging",
        data_value!(fire_input.clone()),
    );
    let fire_gates = async {
        let staging_gate = checkpoints
            .reach("fire-capable-staging")
            .await
            .expect("the gate is reached");
        let operation = executor
            .active_entity_metadata(&fire_owner)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("fire-and-forget capable operation is eagerly staged");
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Staging);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::None);
        staging_gate
            .release()
            .expect("release fire-and-forget staging gate");

        let parent_open_gate = checkpoints
            .reach("fire-capable-ready-parent-open")
            .await
            .expect("the gate is reached");
        let what = "the fire-and-forget capable operation to become ready while its parent is open";
        let operation = within(
            SETTLE_TIMEOUT,
            what,
            spin_until(SETTLE_TIMEOUT, what, || async {
                match executor
                    .active_entity_metadata(&fire_owner)
                    .await
                    .and_then(|active| active.tool_operations.operations.into_iter().next())
                {
                    Some(operation) if operation.admission == ToolBodyAdmissionMetadata::Ready => {
                        Ok(Ok(operation))
                    }
                    other => Ok(Err(format!(
                        "admission: {:?}",
                        other.map(|operation| operation.admission)
                    ))),
                }
            }),
        )
        .await
        .expect("the timeout is not reached")
        .expect("the operation is ready");
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Ready);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::None);
        parent_open_gate
            .release()
            .expect("release fire-and-forget parent-open gate");

        let body_gate = checkpoints
            .reach("capable-body")
            .await
            .expect("the gate is reached");
        let operation = executor
            .active_entity_metadata(&fire_owner)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("fire-and-forget capable body starts after parent end");
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Running);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::Granted);
        body_gate
            .release()
            .expect("release fire-and-forget capable body gate");
    };
    let (fire_result, ()) = tokio::join!(fire_call, fire_gates);
    fire_result?;
    assert_eq!(
        executor
            .get_file_contents(&fire_worker, "/fire-capable-staging.bin")
            .await?,
        fire_input
    );
    Ok(fire_agent)
}

/// The caller does not observe a capable stdout before the lane returns; the owner keeps its
/// lane while the caller holds the result observation.
async fn check_capable_publication(
    fixture: &RustProviderFixture,
    checkpoints: &mut CrashCheckpointServer,
    env: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let publication_agent = agent_key!(CALLER_AGENT_TYPE, "capable-publication-boundary");
    let publication_worker = executor
        .start_agent_with(
            &fixture.caller.id,
            publication_agent.clone(),
            env.clone(),
            Vec::new(),
        )
        .await?;
    let publication_owner = publication_worker.clone();
    let publication_input = b"publication-staged".to_vec();
    let publication_call = executor.invoke_and_await_agent(
        &fixture.caller,
        &publication_agent,
        "hold_capable_publication_checkpoint",
        data_value!("/capable-publication.bin", publication_input.clone()),
    );
    let publication_gates = async {
        let provider_gate = checkpoints
            .reach("provider-capable-before-publication")
            .await
            .expect("the gate is reached");

        let operation = executor
            .active_entity_metadata(&publication_owner)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("capable operation is active before publication");
        assert_eq!(operation.admission, ToolBodyAdmissionMetadata::Running);
        assert_eq!(operation.lane, ToolOperationLaneMetadata::Granted);
        let stdout = operation.stdout.expect("capable stdout metadata");
        assert_eq!(stdout.mode, ToolAttachmentModeMetadata::CompletionStaged);
        assert_eq!(stdout.accepted_bytes, publication_input.len() as u64);
        assert_eq!(stdout.delivered_bytes, 0);
        assert_eq!(stdout.buffered_bytes, publication_input.len());
        assert!(!stdout.terminal_selected);
        assert!(
            checkpoints.try_next().is_none(),
            "caller must not observe capable stdout before lane return"
        );

        provider_gate
            .release()
            .expect("release capable provider publication gate");
        let caller_gate = checkpoints
            .reach("caller-observed-capable-publication")
            .await
            .expect("the gate is reached");
        let active = executor
            .active_entity_metadata(&publication_owner)
            .await
            .expect("owner remains active while caller holds result observation");
        assert!(matches!(
            active.lane.holder,
            Some(OwnerInvocationId::Agent(_))
        ));
        assert_eq!(active.lane.active_invocation_count, 1);
        caller_gate
            .release()
            .expect("release caller publication gate");
    };
    let (publication_result, ()) = tokio::join!(publication_call, publication_gates);
    publication_result?;
    assert_eq!(
        executor
            .get_file_contents(&publication_worker, "/capable-publication.bin")
            .await?,
        publication_input
    );
    assert_eq!(
        executor
            .get_file_contents(&publication_worker, "/capable-publication-observed.bin")
            .await?,
        b"observed".as_slice()
    );
    Ok(())
}

/// A clean live stdout terminal before a guest trap does not promote the trap to an owner
/// error, and leaves no active tool work.
async fn check_clean_stdout_trap(
    fixture: &RustProviderFixture,
    provider_checkpoints: &mut CrashCheckpointServer,
    caller_checkpoints: &mut CrashCheckpointServer,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let trap_env = provider_and_caller_env(provider_checkpoints, caller_checkpoints);
    let trap_agent = agent_key!(CALLER_AGENT_TYPE, "clean-stdout-before-trap");
    let trap_worker = executor
        .start_agent_with(&fixture.caller.id, trap_agent.clone(), trap_env, Vec::new())
        .await?;
    let trap_owner = trap_worker.clone();
    let trap_call = executor.invoke_and_await_agent(
        &fixture.caller,
        &trap_agent,
        "clean_stdout_then_trap",
        data_value!(),
    );
    let trap_gates = async {
        let provider_gate = provider_checkpoints
            .reach("provider-clean-stdout-before-trap")
            .await
            .expect("the gate is reached");
        let caller_gate = caller_checkpoints
            .reach("caller-observed-clean-stdout")
            .await
            .expect("the gate is reached");

        let operation = executor
            .active_entity_metadata(&trap_owner)
            .await
            .and_then(|active| active.tool_operations.operations.into_iter().next())
            .expect("trapping operation remains active at clean stdout EOF");
        let stdout = operation.stdout.expect("trapping stdout metadata");
        assert_eq!(stdout.mode, ToolAttachmentModeMetadata::Live);
        assert!(stdout.terminal_selected);
        assert_eq!(stdout.accepted_bytes, b"marker:".len() as u64);
        assert_eq!(stdout.delivered_bytes, b"marker:".len() as u64);

        caller_gate
            .release()
            .expect("release caller clean-stdout gate");
        provider_gate
            .release()
            .expect("release provider clean-stdout gate");
    };
    let (trap_result, ()) = tokio::join!(trap_call, trap_gates);
    trap_result?;
    let trap_oplog = executor
        .get_oplog(&trap_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        trap_oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "a clean stdout terminal does not promote a guest trap to an owner error"
    );
    assert_no_active_tool_work(executor, &trap_owner).await;
    Ok(())
}

/// After the restart, the fire-and-forget parent replays and serves a new call.
async fn check_fire_replay_after_restart(
    fixture: &RustProviderFixture,
    fire_agent: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    within(
        RESTART_CALL_TIMEOUT,
        "the fire-and-forget parent to replay",
        executor.invoke_and_await_agent(
            &fixture.caller,
            fire_agent,
            "principal_context",
            data_value!(),
        ),
    )
    .await??;
    Ok(())
}

/// A stop accepted while the method's result is recorded at its export's return retires a
/// capable tool child that the method staged until its end: the owner fence of the stop leaves
/// the child's `Start` without a terminal, so the drain ends interrupted and the method does not
/// settle. The recorded result stays.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_stop_while_the_result_is_recorded_interrupts_a_drain_with_a_staged_capable_child(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent = agent_key!(CALLER_AGENT_TYPE, "stop-while-staged-child-result");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owner = worker_id.clone();
    let call = executor.spawn_invoke_and_await(
        &fixture.caller,
        &agent,
        "hold_fire_and_forget_capable_staging",
        data_value!(b"stopped-staged".to_vec()),
    );
    checkpoints
        .reach("fire-capable-staging")
        .await?
        .release()
        .expect("release the staging gate");
    let parent_open = checkpoints.reach("fire-capable-ready-parent-open").await?;
    // The staged body is not held: whether the stop lets it start is not what this test checks.
    let _release_later_checkpoints = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(arrival) = checkpoints.recv().await {
            let _ = arrival.release();
        }
    }));
    let worker = executor
        .active_agent(&owner)
        .await
        .expect("the caller is resident")
        .primary();
    let (at_result, release_result) = executor
        .gate_next_invocation_outcome_append(&worker_id.agent_id)
        .await;
    parent_open.release().expect("release the parent-open gate");
    within(
        SETTLE_TIMEOUT,
        "the method's result to be recorded",
        at_result,
    )
    .await??;

    let accepted = worker.await_interrupt_for_test();
    let stop = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.interrupt(&worker_id).await }
    });
    assert!(matches!(
        within(SETTLE_TIMEOUT, "the stop to be accepted", accepted).await?,
        InterruptKind::Interrupt(_)
    ));
    within(
        SETTLE_TIMEOUT,
        "the accepted stops to finish",
        worker.join_accepted_stops_for_test(),
    )
    .await??;
    assert_eq!(
        worker.selected_owner_failure_for_test().await,
        Some(ToolOwnerFailureMetadata::Lifecycle)
    );
    release_result.send(false).unwrap();

    within(SETTLE_TIMEOUT, "the stop", stop).await???;
    within(SETTLE_TIMEOUT, "the stopped call", call).await???;
    let what = "the stopped caller to unload";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            if worker.is_loaded().await {
                Ok(Err("the caller is loaded".to_string()))
            } else {
                Ok(Ok(()))
            }
        }),
    )
    .await??;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name.replace('-', "_")
                        == "hold_fire_and_forget_capable_staging" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("the method started");
    let finished = after_return_finished(&oplog, &invocation)
        .expect("the method's result is recorded at its export's return");
    let child = *after_return_tool_starts(&oplog)
        .first()
        .expect("the method staged the capable tool call");
    assert!(
        !oplog.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.start_index == child,
            PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == child,
            _ => false,
        }),
        "the stop retires the staged call before it ends: {oplog:#?}"
    );
    assert!(
        after_return_settled(&oplog, &invocation).is_empty(),
        "the interrupted drain does not settle: {oplog:#?}"
    );
    assert!(
        oplog.iter().any(|entry| entry.oplog_index > finished
            && matches!(entry.entry, PublicOplogEntry::Interrupted(_))),
        "the stop interrupts the drain after the result: {oplog:#?}"
    );
    assert!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "the stop fails nothing: {oplog:#?}"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn active_stream_crash_replays_pinned_activation_with_fresh_attachments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "active-stream-crash");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    executor
        .invoke_agent(
            &fixture.caller,
            &agent_id,
            "hold_open_stdin",
            data_value!(1_u32),
        )
        .await?;
    let original = within(
        SETTLE_TIMEOUT,
        "the durable tool Start",
        spin_until(SETTLE_TIMEOUT, "the durable tool Start", || async {
            match executor
                .active_entity_metadata(&owned_agent_id)
                .await
                .and_then(|active| active.tool_operations.operations.into_iter().next())
            {
                Some(operation)
                    if operation.start_index.is_some() && operation.attachment_count == 2 =>
                {
                    Ok(Ok(operation))
                }
                other => Ok(Err(format!("operation: {other:?}"))),
            }
        }),
    )
    .await??;
    let original_start = original.start_index.expect("durable tool Start index");
    assert_eq!(original.attachment_count, 2);

    fixture.undeploy();
    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let replayed = within(
        SETTLE_TIMEOUT,
        "the replayed durable tool Start",
        spin_until(
            SETTLE_TIMEOUT,
            "the replayed durable tool Start",
            || async {
                match executor
                    .active_entity_metadata(&owned_agent_id)
                    .await
                    .and_then(|active| active.tool_operations.operations.into_iter().next())
                {
                    Some(operation)
                        if operation.start_index.is_some() && operation.attachment_count == 2 =>
                    {
                        Ok(Ok(operation))
                    }
                    other => Ok(Err(format!("operation: {other:?}"))),
                }
            },
        ),
    )
    .await??;
    assert_eq!(replayed.start_index, Some(original_start));
    assert_eq!(replayed.attachment_count, 2);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "lifecycle recovery must not poison the incomplete entity Start with a durable Error"
    );
    assert_no_transient_stream_identity(&oplog, "the owner oplog after lifecycle recovery")?;

    executor.interrupt(&worker_id).await?;
    assert_no_active_tool_work(executor, &owned_agent_id).await;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn suspended_restart_replays_completed_tool_without_semantic_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        start_suspending_filesystem_fixture(deps, last_unique_id, provider, caller).await?;
    let executor = &fixture.executor;

    let mut promise_checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "suspended-restart-completed-tool");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            promise_checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();
    let key = IdempotencyKey::fresh();
    let expected = b"distinctive-suspended-restart".to_vec();
    let invocation = executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &agent_id,
        &key,
        "completed_capable_tool_then_promise",
        data_value!("/suspended-restart.bin", expected.clone()),
    );

    let checkpoint = promise_checkpoints.reach("completed-capable-tool").await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let what = "the suspended owner to finish unloading";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            if executor.worker_is_loaded(&owned_agent_id).await {
                Ok(Err("the owner is loaded".to_string()))
            } else {
                Ok(Ok(()))
            }
        }),
    )
    .await??;

    executor.simulated_crash(&worker_id).await?;
    executor
        .complete_promise_at(&worker_id, checkpoint.oplog_index)
        .await?;
    let result: Vec<u8> = within(
        SETTLE_TIMEOUT,
        "the original invocation to finish after the suspended restart",
        invocation,
    )
    .await???
    .into_typed()?;
    assert_eq!(result, expected);
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/suspended-restart.bin")
            .await?,
        expected
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "lifecycle restart must not charge a semantic retry"
    );
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Interrupted(_))),
        "simulated crash must not manufacture a terminal interruption"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name.replace('-', "_")
                                == "completed_capable_tool_then_promise"
                    )
            ))
            .count(),
        1,
        "restart must retain the original logical invocation"
    );
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.retry_count,
        0
    );
    let follow_up: String = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "read_owner_file",
            data_value!("/suspended-restart.bin"),
        )
        .await?
        .into_typed()?;
    assert_eq!(follow_up.into_bytes(), expected);

    drop(promise_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn restart_drains_a_live_entity_without_semantic_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        start_suspending_filesystem_fixture(deps, last_unique_id, provider, caller).await?;
    let executor = &fixture.executor;

    let mut drain_checkpoints = CrashCheckpointServer::start().await?;
    let drain_agent_id = agent_key!(CALLER_AGENT_TYPE, "restart-drains-live-entity");
    let drain_worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            drain_agent_id.clone(),
            drain_checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owned_drain_agent = drain_worker_id.clone();
    let drain_key = IdempotencyKey::fresh();
    let drain_invocation = executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &drain_agent_id,
        &drain_key,
        "collect_capable",
        data_value!("hold-body:/restart-drain.bin", b"drain-me".to_vec()),
    );
    let drain_checkpoint = drain_checkpoints.reach("capable-body").await?;
    let held_operation = executor
        .active_entity_metadata(&owned_drain_agent)
        .await
        .and_then(|metadata| metadata.tool_operations.operations.into_iter().next())
        .ok_or_else(|| anyhow::anyhow!("live tool operation was not registered"))?;
    assert_eq!(held_operation.admission, ToolBodyAdmissionMetadata::Running);
    let drain_worker = executor.active_agent(&owned_drain_agent).await.unwrap();
    let restart = tokio::spawn(async move {
        let worker = drain_worker.primary();
        worker.set_interrupting(InterruptKind::Restart).await?;
        worker.join_accepted_stops_for_test().await
    });
    within(
        SETTLE_TIMEOUT,
        "the restart to cancel the blocked live entity body",
        restart,
    )
    .await???;
    assert!(!drain_invocation.is_finished());
    let replay_checkpoint = drain_checkpoints.reach("capable-body").await?;
    drop(drain_checkpoint);
    replay_checkpoint
        .release()
        .map_err(|_| anyhow::anyhow!("replayed tool checkpoint dropped before release"))?;
    let drained: StreamEvidence = within(
        SETTLE_TIMEOUT,
        "the tool invocation to recover after the restart",
        drain_invocation,
    )
    .await???
    .into_typed()?;
    assert_eq!(drained.chunks_read, 1);
    assert_eq!(drained.bytes_read, 8);
    assert_eq!(
        executor
            .get_file_contents(&drain_worker_id, "/restart-drain.bin")
            .await?,
        b"drain-me".as_slice()
    );
    let stored_drain_key = executor
        .external_invocation_key(&drain_worker_id.agent_id, &drain_key, "collect_capable")
        .await?;
    let drain_oplog = executor
        .get_oplog(&drain_worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(
        drain_oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "live-body restart must not charge a semantic retry"
    );
    assert!(
        drain_oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Interrupted(_))),
        "live-body restart must not manufacture a terminal interruption"
    );
    assert_eq!(
        drain_oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name.replace('-', "_") == "collect_capable"
                                && method.invocation_id == stored_drain_key
                    )
            ))
            .count(),
        1,
        "live-body restart must retain the original keyed logical invocation"
    );
    assert_eq!(
        executor
            .get_worker_metadata(&drain_worker_id)
            .await?
            .retry_count,
        0
    );
    let drain_follow_up: String = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &drain_agent_id,
            "read_owner_file",
            data_value!("/restart-drain.bin"),
        )
        .await?
        .into_typed()?;
    assert_eq!(drain_follow_up.as_bytes(), b"drain-me");
    drop(drain_checkpoints);
    Ok(())
}

/// Starts the Rust provider fixture on an executor that suspends an idle agent after 100 ms, and
/// deploys the provider's tools with filesystem access to the caller.
async fn start_suspending_filesystem_fixture(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
) -> anyhow::Result<RustProviderFixture> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.suspend.suspend_after = Duration::from_millis(100);
        })
        .with_agent_sockets(),
    )
    .await?;
    let mut deployment = fixture.provider_deployment();
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    fixture.deploy(deployment);
    Ok(fixture)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompletedReconstructionExclusiveCase {
    Success,
    Divergence,
    ExecutorShutdownDuringBodyValidation,
    RestartDuringBodyValidation,
    CrashReplayClaimWindow,
    EntityCustomRootCrashReplay,
}

impl CompletedReconstructionExclusiveCase {
    /// The name of the case's caller agent.
    fn agent_name(self) -> &'static str {
        match self {
            Self::Success => "exclusive-p2-success",
            Self::Divergence => "exclusive-p2-divergence",
            Self::ExecutorShutdownDuringBodyValidation => "exclusive-p2-body-validation-shutdown",
            Self::RestartDuringBodyValidation => "exclusive-p2-body-validation-restart",
            Self::CrashReplayClaimWindow => "exclusive-p2-crash-replay-window",
            Self::EntityCustomRootCrashReplay => "exclusive-p2-entity-custom-root",
        }
    }

    /// The caller method that holds the reconstruction before the exclusive clock.
    fn method_name(self) -> &'static str {
        match self {
            Self::EntityCustomRootCrashReplay => {
                "hold_entity_custom_root_reconstruction_before_exclusive_clock"
            }
            _ => "hold_completed_reconstruction_before_exclusive_clock",
        }
    }
}

/// Crashes the agent while its original invocation is held at the success gate, and releases the
/// gate as a restart, so the next start reconstructs the invocation from the oplog.
async fn crash_at_held_invocation_success(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    original_success: AgentInvocationSuccessGateHandle,
) -> anyhow::Result<()> {
    let owned_worker_id = OwnedAgentId::new(executor.context.default_environment_id, worker_id);
    let (crash, ()) = tokio::join!(executor.simulated_crash(&owned_worker_id), async {
        original_success.abort_as_restart();
    });
    crash?;
    drop(original_success);
    Ok(())
}

/// Checks the recovered oplog of an invocation whose completed tool call was reconstructed: the
/// invocation started once and finished once, the entity `Start` settled exactly once before the
/// finish, every `Start` the invocation recorded has a terminal, and no positional `Start` or
/// `End` follows the finish.
fn assert_replayed_reconstruction_invocation_settled(
    oplog: &[PublicOplogEntryWithIndex],
    method_name: &str,
    entity_start: OplogIndex,
) {
    let started = oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name.replace('-', "_") == method_name
                    )
            )
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(started.len(), 1, "{method_name} must start exactly once");
    let started = started[0];
    let finished = oplog
        .iter()
        .filter(|entry| {
            entry.oplog_index > started
                && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(finished.len(), 1, "{method_name} must finish exactly once");
    let finished = finished[0];
    let terminals_of = |start: OplogIndex| {
        oplog
            .iter()
            .filter(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.start_index == start,
                PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == start,
                _ => false,
            })
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    let entity_terminals = terminals_of(entity_start);
    assert_eq!(
        entity_terminals.len(),
        1,
        "the entity Start {entity_start} must settle exactly once"
    );
    assert!(entity_terminals[0] < finished);
    for entry in oplog
        .iter()
        .filter(|entry| entry.oplog_index > started && entry.oplog_index < finished)
    {
        if matches!(entry.entry, PublicOplogEntry::Start(_)) {
            let terminals = terminals_of(entry.oplog_index);
            assert_eq!(
                terminals.len(),
                1,
                "Start {} of {method_name} must have exactly one terminal",
                entry.oplog_index
            );
            assert!(terminals[0] < finished);
        }
    }
    assert!(
        oplog.iter().all(|entry| entry.oplog_index < finished
            || !matches!(
                entry.entry,
                PublicOplogEntry::Start(_) | PublicOplogEntry::End(_)
            )),
        "no positional Start or End may follow the finish of {method_name}"
    );
}

async fn run_completed_reconstruction_exclusive_p2_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    case: CompletedReconstructionExclusiveCase,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.limits.max_tool_attachment_bytes = 64;
        }),
    )
    .await?;
    let deployment = fixture.provider_deployment();
    fixture.deploy(deployment.clone());
    let executor = &fixture.executor;

    let method = case.method_name();
    let agent_id = agent_key!(CALLER_AGENT_TYPE, case.agent_name());
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let what = "the caller initialization";
    within(
        SETTLE_TIMEOUT,
        what,
        poll_until(SETTLE_TIMEOUT, CALLER_INIT_POLL_INTERVAL, what, || async {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            if metadata.status == AgentStatus::Idle
                && metadata.pending_invocation_count == 0
                && metadata.last_oplog_index > OplogIndex::INITIAL
            {
                return Ok(Ok(()));
            }
            Ok(Err(format!(
                "status {:?}, {} pending invocations, last index {}",
                metadata.status, metadata.pending_invocation_count, metadata.last_oplog_index
            )))
        }),
    )
    .await??;
    let owned_agent_id = worker_id.clone();
    let mut original_success = executor.gate_next_agent_invocation_success(&worker_id.agent_id);
    let invocation =
        executor.invoke_and_await_agent(&fixture.caller, &agent_id, method, data_value!());
    tokio::pin!(invocation);

    let validate_recovery = async {
        within(
            SETTLE_TIMEOUT,
            "the original agent invocation to reach the success gate",
            original_success.entered(),
        )
        .await?;
        wait_for_active_tool_operations(executor, &owned_agent_id, 0).await?;
        let reconstruction_start =
            wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?;
        if case == CompletedReconstructionExclusiveCase::RestartDuringBodyValidation {
            let recorded = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let clock = HostFunctionName::WallClockNow.to_string();
            assert!(
                recorded.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::Start(start) if start.function_name == clock
                )),
                "the lifecycle test must keep normal wall-clock recording"
            );
        }
        if case == CompletedReconstructionExclusiveCase::Divergence {
            let updated_component = executor
                .update_component(&fixture.caller.id, caller.wasm_name.as_str())
                .await?;
            fixture.environment_state.set_tool_deployment(
                fixture.context.default_environment_id,
                fixture.caller.id,
                updated_component.revision,
                Some(deployment.clone()),
            );
            executor
                .auto_update_worker(&worker_id, updated_component.revision, true)
                .await?;
        }

        if matches!(
            case,
            CompletedReconstructionExclusiveCase::CrashReplayClaimWindow
                | CompletedReconstructionExclusiveCase::EntityCustomRootCrashReplay
        ) {
            let mut claim = executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
            crash_at_held_invocation_success(executor, &worker_id.agent_id, original_success)
                .await?;
            let start = within(
                SETTLE_TIMEOUT,
                "crash-replay reconstruction claim was not reached",
                claim.entered(),
            )
            .await?;
            assert_eq!(start, reconstruction_start);
            claim.release();
            return Ok::<_, anyhow::Error>(reconstruction_start);
        }
        let mut reconstruction_body =
            executor.gate_next_completed_entity_reconstruction(&worker_id.agent_id);
        if case == CompletedReconstructionExclusiveCase::Divergence {
            executor.diverge_next_completed_entity_reconstruction(&worker_id.agent_id);
        }
        let mut replayed_claim =
            executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
        crash_at_held_invocation_success(executor, &worker_id.agent_id, original_success).await?;
        let claimed_start = within(
            SETTLE_TIMEOUT,
            "replayed reconstruction claim was not reached",
            replayed_claim.entered(),
        )
        .await?;
        assert_eq!(claimed_start, reconstruction_start);
        replayed_claim.release();
        let mut replayed_success = (case == CompletedReconstructionExclusiveCase::Success)
            .then(|| executor.gate_next_agent_invocation_success(&worker_id.agent_id));

        match case {
            CompletedReconstructionExclusiveCase::Success => {
                let replayed_success = replayed_success.as_mut().unwrap();
                within(
                    SETTLE_TIMEOUT,
                    "the completed reconstruction to reach the body validation gate",
                    reconstruction_body.entered(),
                )
                .await?;
                assert_pending_for(
                    &mut Box::pin(replayed_success.entered()),
                    ELECTION_PENDING_WINDOW,
                    "owner invocation finished before completed reconstruction validation",
                )
                .await;
                reconstruction_body.release();
                within(
                    SETTLE_TIMEOUT,
                    "the replayed agent invocation to finish",
                    replayed_success.entered(),
                )
                .await?;
                replayed_success.release();
            }
            CompletedReconstructionExclusiveCase::Divergence => {
                within(
                    SETTLE_TIMEOUT,
                    "the divergent reconstruction to reach the body validation gate",
                    reconstruction_body.entered(),
                )
                .await?;
                let settling_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                assert!(
                    settling_oplog
                        .iter()
                        .all(|entry| !matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_))),
                    "ReplayFinished finalized the pending update before reconstruction validation"
                );
                let owner_failure = executor.wait_for_tool_owner_failure(&owned_agent_id);
                tokio::pin!(owner_failure);
                assert!(matches!(
                    futures::poll!(owner_failure.as_mut()),
                    std::task::Poll::Pending
                ));
                let mut source_claim =
                    executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
                reconstruction_body.release();
                let owner_failure = tokio::time::timeout(SETTLE_TIMEOUT, owner_failure)
                    .await
                    .map_err(|_| anyhow::anyhow!("divergence did not select an owner failure"))??;
                assert!(owner_failure.owner_failure_selected);
                assert_eq!(
                    owner_failure.owner_failure,
                    Some(ToolOwnerFailureMetadata::Infrastructure)
                );
                let failed_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                assert!(
                    failed_oplog
                        .iter()
                        .all(|entry| !matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_))),
                    "divergent reconstruction permitted ReplayFinished update finalization"
                );
                let source_start = within(
                    SETTLE_TIMEOUT,
                    "source-revision reconstruction claim was not reached",
                    source_claim.entered(),
                )
                .await?;
                assert_eq!(source_start, reconstruction_start);
                source_claim.release();
            }
            CompletedReconstructionExclusiveCase::CrashReplayClaimWindow
            | CompletedReconstructionExclusiveCase::EntityCustomRootCrashReplay => unreachable!(),
            CompletedReconstructionExclusiveCase::ExecutorShutdownDuringBodyValidation => {
                within(
                    SETTLE_TIMEOUT,
                    "the completed reconstruction to reach the body validation gate",
                    reconstruction_body.entered(),
                )
                .await?;
                executor.shutdown_and_wait_for_invocation_loops().await?;
            }
            CompletedReconstructionExclusiveCase::RestartDuringBodyValidation => {
                within(
                    SETTLE_TIMEOUT,
                    "the completed reconstruction to reach the body validation gate",
                    reconstruction_body.entered(),
                )
                .await?;
                let mut next_claim =
                    executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
                eprintln!(
                    "LIFECYCLE_PROBE restart while historical body {reconstruction_start} is held before validation"
                );
                // Normal lifecycle cancellation must destroy the blocked body's Store and
                // settle its reconstruction ownership. Do not release its validation gate.
                executor.simulated_crash(&worker_id).await?;
                let next_start = within(
                    SETTLE_TIMEOUT,
                    "the restart to install a generation and reclaim the entity",
                    next_claim.entered(),
                )
                .await?;
                assert_eq!(next_start, reconstruction_start);
                eprintln!("LIFECYCLE_PROBE next Store reclaimed historical body {next_start}");
                next_claim.release();
            }
        }
        Ok::<_, anyhow::Error>(reconstruction_start)
    };

    let (invocation_result, validation_result) = tokio::join!(
        tokio::time::timeout(RESTART_CALL_TIMEOUT, &mut invocation),
        validate_recovery
    );
    let reconstruction_start = validation_result?;
    let invocation_result = invocation_result
        .map_err(|_| anyhow::anyhow!("exclusive-P2 reconstruction invocation timed out"))?;
    match case {
        CompletedReconstructionExclusiveCase::Success
        | CompletedReconstructionExclusiveCase::RestartDuringBodyValidation
        | CompletedReconstructionExclusiveCase::CrashReplayClaimWindow => {
            invocation_result?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_replayed_reconstruction_invocation_settled(&oplog, method, reconstruction_start);
        }
        CompletedReconstructionExclusiveCase::EntityCustomRootCrashReplay => {
            invocation_result?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_replayed_reconstruction_invocation_settled(&oplog, method, reconstruction_start);
            let custom_roots = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(params)
                        if params.function_name == "golem-it::entity-custom-root" =>
                    {
                        Some(params.parent_start_index)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                custom_roots,
                vec![Some(reconstruction_start)],
                "the body's root custom invocation must record the entity Start as its parent"
            );
        }
        CompletedReconstructionExclusiveCase::Divergence => {
            invocation_result?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_replayed_reconstruction_invocation_settled(&oplog, method, reconstruction_start);
            let failed_updates = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::FailedUpdate(failed) => Some(failed),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(failed_updates.len(), 1, "{failed_updates:?}");
            assert!(
                failed_updates[0]
                    .details
                    .as_deref()
                    .is_some_and(|details| details.starts_with("UPDATE_REPLAY_FAILED")),
                "{:?}",
                failed_updates[0].details
            );
            assert!(
                oplog.iter().all(|entry| !matches!(
                    entry.entry,
                    PublicOplogEntry::Error(_) | PublicOplogEntry::SuccessfulUpdate(_)
                )),
                "the divergent update replay wrote an invocation error or applied the update"
            );
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            assert_eq!(metadata.component_revision, fixture.caller.revision);
        }
        CompletedReconstructionExclusiveCase::ExecutorShutdownDuringBodyValidation => {
            assert!(
                invocation_result.is_err(),
                "an executor shutdown during body validation must fail the owner invocation"
            );
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn completed_reconstruction_validates_during_recorded_clock_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_completed_reconstruction_exclusive_p2_case(
        last_unique_id,
        deps,
        provider,
        caller,
        CompletedReconstructionExclusiveCase::Success,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn recorded_clock_replay_preserves_entity_custom_root_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_completed_reconstruction_exclusive_p2_case(
        last_unique_id,
        deps,
        provider,
        caller,
        CompletedReconstructionExclusiveCase::EntityCustomRootCrashReplay,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn recorded_clock_replay_recovers_after_held_reconstruction_claim(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_completed_reconstruction_exclusive_p2_case(
        last_unique_id,
        deps,
        provider,
        caller,
        CompletedReconstructionExclusiveCase::CrashReplayClaimWindow,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn completed_reconstruction_divergence_fails_automatic_update_and_runs_on_source_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_completed_reconstruction_exclusive_p2_case(
        last_unique_id,
        deps,
        provider,
        caller,
        CompletedReconstructionExclusiveCase::Divergence,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn restart_cancels_completed_reconstruction_during_body_validation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_completed_reconstruction_exclusive_p2_case(
        last_unique_id,
        deps,
        provider,
        caller,
        CompletedReconstructionExclusiveCase::RestartDuringBodyValidation,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn executor_shutdown_cancels_completed_reconstruction_during_body_validation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_completed_reconstruction_exclusive_p2_case(
        last_unique_id,
        deps,
        provider,
        caller,
        CompletedReconstructionExclusiveCase::ExecutorShutdownDuringBodyValidation,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn completed_reconstruction_validates_before_delivering_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "completed-reconstruction-barrier");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            provider_and_caller_env(&provider_checkpoints, &caller_checkpoints),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();

    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "hold_completed_reconstruction_barrier",
        data_value!(),
    );
    let crash_and_validate = async {
        let original_body = provider_checkpoints
            .reach("historical-reconstruction-body")
            .await?;
        wait_for_active_tool_operations(executor, &owned_agent_id, 1).await?;
        original_body
            .release()
            .map_err(|_| anyhow::anyhow!("original reconstruction body gate was dropped"))?;
        wait_for_active_tool_operations(executor, &owned_agent_id, 0).await?;
        let original_live = caller_checkpoints
            .reach("reconstruction-live-effect")
            .await?;
        let mut reconstruction_claim =
            executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
        let mut reconstruction_body =
            executor.gate_next_completed_entity_reconstruction(&worker_id.agent_id);
        executor.simulated_crash(&worker_id).await?;
        drop(original_live);
        let reconstruction_start = within(
            SETTLE_TIMEOUT,
            "historical reconstruction claim was not reached",
            reconstruction_claim.entered(),
        )
        .await?;
        assert_eq!(
            reconstruction_start,
            wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?
        );

        reconstruction_claim.release();
        within(
            SETTLE_TIMEOUT,
            "the completed reconstruction body to settle",
            reconstruction_body.entered(),
        )
        .await?;
        assert!(
            caller_checkpoints.try_next().is_none(),
            "the tool result was delivered before completed reconstruction validation"
        );
        reconstruction_body.release();
        let replayed_live = caller_checkpoints
            .reach("reconstruction-live-effect")
            .await?;
        replayed_live
            .release()
            .map_err(|_| anyhow::anyhow!("replayed live-effect gate was dropped"))?;
        Ok::<_, anyhow::Error>(())
    };
    let _ = tokio::try_join!(invocation, crash_and_validate)?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(params)
                        if params.function_name == ENTITY_INVOKE_FN
                )
            })
            .count(),
        1
    );
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn incomplete_custom_durability_waits_for_completed_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(
        CALLER_AGENT_TYPE,
        "incomplete-custom-reconstruction-barrier"
    );
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            caller_checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();
    let mut original_body =
        executor.gate_next_live_entity_body_completion(&worker_id.agent_id, "streaming");

    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "hold_completed_reconstruction_before_incomplete_custom",
        data_value!(),
    );
    let crash_and_validate = async {
        within(
            SETTLE_TIMEOUT,
            "the original entity body to complete",
            original_body.entered(),
        )
        .await?;
        let original_before_custom = caller_checkpoints
            .reach("before-reconstruction-custom-effect")
            .await?;
        original_body.release();
        wait_for_active_tool_operations(executor, &owned_agent_id, 0).await?;
        executor.commit_oplog(&worker_id.agent_id).await?;
        let entity_start =
            wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?;
        original_before_custom
            .release()
            .map_err(|_| anyhow::anyhow!("original custom-start gate was dropped"))?;
        let original_custom = caller_checkpoints
            .reach("reconstruction-custom-effect")
            .await?;
        let original_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let custom_start = original_oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem-it::reconstruction-barrier-custom-effect" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("recorded custom durability Start was not found"))?;
        let entity_terminal = original_oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::End(params) if params.start_index == entity_start => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("recorded entity terminal was not found"))?;
        assert!(
            entity_terminal < custom_start,
            "completed entity terminal must precede the abandoned custom suffix"
        );
        assert!(!original_oplog.iter().any(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == custom_start)
                || matches!(&entry.entry, PublicOplogEntry::Cancelled(params) if params.start_index == custom_start)
        }));
        let mut reconstruction_claim =
            executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
        let mut reconstruction_body =
            executor.gate_next_completed_entity_reconstruction(&worker_id.agent_id);
        // Keep the original gate unresolved while recovery starts so the custom call cannot gain
        // a terminal during teardown.
        executor.simulated_crash(&worker_id).await?;
        let reconstruction_start = within(
            SETTLE_TIMEOUT,
            "historical reconstruction claim was not reached",
            reconstruction_claim.entered(),
        )
        .await?;
        assert_eq!(reconstruction_start, entity_start);
        reconstruction_claim.release();
        within(
            SETTLE_TIMEOUT,
            "the completed reconstruction body to settle",
            reconstruction_body.entered(),
        )
        .await?;
        wait_for_owner_replay_settling(executor, &owned_agent_id).await?;
        assert!(!executor.owner_replay_is_live(&owned_agent_id).await?);
        assert_pending_for(
            &mut Box::pin(caller_checkpoints.recv()),
            ELECTION_PENDING_WINDOW,
            "the incomplete custom invocation bypassed the primary reconstruction barrier",
        )
        .await;
        assert!(!executor.owner_replay_is_live(&owned_agent_id).await?);
        reconstruction_body.release();
        let replayed_custom = within(
            SETTLE_TIMEOUT,
            "replayed custom effect remained blocked",
            caller_checkpoints.recv(),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("caller checkpoint server stopped"))?;
        assert_eq!(replayed_custom.name, original_custom.name);
        replayed_custom
            .release()
            .map_err(|_| anyhow::anyhow!("replayed custom-effect gate was dropped"))?;
        drop(original_custom);
        Ok::<_, anyhow::Error>(())
    };
    let _ = tokio::try_join!(invocation, crash_and_validate)?;

    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/reconstruction-custom-order.log")
            .await?,
        b"C".as_slice(),
        "the repaired custom effect must commit exactly once after body validation"
    );
    drop(caller_checkpoints);
    Ok(())
}

/// Like [`incomplete_custom_durability_waits_for_completed_reconstruction`], but the completed
/// entity body and the caller Store record interleaved positional entries: the provider body is
/// held at its own crash checkpoint (inside the entity Store) while the caller Store performs a
/// checkpoint HTTP request and an atomic TCP gate before its incomplete custom durability. On
/// recovery, the entity's historical reconstruction runs in its own Store and the caller's
/// positional replay must not consume the entity-owned entries — nor may the entity
/// reconstruction consume the caller's — before the custom call reaches the reconstruction
/// barrier.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn incomplete_custom_durability_waits_for_overlapping_completed_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(
        CALLER_AGENT_TYPE,
        "incomplete-custom-reconstruction-overlap"
    );
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            provider_and_caller_env(&provider_checkpoints, &caller_checkpoints),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();

    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "hold_completed_reconstruction_overlapping_custom",
        data_value!(),
    );
    let crash_and_validate = async {
        // Both Stores reach their checkpoints while the other is still open, so the entity body's
        // remaining entries and the caller's checkpoint entries interleave in the shared oplog.
        let original_body = provider_checkpoints
            .reach("historical-reconstruction-body")
            .await?;
        let original_before_custom = caller_checkpoints
            .reach("before-reconstruction-custom-effect")
            .await?;
        wait_for_active_tool_operations(executor, &owned_agent_id, 1).await?;
        original_body
            .release()
            .map_err(|_| anyhow::anyhow!("original reconstruction body gate was dropped"))?;
        wait_for_active_tool_operations(executor, &owned_agent_id, 0).await?;
        original_before_custom
            .release()
            .map_err(|_| anyhow::anyhow!("original custom-start gate was dropped"))?;
        let original_custom = caller_checkpoints
            .reach("reconstruction-custom-effect")
            .await?;
        let entity_start =
            wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?;
        let original_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let custom_start = original_oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem-it::reconstruction-barrier-custom-effect" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("recorded custom durability Start was not found"))?;
        assert!(!original_oplog.iter().any(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == custom_start)
                || matches!(&entry.entry, PublicOplogEntry::Cancelled(params) if params.start_index == custom_start)
        }));
        let mut reconstruction_claim =
            executor.gate_next_entity_reconstruction_claim(&worker_id.agent_id);
        let mut reconstruction_body =
            executor.gate_next_completed_entity_reconstruction(&worker_id.agent_id);
        executor.simulated_crash(&worker_id).await?;
        let reconstruction_start = within(
            SETTLE_TIMEOUT,
            "historical reconstruction claim was not reached",
            reconstruction_claim.entered(),
        )
        .await?;
        assert_eq!(reconstruction_start, entity_start);
        reconstruction_claim.release();
        if tokio::time::timeout(SETTLE_TIMEOUT, reconstruction_body.entered())
            .await
            .is_err()
        {
            for entry in executor.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
                eprintln!("RECONSTRUCTION_FAILURE_OPLOG {entry:?}");
            }
            return Err(anyhow::anyhow!(
                "completed reconstruction body did not settle"
            ));
        }
        wait_for_owner_replay_settling(executor, &owned_agent_id).await?;
        assert!(!executor.owner_replay_is_live(&owned_agent_id).await?);
        assert_pending_for(
            &mut Box::pin(caller_checkpoints.recv()),
            ELECTION_PENDING_WINDOW,
            "the incomplete custom invocation bypassed the primary reconstruction barrier",
        )
        .await;
        assert!(!executor.owner_replay_is_live(&owned_agent_id).await?);
        reconstruction_body.release();
        let replayed_custom = within(
            SETTLE_TIMEOUT,
            "replayed custom effect remained blocked",
            caller_checkpoints.recv(),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("caller checkpoint server stopped"))?;
        assert_eq!(replayed_custom.name, original_custom.name);
        replayed_custom
            .release()
            .map_err(|_| anyhow::anyhow!("replayed custom-effect gate was dropped"))?;
        drop(original_custom);
        Ok::<_, anyhow::Error>(())
    };
    let _ = tokio::try_join!(invocation, crash_and_validate)?;

    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/reconstruction-custom-order.log")
            .await?,
        b"C".as_slice(),
        "the repaired custom effect must commit exactly once after body validation"
    );
    assert!(
        provider_checkpoints.try_next().is_none(),
        "the completed entity body must not re-execute during historical reconstruction"
    );
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn recorded_monotonic_clock_replays_across_incomplete_stream_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_clocked_stream_recovery(
        last_unique_id,
        deps,
        provider,
        caller,
        ClockRecovery::Recorded,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn incomplete_monotonic_clock_recovers_after_completed_stream(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_clocked_stream_recovery(
        last_unique_id,
        deps,
        provider,
        caller,
        ClockRecovery::Incomplete,
    )
    .await
}

/// Where the crash of the clocked stream test falls relative to the monotonic clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClockRecovery {
    /// The crash comes before the tool body starts; the recorded clock replays.
    Recorded,
    /// The crash comes after the completed tool, while a later clock call has no End.
    Incomplete,
}

async fn run_clocked_stream_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    recovery: ClockRecovery,
) -> anyhow::Result<()> {
    let incomplete_clock = recovery == ClockRecovery::Incomplete;
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "clocked-incomplete-stream");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let first: Vec<u8> = (0..64).collect();
    let second: Vec<u8> = (192..255).collect();
    let expected = [first.as_slice(), second.as_slice()].concat();
    let mut original_body_start =
        (!incomplete_clock).then(|| executor.gate_next_entity_body_start(&worker_id.agent_id));
    let path = if incomplete_clock {
        "hold-body:/clocked-stream.bin"
    } else {
        "/clocked-stream.bin"
    };
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "clocked_capable_checkpoint",
        data_value!(path, first, second),
    );
    tokio::pin!(invocation);

    let original_checkpoint = tokio::select! {
        checkpoint = async {
            if let Some(gate) = original_body_start.as_mut() {
                gate.entered().await;
                Ok(None)
            } else {
                checkpoints.recv().await.map(Some)
                    .ok_or_else(|| anyhow::anyhow!("crash checkpoint server stopped"))
            }
        } => checkpoint?,
        result = &mut invocation => {
            anyhow::bail!("clocked invocation finished before checkpoint: {result:?}");
        }
        () = tokio::time::sleep(SETTLE_TIMEOUT) => {
            anyhow::bail!("clocked tool did not reach its original body checkpoint");
        }
    };
    if let Some(checkpoint) = &original_checkpoint {
        assert_eq!(checkpoint.name, "capable-body");
    }
    executor.commit_oplog(&worker_id.agent_id).await?;
    let original_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let clock_starts: Vec<_> = original_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == MONOTONIC_CLOCK_NOW_FN => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    #[derive(FromSchema)]
    struct ClockTimestamp {
        nanos: u64,
    }
    let clocks: Vec<u64> = original_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if clock_starts.contains(&params.start_index) => Some(
                ClockTimestamp::from_value(
                    params
                        .response
                        .as_ref()
                        .expect("clock End response")
                        .value(),
                )
                .map(|time| time.nanos),
            ),
            _ => None,
        })
        .collect::<Result<_, _>>()?;
    assert!(
        clocks.len() >= 2,
        "normal clock calls must be recorded before the tool"
    );
    let recorded_elapsed = clocks[clocks.len() - 1].saturating_sub(clocks[clocks.len() - 2]);
    let incomplete_start = if incomplete_clock {
        let owner = worker_id.clone();
        let mut clock = executor.gate_next_monotonic_clock_start(&owner).await?;
        original_checkpoint
            .expect("capable body checkpoint")
            .release()
            .expect("release original tool body");
        within(
            SETTLE_TIMEOUT,
            "the clock to persist its Start after the completed tool",
            clock.entered(),
        )
        .await?;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let start = oplog
            .last_index_of(|entry| is_start_of(entry, MONOTONIC_CLOCK_NOW_FN))
            .expect("persisted clock Start");
        assert!(oplog.iter().all(|entry| !matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == start)));
        wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?;
        clock.abort_as_restart();
        Some(start)
    } else {
        executor.simulated_crash(&worker_id).await?;
        drop(original_body_start);
        None
    };

    let evidence: ClockedStreamEvidence = tokio::time::timeout(SETTLE_TIMEOUT, &mut invocation)
        .await
        .map_err(|_| {
            anyhow::anyhow!("clocked stream recovery deadlocked after checkpoint release")
        })??
        .into_typed()?;
    assert_eq!(evidence.before_tool_nanos, recorded_elapsed);
    assert!(evidence.after_tool_nanos >= evidence.before_tool_nanos);
    let expected_output = if incomplete_clock {
        [b"body-checkpoint".as_slice(), expected.as_slice()].concat()
    } else {
        expected.clone()
    };
    assert_evidence(&evidence.stream, &expected_output, 2, expected.len() as u64);
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/clocked-stream.bin")
            .await?,
        expected
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    if let Some(start) = incomplete_start {
        assert_eq!(oplog.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == start)).count(), 1, "incomplete clock must be repaired exactly once");
    }
    assert!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "clock and stream recovery must not write a replay error"
    );
    drop(checkpoints);
    Ok(())
}

/// Waits until the agent is idle with no pending invocation, yielding between reads.
async fn wait_for_idle(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    what: &str,
) -> anyhow::Result<()> {
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let metadata = executor.get_worker_metadata(worker_id).await?;
            if metadata.status == AgentStatus::Idle && metadata.pending_invocation_count == 0 {
                return Ok(Ok(()));
            }
            Ok(Err(format!(
                "status {:?}, {} pending invocations",
                metadata.status, metadata.pending_invocation_count
            )))
        }),
    )
    .await?
}

/// A crash checkpoint of the deterministic stream matrix: where the tool body waits, and what
/// the owner's tool operation looks like there.
#[derive(Clone, Copy)]
enum Checkpoint {
    Incapable {
        name: &'static str,
        checkpoint: &'static str,
        checkpoint_file: Option<&'static str>,
        entity_terminal: bool,
    },
    CapableStaging,
    Capable {
        name: &'static str,
        path: &'static str,
        checkpoint_file: &'static str,
        checkpoint_bytes: &'static [u8],
    },
    CapablePublished {
        path: &'static str,
        checkpoint_file: &'static str,
        checkpoint_bytes: &'static [u8],
    },
}

impl Checkpoint {
    fn name(self) -> &'static str {
        match self {
            Self::Incapable { name, .. } | Self::Capable { name, .. } => name,
            Self::CapableStaging => "capable-staging",
            Self::CapablePublished { .. } => "capable-published",
        }
    }

    fn expected_operation(self) -> Option<(ToolBodyAdmissionMetadata, ToolOperationLaneMetadata)> {
        match self {
            Self::Incapable {
                entity_terminal: false,
                ..
            } => Some((
                ToolBodyAdmissionMetadata::Running,
                ToolOperationLaneMetadata::None,
            )),
            Self::Incapable {
                entity_terminal: true,
                ..
            }
            | Self::CapablePublished { .. } => None,
            Self::CapableStaging => Some((
                ToolBodyAdmissionMetadata::Staging,
                ToolOperationLaneMetadata::None,
            )),
            Self::Capable { .. } => Some((
                ToolBodyAdmissionMetadata::Running,
                ToolOperationLaneMetadata::Granted,
            )),
        }
    }

    fn checkpoint_file(self) -> Option<(&'static str, &'static [u8])> {
        match self {
            Self::Incapable {
                checkpoint_file: Some(path),
                ..
            } => Some((path, b"reached")),
            Self::Capable {
                checkpoint_file,
                checkpoint_bytes,
                ..
            }
            | Self::CapablePublished {
                checkpoint_file,
                checkpoint_bytes,
                ..
            } => Some((checkpoint_file, checkpoint_bytes)),
            _ => None,
        }
    }

    fn expects_entity_terminal(self) -> bool {
        matches!(
            self,
            Self::Incapable {
                entity_terminal: true,
                ..
            } | Self::CapablePublished { .. }
        )
    }

    fn attachment_progress_ready(self, operation: &ToolOperationMetadata) -> bool {
        let (Some(stdin), Some(stdout)) = (&operation.stdin, &operation.stdout) else {
            return false;
        };
        match self {
            Self::Incapable {
                checkpoint: "before-input",
                ..
            } => {
                stdin.accepted_bytes == 0
                    && stdout.accepted_bytes == 0
                    && !stdin.terminal_selected
                    && !stdout.terminal_selected
            }
            Self::Incapable {
                checkpoint: "after-input-and-stdout",
                ..
            } => stdin.accepted_bytes >= 10 && stdout.delivered_bytes >= 17,
            Self::Incapable {
                checkpoint: "after-eof-before-terminal",
                ..
            } => {
                stdin.delivered_bytes >= 10
                    && stdin.terminal_selected
                    && stdout.delivered_bytes >= 12
                    && !stdout.terminal_selected
            }
            Self::Incapable {
                checkpoint: "after-stdout-terminal",
                ..
            } => {
                stdin.delivered_bytes >= 10
                    && stdout.delivered_bytes >= 15
                    && stdout.terminal_selected
            }
            Self::Incapable { .. } => true,
            Self::CapableStaging => stdin.accepted_bytes >= 6,
            Self::Capable {
                name: "capable-body",
                ..
            } => {
                stdin.delivered_bytes >= 12
                    && stdin.terminal_selected
                    && stdout.accepted_bytes >= 15
            }
            Self::Capable {
                name: "capable-completion",
                ..
            } => {
                stdin.delivered_bytes >= 18
                    && stdin.terminal_selected
                    && stdout.accepted_bytes >= 39
            }
            Self::Capable { .. } | Self::CapablePublished { .. } => false,
        }
    }
}

/// The executor and the crash checkpoint server that every checkpoint of the matrix shares.
struct MatrixFixture {
    fixture: RustProviderFixture,
    checkpoint_arrivals: CrashCheckpointServer,
}

/// One checkpoint's agent at its original checkpoint: the held gates, the durable entity
/// `Start` and, when the checkpoint follows it, the entity terminal as JSON.
struct CheckpointRun {
    worker_id: OwnedAgentId,
    original_body: Option<EntityReconstructionBodyGateHandle>,
    original_checkpoint: Option<CrashCheckpoint>,
    original_start: OplogIndex,
    original_terminal: Option<serde_json::Value>,
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn deterministic_stream_crash_checkpoint_matrix(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let checkpoint_arrivals = CrashCheckpointServer::start().await?;
    fixture.deploy(fixture.provider_deployment());
    let mut matrix = MatrixFixture {
        fixture,
        checkpoint_arrivals,
    };

    let checkpoints = [
        Checkpoint::Incapable {
            name: "before-input",
            checkpoint: "before-input",
            checkpoint_file: None,
            entity_terminal: false,
        },
        Checkpoint::Incapable {
            name: "after-input-and-stdout",
            checkpoint: "after-input-and-stdout",
            checkpoint_file: Some("/after-input-and-stdout.checkpoint"),
            entity_terminal: false,
        },
        Checkpoint::Incapable {
            name: "after-eof-before-terminal",
            checkpoint: "after-eof-before-terminal",
            checkpoint_file: Some("/after-eof-before-terminal.checkpoint"),
            entity_terminal: false,
        },
        Checkpoint::Incapable {
            name: "after-stdout-terminal",
            checkpoint: "after-stdout-terminal",
            checkpoint_file: Some("/after-stdout-terminal.checkpoint"),
            entity_terminal: false,
        },
        Checkpoint::Incapable {
            name: "after-entity-terminal",
            checkpoint: "after-terminal-before-result",
            checkpoint_file: Some("/after-terminal-before-result.checkpoint"),
            entity_terminal: true,
        },
        Checkpoint::CapableStaging,
        Checkpoint::Capable {
            name: "capable-body",
            path: "hold-body:/capable-body.checkpoint",
            checkpoint_file: "/capable-body.checkpoint",
            checkpoint_bytes: b"capable-body",
        },
        Checkpoint::Capable {
            name: "capable-completion",
            path: "hold-completion:/capable-completion.checkpoint",
            checkpoint_file: "/capable-completion.checkpoint",
            checkpoint_bytes: b"capable-completion:buffered",
        },
        Checkpoint::CapablePublished {
            path: "order:U:/capable-published.bin",
            checkpoint_file: "/capable-order.log",
            checkpoint_bytes: b"U",
        },
    ];
    let checkpoint_filter = std::env::var("GOLEM_TEST_CRASH_CHECKPOINT").ok();
    if let Some(filter) = &checkpoint_filter {
        anyhow::ensure!(
            checkpoints
                .iter()
                .any(|checkpoint| checkpoint.name() == filter),
            "unknown GOLEM_TEST_CRASH_CHECKPOINT {filter:?}; expected one of: {:?}",
            checkpoints.map(Checkpoint::name)
        );
    }

    for checkpoint in checkpoints {
        if checkpoint_filter
            .as_deref()
            .is_some_and(|filter| filter != checkpoint.name())
        {
            continue;
        }
        let mut run = run_to_checkpoint(&mut matrix, checkpoint).await?;
        let replayed_checkpoint = crash_and_replay(&mut matrix, checkpoint, &mut run).await?;
        assert_checkpoint_history(&matrix, checkpoint, &run).await?;

        let executor = &matrix.fixture.executor;
        replayed_checkpoint
            .release()
            .map_err(|_| anyhow::anyhow!("replayed component gate was dropped before release"))?;
        let cleanup = tokio::time::timeout(SETTLE_TIMEOUT, async {
            loop {
                if executor
                    .active_entity_metadata(&run.worker_id)
                    .await
                    .is_none_or(|active| {
                        active.tool_operations.operations.is_empty()
                            && active.lane.holder.is_none()
                            && active.lane.active_invocation_count == 0
                            && active.slots.iter().all(|slot| slot.invocations.is_empty())
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        if cleanup.is_err() {
            let active = executor.active_entity_metadata(&run.worker_id).await;
            anyhow::bail!(
                "timed out waiting for `{}` checkpoint release cleanup; active metadata: {active:#?}",
                checkpoint.name()
            );
        }
        if let Some((path, expected)) = checkpoint.checkpoint_file() {
            assert_eq!(
                tokio::time::timeout(
                    SETTLE_TIMEOUT,
                    executor.get_file_contents(&run.worker_id, path),
                )
                .await
                .map_err(|_| anyhow::anyhow!("checkpoint filesystem inspection timed out"))??,
                expected,
                "checkpoint filesystem bytes must be exact after replay at `{}`",
                checkpoint.name()
            );
        }
        executor.delete_worker(&run.worker_id).await?;
    }

    drop(matrix.checkpoint_arrivals);

    Ok(())
}

/// Starts the checkpoint's agent, runs its call to the checkpoint, and waits until the owner's
/// tool operation (or its recorded entity terminal) matches the checkpoint.
async fn run_to_checkpoint(
    matrix: &mut MatrixFixture,
    checkpoint: Checkpoint,
) -> anyhow::Result<CheckpointRun> {
    let executor = &matrix.fixture.executor;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, format!("crash-{}", checkpoint.name()));
    let worker_id = executor
        .start_agent_with(
            &matrix.fixture.caller.id,
            agent_id.clone(),
            matrix.checkpoint_arrivals.agent_env(""),
            Vec::new(),
        )
        .await?;
    let mut original_body = (checkpoint.name() == "before-input")
        .then(|| executor.gate_next_entity_body_start(&worker_id.agent_id));
    match checkpoint {
        Checkpoint::Incapable { checkpoint, .. } => {
            executor
                .invoke_agent(
                    &matrix.fixture.caller,
                    &agent_id,
                    "hold_incapable_checkpoint",
                    data_value!(checkpoint),
                )
                .await?;
        }
        Checkpoint::CapableStaging => {
            executor
                .invoke_agent(
                    &matrix.fixture.caller,
                    &agent_id,
                    "hold_capable_staging_checkpoint",
                    data_value!(b"staged".to_vec()),
                )
                .await?;
        }
        Checkpoint::Capable { path, name, .. } => {
            executor
                .invoke_agent(
                    &matrix.fixture.caller,
                    &agent_id,
                    "hold_capable_checkpoint",
                    data_value!(path, name.as_bytes().to_vec()),
                )
                .await?;
        }
        Checkpoint::CapablePublished { path, .. } => {
            executor
                .invoke_agent(
                    &matrix.fixture.caller,
                    &agent_id,
                    "hold_capable_published_checkpoint",
                    data_value!(path, checkpoint.name().as_bytes().to_vec()),
                )
                .await?;
        }
    }

    let original_checkpoint =
        tokio::time::timeout(SETTLE_TIMEOUT, matrix.checkpoint_arrivals.recv())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out waiting for original `{}` component gate",
                    checkpoint.name()
                )
            })?
            .ok_or_else(|| anyhow::anyhow!("crash checkpoint server stopped"))?;
    assert_eq!(original_checkpoint.name, checkpoint.name());

    if let Some(body) = original_body.as_mut() {
        within(
            SETTLE_TIMEOUT,
            "the tool to reach its pre-body crash gate",
            body.entered(),
        )
        .await?;
    }
    let original_start = if let Some((expected_admission, expected_lane)) =
        checkpoint.expected_operation()
    {
        let (start, admission, lane, attachment_count) =
            tokio::time::timeout(SETTLE_TIMEOUT, async {
                loop {
                    if let Some(active) = executor.active_entity_metadata(&worker_id).await
                        && let Some(operation) = active.tool_operations.operations.first()
                        && let Some(start) = operation.start_index
                        && operation.admission == expected_admission
                        && operation.lane == expected_lane
                        && operation.attachment_count == 2
                        && checkpoint.attachment_progress_ready(operation)
                        && (expected_admission != ToolBodyAdmissionMetadata::Running
                            || active.slots.iter().any(|slot| {
                                slot.invocations.iter().any(|invocation| {
                                    invocation.invocation_id.start_index() == start
                                        && invocation.store_attached
                                })
                            }))
                    {
                        break (
                            start,
                            operation.admission,
                            operation.lane,
                            operation.attachment_count,
                        );
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out waiting for original `{}` crash checkpoint",
                    checkpoint.name()
                )
            })?;
        assert_eq!(
            admission,
            expected_admission,
            "unexpected admission at `{}`",
            checkpoint.name()
        );
        assert_eq!(
            lane,
            expected_lane,
            "unexpected lane state at `{}`",
            checkpoint.name()
        );
        assert_eq!(
            attachment_count,
            2,
            "both fresh attachments must remain active at `{}`",
            checkpoint.name()
        );
        start
    } else {
        let terminal_checkpoint = tokio::time::timeout(SETTLE_TIMEOUT, async {
            loop {
                if let Some(active) = executor.active_entity_metadata(&worker_id).await
                    && active.tool_operations.operations.is_empty()
                    && active.slots.iter().all(|slot| slot.invocations.is_empty())
                {
                    let oplog = executor
                        .get_oplog(&worker_id, OplogIndex::INITIAL)
                        .await
                        .expect("read owner oplog at crash checkpoint");
                    let entity_starts = oplog
                        .iter()
                        .filter_map(|entry| match &entry.entry {
                            PublicOplogEntry::Start(params)
                                if params.function_name == ENTITY_INVOKE_FN =>
                            {
                                Some(entry.oplog_index)
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if entity_starts.len() == 1 {
                        break entity_starts[0];
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        match terminal_checkpoint {
            Ok(checkpoint) => checkpoint,
            Err(_) => {
                let active = executor.active_entity_metadata(&worker_id).await;
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                anyhow::bail!(
                    "timed out waiting for original `{}` crash checkpoint; active metadata: {active:#?}; oplog: {oplog:#?}",
                    checkpoint.name()
                );
            }
        }
    };
    let original_terminal = if checkpoint.expects_entity_terminal() {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let terminal = oplog
            .iter()
            .find(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == original_start
                )
            })
            .expect("post-terminal checkpoint must expose its structured entity terminal");
        Some(serde_json::to_value(&terminal.entry)?)
    } else {
        None
    };

    Ok(CheckpointRun {
        worker_id,
        original_body,
        original_checkpoint: Some(original_checkpoint),
        original_start,
        original_terminal,
    })
}

/// Crashes the agent at the checkpoint, releases the original gates, and waits until the replay
/// reaches the checkpoint again with the same tool operation. Returns the replayed gate.
async fn crash_and_replay(
    matrix: &mut MatrixFixture,
    checkpoint: Checkpoint,
    run: &mut CheckpointRun,
) -> anyhow::Result<CrashCheckpoint> {
    let executor = &matrix.fixture.executor;
    executor.simulated_crash(&run.worker_id).await?;
    drop(run.original_body.take());
    drop(run.original_checkpoint.take());

    let replayed_checkpoint =
        tokio::time::timeout(SETTLE_TIMEOUT, matrix.checkpoint_arrivals.recv()).await;
    let replayed_checkpoint = match replayed_checkpoint {
        Ok(Some(checkpoint)) => checkpoint,
        Ok(None) => anyhow::bail!("crash checkpoint server stopped"),
        Err(_) => {
            let active = executor.active_entity_metadata(&run.worker_id).await;
            let oplog = executor
                .get_oplog(&run.worker_id, OplogIndex::INITIAL)
                .await?;
            anyhow::bail!(
                "timed out waiting for replayed `{}` component gate; active metadata: {active:#?}; oplog: {oplog:#?}",
                checkpoint.name()
            );
        }
    };
    assert_eq!(replayed_checkpoint.name, checkpoint.name());

    let replay_ready = tokio::time::timeout(SETTLE_TIMEOUT, async {
        loop {
            let checkpoint_ready = executor
                .active_entity_metadata(&run.worker_id)
                .await
                .is_some_and(|active| match checkpoint.expected_operation() {
                    Some((admission, lane)) => active
                        .tool_operations
                        .operations
                        .first()
                        .is_some_and(|operation| {
                            operation.start_index == Some(run.original_start)
                                && operation.admission == admission
                                && operation.lane == lane
                                && operation.attachment_count == 2
                                && checkpoint.attachment_progress_ready(operation)
                                && (admission != ToolBodyAdmissionMetadata::Running
                                    || active.slots.iter().any(|slot| {
                                        slot.invocations.iter().any(|invocation| {
                                            invocation.invocation_id.start_index()
                                                == run.original_start
                                                && invocation.store_attached
                                        })
                                    }))
                        }),
                    None => active.tool_operations.operations.is_empty(),
                });
            if checkpoint_ready {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if replay_ready.is_err() {
        let active = executor.active_entity_metadata(&run.worker_id).await;
        anyhow::bail!(
            "timed out waiting for replayed `{}` crash checkpoint; active metadata: {active:#?}",
            checkpoint.name()
        );
    }

    Ok(replayed_checkpoint)
}

/// Checks the replayed history: the one durable entity Start, its terminal kept exactly, no
/// owner Error and no transient stream identity.
async fn assert_checkpoint_history(
    matrix: &MatrixFixture,
    checkpoint: Checkpoint,
    run: &CheckpointRun,
) -> anyhow::Result<()> {
    let executor = &matrix.fixture.executor;
    let oplog = executor
        .get_oplog(&run.worker_id, OplogIndex::INITIAL)
        .await?;
    let entity_starts = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == ENTITY_INVOKE_FN => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entity_starts,
        vec![run.original_start],
        "replay must reuse the durable entity Start at `{}`",
        checkpoint.name()
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == run.original_start
                )
            })
            .count(),
        usize::from(checkpoint.expects_entity_terminal()),
        "replay must not duplicate the entity terminal at `{}`",
        checkpoint.name()
    );
    if let Some(original_terminal) = &run.original_terminal {
        let replayed_terminal = oplog
            .iter()
            .find(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == run.original_start
                )
            })
            .expect("replay must retain the structured entity terminal");
        assert_eq!(
            serde_json::to_value(&replayed_terminal.entry)?,
            *original_terminal,
            "replay must preserve the exact structured entity terminal"
        );
    }
    assert!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
        "lifecycle replay must not write an owner Error at `{}`",
        checkpoint.name()
    );
    assert_no_transient_stream_identity(&oplog, checkpoint.name())?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("10m")]
async fn dual_output_reconstruction_preserves_independent_history_and_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut checkpoints = CrashCheckpointServer::start().await?;
    let (effect_port, mut effects, effect_server) =
        middleware_acceptance::start_probe_effect_server().await;

    let cases = [
        (
            "before-either-output",
            b"stdout-last".as_slice(),
            b"stderr-last".as_slice(),
        ),
        (
            "after-stdout-only",
            b"stdout-firststdout-last".as_slice(),
            b"stderr-last".as_slice(),
        ),
        (
            "after-stderr-only",
            b"stdout-last".as_slice(),
            b"stderr-firststderr-last".as_slice(),
        ),
        (
            "after-both-partial",
            b"stdout-firststdout-last".as_slice(),
            b"stderr-firststderr-last".as_slice(),
        ),
        (
            "after-stdout-terminal",
            b"stdout-first".as_slice(),
            b"stderr-last".as_slice(),
        ),
    ];

    for (checkpoint, expected_stdout, expected_stderr) in cases {
        let agent_id = agent_key!(
            CALLER_AGENT_TYPE,
            format!("dual-output-reconstruction-{checkpoint}")
        );
        let worker_id = executor
            .start_agent_with(
                &fixture.caller.id,
                agent_id.clone(),
                checkpoints
                    .agent_env("")
                    .into_iter()
                    .chain([(
                        "MIDDLEWARE_PROBE_EFFECT_PORT".to_string(),
                        effect_port.to_string(),
                    )])
                    .collect::<HashMap<_, _>>(),
                Vec::new(),
            )
            .await?;
        let owned_agent_id = worker_id.clone();
        let invocation = executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "hold_dual_reconstruction",
            data_value!(checkpoint),
        );
        tokio::pin!(invocation);

        let effect = tokio::select! {
            effect = effects.recv() => effect.expect("dual-output effect server remains available"),
            result = invocation.as_mut() => panic!("dual-output call settled before checkpoint: {result:?}"),
        };
        assert_eq!(effect, format!("dual-reconstruct-{checkpoint}"));
        let original_checkpoint = tokio::select! {
            checkpoint = checkpoints.reach(checkpoint) => checkpoint?,
            result = invocation.as_mut() => panic!("dual-output call settled before checkpoint: {result:?}"),
        };
        let what = format!("the dual-output operation metadata at {checkpoint}");
        let (start, original_stdout, original_stderr) = within(
            SETTLE_TIMEOUT,
            &what,
            spin_until(SETTLE_TIMEOUT, &what, || async {
                if let Some(active) = executor.active_entity_metadata(&owned_agent_id).await
                    && let Some(operation) = active.tool_operations.operations.first()
                    && let Some(start) = operation.start_index
                    && operation.attachment_count == 2
                    && let (Some(stdout), Some(stderr)) = (&operation.stdout, &operation.stderr)
                {
                    return Ok(Ok((start, stdout.clone(), stderr.clone())));
                }
                Ok(Err("no started operation with both outputs".to_string()))
            }),
        )
        .await??;

        executor.simulated_crash(&worker_id).await?;
        drop(original_checkpoint);
        let replayed_checkpoint = tokio::select! {
            checkpoint = checkpoints.reach(checkpoint) => checkpoint?,
            result = invocation.as_mut() => panic!("dual-output replay settled before checkpoint: {result:?}"),
        };
        let mut last_replayed_operation = None;
        tokio::time::timeout(SETTLE_TIMEOUT, async {
            loop {
                last_replayed_operation = executor
                    .active_entity_metadata(&owned_agent_id)
                    .await
                    .and_then(|active| active.tool_operations.operations.first().cloned());
                if last_replayed_operation
                    .as_ref()
                    .is_some_and(|operation| {
                        operation.start_index == Some(start)
                            && operation.attachment_count == 2
                            && operation.stdout.as_ref() == Some(&original_stdout)
                            && operation.stderr.as_ref() == Some(&original_stderr)
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("dual-output replay metadata timed out at {checkpoint}: original stdout={original_stdout:?}, stderr={original_stderr:?}; replay={last_replayed_operation:?}"))?;
        assert_pending_for(
            &mut Box::pin(effects.recv()),
            NO_CHECKPOINT_WINDOW,
            format!("replay repeated the external effect at {checkpoint}"),
        )
        .await;
        replayed_checkpoint
            .release()
            .map_err(|_| anyhow::anyhow!("dual-output replay gate dropped at {checkpoint}"))?;
        let outputs: Vec<Vec<u8>> = invocation.await?.into_typed()?;
        assert_eq!(outputs, [expected_stdout, expected_stderr]);
        executor.delete_worker(&worker_id).await?;
    }

    drop(checkpoints);
    effect_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn capable_terminal_lane_return_and_delayed_publication_survive_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "capable-terminal-crash");
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();
    let input = b"terminal-before-publication".to_vec();
    let output_path = "/capable-terminal-crash.bin";
    let mut child_completion_gate =
        executor.gate_next_live_entity_body_completion(&worker_id.agent_id, "streaming");

    let call = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "hold_capable_terminal_checkpoint",
        data_value!(output_path, input.clone()),
    );
    let crash_and_replay = async {
        let original_child_gate = checkpoints.reach("capable-terminal-retained-child").await?;
        original_child_gate
            .release()
            .map_err(|_| anyhow::anyhow!("original retained child gate dropped before release"))?;
        within(
            SETTLE_TIMEOUT,
            "original retained child completion gate timed out",
            child_completion_gate.entered(),
        )
        .await?;
        let mut replayed_child_completion =
            executor.gate_next_incomplete_entity_reconstruction(&worker_id.agent_id, "streaming");

        let terminal_boundary = tokio::time::timeout(SETTLE_TIMEOUT, async {
            loop {
                if let Some(active) = executor.active_entity_metadata(&owned_agent_id).await
                    && let Some(outer) =
                        active.tool_operations.operations.iter().find(|operation| {
                            operation.winner == ToolOperationWinnerMetadata::Ordinary
                        })
                    && let Some(outer_start) = outer.start_index
                    && outer.admission == ToolBodyAdmissionMetadata::Running
                    && outer.lane == ToolOperationLaneMetadata::None
                    && outer.attachment_count == 2
                    && let Some(stdout) = &outer.stdout
                    && stdout.mode == ToolAttachmentModeMetadata::CompletionStaged
                    && stdout.accepted_bytes == input.len() as u64
                    && stdout.delivered_bytes == 0
                    && stdout.buffered_bytes == input.len()
                    && stdout.terminal_selected
                    && matches!(active.lane.holder, Some(OwnerInvocationId::Agent(_)))
                {
                    let oplog = executor
                        .get_oplog(&worker_id, OplogIndex::INITIAL)
                        .await
                        .expect("read oplog at capable terminal boundary");
                    let entity_starts = oplog
                        .iter()
                        .filter_map(|entry| match &entry.entry {
                            PublicOplogEntry::Start(params)
                                if params.function_name == ENTITY_INVOKE_FN =>
                            {
                                Some((entry.oplog_index, params.parent_start_index))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    let Some(child_start) = entity_starts.iter().find_map(|(start, parent)| {
                        (*parent == Some(outer_start)).then_some(*start)
                    }) else {
                        tokio::task::yield_now().await;
                        continue;
                    };
                    if entity_starts.len() != 2 {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    let Some(terminal) = oplog.iter().find(|entry| {
                        matches!(
                            &entry.entry,
                            PublicOplogEntry::End(params) if params.start_index == outer_start
                        )
                    }) else {
                        tokio::task::yield_now().await;
                        continue;
                    };
                    let durable_effects = oplog
                        .iter()
                        .filter(|entry| {
                            matches!(
                                &entry.entry,
                                PublicOplogEntry::Start(params)
                                    if params.function_name
                                        == IDEMPOTENCY_KEY_FN
                                        && params.parent_start_index == Some(child_start)
                            )
                        })
                        .count();
                    let child_has_terminal = oplog.iter().any(|entry| {
                        matches!(
                            &entry.entry,
                            PublicOplogEntry::End(params)
                                if params.start_index == child_start
                        ) || matches!(
                            &entry.entry,
                            PublicOplogEntry::Cancelled(params)
                                if params.start_index == child_start
                        )
                    });
                    if durable_effects == 1 && !child_has_terminal {
                        break (
                            outer_start,
                            child_start,
                            serde_json::to_value(&terminal.entry)
                                .expect("serialize original capable entity terminal"),
                        );
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let (outer_start, child_start, original_terminal) = match terminal_boundary {
            Ok(boundary) => boundary,
            Err(_) => {
                let active = executor.active_entity_metadata(&owned_agent_id).await;
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                anyhow::bail!(
                    "capable terminal/lane-return/completion-staged boundary timed out; active metadata: {active:#?}; oplog: {oplog:#?}"
                );
            }
        };

        fixture.undeploy();
        executor.simulated_crash(&worker_id).await?;
        drop(child_completion_gate);

        within(
            SETTLE_TIMEOUT,
            "replayed retained child completion timed out",
            replayed_child_completion.entered(),
        )
        .await?;

        let what = "the fresh capable replay attachments to be reconstructed";
        within(
            SETTLE_TIMEOUT,
            what,
            spin_until(SETTLE_TIMEOUT, what, || async {
                if let Some(active) = executor.active_entity_metadata(&owned_agent_id).await
                    && active.tool_operations.operations.iter().any(|operation| {
                        operation.start_index == Some(outer_start)
                            && operation.attachment_count == 2
                            && operation.stdout.as_ref().is_some_and(|stdout| {
                                stdout.mode == ToolAttachmentModeMetadata::CompletionStaged
                                    && stdout.accepted_bytes == input.len() as u64
                                    && stdout.delivered_bytes == 0
                                    && stdout.terminal_selected
                            })
                    })
                {
                    return Ok(Ok(()));
                }
                Ok(Err(
                    "the outer operation has no completion-staged stdout".to_string()
                ))
            }),
        )
        .await??;
        replayed_child_completion.release();

        let published_gate = checkpoints.reach("capable-terminal-published").await?;
        published_gate
            .release()
            .map_err(|_| anyhow::anyhow!("published caller gate dropped before release"))?;

        Ok::<_, anyhow::Error>((outer_start, child_start, original_terminal))
    };
    let (_, (outer_start, child_start, original_terminal)) =
        tokio::try_join!(call, crash_and_replay)?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let entity_starts = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == ENTITY_INVOKE_FN => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(entity_starts, vec![outer_start, child_start]);
    for start in [outer_start, child_start] {
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::End(params) if params.start_index == start
                    )
                })
                .count(),
            1,
            "each pinned entity Start must retain exactly one terminal"
        );
    }
    let replayed_outer_terminal = oplog
        .iter()
        .find(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::End(params) if params.start_index == outer_start
            )
        })
        .expect("outer capable terminal remains in the oplog");
    assert_eq!(
        serde_json::to_value(&replayed_outer_terminal.entry)?,
        original_terminal
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(params)
                        if params.function_name == IDEMPOTENCY_KEY_FN
                            && params.parent_start_index == Some(child_start)
                )
            })
            .count(),
        1,
        "recovery must consume the retained child's durable effect exactly once"
    );
    assert_no_transient_stream_identity(
        &oplog,
        "the owner oplog after the capable terminal recovery",
    )?;
    assert_eq!(
        executor.get_file_contents(&worker_id, output_path).await?,
        input
    );
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/capable-terminal-published.checkpoint")
            .await?,
        b"reached".as_slice()
    );
    assert_no_active_tool_work(executor, &owned_agent_id).await;

    executor.delete_worker(&worker_id).await?;
    drop(checkpoints);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn entity_generated_key_replay_reserves_position_for_incomplete_http_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_http_key_recovery(
        last_unique_id,
        deps,
        provider,
        caller,
        EntityHttpRecovery::Plain,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn entity_http_error_replay_preserves_later_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_http_key_recovery(
        last_unique_id,
        deps,
        provider,
        caller,
        EntityHttpRecovery::Before,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn entity_http_error_completion_does_not_reorder_an_incomplete_send_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    entity_http_key_recovery(
        last_unique_id,
        deps,
        provider,
        caller,
        EntityHttpRecovery::Overlap,
    )
    .await
}

/// The HTTP error the entity's nested child sends beside its held effect.
#[derive(Clone, Copy, Debug)]
enum EntityHttpRecovery {
    /// No HTTP error.
    Plain,
    /// An HTTP error before the held effect.
    Before,
    /// An HTTP error that overlaps the held effect.
    Overlap,
}

impl EntityHttpRecovery {
    /// The `HTTP_ERROR_MODE` of the caller agent.
    fn http_error_mode(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Before => Some("before"),
            Self::Overlap => Some("overlap"),
        }
    }
}

async fn entity_http_key_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    recovery: EntityHttpRecovery,
) -> anyhow::Result<()> {
    let http_error_mode = recovery.http_error_mode();
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let IdempotencyEffectServer {
        port: effect_port,
        task: effect_server,
        mut attempts,
        keys: attempt_keys,
        effects,
    } = IdempotencyEffectServer::start().await;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "entity-idempotency-recovery");
    let env = std::iter::once((
        "IDEMPOTENCY_EFFECT_PORT".to_string(),
        effect_port.to_string(),
    ))
    .chain(http_error_mode.map(|mode| ("HTTP_ERROR_MODE".to_string(), mode.to_string())))
    .collect();
    let worker_id = executor
        .start_agent_with(&fixture.caller.id, agent_id.clone(), env, Vec::new())
        .await?;
    let input = b"entity-idempotency";
    let invocation_key = IdempotencyKey::fresh();
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &invocation_key, "collect_capable")
        .await?;
    let call = executor.invoke_and_await_agent_with_key(
        &fixture.caller,
        &agent_id,
        &invocation_key,
        "collect_capable",
        data_value!("atomic-idempotency-parent", input.to_vec()),
    );
    let recover = async {
        let first_key = within(
            SETTLE_TIMEOUT,
            "initial idempotent HTTP effect timed out",
            attempts.recv(),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("idempotency effect server stopped"))?
        .into_boxed_str();
        assert!(!first_key.is_empty());

        let oplog = if http_error_mode.is_some() {
            executor
                .wait_for_committed_oplog(
                    &worker_id,
                    CALL_TIMEOUT,
                    "the entity's recorded HTTP error beside its incomplete effect",
                    |oplog| {
                        let sends = oplog
                            .iter()
                            .filter_map(|entry| match &entry.entry {
                                PublicOplogEntry::Start(params)
                                    if params.function_name == "http::client::send" =>
                                {
                                    Some(entry.oplog_index)
                                }
                                _ => None,
                            })
                            .collect::<Box<[_]>>();
                        sends.len() == 2 && oplog.iter().filter(|entry| matches!(
                        &entry.entry,
                        PublicOplogEntry::End(params) if sends.contains(&params.start_index)
                    )).count() == 1
                    },
                )
                .await?
        } else {
            executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?
        };
        let entity_starts = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params) if params.function_name == ENTITY_INVOKE_FN => {
                    Some((entry.oplog_index, params.parent_start_index))
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        let [
            (parent_start, Some(invocation_start)),
            (child_start, Some(child_parent)),
        ] = entity_starts.as_ref()
        else {
            panic!("expected the parent entity and its nested child before the HTTP effect")
        };
        assert_eq!(child_parent, parent_start);
        assert!(oplog.iter().any(|entry| {
            entry.oplog_index == *invocation_start
                && matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(started)
                        if matches!(&started.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.invocation_id == invocation_id
                        )
                )
        }));
        let (parent_start, child_start) = (*parent_start, *child_start);
        let sends = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params) if params.function_name == "http::client::send" => {
                    assert_eq!(params.parent_start_index, Some(child_start));
                    let is_error_request = params.span_started.as_ref().is_some_and(|span| {
                        span.attributes.iter().any(|attribute| {
                            let PublicAttributeValue::String(value) = &attribute.value;
                            attribute.key == "request.uri"
                                && value.value
                                    == format!("https://127.0.0.1:{effect_port}/unsupported")
                        })
                    });
                    Some((entry.oplog_index, is_error_request))
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        assert_eq!(sends.len(), 1 + usize::from(http_error_mode.is_some()));
        assert_eq!(
            sends.iter().filter(|(_, is_error)| !is_error).count(),
            1,
            "the held effect must have its own HTTP Start"
        );
        assert!(
            sends
                .iter()
                .filter(|(_, is_error)| !is_error)
                .all(|(start, _)| {
                    !oplog.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) => end.start_index == *start,
                        PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == *start,
                        _ => false,
                    })
                }),
            "the held response must keep the effect's HTTP Start incomplete at the crash"
        );
        if http_error_mode.is_some() {
            let (error_start, _) = sends
                .iter()
                .find(|(_, is_error)| *is_error)
                .expect("the TLS error request must have its own Start");
            assert!(
                oplog.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::End(params) if params.start_index == *error_start
                )),
                "the send error must be recorded before the crash"
            );
        }

        executor.simulated_crash(&worker_id).await?;
        let retry_key = within(
            SETTLE_TIMEOUT,
            "reconstructed HTTP retry timed out",
            attempts.recv(),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("idempotency effect server stopped before retry"))?;
        assert_eq!(
            retry_key,
            first_key.as_ref(),
            "incomplete HTTP retry changed key"
        );
        Ok::<_, anyhow::Error>((parent_start, child_start, sends, first_key))
    };
    let (result, (parent_start, child_start, sends, first_key)) = tokio::try_join!(call, recover)?;
    let result: StreamEvidence = result.into_typed()?;
    assert_evidence(&result, input, 1, input.len() as u64);
    let oplog = executor
        .wait_for_committed_oplog(
            &worker_id,
            CALL_TIMEOUT,
            "the repaired entity invocation's settlement",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry,
                        PublicOplogEntry::AgentInvocationSettled(settled)
                            if settled.invocation_id == invocation_id
                    )
                })
            },
        )
        .await?;
    let assert_repaired_history = |oplog: &[PublicOplogEntryWithIndex]| {
        let started = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(&started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.invocation_id == invocation_id
                                && method.method_name.replace('-', "_") == "collect_capable"
                    ) =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        assert_eq!(
            started.len(),
            1,
            "repair must retain the original keyed invocation"
        );
        let finished = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.invocation_id == invocation_id =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        let settled = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationSettled(settled)
                    if settled.invocation_id == invocation_id =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        assert_eq!(
            finished.len(),
            1,
            "the original invocation must finish once"
        );
        assert_eq!(settled.len(), 1, "the original invocation must settle once");
        assert!(started[0] < finished[0] && finished[0] < settled[0]);

        let entity_starts = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if started[0] < entry.oplog_index
                        && entry.oplog_index < settled[0]
                        && start.function_name == ENTITY_INVOKE_FN =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        assert_eq!(entity_starts.as_ref(), &[parent_start, child_start]);
        let http_starts = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "http::client::send"
                        && start.parent_start_index == Some(child_start) =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Box<[_]>>();
        assert!(
            http_starts
                .iter()
                .copied()
                .eq(sends.iter().map(|(start, _)| *start)),
            "repair must end the original HTTP Starts instead of appending replacements"
        );

        [parent_start, child_start]
            .into_iter()
            .chain(sends.iter().map(|(start, _)| *start))
            .for_each(|start| {
                let terminals = oplog
                    .iter()
                    .filter(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) => end.start_index == start,
                        PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == start,
                        _ => false,
                    })
                    .collect::<Box<[_]>>();
                assert_eq!(
                    terminals.len(),
                    1,
                    "the original Start {start} must end once"
                );
                assert!(
                    matches!(terminals[0].entry, PublicOplogEntry::End(_)),
                    "the completed entity or HTTP call {start} must not be cancelled"
                );
                assert!(
                    started[0] < start
                        && start < terminals[0].oplog_index
                        && terminals[0].oplog_index < settled[0],
                    "the completed call {start} must end before invocation settlement"
                );
                if start == parent_start {
                    assert!(
                        terminals[0].oplog_index < finished[0],
                        "the collected parent must end before the invocation returns"
                    );
                }
            });
        assert!(
            oplog.iter().all(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.invocation_id.is_some_and(|id| [
                        started[0],
                        parent_start,
                        child_start
                    ]
                    .contains(&id.anchor))
                        && start.driver.is_none_or(|driver| driver == started[0]) =>
                    entry.oplog_index < settled[0],
                _ => true,
            }),
            "positional work without a later driver must precede its invocation's settlement"
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::Start(start)
                        if start.function_name == IDEMPOTENCY_KEY_FN
                            && start.parent_start_index == Some(child_start)
                ))
                .count(),
            1,
            "completed generated-key call must replay instead of running live"
        );
    };
    assert_repaired_history(&oplog);
    assert_eq!(
        attempt_keys.lock().await.len(),
        2,
        "repair must make exactly two target attempts"
    );
    assert!(
        attempt_keys
            .lock()
            .await
            .iter()
            .all(|key| key == first_key.as_ref())
    );
    assert_eq!(
        effects.lock().await.len(),
        1,
        "upstream effect was repeated"
    );

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;
    let probe_key = IdempotencyKey::fresh();
    let probe_id = executor
        .external_invocation_key(&worker_id.agent_id, &probe_key, "replay_probe")
        .await?;
    let replayed: String = executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &agent_id,
            &probe_key,
            "replay_probe",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(replayed, "replayed");
    let oplog = executor
        .wait_for_committed_oplog(
            &worker_id,
            CALL_TIMEOUT,
            "the completed-history replay probe's settlement",
            |oplog| {
                oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationSettled(settled) if settled.invocation_id == probe_id
        ))
            },
        )
        .await?;
    assert_repaired_history(&oplog);
    assert_eq!(
        attempt_keys.lock().await.len(),
        2,
        "completed entity replay must not make another old target attempt"
    );
    assert_eq!(
        effects.lock().await.len(),
        1,
        "completed entity replay must not apply an effect"
    );
    assert!(attempts.try_recv().is_err());

    let fresh_key = IdempotencyKey::fresh();
    assert_ne!(fresh_key, invocation_key);
    let fresh_id = executor
        .external_invocation_key(&worker_id.agent_id, &fresh_key, "collect_capable")
        .await?;
    assert_ne!(fresh_id, invocation_id);
    let fresh_input = b"fresh-entity-idempotency";
    let fresh: StreamEvidence = executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &agent_id,
            &fresh_key,
            "collect_capable",
            data_value!("atomic-idempotency-parent", fresh_input.to_vec()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&fresh, fresh_input, 1, fresh_input.len() as u64);
    let oplog = executor
        .wait_for_committed_oplog(
            &worker_id,
            CALL_TIMEOUT,
            "the fresh entity invocation's settlement",
            |oplog| {
                oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationSettled(settled) if settled.invocation_id == fresh_id
        ))
            },
        )
        .await?;
    assert_repaired_history(&oplog);
    let fresh_effect_key = attempts.try_recv()?.into_boxed_str();
    assert!(!fresh_effect_key.is_empty());
    assert_ne!(
        fresh_effect_key, first_key,
        "fresh work needs a distinct effect identity"
    );
    assert!(attempts.try_recv().is_err());
    let recorded_attempts = attempt_keys.lock().await;
    assert_eq!(
        recorded_attempts.len(),
        3,
        "fresh work must add exactly one target attempt"
    );
    assert_eq!(
        recorded_attempts
            .iter()
            .filter(|key| key.as_str() == first_key.as_ref())
            .count(),
        2
    );
    assert_eq!(
        recorded_attempts
            .iter()
            .filter(|key| key.as_str() == fresh_effect_key.as_ref())
            .count(),
        1
    );
    drop(recorded_attempts);
    let recorded_effects = effects.lock().await;
    assert_eq!(
        recorded_effects.len(),
        2,
        "fresh work must advance the provider-side effect counter"
    );
    assert!(recorded_effects.contains(first_key.as_ref()));
    assert!(recorded_effects.contains(fresh_effect_key.as_ref()));
    drop(recorded_effects);
    assert_eq!(
        oplog.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == fresh_id
                )
        )).count(),
        1,
        "the fresh invocation must start once"
    );
    assert_eq!(
        oplog.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationFinished(finished) if finished.invocation_id == fresh_id
        )).count(),
        1,
        "the fresh invocation must finish once"
    );
    assert_eq!(
        oplog.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationSettled(settled) if settled.invocation_id == fresh_id
        )).count(),
        1,
        "the fresh invocation must settle once"
    );
    executor.delete_worker(&worker_id).await?;
    effect_server.abort();
    Ok(())
}
