// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, PROBE_TOOL, ProbeChain, ProbeEffectServer,
    RustProviderFixture, agent_type_owner, assert_no_active_tool_work,
    assert_one_terminal_before_finished, chain_occurrences_mut, fast_retry, replay_probe,
};
use super::*;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, poll_until};
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::active_agents::{ActiveAgent, ActiveAgentEntityMetadata};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::worker::{EvictionClass, Worker};
use golem_worker_executor_test_utils::{
    CrashCheckpoint, Teardown, TestWorkerCtx, assert_worker_error,
};
use std::fmt::Debug;
use std::pin::Pin;
use test_r::test;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::error::TryRecvError;

/// How long a guest tail may run after its call returned, in the cutoff test.
const TAIL_WORK_SETTLE_TIMEOUT: Duration = Duration::from_millis(500);

/// How often the eviction test reads the owner's eviction class again.
const EVICTION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How often the cascade test reads the oplog again while the trapping leaf settles.
const TRAP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The universal pass-through middleware of the Rust middleware fixture.
const UNIVERSAL_MIDDLEWARE: &str = "streaming-universal-pass-through";

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn middleware_return_stops_guest_tail_and_reconstructs_incomplete_timer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let chain = ProbeChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.limits.tail_work_settle_timeout = TAIL_WORK_SETTLE_TIMEOUT;
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        }),
        &["streaming-return-cutoff"],
    )
    .await?;
    chain.fixture.deploy(chain.deployment);
    let RustProviderFixture {
        environment_state,
        executor,
        caller: caller_component,
        ..
    } = chain.fixture;

    let agent = agent_key!(CALLER_AGENT_TYPE, "middleware-return-cutoff");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let result: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "middleware_probe_once",
            data_value!("cutoff"),
        )
        .await?
        .into_typed()?;
    assert_eq!(result, "leaf(cutoff)");

    // The middleware returned after its clock read; the guest tail's timer never completed.
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let timers: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name.ends_with("monotonic-clock::wait-for") =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(timers.len(), 1);
    let timer = timers[0];
    let reads: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.parent_start_index == Some(timer)
                    && start.function_name.ends_with("monotonic-clock::now") =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        reads.len(),
        1,
        "middleware cutoff must follow its internal clock read"
    );
    assert!(!entries.call(reads[0]).ends.is_empty());
    assert_eq!(
        entries.call(timer).terminal_count(),
        0,
        "the cut-off timer has no terminal"
    );

    // Reconstruction without the tail settle timeout replays the incomplete timer.
    let executor = executor
        .restart_with(
            Teardown::Drop,
            TestExecutorOverrides::configured(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
            })
            .with_environment_state(&environment_state),
        )
        .await?;
    let result = replay_probe(&executor, &caller_component, &agent).await?;
    assert_eq!(result, "replayed");
    for entry in executor.get_oplog(&worker, OplogIndex::INITIAL).await? {
        match &entry.entry {
            PublicOplogEntry::End(end) => assert_ne!(end.start_index, timer),
            PublicOplogEntry::Cancelled(cancelled) => assert_ne!(cancelled.start_index, timer),
            PublicOplogEntry::Error(error) => panic!("reconstruction failed: {error:?}"),
            _ => {}
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn mixed_chain_owner_eviction_reconstructs_durable_state_with_fresh_sidecars(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ProbeChain {
        fixture,
        mut deployment,
        ..
    } = ProbeChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
        &[UNIVERSAL_MIDDLEWARE, "streaming-lifecycle"],
    )
    .await?;
    chain_occurrences_mut(
        &mut deployment,
        &agent_type_owner(CALLER_AGENT_TYPE),
        PROBE_TOOL,
    )[1]
    .filesystem_access = ToolFilesystemAccess::Allowed;
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;
    let mut probe = ProbeEffectServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-owner-eviction");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            probe.env(),
            Vec::new(),
        )
        .await?;
    let owner = worker_id.clone();
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);

    for (input, expected_loads) in [("evict(first)", 1), ("evict(second)", 2)] {
        let result: String = executor
            .invoke_and_await_agent(
                caller_component,
                &agent_id,
                "middleware_probe_once",
                data_value!(input),
            )
            .await?
            .into_typed()?;
        assert_eq!(result, format!("leaf(lifecycle-effect({input}))"));
        let expected_effect = format!("lifecycle-effect({input})");
        assert_eq!(
            probe.effects.recv().await.as_deref(),
            Some(expected_effect.as_str())
        );
        for _ in 0..3 {
            within(SETTLE_TIMEOUT, "an entity Store disposal", disposals.recv())
                .await?
                .expect("universal, monomorphic, and leaf Stores are physically disposed");
        }
        assert_eq!(
            executor.instance_load_count(&worker_id.agent_id),
            expected_loads
        );

        if input == "evict(first)" {
            executor
                .wait_for_status(&worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
                .await?;
            let what = "the owner to become loaded-idle after settlement";
            within(
                SETTLE_TIMEOUT,
                what,
                poll_until(SETTLE_TIMEOUT, EVICTION_POLL_INTERVAL, what, || async {
                    let class = executor.worker_eviction_class(&owner).await;
                    if class == Some(EvictionClass::LoadedIdle) {
                        Ok(Ok(()))
                    } else {
                        Ok(Err(format!("eviction class {class:?}")))
                    }
                }),
            )
            .await??;
            assert!(executor.stop_worker_if_idle(&owner).await?);
            assert!(!executor.worker_is_loaded(&owner).await);
            executor.retire_unloaded_worker(&owner).await?;
            assert!(!executor.worker_is_cached(&owner).await);
        }
    }

    // Owner-backed state survives the eviction; each sidecar Store is fresh.
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        fingerprint
    );
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/middleware-lifecycle.log")
            .await?,
        b"PP".as_slice(),
        "owner-backed state survives eviction while each sidecar Store is disposable"
    );
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "reconstruction must not use stale sidecar resources"
    );
    let entity_starts = oplog.starts_of(ENTITY_INVOKE_FN);
    assert_eq!(
        entity_starts.len(),
        6,
        "three fresh sidecars per invocation"
    );
    let finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap();
    for start in entity_starts {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    drop(probe);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn mixed_chain_suspends_before_leaf_and_after_effect_without_repeating_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ProbeChain {
        fixture,
        middleware,
        deployment,
    } = ProbeChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
        &[UNIVERSAL_MIDDLEWARE, "streaming-lifecycle"],
    )
    .await?;
    let original_deployment = deployment.clone();
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;
    let mut probe = ProbeEffectServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-mixed-suspension");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            promises
                .agent_env("MIDDLEWARE")
                .into_iter()
                .chain(probe.env())
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("suspend(asymmetric-61)"),
    );
    tokio::pin!(invocation);

    // The chain suspends before its leaf is dispatched.
    let before_leaf = tokio::select! {
        result = invocation.as_mut() => panic!("mixed chain settled before leaf dispatch: {result:?}"),
        checkpoint = promises.reach("lifecycle-before-leaf") => checkpoint?,
    };
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let before_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        before_oplog
            .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
            .is_empty()
    );
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));

    // Switch the chain to short-circuit, crash, and resume: the pinned plan dispatches the leaf
    // once, and the chain suspends again after the effect.
    let mut changed = original_deployment;
    middleware.install(&mut changed, PROBE_TOOL, &["streaming-short-circuit"]);
    fixture.deploy(changed);
    executor.simulated_crash(&worker_id).await?;
    executor
        .complete_promise_at(&worker_id, before_leaf.oplog_index)
        .await?;
    assert_eq!(
        probe.effects.recv().await.as_deref(),
        Some("lifecycle-effect(suspend(asymmetric-61))")
    );
    let after_leaf = promises.reach("lifecycle-after-leaf").await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let after_effect_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_starts = after_effect_oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL);
    assert_eq!(leaf_starts.len(), 1);
    assert!(
        !after_effect_oplog
            .call(leaf_starts[0].oplog_index)
            .ends
            .is_empty()
    );

    // A crash after the effect does not repeat it; a fresh call uses the changed chain.
    executor.simulated_crash(&worker_id).await?;
    executor
        .complete_promise_at(&worker_id, after_leaf.oplog_index)
        .await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(
        result, "lifecycle(leaf(lifecycle-effect(suspend(asymmetric-61))))",
        "both reconstruction windows retain the pinned U/P/leaf plan"
    );
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));
    let fresh: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("fresh"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "short(fresh)");
    drop(probe);
    drop(promises);
    Ok(())
}

