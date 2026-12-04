// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

//! The persistent rate-limit middleware admits at most the limit per principal before the leaf
//! dispatches, and a crash after admission replays without an extra charge or effect.

use super::support::{
    CALLER_AGENT_TYPE, PROBE_TOOL, ProbeEffectServer, QUIET_WINDOW, RustMiddleware,
    agent_type_owner, chain_occurrences_mut, empty_middleware_parameters, extracted_metadata,
    install_middleware_chain, oidc_principal, rust_provider_deployment,
};
use super::*;
use futures::FutureExt;
use futures::future::LocalBoxFuture;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_test_framework::dsl::{AgentResult, assert_pending_for};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::active_agents::ActiveAgent;
use golem_worker_executor::worker::{Worker, WorkerDeletionHook, WorkerDeletionStage};
use golem_worker_executor_test_utils::{TestWorkerCtx, assert_worker_error};
use test_r::test;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::error::TryRecvError;

/// The middleware under test.
const RATE_LIMIT_MIDDLEWARE: &str = "persistent-rate-limit";
/// The agent type of the rate-limit backend.
const BACKEND_AGENT_TYPE: &str = "RateLimitBackend";
/// The rate window of every deployed chain.
const RATE_WINDOW_MS: u64 = 3_600_000;
/// The rate window of the changed configuration of `k3_rate_3`.
const CHANGED_RATE_WINDOW_MS: u64 = 7_200_000;
/// How long the held supervisor may outlive the unload before its deadline expires.
const UNLOAD_DEADLINE: Duration = Duration::from_millis(250);
/// The text of the worker error that an expired unload deadline publishes.
const UNLOAD_DEADLINE_REACHED: &str = "agent unload deadline reached";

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
impl WorkerDeletionHook for AcceptedToolSettlementHook {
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
        _stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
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

/// The `stats` of the rate-limit backend `backend_id`.
async fn backend_stats(
    executor: &TestWorkerExecutor,
    rate_limit: &ComponentDto,
    backend_id: &ParsedAgentKey,
) -> anyhow::Result<RateLimitBackendStats> {
    executor
        .invoke_and_await_agent(rate_limit, backend_id, "stats", data_value!())
        .await?
        .into_typed()
}

/// An executor over a fresh environment state service, the stored provider, caller and
/// rate-limit middleware, and the deployed chain of [`PROBE_TOOL`] for [`CALLER_AGENT_TYPE`].
struct RateLimitChain {
    context: TestContext,
    environment: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    caller: ComponentDto,
    rate_limit: ComponentDto,
    rate_limit_middlewares: Vec<ToolMiddleware>,
    definition: ToolMiddleware,
    /// The deployed deployment.
    deployment: ToolDeploymentState,
}

impl RateLimitChain {
    /// Starts the executor and stores provider, caller and rate-limit middleware in this order.
    /// `deployment` holds the provider's tools and no chain yet.
    async fn store(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        rate_limit: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment = Arc::new(TestEnvironmentStateService::default());
        let executor = start_with_overrides(
            deps,
            &context,
            overrides.with_environment_state(&environment),
        )
        .await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .store()
            .await?;
        let rate_limit_component = executor
            .component_dep(&context.default_environment_id, rate_limit)
            .store()
            .await?;
        let provider_metadata = extracted_metadata(deps, &provider.wasm_name).await?;
        let rate_limit_metadata = extracted_metadata(deps, &rate_limit.wasm_name).await?;
        let definition = rate_limit_metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == RATE_LIMIT_MIDDLEWARE)
            .expect("persistent rate-limit middleware metadata")
            .clone();
        let deployment = rust_provider_deployment(
            context.account_id,
            &provider_component,
            provider_metadata.tools,
        )
        .bound_to(CALLER_AGENT_TYPE)
        .build();
        Ok(Self {
            context,
            environment,
            executor,
            caller: caller_component,
            rate_limit: rate_limit_component,
            rate_limit_middlewares: rate_limit_metadata.tool_middlewares,
            definition,
            deployment,
        })
    }

