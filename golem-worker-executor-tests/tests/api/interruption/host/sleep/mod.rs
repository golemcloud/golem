mod history;

use super::*;
use anyhow::ensure;
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, OplogErrorKind};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, QuotaHarness, QuotaSetup, QuotaTarget, Resource, check_accounting,
    ensure_ephemeral_stop_error,
};

const GUEST_SLEEP: Duration = Duration::from_secs(20);
const STOP_BOUND: Duration = Duration::from_secs(8);
/// How long one step after the stop waits: an invocation result, a status, an idle eviction.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long each wait of the cleanup after a failed phase takes at most.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// The voluntary suspend grace, long enough that only the quota stop suspends the sleep.
const VOLUNTARY_SUSPEND_GRACE: Duration = Duration::from_secs(300);
/// The margin past the recorded deadline of each wait for the durable sleep's deadline.
const DEADLINE_MARGIN: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Abi {
    P2,
    P3,
}

impl Abi {
    fn method(self) -> &'static str {
        match self {
            Self::P2 => "sleep",
            Self::P3 => "sleep_p3",
        }
    }

    fn check_result(self, result: AgentResult) -> anyhow::Result<()> {
        match self {
            Self::P2 => ensure!(result.into_typed::<Result<(), String>>()? == Ok(())),
            Self::P3 => ensure!(result.into_typed::<bool>()?),
        }
        Ok(())
    }
}

/// A guest sleep whose clock wait is open while a monthly quota stop arrives.
struct PendingSleep {
    quota: QuotaHarness,
    abi: Abi,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    admitted_revision: u64,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
}