/// The caller agent of the owner restart test.
struct OwnerProbe<'a> {
    executor: &'a TestWorkerExecutor,
    worker_id: &'a OwnedAgentId,
    caller: &'a ComponentDto,
    agent_id: &'a ParsedAgentKey,
}

/// Waits for the next two entity Store disposals, and returns their `Start`s in order. The
/// probe reports the Start of every entity Store that is destroyed, for any reason.
async fn next_store_disposals(
    disposals: &mut UnboundedReceiver<OplogIndex>,
) -> anyhow::Result<Vec<OplogIndex>> {
    let mut starts = Vec::new();
    for _ in 0..2 {
        starts.push(
            within(GATE_TIMEOUT, "an entity Store disposal", disposals.recv())
                .await?
                .expect("the disposal probe stays registered"),
        );
    }
    starts.sort();
    Ok(starts)
}

/// The `Start`s of the entity invocations admitted in the slots of `metadata`, in order.
fn admitted_starts(metadata: ActiveAgentEntityMetadata) -> Vec<OplogIndex> {
    let mut starts = metadata
        .slots
        .iter()
        .flat_map(|slot| {
            slot.invocations
                .iter()
                .map(|invocation| invocation.invocation_id.start_index())
        })
        .collect::<Vec<_>>();
    starts.sort();
    starts
}

