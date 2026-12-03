mod history;
// monthly_limits::tests proves dual prepaid stop registration before either refund.
// Caller-first cases hold the target's real GrowMemory append through caller cleanup.
// A target-first scenario checks capacity restoration after refund and RPC recovery.
mod refund_ordering;

use super::*;
use crate::api::interruption::support::{
    FUEL_BUDGET, QuotaHarness, QuotaSetup, QuotaTarget, Resource, check_accounting,
    ensure_ephemeral_stop_error, raw_history,
};
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::Timestamp;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::OplogEntry;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::promise::{PromiseHandle, PromiseService};
use golem_worker_executor::services::resource_limits::{
    AtomicResourceEntry, MonthlyCapacity, ResourceUsageFlusher,
};
use golem_worker_executor::services::{HasActiveAgents, HasPromiseService, UsesAllDeps};
use golem_worker_executor::worker::Worker;
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use golem_worker_executor_test_utils::{
    AgentInitializationEnqueueGateHandle, RecordingRpc, RpcDecorator,
};
use test_r::test;
use tokio::sync::{mpsc, oneshot};

const METHOD: &str = "await_counter";
const STOP_BOUND: Duration = Duration::from_secs(8);
/// How long a test waits for a call that crosses the RPC between the caller and the target.
const RPC_CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one step after the stop waits: a signal, a usage flush, an invocation result, an
/// unload or a refresh join.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long each wait of the cleanup after a failed phase takes at most.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// The voluntary suspend delays, long enough that neither the caller RPC nor the target promise
/// suspends during the test.
const VOLUNTARY_SUSPEND_DELAY: Duration = Duration::from_secs(300);
/// The pause after the stop's settlement before the test checks that the caller is unloaded.
const UNLOAD_SETTLE: Duration = Duration::from_millis(100);

macro_rules! pending_case {
    ($name:ident, Storage, $mode:ident) => {
        pending_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
    };
    ($(#[$attr:meta])* $name:ident, $resource:ident, $mode:ident) => {
        $(#[$attr])*
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_rpc(
                last_unique_id,
                deps,
                fixture,
                Resource::$resource,
                AgentMode::$mode,
                false,
            )
            .await
        }
    };
}

pending_case!(durable_rpc_memory_quota, Memory, Durable);
pending_case!(ephemeral_rpc_memory_quota, Memory, Ephemeral);
pending_case!(durable_rpc_compute_quota_prepaid, Compute, Durable);
pending_case!(ephemeral_rpc_compute_quota_prepaid, Compute, Ephemeral);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(durable_rpc_managed_xfs_storage_quota, Storage, Durable);
    pending_case!(ephemeral_rpc_managed_xfs_storage_quota, Storage, Ephemeral);
}

#[test]
#[timeout("2m")]
async fn durable_rpc_result_before_quota_stop_and_completed_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_rpc(
        last_unique_id,
        deps,
        fixture,
        Resource::Memory,
        AgentMode::Durable,
        true,
    )
    .await
}

async fn pending_rpc(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
    completion_first: bool,
) -> anyhow::Result<()> {
    pending_rpc_scenario(
        last_unique_id,
        deps,
        fixture,
        resource,
        mode,
        refund_ordering::Scenario::Quota { completion_first },
    )
    .await
}

/// A caller whose RPC to a durable target waits for an open promise of the target while a
/// monthly quota stop, or an explicit caller interrupt after the target's refund, arrives.
struct PendingRpc {
    quota: QuotaHarness,
    scenario: refund_ordering::Scenario,
    completion_first: bool,
    held_growth: bool,
    caller_user_stop: bool,
    hold_target_acceptance: bool,
    dispatches: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
    component: ComponentDto,
    target_name: &'static str,
    target_name_id: ParsedAgentKey,
    target_id: OwnedAgentId,
    target: Arc<Worker<WorkerContext>>,
    target_invocations: usize,
    target_growth: Option<AgentInitializationEnqueueGateHandle>,
    _target_usage: Arc<dyn ResourceUsageFlusher>,
    target_flushes: mpsc::UnboundedReceiver<u64>,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    caller: QuotaTarget,
    caller_invocations: usize,
    caller_growth: Option<AgentInitializationEnqueueGateHandle>,
    stored_key: InvocationId,
    _caller_usage: Arc<dyn ResourceUsageFlusher>,
    caller_flushes: mpsc::UnboundedReceiver<u64>,
    promise: PromiseId,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    caller_waiter_joined: bool,
    refreshes: Vec<JoinHandle<()>>,
}

/// The committed caller RPC Start and the target's accepted invocation with its open promise
/// wait.
struct PendingCall {
    original: history::Call,
    target_wait: OplogIndex,
    target_key: InvocationId,
}

/// The caller's capacity and the open promise while the RPC is pending.
struct OpenWindow {
    initial: MonthlyCapacity,
    account: Arc<AtomicResourceEntry>,
    promises: Arc<dyn PromiseService>,
    pending: PromiseHandle,
    growth_entries: Option<(OplogEntry, OplogEntry)>,
}

