// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, PROBE_TOOL, ProbeChain, ProbeEffectServer, QUIET_WINDOW,
    agent_type_owner, assert_one_terminal_before_finished, chain_occurrences_mut,
    wait_for_completed_entity_terminal, wait_for_promise_checkpoint_to_await,
};
use super::*;
use golem_common::model::oplog::PublicEntityCallMode;
use golem_test_framework::dsl::assert_pending_for;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::{
    CrashCheckpoint, EntityReconstructionBodyGateHandle, PromiseCheckpoint,
};
use std::fmt::Debug;
use std::pin::Pin;
use test_r::test;
use tokio::sync::mpsc::error::TryRecvError;

/// The race middleware that requests its loser's cancellation and detaches an observer child.
const RACE_MIDDLEWARE: &str = "streaming-race-settlement";

/// The checkpoints of the race once the loser's cancellation is requested and its completion
/// gate is entered.
struct RaceAdmission {
    /// The promise that the loser's body awaits until it observes the cancellation request.
    cancelled: PromiseCheckpoint,
    /// Holds the detached observer child.
    detached: CrashCheckpoint,
    /// The `Start` of the cancelled loser leaf.
    cancelled_start: OplogIndex,
}

/// Admits the loser leaf once its body awaits a promise, gates its body completion on its own
/// `Start`, releases the cancellation request, and waits until the detached observer child
/// arrives.
async fn admit_and_cancel_loser<F: Future<Output = R>, R: Debug>(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    checkpoints: &mut CrashCheckpointServer,
    promises: &mut PromiseCheckpointServer,
    provider_promises: &mut PromiseCheckpointServer,
    loser_completion: &mut EntityReconstructionBodyGateHandle,
    mut invocation: Pin<&mut F>,
) -> anyhow::Result<RaceAdmission> {
    let cancelled = tokio::select! {
        result = invocation.as_mut() => panic!("race settled before loser admission: {result:?}"),
        arrival = provider_promises.reach("middleware-race-cancelled") => arrival?,
    };
    wait_for_promise_checkpoint_to_await(executor, &worker_id.agent_id, &cancelled).await?;
    let cancel_ready = promises.reach("middleware-race-cancel-ready").await?;
    // The promise holds the middleware before cancellation and before either later sibling
    // is admitted, so this is the cancelled leaf's durable identity.
    let admitted = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let cancelled_starts = admitted.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL);
    assert_eq!(cancelled_starts.len(), 1);
    let cancelled_start = cancelled_starts[0].oplog_index;
    // All three leaves share one entity name, and cancellation does not join the loser, so a
    // successful sibling could otherwise reach the completion gate first.
    loser_completion.restrict_to_start(cancelled_start);
    executor
        .complete_promise_at(worker_id, cancel_ready.oplog_index)
        .await?;
    within(
        SETTLE_TIMEOUT,
        "loser body completion",
        loser_completion.entered(),
    )
    .await?;
    let detached = tokio::select! {
        result = invocation.as_mut() => panic!("parent settled before detached child: {result:?}"),
        arrival = checkpoints.reach("middleware-race-detached") => arrival?,
    };
    Ok(RaceAdmission {
        cancelled,
        detached,
        cancelled_start,
    })
}

/// Waits until all three leaves are admitted, the middleware and a successful sibling have
/// ended, and the sibling holds no tool operation, then commits the oplog. This flushes the
/// other terminals before the loser is released, so their commits cannot incidentally make its
/// later `End` visible to the public oplog reader.
async fn wait_for_sibling_and_middleware_settlement(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    cancelled_start: OplogIndex,
) -> anyhow::Result<()> {
    let what = "sibling and middleware settlement";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let leaves = oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL);
            let middleware =
                oplog.entity_starts(PublicAgentEntityKind::ToolMiddleware, RACE_MIDDLEWARE);
            let sibling_end = leaves.iter().find(|start| {
                start.oplog_index != cancelled_start
                    && !oplog.call(start.oplog_index).ends.is_empty()
            });
            let middleware_ended =
                middleware.len() == 1 && !oplog.call(middleware[0].oplog_index).ends.is_empty();
            if leaves.len() == 3
                && middleware_ended
                && let Some(sibling) = sibling_end
                && executor
                    .active_entity_metadata(worker_id)
                    .await
                    .is_some_and(|active| {
                        active
                            .tool_operations
                            .operations
                            .iter()
                            .all(|operation| operation.start_index != Some(sibling.oplog_index))
                    })
            {
                executor.commit_oplog(&worker_id.agent_id).await?;
                return Ok(Ok(()));
            }
            Ok(Err(format!(
                "{} leaves, middleware ended: {middleware_ended}",
                leaves.len()
            )))
        }),
    )
    .await?
}

