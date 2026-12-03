mod completion;
mod history;

use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, OplogErrorKind};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_worker_executor::services::promise::{PromiseHandle, PromiseService};
use golem_worker_executor::services::resource_limits::AtomicResourceEntry;
use golem_worker_executor::services::{HasPromiseService, UsesAllDeps};
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use history::PromiseRecord;
use tokio::sync::broadcast;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, QuotaHarness, QuotaSetup, QuotaTarget, Resource, check_accounting,
    ensure_ephemeral_stop_error, stop_when_idle, wait_unloaded,
};

use test_r::test;

const STOP_BOUND: Duration = Duration::from_secs(8);
/// How long the promise tests wait for one invocation, status change or cleanup step after
/// the stop.
const PROMISE_CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long voluntary suspension waits, so that it stays outside the bounded quota-stop phase.
const WAIT_SUSPEND_GRACE: Duration = Duration::from_secs(300);
const PAYLOAD: &[u8] = &[42, 0, 255, 7];
const METHOD: &str = "create_and_await_promise";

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
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_promise(
                last_unique_id,
                deps,
                host_api_tests,
                Resource::$resource,
                AgentMode::$mode,
            )
            .await
        }
    };
}

pending_case!(durable_p3_promise_memory_quota, Memory, Durable);
pending_case!(ephemeral_p3_promise_memory_quota, Memory, Ephemeral);
pending_case!(durable_p3_promise_compute_quota_prepaid, Compute, Durable);
pending_case!(
    ephemeral_p3_promise_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_p3_promise_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p3_promise_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

/// A P3 guest promise wait that is open, with no completion, while a monthly quota stop
/// arrives.
struct PendingPromise {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    admitted_revision: u64,
    storage_calls: KeyValueStorageFaults,
}

/// The state when the promise creation and the open get-result Start are committed.
struct OpenPromise {
    original: PromiseRecord,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
    promises: Arc<dyn PromiseService>,
    pending: PromiseHandle,
}

pub(super) async fn pending_promise(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let storage_calls = KeyValueStorageFaults::default();
    let quota = QuotaSetup::managed(resource)
        // Keep voluntary suspension outside the bounded quota-stop phase.
        .configure(|config| config.suspend.wait_suspend_grace = WAIT_SUSPEND_GRACE)
        .overrides(TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let storage_calls = storage_calls.clone();
                move |inner| {
                    Arc::new(FaultInjectingKeyValueStorage::new(
                        inner,
                        storage_calls.clone(),
                    ))
                }
            })),
            ..Default::default()
        })
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .seed_agent(&component, agent_key!("GolemHostApi", "promise-seed"))
        .await?;
    stop_when_idle(&seed, "seed permit release").await?;
    if resource == Resource::Compute {
        quota.limits.run_batch_for_test().await;
    }
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("GolemHostApi", "monthly-promise")
    } else {
        agent_key!("EphemeralPromise", "monthly-promise")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let admitted_revision = quota.registry.current_limits().monthly_policy_revision;
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!())
                .await
        }
    });
    let mut scenario = PendingPromise {
        quota,
        component,
        name,
        key,
        stored_key,
        target,
        invocation,
        admitted_revision,
        storage_calls,
    };

    let result = scenario.run().await;
    let PendingPromise {
        quota,
        target,
        mut invocation,
        ..
    } = scenario;
    if result.is_err() {
        let executor = &quota.executor;
        let worker = &target.worker;
        let _ = tokio::time::timeout(PROMISE_CALL_TIMEOUT, executor.interrupt(&target.owned)).await;
        let _ =
            tokio::time::timeout(PROMISE_CALL_TIMEOUT, worker.join_accepted_stops_for_test()).await;
        let _ =
            tokio::time::timeout(PROMISE_CALL_TIMEOUT, worker.retained_cleanup_for_test()).await;
        if !invocation.is_finished()
            && tokio::time::timeout(PROMISE_CALL_TIMEOUT, &mut invocation)
                .await
                .is_err()
        {
            // This is only the test's response waiter, not Worker cleanup or replay.
            invocation.abort();
            let _ = invocation.await;
        }
    }
    drop((target, seed));
    drop(quota);
    result
}