async fn pending_rpc_scenario(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
    scenario: refund_ordering::Scenario,
) -> anyhow::Result<()> {
    let completion_first = match scenario {
        refund_ordering::Scenario::Quota { completion_first } => completion_first,
        _ => false,
    };
    let held_growth = !matches!(scenario, refund_ordering::Scenario::Quota { .. });
    let caller_user_stop = scenario == refund_ordering::Scenario::RefundBeforeCaller;
    let hold_target_acceptance = resource == Resource::Compute && !held_growth && !completion_first;
    if held_growth {
        ensure!(resource == Resource::Compute && mode == AgentMode::Durable);
        ensure!(!completion_first);
    }
    let mut policy = resource.policy();
    // Both the caller and its durable target need a real prepaid reservation.
    if resource == Resource::Compute {
        policy.available_fuel = 2 * FUEL_BUDGET;
    }
    let dispatches = Arc::new(Mutex::new(Vec::new()));
    let quota = QuotaSetup::managed(resource)
        .policy(policy)
        .configure(|config| {
            // Neither caller RPC nor target promise may voluntarily suspend during the test.
            config.suspend.rpc_suspend_after = VOLUNTARY_SUSPEND_DELAY;
            config.suspend.wait_suspend_grace = VOLUNTARY_SUSPEND_DELAY;
        })
        .overrides(TestExecutorOverrides {
            wrap_rpc: Some(
                Arc::new(RecordingRpc::new("inc_after_promise", dispatches.clone())).wrap_rpc(),
            ),
            ..Default::default()
        })
        .start(deps, last_unique_id)
        .await?;
    let executor = &quota.executor;
    let context = &quota.context;
    let component = quota.store(fixture).await?;
    let target_name = "monthly-rpc-target";
    let target_name_id = agent_key!("RpcBlockingCounter", target_name);
    let expected_target_id =
        crate::agent::keyed_agent_id(component.environment_id, &target_name_id).agent_id;
    let target_growth = if held_growth || hold_target_acceptance {
        Some(
            executor
                .gate_next_memory_growth_append(&expected_target_id)
                .await,
        )
    } else {
        None
    };
    let target_id = executor
        .start_agent(&component.id, target_name_id.clone())
        .await?;
    ensure!(target_id.agent_id == expected_target_id);
    let target = executor
        .production_active_agent(&target_id.clone())
        .await
        .unwrap()
        .primary();
    let promise = executor
        .invoke_and_await_agent(&component, &target_name_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    // The core initializer grows the memory while the component is instantiated, which is not a
    // lifecycle-actor job, so an invocation grows it for the gate.
    let target_invocations = if target_growth.is_some() {
        executor
            .invoke_and_await_agent(&component, &target_name_id, "grow_memory", data_value!())
            .await?;
        4
    } else {
        3
    };
    executor
        .wait_for_status(&target_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    let (target_usage, target_flushes) = refund_ordering::observe_usage(&target);
    if resource == Resource::Compute {
        quota.limits.run_batch_for_test().await;
    }
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("CancelTester", "monthly-rpc-caller")
    } else {
        agent_key!("EphemeralRpcCaller", "monthly-rpc-caller")
    };
    let key = IdempotencyKey::fresh();
    let id = invocation_agent_id(
        executor,
        component.environment_id,
        &name,
        durable,
        &key,
        METHOD,
    );
    let owned = OwnedAgentId::new(context.default_environment_id, &id);
    let caller_growth = if held_growth {
        Some(executor.gate_next_memory_growth_append(&id).await)
    } else {
        None
    };
    if held_growth {
        let started = executor.start_agent(&component.id, name.clone()).await?;
        ensure!(started.agent_id == id);
        wait_for_invocation_pair(executor, &id, OplogIndex::INITIAL).await?;
        executor
            .invoke_and_await_agent(&component, &name, "grow_memory", data_value!())
            .await?;
        executor
            .wait_for_status(&owned, AgentStatus::Idle, GATE_TIMEOUT)
            .await?;
    }
    let caller_invocations = if held_growth { 3 } else { 2 };
    let caller = quota
        .suspended_target_with(
            &target,
            owned,
            mode,
            invocation_create_intent(executor, component.id, &name, durable, &key, METHOD),
        )
        .await?;
    let stored_key = executor.external_invocation_key(&id, &key, METHOD).await?;
    let (caller_usage, caller_flushes) = refund_ordering::observe_usage(&caller.worker);
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        let promise = promise.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    METHOD,
                    data_value!(target_name, promise),
                )
                .await
        }
    });
    let mut scenario = PendingRpc {
        quota,
        scenario,
        completion_first,
        held_growth,
        caller_user_stop,
        hold_target_acceptance,
        dispatches,
        component,
        target_name,
        target_name_id,
        target_id,
        target,
        target_invocations,
        target_growth,
        _target_usage: target_usage,
        target_flushes,
        name,
        key,
        caller,
        caller_invocations,
        caller_growth,
        stored_key,
        _caller_usage: caller_usage,
        caller_flushes,
        promise,
        invocation,
        caller_waiter_joined: false,
        refreshes: Vec::new(),
    };
    let result = scenario.run().await;
    let PendingRpc {
        quota,
        scenario,
        caller_user_stop,
        completion_first,
        target_id,
        target,
        mut target_growth,
        _target_usage,
        caller,
        mut caller_growth,
        _caller_usage,
        mut invocation,
        caller_waiter_joined,
        refreshes,
        ..
    } = scenario;
    let executor = &quota.executor;
    let worker = &caller.worker;
    let id = &caller.id;
    drop(caller_growth.take());
    drop(target_growth.take());
    let outcome = if scenario == refund_ordering::Scenario::CheckpointOnly
        || (caller_user_stop && result.is_err())
    {
        let mut cleanup_errors = Vec::new();
        if let Err(error) =
            refund_ordering::cleanup(executor, [worker, &target], [id, &target_id.agent_id]).await
        {
            cleanup_errors.push(format!("{error:#}"));
        }
        for mut refresh in refreshes {
            match tokio::time::timeout(CLEANUP_TIMEOUT, &mut refresh).await {
                Ok(Ok(())) => {}
                other => cleanup_errors.push(format!("applied policy refresh join: {other:?}")),
            }
        }
        if !caller_waiter_joined {
            match tokio::time::timeout(CLEANUP_TIMEOUT, &mut invocation).await {
                Ok(Ok(Err(_))) => {} // Ordinary cleanup interrupted this still-pending response waiter.
                Ok(Ok(Ok(_))) => cleanup_errors
                    .push("the pending RPC completed during stop-only cleanup".to_owned()),
                Ok(Err(error)) => {
                    cleanup_errors.push(format!("RPC response waiter panicked: {error}"))
                }
                Err(error) => {
                    // Only the response waiter, after both real Worker cleanup attempts above.
                    invocation.abort();
                    match tokio::time::timeout(CLEANUP_TIMEOUT, &mut invocation).await {
                        Ok(Err(join)) if join.is_cancelled() => {}
                        other => cleanup_errors
                            .push(format!("RPC response waiter abort join: {other:?}")),
                    }
                    cleanup_errors.push(format!("RPC response waiter join: {error}"));
                }
            }
        }
        match (result, cleanup_errors.is_empty()) {
            (Ok(()), true) => Ok(()),
            (Err(error), true) => Err(error),
            (Ok(()), false) => Err(anyhow!("cleanup: {}", cleanup_errors.join("; "))),
            (Err(error), false) => {
                Err(anyhow!("{error:#}; cleanup: {}", cleanup_errors.join("; ")))
            }
        }
    } else {
        cleanup_after_failure(
            executor,
            &result,
            resource,
            mode,
            completion_first,
            [(id, worker), (&target_id.agent_id, &target)],
            &mut invocation,
        )
        .await;
        result
    };
    drop((invocation, caller, _caller_usage, target, _target_usage));
    drop(quota);
    outcome
}