    /// Deploys the chain `[persistent-rate-limit(policy, limit, RATE_WINDOW_MS)]`.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        rate_limit: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        policy: &str,
        limit: u64,
    ) -> anyhow::Result<Self> {
        let mut chain = Self::store(
            deps,
            last_unique_id,
            provider,
            caller,
            rate_limit,
            overrides,
        )
        .await?;
        let mut deployment = chain.deployment.clone();
        chain.install_rate_limit(
            &mut deployment,
            &chain.rate_limit_middlewares,
            policy,
            limit,
            RATE_WINDOW_MS,
        );
        chain.deploy(deployment.clone());
        chain.deployment = deployment;
        Ok(chain)
    }

    /// Also stores the Rust middleware as `golem-it:k3-rate-limit-checkpoint`, and deploys the
    /// chain `[persistent-rate-limit(policy, limit, RATE_WINDOW_MS),
    /// k3-rate-limit-pre-leaf-checkpoint]`. The checkpoint parks the call after admission and
    /// before the leaf.
    #[allow(clippy::too_many_arguments)]
    async fn start_with_checkpoint(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        rate_limit: &PrecompiledComponent,
        policy: &str,
        limit: u64,
    ) -> anyhow::Result<Self> {
        let mut chain = Self::store(
            deps,
            last_unique_id,
            provider,
            caller,
            rate_limit,
            TestExecutorOverrides::default(),
        )
        .await?;
        let checkpoint = RustMiddleware::store(
            &chain.executor,
            &chain.context.default_environment_id,
            deps,
            "golem-it:k3-rate-limit-checkpoint",
        )
        .await?;
        let checkpoint_definition = checkpoint
            .metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == "k3-rate-limit-pre-leaf-checkpoint")
            .expect("K3 pre-leaf checkpoint middleware metadata");
        let mut deployment = chain.deployment.clone();
        install_middleware_chain(
            &mut deployment,
            &AgentTypeName(CALLER_AGENT_TYPE.to_string()),
            &ToolName::try_from(PROBE_TOOL).unwrap(),
            &checkpoint.component,
            &checkpoint.metadata.tool_middlewares,
            vec![(
                checkpoint_definition.name.as_str(),
                empty_middleware_parameters(checkpoint_definition),
            )],
        );
        let owner = agent_type_owner(CALLER_AGENT_TYPE);
        let checkpoint_occurrence =
            chain_occurrences_mut(&mut deployment, &owner, PROBE_TOOL)[0].clone();
        chain.install_rate_limit(
            &mut deployment,
            &chain.rate_limit_middlewares,
            policy,
            limit,
            RATE_WINDOW_MS,
        );
        chain_occurrences_mut(&mut deployment, &owner, PROBE_TOOL).push(checkpoint_occurrence);
        chain.deploy(deployment.clone());
        chain.deployment = deployment;
        Ok(chain)
    }

    /// Replaces the chain of [`PROBE_TOOL`] on `deployment` with
    /// `[persistent-rate-limit(policy, limit, window)]`, registering `middlewares` of the
    /// rate-limit component.
    fn install_rate_limit(
        &self,
        deployment: &mut ToolDeploymentState,
        middlewares: &[ToolMiddleware],
        policy: &str,
        limit: u64,
        window_milliseconds: u64,
    ) {
        install_middleware_chain(
            deployment,
            &AgentTypeName(CALLER_AGENT_TYPE.to_string()),
            &ToolName::try_from(PROBE_TOOL).unwrap(),
            &self.rate_limit,
            middlewares,
            vec![(
                self.definition.name.as_str(),
                rate_limit_parameters(&self.definition, policy, limit, window_milliseconds),
            )],
        );
    }

    /// Makes `deployment` the tool deployment of the caller component.
    fn deploy(&self, deployment: ToolDeploymentState) {
        self.environment.set_tool_deployment(
            self.context.default_environment_id,
            self.caller.id,
            self.caller.revision,
            Some(deployment),
        );
    }

    /// Calls `middleware_probe_once(value)` of `agent_id` as `principal`.
    async fn probe_as(
        &self,
        agent_id: &ParsedAgentKey,
        principal: Caller,
        value: String,
    ) -> anyhow::Result<AgentResult> {
        self.executor
            .invoke_and_await_agent_as_caller(
                &self.caller,
                agent_id,
                principal,
                "middleware_probe_once",
                data_value!(value),
            )
            .await
    }

    /// The `stats` of the rate-limit backend `backend_id`.
    async fn backend_stats(
        &self,
        backend_id: &ParsedAgentKey,
    ) -> anyhow::Result<RateLimitBackendStats> {
        backend_stats(&self.executor, &self.rate_limit, backend_id).await
    }

    /// The number of `Start`s of [`PROBE_TOOL`] in the oplogs of `workers`.
    async fn leaf_starts<'w>(
        &self,
        workers: impl IntoIterator<Item = &'w OwnedAgentId>,
    ) -> anyhow::Result<usize> {
        let mut starts = 0;
        for worker_id in workers {
            let oplog = self
                .executor
                .get_oplog(worker_id, OplogIndex::INITIAL)
                .await?;
            starts += oplog
                .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
                .len();
        }
        Ok(starts)
    }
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
    let chain = RateLimitChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        rate_limit,
        TestExecutorOverrides::default(),
        "rate-1",
        3,
    )
    .await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "rate-1-owner");
    let worker_id = chain
        .executor
        .start_agent(&chain.caller.id, agent_id.clone())
        .await?;
    let principal_a = oidc_principal("caller-a");

    for ordinal in 1..=3 {
        let result: String = chain
            .probe_as(&agent_id, principal_a.clone(), format!("a-{ordinal}"))
            .await?
            .into_typed()?;
        assert_eq!(result, format!("leaf(a-{ordinal})"));
    }
    let rejected = chain
        .probe_as(&agent_id, principal_a, "a-4".to_string())
        .await;
    assert!(rejected.is_err(), "call N+1 must be rejected");

    let independent_agent_id = agent_key!(CALLER_AGENT_TYPE, "rate-1-independent-owner");
    let independent_worker_id = chain
        .executor
        .start_agent(&chain.caller.id, independent_agent_id.clone())
        .await?;
    let independent: String = chain
        .probe_as(
            &independent_agent_id,
            oidc_principal("caller-b"),
            "b-1".to_string(),
        )
        .await?
        .into_typed()?;
    assert_eq!(independent, "leaf(b-1)");

    assert_eq!(
        chain
            .leaf_starts([&worker_id, &independent_worker_id])
            .await?,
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
    let chain = RateLimitChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        rate_limit,
        TestExecutorOverrides::default(),
        "rate-2",
        LIMIT as u64,
    )
    .await?;
    let owners = start_owners(&chain, "rate-2-owner", OWNERS).await?;

    let results =
        probe_concurrently(&chain, &owners, oidc_principal("shared-caller"), "owner").await;
    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        LIMIT
    );

    assert_eq!(
        chain
            .leaf_starts(owners.iter().map(|(_, worker_id)| worker_id))
            .await?,
        LIMIT,
        "atomic admission must not lose updates"
    );

    let backend_id = agent_key!(BACKEND_AGENT_TYPE, "rate-2", LIMIT as u64, RATE_WINDOW_MS);
    let stats = chain.backend_stats(&backend_id).await?;
    assert_eq!(stats.attempts, OWNERS as u64);
    assert_eq!(stats.committed_charges, LIMIT as u64);
    assert_eq!(stats.recorded_decisions, OWNERS as u64);
    Ok(())
}

