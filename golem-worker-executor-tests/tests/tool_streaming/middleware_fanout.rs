// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    assert_one_terminal_before_finished, entity_starts, start_probe_effect_server,
};
use super::support::{
    empty_middleware_parameters, install_middleware_chain_from_source, rust_provider_deployment,
    wait_for_completed_entity_terminal,
};
use super::*;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("audit_middleware")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("rate_limit_middleware")]
    PrecompiledComponent
);

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn middleware_race_cancels_loser_drops_observer_and_settles_all_siblings(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-race-settlement"],
        context,
        environment_state,
        executor,
        provider_component,
        caller_component,
        middleware_metadata,
        agent_type,
        deployment,
        agent_sockets = true
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-race-settlement");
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
    let mut loser_completion =
        executor.gate_next_live_entity_body_completion(&worker_id.agent_id, "middleware-probe");
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("asymmetric-17"),
    );
    tokio::pin!(invocation);
    let cancelled = tokio::select! {
        result = invocation.as_mut() => panic!("race settled before loser admission: {result:?}"),
        arrival = checkpoints.reach("middleware-race-cancelled") => arrival?,
    };
    let cancel_ready = promises.reach("middleware-race-cancel-ready").await?;
    // The promise holds the middleware before cancellation and before either later sibling
    // is admitted, so this is the cancelled leaf's durable identity.
    let admitted = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let cancelled_starts =
        entity_starts(&admitted, PublicAgentEntityKind::Tool, "middleware-probe");
    assert_eq!(cancelled_starts.len(), 1);
    let cancelled_start = cancelled_starts[0].oplog_index;
    // All three leaves share one entity name, and cancellation does not join the loser, so a
    // successful sibling could otherwise reach the completion gate first.
    loser_completion.restrict_to_start(cancelled_start);
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&worker_id, cancel_ready.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        loser_completion.entered(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for loser body completion"))?;
    let detached = tokio::select! {
        result = invocation.as_mut() => panic!("parent settled before detached child: {result:?}"),
        arrival = checkpoints.reach("middleware-race-detached") => arrival?,
    };
    let owner = worker_id.clone();
    // Flush the other terminals before releasing the loser, so their commits cannot
    // incidentally make its later cancellation visible to the public oplog reader.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let leaves = entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe");
            let middleware = entity_starts(
                &oplog,
                PublicAgentEntityKind::ToolMiddleware,
                "streaming-race-settlement",
            );
            let sibling_end = leaves.iter().find(|start| {
                start.oplog_index != cancelled_start
                    && oplog.iter().any(|entry| {
                        matches!(
                            &entry.entry,
                            PublicOplogEntry::End(end) if end.start_index == start.oplog_index
                        )
                    })
            });
            let middleware_ended = middleware.len() == 1
                && oplog.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::End(end) if end.start_index == middleware[0].oplog_index
                    )
                });
            if leaves.len() == 3
                && middleware_ended
                && let Some(sibling) = sibling_end
                && executor
                    .active_entity_metadata(&owner)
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
                break Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for sibling and middleware settlement"))??;
    loser_completion.release();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            // Cancellation can remain buffered while the detached child holds the owner open.
            executor.commit_oplog(&worker_id.agent_id).await?;
            if executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::Cancelled(cancelled)
                            if cancelled.start_index == cancelled_start
                    )
                })
            {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for loser Cancelled terminal"))??;
    drop(cancelled);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), invocation.as_mut())
            .await
            .is_err()
    );
    detached.release().expect("release detached observer child");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "race-winner[leaf(race-sibling(asymmetric-17))]");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_starts = oplog
        .iter()
        .filter_map(|entry| match (&entry.entry, &entry.attribution) {
            (PublicOplogEntry::Start(parameters), PublicOplogEntryAttribution::Entity(entity))
                if parameters.function_name == "golem::entity::invoke"
                    && entity.invocation.entity.kind == PublicAgentEntityKind::Tool
                    && entity.invocation.entity.name == "middleware-probe" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        leaf_starts.len(),
        3,
        "cancelled, detached, and successful siblings are admitted"
    );
    assert!(leaf_starts.iter().all(|start| oplog.iter().any(|entry|
        matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == *start)
            || matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == *start)
    )), "every admitted sibling must have settled before the parent result");
    assert_eq!(oplog.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if leaf_starts.contains(&cancelled.start_index))).count(), 1);
    let finished = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("race invocation finished")
        .oplog_index;
    for start in leaf_starts {
        assert_one_terminal_before_finished(&oplog, start, finished);
    }
    let middleware_starts = entity_starts(
        &oplog,
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-race-settlement",
    );
    assert_eq!(middleware_starts.len(), 1);
    assert_one_terminal_before_finished(&oplog, middleware_starts[0].oplog_index, finished);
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &[
            "streaming-filesystem-outer",
            "streaming-incapable-fanout",
            "streaming-filesystem-inner"
        ],
        context,
        environment_state,
        executor,
        provider_component,
        caller_component,
        middleware_metadata,
        agent_type,
        deployment
    );
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let chain = deployment
        .tool_middleware_chains
        .get_mut(&ToolBindingOwner::AgentType {
            agent_type_name: agent_type.clone(),
        })
        .unwrap()
        .get_mut(&tool_name)
        .unwrap();
    for occurrence in &mut chain.occurrences {
        if occurrence.middleware.definition.name != "streaming-incapable-fanout" {
            occurrence.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-filesystem-lanes");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let result: String = executor
        .invoke_and_await_agent(
            &caller_component,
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
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let inner_starts = entity_starts(
        &oplog,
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
        assert_eq!(
            parent.call_mode,
            golem_common::model::oplog::PublicEntityCallMode::Asynchronous
        );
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

    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let reconstructed: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/middleware-lanes.log"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed.as_bytes(), expected_lane_log.as_slice());
    let after_replay = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_starts(
            &after_replay,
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-partial-fanout"],
        context,
        environment_state,
        executor,
        provider_component,
        caller_component,
        middleware_metadata,
        agent_type,
        deployment,
        agent_sockets = true
    );
    let original_deployment = deployment.clone();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let (effect_port, mut effects, effect_server) = start_probe_effect_server().await;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-partial-fanout-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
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
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("restart-43"),
    );
    tokio::pin!(invocation);
    let first_effect = tokio::select! {
        effect = effects.recv() => effect.expect("first child effect"),
        result = invocation.as_mut() => panic!("partial fanout settled before its pending child: {result:?}"),
    };
    let second_effect = tokio::select! {
        effect = effects.recv() => effect.expect("second child effect"),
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
    let completed_start =
        wait_for_completed_entity_terminal(&executor, &worker_id.agent_id).await?;
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        entity_starts(
            &before_crash,
            PublicAgentEntityKind::Tool,
            "middleware-probe"
        )
        .iter()
        .any(|entry| entry.oplog_index == completed_start)
    );

    let short = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-short-circuit")
        .unwrap();
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let mut changed = original_deployment;
    let (middleware_component_id, middleware_component_revision) = match &changed
        .tool_middleware_chains[&ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    }][&tool_name]
        .occurrences[0]
        .middleware
        .source
    {
        ToolMiddlewareSource::Component {
            component_id,
            component_revision,
            ..
        } => (*component_id, *component_revision),
    };
    install_middleware_chain_from_source(
        &mut changed,
        &agent_type,
        &tool_name,
        middleware_component_id,
        middleware_component_revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(short.name.as_str(), empty_middleware_parameters(short))],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(changed),
    );
    executor.simulated_crash(&worker_id).await?;
    let replay_pending = tokio::select! {
        checkpoint = checkpoints.reach("middleware-partial-pending") => checkpoint?,
        result = invocation.as_mut() => panic!("partial fanout settled before its repaired child was released: {result:?}"),
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), effects.recv())
            .await
            .is_err(),
        "neither independently completed effect may repeat during replay"
    );
    replay_pending
        .release()
        .expect("release repaired pending child");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(
        result, "partial[leaf(partial-completed(restart-43))|leaf(partial-pending(restart-43))]",
        "the in-flight invocation must retain its recorded middleware plan"
    );
    assert_eq!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let middleware_starts = entity_starts(
        &oplog,
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-partial-fanout",
    );
    let leaf_starts = entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe");
    assert_eq!(middleware_starts.len(), 1);
    assert_eq!(leaf_starts.len(), 2);
    let finished = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("partial fanout invocation finished")
        .oplog_index;
    for start in middleware_starts.into_iter().chain(leaf_starts) {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }

    for before in &before_crash {
        if let PublicOplogEntry::Start(parameters) = &before.entry
            && parameters.function_name == "golem::entity::invoke"
        {
            let after = oplog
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

    let fresh: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("control"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "short(control)");
    assert_eq!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    );
    drop(checkpoints);
    effect_server.abort();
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-early-return"],
        context,
        environment_state,
        executor,
        provider_component,
        caller_component,
        middleware_metadata,
        agent_type,
        deployment
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-early-return-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            promises.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("restart-parent"),
    );
    tokio::pin!(invocation);
    let child = tokio::select! {
        result = invocation.as_mut() => panic!("parent settled before detached child: {result:?}"),
        child = promises.reach("middleware-early-child") => child?,
    };
    let parent_start = wait_for_completed_entity_terminal(&executor, &worker_id.agent_id).await?;
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        entity_starts(
            &before_crash,
            PublicAgentEntityKind::ToolMiddleware,
            "streaming-early-return"
        )
        .iter()
        .any(|entry| entry.oplog_index == parent_start)
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), invocation.as_mut())
            .await
            .is_err()
    );

    executor.simulated_crash(&worker_id).await?;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), invocation.as_mut())
            .await
            .is_err()
    );
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor.promise_id(&worker_id, child.oplog_index).await?,
            vec![],
        )
        .await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "early-return(restart-parent)");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let middleware_starts = entity_starts(
        &oplog,
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-early-return",
    );
    let leaf_starts = entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe");
    assert_eq!(middleware_starts.len(), 1);
    assert_eq!(leaf_starts.len(), 1);
    let finished = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("early-return invocation finished")
        .oplog_index;
    for start in middleware_starts.into_iter().chain(leaf_starts) {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    drop(promises);
    Ok(())
}