/// The cleanup after a failed phase of a quota case: interrupts both agents, joins their stops
/// and waits for the caller's response waiter, each for at most `CLEANUP_TIMEOUT`.
async fn cleanup_after_failure(
    executor: &TestWorkerExecutor,
    result: &anyhow::Result<()>,
    resource: Resource,
    mode: AgentMode,
    completion_first: bool,
    agents: [(&AgentId, &Arc<Worker<WorkerContext>>); 2],
    invocation: &mut JoinHandle<anyhow::Result<AgentResult>>,
) {
    if let Err(error) = result {
        eprintln!(
            "RPC case failed before test cleanup: resource={resource:?}, mode={mode:?}, completion_first={completion_first}: {error:#}"
        );
        for (id, worker) in agents {
            let _ = tokio::time::timeout(
                CLEANUP_TIMEOUT,
                executor.interrupt(&OwnedAgentId::new(
                    executor.context.default_environment_id,
                    id,
                )),
            )
            .await;
            let _ =
                tokio::time::timeout(CLEANUP_TIMEOUT, worker.join_accepted_stops_for_test()).await;
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, worker.retained_cleanup_for_test()).await;
        }
        if !invocation.is_finished()
            && tokio::time::timeout(CLEANUP_TIMEOUT, &mut *invocation)
                .await
                .is_err()
        {
            // Only the test response waiter, never the Worker or its cleanup.
            invocation.abort();
            let _ = invocation.await;
        }
    }
}

impl PendingRpc {
    async fn run(&mut self) -> anyhow::Result<()> {
        let call = self.reach_pending_rpc().await?;
        let window = self.observe_open_window(&call).await?;
        if self.scenario == refund_ordering::Scenario::CheckpointOnly {
            return self.release_checkpoints(&window).await;
        }
        let release = self.complete_before_stop(&call, &window).await?;
        self.stop_caller(&call, &window, release).await?;
        let user_interrupt_index = self.check_stopped_caller(&call).await?;
        self.settle_account_and_target(&call, &window).await?;
        if self.caller.durable() {
            self.recover_durable(&call, user_interrupt_index).await
        } else {
            self.check_ephemeral_failure(&call).await
        }
    }

    /// Runs the caller until its RPC Start is committed and the target accepted the RPC
    /// invocation with its promise wait open.
    async fn reach_pending_rpc(&self) -> anyhow::Result<PendingCall> {
        let executor = &self.quota.executor;
        let id = &self.caller.id;
        let owned = &self.caller.owned;
        let target_id = &self.target_id;
        let stored_key = &self.stored_key;
        let invocation = &self.invocation;
        let caller_invocations = self.caller_invocations;
        let target_invocations = self.target_invocations;
        spin_until(RPC_CALL_TIMEOUT, "committed accepted pending RPC", move || async move {
            executor.commit_oplog(id).await?;
            executor.commit_oplog(&target_id.agent_id).await?;
            let caller_entries = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
            let target_entries = executor.get_oplog(target_id, OplogIndex::INITIAL).await?;
            if let Some(call) = history::caller(&caller_entries, stored_key, &target_id.agent_id, false, 0)? {
                let target_key = executor.finalized_invocation_key(&target_id.agent_id, &golem_common::model::InvocationRequestKey::Internal(call.target_key.clone()), "inc_after_promise").await?;
                if let Some(wait) = history::target(&target_entries, &target_key, false)? {
                    ensure!(count_agent_invocation_pair_since(&caller_entries, OplogIndex::INITIAL) == (caller_invocations, caller_invocations - 1));
                    ensure!(count_agent_invocation_pair_since(&target_entries, OplogIndex::INITIAL) == (target_invocations, target_invocations - 1));
                    info!(?call, ?wait, ?caller_entries, ?target_entries, "Committed caller RPC Start and target accepted invocation with open promise result");
                    return Ok(Ok(PendingCall { original: call, target_wait: wait, target_key }));
                }
            }
            ensure!(!invocation.is_finished(), "caller returned before target accepted pending result: {caller_entries:?} {target_entries:?}");
            Ok(Err("no accepted pending RPC yet".to_string()))
        }).await
    }