/// Starts `count` caller agents named `{prefix}-{ordinal}`, in order.
async fn start_owners(
    chain: &RateLimitChain,
    prefix: &str,
    count: usize,
) -> anyhow::Result<Vec<(ParsedAgentKey, OwnedAgentId)>> {
    let mut owners = Vec::with_capacity(count);
    for ordinal in 0..count {
        let agent_id = agent_key!(CALLER_AGENT_TYPE, format!("{prefix}-{ordinal}"));
        let worker_id = chain
            .executor
            .start_agent(&chain.caller.id, agent_id.clone())
            .await?;
        owners.push((agent_id, worker_id));
    }
    Ok(owners)
}

/// Calls `middleware_probe_once("{value_prefix}-{ordinal}")` of every owner as `principal`, all
/// released at once by a barrier.
async fn probe_concurrently(
    chain: &RateLimitChain,
    owners: &[(ParsedAgentKey, OwnedAgentId)],
    principal: Caller,
    value_prefix: &str,
) -> Vec<anyhow::Result<AgentResult>> {
    let barrier = Arc::new(tokio::sync::Barrier::new(owners.len()));
    let calls = owners.iter().enumerate().map(|(ordinal, (agent_id, _))| {
        let barrier = barrier.clone();
        let principal = principal.clone();
        async move {
            barrier.wait().await;
            chain
                .probe_as(agent_id, principal, format!("{value_prefix}-{ordinal}"))
                .await
        }
    });
    futures::future::join_all(calls).await
}