/// The middleware and leaf `Start`s of the `index`th probe call in `oplog`.
fn probe_call_starts(oplog: &[PublicOplogEntryWithIndex], index: usize) -> Vec<OplogIndex> {
    vec![
        oplog.entity_starts(PublicAgentEntityKind::ToolMiddleware, UNIVERSAL_MIDDLEWARE)[index]
            .oplog_index,
        oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)[index].oplog_index,
    ]
}

/// Restarts the owner in place while the call's leaf is held: admission is fenced, both Stores
/// are disposed, and the reconstructed owner reopens admission for the recorded `Start`s and
/// completes the call.
async fn restart_in_place_reopens_admission<F: Future<Output = anyhow::Result<AgentResult>>>(
    owner: &OwnerProbe<'_>,
    checkpoints: &mut CrashCheckpointServer,
    disposals: &mut UnboundedReceiver<OplogIndex>,
    active: &Arc<ActiveAgent<TestWorkerCtx>>,
    first_starts: &[OplogIndex],
    mut invocation: Pin<&mut F>,
) -> anyhow::Result<()> {
    let executor = owner.executor;
    let crash = executor
        .signal_simulated_crash(&owner.worker_id.agent_id)
        .await?;
    let what = "the owner restart to fence entity admission";
    within(
        GATE_TIMEOUT,
        what,
        spin_until(GATE_TIMEOUT, what, || async {
            if active.entity_metadata().accepting_entities {
                Ok(Err("the owner still accepts entities".to_string()))
            } else {
                Ok(Ok(()))
            }
        }),
    )
    .await??;
    crash.await?;
    assert_eq!(next_store_disposals(disposals).await?, first_starts);

    let replayed = tokio::select! {
        result = invocation.as_mut() => panic!("middleware call settled before its replayed leaf blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };
    assert!(
        Arc::ptr_eq(
            &executor.active_agent(owner.worker_id).await.unwrap(),
            active
        ),
        "an in-place restart keeps the active agent"
    );
    assert!(
        active.entity_metadata().accepting_entities,
        "a new primary generation must reopen entity admission after an in-place restart"
    );
    assert_eq!(
        admitted_starts(active.entity_metadata()),
        first_starts,
        "the reconstructed owner claims the recorded entity Starts"
    );
    replayed.release().expect("release the replayed leaf");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(cascade-blocked(owner-restart-29))");
    assert_eq!(
        next_store_disposals(disposals).await?,
        first_starts,
        "the completed call destroys its reconstructed Stores"
    );
    Ok(())
}

/// The second probe call, held at its leaf and then interrupted.
struct InterruptedCall {
    /// Holds the interrupted generation's leaf at its checkpoint.
    _blocked: CrashCheckpoint,
    /// The middleware and leaf `Start`s of the call.
    starts: Vec<OplogIndex>,
}

/// Interrupts the owner while a second call's leaf is held: the awaiting caller fails, the
/// owner stops admitting, and its Stores are disposed. Resuming reopens admission through a new
/// active agent for the recorded `Start`s, and the retried call completes.
async fn interrupt_and_resume_reopen_admission(
    owner: &OwnerProbe<'_>,
    checkpoints: &mut CrashCheckpointServer,
    disposals: &mut UnboundedReceiver<OplogIndex>,
    active: &Arc<ActiveAgent<TestWorkerCtx>>,
    first_starts: &[OplogIndex],
) -> anyhow::Result<InterruptedCall> {
    let executor = owner.executor;
    let worker_id = owner.worker_id;
    let interrupted_key = IdempotencyKey::fresh();
    let interrupted = executor.invoke_and_await_agent_with_key(
        owner.caller,
        owner.agent_id,
        &interrupted_key,
        "middleware_probe_once",
        data_value!("cascade-blocked(owner-interrupt-31)"),
    );
    tokio::pin!(interrupted);
    let blocked = tokio::select! {
        result = interrupted.as_mut() => panic!("middleware call settled before its leaf blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };
    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let interrupted_starts = probe_call_starts(&oplog, 1);
    assert_eq!(
        admitted_starts(active.entity_metadata()),
        interrupted_starts
    );

    executor.interrupt(worker_id).await?;
    let interruption = within(SETTLE_TIMEOUT, "the interrupted call to fail", interrupted)
        .await?
        .expect_err("a terminal interrupt fails the awaiting caller");
    assert_worker_error!(
        interruption,
        WorkerExecutorError::Runtime { details }
            if details.contains("Interrupted via the Golem API"),
        "a terminal interrupt fails the awaiting caller with the API interruption"
    );
    executor
        .wait_for_status(worker_id, AgentStatus::Interrupted, GATE_TIMEOUT)
        .await?;
    assert!(
        !active.entity_metadata().accepting_entities,
        "an interrupted owner must not admit entities"
    );
    assert_eq!(next_store_disposals(disposals).await?, interrupted_starts);

    executor.resume(worker_id, false).await?;
    let resumed = checkpoints.reach("cascade-blocked-leaf").await?;
    // A terminal interrupt removes the retired generation's active agent, so the resumed owner
    // admits its entities through a new one.
    let resumed_active = executor.active_agent(worker_id).await.unwrap();
    assert!(!Arc::ptr_eq(&resumed_active, active));
    assert!(!active.entity_metadata().accepting_entities);
    assert!(
        resumed_active.entity_metadata().accepting_entities,
        "a resumed primary generation must reopen entity admission after a terminal interrupt"
    );
    assert_eq!(
        admitted_starts(resumed_active.entity_metadata()),
        interrupted_starts,
        "the resumed owner claims the recorded entity Starts"
    );
    assert_eq!(
        next_store_disposals(disposals).await?,
        first_starts,
        "resuming replays the completed call's entity bodies in new Stores"
    );
    resumed.release().expect("release the resumed leaf");
    let resumed_result: String = executor
        .invoke_and_await_agent_with_key(
            owner.caller,
            owner.agent_id,
            &interrupted_key,
            "middleware_probe_once",
            data_value!("cascade-blocked(owner-interrupt-31)"),
        )
        .await?
        .into_typed()?;
    assert_eq!(resumed_result, "leaf(cascade-blocked(owner-interrupt-31))");
    assert_eq!(
        next_store_disposals(disposals).await?,
        interrupted_starts,
        "the completed call destroys its reconstructed Stores"
    );
    Ok(InterruptedCall {
        _blocked: blocked,
        starts: interrupted_starts,
    })
}

/// Neither replay admits a call again, and every entity of both calls settles once before the
/// last `Finished`.
fn assert_both_calls_settled_once(
    oplog: &[PublicOplogEntryWithIndex],
    first_starts: &[OplogIndex],
    interrupted_starts: &[OplogIndex],
) {
    let finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap();
    let middleware_starts =
        oplog.entity_starts(PublicAgentEntityKind::ToolMiddleware, UNIVERSAL_MIDDLEWARE);
    let leaf_starts = oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL);
    assert_eq!(
        middleware_starts.len(),
        2,
        "replay must not admit the restarted or resumed call again"
    );
    assert_eq!(leaf_starts.len(), 2);
    assert_eq!(
        vec![middleware_starts[0].oplog_index, leaf_starts[0].oplog_index],
        first_starts
    );
    assert_eq!(
        vec![middleware_starts[1].oplog_index, leaf_starts[1].oplog_index],
        interrupted_starts
    );
    for start in middleware_starts.into_iter().chain(leaf_starts) {
        assert_one_terminal_before_finished(oplog, start.oplog_index, finished);
    }
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn owner_restart_and_interrupt_retire_nested_tool_stores_and_reopen_entity_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let chain = ProbeChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default().with_agent_sockets(),
        &[UNIVERSAL_MIDDLEWARE],
    )
    .await?;
    chain.fixture.deploy(chain.deployment.clone());
    let executor = &chain.fixture.executor;
    let caller_component = &chain.fixture.caller;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-owner-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owner = OwnerProbe {
        executor,
        worker_id: &worker_id,
        caller: caller_component,
        agent_id: &agent_id,
    };
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("cascade-blocked(owner-restart-29)"),
    );
    tokio::pin!(invocation);
    let _original = tokio::select! {
        result = invocation.as_mut() => panic!("middleware call settled before its leaf blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };

    // The held call admitted one middleware and one leaf.
    let active = executor.active_agent(&worker_id).await.unwrap();
    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .entity_starts(PublicAgentEntityKind::ToolMiddleware, UNIVERSAL_MIDDLEWARE)
            .len(),
        1
    );
    assert_eq!(
        oplog
            .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
            .len(),
        1
    );
    let first_starts = probe_call_starts(&oplog, 0);
    assert!(active.entity_metadata().accepting_entities);
    assert_eq!(admitted_starts(active.entity_metadata()), first_starts);

    restart_in_place_reopens_admission(
        &owner,
        &mut checkpoints,
        &mut disposals,
        &active,
        &first_starts,
        invocation.as_mut(),
    )
    .await?;
    let interrupted = interrupt_and_resume_reopen_admission(
        &owner,
        &mut checkpoints,
        &mut disposals,
        &active,
        &first_starts,
    )
    .await?;
    assert!(
        disposals.try_recv().is_err(),
        "no other entity Store was created"
    );

    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_both_calls_settled_once(&oplog, &first_starts, &interrupted.starts);
    drop(checkpoints);
    Ok(())
}

/// Waits until the trapping leaf has an entity `End` with a trapped body while the owner still
/// holds three tool operations. Fails when the invocation settles first.
async fn wait_for_trapped_leaf_with_retained_siblings<F: Future<Output = R>, R: Debug>(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    worker: &Worker<TestWorkerCtx>,
    mut invocation: Pin<&mut F>,
) -> anyhow::Result<()> {
    within(SETTLE_TIMEOUT, "the trapping leaf to settle", async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let trapped = oplog.starts_of(ENTITY_INVOKE_FN).iter().any(|start| {
                oplog.call(start.oplog_index).ends.iter().any(|end| {
                    let PublicOplogEntry::End(end) = &end.entry else {
                        unreachable!("CallRecord::ends holds only End entries")
                    };
                    end.response.as_ref().is_some_and(|response| {
                        PublicToolOperationTerminal::from_value(response.value()).is_ok_and(
                            |terminal| {
                                terminal.body_execution == SerializableEntityBodyExecution::Trapped
                            },
                        )
                    })
                })
            });
            if trapped
                && worker
                    .owner_execution()
                    .tool_operation_metadata()
                    .operations
                    .len()
                    == 3
            {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::select! {
                result = invocation.as_mut() => anyhow::bail!("mixed cascade settled before the detached leaf was released: {result:?}"),
                () = tokio::time::sleep(TRAP_POLL_INTERVAL) => {},
            }
        }
    })
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "{error}: {:?}",
            worker.owner_execution().tool_operation_metadata()
        )
    })?
}