    /// The caller's capacity is healthy, the promise is open and the RPC was dispatched once.
    /// With held growth, both GrowMemory appends are withheld while the RPC is unfinished.
    async fn observe_open_window(&mut self, call: &PendingCall) -> anyhow::Result<OpenWindow> {
        let quota = &self.quota;
        let worker = &self.caller.worker;
        let target = &self.target;
        let mode = self.caller.mode;
        let initial = worker
            .owner_runtime_resources()
            .with_monthly_capacity(mode, |capacity| capacity);
        if self.caller_user_stop {
            refund_ordering::usage_flushes(&mut self.caller_flushes, initial.policy_revision, 1)
                .await?;
        }
        let account = quota
            .limits
            .initialize_account(quota.context.account_id)
            .await?;
        ensure!(initial.exhaustion.is_none());
        ensure!(worker.is_loaded().await && !self.invocation.is_finished());
        let promises = worker.all().promise_service();
        let pending = promises
            .poll(quota.context.default_environment_id, self.promise.clone())
            .await?;
        ensure!(!pending.is_ready().await && pending.get().await.is_none());
        {
            let dispatches = self.dispatches.lock().unwrap();
            ensure!(
                dispatches.as_slice() == [Some(call.original.target_key.clone())],
                "{dispatches:?}"
            );
        }
        let mut growth_entries = None;
        if self.held_growth {
            let caller_growth = &mut self.caller_growth;
            let target_growth = &mut self.target_growth;
            let (caller_entry, target_entry) = within(
                RPC_CALL_TIMEOUT,
                "the grow_memory invocations did not produce both real GrowMemory predecessors",
                async {
                    caller_growth.as_mut().unwrap().entered().await;
                    target_growth.as_mut().unwrap().entered().await;
                    Ok::<_, anyhow::Error>((
                        caller_growth.as_ref().unwrap().entry(),
                        target_growth.as_ref().unwrap().entry(),
                    ))
                },
            )
            .await??;
            for entry in [&caller_entry, &target_entry] {
                ensure!(
                    matches!(entry, OplogEntry::GrowMemory { delta, .. } if *delta > 0),
                    "not a real positive memory-growth append: {entry:?}"
                );
            }
            refund_ordering::entry_count(worker, &caller_entry, 0).await?;
            refund_ordering::entry_count(target, &target_entry, 0).await?;
            growth_entries = Some((caller_entry.clone(), target_entry.clone()));
            // The recorded RPC Starts coexist with both intercepted appends.
            ensure!(worker.is_loaded().await && target.is_loaded().await);
            let target_initial = target
                .owner_runtime_resources()
                .with_monthly_capacity(AgentMode::Durable, |capacity| capacity);
            if self.caller_user_stop {
                refund_ordering::usage_flushes(
                    &mut self.target_flushes,
                    target_initial.policy_revision,
                    1,
                )
                .await?;
            }
            ensure!(target_initial.exhaustion.is_none());
            ensure!(target_initial.fuel_generation == initial.fuel_generation);
            info!(
                ?caller_entry,
                ?target_entry,
                ?initial,
                ?target_initial,
                "Both GrowMemory appends remain withheld while the original RPC is unfinished"
            );
        }
        Ok(OpenWindow {
            initial,
            account,
            promises,
            pending,
            growth_entries,
        })
    }

    /// Releases both withheld GrowMemory appends; the RPC stays unfinished.
    async fn release_checkpoints(&mut self, window: &OpenWindow) -> anyhow::Result<()> {
        drop(self.caller_growth.take());
        drop(self.target_growth.take());
        let (caller_entry, target_entry) = window.growth_entries.as_ref().unwrap();
        refund_ordering::entry_count(&self.caller.worker, caller_entry, 1).await?;
        refund_ordering::entry_count(&self.target, target_entry, 1).await?;
        ensure!(!window.pending.is_ready().await && window.pending.get().await.is_none());
        ensure!(!self.invocation.is_finished());
        Ok(())
    }

    /// With `completion_first`, completes the promise and holds the caller's invocation
    /// outcome append after the RPC End and the target Finished are recorded. Returns the
    /// release of that append.
    async fn complete_before_stop(
        &self,
        call: &PendingCall,
        window: &OpenWindow,
    ) -> anyhow::Result<Option<oneshot::Sender<bool>>> {
        if !self.completion_first {
            return Ok(None);
        }
        let executor = &self.quota.executor;
        let id = &self.caller.id;
        let target_id = &self.target_id;
        let (selected, release) = executor.gate_next_invocation_outcome_append(id).await;
        ensure!(
            window
                .promises
                .complete(
                    self.quota.context.default_environment_id,
                    self.promise.clone(),
                    vec![]
                )
                .await?
        );
        within(GATE_TIMEOUT, "caller invocation outcome append", selected).await??;
        executor.commit_oplog(id).await?;
        executor.commit_oplog(&target_id.agent_id).await?;
        ensure!(
            history::caller(
                &executor
                    .get_oplog(&self.caller.owned, OplogIndex::INITIAL)
                    .await?,
                &self.stored_key,
                &target_id.agent_id,
                true,
                0
            )? == Some(call.original.clone())
        );
        ensure!(
            history::target(
                &executor.get_oplog(target_id, OplogIndex::INITIAL).await?,
                &call.target_key,
                true
            )? == Some(call.target_wait)
        );
        Ok(Some(release))
    }