pub(super) async fn pending_sleep(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
    abi: Abi,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::managed(resource)
        .configure(|config| {
            // Isolate quota interruption from voluntary scheduling, without changing the guest clock.
            config.suspend.wait_suspend_grace = VOLUNTARY_SUSPEND_GRACE;
            assert!(config.suspend.ephemeral_max_sleep > GUEST_SLEEP);
        })
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .idle_seed(&component, agent_key!("Clock", "sleep-seed"))
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Clock", "monthly-sleep")
    } else {
        agent_key!("EphemeralClock", "monthly-sleep")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, abi.method())
        .await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, abi.method())
        .await?;
    let admitted_revision = quota.registry.current_limits().monthly_policy_revision;
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    abi.method(),
                    data_value!(GUEST_SLEEP.as_secs()),
                )
                .await
        }
    });
    let mut scenario = PendingSleep {
        quota,
        abi,
        component,
        name,
        key,
        stored_key,
        target,
        admitted_revision,
        invocation,
    };
    let result = scenario.run().await;
    let PendingSleep {
        quota,
        target,
        mut invocation,
        ..
    } = scenario;
    if result.is_err() {
        let _ =
            tokio::time::timeout(CLEANUP_TIMEOUT, quota.executor.interrupt(&target.owned)).await;
        let _ = tokio::time::timeout(
            CLEANUP_TIMEOUT,
            target.worker.join_accepted_stops_for_test(),
        )
        .await;
        let _ =
            tokio::time::timeout(CLEANUP_TIMEOUT, target.worker.retained_cleanup_for_test()).await;
        if !invocation.is_finished()
            && tokio::time::timeout(CLEANUP_TIMEOUT, &mut invocation)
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

impl PendingSleep {
    async fn run(&mut self) -> anyhow::Result<()> {
        let original = self.reach_open_sleep().await?;
        self.stop_before_deadline(original).await?;
        self.check_stopped(original).await?;
        self.settle_closed_window(original).await?;
        if self.target.durable() {
            self.recover_durable(original).await
        } else {
            self.check_ephemeral_failure(original).await
        }
    }

    /// Runs the guest until its clock input is recorded and its sleep wait is open.
    async fn reach_open_sleep(&self) -> anyhow::Result<history::SleepRecord> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let abi = self.abi;
        let invocation = &self.invocation;
        spin_until(
            GATE_TIMEOUT,
            "committed open sleep Start",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if let Some(record) = history::sleep_record(&entries, stored_key, abi, false)? {
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    info!(
                        ?abi,
                        ?entries,
                        ?record,
                        "Committed clock input and open sleep wait under one unfinished method"
                    );
                    return Ok(Ok(record));
                }
                ensure!(
                    !invocation.is_finished(),
                    "guest returned before open clock wait: {entries:?}"
                );
                Ok(Err("no open sleep wait".to_string()))
            },
        )
        .await
    }

    /// Exhausts the quota while the original sleep remains pending; the stop unloads the
    /// worker before the guest deadline.
    async fn stop_before_deadline(&self, original: history::SleepRecord) -> anyhow::Result<()> {
        let quota = &self.quota;
        let worker = &self.target.worker;
        let owned = &self.target.owned;
        let resource = quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let abi = self.abi;
        let policy = &quota.policy;
        let mut raw = worker.raw_interrupt_for_test();
        let account = quota
            .limits
            .initialize_account(quota.context.account_id)
            .await?;
        ensure!(worker.is_loaded().await);
        ensure!(!self.invocation.is_finished());
        ensure!(
            original.deadline > history::unix_nanos() + STOP_BOUND.as_nanos() as u64,
            "setup left too little time to prove stop before guest deadline: {original:?}"
        );
        let stop_started = std::time::Instant::now();
        // Apply exhaustion while the original sleep remains pending. This bounds a hang,
        // not the product's quota-detection latency.
        within(STOP_BOUND, "quota stop and physical settlement exceeded 8s bound", async {
            if resource == Resource::Storage {
                allocate_storage_with_billing_refresh(owned, &quota.limits, &quota.registry, policy, durable).await?;
            }
            let mut exhausted = policy.clone();
            match resource {
                Resource::Memory => exhausted.available_memory_gb_seconds = 0,
                Resource::Compute => exhausted.available_fuel = 0,
                Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
                Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
            }
            let refresh = quota.set_policy(exhausted).await?;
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
            refresh.await?;
            ensure!(history::unix_nanos() < original.deadline, "quota stop must precede guest readiness");
            info!(?abi, ?resource, ?mode, ?signal,
                stop_elapsed = ?stop_started.elapsed(), remaining_nanos = original.deadline - history::unix_nanos(),
                "Typed quota stop physically unloaded sleep Worker before real guest deadline");
            Ok::<_, anyhow::Error>(())
        }).await??;
        Ok(())
    }

    /// The stopped oplog keeps the original sleep record with no terminal; a durable stop
    /// suspends, an ephemeral stop fails the invocation.
    async fn check_stopped(&mut self, original: history::SleepRecord) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let resource = self.quota.resource;
        let durable = self.target.durable();
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::sleep_record(&stopped, &self.stored_key, self.abi, false)? == Some(original)
        );
        ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        let history = self.target.raw_history().await?;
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
                    STEP_TIMEOUT,
                    "ephemeral invocation failure",
                    &mut self.invocation
                )
                .await??
                .is_err()
            );
        }
        executor
            .wait_for_status(
                owned,
                if durable {
                    AgentStatus::Suspended
                } else {
                    AgentStatus::Failed
                },
                STEP_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    /// The stopped window is charged at its revision and stops accruing, also past the
    /// recorded deadline of a durable sleep; then the quota is granted again.
    async fn settle_closed_window(&mut self, original: history::SleepRecord) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        let durable = self.target.durable();
        let registry = &quota.registry;
        flush_stopped_usage(&quota.limits, registry, resource).await?;
        let settled = registry.applied_updates();
        check_accounting(
            &settled,
            resource,
            durable,
            self.admitted_revision + u64::from(resource == Resource::Storage),
            quota.policy.period,
        )?;
        let settled_count = settled.len();
        info!(abi = ?self.abi, ?resource, mode = ?self.target.mode, ?settled, "Stopped sleep window accounting settled");
        // Wait out the real recorded deadline with no Store. Restarting a fresh duration on
        // reconstruction would miss the five-second completion bound below by a wide margin.
        if durable {
            // Recheck the wall clock after each monotonic wait in case the clocks diverge.
            loop {
                let remaining = original.deadline.saturating_sub(history::unix_nanos());
                tokio::time::sleep(Duration::from_nanos(remaining) + DEADLINE_MARGIN).await;
                if history::unix_nanos() >= original.deadline {
                    break;
                }
            }
            ensure!(history::unix_nanos() >= original.deadline);
            ensure!(!self.invocation.is_finished());
        } else {
            tokio::time::sleep(ACCRUAL_SETTLE).await;
        }
        ensure!(!self.target.worker.is_loaded().await);
        if resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        quota.limits.run_batch_for_test().await;
        for update in &registry.applied_updates()[settled_count..] {
            ensure!(
                update.fuel_delta == 0
                    && update.memory_gb_seconds_delta == 0
                    && update.memory_byte_nanoseconds_remainder == 0
                    && update.durable_storage_byte_seconds_delta == 0
                    && update.durable_storage_byte_nanoseconds_remainder == 0
                    && update.ephemeral_storage_byte_seconds_delta == 0
                    && update.ephemeral_storage_byte_nanoseconds_remainder == 0,
                "closed sleep window accrued: {update:?}"
            );
        }
        let mut grant = quota.policy.clone();
        if resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
            grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        }
        quota.set_policy(grant).await?.await?;
        Ok(())
    }

    /// The resumed sleep keeps its expired original deadline and finishes once; a completed
    /// replay keeps the clock input, and a fresh invocation succeeds.
    async fn recover_durable(&mut self, original: history::SleepRecord) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let worker = &self.target.worker;
        let abi = self.abi;
        let resource = self.quota.resource;
        let resume_started = std::time::Instant::now();
        executor.resume(owned, false).await?;
        let resumed = within(
            STEP_TIMEOUT,
            "sleep must retain its expired original deadline, not start another duration",
            &mut self.invocation,
        )
        .await???;
        abi.check_result(resumed)?;
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::sleep_record(&recovered, &self.stored_key, abi, true)? == Some(original),
            "replay changed recorded now, duration or original wait identity"
        );
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        history::settled(&recovered)?;
        abi.check_result(
            executor
                .invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    abi.method(),
                    data_value!(GUEST_SLEEP.as_secs()),
                )
                .await?,
        )?;
        info!(?abi, ?resource, ?original, resume_elapsed = ?resume_started.elapsed(), ?recovered,
            "Original clock input and deadline replayed; retained wait ended and invocation finished once");
        within(
            STEP_TIMEOUT,
            "idle eviction before completed clock replay",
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
        let fresh_key = IdempotencyKey::fresh();
        let healthy = within(
            STEP_TIMEOUT,
            "fresh healthcheck",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &fresh_key,
                "healthcheck",
                data_value!(),
            ),
        )
        .await??;
        ensure!(healthy.into_typed::<bool>()?);
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(history::sleep_record(&replayed, &self.stored_key, abi, true)? == Some(original));
        let stored_fresh_key = executor
            .external_invocation_key(&self.target.id, &fresh_key, "healthcheck")
            .await?;
        history::invocation(&replayed, &stored_fresh_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (3, 3));
        history::settled(&replayed)?;
        Ok(())
    }

    /// The failed ephemeral invocation stays failed under the same key.
    async fn check_ephemeral_failure(&self, original: history::SleepRecord) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        ensure!(
            within(
                STEP_TIMEOUT,
                "same-key ephemeral retry",
                executor.invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    self.abi.method(),
                    data_value!(GUEST_SLEEP.as_secs())
                )
            )
            .await?
            .is_err()
        );
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(
            history::sleep_record(&failed, &self.stored_key, self.abi, false)? == Some(original)
        );
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(failed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 1);
        ensure!(
            !failed
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
        );
        ensure!(!self.target.worker.is_loaded().await);
        Ok(())
    }
}

