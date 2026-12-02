// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    empty_middleware_parameters, install_middleware_chain, rust_provider_deployment,
};
use super::support::{entity_starts, oidc_principal, start_probe_effect_server};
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

#[derive(Debug, FromSchema)]
struct RateLimitBackendStats {
    attempts: u64,
    committed_charges: u64,
    recorded_decisions: u64,
}

struct AcceptedToolSettlementHook {
    owner: OwnedAgentId,
    start: OplogIndex,
    release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    released: Arc<std::sync::atomic::AtomicBool>,
    entered: tokio::sync::Semaphore,
    unloading: tokio::sync::Semaphore,
    settlement_wait: tokio::sync::Semaphore,
    filesystem_cleanup: tokio::sync::Semaphore,
    deadline: Option<Duration>,
}

struct AcceptedToolSettlementControl {
    released: Arc<std::sync::atomic::AtomicBool>,
    _release: tokio::sync::oneshot::Sender<()>,
}

impl Drop for AcceptedToolSettlementControl {
    fn drop(&mut self) {
        self.released.store(true, Ordering::Release);
    }
}

impl AcceptedToolSettlementHook {
    fn new(
        owner: OwnedAgentId,
        start: OplogIndex,
        deadline: Option<Duration>,
    ) -> (Arc<Self>, AcceptedToolSettlementControl) {
        let (release, receive) = tokio::sync::oneshot::channel();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Arc::new(Self {
                owner,
                start,
                release: std::sync::Mutex::new(Some(receive)),
                released: released.clone(),
                entered: tokio::sync::Semaphore::new(0),
                unloading: tokio::sync::Semaphore::new(0),
                settlement_wait: tokio::sync::Semaphore::new(0),
                filesystem_cleanup: tokio::sync::Semaphore::new(0),
                deadline,
            }),
            AcceptedToolSettlementControl {
                released,
                _release: release,
            },
        )
    }
}

#[async_trait::async_trait]
impl golem_worker_executor::worker::WorkerDeletionHook for AcceptedToolSettlementHook {
    async fn before_owner_operation_settlement(&self, owner: &OwnedAgentId) {
        if owner == &self.owner {
            self.settlement_wait.add_permits(1);
        }
    }

    async fn before_failed_tool_settlement(&self, owner: &OwnedAgentId, start: OplogIndex) {
        if owner == &self.owner && start == self.start {
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                self.entered.add_permits(1);
                let _ = release.await;
            }
        }
    }

    fn unload_deadline(
        &self,
        owner: &OwnedAgentId,
        deadline: std::time::Instant,
    ) -> std::time::Instant {
        if owner == &self.owner && !self.released.load(Ordering::Acquire) {
            self.unloading.add_permits(1);
            self.deadline
                .map_or(deadline, |duration| std::time::Instant::now() + duration)
        } else {
            deadline
        }
    }

    async fn before_filesystem_cleanup(&self, owner: &OwnedAgentId) {
        if owner == &self.owner {
            assert!(
                self.released.load(Ordering::Acquire),
                "filesystem cleanup passed the original accepted supervisor"
            );
            self.filesystem_cleanup.add_permits(1);
        }
    }

    async fn before_stage(
        &self,
        _owner: &OwnedAgentId,
        _stage: golem_worker_executor::worker::WorkerDeletionStage,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        Ok(())
    }
}

fn rate_limit_parameters(
    definition: &ToolMiddleware,
    policy: &str,
    limit: u64,
    window_milliseconds: u64,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        definition.parameter_schema.clone(),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String(policy.to_string()),
                SchemaValue::U64(limit),
                SchemaValue::U64(window_milliseconds),
            ],
        },
    )
}