    /// Exhausts the quota, or with `caller_user_stop` first stops the target and then
    /// interrupts the caller, and joins the caller's physical stop within `STOP_BOUND`.
    async fn stop_caller(
        &mut self,
        call: &PendingCall,
        window: &OpenWindow,
        release_result: Option<oneshot::Sender<bool>>,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let executor = &quota.executor;
        let limits = &quota.limits;
        let registry = &quota.registry;
        let context = &quota.context;
        let policy = &quota.policy;
        let resource = quota.resource;
        let worker = &self.caller.worker;
        let owned = &self.caller.owned;
        let mode = self.caller.mode;
        let durable = self.caller.durable();
        let target = &self.target;
        let target_id = &self.target_id;
        let completion_first = self.completion_first;
        let caller_user_stop = self.caller_user_stop;
        let hold_target_acceptance = self.hold_target_acceptance;
        let target_invocations = self.target_invocations;
        let invocation = &self.invocation;
        let target_growth = &mut self.target_growth;
        let caller_growth = &mut self.caller_growth;
        let refreshes = &mut self.refreshes;
        let caller_flushes = &mut self.caller_flushes;
        let target_flushes = &mut self.target_flushes;
        let OpenWindow {
            initial,
            account,
            pending,
            growth_entries,
            ..
        } = window;
        let initial = *initial;
        let mut raw = worker.raw_interrupt_for_test();
        if hold_target_acceptance {
            // Invocation exit refunds unused fuel before its result append. Hold the real
            // GrowMemory append of the target's grow_memory invocation instead, so its lifecycle
            // actor cannot accept a quota stop and refund that reservation before caller
            // acceptance.
            let growth = target_growth.as_mut().unwrap();
            within(
                RPC_CALL_TIMEOUT,
                "the target's GrowMemory append",
                growth.entered(),
            )
            .await?;
            ensure!(matches!(growth.entry(), OplogEntry::GrowMemory { delta, .. } if delta > 0));
            refund_ordering::entry_count(target, &growth.entry(), 0).await?;
        }
        if resource == Resource::Memory {
            // Settle live byte-time under the healthy policy before publishing exhaustion.
            limits.run_batch_for_test().await;
        }
        let stop_started = Instant::now();
        within(STOP_BOUND, "RPC monthly stop exceeded 8s physical cleanup bound", async {
            if resource == Resource::Compute {
                ensure!(initial.fuel_generation.is_some() && !account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation));
                ensure!(account.monthly_capacity_is_exhausted_for_test(mode), "two real Stores must prepay the remaining account fuel");
                ensure!(!invocation.is_finished());
            }
            if resource == Resource::Storage {
                allocate_storage_with_billing_refresh(owned, limits, registry, policy, durable).await?;
            }
            let mut exhausted = policy.clone();
            match resource {
                Resource::Memory => exhausted.available_memory_gb_seconds = 0,
                Resource::Compute => exhausted.available_fuel = 0,
                Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
                Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
            }
            registry.set_policy(exhausted);
            let refresh = Some(if resource == Resource::Compute && !caller_user_stop {
                let refresh = tokio::spawn({
                    let limits = limits.clone();
                    async move { limits.run_batch_for_test().await }
                });
                while !refresh.is_finished() { tokio::task::yield_now().await; }
                refresh
            } else {
                applied_refresh(limits, registry, context.account_id).await?
            });
            if let Some(refresh) = refresh { refreshes.push(refresh); }
            if caller_user_stop {
                let expected_revision = initial.policy_revision + 1;
                // The real usage dependency observes the applied revision, not monitor ordering.
                refund_ordering::usage_flushes(caller_flushes, expected_revision, 1).await?;
                refund_ordering::usage_flushes(target_flushes, expected_revision, 1).await?;
                let mut target_raw = target.raw_interrupt_for_test();
                drop(target_growth.take());
                let signal = within(STEP_TIMEOUT, "target suspend signal", target_raw.recv()).await??;
                ensure!(matches!(signal, InterruptKind::Suspend(_)));
                ensure!(target.selected_owner_failure_for_test().await == Some(ToolOwnerFailureMetadata::Lifecycle));
                refund_ordering::physical_cleanup(target).await?;
                refund_ordering::compute_suspension(target).await?;
                let target_stopped = executor.get_oplog(target_id, OplogIndex::INITIAL).await?;
                ensure!(count_agent_invocation_pair_since(&target_stopped, OplogIndex::INITIAL) == (target_invocations, target_invocations - 1));
                ensure!(history::target(&target_stopped, &call.target_key, false)? == Some(call.target_wait));
                let (caller_entry, target_entry) = growth_entries.as_ref().unwrap();
                refund_ordering::entry_count(target, target_entry, 1).await?;
                refund_ordering::entry_count(worker, caller_entry, 0).await?;
                limits.release_registry_reply().await;
                ensure!(!account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation), "target refund must restore caller fuel capacity");
                ensure!(worker.is_loaded().await && !invocation.is_finished());
                ensure!(!pending.is_ready().await && pending.get().await.is_none());
                ensure!(worker.selected_owner_failure_for_test().await.is_none());
                ensure!(matches!(raw.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
                drop(caller_growth.take());
                refund_ordering::entry_count(worker, caller_entry, 1).await?;
                ensure!(worker.selected_owner_failure_for_test().await.is_none());
                ensure!(matches!(raw.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
                ensure!(worker.is_loaded().await && !invocation.is_finished());
                let kind = InterruptKind::Interrupt(Timestamp::now_utc());
                let mut receipt = worker.set_interrupting(kind).await?.context("explicit caller Interrupt was not accepted")?;
                // The separate request has one fixed cause. It is not a compute stop.
                let observed = raw.recv().await?;
                ensure!(observed == kind);
                ensure!(worker.selected_owner_failure_for_test().await == Some(ToolOwnerFailureMetadata::Lifecycle));
                receipt.recv().await?;
            } else {
                if let Some(release) = release_result {
                    // The RPC End and target Finished preceded exhaustion. This checks result
                    // survival, not the relative publication order of signal and notification.
                    while worker.selected_owner_failure_for_test().await.is_none() { tokio::task::yield_now().await; }
                    release.send(false).unwrap();
                }
                let signal = raw.recv().await?;
                ensure!(matches!(signal, InterruptKind::Suspend(_)));
                ensure!(worker.selected_owner_failure_for_test().await == Some(ToolOwnerFailureMetadata::Lifecycle));
            };
            while worker.is_loaded().await { tokio::task::yield_now().await; }
            worker.join_accepted_stops_for_test().await?;
            worker.retained_cleanup_for_test().await?;
            if hold_target_acceptance {
                // Caller refund restores capacity before this target can validate a queued
                // proposal. Keep its still-pending invocation live, rather than require both
                // monitors to stop an account that is no longer exhausted.
                ensure!(!account.prepaid_fuel_is_exhausted(AgentMode::Durable, initial.fuel_generation));
                let target_entry = target_growth.as_ref().unwrap().entry();
                drop(target_growth.take());
                refund_ordering::entry_count(target, &target_entry, 1).await?;
                ensure!(target.is_loaded().await);
            }
            // Full refresh also waits for the live target's filesystem-limit reply. Join it
            // after target completion, not as part of the caller's physical stop bound.
            if !completion_first { ensure!(!pending.is_ready().await && pending.get().await.is_none()); }
            if resource == Resource::Storage {
                ensure!(!account.monthly_capacity_is_exhausted_for_test(if durable { AgentMode::Ephemeral } else { AgentMode::Durable }));
            }
            info!(?resource, ?mode, completion_first, caller_user_stop, stop_elapsed = ?stop_started.elapsed(), "RPC stop retired caller");
            Ok::<_, anyhow::Error>(())
        }).await??;
        Ok(())
    }

    /// The stopped caller keeps its RPC Start, records the stop's lifecycle entries and no
    /// other, and dispatched the RPC once. Returns the index of an explicit user Interrupt.
    async fn check_stopped_caller(
        &mut self,
        call: &PendingCall,
    ) -> anyhow::Result<Option<OplogIndex>> {
        let executor = &self.quota.executor;
        let resource = self.quota.resource;
        let worker = &self.caller.worker;
        let completion_first = self.completion_first;
        let caller_user_stop = self.caller_user_stop;
        if completion_first {
            ensure!(
                within(
                    STEP_TIMEOUT,
                    "completed caller invocation",
                    &mut self.invocation
                )
                .await???
                .into_typed::<u64>()?
                    == 7
            );
        }
        let stopped = executor
            .get_oplog(&self.caller.owned, OplogIndex::INITIAL)
            .await?;
        ensure!(
            history::caller(
                &stopped,
                &self.stored_key,
                &self.target_id.agent_id,
                completion_first,
                usize::from(completion_first)
            )? == Some(call.original.clone())
        );
        let entries = raw_history(worker.as_ref()).await?.entries;
        let mut errors = Vec::new();
        let mut suspends = 0;
        let mut interrupts = 0;
        for entry in entries.values() {
            match entry {
                OplogEntry::Error {
                    error,
                    kind,
                    entity_parent_start_index,
                    ..
                } => {
                    ensure!(
                        *kind == OplogErrorKind::Invocation && entity_parent_start_index.is_none()
                    );
                    errors.push(error);
                }
                OplogEntry::Suspend { .. } => suspends += 1,
                OplogEntry::Interrupted { .. } if caller_user_stop => interrupts += 1,
                OplogEntry::Interrupted { .. } | OplogEntry::Exited { .. } => {
                    bail!("wrong lifecycle terminal: {entry:?}")
                }
                _ => {}
            }
        }
        if self.caller.durable() {
            ensure!(errors.is_empty());
            if caller_user_stop {
                ensure!(suspends == 0 && interrupts == 1);
                let interrupted = within(
                    STEP_TIMEOUT,
                    "interrupted caller waiter",
                    &mut self.invocation,
                )
                .await??;
                self.caller_waiter_joined = true;
                ensure!(
                    interrupted.is_err(),
                    "the explicitly interrupted caller waiter must report its Interrupt"
                );
            } else if !completion_first {
                ensure!(suspends == 1 && !self.invocation.is_finished());
            }
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            ensure!(
                within(
                    STEP_TIMEOUT,
                    "ephemeral caller failure",
                    &mut self.invocation
                )
                .await??
                .is_err()
            );
        }
        if caller_user_stop {
            ensure!(
                stopped.count_of(|entry| matches!(entry, PublicOplogEntry::Interrupted(_))) == 1
            );
            Ok(stopped.first_index_of(|entry| matches!(entry, PublicOplogEntry::Interrupted(_))))
        } else {
            Ok(None)
        }
    }

    /// The target keeps its pending promise wait, the account is charged and refunded, the
    /// quota is granted again, and the completed promise lets the target finish its logical
    /// increment exactly once.
    async fn settle_account_and_target(
        &mut self,
        call: &PendingCall,
        window: &OpenWindow,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let executor = &quota.executor;
        let limits = &quota.limits;
        let registry = &quota.registry;
        let context = &quota.context;
        let resource = quota.resource;
        let worker = &self.caller.worker;
        let owned = &self.caller.owned;
        let durable = self.caller.durable();
        let target = &self.target;
        let target_id = &self.target_id;
        let completion_first = self.completion_first;
        let hold_target_acceptance = self.hold_target_acceptance;
        let initial = window.initial;
        ensure!(
            self.dispatches.lock().unwrap().as_slice() == [Some(call.original.target_key.clone())]
        );
        if !completion_first {
            ensure!(
                history::target(
                    &executor.committed_oplog(target_id).await?,
                    &call.target_key,
                    false
                )? == Some(call.target_wait)
            );
        }
        tokio::time::sleep(UNLOAD_SETTLE).await;
        ensure!(!worker.is_loaded().await);
        if resource == Resource::Storage {
            assert_storage_deleted(owned)?;
        }
        if resource == Resource::Compute && !hold_target_acceptance {
            within(
                STEP_TIMEOUT,
                "target compute window closure before account-wide refund assertion",
                async {
                    while target.is_loaded().await {
                        tokio::task::yield_now().await;
                    }
                    target.join_accepted_stops_for_test().await?;
                    target.retained_cleanup_for_test().await
                },
            )
            .await??;
        }
        let mut grant = quota.policy.clone();
        if resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
            grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        }
        registry.set_policy(grant);
        // Applied policy is observable before filesystem-limit callbacks finish. A live
        // target can retain that callback until its pending promise returns.
        self.refreshes
            .push(applied_refresh(limits, registry, context.account_id).await?);
        info!(updates = ?registry.applied_updates(), "RPC account settlement");
        let updates = registry.applied_updates();
        if resource == Resource::Compute && !hold_target_acceptance {
            let fuel: i128 = updates
                .iter()
                .map(|update| i128::from(update.fuel_delta))
                .sum();
            ensure!(
                fuel > 0 && fuel < i128::from(2 * FUEL_BUDGET),
                "two-Store prepaid account must return unused fuel: {updates:?}"
            );
            ensure!(updates.iter().any(|update| update.fuel_delta < 0));
            ensure!(
                updates
                    .iter()
                    .all(|update| update.memory_gb_seconds_delta == 0
                        && update.memory_byte_nanoseconds_remainder == 0
                        && update.durable_storage_byte_seconds_delta == 0
                        && update.durable_storage_byte_nanoseconds_remainder == 0
                        && update.ephemeral_storage_byte_seconds_delta == 0
                        && update.ephemeral_storage_byte_nanoseconds_remainder == 0)
            );
        } else if resource != Resource::Compute {
            check_accounting(
                &updates,
                resource,
                durable,
                initial.policy_revision + u64::from(resource == Resource::Storage),
                initial.period,
            )?;
        }
        if !completion_first {
            ensure!(
                window
                    .promises
                    .complete(context.default_environment_id, self.promise.clone(), vec![])
                    .await?
            );
        }
        // A target continuation and a caller continuation are independent. Completion of
        // the target promise wakes the target, while caller demand repairs its RPC Start.
        let target_value = within(
            RPC_CALL_TIMEOUT,
            "target get_value",
            executor.invoke_and_await_agent(
                &self.component,
                &self.target_name_id,
                "get_value",
                data_value!(),
            ),
        )
        .await??
        .into_typed::<u64>()?;
        ensure!(
            target_value == 7,
            "exactly one target logical increment, independent of caller return"
        );
        if hold_target_acceptance {
            // Preserve two-Store physical settlement and exact refund assertions. This target
            // completed normally after caller refund, so use its ordinary idle eviction.
            within(
                STEP_TIMEOUT,
                "target compute window closure after normal completion",
                async {
                    // `stop_if_idle` also refuses for pending invocations, active entity bodies and a
                    // stopping instance, so an eviction class does not prove the first call succeeds.
                    while target.is_loaded().await && !target.stop_if_idle().await {
                        tokio::task::yield_now().await;
                    }
                    while target.is_loaded().await {
                        tokio::task::yield_now().await;
                    }
                    target.join_accepted_stops_for_test().await?;
                    target.retained_cleanup_for_test().await?;
                    Ok::<_, anyhow::Error>(())
                },
            )
            .await??;
            limits.run_batch_for_test().await;
            let updates = registry.applied_updates();
            let fuel: i128 = updates
                .iter()
                .map(|update| i128::from(update.fuel_delta))
                .sum();
            ensure!(
                fuel > 0 && fuel < i128::from(2 * FUEL_BUDGET),
                "two-Store prepaid account must return unused fuel: {updates:?}"
            );
            ensure!(updates.iter().any(|update| update.fuel_delta < 0));
            ensure!(
                updates
                    .iter()
                    .all(|update| update.memory_gb_seconds_delta == 0
                        && update.memory_byte_nanoseconds_remainder == 0
                        && update.durable_storage_byte_seconds_delta == 0
                        && update.durable_storage_byte_nanoseconds_remainder == 0
                        && update.ephemeral_storage_byte_seconds_delta == 0
                        && update.ephemeral_storage_byte_nanoseconds_remainder == 0)
            );
        }
        ensure!(!self.refreshes.is_empty(), "applied grant refresh missing");
        for refresh in self.refreshes.drain(..) {
            within(
                STEP_TIMEOUT,
                "join applied policy refresh after target completion",
                refresh,
            )
            .await??;
        }
        let target_entries = executor.get_oplog(target_id, OplogIndex::INITIAL).await?;
        ensure!(
            history::target(&target_entries, &call.target_key, true)? == Some(call.target_wait)
        );
        history::settled(&target_entries)?;
        Ok(())
    }

    /// The durable caller repairs its one RPC Start and returns the target's value once; a
    /// completed replay dispatches only the fresh invocation's logical increment.
    async fn recover_durable(
        &mut self,
        call: &PendingCall,
        user_interrupt_index: Option<OplogIndex>,
    ) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let worker = &self.caller.worker;
        let owned = &self.caller.owned;
        let id = &self.caller.id;
        let target_id = &self.target_id;
        let component = &self.component;
        let name = &self.name;
        let target_name = self.target_name;
        let original = &call.original;
        let completion_first = self.completion_first;
        let caller_user_stop = self.caller_user_stop;
        if !completion_first {
            if caller_user_stop {
                executor.resume(owned, false).await?;
            }
            let resumed = within(
                RPC_CALL_TIMEOUT,
                "same-key caller continuation",
                executor.invoke_and_await_agent_with_key(
                    component,
                    name,
                    &self.key,
                    METHOD,
                    data_value!(target_name, self.promise.clone()),
                ),
            )
            .await??;
            ensure!(resumed.into_typed::<u64>()? == 7);
            if !caller_user_stop {
                ensure!(
                    within(
                        STEP_TIMEOUT,
                        "retained caller invocation",
                        &mut self.invocation
                    )
                    .await???
                    .into_typed::<u64>()?
                        == 7
                );
            }
        }
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::caller(&recovered, &self.stored_key, &target_id.agent_id, true, 1)?
                == Some(original.clone())
        );
        if let Some(index) = user_interrupt_index {
            history::settled_after_user_interrupt(&recovered, index)?;
        } else {
            history::settled(&recovered)?;
        }
        let attempts_before = self.dispatches.lock().unwrap().clone();
        ensure!(
            attempts_before
                .iter()
                .all(|key| key.as_ref() == Some(&original.target_key))
        );
        ensure!(
            attempts_before.len() == if completion_first { 1 } else { 2 },
            "{attempts_before:?}"
        );
        within(
            STEP_TIMEOUT,
            "idle unload before completed RPC replay",
            async {
                while worker.is_loaded().await && !worker.stop_if_idle().await {
                    tokio::task::yield_now().await;
                }
                while worker.is_loaded().await {
                    tokio::task::yield_now().await;
                }
                worker.join_accepted_stops_for_test().await?;
                worker.retained_cleanup_for_test().await
            },
        )
        .await??;
        let fresh_key = IdempotencyKey::fresh();
        let fresh = within(
            RPC_CALL_TIMEOUT,
            "fresh caller invocation",
            executor.invoke_and_await_agent_with_key(
                component,
                name,
                &fresh_key,
                METHOD,
                data_value!(target_name, self.promise.clone()),
            ),
        )
        .await??;
        ensure!(fresh.into_typed::<u64>()? == 14);
        let after = self.dispatches.lock().unwrap().clone();
        ensure!(
            after.len() == attempts_before.len() + 1
                && after[..attempts_before.len()] == attempts_before
        );
        let fresh_target_key = after.last().unwrap().as_ref().context("fresh RPC key")?;
        ensure!(fresh_target_key != &original.target_key);
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        history::invocation(&replayed, &self.stored_key, METHOD, 1)?;
        let stored_fresh_key = executor
            .external_invocation_key(id, &fresh_key, METHOD)
            .await?;
        history::invocation(&replayed, &stored_fresh_key, METHOD, 1)?;
        history::terminal(&replayed, original.start, true, 1)?;
        if let Some(index) = user_interrupt_index {
            history::settled_after_user_interrupt(&replayed, index)?;
        } else {
            history::settled(&replayed)?;
        }
        let value = executor
            .invoke_and_await_agent(component, &self.target_name_id, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?;
        ensure!(
            value == 14,
            "completed history must not repeat its target increment"
        );
        let target_entries = executor.get_oplog(target_id, OplogIndex::INITIAL).await?;
        history::invocation(&target_entries, &call.target_key, "inc_after_promise", 1)?;
        let fresh_target_stored_key = executor
            .finalized_invocation_key(
                &target_id.agent_id,
                &golem_common::model::InvocationRequestKey::Internal(fresh_target_key.clone()),
                "inc_after_promise",
            )
            .await?;
        history::invocation(
            &target_entries,
            &fresh_target_stored_key,
            "inc_after_promise",
            1,
        )?;
        history::settled(&target_entries)?;
        info!(
            ?original,
            ?attempts_before,
            ?after,
            value,
            "Caller repaired one RPC Start; completed reconstruction dispatched only the fresh logical increment"
        );
        Ok(())
    }