/// The rate-limit call of `rate_3`, held after its leaf effect while the owner crashed: the
/// accepted supervisor waits in `before_failed_tool_settlement` after the primary runtime was
/// disposed.
struct HeldSupervisor<'a> {
    probe: ProbeEffectServer,
    checkpoints: CrashCheckpointServer,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    backend_id: ParsedAgentKey,
    invocation: LocalBoxFuture<'a, anyhow::Result<AgentResult>>,
    _original: CrashCheckpoint,
    _primary_disposal: UnboundedReceiver<usize>,
    _active: Arc<ActiveAgent<TestWorkerCtx>>,
    worker: Arc<Worker<TestWorkerCtx>>,
    hook: Arc<AcceptedToolSettlementHook>,
    control: AcceptedToolSettlementControl,
}

/// Calls the probe through `[persistent-rate-limit("rate-3", 2)]`, crashes the owner after the
/// leaf effect, and holds the accepted supervisor until the primary runtime is disposed and
/// the owner waits for the operation settlement. With `unload_deadline`, the hook shortens the
/// unload deadline to it.
async fn hold_accepted_supervisor(
    chain: &RateLimitChain,
    unload_deadline: Option<Duration>,
) -> anyhow::Result<HeldSupervisor<'_>> {
    let executor = &chain.executor;
    let mut probe = ProbeEffectServer::start().await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "rate-3-owner");
    let mut primary_disposal = executor.probe_runtime_disposal(
        &crate::agent::keyed_agent_id(chain.caller.environment_id, &agent_id).agent_id,
    );
    let worker_id = executor
        .start_agent_with(
            &chain.caller.id,
            agent_id.clone(),
            checkpoints
                .agent_env("")
                .into_iter()
                .chain(probe.env())
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let mut invocation = {
        let agent_id = agent_id.clone();
        async move {
            chain
                .probe_as(
                    &agent_id,
                    oidc_principal("replay-caller"),
                    "rate-limit-crash(first)".to_string(),
                )
                .await
        }
        .boxed_local()
    };
    let effect = tokio::select! {
        effect = probe.effects.recv() => effect.expect("rate-limit leaf effect"),
        result = invocation.as_mut() => panic!("rate-limit call settled before its leaf checkpoint: {result:?}"),
    };
    assert_eq!(effect, "rate-limit-crash(first)");
    let _original = tokio::select! {
        checkpoint = checkpoints.reach("rate-limit-leaf-after-effect") => checkpoint?,
        result = invocation.as_mut() => panic!("rate-limit call settled before its leaf checkpoint: {result:?}"),
    };

    let backend_id = agent_key!(BACKEND_AGENT_TYPE, "rate-3", 2u64, RATE_WINDOW_MS);
    let before = chain.backend_stats(&backend_id).await?;
    assert_eq!(before.attempts, 1);
    assert_eq!(before.committed_charges, 1);

    let owner = worker_id.clone();
    let active = executor.active_agent(&owner).await.unwrap();
    let worker = active.primary();
    let initial = worker.owner_execution().tool_operation_metadata();
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_start = oplog.entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)[0].oplog_index;
    let original_operation = initial
        .operations
        .iter()
        .find(|operation| operation.start_index == Some(leaf_start))
        .expect("the leaf checkpoint belongs to a real accepted operation")
        .clone();
    let (hook, control) =
        AcceptedToolSettlementHook::new(owner.clone(), leaf_start, unload_deadline);
    executor.set_worker_deletion_hook(hook.clone());
    let crash = executor.signal_simulated_crash(&worker_id.agent_id).await?;
    crash.await?;
    tokio::select! {
        permit = hook.entered.acquire() => permit?.forget(),
        result = invocation.as_mut() => panic!("call settled before the accepted supervisor hold: {result:?}"),
    }

    // The held supervisor is fenced and owns no entity registration or Store.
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

    // The owner unloads and its primary runtime is destroyed while the supervisor is held.
    hook.unloading.acquire().await?.forget();
    within(
        SETTLE_TIMEOUT,
        "the primary runtime disposal",
        primary_disposal.recv(),
    )
    .await?
    .expect("the primary runtime was physically destroyed before supervisor release");
    within(
        SETTLE_TIMEOUT,
        "the owner operation settlement wait",
        hook.settlement_wait.acquire(),
    )
    .await??
    .forget();
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);

    Ok(HeldSupervisor {
        probe,
        checkpoints,
        agent_id,
        worker_id,
        backend_id,
        invocation,
        _original,
        _primary_disposal: primary_disposal,
        _active: active,
        worker,
        hook,
        control,
    })
}