/// Waits until the loser's cooperative `End` is in the public oplog.
async fn wait_for_loser_end(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    cancelled_start: OplogIndex,
) -> anyhow::Result<()> {
    let what = "cooperative loser End";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            // The loser's End can remain buffered while the detached child holds the owner open.
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            if oplog.call(cancelled_start).ends.is_empty() {
                Ok(Err("no End yet".to_string()))
            } else {
                Ok(Ok(()))
            }
        }),
    )
    .await?
}

/// Every admitted sibling settles once before the race finishes and none is aborted; the loser
/// receives one cancellation request, observes it once, and returns its successful result. The
/// middleware settles once too.
fn assert_race_terminals(oplog: &[PublicOplogEntryWithIndex], cancelled_start: OplogIndex) {
    let leaf_starts = oplog
        .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
        .into_iter()
        .map(|start| start.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        leaf_starts.len(),
        3,
        "cancelled, detached, and successful siblings are admitted"
    );
    OplogRules::of(oplog)
        .calls(Calls::entity(PublicAgentEntityKind::Tool, PROBE_TOOL))
        .each_has(Terminals::at_least(1))
        .calls(Calls::entity(PublicAgentEntityKind::Tool, PROBE_TOOL))
        .total(Terminals::none().cancelled_only())
        .check();
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::InvocationCancelRequested(request)
                    if request.entity_parent_start_index == Some(cancelled_start)))
            .count(),
        1
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!((&entry.entry, &entry.attribution),
                (PublicOplogEntry::InvocationCancelDelivered(_),
                    PublicOplogEntryAttribution::Entity(entity))
                    if entity.invocation.start_index == cancelled_start))
            .count(),
        1
    );
    let loser = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == cancelled_start => Some(end),
            _ => None,
        })
        .expect("the loser returned after observing cancellation");
    let terminal =
        PublicToolOperationTerminal::from_value(loser.response.as_ref().unwrap().value()).unwrap();
    assert!(
        terminal.result.is_ok(),
        "an infallible handler can preserve its successful return: {terminal:?}"
    );
    let finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("race invocation finished");
    for start in leaf_starts {
        assert_one_terminal_before_finished(oplog, start, finished);
    }
    let middleware_starts =
        oplog.entity_starts(PublicAgentEntityKind::ToolMiddleware, RACE_MIDDLEWARE);
    assert_eq!(middleware_starts.len(), 1);
    assert_one_terminal_before_finished(oplog, middleware_starts[0].oplog_index, finished);
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn middleware_race_requests_loser_cancellation_drops_observer_and_settles_all_siblings(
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
        &[RACE_MIDDLEWARE],
    )
    .await?;
    chain.fixture.deploy(chain.deployment.clone());
    let executor = &chain.fixture.executor;
    let caller_component = &chain.fixture.caller;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let mut provider_promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-race-settlement");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints
                .agent_env("")
                .into_iter()
                .chain(promises.agent_env("MIDDLEWARE"))
                .chain(provider_promises.agent_env("PROVIDER"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let mut loser_completion =
        executor.gate_next_live_entity_body_completion(&worker_id.agent_id, PROBE_TOOL);
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("asymmetric-17"),
    );
    tokio::pin!(invocation);

    let RaceAdmission {
        cancelled,
        detached,
        cancelled_start,
    } = admit_and_cancel_loser(
        executor,
        &worker_id,
        &mut checkpoints,
        &mut promises,
        &mut provider_promises,
        &mut loser_completion,
        invocation.as_mut(),
    )
    .await?;
    wait_for_sibling_and_middleware_settlement(executor, &worker_id, cancelled_start).await?;
    loser_completion.release();
    wait_for_loser_end(executor, &worker_id, cancelled_start).await?;
    drop(cancelled);

    // The detached observer child keeps the parent open until it is released.
    assert_pending_for(
        &mut invocation.as_mut(),
        QUIET_WINDOW,
        "the race parent while its detached observer child is held",
    )
    .await;
    detached.release().expect("release detached observer child");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "race-winner[leaf(race-sibling(asymmetric-17))]");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_race_terminals(&oplog, cancelled_start);
    drop(checkpoints);
    drop(promises);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn filesystem_capable_incapable_capable_chain_replays_fanout_file_order(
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
        &[
            "streaming-filesystem-outer",
            "streaming-incapable-fanout",
            "streaming-filesystem-inner",
        ],
    )
    .await?;
    for occurrence in chain_occurrences_mut(
        &mut deployment,
        &agent_type_owner(CALLER_AGENT_TYPE),
        PROBE_TOOL,
    ) {
        if occurrence.middleware.definition.name != "streaming-incapable-fanout" {
            occurrence.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-filesystem-lanes");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let result: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("seed-29"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        result,
        "fanout[leaf(fs-inner(fanout-left(fs-outer(seed-29))))|leaf(fs-inner(fanout-right(fs-outer(seed-29))))]"
    );

    // Each fanout branch runs one inner invocation, asynchronously under the fanout.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let inner_starts = oplog
        .entity_starts(
            PublicAgentEntityKind::ToolMiddleware,
            "streaming-filesystem-inner",
        )
        .into_iter()
        .map(|start| {
            let PublicOplogEntry::Start(parameters) = &start.entry else {
                unreachable!("entity_starts only returns Start entries");
            };
            let request = parameters
                .request
                .as_ref()
                .expect("the inner middleware invocation has a request");
            let SchemaValue::Record { fields } = request.value() else {
                panic!("expected an inner middleware string input, got {request:?}");
            };
            let [SchemaValue::String(input)] = fields.as_slice() else {
                panic!("expected an inner middleware string input, got {request:?}");
            };
            let marker = if input.starts_with("fanout-left(") {
                b'L'
            } else if input.starts_with("fanout-right(") {
                b'R'
            } else {
                panic!("unexpected inner middleware input: {input}");
            };
            let PublicOplogEntryAttribution::Entity(context) = &start.attribution else {
                unreachable!("entity start has entity attribution");
            };
            let parent = context
                .ancestors
                .last()
                .expect("the inner middleware invocation has a fanout parent");
            assert_eq!(parent.entity.kind, PublicAgentEntityKind::ToolMiddleware);
            assert_eq!(parent.entity.name, "streaming-incapable-fanout");
            assert_eq!(parent.call_mode, PublicEntityCallMode::Asynchronous);
            (start.oplog_index, marker)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        inner_starts.len(),
        2,
        "one inner invocation per fanout branch"
    );
    // The two inner bodies run at once, so they append to the log in either order; replay must
    // reproduce the recorded order.
    let lane_log = executor
        .get_file_contents(&worker_id, "/middleware-lanes.log")
        .await?
        .to_vec();
    assert!(
        [b"OLR".as_slice(), b"ORL".as_slice()].contains(&lane_log.as_slice()),
        "unexpected middleware log {:?}",
        String::from_utf8_lossy(&lane_log)
    );
    let expected_lane_log = lane_log;

    // Reconstruction keeps the recorded file order and the original inner invocations.
    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let reconstructed: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/middleware-lanes.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed.as_bytes(), expected_lane_log.as_slice());
    let after_replay = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        after_replay
            .entity_starts(
                PublicAgentEntityKind::ToolMiddleware,
                "streaming-filesystem-inner",
            )
            .len(),
        2,
        "reconstruction must retain the original inner invocations"
    );
    let finished = after_replay
        .iter()
        .find(|entry| {
            matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                && inner_starts
                    .iter()
                    .all(|(start, _)| entry.oplog_index > *start)
        })
        .expect("the fanout invocation finished")
        .oplog_index;
    for (start, _) in inner_starts {
        assert_one_terminal_before_finished(&after_replay, start, finished);
    }
    Ok(())
}