macro_rules! setup_rate_limit_chain {
    ($last:expr, $deps:expr, $provider:expr, $caller:expr, $rate_limit:expr,
     $policy:expr, $limit:expr,
     $context:ident, $environment:ident, $executor:ident, $provider_component:ident,
     $caller_component:ident, $rate_limit_component:ident, $agent_type:ident
     $(, agent_sockets = $agent_sockets:literal)?) => {
        let $context = TestContext::new($last);
        let $environment = Arc::new(TestEnvironmentStateService::default());
        let overrides = TestExecutorOverrides {
            environment_state_service: Some($environment.clone()),
            ..Default::default()
        };
        $(let overrides = if $agent_sockets {
            overrides.with_agent_sockets()
        } else {
            overrides
        };)?
        let $executor = start_with_overrides($deps, &$context, overrides).await?;
        let $provider_component = $executor
            .component_dep(&$context.default_environment_id, $provider)
            .store()
            .await?;
        let $caller_component = $executor
            .component_dep(&$context.default_environment_id, $caller)
            .store()
            .await?;
        let $rate_limit_component = $executor
            .component_dep(&$context.default_environment_id, $rate_limit)
            .store()
            .await?;
        let provider_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join(format!("{}.wasm", $provider.wasm_name)),
            false,
            true,
        )
        .await?;
        let middleware_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join(format!("{}.wasm", $rate_limit.wasm_name)),
            false,
            true,
        )
        .await?;
        let definition = middleware_metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == "persistent-rate-limit")
            .expect("persistent rate-limit middleware metadata");
        let $agent_type = AgentTypeName("ToolStreamingCaller".to_string());
        let tool_name = ToolName::try_from("middleware-probe").unwrap();
        let mut deployment = rust_provider_deployment($context.account_id, &$provider_component, provider_metadata.tools).bound_to($agent_type.0.as_str()).build();
        install_middleware_chain(
            &mut deployment,
            &$agent_type,
            &tool_name,
            &$rate_limit_component,
            &middleware_metadata.tool_middlewares,
            vec![(
                definition.name.as_str(),
                rate_limit_parameters(definition, $policy, $limit, 3_600_000),
            )],
        );
        $environment.set_tool_deployment(
            $context.default_environment_id,
            $caller_component.id,
            $caller_component.revision,
            Some(deployment),
        );
    };
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn rate_1_enforces_boundary_before_dispatch_and_partitions_principals(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    setup_rate_limit_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        rate_limit,
        "rate-1",
        3,
        context,
        environment,
        executor,
        provider_component,
        caller_component,
        rate_limit_component,
        agent_type
    );
    let agent_id = agent_key!("ToolStreamingCaller", "rate-1-owner");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let principal_a = oidc_principal("caller-a");

    for ordinal in 1..=3 {
        let result: String = executor
            .invoke_and_await_agent_as_caller(
                &caller_component,
                &agent_id,
                principal_a.clone(),
                "middleware_probe_once",
                data_value!(format!("a-{ordinal}")),
            )
            .await?
            .into_typed()?;
        assert_eq!(result, format!("leaf(a-{ordinal})"));
    }
    let rejected = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &agent_id,
            principal_a,
            "middleware_probe_once",
            data_value!("a-4"),
        )
        .await;
    assert!(rejected.is_err(), "call N+1 must be rejected");

    let independent_agent_id = agent_key!("ToolStreamingCaller", "rate-1-independent-owner");
    let independent_worker_id = executor
        .start_agent(&caller_component.id, independent_agent_id.clone())
        .await?;
    let independent: String = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &independent_agent_id,
            oidc_principal("caller-b"),
            "middleware_probe_once",
            data_value!("b-1"),
        )
        .await?
        .into_typed()?;
    assert_eq!(independent, "leaf(b-1)");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let independent_oplog = executor
        .get_oplog(&independent_worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe").len()
            + entity_starts(
                &independent_oplog,
                PublicAgentEntityKind::Tool,
                "middleware-probe"
            )
            .len(),
        4,
        "the rejected call must not reach the wrapped tool"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn rate_2_distinct_concurrent_owners_share_one_atomic_principal_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const LIMIT: usize = 11;
    const OWNERS: usize = 32;
    setup_rate_limit_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        rate_limit,
        "rate-2",
        LIMIT as u64,
        context,
        environment,
        executor,
        provider_component,
        caller_component,
        rate_limit_component,
        agent_type
    );
    let mut owners = Vec::with_capacity(OWNERS);
    for ordinal in 0..OWNERS {
        let agent_id = agent_key!("ToolStreamingCaller", format!("rate-2-owner-{ordinal}"));
        let worker_id = executor
            .start_agent(&caller_component.id, agent_id.clone())
            .await?;
        owners.push((agent_id, worker_id));
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(OWNERS));
    let caller = oidc_principal("shared-caller");
    let calls = owners.iter().enumerate().map(|(ordinal, (agent_id, _))| {
        let barrier = barrier.clone();
        let caller = caller.clone();
        let executor = &executor;
        let caller_component = &caller_component;
        let agent_id = agent_id.clone();
        async move {
            barrier.wait().await;
            executor
                .invoke_and_await_agent_as_caller(
                    caller_component,
                    &agent_id,
                    caller,
                    "middleware_probe_once",
                    data_value!(format!("owner-{ordinal}")),
                )
                .await
        }
    });
    let results = futures::future::join_all(calls).await;
    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        LIMIT
    );

    let mut leaf_calls = 0;
    for (_, worker_id) in &owners {
        let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        leaf_calls += entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe").len();
    }
    assert_eq!(leaf_calls, LIMIT, "atomic admission must not lose updates");

    let backend_id = agent_key!("RateLimitBackend", "rate-2", LIMIT as u64, 3_600_000u64);
    let stats: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(stats.attempts, OWNERS as u64);
    assert_eq!(stats.committed_charges, LIMIT as u64);
    assert_eq!(stats.recorded_decisions, OWNERS as u64);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn rate_3_crash_after_leaf_effect_replays_without_an_extra_charge_or_effect(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    accepted_supervisor_crash_checkpoint(last_unique_id, deps, provider, caller, rate_limit, false)
        .await
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn accepted_supervisor_outlives_unload_deadline_without_restarting_the_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    accepted_supervisor_crash_checkpoint(last_unique_id, deps, provider, caller, rate_limit, true)
        .await
}