/// The shortened unload deadline expires while the supervisor is held: the call and the owner
/// fail, and the late cleanup does not restart the owner.
async fn expire_unload_deadline(
    chain: &RateLimitChain,
    held: HeldSupervisor<'_>,
) -> anyhow::Result<()> {
    let executor = &chain.executor;
    let HeldSupervisor {
        probe,
        checkpoints,
        worker_id,
        mut invocation,
        _original,
        worker,
        hook,
        control,
        ..
    } = held;
    let invocation_failure = within(
        SETTLE_TIMEOUT,
        "the pending invocation to fail",
        invocation.as_mut(),
    )
    .await?
    .expect_err("the unload deadline must fail the pending invocation");
    assert_worker_error!(
        invocation_failure,
        WorkerExecutorError::Runtime { details } if details.contains(UNLOAD_DEADLINE_REACHED),
        "{invocation_failure}"
    );
    let failure = within(
        SETTLE_TIMEOUT,
        "the owner start to fail",
        Worker::start_if_needed(worker.clone()),
    )
    .await?
    .expect_err("a real unload deadline must publish CleanupFailed");
    assert!(
        matches!(
            &failure,
            WorkerExecutorError::Runtime { details } if details.contains(UNLOAD_DEADLINE_REACHED)
        ),
        "{failure}"
    );
    assert!(executor.resume(&worker_id, false).await.is_err());
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);
    assert_eq!(hook.filesystem_cleanup.available_permits(), 0);
    let cleanup = worker.wait_for_unload_cleanup();
    tokio::pin!(cleanup);
    assert!(
        cleanup.as_mut().now_or_never().is_none(),
        "CleanupFailed retains the original pending cleanup, not just its deadline error"
    );

    // Releasing the supervisor finishes the cleanup without restarting the failed owner.
    drop(control);
    within(SETTLE_TIMEOUT, "the unload cleanup", cleanup).await??;
    hook.filesystem_cleanup.acquire().await?.forget();
    assert!(
        worker
            .owner_execution()
            .tool_operation_metadata()
            .operations
            .is_empty()
    );
    assert!(Worker::start_if_needed(worker.clone()).await.is_err());
    assert!(executor.resume(&worker_id, false).await.is_err());
    assert_eq!(
        executor.instance_load_count(&worker_id.agent_id),
        1,
        "late cleanup must not silently restart a failed owner"
    );
    drop(checkpoints);
    drop(probe);
    Ok(())
}