/// The four entities of the cascade (U, P, detached leaf, trapping leaf) each end once without
/// a cancellation: one trapped, two failed through the trap, and one succeeded. Their Stores
/// were all destroyed, and the invocation wrote no `Error`.
fn assert_cascade_terminals(oplog: &[PublicOplogEntryWithIndex], destroyed: &[OplogIndex]) {
    let invocation_start = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .unwrap();
    let starts = oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .map(|start| start.oplog_index)
        .filter(|start| *start > invocation_start)
        .collect::<Vec<_>>();
    assert_eq!(
        starts.len(),
        4,
        "U, P, detached leaf, and trapping leaf are admitted"
    );
    let mut sorted_starts = starts.clone();
    sorted_starts.sort();
    assert_eq!(destroyed, sorted_starts);
    let terminals = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if starts.contains(&end.start_index) => Some(
                PublicToolOperationTerminal::from_value(
                    end.response
                        .as_ref()
                        .expect("entity terminal response")
                        .value(),
                )
                .expect("decode entity terminal"),
            ),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        terminals
            .iter()
            .filter(|terminal| terminal.body_execution == SerializableEntityBodyExecution::Trapped)
            .count(),
        1
    );
    assert_eq!(
        terminals
            .iter()
            .filter(
                |terminal| terminal.body_execution == SerializableEntityBodyExecution::Executed
                    && terminal.result.is_err()
            )
            .count(),
        2
    );
    assert_eq!(
        terminals
            .iter()
            .filter(|terminal| terminal.result.is_ok())
            .count(),
        1
    );
    OplogRules::of(oplog)
        .calls(Calls::named(ENTITY_INVOKE_FN).and(Calls::after(invocation_start)))
        .each_has(Terminals::exactly(1).ends_only().no_cancelled())
        .check();
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| entry.oplog_index > invocation_start
                && matches!(entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        0
    );
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn mixed_chain_trap_cascades_through_detached_leaf_and_all_ancestor_stores(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let chain = ProbeChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.retry = fast_retry(1);
        })
        .with_agent_sockets(),
        &[UNIVERSAL_MIDDLEWARE, "streaming-lifecycle"],
    )
    .await?;
    chain.fixture.deploy(chain.deployment.clone());
    let executor = &chain.fixture.executor;
    let caller_component = &chain.fixture.caller;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-mixed-cascade");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints
                .agent_env("")
                .into_iter()
                .chain(promises.agent_env("MIDDLEWARE"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "nested_trap_probe",
        data_value!("cascade(smoke-73)"),
    );
    tokio::pin!(invocation);

    // One child blocks while its sibling leaf traps.
    let blocked = tokio::select! {
        result = invocation.as_mut() => panic!("mixed cascade settled before its child blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };
    let admitted = promises.reach("cascade-child-admitted").await?;
    executor
        .complete_promise_at(&worker_id, admitted.oplog_index)
        .await?;
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    wait_for_trapped_leaf_with_retained_siblings(
        executor,
        &worker_id,
        &worker,
        invocation.as_mut(),
    )
    .await?;

    // The trap does not fail the owner, and healthy ancestors keep the detached descendant.
    assert_eq!(
        worker
            .owner_execution()
            .tool_operation_metadata()
            .owner_failure,
        None
    );
    assert_eq!(
        worker
            .owner_execution()
            .tool_operation_metadata()
            .operations
            .len(),
        3,
        "healthy ancestors retain their unfinished detached descendant"
    );
    blocked.release().expect("release unrelated detached leaf");
    let error: String = invocation.await?.into_typed()?;
    assert!(
        error.contains("wasm `unreachable` instruction executed"),
        "the isolated leaf error must propagate through both middleware ancestors: {error:?}"
    );

    // Every admitted Store is destroyed before the failure is reported.
    let mut destroyed = Vec::new();
    for _ in 0..4 {
        destroyed.push(
            disposals
                .try_recv()
                .expect("all admitted U/P/leaf Stores are destroyed before failure notification"),
        );
    }
    destroyed.sort();
    assert!(disposals.try_recv().is_err());
    assert_no_active_tool_work(executor, &worker_id).await;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_cascade_terminals(&oplog, &destroyed);
    assert_eq!(
        worker
            .owner_execution()
            .tool_operation_metadata()
            .owner_failure,
        None
    );

    // The owner stays usable.
    let fresh: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("control"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "leaf(control)");
    drop(checkpoints);
    drop(promises);
    Ok(())
}
