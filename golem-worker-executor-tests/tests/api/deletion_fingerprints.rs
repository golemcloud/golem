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

use super::support::DeletionStageHook;
use super::*;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode as Mode, ExternalToolInvocation, InvocationFreshnessDisposition,
    InvocationStart, InvocationStatus,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ActivatePluginRequest, CreateWorkerRequest, InterruptWorkerRequest, activate_plugin_response,
    create_worker_response, interrupt_worker_response,
};
use golem_common::model::{
    InvocationRequestKey, OwnedInvocationId, ScheduleId, ScheduledAction, ShardAssignment, ShardId,
};
use golem_common::schema::{SchemaGraph, SchemaType, TypedSchemaValue};
use golem_test_framework::dsl::{CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, poll_until, within};
use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::storage::scheduler::{
    ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError,
};
use pretty_assertions::assert_eq;
use std::sync::OnceLock;
use test_r::{test, timeout};

/// How long a test waits for the answer to an invocation that a deletion may refuse.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the wallet test reads the length of the worker's command queue.
const QUEUE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The agent name of the failed-deletion management test, which also names its panics.
const FAILED_DELETE_MANAGEMENT: &str = "failed-delete-management";

// Sends an `increment` in `mode`, scheduled an hour ahead when `delayed`, that names the
// incarnation by `fingerprint` when one is given, and describes how it was answered.
async fn send_increment(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
    fingerprint: Option<AgentFingerprint>,
    mode: Mode,
    delayed: bool,
) -> anyhow::Result<String> {
    let start = {
        let mut start = executor
            .invocation(component, "increment")
            .on_agent(worker_id)
            .build()?;
        start.input = Some(
            SchemaValue::Record { fields: vec![] }
                .try_into()
                .map_err(anyhow::Error::msg)?,
        );
        start.mode = mode as i32;
        start.schedule_at = delayed.then(|| prost_types::Timestamp {
            seconds: jiff::Timestamp::now().as_second() + 3600,
            nanos: 0,
        });
        start.expected_callee_fingerprint = fingerprint.map(|fingerprint| fingerprint.0.into());
        start.request_key = Some(InvocationRequestKey::external(None, None).into());
        start
    };
    let result = within(
        ANSWER_TIMEOUT,
        "the answer to the increment",
        executor.invoke_agent_session(start),
    )
    .await;
    let pinned = fingerprint.is_some();
    Ok(match result {
        Err(_) => format!("{mode:?} delayed={delayed} pinned={pinned}: timed out"),
        Ok(Ok(_)) => format!("{mode:?} delayed={delayed} pinned={pinned}: admitted"),
        Ok(Err(error)) => format!("{mode:?} delayed={delayed} pinned={pinned}: {error:#}"),
    })
}

// Sends an `increment` with the incarnation's expected fingerprint while a deletion of that
// incarnation is held before `stage`, and returns how each mode was answered.
async fn fingerprinted_calls_during_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    stage: WorkerDeletionStage,
) -> anyhow::Result<Vec<String>> {
    let mut report = Vec::new();
    for (mode, delayed) in [
        (Mode::Await, false),
        (Mode::Schedule, false),
        (Mode::Schedule, true),
    ] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let name = agent_key!("Counter", "fingerprinted-deleting");
        let worker_id = executor.start_agent(&component.id, name.clone()).await?;
        let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
        let owned = worker_id.clone();
        let hook = Arc::new(DeletionStageHook::observing(owned.clone()).gated_at(stage));
        executor.set_worker_deletion_hook(hook.clone());
        let deleting = tokio::spawn({
            let executor = executor.clone();
            let worker_id = worker_id.clone();
            async move { executor.delete_worker(&worker_id).await }
        });
        hook.wait_until_gated().await;
        let answer = send_increment(
            &executor,
            &component,
            &worker_id,
            Some(fingerprint),
            mode,
            delayed,
        )
        .await?;
        report.push(format!("{stage:?} {answer}"));
        hook.release();
        let _ = within(CALL_TIMEOUT, "the held deletion to finish", deleting).await;
        drop(executor);
    }
    Ok(report)
}