mod p2 {
    use super::*;
    use golem_common::model::agent::AgentMode;
    use test_r::test;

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
                crate::api::interruption::host::sleep::pending_sleep(
                    last_unique_id,
                    deps,
                    host_api_tests,
                    support::Resource::$resource,
                    AgentMode::$mode,
                    crate::api::interruption::host::sleep::Abi::P2,
                )
                .await
            }
        };
    }

    pending_case!(durable_p2_sleep_memory_quota, Memory, Durable);
    pending_case!(ephemeral_p2_sleep_memory_quota, Memory, Ephemeral);
    pending_case!(durable_p2_sleep_compute_quota_prepaid, Compute, Durable);
    pending_case!(ephemeral_p2_sleep_compute_quota_prepaid, Compute, Ephemeral);
    #[cfg(target_os = "linux")]
    mod storage {
        use super::*;
        use test_r::test;

        pending_case!(durable_p2_sleep_managed_xfs_storage_quota, Storage, Durable);
        pending_case!(
            ephemeral_p2_sleep_managed_xfs_storage_quota,
            Storage,
            Ephemeral
        );
    }
}

mod p3 {
    use super::*;
    use golem_common::model::agent::AgentMode;
    use test_r::test;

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
                crate::api::interruption::host::sleep::pending_sleep(
                    last_unique_id,
                    deps,
                    host_api_tests,
                    support::Resource::$resource,
                    AgentMode::$mode,
                    crate::api::interruption::host::sleep::Abi::P3,
                )
                .await
            }
        };
    }

    pending_case!(durable_p3_sleep_memory_quota, Memory, Durable);
    pending_case!(ephemeral_p3_sleep_memory_quota, Memory, Ephemeral);
    pending_case!(durable_p3_sleep_compute_quota_prepaid, Compute, Durable);
    pending_case!(ephemeral_p3_sleep_compute_quota_prepaid, Compute, Ephemeral);
    #[cfg(target_os = "linux")]
    mod storage {
        use super::*;
        use test_r::test;

        pending_case!(durable_p3_sleep_managed_xfs_storage_quota, Storage, Durable);
        pending_case!(
            ephemeral_p3_sleep_managed_xfs_storage_quota,
            Storage,
            Ephemeral
        );
    }
}
