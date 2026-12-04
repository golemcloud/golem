use super::support::{
    CALLER_AGENT_TYPE, DisposalScheduleComponentService, RustProviderFixture, component_wasm_bytes,
    extracted_metadata, replay_probe, rust_provider_deployment,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::attachment::{
    ByteStreamCloseCause, ByteStreamFailure, ToolAttachmentControl, ToolAttachmentId,
    ToolAttachmentSlot, ToolAttachmentTerminal,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_test_framework::dsl::{assert_pending_for, poll_until};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::{GolemConfig, SnapshotPolicy};
use golem_worker_executor_test_utils::{
    EntityReconstructionBodyGateHandle, IndexedExecutionGateHandle, Teardown,
    assert_snapshot_recovery_failed,
};
use test_r::test;

/// How long a test checks that a held disposal receipt keeps the invocation or its closed
/// notification pending.
const DISPOSAL_PENDING_WINDOW: Duration = Duration::from_millis(250);

/// How often the snapshot tests read the oplog while they wait for the first `Snapshot`.
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The result of `wait_retained_stdin_closed` after the writer abandoned the retained stdin.
const ABANDONED_CLOSE: &str = "ByteStreamCloseCause::Failed(ByteStreamFailure::Abandoned)";

fn no_retry_no_snapshots(config: &mut GolemConfig) {
    config.retry.max_attempts = 0;
    config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
}

/// The `ToolAttachmentControl` entries of `history`.
fn attachment_controls(history: &[OplogEntry]) -> Vec<OplogEntry> {
    history
        .iter()
        .filter(|entry| matches!(entry, OplogEntry::ToolAttachmentControl { .. }))
        .cloned()
        .collect()
}

/// The stdin attachments of `history` with a selected terminal, and those terminals.
fn stdin_terminal_selections(
    history: &[OplogEntry],
) -> Vec<(ToolAttachmentId, ToolAttachmentTerminal)> {
    history
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::ToolAttachmentControl {
                attachment,
                transition: ToolAttachmentControl::TerminalSelected(terminal),
                ..
            } if attachment.slot == ToolAttachmentSlot::Stdin => {
                Some((*attachment, terminal.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The `Start` entries of `history`.
fn stored_starts(history: &[OplogEntry]) -> Vec<OplogEntry> {
    history
        .iter()
        .filter(|entry| matches!(entry, OplogEntry::Start { .. }))
        .cloned()
        .collect()
}

#[test]
#[timeout("10m")]
async fn completed_entity_writer_disposal_replays_its_attachment_terminals_live0_replay1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    completed_entity_writer_disposal(last_unique_id, deps, provider, caller, 0, 1).await
}

#[test]
#[timeout("10m")]
async fn completed_entity_writer_disposal_replays_its_attachment_terminals_live1_replay0(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    completed_entity_writer_disposal(last_unique_id, deps, provider, caller, 1, 0).await
}

#[test]
#[timeout("10m")]
async fn completed_entity_writer_disposal_replays_its_attachment_terminals_live2_replay0(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    completed_entity_writer_disposal(last_unique_id, deps, provider, caller, 2, 0).await
}

#[test]
#[timeout("10m")]
async fn completed_entity_writer_disposal_replays_its_attachment_terminals_live0_replay2(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    completed_entity_writer_disposal(last_unique_id, deps, provider, caller, 0, 2).await
}

/// Runs the provider with the disposal schedule `live_schedule`, then replays it with
/// `replay_schedule`: the completed entity's abandoned output terminal and every attachment
/// control replay unchanged.
async fn completed_entity_writer_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    live_schedule: usize,
    replay_schedule: usize,
) -> anyhow::Result<()> {
    let bytes = component_wasm_bytes(deps, provider).await?;
    let schedule = Arc::new(AtomicUsize::new(live_schedule));
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        wrap_component_service: Some(DisposalScheduleComponentService::wrapper(
            bytes,
            schedule.clone(),
        )),
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .name("gc-disposal-provider")
        .store()
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .provider_name("golem-it:tool-streaming-rust-provider")
                .bound_to(CALLER_AGENT_TYPE)
                .build(),
        ),
    );
    let agent = agent_key!(CALLER_AGENT_TYPE, "completed-entity-writer-disposal");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "gol40_rust_sdk_terminal_observation",
            data_value!(),
        )
        .await?;
    let before = executor.stored_oplog(&worker.agent_id).await;
    let creations = before
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::GolemToolCreateOutput,
                    parent_start_index: Some(_),
                    ..
                }
            )
            .then_some(OplogIndex::from_u64(index as u64 + 1))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        creations.len(),
        1,
        "the provider creates one unreachable output"
    );
    let terminal = before.iter().find_map(|entry| match entry {
        OplogEntry::ToolAttachmentControl {
            attachment,
            transition: ToolAttachmentControl::TerminalSelected(terminal),
            ..
        } if attachment.creation_start == creations[0]
            && attachment.slot == ToolAttachmentSlot::Output =>
        {
            Some(terminal)
        }
        _ => None,
    });
    assert_eq!(
        terminal,
        Some(&ToolAttachmentTerminal::Application(
            ByteStreamCloseCause::Failed(ByteStreamFailure::Abandoned)
        )),
        "unreachable outputs are abandoned before successful Store teardown"
    );

    drop(executor);
    schedule.store(replay_schedule, Ordering::SeqCst);
    let executor = start_with_overrides(deps, &context, overrides).await?;

    assert_eq!(
        replay_probe(&executor, &component, &agent).await?,
        "replayed"
    );
    let after = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(&after[..before.len()], before.as_slice());
    assert_eq!(
        attachment_controls(&after),
        attachment_controls(&before),
        "completed entity disposal cannot replace or duplicate a terminal"
    );
    executor.delete_worker(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn cancelled_stdin_disposal_replay_consumes_historical_finish(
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
        TestExecutorOverrides::configured(no_retry_no_snapshots),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let component = fixture.caller.clone();
    let agent = agent_key!(CALLER_AGENT_TYPE, "cancelled-stdin-disposal-replay");
    let worker = fixture
        .executor
        .start_agent(&component.id, agent.clone())
        .await?;
    replay_probe(&fixture.executor, &component, &agent).await?;

    let mut live_body = fixture
        .executor
        .gate_next_live_entity_body_completion(&worker.agent_id, "streaming");
    drop_cancelled_stdin_with_held_body(
        &fixture.executor,
        &component,
        &worker,
        &agent,
        &mut live_body,
    )
    .await?;
    let original = fixture.executor.stored_oplog(&worker.agent_id).await;
    assert!(
        stdin_terminal_selections(&original).is_empty(),
        "the cancelled stdin selects no terminal live"
    );

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;

    let mut claim = executor.gate_next_entity_reconstruction_claim(&worker.agent_id);
    let mut replay_body = executor.gate_next_entity_body_start(&worker.agent_id);
    replay_with_held_body(
        executor,
        &component,
        &worker,
        &agent,
        &mut claim,
        &mut replay_body,
    )
    .await?;
    let replayed = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(
        attachment_controls(&replayed),
        attachment_controls(&original)
    );
    assert_eq!(
        stored_starts(&replayed[..original.len()]),
        stored_starts(&original)
    );
    assert!(stored_starts(&replayed[original.len()..]).is_empty());
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// `drop_cancelled_fire_and_forget_stdin` reaches primary guest settlement while `body`, the
/// live `streaming` entity body completion, is held, then finishes after its release.
async fn drop_cancelled_stdin_with_held_body(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker: &OwnedAgentId,
    agent: &ParsedAgentKey,
    body: &mut EntityReconstructionBodyGateHandle,
) -> anyhow::Result<()> {
    let settled = executor.probe_primary_settlement_access(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        component,
        agent,
        "drop_cancelled_fire_and_forget_stdin",
        data_value!(),
    );
    tokio::pin!(invocation);
    let observe = async {
        within(
            SETTLE_TIMEOUT,
            "the held entity body completion",
            body.entered(),
        )
        .await?;
        within(SETTLE_TIMEOUT, "primary guest settlement", settled).await??;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = &mut invocation => panic!("invocation escaped held entity completion: {result:?}"),
        result = observe => result?,
    }
    body.release();
    within(SETTLE_TIMEOUT, "the stdin drop invocation", invocation).await??;
    Ok(())
}

/// Replay passes `claim`, enters `body` and reaches primary guest settlement before the held
/// body runs; `replay_probe` finishes after its release.
async fn replay_with_held_body(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker: &OwnedAgentId,
    agent: &ParsedAgentKey,
    claim: &mut IndexedExecutionGateHandle,
    body: &mut EntityReconstructionBodyGateHandle,
) -> anyhow::Result<()> {
    let invocation =
        executor.invoke_and_await_agent(component, agent, "replay_probe", data_value!());
    tokio::pin!(invocation);
    let observe = async {
        within(
            SETTLE_TIMEOUT,
            "the entity reconstruction claim",
            claim.entered(),
        )
        .await?;
        let settled = executor.probe_primary_settlement_access(&worker.agent_id);
        claim.release();
        within(SETTLE_TIMEOUT, "the replayed entity body", body.entered()).await?;
        // The replayed closed.wait and writer drop precede primary guest settlement,
        // even though the local consumer has not run yet.
        within(SETTLE_TIMEOUT, "primary guest settlement", settled).await??;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = &mut invocation => panic!("replay escaped held entity body: {result:?}"),
        result = observe => result?,
    }
    body.release();
    assert_eq!(
        within(SETTLE_TIMEOUT, "the replay probe", invocation)
            .await??
            .into_typed::<String>()?,
        "replayed"
    );
    Ok(())
}

/// The number of tool `Start` entries of `entries`.
fn tool_starts(entries: &[PublicOplogEntryWithIndex]) -> usize {
    entries.count_of(|entry| {
        matches!(entry,
            PublicOplogEntry::Start(start) if start.function_name.starts_with("golem::tool::")
        )
    })
}

/// Snapshot after every invocation, and no retries.
fn no_retry_snapshot_every_invocation(config: &mut GolemConfig) {
    config.retry.max_attempts = 0;
    config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
}

/// The periodic save hook runs read-only, so each tool-attachment constructor in it is refused
/// before it creates anything, and the save writes no snapshot.
#[test]
#[timeout("2m")]
async fn snapshot_save_hook_refuses_attachment_constructors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (mode, host_function) in [
        ("stdin", "golem::tool::host::create-stdin"),
        ("output", "golem::tool::host::create-output"),
        ("stream", "golem::tool::host::create-stdin-from-stream"),
    ] {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides::configured(no_retry_snapshot_every_invocation),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, caller)
            .store()
            .await?;
        let agent = agent_key!(CALLER_AGENT_TYPE, format!("snapshot-save-{mode}"));
        let worker = executor
            .start_agent_with(
                &component.id,
                agent.clone(),
                HashMap::from([("SNAPSHOT_ATTACHMENTS".to_string(), mode.to_string())]),
                Vec::new(),
            )
            .await?;
        let mut events = executor.capture_output(&worker).await?;
        assert_eq!(
            replay_probe(&executor, &component, &agent).await?,
            "replayed",
            "{mode}: the invocation before the refused save succeeds"
        );
        let failure = crate::durability::periodic_snapshot_save_failure(&mut events).await;
        assert!(
            failure.contains(&format!(
                "Read-only agent method 'save-snapshot' attempted side effect via '{host_function}'"
            )),
            "{mode}: {failure}"
        );
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            entries.snapshot_indexes(),
            Vec::<OplogIndex>::new(),
            "{mode}: the refused save writes no snapshot"
        );
        assert_eq!(
            tool_starts(&entries),
            0,
            "{mode}: the refused constructor appends no Start record"
        );
        // The start loads the instance once; the restart after the refused save loads it again.
        poll_until(
            SETTLE_TIMEOUT,
            SNAPSHOT_POLL_INTERVAL,
            "the restart after the refused save",
            || async {
                let now = executor.instance_load_count(&worker.agent_id);
                Ok(if now >= 2 {
                    Ok(())
                } else {
                    Err(format!("{mode}: {now} instance loads"))
                })
            },
        )
        .await?;
        executor.delete_worker(&worker).await?;
    }
    Ok(())
}

