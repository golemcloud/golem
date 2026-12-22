// A kept RPC handle is called while its child's generation is cached but retired by a deletion.
// Gated before `CacheRemoved`, the deletion has already completed `DurableStateRemoved`, so the
// pinned call fails as not found. Gated before `DurableStateRemoved`, a running deletion answers
// the refusal an unpinned caller gets. A deletion that fails after stopping the child's state
// actor leaves the generation cached; the call is refused the same way and does not crash the
// caller. A call that pinned the child before the deletion stopped its state actor also fails as
// not found, without a panic, and so does a repeated call whose result read meets the stopped oplog.

use super::*;
use crate::panic_watch::{panics_naming, watch_panics_naming};
use golem_common::base_model::InvocationAncestors;
use golem_common::model::AgentInvocation;
use golem_common::model::agent::{AgentError as ModelAgentError, InvocationFreshnessDisposition};
use golem_common::model::component::ComponentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{AgentError, OplogEntry};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::rpc::Rpc;
use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor::worker::{WorkerDeletionHook, WorkerDeletionStage};
use std::sync::atomic::AtomicBool;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

struct GateBeforeStage {
    target: OwnedAgentId,
    stage: WorkerDeletionStage,
    gated: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait]
impl WorkerDeletionHook for GateBeforeStage {
    async fn before_stage(
        &self,
        owned_agent_id: &OwnedAgentId,
        stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        if owned_agent_id == &self.target
            && stage == self.stage
            && !self.gated.swap(true, Ordering::AcqRel)
        {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
}

struct RaceGate {
    target: Mutex<Option<ComponentId>>,
    target_agent: Mutex<Option<OwnedAgentId>>,
    armed: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

struct GatedMetadata {
    inner: Arc<dyn ComponentService>,
    gate: Arc<RaceGate>,
}

#[async_trait]
impl ComponentService for GatedMetadata {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: ComponentId,
        component_revision: golem_common::model::component::ComponentRevision,
    ) -> Result<
        (
            wasmtime::component::Component,
            golem_service_base::model::component::Component,
        ),
        WorkerExecutorError,
    > {
        self.inner
            .get(engine, component_id, component_revision)
            .await
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<golem_common::model::component::ComponentRevision>,
    ) -> Result<golem_service_base::model::component::Component, WorkerExecutorError> {
        let is_target = *self.gate.target.lock().unwrap() == Some(component_id);
        if is_target && forced_revision.is_some() && self.gate.armed.swap(false, Ordering::AcqRel) {
            self.gate.entered.add_permits(1);
            self.gate.release.acquire().await.unwrap().forget();
        }
        self.inner.get_metadata(component_id, forced_revision).await
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: golem_common::model::environment::EnvironmentId,
        resolving_application: golem_common::model::application::ApplicationId,
        resolving_account: golem_common::model::account::AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<golem_service_base::model::component::Component> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_current_deployed_metadata(&self) {
        self.inner.invalidate_current_deployed_metadata().await;
    }

    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_current_deployed_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all(&self) {
        self.inner.invalidate_all().await;
    }
}

/// Holds the first schedule of the gate's target agent where the caller's schedule enters the
/// executor's RPC, before the executor acquires the target and reads its status.
struct GatedSchedule {
    gate: Arc<RaceGate>,
}

#[async_trait]
impl RpcDecorator for GatedSchedule {
    async fn schedule_invocation(
        &self,
        inner: &dyn Rpc,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: golem_common::model::AgentFingerprint,
        request_key: golem_common::model::InvocationRequestKey,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &golem_common::model::AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        let is_target = self.gate.target_agent.lock().unwrap().as_ref() == Some(owned_agent_id);
        if is_target && self.gate.armed.swap(false, Ordering::AcqRel) {
            self.gate.entered.add_permits(1);
            self.gate.release.acquire().await.unwrap().forget();
        }
        inner
            .schedule_invocation(
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await
    }
}

async fn kept_call_during_gated_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_counters: &PrecompiledComponent,
    stage: WorkerDeletionStage,
    fail_removal: bool,
    suffix: &str,
) -> anyhow::Result<GatedDeletionAnswers> {
    let faults = KeyValueStorageFaults::default();
    let child_name = format!("kept-deleting-child-{suffix}");
    watch_panics_naming(&format!("\"{child_name}\""));
    let KeptHandle {
        executor,
        caller_component,
        caller,
        target_worker: counter_worker,
        ..
    } = KeptHandle::keep_with(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        &format!("kept-deleting-caller-{suffix}"),
        ("Counter", &child_name, "increment"),
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |inner| Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let owned_counter = counter_worker.clone();

    // The deletion of the child stops before `stage`.
    let hook = Arc::new(GateBeforeStage {
        target: owned_counter.clone(),
        stage,
        gated: AtomicBool::new(false),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    executor.set_worker_deletion_hook(hook.clone());
    let mut deleting = Some(tokio::spawn({
        let executor = executor.clone();
        let counter_worker = counter_worker.clone();
        async move { executor.delete_worker(&counter_worker).await }.in_current_span()
    }));
    within(
        GATE_TIMEOUT,
        "the deletion to reach the gated stage",
        hook.entered.acquire(),
    )
    .await??
    .forget();
    if fail_removal {
        // The deletion stops the child's state actor, then fails to remove its durable state.
        faults.fail(
            "remove",
            1,
            KeyValueStorageError::Other("injected: removal fails".to_string()),
        );
        hook.release.add_permits(1);
        let deleted = within(
            SETTLE_TIMEOUT,
            "the failed deletion",
            deleting.take().unwrap(),
        )
        .await??;
        assert!(
            deleted.is_err(),
            "the injected removal failure must fail the deletion"
        );
    }
    assert!(
        executor.worker_is_cached(&owned_counter).await,
        "the deleting generation must still be cached while the deletion is gated"
    );

    // Each kept call runs while the deletion is gated.
    let mut results = Vec::new();
    for method in KEPT_RPC_CALLS {
        let result = within(
            CALL_TIMEOUT,
            format!("{method} while the deletion is gated"),
            executor.invoke_and_await_typed::<Result<(), String>>(
                &caller_component,
                &caller,
                method,
                data_value!("increment"),
            ),
        )
        .await??;
        results.push((method.to_string(), result));
    }
    // The pinned schedule path reads the child's status after it resolves the cached
    // generation, whose state actor the deletion may have stopped.
    let schedule = match within(
        CALL_TIMEOUT,
        "kept_agent_rpc_schedule_result while the deletion is gated",
        executor.invoke_and_await_agent(
            &caller_component,
            &caller,
            "kept_agent_rpc_schedule_result",
            data_value!("increment"),
        ),
    )
    .await?
    {
        Ok(result) => Ok(result.into_typed::<Result<(), String>>()?),
        Err(error) => Err(error),
    };

    if !fail_removal {
        hook.release.add_permits(1);
        within(SETTLE_TIMEOUT, "the deletion", deleting.take().unwrap()).await???;
    }
    Ok(GatedDeletionAnswers {
        calls: results,
        schedule,
        panics: panics_naming(&format!("\"{child_name}\"")),
    })
}

struct GatedDeletionAnswers {
    calls: Vec<(String, Result<(), String>)>,
    // The guest's answer to the schedule through the kept handle, or the failure of the caller's
    // invocation.
    schedule: Result<Result<(), String>, anyhow::Error>,
    // Panics naming the child, and every state actor panic.
    panics: Vec<String>,
}

// A failed schedule through the kept handle returns its error to the guest, as the other calls
// do, so the answers include the schedule. Resolving the cached generation does not panic on its
// stopped state actor, which aborts an executor built with panic = "abort".
fn kept_answers_without_a_panic(
    answers: GatedDeletionAnswers,
) -> Vec<(String, Result<(), String>)> {
    assert!(
        answers.panics.is_empty(),
        "the kept calls must not panic on the stopped state actor: {:#?}",
        answers.panics
    );
    let schedule = match answers.schedule {
        Ok(schedule) => schedule,
        Err(error) => panic!(
            "the kept schedule must not fail the caller's invocation: {error:#}; calls: {:?}",
            answers.calls
        ),
    };
    let mut calls = answers.calls;
    calls.push(("kept_agent_rpc_schedule_result".to_string(), schedule));
    calls
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn kept_handle_to_a_child_whose_durable_state_is_removed_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let results = kept_call_during_gated_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        WorkerDeletionStage::CacheRemoved,
        false,
        "removed",
    )
    .await?;
    for (method, result) in kept_answers_without_a_panic(results) {
        assert!(
            is_rpc_not_found(&result),
            "{method} through a handle to a child whose durable state is removed must fail as \
             not found: {result:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn kept_handle_to_a_child_being_deleted_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let results = kept_call_during_gated_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        WorkerDeletionStage::DurableStateRemoved,
        false,
        "running",
    )
    .await?;
    assert_refused_as_being_deleted(kept_answers_without_a_panic(results));
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn kept_handle_to_a_child_whose_deletion_failed_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let results = kept_call_during_gated_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        WorkerDeletionStage::DurableStateRemoved,
        true,
        "failed",
    )
    .await?;
    // The schedule answers the failed deletion with a retryable error, which traps the caller's
    // invocation instead of reaching the guest.
    assert!(
        results.panics.is_empty(),
        "the kept calls must not panic on the stopped state actor: {:#?}",
        results.panics
    );
    assert!(
        matches!(&results.schedule, Err(error)
            if format!("{error:#}").contains("the agent's failed deletion blocks the request; try again")),
        "the kept schedule must fail the caller's invocation with the failed-deletion refusal: {:?}",
        results.schedule
    );
    assert_refused_as_being_deleted(results.calls);
    Ok(())
}

fn assert_refused_as_being_deleted(results: Vec<(String, Result<(), String>)>) {
    for (method, result) in results {
        assert!(
            matches!(
                &result,
                Err(error) if error.starts_with("RpcError::RemoteAgentError(")
                    && error.contains("being deleted")
            ),
            "{method} through a handle to a child being deleted must get the deletion refusal: \
             {result:?}"
        );
    }
}

async fn pinned_call_racing_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_counters: &PrecompiledComponent,
    method: &str,
    suffix: &str,
) -> anyhow::Result<PinnedRaceAnswers> {
    let gate = Arc::new(RaceGate {
        target: Mutex::new(None),
        target_agent: Mutex::new(None),
        armed: AtomicBool::new(false),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let child_name = format!("race-deleting-child-{suffix}");
    watch_panics_naming(&format!("\"{child_name}\""));
    let KeptHandle {
        executor,
        caller_component,
        target_component: counter_component,
        caller,
        target_worker: counter_worker,
        ..
    } = KeptHandle::keep_with(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        &format!("race-deleting-caller-{suffix}"),
        ("Counter", &child_name, "increment"),
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new({
                let gate = gate.clone();
                move |inner| {
                    Arc::new(GatedMetadata {
                        inner,
                        gate: gate.clone(),
                    })
                }
            })),
            wrap_rpc: Some(Arc::new(GatedSchedule { gate: gate.clone() }).wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let owned_counter = counter_worker.clone();

    // A call is held at the forced-revision metadata lookup of the child that follows the pin in
    // `rpc_target_worker`. A schedule makes no component lookup and is validated when it runs, so
    // it is held where it enters the executor's RPC. After the release it acquires the retired
    // generation that the cache still holds while the deletion waits before `CacheRemoved`, and
    // its status read reaches the stopped state actor.
    if method.contains("schedule") {
        *gate.target_agent.lock().unwrap() = Some(owned_counter.clone());
    } else {
        *gate.target.lock().unwrap() = Some(counter_component.id);
    }
    gate.armed.store(true, Ordering::Release);
    let call = executor.spawn_invoke_and_await(
        &caller_component,
        &caller,
        method,
        data_value!("increment"),
    );
    within(
        CALL_TIMEOUT,
        "the pinned call to reach its gate",
        gate.entered.acquire(),
    )
    .await??
    .forget();

    // The deletion stops before `CacheRemoved`, then the held call goes on.
    let hook = Arc::new(GateBeforeStage {
        target: owned_counter.clone(),
        stage: WorkerDeletionStage::CacheRemoved,
        gated: AtomicBool::new(false),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let counter_worker = counter_worker.clone();
        async move { executor.delete_worker(&counter_worker).await }.in_current_span()
    });
    within(
        CALL_TIMEOUT,
        "the deletion to reach the gated stage",
        hook.entered.acquire(),
    )
    .await??
    .forget();

    gate.release.add_permits(1);
    let result = within(
        CALL_TIMEOUT,
        format!("{method} while the deletion is gated"),
        call,
    )
    .await?;

    hook.release.add_permits(1);
    let _ = within(SETTLE_TIMEOUT, "the deletion", deleting).await;

    let result = match result.map_err(|error| anyhow::anyhow!("the caller task failed: {error}"))? {
        Ok(result) => Ok(result.into_typed::<Result<(), String>>()?),
        Err(error) => Err(error),
    };
    let caller_worker = crate::agent::keyed_agent_id(caller_component.environment_id, &caller);
    let caller_errors = executor
        .stored_oplog(&caller_worker.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            OplogEntry::Error { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    Ok(PinnedRaceAnswers {
        result,
        caller_errors,
        panics: panics_naming(&format!("\"{child_name}\"")),
    })
}

struct PinnedRaceAnswers {
    // The guest's answer, or the failure of the caller's invocation.
    result: Result<Result<(), String>, anyhow::Error>,
    // The errors of the caller's failed attempts, from its stored oplog.
    caller_errors: Vec<AgentError>,
    // Panics naming the child, and every state actor panic.
    panics: Vec<String>,
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn kept_handle_call_overtaken_by_the_deletion_is_not_found_without_a_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (index, method) in KEPT_RPC_CALLS.iter().enumerate() {
        let result = pinned_call_racing_deletion(
            last_unique_id,
            deps,
            host_api_tests,
            agent_counters,
            method,
            &format!("removed-{index}"),
        )
        .await;
        match result {
            Ok(PinnedRaceAnswers {
                result: Ok(result),
                panics,
                ..
            }) if is_rpc_not_found(&result) && panics.is_empty() => {}
            Ok(PinnedRaceAnswers { result, panics, .. }) => failures.push(format!(
                "{method}: result {result:?}, executor state-actor panics or panics naming the child: {panics:#?}"
            )),
            Err(error) => failures.push(format!("{method}: {error:?}")),
        }
    }
    assert!(
        failures.is_empty(),
        "pinned calls enqueued after the deletion removed the durable state must fail as not \
         found without a panic, which aborts an executor built with panic = \"abort\": \
         {failures:#?}"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn kept_handle_schedule_overtaken_by_the_deletion_is_not_found_without_a_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The deletion removes the child's durable state and stops its state actor while the schedule
    // is held before it acquires the child, which the cache still holds. The schedule then reads
    // the status of the stopped state actor. The schedule returns its error to the guest, as the
    // pinned calls do above: not found, not an internal error from the stopped state actor, and
    // without failing the caller's invocation.
    let answers = pinned_call_racing_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        "kept_agent_rpc_schedule_result",
        "schedule",
    )
    .await?;
    assert!(answers.panics.is_empty(), "{:#?}", answers.panics);
    assert!(
        matches!(&answers.result, Ok(result) if is_rpc_not_found(result)),
        "the pinned schedule overtaken by the deletion must fail as not found: {:?}",
        answers.result
    );
    assert!(
        answers.caller_errors.is_empty(),
        "a schedule refused as not found must not fail an attempt of the caller: {:#?}",
        answers.caller_errors
    );
    Ok(())
}

/// A target with one `increment` that a kept client completed, loaded again by a new executor, so
/// a repeated call reads the result from the oplog and not from memory.
struct CompletedKeptCall {
    executor: TestWorkerExecutor,
    // The executor's RPC service, captured again by every executor that `executor` restarts as.
    rpc: Arc<Mutex<Option<Arc<dyn Rpc>>>>,
    faults: KeyValueStorageFaults,
    component: ComponentDto,
    target: OwnedAgentId,
    caller: OwnedAgentId,
    fingerprint: AgentFingerprint,
    key: IdempotencyKey,
    // The `AgentInvocationFinished` entry of the completed call.
    result_index: OplogIndex,
}

/// A repeated kept call held where it reads the completed call's result from the oplog.
struct HeldResultRead {
    call: tokio::task::JoinHandle<Result<(), RpcError>>,
    release: tokio::sync::oneshot::Sender<()>,
}

impl CompletedKeptCall {
    async fn new(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        agent_counters: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let faults = KeyValueStorageFaults::default();
        let rpc: Arc<Mutex<Option<Arc<dyn Rpc>>>> = Arc::default();
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new({
                    let faults = faults.clone();
                    move |inner| Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
                })),
                wrap_rpc: Some(Arc::new({
                    let rpc = rpc.clone();
                    move |inner: Arc<dyn Rpc>| {
                        *rpc.lock().unwrap() = Some(inner.clone());
                        inner
                    }
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let target_key = agent_key!("Counter", name);
        let target = executor
            .start_agent(&component.id, target_key.clone())
            .await?;
        let caller = executor
            .start_agent(
                &component.id,
                agent_key!("Counter", format!("{name}-caller").as_str()),
            )
            .await?;
        let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
        let key = IdempotencyKey::fresh();
        let mut fixture = Self {
            executor,
            rpc,
            faults,
            component,
            target,
            caller,
            fingerprint,
            key,
            result_index: OplogIndex::NONE,
        };
        fixture
            .kept_increment()
            .await
            .map_err(|error| anyhow!("the first kept call failed: {error:?}"))?;
        fixture.result_index = fixture
            .executor
            .get_oplog(&fixture.target, OplogIndex::INITIAL)
            .await?
            .iter()
            .rev()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .map(|entry| entry.oplog_index)
            .ok_or_else(|| anyhow!("the first kept call has no result in the oplog"))?;

        // A new executor loads the target with no result in memory. Its replay reads the result
        // entry before the test gates that read.
        fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
        fixture
            .executor
            .invoke_and_await_agent(&fixture.component, &target_key, "count", data_value!())
            .await?;
        Ok(fixture)
    }

    /// Calls `increment` on the target as a kept client does: through the executor's RPC
    /// service, with the fixture's key and the fingerprint of the incarnation it activated.
    fn kept_increment(&self) -> impl Future<Output = Result<(), RpcError>> + Send + 'static {
        let rpc = self
            .rpc
            .lock()
            .unwrap()
            .clone()
            .expect("the executor's RPC service is captured");
        let target = self.target.clone();
        let caller = self.caller.agent_id;
        let fingerprint = self.fingerprint;
        let key = self.key.clone();
        let account_id = self.component.account_id;
        let auth_ctx = self.executor.auth_ctx();
        async move {
            rpc.invoke_and_await(
                ResolvedTarget::existing(target),
                Some(key),
                InvocationFreshnessDisposition::MayExist,
                Some(fingerprint),
                "increment".to_string(),
                data_value!().into_parts().1,
                account_id,
                &caller,
                &[],
                InvocationContextStack::fresh(),
                &Caller::anonymous(),
                &InvocationAncestors::default(),
                Vec::new(),
                &auth_ctx,
                None,
            )
            .await
            .map(|_| ())
        }
    }

    /// Sends the completed call again, as a caller does that lost the response, and holds it
    /// where it reads the result entry from the oplog.
    async fn repeat_held_at_the_result_read(&self) -> anyhow::Result<HeldResultRead> {
        let (entered, release) = self
            .executor
            .gate_next_oplog_read(&self.target.agent_id, self.result_index);
        let call = tokio::spawn(self.kept_increment().in_current_span());
        within(
            GATE_TIMEOUT,
            "the repeated call to read its result",
            entered,
        )
        .await??;
        Ok(HeldResultRead { call, release })
    }

    /// Starts deleting the target and holds the deletion before it stops the target's oplog and
    /// removes the durable state.
    async fn delete_held_before_the_durable_state(
        &self,
    ) -> anyhow::Result<(
        tokio::task::JoinHandle<anyhow::Result<()>>,
        Arc<GateBeforeStage>,
    )> {
        let hook = Arc::new(GateBeforeStage {
            target: self.target.clone(),
            stage: WorkerDeletionStage::DurableStateRemoved,
            gated: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        self.executor.set_worker_deletion_hook(hook.clone());
        let deleting = tokio::spawn({
            let executor = self.executor.clone();
            let target = self.target.clone();
            async move { executor.delete_worker(&target).await }.in_current_span()
        });
        within(
            GATE_TIMEOUT,
            "the deletion to reach the durable state",
            hook.entered.acquire(),
        )
        .await??
        .forget();
        Ok((deleting, hook))
    }
}

impl HeldResultRead {
    async fn answer(self) -> anyhow::Result<Result<(), RpcError>> {
        let _ = self.release.send(());
        Ok(within(CALL_TIMEOUT, "the repeated call to answer", self.call).await??)
    }
}

// A kept client sends a completed call again, as a caller does that lost the response. The target,
// loaded again, reads the result from its oplog. A deletion stops that oplog while the read waits.
// The deletion answers the call as it answers a pinned status read, and the read does not panic on
// the stopped oplog, which aborts an executor built with panic = "abort".

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn repeated_kept_call_reading_its_result_while_the_deletion_runs_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let name = "repeated-result-read-running";
    let fixture = CompletedKeptCall::new(last_unique_id, deps, agent_counters, name).await?;
    // The oplog key in a panic names the agent by its ID, not by its name.
    let target = fixture.target.agent_id.to_string();
    watch_panics_naming(&target);
    let read = fixture.repeat_held_at_the_result_read().await?;

    // The deletion stops the target's oplog and is held where it removes the durable state.
    let (deleting, hook) = fixture.delete_held_before_the_durable_state().await?;
    let removal = fixture.faults.pause_next("remove");
    hook.release.add_permits(1);
    within(
        GATE_TIMEOUT,
        "the deletion to stop the oplog and reach the removal",
        removal.entered(),
    )
    .await?;
    // The deletion is released and joined before a failed wait returns, so it never stays
    // parked with its lifecycle lock held.
    let answer = read.answer().await;
    removal.release();
    within(SETTLE_TIMEOUT, "the deletion", deleting).await???;
    let answer = answer?;

    assert!(
        panics_naming(&target).is_empty(),
        "the result read must not panic on the stopped oplog: {:#?}",
        panics_naming(&target)
    );
    assert!(
        matches!(&answer, Err(RpcError::RemoteAgentError { error })
            if matches!(error.as_ref(), ModelAgentError::InvalidInput(details)
                if details == "Worker is being deleted")),
        "while the deletion can still fail, the call must get the deletion's refusal: {answer:?}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn repeated_kept_call_reading_its_result_after_the_durable_state_is_removed_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let name = "repeated-result-read-removed";
    let fixture = CompletedKeptCall::new(last_unique_id, deps, agent_counters, name).await?;
    // The oplog key in a panic names the agent by its ID, not by its name.
    let target = fixture.target.agent_id.to_string();
    watch_panics_naming(&target);
    let read = fixture.repeat_held_at_the_result_read().await?;

    within(
        SETTLE_TIMEOUT,
        "the deletion",
        fixture.executor.delete_worker(&fixture.target),
    )
    .await??;
    let answer = read.answer().await?;

    assert!(
        panics_naming(&target).is_empty(),
        "the result read must not panic on the stopped oplog: {:#?}",
        panics_naming(&target)
    );
    assert!(
        matches!(answer, Err(RpcError::NotFound { .. })),
        "once the deletion removed the durable state, the call must fail as not found: {answer:?}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn repeated_kept_call_reading_its_result_after_a_failed_deletion_fails_without_a_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let name = "repeated-result-read-failed";
    let fixture = CompletedKeptCall::new(last_unique_id, deps, agent_counters, name).await?;
    // The oplog key in a panic names the agent by its ID, not by its name.
    let target = fixture.target.agent_id.to_string();
    watch_panics_naming(&target);
    let read = fixture.repeat_held_at_the_result_read().await?;

    // The deletion stops the target's oplog, then fails to remove the durable state.
    let (deleting, hook) = fixture.delete_held_before_the_durable_state().await?;
    fixture.faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: removal fails".to_string()),
    );
    hook.release.add_permits(1);
    let deleted = within(SETTLE_TIMEOUT, "the failed deletion", deleting).await??;
    assert!(
        deleted.is_err(),
        "the injected removal failure must fail the deletion"
    );
    let answer = read.answer().await?;

    assert!(
        panics_naming(&target).is_empty(),
        "the result read must not panic on the stopped oplog: {:#?}",
        panics_naming(&target)
    );
    // A failed deletion leaves the agent in place, so it gives no answer of its own; the call gets
    // the error of the read from the stopped oplog.
    assert!(
        matches!(answer, Err(RpcError::RemoteInternalError { .. })),
        "after a failed deletion, the call must fail with the read error: {answer:?}"
    );
    Ok(())
}
