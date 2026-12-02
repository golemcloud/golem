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
#[timeout("2m")]
async fn middleware_return_stops_guest_tail_and_reconstructs_incomplete_timer(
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
        &["streaming-return-cutoff"],
        context,
        environment,
        executor,
        _provider_component,
        caller_component,
        _middleware_metadata,
        _agent_type,
        deployment,
        configure = Arc::new(|config| {
            config.limits.tail_work_settle_timeout = Duration::from_millis(500);
            config.oplog.default_snapshotting =
                golem_worker_executor::services::golem_config::SnapshotPolicy::Disabled;
        })
    );
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent = agent_key!("ToolStreamingCaller", "middleware-return-cutoff");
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
    assert!(entries.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == reads[0])
    ));
    for entry in &entries {
        match &entry.entry {
            PublicOplogEntry::End(end) => assert_ne!(end.start_index, timer),
            PublicOplogEntry::Cancelled(cancelled) => assert_ne!(cancelled.start_index, timer),
            _ => {}
        }
    }
    drop(executor);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment),
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting =
                    golem_worker_executor::services::golem_config::SnapshotPolicy::Disabled;
            })),
            ..Default::default()
        },
    )
    .await?;
    let result: String = executor
        .invoke_and_await_agent(&caller_component, &agent, "replay_probe", data_value!())
        .await?
        .into_typed()?;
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-universal-pass-through", "streaming-lifecycle"],
        context,
        environment_state,
        executor,
        _provider_component,
        caller_component,
        _middleware_metadata,
        agent_type,
        deployment
    );
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    deployment
        .tool_middleware_chains
        .get_mut(&ToolBindingOwner::AgentType {
            agent_type_name: agent_type,
        })
        .unwrap()
        .get_mut(&tool_name)
        .unwrap()
        .occurrences[1]
        .filesystem_access = ToolFilesystemAccess::Allowed;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let (effect_port, mut effects, effect_server) = start_probe_effect_server().await;
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-owner-eviction");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            HashMap::from([(
                "MIDDLEWARE_PROBE_EFFECT_PORT".to_string(),
                effect_port.to_string(),
            )]),
            Vec::new(),
        )
        .await?;
    let owner = worker_id.clone();
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);

    for (input, expected_loads) in [("evict(first)", 1), ("evict(second)", 2)] {
        let result: String = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "middleware_probe_once",
                data_value!(input),
            )
            .await?
            .into_typed()?;
        assert_eq!(result, format!("leaf(lifecycle-effect({input}))"));
        let expected_effect = format!("lifecycle-effect({input})");
        assert_eq!(
            effects.recv().await.as_deref(),
            Some(expected_effect.as_str())
        );
        for _ in 0..3 {
            tokio::time::timeout(std::time::Duration::from_secs(30), disposals.recv())
                .await?
                .expect("universal, monomorphic, and leaf Stores are physically disposed");
        }
        assert_eq!(
            executor.instance_load_count(&worker_id.agent_id),
            expected_loads
        );

        if input == "evict(first)" {
            executor
                .wait_for_status(
                    &worker_id,
                    AgentStatus::Idle,
                    std::time::Duration::from_secs(30),
                )
                .await?;
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while executor.worker_eviction_class(&owner).await
                    != Some(golem_worker_executor::worker::EvictionClass::LoadedIdle)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("owner did not become loaded-idle after settlement"))?;
            assert!(executor.stop_worker_if_idle(&owner).await?);
            assert!(!executor.worker_is_loaded(&owner).await);
            executor.retire_unloaded_worker(&owner).await?;
            assert!(!executor.worker_is_cached(&owner).await);
        }
    }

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
    assert!(matches!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        0,
        "reconstruction must not use stale sidecar resources"
    );
    let entity_starts = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::entity::invoke")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entity_starts.len(),
        6,
        "three fresh sidecars per invocation"
    );
    let finished = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap()
        .oplog_index;
    for start in entity_starts {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    effect_server.abort();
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-universal-pass-through", "streaming-lifecycle"],
        context,
        environment_state,
        executor,
        _provider_component,
        caller_component,
        middleware_metadata,
        agent_type,
        deployment
    );
    let original_deployment = deployment.clone();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let (effect_port, mut effects, effect_server) = start_probe_effect_server().await;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-mixed-suspension");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            promises
                .agent_env("MIDDLEWARE")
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
        data_value!("suspend(asymmetric-61)"),
    );
    tokio::pin!(invocation);
    let before_leaf = tokio::select! {
        result = invocation.as_mut() => panic!("mixed chain settled before leaf dispatch: {result:?}"),
        checkpoint = promises.reach("lifecycle-before-leaf") => checkpoint?,
    };
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Suspended,
            std::time::Duration::from_secs(30),
        )
        .await?;
    let before_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        entity_starts(
            &before_oplog,
            PublicAgentEntityKind::Tool,
            "middleware-probe"
        )
        .is_empty()
    );
    assert!(matches!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let short = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-short-circuit")
        .unwrap();
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let chain = &original_deployment.tool_middleware_chains[&ToolBindingOwner::AgentType {
        agent_type_name: agent_type.clone(),
    }][&tool_name];
    let (middleware_component_id, middleware_component_revision) =
        match &chain.occurrences[0].middleware.source {
            ToolMiddlewareSource::Component {
                component_id,
                component_revision,
                ..
            } => (*component_id, *component_revision),
        };
    let mut changed = original_deployment;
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
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&worker_id, before_leaf.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    assert_eq!(
        effects.recv().await.as_deref(),
        Some("lifecycle-effect(suspend(asymmetric-61))")
    );
    let after_leaf = promises.reach("lifecycle-after-leaf").await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Suspended,
            std::time::Duration::from_secs(30),
        )
        .await?;
    let after_effect_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_starts = entity_starts(
        &after_effect_oplog,
        PublicAgentEntityKind::Tool,
        "middleware-probe",
    );
    assert_eq!(leaf_starts.len(), 1);
    assert!(after_effect_oplog.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == leaf_starts[0].oplog_index)
    ));

    executor.simulated_crash(&worker_id).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&worker_id, after_leaf.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(
        result, "lifecycle(leaf(lifecycle-effect(suspend(asymmetric-61))))",
        "both reconstruction windows retain the pinned U/P/leaf plan"
    );
    assert!(matches!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let fresh: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("fresh"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "short(fresh)");
    effect_server.abort();
    drop(promises);
    Ok(())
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-universal-pass-through"],
        context,
        environment_state,
        executor,
        _provider_component,
        caller_component,
        _middleware_metadata,
        _agent_type,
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
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-owner-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;
    let owner = worker_id.clone();
    // The probe reports the Start of every entity Store that is destroyed, for any reason.
    async fn next_store_disposals(
        disposals: &mut tokio::sync::mpsc::UnboundedReceiver<OplogIndex>,
    ) -> anyhow::Result<Vec<OplogIndex>> {
        let mut starts = Vec::new();
        for _ in 0..2 {
            starts.push(
                tokio::time::timeout(std::time::Duration::from_secs(10), disposals.recv())
                    .await?
                    .expect("the disposal probe stays registered"),
            );
        }
        starts.sort();
        Ok(starts)
    }
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("cascade-blocked(owner-restart-29)"),
    );
    tokio::pin!(invocation);
    let _original = tokio::select! {
        result = invocation.as_mut() => panic!("middleware call settled before its leaf blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };

    let active = executor.active_agent(&owner).await.unwrap();
    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let middleware_starts = entity_starts(
        &oplog,
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-universal-pass-through",
    );
    let leaf_starts = entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe");
    assert_eq!(middleware_starts.len(), 1);
    assert_eq!(leaf_starts.len(), 1);
    let middleware_start = middleware_starts[0].oplog_index;
    let leaf_start = leaf_starts[0].oplog_index;
    let admitted_starts =
        |metadata: golem_worker_executor::services::active_agents::ActiveAgentEntityMetadata| {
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
        };
    assert!(active.entity_metadata().accepting_entities);
    assert_eq!(
        admitted_starts(active.entity_metadata()),
        vec![middleware_start, leaf_start]
    );

    let crash = executor.signal_simulated_crash(&worker_id.agent_id).await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while active.entity_metadata().accepting_entities {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owner restart did not fence entity admission");
    crash.await?;
    assert_eq!(
        next_store_disposals(&mut disposals).await?,
        vec![middleware_start, leaf_start]
    );

    let replayed = tokio::select! {
        result = invocation.as_mut() => panic!("middleware call settled before its replayed leaf blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };
    assert!(
        Arc::ptr_eq(&executor.active_agent(&owner).await.unwrap(), &active),
        "an in-place restart keeps the active agent"
    );
    assert!(
        active.entity_metadata().accepting_entities,
        "a new primary generation must reopen entity admission after an in-place restart"
    );
    assert_eq!(
        admitted_starts(active.entity_metadata()),
        vec![middleware_start, leaf_start],
        "the reconstructed owner claims the recorded entity Starts"
    );
    replayed.release().expect("release the replayed leaf");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(cascade-blocked(owner-restart-29))");
    assert_eq!(
        next_store_disposals(&mut disposals).await?,
        vec![middleware_start, leaf_start],
        "the completed call destroys its reconstructed Stores"
    );

    let interrupted_key = IdempotencyKey::fresh();
    let interrupted = executor.invoke_and_await_agent_with_key(
        &caller_component,
        &agent_id,
        &interrupted_key,
        "middleware_probe_once",
        data_value!("cascade-blocked(owner-interrupt-31)"),
    );
    tokio::pin!(interrupted);
    let _blocked = tokio::select! {
        result = interrupted.as_mut() => panic!("middleware call settled before its leaf blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };
    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let interrupted_starts = vec![
        entity_starts(
            &oplog,
            PublicAgentEntityKind::ToolMiddleware,
            "streaming-universal-pass-through",
        )[1]
        .oplog_index,
        entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe")[1].oplog_index,
    ];
    assert_eq!(
        admitted_starts(active.entity_metadata()),
        interrupted_starts
    );
    executor.interrupt(&worker_id).await?;
    let interruption = tokio::time::timeout(std::time::Duration::from_secs(30), interrupted)
        .await?
        .expect_err("a terminal interrupt fails the awaiting caller");
    assert!(
        interruption
            .to_string()
            .contains("Interrupted via the Golem API"),
        "{interruption}"
    );
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            std::time::Duration::from_secs(10),
        )
        .await?;
    assert!(
        !active.entity_metadata().accepting_entities,
        "an interrupted owner must not admit entities"
    );
    assert_eq!(
        next_store_disposals(&mut disposals).await?,
        interrupted_starts
    );

    executor.resume(&worker_id, false).await?;
    let resumed = checkpoints.reach("cascade-blocked-leaf").await?;
    // A terminal interrupt removes the retired generation's active agent, so the resumed owner
    // admits its entities through a new one.
    let resumed_active = executor.active_agent(&owner).await.unwrap();
    assert!(!Arc::ptr_eq(&resumed_active, &active));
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
        next_store_disposals(&mut disposals).await?,
        vec![middleware_start, leaf_start],
        "resuming replays the completed call's entity bodies in new Stores"
    );
    resumed.release().expect("release the resumed leaf");
    let resumed_result: String = executor
        .invoke_and_await_agent_with_key(
            &caller_component,
            &agent_id,
            &interrupted_key,
            "middleware_probe_once",
            data_value!("cascade-blocked(owner-interrupt-31)"),
        )
        .await?
        .into_typed()?;
    assert_eq!(resumed_result, "leaf(cascade-blocked(owner-interrupt-31))");
    assert_eq!(
        next_store_disposals(&mut disposals).await?,
        interrupted_starts,
        "the completed call destroys its reconstructed Stores"
    );
    assert!(
        disposals.try_recv().is_err(),
        "no other entity Store was created"
    );

    executor.commit_oplog(&worker_id.agent_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let finished = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap()
        .oplog_index;
    let middleware_starts = entity_starts(
        &oplog,
        PublicAgentEntityKind::ToolMiddleware,
        "streaming-universal-pass-through",
    );
    let leaf_starts = entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe");
    assert_eq!(
        middleware_starts.len(),
        2,
        "replay must not admit the restarted or resumed call again"
    );
    assert_eq!(leaf_starts.len(), 2);
    assert_eq!(
        vec![middleware_starts[0].oplog_index, leaf_starts[0].oplog_index],
        vec![middleware_start, leaf_start]
    );
    assert_eq!(
        vec![middleware_starts[1].oplog_index, leaf_starts[1].oplog_index],
        interrupted_starts
    );
    for start in middleware_starts.into_iter().chain(leaf_starts) {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    drop(checkpoints);
    Ok(())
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
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-universal-pass-through", "streaming-lifecycle"],
        context,
        environment_state,
        executor,
        _provider_component,
        caller_component,
        _middleware_metadata,
        _agent_type,
        deployment,
        configure = Arc::new(|config| {
            config.retry = RetryConfig {
                max_attempts: 1,
                min_delay: std::time::Duration::from_millis(1),
                max_delay: std::time::Duration::from_millis(1),
                multiplier: 1.0,
                max_jitter_factor: None,
            };
        }),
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
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-mixed-cascade");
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
    let owner = worker_id.clone();
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "nested_trap_probe",
        data_value!("cascade(smoke-73)"),
    );
    tokio::pin!(invocation);
    let blocked = tokio::select! {
        result = invocation.as_mut() => panic!("mixed cascade settled before its child blocked: {result:?}"),
        checkpoint = checkpoints.reach("cascade-blocked-leaf") => checkpoint?,
    };
    let admitted = promises.reach("cascade-child-admitted").await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&worker_id, admitted.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    let worker = executor.active_agent(&owner).await.unwrap().primary();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let trapped = oplog.iter().filter_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) if oplog.iter().any(|start|
                    start.oplog_index == end.start_index
                        && matches!(&start.entry, PublicOplogEntry::Start(p)
                            if p.function_name == "golem::entity::invoke")) => end.response.as_ref(),
                _ => None,
            }).any(|response| PublicToolOperationTerminal::from_value(response.value())
                .is_ok_and(|terminal| terminal.body_execution == SerializableEntityBodyExecution::Trapped));
            if trapped
                && worker.owner_execution().tool_operation_metadata().operations.len() == 3
            {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::select! {
                result = invocation.as_mut() => anyhow::bail!("mixed cascade settled before the detached leaf was released: {result:?}"),
                () = tokio::time::sleep(std::time::Duration::from_millis(10)) => {},
            }
        }
    }).await.map_err(|_| anyhow::anyhow!("trapping leaf did not settle: {:?}", worker.owner_execution().tool_operation_metadata()))??;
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
    if let Some(active) = executor.active_entity_metadata(&owner).await {
        assert!(active.tool_operations.operations.is_empty());
        assert_eq!(active.lane.active_invocation_count, 0);
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .unwrap()
        .oplog_index;
    let starts = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::entity::invoke"
                    && entry.oplog_index > invocation_start =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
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
    for start in starts {
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::End(end) if end.start_index == start))
                .count(),
            1
        );
        assert!(!oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == start)));
    }
    assert_eq!(
        worker
            .owner_execution()
            .tool_operation_metadata()
            .owner_failure,
        None
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| entry.oplog_index > invocation_start
                && matches!(entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        0
    );
    let fresh: String = executor
        .invoke_and_await_agent(
            &caller_component,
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