/// Starts deleting `worker_id`, holds the deletion once it reaches the durable state, makes the
/// next key-value removal fail, and releases it, so the first delete fails.
async fn fail_deletion_at_durable_state(
    executor: &TestWorkerExecutor,
    faults: &KeyValueStorageFaults,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    // Armed once the delete reaches the durable state, so the failure lands after the runtime
    // and its status actor stopped and before the oplog is deleted.
    let hook = Arc::new(
        DeletionStageHook::observing(worker_id.clone())
            .gated_at(WorkerDeletionStage::DurableStateRemoved),
    );
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }
    });
    within(
        GATE_TIMEOUT,
        "the deletion to reach the durable state",
        hook.wait_until_gated(),
    )
    .await?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();
    assert!(
        within(SETTLE_TIMEOUT, "the first deletion to finish", deleting)
            .await??
            .is_err(),
        "the injected failure has to fail the first delete"
    );
    Ok(())
}

fn fault_injecting_key_value_storage(faults: &KeyValueStorageFaults) -> TestExecutorOverrides {
    TestExecutorOverrides {
        wrap_key_value_storage: Some(Arc::new({
            let faults = faults.clone();
            move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
        })),
        ..TestExecutorOverrides::default()
    }
}

// A caller that names an incarnation by its fingerprint gets the deletion's refusal while a
// deletion of that incarnation runs, because the deletion can still fail and leave the agent in
// place, and not found once the deletion has removed its durable state.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn expected_fingerprint_of_a_deleting_incarnation_is_not_found_once_removed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (stage, expected) in [
        (WorkerDeletionStage::ExecutionFenced, "VALIDATION"),
        (WorkerDeletionStage::StreamsCleaned, "VALIDATION"),
        (WorkerDeletionStage::DurableStateRemoved, "VALIDATION"),
        (WorkerDeletionStage::CacheRemoved, "NOT_FOUND"),
    ] {
        failures.extend(
            fingerprinted_calls_during_deletion(last_unique_id, deps, agent_counters, stage)
                .await?
                .into_iter()
                .filter(|line| !line.contains(expected)),
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

// A deletion that fails after stopping the incarnation's runtime leaves the agent in place, with
// the stopped generation still resident. A caller gets the deletion's refusal, as reads do,
// whether or not it names that incarnation by its fingerprint, and the executor keeps serving:
// the retried deletion succeeds.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn expected_fingerprint_after_a_failed_deletion_gets_the_deletion_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor =
        start_with_overrides(deps, &context, fault_injecting_key_value_storage(&faults)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let worker_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", "fingerprinted-failed-delete"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;

    fail_deletion_at_durable_state(&executor, &faults, &worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_some(),
        "the failed deletion leaves the agent in place"
    );

    let mut failures = Vec::new();
    for (mode, delayed, fingerprint) in [
        (Mode::Await, false, Some(fingerprint)),
        (Mode::Schedule, false, Some(fingerprint)),
        (Mode::Schedule, true, Some(fingerprint)),
        (Mode::Await, false, None),
        (Mode::Schedule, false, None),
        (Mode::Schedule, true, None),
    ] {
        let answer = send_increment(
            &executor,
            &component,
            &worker_id,
            fingerprint,
            mode,
            delayed,
        )
        .await?;
        // The deletion's refusal is a validation error, not the runtime error of a refused bind.
        if !(answer.contains("VALIDATION") && answer.contains("being deleted")) {
            failures.push(answer);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");

    executor.delete_worker(&worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_none(),
        "the retried deletion removes the agent"
    );
    Ok(())
}

/// Claims nothing until armed, so a wake is delivered only to the generation the failed
/// deletion left. Counts the claims that follow the claim of the wake of `target`: the
/// scheduler processes what it claimed before it claims again. Records whether that wake was
/// acknowledged, which only a delivery to a live generation does.
#[derive(Debug)]
struct WakeAfterArming {
    inner: Arc<dyn SchedulerStorage + Send + Sync>,
    target: std::sync::OnceLock<AgentId>,
    armed: AtomicBool,
    wakes: std::sync::Mutex<Vec<ScheduleId>>,
    wake_acked: AtomicBool,
    processed: tokio::sync::Semaphore,
}

#[async_trait]
impl SchedulerStorage for WakeAfterArming {
    async fn reschedule(
        &self,
        id: &ScheduleId,
        owner: uuid::Uuid,
        due: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.reschedule(id, owner, due, now).await
    }

    async fn insert(
        &self,
        id: ScheduleId,
        due: jiff::Timestamp,
        shard: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        self.inner.insert(id, due, shard, action).await
    }

    async fn cancel(&self, id: &ScheduleId) -> Result<(), SchedulerStorageError> {
        self.inner.cancel(id).await
    }

    async fn get_action(&self, id: &ScheduleId) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
        self.inner.get_action(id).await
    }

    async fn replace_action(
        &self,
        id: &ScheduleId,
        expected: &[u8],
        action: &[u8],
        due: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.replace_action(id, expected, action, due).await
    }

    async fn claim_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        if !self.armed.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        if !self.wakes.lock().unwrap().is_empty() {
            self.processed.add_permits(1);
        }
        let claimed = self.inner.claim_due(now, assignment, limit, ttl).await?;
        self.wakes
            .lock()
            .unwrap()
            .extend(claimed.iter().filter_map(|claimed| {
                matches!(&claimed.action, ScheduledAction::WakeInvocation { owned_agent_id, .. }
                if self.target.get() == Some(&owned_agent_id.agent_id))
                .then_some(claimed.schedule_id)
            }));
        Ok(claimed)
    }

    async fn count_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
    ) -> Result<u64, SchedulerStorageError> {
        self.inner.count_due(now, assignment).await
    }

    async fn extend_lease(
        &self,
        id: &ScheduleId,
        owner: uuid::Uuid,
        until: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.inner.extend_lease(id, owner, until, now).await
    }

    async fn ack(
        &self,
        id: &ScheduleId,
        owner: uuid::Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        if self.wakes.lock().unwrap().contains(id) {
            self.wake_acked.store(true, Ordering::Release);
        }
        self.inner.ack(id, owner, now).await
    }
}

// Called on the client, because the test DSL panics on a refused interrupt.
async fn interrupt_on_client(
    executor: &TestWorkerExecutor,
    environment_id: EnvironmentId,
    worker_id: AgentId,
) -> anyhow::Result<()> {
    let response = executor
        .client
        .clone()
        .interrupt_worker(InterruptWorkerRequest {
            agent_id: Some(worker_id.into()),
            recover_immediately: false,
            environment_id: Some(environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: None,
        })
        .await?
        .into_inner();
    match response.result {
        Some(interrupt_worker_response::Result::Success(_)) => Ok(()),
        Some(interrupt_worker_response::Result::Failure(error)) => Err(anyhow!("{error:?}")),
        None => Err(anyhow!("no result")),
    }
}

async fn activate_plugin_on_client(
    executor: &TestWorkerExecutor,
    environment_id: EnvironmentId,
    worker_id: AgentId,
) -> anyhow::Result<()> {
    let response = executor
        .client
        .clone()
        .activate_plugin(ActivatePluginRequest {
            agent_id: Some(worker_id.into()),
            plugin_priority: 0,
            environment_id: Some(environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            expected_fingerprint: None,
        })
        .await?
        .into_inner();
    match response.result {
        Some(activate_plugin_response::Result::Success(_)) => Ok(()),
        Some(activate_plugin_response::Result::Failure(error)) => Err(anyhow!("{error:?}")),
        None => Err(anyhow!("no result")),
    }
}

/// A create of `agent_id` that waits for its initialization, sent on the client.
async fn create_on_client(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let response = executor
        .client
        .clone()
        .create_worker(CreateWorkerRequest {
            constructor: Some(crate::agent::proto_agent_key(agent_id)?),
            component_id: Some(component.id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            ignore_already_existing: true,
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })
        .await?
        .into_inner();
    match response.result {
        Some(create_worker_response::Result::Success(_)) => Ok(()),
        Some(create_worker_response::Result::Failure(error)) => Err(anyhow!("{error:?}")),
        None => Err(anyhow!("no result")),
    }
}

/// The answers to the interrupt, resume, update and plugin activation of `worker_id`, in that
/// order.
async fn management_answers(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
) -> Vec<(&'static str, String)> {
    vec![
        (
            "interrupt",
            format!(
                "{:?}",
                interrupt_on_client(executor, component.environment_id, worker_id.agent_id).await
            ),
        ),
        (
            "resume",
            format!("{:?}", executor.resume(worker_id, false).await),
        ),
        (
            "update",
            format!(
                "{:?}",
                executor
                    .auto_update_worker(worker_id, component.revision, false)
                    .await
            ),
        ),
        (
            "activate plugin",
            format!(
                "{:?}",
                activate_plugin_on_client(executor, component.environment_id, worker_id.agent_id)
                    .await
            ),
        ),
    ]
}

/// Starts an executor whose oldest invocation results leave the exact index and stay only in
/// its Bloom filter, whose key-value storage fails on `faults`, and whose scheduler storage
/// claims nothing until armed. Returns the executor and that scheduler storage.
async fn start_with_unarmed_scheduler(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    faults: &KeyValueStorageFaults,
) -> anyhow::Result<(TestWorkerExecutor, Arc<WakeAfterArming>)> {
    let scheduler = Arc::new(OnceLock::<Arc<WakeAfterArming>>::new());
    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            // The oldest results leave the exact index and stay only in its Bloom filter.
            configure: Some(Arc::new(|config| {
                config.invocation_results.recent_capacity = 1;
                config.invocation_results.bloom_bits = 64;
            })),
            wrap_scheduler_storage: Some(Arc::new({
                let scheduler = scheduler.clone();
                move |inner| {
                    scheduler
                        .get_or_init(|| {
                            Arc::new(WakeAfterArming {
                                inner,
                                target: std::sync::OnceLock::new(),
                                armed: AtomicBool::new(false),
                                wakes: std::sync::Mutex::new(Vec::new()),
                                wake_acked: AtomicBool::new(false),
                                processed: tokio::sync::Semaphore::new(0),
                            })
                        })
                        .clone()
                }
            })),
            ..fault_injecting_key_value_storage(faults)
        },
    )
    .await?;
    let scheduler = scheduler
        .get()
        .expect("the executor wraps its scheduler storage")
        .clone();
    Ok((executor, scheduler))
}

/// Runs eight keyed increments, so the result of the first one is only in the Bloom filter of
/// the result index, and returns the ID of that first invocation.
async fn evict_oldest_result(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<InvocationId> {
    let fingerprint = executor.get_worker_metadata(worker_id).await?.fingerprint;
    let mut oldest_key = None;
    for _ in 0..8 {
        let key = IdempotencyKey::fresh();
        executor
            .invoke_and_await_agent_with_key(component, agent_id, &key, "increment", data_value!())
            .await?;
        oldest_key.get_or_insert(key);
    }
    Ok(OwnedInvocationId::external(
        worker_id.agent_id,
        fingerprint,
        "increment",
        executor.idempotency_scope(),
        oldest_key.as_ref(),
    )
    .id())
}

/// Schedules an `increment` due in one second. It is due before the deletion fails, and woken
/// only once the scheduler is armed after it.
async fn schedule_increment_due_in_a_second(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    executor
        .invoke_agent_session({
            let mut start = executor
                .invocation(component, "increment")
                .on_agent(worker_id)
                .mode(Mode::Schedule)
                .build()?;
            start.input = Some(
                SchemaValue::Record { fields: vec![] }
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            );
            start.schedule_at = Some(prost_types::Timestamp {
                seconds: jiff::Timestamp::now().as_second() + 1,
                nanos: 0,
            });
            start.request_key = Some(InvocationRequestKey::external(None, None).into());
            start
        })
        .await?;
    Ok(())
}

/// The create, the management calls and a cancel of `oldest_invocation`, which only the Bloom
/// filter may contain, all get the deletion's refusal.
async fn assert_calls_get_the_deletion_refusal(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    oldest_invocation: &InvocationId,
) {
    let mut answers = vec![(
        "create",
        format!(
            "{:?}",
            create_on_client(executor, component, agent_id).await
        ),
    )];
    answers.extend(management_answers(executor, component, worker_id).await);
    answers.push((
        "cancel",
        format!(
            "{:?}",
            executor
                .cancel_invocation(worker_id, oldest_invocation)
                .await
        ),
    ));
    let failures: Vec<_> = answers
        .iter()
        .filter(|(operation, answer)| {
            let refusal = if *operation == "cancel" {
                "Cannot cancel invocation on a deleting worker"
            } else {
                "being deleted"
            };
            !answer.starts_with("Err(") || !answer.contains(refusal)
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Arms the scheduler and checks that the wake reaches the generation the failed deletion left,
/// which refuses it without a panic.
async fn assert_wake_is_refused_without_a_panic(scheduler: &WakeAfterArming) -> anyhow::Result<()> {
    scheduler.armed.store(true, Ordering::Release);
    let woken = within(
        SETTLE_TIMEOUT,
        "the scheduler to process the wake of the agent",
        scheduler.processed.acquire(),
    )
    .await;
    let panics = crate::panic_watch::panics_naming(FAILED_DELETE_MANAGEMENT);
    assert!(panics.is_empty(), "{panics:#?}");
    woken?.unwrap().forget();
    assert!(
        !scheduler.wake_acked.load(Ordering::Acquire),
        "the wake must reach the generation the failed deletion left, which refuses it"
    );
    Ok(())
}

/// A deletion that fails before it stops the state actor gets the same refusal.
async fn assert_early_failed_deletion_refuses(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let early_worker_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", "failed-delete-management-early"),
        )
        .await?;
    executor.set_worker_deletion_hook(Arc::new(
        DeletionStageHook::observing(early_worker_id.clone())
            .failing_once_at(WorkerDeletionStage::StreamsCleaned),
    ));
    assert!(
        executor.delete_worker(&early_worker_id).await.is_err(),
        "the injected failure has to fail the first delete"
    );
    let answers = management_answers(executor, component, &early_worker_id).await;
    let failures: Vec<_> = answers
        .iter()
        .filter(|(_, answer)| !answer.contains("being deleted"))
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    executor.delete_worker(&early_worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&early_worker_id)
            .await?
            .is_none(),
        "the retried deletion removes the agent"
    );
    Ok(())
}

// A deletion that fails after stopping the incarnation's state actor leaves the stopped generation
// resident. The management calls, a create that waits for initialization, and the scheduler's wake
// of a delayed invocation resolve it and read its status before any deletion check. Each must get
// the deletion's refusal instead of panicking on the stopped actor, which aborts an executor built
// with panic = "abort". A cancel of a key that only the Bloom filter of the result index may contain
// is the one that reads the status. The executor keeps serving: the retried deletion succeeds.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn calls_after_a_failed_deletion_get_the_deletion_refusal_without_a_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    crate::panic_watch::watch_panics_naming(FAILED_DELETE_MANAGEMENT);
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let (executor, scheduler) = start_with_unarmed_scheduler(deps, &context, &faults).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", FAILED_DELETE_MANAGEMENT);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let oldest_invocation =
        evict_oldest_result(&executor, &component, &agent_id, &worker_id).await?;
    scheduler.target.set(worker_id.agent_id).unwrap();
    schedule_increment_due_in_a_second(&executor, &component, &worker_id).await?;

    fail_deletion_at_durable_state(&executor, &faults, &worker_id).await?;

    assert_calls_get_the_deletion_refusal(
        &executor,
        &component,
        &agent_id,
        &worker_id,
        &oldest_invocation,
    )
    .await;
    assert_wake_is_refused_without_a_panic(&scheduler).await?;

    executor.delete_worker(&worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_none(),
        "the retried deletion removes the agent"
    );

    assert_early_failed_deletion_refuses(&executor, &component).await?;
    let panics = crate::panic_watch::panics_naming(FAILED_DELETE_MANAGEMENT);
    assert!(panics.is_empty(), "{panics:#?}");
    Ok(())
}

// A wallet read holds the worker without a task-scope bind. Once the invocation loop has taken
// the read off the queue it answers it, and a deletion that stops the state actor before the
// caller reads the status gets the deletion's refusal rather than a panic.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn wallet_read_answered_before_a_deletion_gets_the_deletion_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let name = "wallet-read-before-delete";
    crate::panic_watch::watch_panics_naming(name);
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let worker = executor
        .active_agents()
        .try_get(&worker_id)
        .await
        .expect("the agent is resident");

    let mut wallet = Box::pin(worker.get_wallet_cards());
    assert!(futures::poll!(&mut wallet).is_pending());
    // Taken off the queue, so the loop answers it before any stop does.
    let queued_worker = &worker;
    poll_until(
        GATE_TIMEOUT,
        QUEUE_POLL_INTERVAL,
        "the wallet read to leave the command queue",
        move || async move {
            let worker = queued_worker;
            let queued = worker.queued_command_count_for_test().await;
            Ok(if queued > 0 {
                Err(format!("{queued} commands queued"))
            } else {
                Ok(())
            })
        },
    )
    .await?;
    executor.delete_worker(&worker_id).await?;

    let wallet = wallet.await;
    let panics = crate::panic_watch::panics_naming(name);
    assert!(panics.is_empty(), "{panics:#?}");
    let error = wallet.expect_err("the deletion stopped the state actor before the status read");
    assert!(error.to_string().contains("being deleted"), "{error}");
    Ok(())
}

// An external-tool lookup that names an incarnation is answered by the existing-only guard for
// that incarnation: the matching incarnation is looked up, another one is not found, and one whose
// deletion is running gets the deletion's refusal, for a lookup and for a call, rather than an
// answer from the deleting generation. A virtual receipt can be looked up without a fingerprint,
// but that lookup never creates an owner. A fresh owner cannot be named by a fingerprint.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn expected_fingerprint_external_tool_lookup_is_guarded(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let worker_id = executor
        .start_agent(&component.id, agent_key!("Counter", "tool-lookup"))
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let lookup = |fingerprint: AgentFingerprint| InvocationStart {
        target: Some(id_target(&worker_id)),
        mode: Mode::Lookup as i32,
        idempotency_key: Some(IdempotencyKey::fresh().into()),
        component_owner_account_id: Some(component.account_id.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        freshness_disposition: InvocationFreshnessDisposition::MayExist as i32,
        expected_callee_fingerprint: Some(fingerprint.0.into()),
        external_tool: Some(ExternalToolInvocation {
            tool_name: "tool".into(),
            command_path: vec!["run".into()],
            fresh_owner: false,
            ..Default::default()
        }),
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let answer = |result: anyhow::Result<_>| match result {
        Ok(_) => "admitted".to_string(),
        Err(error) => format!("{error:#}"),
    };

    let matching = answer(executor.invoke_agent_session(lookup(fingerprint)).await);
    assert_eq!(matching, "admitted");
    let stale = answer(
        executor
            .invoke_agent_session(lookup(AgentFingerprint::new()))
            .await,
    );
    assert!(stale.contains("NOT_FOUND"), "{stale}");
    // A fresh owner is created for the call, so a fingerprint cannot name it in any mode.
    for mode in [Mode::Lookup, Mode::Await] {
        let mut fresh = lookup(fingerprint);
        fresh.mode = mode as i32;
        fresh.component_id = Some(component.id.into());
        if let Some(tool) = fresh.external_tool.as_mut() {
            tool.fresh_owner = true;
        }
        let fresh = answer(executor.invoke_agent_session(fresh).await);
        assert!(
            fresh.contains("VALIDATION")
                && fresh.contains(
                    "a fresh external tool owner cannot have an expected agent fingerprint",
                ),
            "{mode:?}: {fresh}"
        );
    }
    let mut unnamed = lookup(fingerprint);
    unnamed.expected_callee_fingerprint = None;
    let unnamed = answer(executor.invoke_agent_session(unnamed).await);
    assert!(
        unnamed.contains("VALIDATION")
            && unnamed.contains("requires its expected agent fingerprint"),
        "{unnamed}"
    );

    let virtual_owner = OwnedAgentId::new(
        context.default_environment_id,
        &AgentId::external_tool_owner(
            context.default_environment_id,
            component.id,
            &IdempotencyKey::fresh(),
        ),
    );
    assert!(
        executor
            .get_worker_metadata_opt(&virtual_owner)
            .await?
            .is_none(),
        "the virtual owner does not exist before the lookups"
    );
    let mut virtual_lookup = lookup(fingerprint);
    virtual_lookup.target = Some(id_target(&virtual_owner));
    virtual_lookup.expected_callee_fingerprint = None;
    for _ in 0..2 {
        let result = executor
            .invoke_agent_session(virtual_lookup.clone())
            .await?;
        assert_eq!(result.status, Some(InvocationStatus::Unknown as i32));
        assert!(
            executor
                .get_worker_metadata_opt(&virtual_owner)
                .await?
                .is_none(),
            "a lookup of a virtual receipt never creates its owner"
        );
    }
    virtual_lookup.mode = Mode::Await as i32;
    let virtual_call = answer(executor.invoke_agent_session(virtual_lookup).await);
    assert!(
        virtual_call.contains("VALIDATION")
            && virtual_call.contains("existing tool target must be a real agent"),
        "{virtual_call}"
    );
    assert!(
        executor
            .get_worker_metadata_opt(&virtual_owner)
            .await?
            .is_none(),
        "a refused call on a virtual receipt does not create its owner"
    );

    let owned = worker_id.clone();
    let hook = Arc::new(
        DeletionStageHook::observing(owned).gated_at(WorkerDeletionStage::ExecutionFenced),
    );
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }
    });
    hook.wait_until_gated().await;
    let during_deletion = answer(
        within(
            ANSWER_TIMEOUT,
            "the answer to the lookup during the deletion",
            executor.invoke_agent_session(lookup(fingerprint)),
        )
        .await?,
    );
    // A call, not only a lookup, is refused before it is resolved against the deleting generation.
    let mut call = lookup(fingerprint);
    call.mode = Mode::Await as i32;
    call.request_key = Some(InvocationRequestKey::external(None, None).into());
    if let Some(tool) = call.external_tool.as_mut() {
        tool.input = Some(
            TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::record(vec![])),
                SchemaValue::Record { fields: vec![] },
            )
            .try_into()
            .map_err(anyhow::Error::msg)?,
        );
    }
    let call_during_deletion = answer(
        within(
            ANSWER_TIMEOUT,
            "the answer to the call during the deletion",
            executor.invoke_agent_session(call),
        )
        .await?,
    );
    hook.release();
    let _ = within(CALL_TIMEOUT, "the held deletion to finish", deleting).await;
    assert!(
        during_deletion.contains("VALIDATION") && during_deletion.contains("being deleted"),
        "{during_deletion}"
    );
    assert!(
        call_during_deletion.contains("VALIDATION")
            && call_during_deletion.contains("being deleted"),
        "{call_during_deletion}"
    );
    drop(executor);
    Ok(())
}
