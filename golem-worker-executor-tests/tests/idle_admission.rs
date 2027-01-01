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

//! Work that needs an idle agent and stops admission to get one: due automatic snapshots and
//! manual updates. Exercises the `SnapshotTally` agent of the shared `agent_sdk_rust` component,
//! which is not serial.

use crate::Tracing;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::worker::InvocationRejectionReason;
use golem_common::model::agent::{ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::component::{ComponentDto, ComponentRevision};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::{
    AgentEvent, AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, PromiseId, ScheduleId,
    ScheduledAction, ShardAssignment, ShardId, Timestamp,
};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::serialization::deserialize;
use golem_common::{agent_key, data_value};
use golem_service_base::model::UpdateDrainOptions;
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use golem_test_framework::dsl::invocation_error::InvocationErrorExt;
use golem_test_framework::dsl::{
    SETTLE_TIMEOUT, TestDsl, UpdateCounts, failed_updates, poll_until, within,
};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::{GolemConfig, SnapshotPolicy};
use golem_worker_executor::storage::scheduler::{ClaimedScheduledAction, SchedulerStorageError};
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor_test_utils::scheduler_storage_decorator::{
    InnerSchedulerStorage, SchedulerStorageDecorator,
};
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, ExecutorTest, LastUniqueId, PrecompiledComponent,
    Teardown, TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    WrappedBlobStorage,
};
use pretty_assertions::assert_eq;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const COMPONENT: &str = "golem_it_agent_sdk_rust_release";
/// A pause or a drain timeout that ends in no test: only an idle agent ends the wait.
const UNREACHED: Duration = Duration::from_secs(600);
/// The pause or the drain timeout of an agent that never becomes idle.
const SHORT: Duration = Duration::from_secs(3);
/// Added to a wait that must end after a deadline of the executor.
const CLOCK_MARGIN: Duration = Duration::from_millis(500);

/// The configuration of an executor that takes a snapshot every second invocation. The
/// constructor counts as one.
fn snapshot_every_second_invocation(config: &mut GolemConfig, pause: Duration) {
    config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 2 };
    config.snapshots.default_idle_admission_pause = pause;
}

/// The configuration of an executor that suspends a waiting agent soon.
fn suspend_soon(config: &mut GolemConfig) {
    config.suspend.suspend_after = Duration::from_secs(1);
}

/// The configuration of an executor that keeps a waiting agent loaded.
fn never_suspend(config: &mut GolemConfig) {
    config.suspend.suspend_after = UNREACHED;
}

/// Drains for at most `timeout`.
fn drain(timeout: Duration, cancel_in_flight: bool) -> UpdateDrainOptions {
    UpdateDrainOptions {
        timeout_nanos: Some(timeout.as_nanos() as u64),
        cancel_in_flight,
    }
}

/// A started `SnapshotTally` agent.
struct Tally {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    key: ParsedAgentKey,
    agent_id: OwnedAgentId,
}

/// Where the entries of an invocation lie in the agent's oplog.
struct InvocationEntries {
    started: OplogIndex,
    finished: OplogIndex,
    settled: OplogIndex,
}