/// Releasing the supervisor reconstructs the owner, which replays the leaf without repeating
/// its effect or the charge; a fresh call is charged.
async fn release_and_replay_without_extra_charge(
    chain: &RateLimitChain,
    held: HeldSupervisor<'_>,
) -> anyhow::Result<()> {
    let executor = &chain.executor;
    let HeldSupervisor {
        mut probe,
        mut checkpoints,
        agent_id,
        worker_id,
        backend_id,
        mut invocation,
        _original,
        hook,
        control,
        ..
    } = held;
    assert_eq!(hook.filesystem_cleanup.available_permits(), 0);
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);
    drop(control);
    let replay = tokio::select! {
        checkpoint = checkpoints.reach("rate-limit-leaf-after-effect") => checkpoint?,
        result = invocation.as_mut() => panic!("rate-limit call settled before its replayed leaf checkpoint: {result:?}"),
    };
    {
        let mut effect = std::pin::pin!(probe.effects.recv());
        assert_pending_for(
            &mut effect,
            QUIET_WINDOW,
            "the committed leaf effect must not repeat during reconstruction",
        )
        .await;
    }
    replay.release().expect("release replayed leaf");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(rate-limit-crash(first))");

    let after_replay = chain.backend_stats(&backend_id).await?;
    assert_eq!(after_replay.attempts, 1);
    assert_eq!(after_replay.committed_charges, 1);

    let fresh: String = chain
        .probe_as(
            &agent_id,
            oidc_principal("replay-caller"),
            "fresh".to_string(),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "leaf(fresh)");
    let after_fresh = chain.backend_stats(&backend_id).await?;
    assert_eq!(after_fresh.attempts, 2);
    assert_eq!(after_fresh.committed_charges, 2);
    assert_eq!(after_fresh.recorded_decisions, 2);

    drop(checkpoints);
    drop(probe);
    Ok(())
}