async fn accepted_supervisor_crash_checkpoint(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    rate_limit: &PrecompiledComponent,
    expire_unload: bool,
) -> anyhow::Result<()> {
    setup_rate_limit_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        rate_limit,
        "rate-3",
        2,
        context,
        environment,
        executor,
        provider_component,
        caller_component,
        rate_limit_component,
        agent_type,
        agent_sockets = true
    );
    let (effect_port, mut effects, effect_server) = start_probe_effect_server().await;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "rate-3-owner");
    let mut primary_disposal = executor.probe_runtime_disposal(
        &crate::agent::keyed_agent_id(caller_component.environment_id, &agent_id).agent_id,
    );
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
    let invocation = executor.invoke_and_await_agent_as_caller(
        &caller_component,
        &agent_id,
        oidc_principal("replay-caller"),
        "middleware_probe_once",
        data_value!("rate-limit-crash(first)"),
    );
    tokio::pin!(invocation);
    let effect = tokio::select! {
        effect = effects.recv() => effect.expect("rate-limit leaf effect"),
        result = invocation.as_mut() => panic!("rate-limit call settled before its leaf checkpoint: {result:?}"),
    };
    assert_eq!(effect, "rate-limit-crash(first)");
    let _original = tokio::select! {
        checkpoint = checkpoints.reach("rate-limit-leaf-after-effect") => checkpoint?,
        result = invocation.as_mut() => panic!("rate-limit call settled before its leaf checkpoint: {result:?}"),
    };

    let backend_id = agent_key!("RateLimitBackend", "rate-3", 2u64, 3_600_000u64);
    let before: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(before.attempts, 1);
    assert_eq!(before.committed_charges, 1);

    let owner = worker_id.clone();
    let active = executor.active_agent(&owner).await.unwrap();
    let worker = active.primary();
    let initial = worker.owner_execution().tool_operation_metadata();
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_start =
        entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe")[0].oplog_index;
    let original_operation = initial
        .operations
        .iter()
        .find(|operation| operation.start_index == Some(leaf_start))
        .expect("the leaf checkpoint belongs to a real accepted operation")
        .clone();
    let (hook, control) = AcceptedToolSettlementHook::new(
        owner.clone(),
        leaf_start,
        expire_unload.then_some(Duration::from_millis(250)),
    );
    executor.set_worker_deletion_hook(hook.clone());
    let crash = executor.signal_simulated_crash(&worker_id.agent_id).await?;
    crash.await?;
    tokio::select! {
        permit = hook.entered.acquire() => permit?.forget(),
        result = invocation.as_mut() => panic!("call settled before the accepted supervisor hold: {result:?}"),
    }
    let retained = worker.owner_execution().tool_operation_metadata();
    assert_eq!(
        retained.owner_failure,
        Some(ToolOwnerFailureMetadata::Lifecycle)
    );
    assert!(retained.operations.iter().any(|operation| {
        operation.operation_id == original_operation.operation_id
            && operation.start_index == Some(leaf_start)
            && operation.winner == ToolOperationWinnerMetadata::FencedByOwner
    }));
    assert!(
        active.entity_metadata().slots.iter().all(|slot| {
            slot.invocations
                .iter()
                .all(|invocation| invocation.invocation_id.start_index() != leaf_start)
        }),
        "the held supervisor no longer owns an entity registration or Store"
    );
    hook.unloading.acquire().await?.forget();
    tokio::time::timeout(Duration::from_secs(30), primary_disposal.recv())
        .await?
        .expect("the primary runtime was physically destroyed before supervisor release");
    tokio::time::timeout(Duration::from_secs(30), hook.settlement_wait.acquire())
        .await??
        .forget();
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);

    if expire_unload {
        let invocation_failure = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut())
            .await?
            .expect_err("the unload deadline must fail the pending invocation");
        assert!(
            invocation_failure
                .to_string()
                .contains("agent unload deadline reached"),
            "{invocation_failure}"
        );
        let failure = tokio::time::timeout(
            Duration::from_secs(30),
            golem_worker_executor::worker::Worker::start_if_needed(worker.clone()),
        )
        .await?
        .expect_err("a real unload deadline must publish CleanupFailed");
        assert!(
            failure
                .to_string()
                .contains("agent unload deadline reached"),
            "{failure}"
        );
        assert!(executor.resume(&worker_id, false).await.is_err());
        assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);
        assert_eq!(hook.filesystem_cleanup.available_permits(), 0);
        let cleanup = worker.wait_for_unload_cleanup();
        tokio::pin!(cleanup);
        assert!(
            futures::FutureExt::now_or_never(cleanup.as_mut()).is_none(),
            "CleanupFailed retains the original pending cleanup, not just its deadline error"
        );
        drop(control);
        tokio::time::timeout(Duration::from_secs(30), cleanup).await??;
        hook.filesystem_cleanup.acquire().await?.forget();
        assert!(
            worker
                .owner_execution()
                .tool_operation_metadata()
                .operations
                .is_empty()
        );
        assert!(
            golem_worker_executor::worker::Worker::start_if_needed(worker.clone())
                .await
                .is_err()
        );
        assert!(executor.resume(&worker_id, false).await.is_err());
        assert_eq!(
            executor.instance_load_count(&worker_id.agent_id),
            1,
            "late cleanup must not silently restart a failed owner"
        );
        drop(checkpoints);
        effect_server.abort();
        return Ok(());
    }

    assert_eq!(hook.filesystem_cleanup.available_permits(), 0);
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);
    drop(control);
    let replay = tokio::select! {
        checkpoint = checkpoints.reach("rate-limit-leaf-after-effect") => checkpoint?,
        result = invocation.as_mut() => panic!("rate-limit call settled before its replayed leaf checkpoint: {result:?}"),
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), effects.recv())
            .await
            .is_err(),
        "the committed leaf effect must not repeat during reconstruction"
    );
    replay.release().expect("release replayed leaf");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(rate-limit-crash(first))");

    let after_replay: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(after_replay.attempts, 1);
    assert_eq!(after_replay.committed_charges, 1);

    let fresh: String = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &agent_id,
            oidc_principal("replay-caller"),
            "middleware_probe_once",
            data_value!("fresh"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "leaf(fresh)");
    let after_fresh: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(after_fresh.attempts, 2);
    assert_eq!(after_fresh.committed_charges, 2);
    assert_eq!(after_fresh.recorded_decisions, 2);

    drop(checkpoints);
    effect_server.abort();
    Ok(())
}