/// The load hook runs read-only, so each tool-attachment constructor in it is refused before it
/// creates anything, and the recovery rejects the snapshot and replays the oplog.
#[test]
#[timeout("2m")]
async fn snapshot_load_hook_refuses_attachment_constructors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(no_retry_snapshot_every_invocation),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let mut agents = Vec::new();
    for (mode, host_function) in [
        ("load-stdin", "golem::tool::host::create-stdin"),
        ("load-output", "golem::tool::host::create-output"),
        ("load-stream", "golem::tool::host::create-stdin-from-stream"),
    ] {
        let agent = agent_key!(CALLER_AGENT_TYPE, format!("snapshot-{mode}"));
        let worker = executor
            .start_agent_with(
                &component.id,
                agent.clone(),
                HashMap::from([("SNAPSHOT_ATTACHMENTS".to_string(), mode.to_string())]),
                Vec::new(),
            )
            .await?;
        replay_probe(&executor, &component, &agent).await?;
        poll_until(
            SETTLE_TIMEOUT,
            SNAPSHOT_POLL_INTERVAL,
            "a Snapshot entry",
            || async {
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                Ok(if entries.snapshot_indexes().is_empty() {
                    Err(format!("{mode}: {} entries, no Snapshot", entries.len()))
                } else {
                    Ok(())
                })
            },
        )
        .await?;
        agents.push((mode, host_function, agent, worker));
    }

    let executor = executor
        .restart_with(
            Teardown::Drop,
            TestExecutorOverrides::configured(no_retry_no_snapshots),
        )
        .await?;
    for (mode, host_function, agent, worker) in agents {
        let mut events = executor.capture_output(&worker).await?;
        let result = replay_probe(&executor, &component, &agent).await?;
        assert_snapshot_recovery_failed(
            &mut events,
            &format!(
                "Read-only agent method 'load-snapshot' attempted side effect via '{host_function}'"
            ),
        )
        .await;
        assert_eq!(
            result, "replayed",
            "{mode}: the replay without the snapshot completes"
        );
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            tool_starts(&entries),
            0,
            "{mode}: the refused constructor appends no Start record"
        );
        executor.delete_worker(&worker).await?;
    }
    Ok(())
}