/// Starts the `rate-3` chain over agent sockets, which the crash checkpoints use.
async fn start_rate_3_chain(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    rate_limit: &PrecompiledComponent,
) -> anyhow::Result<RateLimitChain> {
    RateLimitChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        rate_limit,
        TestExecutorOverrides::default().with_agent_sockets(),
        "rate-3",
        2,
    )
    .await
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
    let chain = start_rate_3_chain(last_unique_id, deps, provider, caller, rate_limit).await?;
    let held = hold_accepted_supervisor(&chain, None).await?;
    release_and_replay_without_extra_charge(&chain, held).await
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
    let chain = start_rate_3_chain(last_unique_id, deps, provider, caller, rate_limit).await?;
    let held = hold_accepted_supervisor(&chain, Some(UNLOAD_DEADLINE)).await?;
    expire_unload_deadline(&chain, held).await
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
    let old = agent_key!(BACKEND_AGENT_TYPE, "same-policy", 1u64, RATE_WINDOW_MS);
    let changed_limit = agent_key!(BACKEND_AGENT_TYPE, "same-policy", 2u64, RATE_WINDOW_MS);
    let changed_window = agent_key!(
        BACKEND_AGENT_TYPE,
        "same-policy",
        1u64,
        CHANGED_RATE_WINDOW_MS
    );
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
        let stats = backend_stats(&executor, &component, backend).await?;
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
    let stats = backend_stats(&executor, &component, &old).await?;
    assert_eq!(stats.attempts, 3);
    assert_eq!(stats.recorded_decisions, 2);
    assert_eq!(stats.committed_charges, 1);
    Ok(())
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
    let chain = RateLimitChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        rate_limit,
        TestExecutorOverrides::default(),
        "k3-rate-1-caller",
        1,
    )
    .await?;
    let principal_a = oidc_principal("k3-caller-a");
    let principal_b = oidc_principal("k3-caller-b");
    let owner_a = agent_key!(CALLER_AGENT_TYPE, "k3-rate-1-owner-a");
    let owner_b = agent_key!(CALLER_AGENT_TYPE, "k3-rate-1-owner-b");
    let worker_a = chain
        .executor
        .start_agent(&chain.caller.id, owner_a.clone())
        .await?;
    let worker_b = chain
        .executor
        .start_agent(&chain.caller.id, owner_b.clone())
        .await?;

    let first_a: String = chain
        .probe_as(&owner_a, principal_a.clone(), "owner-a-first".to_string())
        .await?
        .into_typed()?;
    assert_eq!(first_a, "leaf(owner-a-first)");

    let exhausted_a = chain
        .probe_as(&owner_a, principal_a, "owner-a-second".to_string())
        .await;
    assert!(
        exhausted_a.is_err(),
        "call N+1 for one caller key must fail"
    );

    let first_b: String = chain
        .probe_as(&owner_b, principal_b, "owner-b-first".to_string())
        .await?
        .into_typed()?;
    assert_eq!(first_b, "leaf(owner-b-first)");

    assert_eq!(
        chain.leaf_starts([&worker_a, &worker_b]).await?,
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
    let chain = RateLimitChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        rate_limit,
        TestExecutorOverrides::default(),
        "k3-rate-2-contention",
        LIMIT as u64,
    )
    .await?;
    let owners = start_owners(&chain, "k3-rate-2-owner", OWNERS).await?;

    let caller = oidc_principal("k3-shared-caller");
    let results = probe_concurrently(&chain, &owners, caller.clone(), "k3-owner").await;
    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        LIMIT
    );
    assert_eq!(
        results.iter().filter(|result| result.is_err()).count(),
        OWNERS - LIMIT
    );

    assert_eq!(
        chain
            .leaf_starts(owners.iter().map(|(_, worker_id)| worker_id))
            .await?,
        LIMIT,
        "only committed charges reach the leaf"
    );

    let backend_id = agent_key!(
        BACKEND_AGENT_TYPE,
        "k3-rate-2-contention",
        LIMIT as u64,
        RATE_WINDOW_MS
    );
    let stats = chain.backend_stats(&backend_id).await?;
    assert_eq!(stats.attempts, OWNERS as u64);
    assert_eq!(stats.committed_charges, LIMIT as u64);
    assert_eq!(stats.recorded_decisions, OWNERS as u64);

    // The middleware calls the backend as the tool that it wraps, for the original caller.
    let backend = chain
        .executor
        .keyed_agent_id(chain.rate_limit.environment_id, &backend_id)?
        .agent_id;
    let expected = Caller {
        immediate: callers::tool_principal(chain.context.default_environment_id, PROBE_TOOL),
        ..caller.clone()
    };
    let admits = chain
        .executor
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

/// The call is admitted and charged once, and parked before the leaf: no leaf effect and no
/// leaf `Start`.
async fn assert_admitted_before_leaf(
    chain: &RateLimitChain,
    probe: &mut ProbeEffectServer,
    worker_id: &OwnedAgentId,
    backend_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let at_checkpoint = chain.backend_stats(backend_id).await?;
    assert_eq!(at_checkpoint.attempts, 1);
    assert_eq!(at_checkpoint.committed_charges, 1);
    assert_eq!(at_checkpoint.recorded_decisions, 1);
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));
    let before_crash = chain
        .executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(
        before_crash
            .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
            .is_empty(),
        "the leaf must not start before the post-admission checkpoint"
    );
    Ok(())
}

/// Deploys revision 2, whose chain is `[persistent-rate-limit("k3-rate-3-replay", 1,
/// CHANGED_RATE_WINDOW_MS)]`, without the checkpoint, which only the in-flight call needs.
fn deploy_changed_rate_limit(chain: &RateLimitChain) {
    let mut deployment = chain.deployment.clone();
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
    chain.install_rate_limit(
        &mut deployment,
        std::slice::from_ref(&chain.definition),
        "k3-rate-3-replay",
        1,
        CHANGED_RATE_WINDOW_MS,
    );
    chain.deploy(deployment);
}