impl Tally {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        agent_sdk_rust: &PrecompiledComponent,
        configure: impl Fn(&mut GolemConfig) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        Self::start_with_overrides(
            deps,
            last_unique_id,
            agent_sdk_rust,
            TestExecutorOverrides::configured(configure),
        )
        .await
    }

    async fn start_with_overrides(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        agent_sdk_rust: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(deps, last_unique_id, agent_sdk_rust, overrides)
            .await?;
        let key = agent_key!("SnapshotTally", "tally");
        let agent_id = executor.start_agent(&component.id, key.clone()).await?;
        Ok(Self {
            executor,
            component,
            key,
            agent_id,
        })
    }

    async fn restart(self) -> anyhow::Result<Self> {
        Ok(Self {
            executor: self.executor.restart(Teardown::Drop).await?,
            ..self
        })
    }

    /// Calls `method` and waits for its result.
    async fn call<T: FromSchema + Send>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.executor
            .invoke_and_await_typed(&self.component, &self.key, method, params)
            .await
    }

    /// Calls `method` and returns once the call is accepted.
    async fn accept(&self, method: &str, params: TypedSchemaValue) -> anyhow::Result<InvocationId> {
        let key = IdempotencyKey::fresh();
        self.executor
            .invoke_agent_with_key(&self.component, &self.key, &key, method, params)
            .await?;
        self.executor
            .external_invocation_key(&self.agent_id.agent_id, &key, method)
            .await
    }

    /// Calls `add_when_released` with a new promise, and returns once the call runs and waits for
    /// the promise.
    async fn hold(&self, amount: u64) -> anyhow::Result<Held> {
        let release: PromiseId = self.call("create_release", data_value!()).await?;
        let invocation = self
            .accept(
                "add_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
        self.wait_until_started(&invocation).await?;
        Ok(Held {
            release,
            invocation,
        })
    }

    async fn release(&self, release: &PromiseId) -> anyhow::Result<()> {
        self.executor
            .complete_promise(&self.component.environment_id, release, vec![1])
            .await?;
        Ok(())
    }

    async fn additions(&self) -> anyhow::Result<Vec<u64>> {
        self.call("additions", data_value!()).await
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .get_oplog(&self.agent_id, OplogIndex::INITIAL)
            .await
    }

    async fn wait_until_started(&self, invocation: &InvocationId) -> anyhow::Result<()> {
        self.executor
            .wait_for_oplog(
                &self.agent_id,
                SETTLE_TIMEOUT,
                format!("{invocation} to start"),
                |oplog| !oplog.invocation(invocation).started.is_empty(),
            )
            .await?;
        Ok(())
    }

    /// Waits until `invocation` finished with a result and settled, and gives its entries.
    async fn settled(&self, invocation: &InvocationId) -> anyhow::Result<InvocationEntries> {
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.agent_id,
                SETTLE_TIMEOUT,
                format!("{invocation} to settle"),
                |oplog| !oplog.invocation(invocation).settled.is_empty(),
            )
            .await?;
        let record = oplog.invocation(invocation);
        let ([started], [finished], [settled]) = (
            &record.started[..],
            &record.terminals[..],
            &record.settled[..],
        ) else {
            panic!("{invocation} runs once: {record:?}");
        };
        Ok(InvocationEntries {
            started: started.oplog_index,
            finished: finished.oplog_index,
            settled: settled.oplog_index,
        })
    }

    /// Waits until the oplog has `count` snapshots, and gives the last one.
    async fn snapshot(&self, count: usize) -> anyhow::Result<OplogIndex> {
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.agent_id,
                SETTLE_TIMEOUT,
                format!("{count} snapshots"),
                |oplog| oplog.snapshot_indexes().len() >= count,
            )
            .await?;
        let snapshots = oplog.snapshot_indexes();
        assert_eq!(snapshots.len(), count, "{}", oplog.describe());
        Ok(snapshots[count - 1])
    }

    /// Stores another revision of the component, with the same code.
    async fn new_revision(&self) -> anyhow::Result<ComponentRevision> {
        Ok(self
            .executor
            .update_component(&self.component.id, COMPONENT)
            .await?
            .revision)
    }

    async fn request_manual_update(
        &self,
        revision: ComponentRevision,
        drain: UpdateDrainOptions,
    ) -> anyhow::Result<OplogIndex> {
        self.executor
            .manual_update_worker_with_drain(&self.agent_id, revision, false, drain)
            .await
    }

    /// Requests a manual update that does not wake the agent.
    async fn request_manual_update_without_wakeup(
        &self,
        revision: ComponentRevision,
        drain: UpdateDrainOptions,
    ) -> anyhow::Result<OplogIndex> {
        self.executor
            .manual_update_worker_with_drain(&self.agent_id, revision, true, drain)
            .await
    }

    /// Waits until the loaded agent runs nothing. An invocation returns, and even settles, a
    /// little earlier.
    async fn loaded_and_idle(&self) -> anyhow::Result<()> {
        within(SETTLE_TIMEOUT, "the loaded agent to be idle", async {
            while self.executor.worker_eviction_class(&self.agent_id).await
                != Some(EvictionClass::LoadedIdle)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    }

    /// Waits until the agent is suspended and unloaded.
    async fn suspended(&self) -> anyhow::Result<()> {
        self.executor
            .wait_for_status(&self.agent_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
            .await?;
        within(SETTLE_TIMEOUT, "the suspended agent to unload", async {
            while self.executor.worker_is_loaded(&self.agent_id).await {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
    }

    /// Waits until the agent's one update ended, and checks that it succeeded.
    async fn updated_to(&self, revision: ComponentRevision) -> anyhow::Result<OplogIndex> {
        let metadata = self
            .executor
            .wait_for_update_counts(&self.agent_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
            .await?;
        assert_eq!(metadata.component_revision, revision);
        Ok(self
            .oplog()
            .await?
            .first_index_of(|entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_)))
            .expect("the update succeeded"))
    }

    /// The deadline that the start of the agent stored for the drain of its one update.
    async fn stored_drain_deadline(&self) -> anyhow::Result<Timestamp> {
        let deadlines = |oplog: &[PublicOplogEntryWithIndex]| {
            oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::UpdateDrainStarted(params) => Some(params.deadline),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let oplog = self
            .executor
            .wait_for_oplog(
                &self.agent_id,
                SETTLE_TIMEOUT,
                "the start of the drain",
                |oplog| !deadlines(oplog).is_empty(),
            )
            .await?;
        let [deadline] = deadlines(&oplog)[..] else {
            panic!("the drain starts once: {}", oplog.describe());
        };
        Ok(deadline)
    }

    /// Leaves work that waits for the returned promise and then adds `amount`, and whose
    /// invocation settled: the agent is busy, and its status shows no running invocation.
    async fn leave_settled_work(&self, amount: u64) -> anyhow::Result<PromiseId> {
        let release: PromiseId = self.call("create_release", data_value!()).await?;
        let owner = self
            .accept("add_after_wake", data_value!(release.clone(), amount))
            .await?;
        self.settled(&owner).await?;
        let waker = self.accept("wake_waiters", data_value!()).await?;
        self.settled(&waker).await?;
        Ok(release)
    }

    /// Waits until the agent added `amounts`.
    async fn added(&self, amounts: Vec<u64>) -> anyhow::Result<()> {
        poll_until(
            SETTLE_TIMEOUT,
            Duration::from_millis(25),
            "the additions",
            || async {
                let additions = self.additions().await?;
                Ok(if additions == amounts {
                    Ok(())
                } else {
                    Err(format!("{additions:?} instead of {amounts:?}"))
                })
            },
        )
        .await
    }

    /// Waits until the agent's one update failed because its drain timed out, and checks that the
    /// agent keeps its revision.
    async fn drain_timed_out(&self) -> anyhow::Result<()> {
        let metadata = self
            .executor
            .wait_for_update_counts(&self.agent_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
            .await?;
        let details = failed_updates(&metadata)
            .next()
            .and_then(|failure| failure.details.clone())
            .expect("the failed update has details");
        assert!(details.starts_with("update-drain-timeout: "), "{details}");
        assert_eq!(metadata.component_revision, self.component.revision);
        Ok(())
    }

    /// Restarts the executor, starts the agent with a call, and gives the error of the snapshot
    /// recovery that failed.
    async fn failed_snapshot_recovery(
        self,
        snapshot: OplogIndex,
    ) -> anyhow::Result<(Self, String)> {
        let tally = self.restart().await?;
        let mut events = tally.executor.capture_output(&tally.agent_id).await?;
        tally.additions().await?;
        let error = within(SETTLE_TIMEOUT, "the failed snapshot recovery", async {
            while let Some(event) = events.recv().await {
                if let Ok(AgentEvent::SnapshotRecoveryFailed {
                    snapshot_index,
                    error,
                    ..
                }) = AgentEvent::try_from(event)
                {
                    assert_eq!(snapshot_index, snapshot);
                    return error;
                }
            }
            panic!("the output ended without a failed snapshot recovery");
        })
        .await?;
        Ok((tally, error))
    }
}

/// An `add_when_released` invocation that waits for `release`.
struct Held {
    release: PromiseId,
    invocation: InvocationId,
}

/// Returns the receipt of a scheduled drain expiry only after the scheduler delivered and
/// acknowledged the expiry, or after [`SHORT`] when the delivery waits.
#[derive(Debug, Default)]
struct ExpiryBeforeReceipt {
    expiry: OnceLock<ScheduleId>,
    acknowledged: Notify,
}

#[async_trait]
impl SchedulerStorageDecorator for ExpiryBeforeReceipt {
    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: ScheduleId,
        due_at: jiff::Timestamp,
        shard_id: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        let expiry = matches!(
            deserialize::<ScheduledAction>(action).unwrap(),
            ScheduledAction::ExpireUpdateDrain { .. }
        );
        if expiry {
            self.expiry.set(schedule_id).unwrap();
        }
        inner.insert(schedule_id, due_at, shard_id, action).await?;
        if expiry {
            let _ = tokio::time::timeout(SHORT, self.acknowledged.notified()).await;
        }
        Ok(())
    }

    async fn ack(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let acknowledged = inner.ack(schedule_id, lease_owner, now).await?;
        if self.expiry.get() == Some(schedule_id) {
            self.acknowledged.notify_one();
        }
        Ok(acknowledged)
    }
}

/// A schedule that is not in the scheduler's storage yet.
#[derive(Debug)]
struct HeldSchedule {
    schedule_id: ScheduleId,
    due_at: jiff::Timestamp,
    shard_id: ShardId,
    action: Vec<u8>,
}

/// Keeps the first scheduled drain expiry from the scheduler until [`Self::deliver`].
#[derive(Debug, Default)]
struct HeldExpiry {
    expiry: OnceLock<ScheduleId>,
    held: Mutex<Option<HeldSchedule>>,
    delivering: AtomicBool,
    acknowledged: Notify,
}

impl HeldExpiry {
    /// Lets the scheduler deliver the expiry, and waits until it acknowledged the delivery.
    async fn deliver(&self) -> anyhow::Result<()> {
        assert!(self.held.lock().unwrap().is_some(), "an expiry is held");
        self.delivering.store(true, Ordering::Release);
        within(
            SETTLE_TIMEOUT,
            "the delivery of the expiry",
            self.acknowledged.notified(),
        )
        .await
    }
}

#[async_trait]
impl SchedulerStorageDecorator for HeldExpiry {
    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: ScheduleId,
        due_at: jiff::Timestamp,
        shard_id: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        if matches!(
            deserialize::<ScheduledAction>(action).unwrap(),
            ScheduledAction::ExpireUpdateDrain { .. }
        ) && self.expiry.set(schedule_id).is_ok()
        {
            *self.held.lock().unwrap() = Some(HeldSchedule {
                schedule_id,
                due_at,
                shard_id,
                action: action.to_vec(),
            });
            return Ok(());
        }
        inner.insert(schedule_id, due_at, shard_id, action).await
    }

    async fn claim_due(
        &self,
        inner: &InnerSchedulerStorage,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        lease_ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        if self.delivering.load(Ordering::Acquire) {
            let held = self.held.lock().unwrap().take();
            if let Some(held) = held {
                inner
                    .insert(held.schedule_id, held.due_at, held.shard_id, &held.action)
                    .await?;
            }
        }
        inner.claim_due(now, assignment, limit, lease_ttl).await
    }

    async fn ack(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let acknowledged = inner.ack(schedule_id, lease_owner, now).await?;
        if self.expiry.get() == Some(schedule_id) {
            self.acknowledged.notify_one();
        }
        Ok(acknowledged)
    }
}

/// Holds the next load of an invocation payload once it is armed.
#[derive(Debug, Default)]
struct PayloadLoadGate {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl BlobStorageDecorator for PayloadLoadGate {
    async fn get_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if matches!(namespace, BlobStorageNamespace::OplogPayload { .. })
            && self.armed.swap(false, Ordering::AcqRel)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        inner
            .get_raw_at(target_label, op_label, namespace, path)
            .await
    }
}

/// Fails the first read of one invocation payload: the next one that is stored after
/// [`Self::capture_next_store`].
#[derive(Debug, Default)]
struct FailingPayloadLoad {
    capturing: AtomicBool,
    path: OnceLock<PathBuf>,
    failed: AtomicBool,
}

impl FailingPayloadLoad {
    fn capture_next_store(&self) {
        self.capturing.store(true, Ordering::Release);
    }
}

#[async_trait]
impl BlobStorageDecorator for FailingPayloadLoad {
    async fn put_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if matches!(namespace, BlobStorageNamespace::OplogPayload { .. })
            && self.capturing.swap(false, Ordering::AcqRel)
        {
            self.path.set(path.to_path_buf()).unwrap();
        }
        inner
            .put_raw_at(target_label, op_label, namespace, path, data)
            .await
    }

    async fn get_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if self.path.get().is_some_and(|failing| **failing == **path)
            && !self.failed.swap(true, Ordering::AcqRel)
        {
            anyhow::bail!("injected failure of a payload read");
        }
        inner
            .get_raw_at(target_label, op_label, namespace, path)
            .await
    }
}

/// Waits until `deadline` of the executor passed.
async fn sleep_until_after(deadline: Timestamp) {
    let left = deadline
        .to_millis()
        .saturating_sub(Timestamp::now_utc().to_millis());
    tokio::time::sleep(Duration::from_millis(left) + CLOCK_MARGIN).await;
}

/// Checks that `accepted` was refused because the agent has too many pending invocations.
fn assert_pending_bound_full(accepted: anyhow::Result<InvocationId>) {
    let refused = accepted.expect_err("the pending bound is full");
    assert_eq!(
        refused
            .invocation_error()
            .expect("a typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::PendingBoundFull)
    );
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_due_snapshot_waits_for_the_background_work_of_a_returned_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, UNREACHED)
    })
    .await?;
    let release: PromiseId = tally.call("create_release", data_value!()).await?;
    tally.snapshot(1).await?;

    // The second of these invocations makes a snapshot due while the first one's work waits.
    let background = tally
        .accept("add_in_background", data_value!(release.clone(), 1u64))
        .await?;
    let sum: u64 = tally
        .call("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    assert_eq!(sum, 2);
    tally.release(&release).await?;

    let background = tally.settled(&background).await?;
    let snapshot = tally.snapshot(2).await?;
    assert!(
        snapshot > background.settled,
        "the snapshot at {snapshot} is before the end of the background work at {}",
        background.settled
    );

    let tally = tally.restart().await?;
    assert_eq!(tally.additions().await?, vec![2, 1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn calls_that_arrive_during_a_snapshot_pause_run_after_the_snapshot_in_arrival_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, UNREACHED)
    })
    .await?;
    let held = tally.hold(1).await?;
    tally.snapshot(1).await?;

    // Two invocations overlap the held one, and the second makes a snapshot due.
    for amount in [2u64, 3] {
        let _: u64 = tally
            .call("add_when_released", data_value!(None::<PromiseId>, amount))
            .await?;
    }
    let mut later = Vec::new();
    for amount in [4u64, 5, 6] {
        later.push(
            tally
                .accept("add_when_released", data_value!(None::<PromiseId>, amount))
                .await?,
        );
    }
    tally.release(&held.release).await?;

    let held = tally.settled(&held.invocation).await?;
    let snapshot = tally.snapshot(2).await?;
    assert!(held.settled < snapshot);
    let mut previous = snapshot;
    for invocation in &later {
        let entries = tally.settled(invocation).await?;
        assert!(
            previous < entries.started,
            "{invocation} started at {}, before {previous}",
            entries.started
        );
        previous = entries.started;
    }

    let tally = tally.restart().await?;
    assert_eq!(tally.additions().await?, vec![2, 3, 1, 4, 5, 6]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_agent_that_is_never_idle_goes_on_without_a_snapshot_after_each_pause(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, SHORT)
    })
    .await?;

    // The constructor and this invocation make the first snapshot due.
    let _: () = tally.call("start_interval", data_value!(10u64)).await?;
    let add = |amount: u64| data_value!(None::<PromiseId>, amount);
    // Both run after the first pause, and the second one makes the next snapshot due.
    let first = tally.accept("add_when_released", add(1)).await?;
    tally.settled(&first).await?;
    let second = tally.accept("add_when_released", add(2)).await?;
    let second = tally.settled(&second).await?;
    let third = tally.accept("add_when_released", add(3)).await?;
    let third = tally.settled(&third).await?;

    let oplog = tally.oplog().await?;
    let time = |index: OplogIndex| {
        oplog
            .iter()
            .find(|entry| entry.oplog_index == index)
            .map(|entry| entry.entry.timestamp().to_millis())
            .expect("the oplog has the entry")
    };
    let second_pause = time(third.started) - time(second.finished);
    // The clock of an entry is in milliseconds, and the pause starts a little after the result.
    assert!(
        second_pause + 100 >= SHORT.as_millis() as u64,
        "the third invocation started {second_pause} ms after the second returned"
    );
    assert_eq!(oplog.snapshot_indexes(), vec![], "{}", oplog.describe());

    let tally = tally.restart().await?;
    assert_eq!(tally.additions().await?, vec![1, 2, 3]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn calls_that_arrive_during_a_snapshot_pause_count_against_the_pending_bound(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, UNREACHED);
        config.limits.max_pending_invocations_per_agent = NonZeroUsize::new(1).unwrap();
    })
    .await?;
    let held = tally.hold(1).await?;
    tally.snapshot(1).await?;
    for amount in [2u64, 3] {
        let _: u64 = tally
            .call("add_when_released", data_value!(None::<PromiseId>, amount))
            .await?;
    }

    let add = |amount: u64| data_value!(None::<PromiseId>, amount);
    let pending = tally.accept("add_when_released", add(4)).await?;
    assert_pending_bound_full(tally.accept("add_when_released", add(5)).await);

    tally.release(&held.release).await?;
    tally.settled(&pending).await?;
    assert_eq!(tally.additions().await?, vec![2, 3, 1, 4]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_waits_for_the_running_invocations_and_holds_later_ones(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        config.limits.max_pending_invocations_per_agent = NonZeroUsize::new(1).unwrap();
    })
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    tally
        .request_manual_update(revision, drain(UNREACHED, false))
        .await?;
    let add = |amount: u64| data_value!(None::<PromiseId>, amount);
    let later = tally.accept("add_when_released", add(2)).await?;
    assert_pending_bound_full(tally.accept("add_when_released", add(3)).await);
    tally.release(&held.release).await?;

    let updated_at = tally.updated_to(revision).await?;
    let held = tally.settled(&held.invocation).await?;
    let later = tally.settled(&later).await?;
    let saved_at = tally
        .oplog()
        .await?
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update saved a snapshot");
    assert!(held.settled < saved_at);
    assert!(updated_at < later.started);

    let tally = tally.restart().await?;
    assert_eq!(tally.additions().await?, vec![1, 2]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_fails_when_its_drain_times_out_and_the_agent_goes_on(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |_| {}).await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    tally
        .request_manual_update(revision, drain(SHORT, false))
        .await?;
    tally.drain_timed_out().await?;

    // Admission resumed: an invocation runs beside the one that the drain waited for.
    let sum: u64 = tally
        .call("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    assert_eq!(sum, 2);
    tally.release(&held.release).await?;
    tally.settled(&held.invocation).await?;

    let tally = tally.restart().await?;
    assert_eq!(tally.additions().await?, vec![2, 1]);
    tally.drain_timed_out().await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_drain_that_expires_before_its_update_is_accepted_times_out(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(
                Arc::new(ExpiryBeforeReceipt::default()).wrap_scheduler_storage(),
            ),
            ..Default::default()
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    tally
        .request_manual_update(revision, drain(Duration::ZERO, false))
        .await?;
    tally.drain_timed_out().await?;

    let sum: u64 = tally
        .call("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    assert_eq!(sum, 2);
    tally.release(&held.release).await?;
    tally.settled(&held.invocation).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_expiry_before_an_idle_loaded_agent_starts_its_update_does_not_fail_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let expiry = Arc::new(HeldExpiry::default());
    let gate = Arc::new(PayloadLoadGate::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(expiry.clone().wrap_scheduler_storage()),
            wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
            // Every payload is a blob, so the start of the update loads one.
            ..TestExecutorOverrides::configured(|config| config.oplog.max_payload_size = 0)
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    assert_eq!(tally.additions().await?, Vec::<u64>::new());
    tally.loaded_and_idle().await?;

    gate.armed.store(true, Ordering::Release);
    tally
        .request_manual_update(revision, drain(Duration::ZERO, false))
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the update to load its payload",
        gate.entered.notified(),
    )
    .await?;
    expiry.deliver().await?;
    gate.release.notify_one();

    tally.updated_to(revision).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_late_expiry_does_not_extend_the_drain(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let expiry = Arc::new(HeldExpiry::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(expiry.clone().wrap_scheduler_storage()),
            ..Default::default()
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    tally
        .request_manual_update(revision, drain(SHORT, false))
        .await?;
    tokio::time::sleep(SHORT + CLOCK_MARGIN).await;
    tally.release(&held.release).await?;
    tally.drain_timed_out().await?;

    expiry.deliver().await?;
    tally.drain_timed_out().await?;
    assert_eq!(tally.additions().await?, vec![1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_expiry_of_an_applied_update_does_not_start_the_agent_for_a_later_one(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let expiry = Arc::new(HeldExpiry::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(expiry.clone().wrap_scheduler_storage()),
            ..Default::default()
        },
    )
    .await?;
    let first = tally.new_revision().await?;
    let second = tally.new_revision().await?;
    tally
        .request_manual_update(first, drain(SHORT, false))
        .await?;
    tally.updated_to(first).await?;
    tally
        .executor
        .stop_when_idle(&tally.agent_id, SETTLE_TIMEOUT)
        .await?;

    tally
        .request_manual_update_without_wakeup(second, drain(UNREACHED, false))
        .await?;
    expiry.deliver().await?;
    let applied = tally
        .executor
        .wait_for_update_counts(&tally.agent_id, UpdateCounts::new(0, 2, 0), SHORT)
        .await;
    assert!(applied.is_err(), "the expiry started the agent");
    assert!(!tally.executor.worker_is_loaded(&tally.agent_id).await);

    assert_eq!(tally.additions().await?, Vec::<u64>::new());
    let metadata = tally
        .executor
        .wait_for_update_counts(&tally.agent_id, UpdateCounts::new(0, 2, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, second);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn the_drain_of_an_update_without_wakeup_starts_when_the_agent_wakes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timeout = SHORT * 3;
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, suspend_soon).await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;
    tally.suspended().await?;

    tally
        .request_manual_update_without_wakeup(revision, drain(timeout, false))
        .await?;
    tokio::time::sleep(timeout + CLOCK_MARGIN).await;
    let metadata = tally
        .executor
        .wait_for_update_counts(&tally.agent_id, UpdateCounts::new(1, 0, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.status, AgentStatus::Suspended);
    assert!(!tally.executor.worker_is_loaded(&tally.agent_id).await);

    tally.release(&held.release).await?;
    tally.updated_to(revision).await?;
    assert_eq!(tally.additions().await?, vec![1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_update_without_wakeup_times_out_when_the_woken_agent_stays_busy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, suspend_soon).await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;
    tally.suspended().await?;

    tally
        .request_manual_update_without_wakeup(revision, drain(SHORT, false))
        .await?;
    // The call wakes the agent, and the drain holds it.
    let later = tally
        .accept("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    tally.drain_timed_out().await?;
    tally.settled(&later).await?;

    tally.release(&held.release).await?;
    tally.settled(&held.invocation).await?;
    assert_eq!(tally.additions().await?, vec![2, 1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_update_without_wakeup_requests_its_cancels_when_the_agent_wakes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, suspend_soon).await?;
    let revision = tally.new_revision().await?;
    let never: PromiseId = tally.call("create_release", data_value!()).await?;
    let running = tally
        .accept("add_unless_cancelled", data_value!(never, 1u64))
        .await?;
    tally.wait_until_started(&running).await?;
    tally.suspended().await?;

    let admission = tally
        .request_manual_update_without_wakeup(revision, drain(UNREACHED, true))
        .await?;
    tokio::time::sleep(SHORT).await;
    assert!(!tally.executor.worker_is_loaded(&tally.agent_id).await);
    let oplog = tally.oplog().await?;
    assert_eq!(
        oplog.last().map(|entry| entry.oplog_index),
        Some(admission),
        "{}",
        oplog.describe()
    );

    // The call wakes the agent and runs after the update.
    assert_eq!(tally.additions().await?, Vec::<u64>::new());
    tally.updated_to(revision).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_restart_does_not_extend_the_drain_of_an_update_without_wakeup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let timeout = SHORT * 3;
    // The expiry is never delivered, so only the stored deadline ends the drain.
    let expiry = Arc::new(HeldExpiry::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(expiry.clone().wrap_scheduler_storage()),
            ..TestExecutorOverrides::configured(suspend_soon)
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;
    tally.suspended().await?;

    tally
        .request_manual_update_without_wakeup(revision, drain(timeout, false))
        .await?;
    // The call wakes the agent, and the drain holds it.
    let later = tally
        .accept("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    let deadline = tally.stored_drain_deadline().await?;
    // A drain that started again at the restart would end this much later.
    tokio::time::sleep(SHORT * 2).await;
    let tally = tally.restart().await?;
    sleep_until_after(deadline).await;
    tally.release(&held.release).await?;

    tally.drain_timed_out().await?;
    assert_eq!(tally.stored_drain_deadline().await?, deadline);
    tally.settled(&held.invocation).await?;
    tally.settled(&later).await?;
    assert_eq!(tally.additions().await?.len(), 2);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_due_snapshot_runs_after_a_manual_update_that_waits_for_the_same_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, UNREACHED)
    })
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;
    let first_snapshot = tally.snapshot(1).await?;
    // Two invocations overlap the held one, and the second makes a snapshot due.
    for amount in [2u64, 3] {
        let _: u64 = tally
            .call("add_when_released", data_value!(None::<PromiseId>, amount))
            .await?;
    }

    tally
        .request_manual_update(revision, drain(UNREACHED, false))
        .await?;
    tally.release(&held.release).await?;
    tally.updated_to(revision).await?;

    let oplog = tally.oplog().await?;
    let saved_at = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update saved a snapshot");
    let before_the_update: Vec<_> = oplog
        .snapshot_indexes()
        .into_iter()
        .filter(|snapshot| *snapshot < saved_at)
        .collect();
    assert_eq!(
        before_the_update,
        vec![first_snapshot],
        "{}",
        oplog.describe()
    );
    assert_eq!(tally.additions().await?, vec![2, 3, 1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_times_out_while_recovered_background_work_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, never_suspend).await?;
    let revision = tally.new_revision().await?;
    let release = tally.leave_settled_work(1).await?;
    let tally = tally.restart().await?;

    tally
        .request_manual_update(revision, drain(SHORT, false))
        .await?;
    tally.drain_timed_out().await?;

    let sum: u64 = tally
        .call("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    assert_eq!(sum, 2);
    tally.release(&release).await?;
    tally.added(vec![2, 1]).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_times_out_after_an_agent_with_background_work_suspended(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, suspend_soon).await?;
    let revision = tally.new_revision().await?;
    let release = tally.leave_settled_work(1).await?;

    tally
        .request_manual_update(revision, drain(SHORT * 2, false))
        .await?;
    // Nothing else wakes the agent, so only the timeout can end the update.
    tally.suspended().await?;
    tally.drain_timed_out().await?;

    tally.release(&release).await?;
    tally.added(vec![1]).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_drain_that_expired_before_the_recovery_times_out_while_recovered_work_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The expiry is never delivered, as if it came during the replay and found no work.
    let expiry = Arc::new(HeldExpiry::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(expiry.clone().wrap_scheduler_storage()),
            ..Default::default()
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    let release = tally.leave_settled_work(1).await?;
    tally
        .request_manual_update(revision, drain(SHORT, false))
        .await?;
    tokio::time::sleep(SHORT + CLOCK_MARGIN).await;
    let tally = tally.restart().await?;

    tally.drain_timed_out().await?;
    tally.release(&release).await?;
    tally.added(vec![1]).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_failed_payload_read_does_not_lose_the_timeout_of_an_update_without_wakeup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let failure = Arc::new(FailingPayloadLoad::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_blob_storage: Some(failure.clone().wrap_blob_storage()),
            ..TestExecutorOverrides::configured(|config| {
                suspend_soon(config);
                // Every payload is a blob, so the start of the drain loads one.
                config.oplog.max_payload_size = 0;
            })
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;
    tally.suspended().await?;

    failure.capture_next_store();
    tally
        .request_manual_update_without_wakeup(revision, drain(SHORT, false))
        .await?;
    let later = tally
        .accept("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;

    tally.drain_timed_out().await?;
    assert!(
        failure.failed.load(Ordering::Acquire),
        "no read of the update's payload failed"
    );
    tally.settled(&later).await?;
    tally.release(&held.release).await?;
    tally.settled(&held.invocation).await?;
    assert_eq!(tally.additions().await?, vec![2, 1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_holds_an_invocation_that_was_selected_before_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let gate = Arc::new(PayloadLoadGate::default());
    let tally = Tally::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_rust,
        TestExecutorOverrides {
            wrap_blob_storage: Some(gate.clone().wrap_blob_storage()),
            // Every payload is a blob, so the start of an invocation loads one.
            ..TestExecutorOverrides::configured(|config| config.oplog.max_payload_size = 0)
        },
    )
    .await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    gate.armed.store(true, Ordering::Release);
    let selected = tally
        .accept("add_when_released", data_value!(None::<PromiseId>, 2u64))
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the selected invocation to load its payload",
        gate.entered.notified(),
    )
    .await?;
    tally
        .request_manual_update(revision, drain(UNREACHED, false))
        .await?;
    gate.release.notify_one();
    tally.release(&held.release).await?;

    let updated_at = tally.updated_to(revision).await?;
    let selected = tally.settled(&selected).await?;
    assert!(
        updated_at < selected.started,
        "the invocation started at {}, before the update at {updated_at}",
        selected.started
    );
    assert_eq!(tally.additions().await?, vec![1, 2]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_revert_to_the_admission_of_a_timed_out_update_does_not_drain_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |_| {}).await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;
    let admission = tally
        .request_manual_update(revision, drain(SHORT, false))
        .await?;
    tally.drain_timed_out().await?;

    tally
        .executor
        .revert(
            &tally.agent_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: admission,
            }),
        )
        .await?;

    // The held invocation still waits, so a restored drain would hold this call.
    let sum: u64 = within(
        SETTLE_TIMEOUT,
        "a call beside the held invocation",
        tally.call("add_when_released", data_value!(None::<PromiseId>, 2u64)),
    )
    .await??;
    assert_eq!(sum, 2);
    tally.release(&held.release).await?;
    tally.settled(&held.invocation).await?;
    assert_eq!(tally.additions().await?, vec![2, 1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_that_cancels_in_flight_applies_when_the_code_honours_the_requests(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |_| {}).await?;
    let revision = tally.new_revision().await?;
    let never: PromiseId = tally.call("create_release", data_value!()).await?;

    let running = tally
        .accept("add_unless_cancelled", data_value!(never, 1u64))
        .await?;
    tally.wait_until_started(&running).await?;
    let _: () = tally
        .call("add_in_background_when_cancelled", data_value!(2u64))
        .await?;

    tally
        .request_manual_update(revision, drain(UNREACHED, true))
        .await?;
    tally.updated_to(revision).await?;

    // The running invocation stopped before its effect, and the background work saw the request.
    assert_eq!(tally.additions().await?, vec![2]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_manual_update_that_cancels_in_flight_stops_no_code_that_ignores_the_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |_| {}).await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    tally
        .request_manual_update(revision, drain(SHORT, true))
        .await?;
    tally.drain_timed_out().await?;

    tally.release(&held.release).await?;
    tally.settled(&held.invocation).await?;
    assert_eq!(tally.additions().await?, vec![1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn an_automatic_update_applies_while_an_invocation_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |_| {}).await?;
    let revision = tally.new_revision().await?;
    let held = tally.hold(1).await?;

    tally
        .executor
        .auto_update_worker(&tally.agent_id, revision, false)
        .await?;
    let updated_at = tally.updated_to(revision).await?;
    tally.release(&held.release).await?;

    let held = tally.settled(&held.invocation).await?;
    assert!(held.started < updated_at && updated_at < held.finished);
    assert_eq!(tally.additions().await?, vec![1]);
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_divergence_after_a_snapshot_with_a_parked_task_names_the_parked_task(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, UNREACHED)
    })
    .await?;

    // The task that waits on in-guest state does not keep the agent busy.
    let _: () = tally.call("leave_waiter", data_value!()).await?;
    let snapshot = tally.snapshot(1).await?;
    assert_eq!(parked_invocations(&tally.oplog().await?), vec![1]);

    // The woken task makes a host call that a replay from the snapshot cannot make.
    let _: () = tally.call("wake_waiters", data_value!()).await?;
    tally
        .executor
        .wait_for_oplog(
            &tally.agent_id,
            SETTLE_TIMEOUT,
            "the woken task to receive its promise",
            |oplog| {
                oplog.iter().any(|entry| {
                    entry.oplog_index > snapshot
                        && matches!(entry.entry, PublicOplogEntry::CompletionDelivered(_))
                })
            },
        )
        .await?;
    let (tally, error) = tally.failed_snapshot_recovery(snapshot).await?;
    assert!(
        error.contains("1 invocation(s) had tasks that waited only on in-guest state"),
        "{error}"
    );
    assert_eq!(tally.additions().await?, Vec::<u64>::new());
    Ok(())
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_divergence_after_a_snapshot_without_a_parked_task_names_no_parked_task(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let tally = Tally::start(deps, last_unique_id, agent_sdk_rust, |config| {
        snapshot_every_second_invocation(config, UNREACHED)
    })
    .await?;

    let _: () = tally.call("leave_note", data_value!()).await?;
    let snapshot = tally.snapshot(1).await?;
    assert_eq!(parked_invocations(&tally.oplog().await?), vec![0]);

    // The snapshot misses the note, so a replay from it makes no host call here.
    let _: () = tally.call("create_promise_for_note", data_value!()).await?;
    let (_tally, error) = tally.failed_snapshot_recovery(snapshot).await?;
    assert!(
        error.contains("diverged from the recorded oplog"),
        "{error}"
    );
    assert!(!error.contains("in-guest state"), "{error}");
    Ok(())
}

/// How many invocations had parked tasks at each snapshot, in oplog order.
fn parked_invocations(oplog: &[PublicOplogEntryWithIndex]) -> Vec<u32> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(params) => Some(params.parked_invocations),
            _ => None,
        })
        .collect()
}