impl PendingPromise {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenPromise {
            original,
            mut raw,
            account,
            promises,
            pending,
        } = self.reach_open_promise().await?;
        self.stop_on_quota(&original, &mut raw, &account, &pending)
            .await?;
        self.check_settled_accounting(&pending).await?;
        let pending = self.rehydrate(&promises, &original, pending).await?;
        let mut grant = self.quota.policy.clone();
        if self.quota.resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
            grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        }
        self.quota.set_policy(grant).await?.await?;
        if self.target.durable() {
            self.recover_durable(&promises, &original, pending).await?;
        } else {
            self.retry_ephemeral(&promises, &original, &pending).await?;
        }
        Ok(())
    }

    /// Runs the guest until its promise creation and the open get-result Start are committed
    /// under one unfinished method, and the service result is pending.
    async fn reach_open_promise(&mut self) -> anyhow::Result<OpenPromise> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let id = &self.target.id;
        let stored_key = &self.stored_key;
        let invocation = &self.invocation;
        let original = spin_until(GATE_TIMEOUT, "committed open promise Start", move || async move {
            let entries = executor.committed_oplog(owned).await?;
            if let Some(record) = history::promise_record(&entries, stored_key, id, false, 0)? {
                ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
                info!(?entries, ?record, "Committed guest promise creation and open get-result Start under one unfinished method");
                return Ok(Ok(record));
            }
            ensure!(!invocation.is_finished(), "guest returned before open promise wait: {entries:?}");
            Ok(Err("no open promise wait yet".to_string()))
        })
        .await?;
        let worker = &self.target.worker;
        let raw = worker.raw_interrupt_for_test();
        let account = self
            .quota
            .limits
            .initialize_account(self.quota.context.account_id)
            .await?;
        ensure!(worker.is_loaded().await);
        ensure!(!self.invocation.is_finished());
        let promises = worker.all().promise_service();
        let pending = promises
            .poll(
                self.quota.context.default_environment_id,
                original.promise.clone(),
            )
            .await?;
        ensure!(!pending.is_ready().await && pending.get().await.is_none());
        if !self.target.durable() {
            ensure!(
                self.target.id
                    != crate::agent::keyed_agent_id(self.component.environment_id, &self.name)
                        .agent_id
                    && original.promise.agent_id == self.target.id
            );
        }
        Ok(OpenPromise {
            original,
            raw,
            account,
            promises,
            pending,
        })
    }

    /// Exhausts the quota within `STOP_BOUND` and checks that the stop unloaded the worker
    /// while the promise stayed pending, and that the stopped oplog keeps the open wait.
    async fn stop_on_quota(
        &mut self,
        original: &PromiseRecord,
        raw: &mut broadcast::Receiver<InterruptKind>,
        account: &AtomicResourceEntry,
        pending: &PromiseHandle,
    ) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let quota = &self.quota;
        let target = &self.target;
        let worker = &target.worker;
        let stop_started = std::time::Instant::now();
        // No promise completion is supplied until the accepted quota stop physically retires.
        within(STOP_BOUND, "quota stop and physical settlement exceeded 8s bound", async {
            if resource == Resource::Storage {
                allocate_storage_with_billing_refresh(&target.owned, &quota.limits, &quota.registry, &quota.policy, durable).await?;
            }
            let mut exhausted = quota.policy.clone();
            match resource {
                Resource::Memory => exhausted.available_memory_gb_seconds = 0,
                Resource::Compute => exhausted.available_fuel = 0,
                Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
                Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
            }
            let refresh = Some(quota.set_policy(exhausted).await?);
            let signal = raw.recv().await?;
            ensure!(matches!(signal, InterruptKind::Suspend(_)));
            ensure!(worker.selected_owner_failure_for_test().await == Some(ToolOwnerFailureMetadata::Lifecycle));
            if resource == Resource::Storage {
                let other = if durable { AgentMode::Ephemeral } else { AgentMode::Durable };
                ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
            }
            while worker.is_loaded().await { tokio::task::yield_now().await; }
            worker.join_accepted_stops_for_test().await?;
            worker.retained_cleanup_for_test().await?;
            if let Some(refresh) = refresh { refresh.await?; }
            ensure!(!pending.is_ready().await && pending.get().await.is_none());
            info!(?resource, ?mode, ?signal,
                stop_elapsed = ?stop_started.elapsed(),
                "Typed quota stop physically unloaded promise Worker while service result stayed pending");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let executor = &quota.executor;
        let stopped = executor
            .get_oplog(&target.owned, OplogIndex::INITIAL)
            .await?;
        ensure!(
            history::promise_record(&stopped, &self.stored_key, &target.id, false, 0)?
                == Some(original.clone())
        );
        ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        let history = target.raw_history().await?;
        for entry in history.entries.values() {
            match entry {
                OplogEntry::Error {
                    kind,
                    entity_parent_start_index,
                    ..
                } => ensure!(
                    *kind == OplogErrorKind::Invocation && entity_parent_start_index.is_none()
                ),
                OplogEntry::Interrupted { .. } | OplogEntry::Exited { .. } => {
                    anyhow::bail!("unexpected lifecycle terminal: {entry:?}")
                }
                _ => {}
            }
        }
        let errors = history.errors();
        let suspends = history.suspends();
        if durable {
            ensure!(
                errors.is_empty() && suspends == 1,
                "{errors:?}, {suspends} suspends"
            );
            ensure!(!self.invocation.is_finished());
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            ensure!(
                within(
                    PROMISE_CALL_TIMEOUT,
                    "ephemeral invocation failure",
                    &mut self.invocation
                )
                .await??
                .is_err()
            );
        }
        executor
            .wait_for_status(
                &target.owned,
                if durable {
                    AgentStatus::Suspended
                } else {
                    AgentStatus::Failed
                },
                PROMISE_CALL_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    /// The closed window is charged at the admitted revision and stops accruing, while the
    /// promise stays pending and the worker stays unloaded.
    async fn check_settled_accounting(&self, pending: &PromiseHandle) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled,
            resource,
            durable,
            self.admitted_revision + u64::from(resource == Resource::Storage),
            quota.policy.period,
        )?;
        let settled_count = settled.len();
        info!(
            ?resource,
            ?mode,
            ?settled,
            "Stopped promise window accounting settled"
        );
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        ensure!(!pending.is_ready().await && pending.get().await.is_none());
        if durable {
            ensure!(!self.invocation.is_finished());
        }
        ensure!(!self.target.worker.is_loaded().await);
        if resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        quota.limits.run_batch_for_test().await;
        for update in &quota.registry.applied_updates()[settled_count..] {
            ensure!(
                update.fuel_delta == 0
                    && update.memory_gb_seconds_delta == 0
                    && update.memory_byte_nanoseconds_remainder == 0
                    && update.durable_storage_byte_seconds_delta == 0
                    && update.durable_storage_byte_nanoseconds_remainder == 0
                    && update.ephemeral_storage_byte_seconds_delta == 0
                    && update.ephemeral_storage_byte_nanoseconds_remainder == 0,
                "closed promise window accrued: {update:?}"
            );
        }
        Ok(())
    }

    /// The unloaded guest released its resident promise handle; a cold poll reaches storage
    /// and is still pending. Returns the new handle.
    async fn rehydrate(
        &self,
        promises: &Arc<dyn PromiseService>,
        original: &PromiseRecord,
        pending: PromiseHandle,
    ) -> anyhow::Result<PromiseHandle> {
        let retired_handle = pending.downgrade();
        drop(pending);
        ensure!(
            retired_handle.upgrade().is_none(),
            "unloaded guest must release its resident promise handle"
        );
        let pending_reads = self.storage_calls.calls("get-completed");
        let pending = promises
            .poll(
                self.quota.context.default_environment_id,
                original.promise.clone(),
            )
            .await?;
        ensure!(
            !pending.is_ready().await && pending.get().await.is_none(),
            "re-hydrated service state must still be pending"
        );
        ensure!(
            self.storage_calls.calls("get-completed") == pending_reads + 1,
            "cold promise poll must reach the observed dependency"
        );
        Ok(pending)
    }

    /// Completing the promise resumes the original durable invocation, and the completed
    /// history replays without promise storage calls.
    async fn recover_durable(
        &mut self,
        promises: &Arc<dyn PromiseService>,
        original: &PromiseRecord,
        pending: PromiseHandle,
    ) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let environment_id = self.quota.context.default_environment_id;
        ensure!(!pending.is_ready().await);
        ensure!(
            promises
                .complete(environment_id, original.promise.clone(), PAYLOAD.to_vec())
                .await?
        );
        ensure!(pending.is_ready().await && pending.get().await == Some(PAYLOAD.to_vec()));
        let resumed = within(
            GATE_TIMEOUT,
            "promise completion must resume the original invocation after the grant",
            &mut self.invocation,
        )
        .await???;
        ensure!(resumed.into_typed::<Vec<u8>>()? == PAYLOAD);
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let id = &self.target.id;
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::promise_record(&recovered, &self.stored_key, id, true, 1)?
                == Some(original.clone())
        );
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        ensure!(
            recovered
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
                .count()
                == 1
        );
        history::settled(&recovered)?;
        ensure!(
            executor
                .invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    METHOD,
                    data_value!()
                )
                .await?
                .into_typed::<Vec<u8>>()?
                == PAYLOAD
        );
        info!(
            ?resource,
            ?original,
            ?recovered,
            "Original promise wait repaired with one End, delivery and invocation Finished"
        );
        let worker = &self.target.worker;
        within(
            PROMISE_CALL_TIMEOUT,
            "idle eviction before completed promise replay",
            async {
                while !worker.stop_if_idle().await {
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
        let completed_handle = pending.downgrade();
        drop(pending);
        ensure!(
            completed_handle.upgrade().is_none(),
            "completed replay must not hide service reads behind a retained hydrated handle"
        );
        // The service registry holds only weak handles. Any repeated create, poll or
        // completion now reaches storage, even if it returns the same ID or payload.
        let labels = ["create", "get-completed", "complete"];
        let calls_before_replay = labels.map(|label| self.storage_calls.calls(label));
        ensure!(
            calls_before_replay.iter().all(|count| *count > 0),
            "promise dependency counters must observe live operations: {calls_before_replay:?}"
        );
        let fresh_key = IdempotencyKey::fresh();
        let healthy = within(
            PROMISE_CALL_TIMEOUT,
            "get_retry_policy_count invocation",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &fresh_key,
                "get_retry_policy_count",
                data_value!(),
            ),
        )
        .await??;
        let _ = healthy.into_typed::<u64>()?;
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::promise_record(&replayed, &self.stored_key, id, true, 1)?
                == Some(original.clone())
        );
        let stored_fresh_key = executor
            .external_invocation_key(id, &fresh_key, "get_retry_policy_count")
            .await?;
        history::invocation(&replayed, &stored_fresh_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (3, 3));
        history::settled(&replayed)?;
        let calls_after_replay = labels.map(|label| self.storage_calls.calls(label));
        ensure!(
            calls_after_replay == calls_before_replay,
            "completed promise replay touched storage: {labels:?}: {calls_before_replay:?} -> {calls_after_replay:?}"
        );
        info!(
            ?resource,
            ?labels,
            ?calls_before_replay,
            ?calls_after_replay,
            "Completed promise history reconstructed without create, result-read or completion storage calls"
        );
        Ok(())
    }

    /// Completing the promise does not revive the failed ephemeral invocation.
    async fn retry_ephemeral(
        &self,
        promises: &Arc<dyn PromiseService>,
        original: &PromiseRecord,
        pending: &PromiseHandle,
    ) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        ensure!(
            promises
                .complete(
                    self.quota.context.default_environment_id,
                    original.promise.clone(),
                    PAYLOAD.to_vec()
                )
                .await?
        );
        ensure!(pending.is_ready().await && pending.get().await == Some(PAYLOAD.to_vec()));
        ensure!(
            within(
                PROMISE_CALL_TIMEOUT,
                "retry of the failed ephemeral invocation",
                executor.invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    METHOD,
                    data_value!()
                )
            )
            .await?
            .is_err()
        );
        let failed = executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        ensure!(
            history::promise_record(&failed, &self.stored_key, &self.target.id, false, 0)?
                == Some(original.clone())
        );
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(
            failed
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count()
                == 1
        );
        ensure!(
            !failed
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
        );
        ensure!(!self.target.worker.is_loaded().await);
        Ok(())
    }
}