/// Recovery dispatched the leaf once and charged no second admission.
async fn assert_replay_charged_once(
    chain: &RateLimitChain,
    worker_id: &OwnedAgentId,
    backend_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let after_replay = chain.backend_stats(backend_id).await?;
    assert_eq!(
        after_replay.attempts, 1,
        "replay is not a new admission attempt"
    );
    assert_eq!(after_replay.committed_charges, 1);
    assert_eq!(after_replay.recorded_decisions, 1);
    let after_oplog = chain
        .executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        after_oplog
            .entity_starts(PublicAgentEntityKind::Tool, PROBE_TOOL)
            .len(),
        1,
        "recovery must dispatch the leaf exactly once"
    );
    Ok(())
}

/// A fresh call is charged to the backend of the changed configuration only.
async fn assert_fresh_call_uses_changed_configuration(
    chain: &RateLimitChain,
    agent_id: &ParsedAgentKey,
    backend_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let fresh: String = chain
        .probe_as(
            agent_id,
            oidc_principal("k3-replay-caller"),
            "fresh-after-configuration-change".to_string(),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh, "leaf(fresh-after-configuration-change)");
    let changed_backend = agent_key!(
        BACKEND_AGENT_TYPE,
        "k3-rate-3-replay",
        1u64,
        CHANGED_RATE_WINDOW_MS
    );
    let changed_stats = chain.backend_stats(&changed_backend).await?;
    assert_eq!(changed_stats.attempts, 1);
    assert_eq!(changed_stats.committed_charges, 1);
    let old_stats = chain.backend_stats(backend_id).await?;
    assert_eq!(old_stats.attempts, 1);
    assert_eq!(old_stats.committed_charges, 1);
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
    let chain = RateLimitChain::start_with_checkpoint(
        deps,
        last_unique_id,
        provider,
        caller,
        rate_limit,
        "k3-rate-3-replay",
        2,
    )
    .await?;
    let mut probe = ProbeEffectServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "k3-rate-3-owner");
    let worker_id = chain
        .executor
        .start_agent_with(
            &chain.caller.id,
            agent_id.clone(),
            promises
                .agent_env("MIDDLEWARE")
                .into_iter()
                .chain(probe.env())
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let backend_id = agent_key!(BACKEND_AGENT_TYPE, "k3-rate-3-replay", 2u64, RATE_WINDOW_MS);

    let invocation = chain.executor.invoke_and_await_agent_as_caller(
        &chain.caller,
        &agent_id,
        oidc_principal("k3-replay-caller"),
        "middleware_probe_once",
        data_value!("lifecycle-effect(k3-pre-leaf)"),
    );
    tokio::pin!(invocation);
    let checkpoint = tokio::select! {
        checkpoint = promises.reach("k3-rate-limit-post-admission-pre-leaf") => checkpoint?,
        result = invocation.as_mut() => panic!("K3 call settled before post-admission checkpoint: {result:?}"),
    };
    chain
        .executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    assert_admitted_before_leaf(&chain, &mut probe, &worker_id, &backend_id).await?;

    // Fresh calls select the new configuration, but the in-flight occurrence remains pinned.
    deploy_changed_rate_limit(&chain);
    chain.executor.simulated_crash(&worker_id).await?;
    let after_crash = chain.backend_stats(&backend_id).await?;
    assert_eq!(after_crash.attempts, 1);
    assert_eq!(after_crash.committed_charges, 1);
    assert_eq!(after_crash.recorded_decisions, 1);

    chain
        .executor
        .complete_promise_at(&worker_id, checkpoint.oplog_index)
        .await?;
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "leaf(lifecycle-effect(k3-pre-leaf))");
    assert_eq!(
        probe.effects.recv().await.as_deref(),
        Some("lifecycle-effect(k3-pre-leaf)")
    );
    assert!(matches!(probe.effects.try_recv(), Err(TryRecvError::Empty)));

    assert_replay_charged_once(&chain, &worker_id, &backend_id).await?;
    assert_fresh_call_uses_changed_configuration(&chain, &agent_id, &backend_id).await?;

    drop(promises);
    drop(probe);
    Ok(())
}