/// Every entity `Start` of `before` is in `after` at the same index with the same parameters,
/// ignoring the order of its span attributes.
fn assert_entity_starts_unchanged(
    before: &[PublicOplogEntryWithIndex],
    after: &[PublicOplogEntryWithIndex],
) {
    for before in before {
        if let PublicOplogEntry::Start(parameters) = &before.entry
            && parameters.function_name == ENTITY_INVOKE_FN
        {
            let after = after
                .iter()
                .find(|entry| entry.oplog_index == before.oplog_index)
                .expect("reconstruction retains the original entity Start");
            let PublicOplogEntry::Start(after) = &after.entry else {
                panic!("reconstruction must preserve the entry kind");
            };
            let mut before = parameters.clone();
            let mut after = after.clone();
            // The public projection converts an attribute map into an unordered list.
            for parameters in [&mut before, &mut after] {
                parameters
                    .span_started
                    .as_mut()
                    .unwrap()
                    .attributes
                    .sort_by(|a, b| a.key.cmp(&b.key));
            }
            assert_eq!(after, before);
        }
    }
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn partial_fanout_restart_replays_completed_child_repairs_pending_and_keeps_pinned_plan(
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
        TestExecutorOverrides::default().with_agent_sockets(),
        &["streaming-partial-fanout"],
    )
    .await?;
    let original_deployment = deployment.clone();
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;
    let mut probe = ProbeEffectServer::start().await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-partial-fanout-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints
                .agent_env("")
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
        data_value!("restart-43"),
    );
    tokio::pin!(invocation);

    // Both children run their effect; the completed one ends while the pending one is held.
    let first_effect = tokio::select! {
        effect = probe.effects.recv() => effect.expect("first child effect"),
        result = invocation.as_mut() => panic!("partial fanout settled before its pending child: {result:?}"),
    };
    let second_effect = tokio::select! {
        effect = probe.effects.recv() => effect.expect("second child effect"),
        result = invocation.as_mut() => panic!("partial fanout settled before its pending child: {result:?}"),
    };
    assert!(
        [&first_effect, &second_effect]
            .iter()
            .any(|effect| effect.starts_with("partial-completed("))
    );
    assert!(
        [&first_effect, &second_effect]
            .iter()
            .any(|effect| effect.starts_with("partial-pending("))
    );
    let _original_pending = checkpoints.reach("middleware-partial-pending").await?;
    let completed_start = wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?;
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        before_crash
            .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
            .iter()
            .any(|entry| entry.oplog_index == completed_start)
    );

    // Switch the chain to short-circuit, then crash: the replay repairs the pending child
    // without repeating either effect.
    let mut changed = original_deployment;
    middleware.install(&mut changed, PROBE_TOOL, &["streaming-short-circuit"]);
    fixture.deploy(changed);
    executor.simulated_crash(&worker_id).await?;
    let replay_pending = tokio::select! {
        checkpoint = checkpoints.reach("middleware-partial-pending") => checkpoint?,
        result = invocation.as_mut() => panic!("partial fanout settled before its repaired child was released: {result:?}"),
    };
    assert_pending_for(
        &mut Box::pin(probe.effects.recv()),
        QUIET_WINDOW,
        "neither independently completed effect may repeat during replay",
    )
    .await;
    replay_pending
        .release()
        .expect("release repaired pending child");

    // The in-flight invocation keeps its recorded plan.
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(
        result, "partial[leaf(partial-completed(restart-43))|leaf(partial-pending(restart-43))]",
        "the in-flight invocation must retain its recorded middleware plan"
    );
    assert_eq!(probe.effects.try_recv(), Err(TryRecvError::Empty));
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let middleware_starts = oplog.entity_starts(
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-partial-fanout",
    );
    let leaf_starts = oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL);
    assert_eq!(middleware_starts.len(), 1);
    assert_eq!(leaf_starts.len(), 2);
    let finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("partial fanout invocation finished");
    for start in middleware_starts.into_iter().chain(leaf_starts) {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    assert_entity_starts_unchanged(&before_crash, &oplog);

    // A fresh invocation uses the changed chain.
    let fresh: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("control"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "short(control)");
    assert_eq!(probe.effects.try_recv(), Err(TryRecvError::Empty));
    drop(checkpoints);
    drop(probe);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn early_return_parent_end_survives_restart_while_detached_child_is_pending(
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
        TestExecutorOverrides::default(),
        &["streaming-early-return"],
    )
    .await?;
    chain.fixture.deploy(chain.deployment.clone());
    let executor = &chain.fixture.executor;
    let caller_component = &chain.fixture.caller;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-early-return-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            promises.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("restart-parent"),
    );
    tokio::pin!(invocation);

    // The parent middleware ends while its detached child is pending.
    let child = tokio::select! {
        result = invocation.as_mut() => panic!("parent settled before detached child: {result:?}"),
        child = promises.reach("middleware-early-child") => child?,
    };
    let parent_start = wait_for_completed_entity_terminal(executor, &worker_id.agent_id).await?;
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        before_crash
            .entity_starts(
                PublicAgentEntityKind::ToolMiddleware,
                "streaming-early-return"
            )
            .iter()
            .any(|entry| entry.oplog_index == parent_start)
    );
    assert_pending_for(
        &mut invocation.as_mut(),
        QUIET_WINDOW,
        "the parent invocation while its detached child is pending",
    )
    .await;

    // The ended parent survives the crash; the invocation stays open until the child completes.
    executor.simulated_crash(&worker_id).await?;
    assert_pending_for(
        &mut invocation.as_mut(),
        QUIET_WINDOW,
        "the parent invocation after the crash while its detached child is pending",
    )
    .await;
    executor
        .complete_promise_at(&worker_id, child.oplog_index)
        .await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "early-return(restart-parent)");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let middleware_starts = oplog.entity_starts(
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-early-return",
    );
    let leaf_starts = oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL);
    assert_eq!(middleware_starts.len(), 1);
    assert_eq!(leaf_starts.len(), 1);
    let finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("early-return invocation finished");
    for start in middleware_starts.into_iter().chain(leaf_starts) {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    drop(promises);
    Ok(())
}