#[test]
#[timeout("2m")]
async fn producer_disposal_receipt_blocks_invocation_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(no_retry_no_snapshots),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "delayed-stdin-disposal-receipt");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    replay_probe(&executor, &component, &agent).await?;
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;

    let (entered, release) = executor.gate_next_stdin_terminal_receipt(&worker.agent_id);
    {
        let invocation = executor.invoke_and_await_agent(
            &component,
            &agent,
            "retain_stdin_closed",
            data_value!(),
        );
        tokio::pin!(invocation);
        tokio::select! {
            result = &mut invocation => panic!("invocation returned before its disposal receipt gate: {result:?}"),
            entered = within(SETTLE_TIMEOUT, "the stdin terminal receipt gate", entered) => { entered??; }
        }
        assert_pending_for(
            &mut invocation,
            DISPOSAL_PENDING_WINDOW,
            "invocation success must wait for the disposal receipt",
        )
        .await;
        let held = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            finished_count(&held),
            finished_count(&before),
            "Finished must not precede disposal publication"
        );
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("disposal receipt waiter disappeared"))?;
        invocation.await?;
    }

    let closed: String = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "wait_retained_stdin_closed",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(closed, ABANDONED_CLOSE);
    let original = executor.stored_oplog(&worker.agent_id).await;
    let terminals = stdin_terminal_selections(&original);
    assert_eq!(
        terminals.len(),
        1,
        "writer abandonment selects exactly one terminal"
    );

    executor = executor.restart(Teardown::Drop).await?;

    let closed: String = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "wait_retained_stdin_closed",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(closed, ABANDONED_CLOSE);
    assert_eq!(
        replay_probe(&executor, &component, &agent).await?,
        "replayed"
    );
    assert_eq!(
        stdin_terminal_selections(&executor.stored_oplog(&worker.agent_id).await),
        terminals,
        "completed replay must preserve the single disposal terminal"
    );
    executor.delete_worker(&worker).await?;
    Ok(())
}