#[test]
#[timeout("3m")]
async fn k3_rate_configuration_is_part_of_backend_identity(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, rate_limit)
        .store()
        .await?;
    let old = agent_key!("RateLimitBackend", "same-policy", 1u64, 3_600_000u64);
    let changed_limit = agent_key!("RateLimitBackend", "same-policy", 2u64, 3_600_000u64);
    let changed_window = agent_key!("RateLimitBackend", "same-policy", 1u64, 7_200_000u64);
    assert_ne!(old, changed_limit);
    assert_ne!(old, changed_window);
    assert_ne!(changed_limit, changed_window);

    // Identical logical IDs must still execute independently in each configuration.
    for backend in [&old, &changed_limit, &changed_window] {
        for logical_id in ["first", "second"] {
            executor
                .invoke_and_await_agent(
                    &component,
                    backend,
                    "admit",
                    data_value!("principal", logical_id),
                )
                .await?;
        }
        let stats: RateLimitBackendStats = executor
            .invoke_and_await_agent(&component, backend, "stats", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.recorded_decisions, 2);
        assert_eq!(
            stats.committed_charges,
            if backend == &changed_limit { 2 } else { 1 }
        );
    }
    // Returning to the old identity reconstructs the old policy, not the latest configuration.
    let old_worker = crate::agent::keyed_agent_id(component.environment_id, &old);
    executor.simulated_crash(&old_worker).await?;
    executor
        .invoke_and_await_agent(&component, &old, "admit", data_value!("principal", "first"))
        .await?;
    let stats: RateLimitBackendStats = executor
        .invoke_and_await_agent(&component, &old, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(stats.attempts, 3);
    assert_eq!(stats.recorded_decisions, 2);
    assert_eq!(stats.committed_charges, 1);
    Ok(())
}