    /// The terminal ephemeral caller leaves the active-agent cache and stays failed under the
    /// same key; the target keeps working.
    async fn check_ephemeral_failure(&self, call: &PendingCall) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let worker = &self.caller.worker;
        let owned = &self.caller.owned;
        let component = &self.component;
        let target_name = self.target_name;
        spin_until(
            STEP_TIMEOUT,
            "terminal ephemeral caller must leave the active-agent cache",
            move || async move {
                Ok(
                    if worker
                        .active_agents()
                        .try_get_active_agent(owned)
                        .await
                        .is_some()
                    {
                        Err("still in the active-agent cache".to_string())
                    } else {
                        Ok(())
                    },
                )
            },
        )
        .await?;
        ensure!(
            worker.selected_owner_failure_for_test().await
                == Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        ensure!(
            within(
                STEP_TIMEOUT,
                "same-key ephemeral caller retry",
                executor.invoke_and_await_agent_with_key(
                    component,
                    &self.name,
                    &self.key,
                    METHOD,
                    data_value!(target_name, self.promise.clone())
                )
            )
            .await?
            .is_err()
        );
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::caller(
                &failed,
                &self.stored_key,
                &self.target_id.agent_id,
                false,
                0
            )? == Some(call.original.clone())
        );
        ensure!(failed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 1);
        ensure!(!worker.is_loaded().await);
        ensure!(
            worker.selected_owner_failure_for_test().await
                == Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        ensure!(
            self.dispatches.lock().unwrap().as_slice() == [Some(call.original.target_key.clone())]
        );
        executor
            .invoke_and_await_agent(component, &self.target_name_id, "inc_by", data_value!(1u64))
            .await?;
        ensure!(
            executor
                .invoke_and_await_agent(component, &self.target_name_id, "get_value", data_value!())
                .await?
                .into_typed::<u64>()?
                == 8
        );
        Ok(())
    }
}