fn finished_count(entries: &[PublicOplogEntryWithIndex]) -> usize {
    entries.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
}

#[test]
#[timeout("2m")]
async fn producer_disposal_receipt_blocks_closed_notification(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(no_retry_no_snapshots),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "delayed-stdin-closed-notification");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    replay_probe(&executor, &component, &agent).await?;

    let method = "abandon_stdin_and_wait_closed";
    let (entered, release) = executor.gate_next_stdin_terminal_receipt(&worker.agent_id);
    let mut success = executor.gate_next_agent_function_success(&worker.agent_id, method);
    {
        let invocation = executor.invoke_and_await_agent(&component, &agent, method, data_value!());
        tokio::pin!(invocation);
        tokio::select! {
            result = &mut invocation => panic!("closed wait returned before its disposal receipt gate: {result:?}"),
            entered = within(SETTLE_TIMEOUT, "the stdin terminal receipt gate", entered) => { entered??; }
        }
        // This gate precedes the production success drain. Reaching it would mean that the
        // guest observed closure even though the disposal receipt is still held.
        assert_pending_for(
            &mut Box::pin(success.entered()),
            DISPOSAL_PENDING_WINDOW,
            "closed notification must wait for disposal publication",
        )
        .await;
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("disposal receipt waiter disappeared"))?;
        within(SETTLE_TIMEOUT, "the success gate", success.entered()).await?;
        success.release();
        assert_eq!(invocation.await?.into_typed::<String>()?, ABANDONED_CLOSE);
    }
    assert_eq!(
        terminal_selection_count(&executor.stored_oplog(&worker.agent_id).await),
        1
    );

    executor = executor.restart(Teardown::Drop).await?;

    assert_eq!(
        replay_probe(&executor, &component, &agent).await?,
        "replayed"
    );
    assert_eq!(
        terminal_selection_count(&executor.stored_oplog(&worker.agent_id).await),
        1
    );
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// The number of attachment terminal selections of `history`.
fn terminal_selection_count(history: &[OplogEntry]) -> usize {
    history
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                OplogEntry::ToolAttachmentControl {
                    transition: ToolAttachmentControl::TerminalSelected(_),
                    ..
                }
            )
        })
        .count()
}