macro_rules! setup_k3_rate_limit_chain_with_checkpoint {
    ($last:expr, $deps:expr, $provider:expr, $caller:expr, $rate_limit:expr,
     $policy:expr, $limit:expr,
     $context:ident, $environment:ident, $executor:ident, $provider_component:ident,
     $caller_component:ident, $rate_limit_component:ident, $deployment:ident, $definition:ident) => {
        let $context = TestContext::new($last);
        let $environment = Arc::new(TestEnvironmentStateService::default());
        let $executor = start_with_overrides(
            $deps,
            &$context,
            TestExecutorOverrides {
                environment_state_service: Some($environment.clone()),
                ..Default::default()
            },
        )
        .await?;
        let $provider_component = $executor
            .component_dep(&$context.default_environment_id, $provider)
            .store()
            .await?;
        let $caller_component = $executor
            .component_dep(&$context.default_environment_id, $caller)
            .store()
            .await?;
        let $rate_limit_component = $executor
            .component_dep(&$context.default_environment_id, $rate_limit)
            .store()
            .await?;
        let checkpoint_component = $executor
            .component(
                &$context.default_environment_id,
                "golem_it_tool_streaming_rust_middleware_release",
            )
            .name("golem-it:k3-rate-limit-checkpoint")
            .store()
            .await?;
        let provider_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join(format!("{}.wasm", $provider.wasm_name)),
            false,
            true,
        )
        .await?;
        let rate_limit_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join(format!("{}.wasm", $rate_limit.wasm_name)),
            false,
            true,
        )
        .await?;
        let checkpoint_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
            false,
            true,
        )
        .await?;
        let rate_limit_definition = rate_limit_metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == "persistent-rate-limit")
            .expect("persistent rate-limit middleware metadata");
        let checkpoint_definition = checkpoint_metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == "k3-rate-limit-pre-leaf-checkpoint")
            .expect("K3 pre-leaf checkpoint middleware metadata");
        let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
        let tool_name = ToolName::try_from("middleware-probe").unwrap();
        let mut deployment = rust_provider_deployment(
            $context.account_id,
            &$provider_component,
            provider_metadata.tools,
        )
        .bound_to(agent_type.0.as_str())
        .build();
        install_middleware_chain(
            &mut deployment,
            &agent_type,
            &tool_name,
            &checkpoint_component,
            &checkpoint_metadata.tool_middlewares,
            vec![(
                checkpoint_definition.name.as_str(),
                empty_middleware_parameters(checkpoint_definition),
            )],
        );
        let checkpoint_occurrence = deployment.tool_middleware_chains
            [&ToolBindingOwner::AgentType {
                agent_type_name: agent_type.clone(),
            }][&tool_name]
            .occurrences[0]
            .clone();
        install_middleware_chain(
            &mut deployment,
            &agent_type,
            &tool_name,
            &$rate_limit_component,
            &rate_limit_metadata.tool_middlewares,
            vec![(
                rate_limit_definition.name.as_str(),
                rate_limit_parameters(rate_limit_definition, $policy, $limit, 3_600_000),
            )],
        );
        deployment
            .tool_middleware_chains
            .get_mut(&ToolBindingOwner::AgentType {
                agent_type_name: agent_type,
            })
            .unwrap()
            .get_mut(&tool_name)
            .unwrap()
            .occurrences
            .push(checkpoint_occurrence);
        let mut $deployment = deployment.clone();
        let $definition = rate_limit_definition.clone();
        $environment.set_tool_deployment(
            $context.default_environment_id,
            $caller_component.id,
            $caller_component.revision,
            Some(deployment),
        );
    };
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn k3_rate_1_capacity_is_independent_between_principals(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    setup_rate_limit_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        rate_limit,
        "k3-rate-1-caller",
        1,
        context,
        environment,
        executor,
        provider_component,
        caller_component,
        rate_limit_component,
        agent_type
    );
    let principal_a = oidc_principal("k3-caller-a");
    let principal_b = oidc_principal("k3-caller-b");
    let owner_a = agent_key!("ToolStreamingCaller", "k3-rate-1-owner-a");
    let owner_b = agent_key!("ToolStreamingCaller", "k3-rate-1-owner-b");
    let worker_a = executor
        .start_agent(&caller_component.id, owner_a.clone())
        .await?;
    let worker_b = executor
        .start_agent(&caller_component.id, owner_b.clone())
        .await?;

    let first_a: String = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &owner_a,
            principal_a.clone(),
            "middleware_probe_once",
            data_value!("owner-a-first"),
        )
        .await?
        .into_typed()?;
    assert_eq!(first_a, "leaf(owner-a-first)");

    let exhausted_a = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &owner_a,
            principal_a,
            "middleware_probe_once",
            data_value!("owner-a-second"),
        )
        .await;
    assert!(
        exhausted_a.is_err(),
        "call N+1 for one caller key must fail"
    );

    let first_b: String = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &owner_b,
            principal_b,
            "middleware_probe_once",
            data_value!("owner-b-first"),
        )
        .await?
        .into_typed()?;
    assert_eq!(first_b, "leaf(owner-b-first)");

    let oplog_a = executor.get_oplog(&worker_a, OplogIndex::INITIAL).await?;
    let oplog_b = executor.get_oplog(&worker_b, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_starts(&oplog_a, PublicAgentEntityKind::Tool, "middleware-probe").len()
            + entity_starts(&oplog_b, PublicAgentEntityKind::Tool, "middleware-probe").len(),
        2,
        "the exhausted caller must not consume the independent caller's capacity"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn k3_rate_2_distinct_owners_contend_on_one_principal_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const LIMIT: usize = 11;
    const OWNERS: usize = 32;
    setup_rate_limit_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        rate_limit,
        "k3-rate-2-contention",
        LIMIT as u64,
        context,
        environment,
        executor,
        provider_component,
        caller_component,
        rate_limit_component,
        agent_type
    );
    let mut owners = Vec::with_capacity(OWNERS);
    for ordinal in 0..OWNERS {
        let agent_id = agent_key!("ToolStreamingCaller", format!("k3-rate-2-owner-{ordinal}"));
        let worker_id = executor
            .start_agent(&caller_component.id, agent_id.clone())
            .await?;
        owners.push((agent_id, worker_id));
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(OWNERS));
    let caller = oidc_principal("k3-shared-caller");
    let calls = owners.iter().enumerate().map(|(ordinal, (agent_id, _))| {
        let barrier = barrier.clone();
        let caller = caller.clone();
        let executor = &executor;
        let caller_component = &caller_component;
        let agent_id = agent_id.clone();
        async move {
            barrier.wait().await;
            executor
                .invoke_and_await_agent_as_caller(
                    caller_component,
                    &agent_id,
                    caller,
                    "middleware_probe_once",
                    data_value!(format!("k3-owner-{ordinal}")),
                )
                .await
        }
    });
    let results = futures::future::join_all(calls).await;
    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        LIMIT
    );
    assert_eq!(
        results.iter().filter(|result| result.is_err()).count(),
        OWNERS - LIMIT
    );

    let mut leaf_effects = 0;
    for (_, worker_id) in &owners {
        let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        leaf_effects +=
            entity_starts(&oplog, PublicAgentEntityKind::Tool, "middleware-probe").len();
    }
    assert_eq!(leaf_effects, LIMIT, "only committed charges reach the leaf");

    let backend_id = agent_key!(
        "RateLimitBackend",
        "k3-rate-2-contention",
        LIMIT as u64,
        3_600_000u64
    );
    let stats: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(stats.attempts, OWNERS as u64);
    assert_eq!(stats.committed_charges, LIMIT as u64);
    assert_eq!(stats.recorded_decisions, OWNERS as u64);

    // The middleware calls the backend as the tool that it wraps, for the original caller.
    let backend = executor
        .keyed_agent_id(rate_limit_component.environment_id, &backend_id)?
        .agent_id;
    let expected = Caller {
        immediate: golem_worker_executor_test_utils::callers::tool_principal(
            context.default_environment_id,
            "middleware-probe",
        ),
        ..caller.clone()
    };
    let admits = executor
        .recorded_callers(&backend)
        .await
        .into_iter()
        .filter(|(name, _)| name == "admit")
        .collect::<Vec<_>>();
    assert_eq!(admits.len(), OWNERS, "{admits:?}");
    for (_, recorded) in admits {
        assert_eq!(recorded, expected);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn k3_rate_3_post_admission_pre_leaf_crash_replays_without_extra_charge_or_effect(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("rate_limit_middleware")] rate_limit: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    setup_k3_rate_limit_chain_with_checkpoint!(
        last_unique_id,
        deps,
        provider,
        caller,
        rate_limit,
        "k3-rate-3-replay",
        2,
        context,
        environment,
        executor,
        provider_component,
        caller_component,
        rate_limit_component,
        deployment,
        definition
    );
    let (effect_port, mut effects, effect_server) = start_probe_effect_server().await;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "k3-rate-3-owner");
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
    let invocation = executor.invoke_and_await_agent_as_caller(
        &caller_component,
        &agent_id,
        oidc_principal("k3-replay-caller"),
        "middleware_probe_once",
        data_value!("lifecycle-effect(k3-pre-leaf)"),
    );
    tokio::pin!(invocation);

    let checkpoint = tokio::select! {
        checkpoint = promises.reach("k3-rate-limit-post-admission-pre-leaf"
        ) => checkpoint?,
        result = invocation.as_mut() => panic!("K3 call settled before post-admission checkpoint: {result:?}"),
    };
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Suspended,
            std::time::Duration::from_secs(30),
        )
        .await?;

    let backend_id = agent_key!("RateLimitBackend", "k3-rate-3-replay", 2u64, 3_600_000u64);
    let at_checkpoint: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(at_checkpoint.attempts, 1);
    assert_eq!(at_checkpoint.committed_charges, 1);
    assert_eq!(at_checkpoint.recorded_decisions, 1);
    assert!(matches!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        entity_starts(
            &before_crash,
            PublicAgentEntityKind::Tool,
            "middleware-probe"
        )
        .is_empty(),
        "the leaf must not start before the post-admission checkpoint"
    );

    // Fresh calls select the new configuration, but the in-flight occurrence remains pinned.
    deployment.deployment_revision = DeploymentRevision::try_from(2u64).unwrap();
    for tool in deployment.registered_tools.values_mut() {
        tool.registration.deployment_revision = deployment.deployment_revision;
    }
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.deployment_revision = deployment.deployment_revision;
        }
    }
    for middleware in deployment.registered_tool_middlewares.values_mut() {
        middleware.deployment_revision = deployment.deployment_revision;
    }
    // The checkpoint is needed only for the old in-flight call.
    install_middleware_chain(
        &mut deployment,
        &AgentTypeName("ToolStreamingCaller".into()),
        &ToolName::try_from("middleware-probe").unwrap(),
        &rate_limit_component,
        std::slice::from_ref(&definition),
        vec![(
            definition.name.as_str(),
            rate_limit_parameters(&definition, "k3-rate-3-replay", 1, 7_200_000),
        )],
    );
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    executor.simulated_crash(&worker_id).await?;
    let after_crash: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(after_crash.attempts, 1);
    assert_eq!(after_crash.committed_charges, 1);
    assert_eq!(after_crash.recorded_decisions, 1);

    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&worker_id, checkpoint.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(lifecycle-effect(k3-pre-leaf))");
    assert_eq!(
        effects.recv().await.as_deref(),
        Some("lifecycle-effect(k3-pre-leaf)")
    );
    assert!(matches!(
        effects.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let after_replay: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(
        after_replay.attempts, 1,
        "replay is not a new admission attempt"
    );
    assert_eq!(after_replay.committed_charges, 1);
    assert_eq!(after_replay.recorded_decisions, 1);
    let after_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_starts(
            &after_oplog,
            PublicAgentEntityKind::Tool,
            "middleware-probe"
        )
        .len(),
        1,
        "recovery must dispatch the leaf exactly once"
    );

    let fresh: String = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &agent_id,
            oidc_principal("k3-replay-caller"),
            "middleware_probe_once",
            data_value!("fresh-after-configuration-change"),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "leaf(fresh-after-configuration-change)");
    let changed_backend = agent_key!("RateLimitBackend", "k3-rate-3-replay", 1u64, 7_200_000u64);
    let changed_stats: RateLimitBackendStats = executor
        .invoke_and_await_agent(
            &rate_limit_component,
            &changed_backend,
            "stats",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(changed_stats.attempts, 1);
    assert_eq!(changed_stats.committed_charges, 1);
    let old_stats: RateLimitBackendStats = executor
        .invoke_and_await_agent(&rate_limit_component, &backend_id, "stats", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(old_stats.attempts, 1);
    assert_eq!(old_stats.committed_charges, 1);

    drop(promises);
    effect_server.abort();
    Ok(())
}
