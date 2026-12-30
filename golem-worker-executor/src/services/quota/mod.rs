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

use super::golem_config::QuotaServiceConfig;
use async_trait::async_trait;

use golem_common::model::environment::EnvironmentId;
use golem_common::model::quota::{
    EnforcementAction, LeaseEpoch, ResourceDefinitionId, ResourceLimit, ResourceName,
};
use golem_common::model::quota::{Reservation, ReserveResult};
use golem_service_base::clients::shard_manager::{
    BatchRenewalEntry, ExecutorEndpoint, QuotaError, ShardManager,
};
use golem_service_base::model::quota_lease::{PendingReservation, QuotaLease};
use itertools::Itertools;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, Notify, RwLock, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use tracing::{Instrument, info, info_span};

type ResourceKey = (EnvironmentId, ResourceName);

/// Scale factors for deriving credit parameters from expected_use.
///
/// credit_rate  = expected_use * CREDIT_RATE_FACTOR  (credits per ms)
/// max_credit   = expected_use * CREDIT_MAX_FACTOR
pub const CREDIT_RATE_FACTOR: f64 = 0.1;
pub const CREDIT_MAX_FACTOR: i64 = 100;

/// Derive `max_credit` from `expected_use` without overflow.
///
/// `expected_use` is `u64` but `max_credit` is `i64`; saturate at `i64::MAX`
/// so that very large `expected_use` values never produce a negative cap.
pub fn max_credit_for(expected_use: u64) -> i64 {
    (expected_use as u128)
        .saturating_mul(CREDIT_MAX_FACTOR as u128)
        .min(i64::MAX as u128) as i64
}

#[derive(Clone)]
pub struct LeaseInterest {
    pub environment_id: EnvironmentId,
    pub resource_name: ResourceName,
    /// Expected units per reservation; stored so the interest is self-contained
    /// for re-acquire when the lease is lost.
    pub expected_use: u64,
    /// Credit value at `last_credit_value_at`
    pub last_credit_value: i64,
    /// When `last_credit_value` was last updated
    pub last_credit_value_at: jiff::Timestamp,
    /// Credits earned per millisecond while waiting
    pub credit_rate: f64,
    /// Maximum credit that can accumulate
    pub max_credit: i64,
    /// Reference counter for the lease backing this interest
    _token: Arc<()>,
}

impl LeaseInterest {
    pub fn current_credit(&self) -> i64 {
        let elapsed_ms = (jiff::Timestamp::now() - self.last_credit_value_at)
            .as_millis()
            .max(0) as f64;
        let accrued =
            (elapsed_ms * self.credit_rate).clamp(i64::MIN as f64, i64::MAX as f64) as i64;
        self.last_credit_value
            .saturating_add(accrued)
            .min(self.max_credit)
    }

    fn debit(&mut self, amount: u64) {
        let amount_i64 = amount.min(i64::MAX as u64) as i64;
        self.last_credit_value = self.current_credit().saturating_sub(amount_i64);
        self.last_credit_value_at = jiff::Timestamp::now();
    }

    fn credit_back(&mut self, amount: u64) {
        let amount_i64 = amount.min(i64::MAX as u64) as i64;
        self.last_credit_value = self
            .current_credit()
            .saturating_add(amount_i64)
            .min(self.max_credit);
        self.last_credit_value_at = jiff::Timestamp::now();
    }

    /// Split off a child `LeaseInterest` with `child_expected_use` units.
    ///
    /// Both the parent and the child share the same underlying lease (the
    /// same `Arc<()>` token), so neither of them will release the lease until
    /// both are dropped.
    ///
    /// Credits are split proportionally by `expected_use` ratio.  The parent's
    /// `expected_use` is reduced by `child_expected_use`.  Both `credit_rate`
    /// and `max_credit` are re-derived from the updated `expected_use` values.
    ///
    /// Returns an error string if `child_expected_use > self.expected_use`.
    pub fn split(&mut self, child_expected_use: u64) -> Result<LeaseInterest, String> {
        if child_expected_use > self.expected_use {
            return Err(format!(
                "cannot split {} units from a token with only {} expected-use",
                child_expected_use, self.expected_use
            ));
        }

        let parent_expected_use = self.expected_use - child_expected_use;
        let now = jiff::Timestamp::now();
        let current = self.current_credit();

        // Proportional credit split: child gets its share, parent keeps the rest.
        let child_credit = if self.expected_use > 0 {
            (current as i128 * child_expected_use as i128 / self.expected_use as i128) as i64
        } else {
            0
        };
        let parent_credit = current - child_credit;

        // Update parent in place.
        self.expected_use = parent_expected_use;
        self.credit_rate = parent_expected_use as f64 * CREDIT_RATE_FACTOR;
        self.max_credit = max_credit_for(parent_expected_use);
        self.last_credit_value = parent_credit;
        self.last_credit_value_at = now;

        let child_max_credit = max_credit_for(child_expected_use);
        let child = LeaseInterest {
            environment_id: self.environment_id,
            resource_name: self.resource_name.clone(),
            expected_use: child_expected_use,
            last_credit_value: child_credit.min(child_max_credit),
            last_credit_value_at: now,
            credit_rate: child_expected_use as f64 * CREDIT_RATE_FACTOR,
            max_credit: child_max_credit,
            _token: self._token.clone(),
        };

        Ok(child)
    }

    /// Merge `other` into `self`, combining `expected_use` and credits.
    ///
    /// Both tokens must refer to the same resource (`environment_id` and
    /// `resource_name` must match).  `other` is consumed.
    ///
    /// Returns an error string if the tokens refer to different resources.
    pub fn merge(&mut self, other: LeaseInterest) -> Result<(), String> {
        if self.environment_id != other.environment_id || self.resource_name != other.resource_name
        {
            return Err(format!(
                "cannot merge tokens for different resources: `{}` vs `{}`",
                self.resource_name, other.resource_name
            ));
        }

        let now = jiff::Timestamp::now();
        let merged_expected_use = self.expected_use.saturating_add(other.expected_use);
        let merged_credit = self.current_credit().saturating_add(other.current_credit());

        self.expected_use = merged_expected_use;
        self.credit_rate = merged_expected_use as f64 * CREDIT_RATE_FACTOR;
        self.max_credit = max_credit_for(merged_expected_use);
        self.last_credit_value = merged_credit.min(self.max_credit);
        self.last_credit_value_at = now;

        // `other` is dropped here, releasing its Arc<()> reference count.
        Ok(())
    }
}

#[async_trait]
pub trait QuotaService: Send + Sync {
    async fn initialize(&self, _endpoint: ExecutorEndpoint) {}

    /// Declare interest in a resource. If a lease already exists it is
    /// reused; otherwise one is acquired from the shard manager.
    ///
    /// - `expected_use`: the agent's expected units per reservation, used
    ///   to derive `credit_rate` and `max_credit` on the returned interest.
    /// - `previous_credit`: credit value saved from a prior session
    ///   (e.g. restored from the oplog after a suspend/resume cycle).
    ///   Pass `0` for a fresh agent.
    /// - `previous_credit_at`: the timestamp at which `previous_credit` was
    ///   recorded.  When `Some`, used as the baseline for credit accrual so that
    ///   replayed invocations see exactly the same credit trajectory as the
    ///   original execution.  Pass `None` for a fresh agent (baseline = now).
    ///
    /// Returns a `LeaseInterest` token that keeps the lease alive and
    /// carries the agent's credit state.
    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> LeaseInterest;

    /// Try to reserve `amount` units from the local allocation.
    ///
    /// Takes `&mut LeaseInterest` so that credit updates are reflected on
    /// the caller's token — callers should persist `last_credit_value` to
    /// the oplog for replay continuity.
    ///
    /// The `inline_wait_threshold` timer starts at the first `Pending` arbitration
    /// on a live `Bounded` lease. Initial lease acquisition, refresh of an expired
    /// lease, and claim-lock waits before the deadline starts are excluded.
    ///
    /// Immediately available reservations are granted even with a zero threshold.
    /// Once started, the deadline survives notifications and lease changes, with one
    /// exception: a waiter that fits a draining lease drops its deadline and waits only for
    /// the renewal, which serves it from the renewed lease.
    /// A renewal RPC that has already started runs to completion.
    async fn try_reserve(&self, interest: &mut LeaseInterest, amount: u64) -> ReserveResult {
        match self.reserve_grant(interest.clone(), amount).await {
            QuotaAllocation::Granted(grant) => ReserveResult::Ok(grant.accept(interest)),
            QuotaAllocation::InsufficientAllocation {
                enforcement_action,
                estimated_wait_nanos,
            } => ReserveResult::InsufficientAllocation {
                enforcement_action,
                estimated_wait_nanos,
            },
        }
    }

    /// Reserves like `try_reserve`, with a priority snapshot instead of the mutable token credit.
    /// The returned grant stays refundable until its caller accepts or disarms it.
    async fn reserve_grant(&self, interest: LeaseInterest, amount: u64) -> QuotaAllocation;

    /// Prepare actual usage without exposing refunds or debt before publication.
    async fn prepare_commit(
        &self,
        interest: LeaseInterest,
        reservation: Reservation,
        used: u64,
    ) -> QuotaSettlement;

    /// Commit actual usage after a reservation.
    async fn commit(&self, interest: &mut LeaseInterest, reservation: Reservation, used: u64) {
        *interest = self
            .prepare_commit(interest.clone(), reservation, used)
            .await
            .publish();
    }
}

pub struct LazyQuotaService {
    inner: RwLock<Option<Arc<dyn QuotaService>>>,
    #[allow(clippy::type_complexity)]
    make_inner: Mutex<
        Option<
            Box<
                dyn FnOnce(
                        ExecutorEndpoint,
                    )
                        -> Pin<Box<dyn Future<Output = Arc<dyn QuotaService>> + Send>>
                    + Send
                    + Sync,
            >,
        >,
    >,
}

impl LazyQuotaService {
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: FnOnce(ExecutorEndpoint) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Arc<dyn QuotaService>> + Send,
    {
        Self {
            inner: RwLock::new(None),
            make_inner: Mutex::new(Some(Box::new(|endpoint| {
                Box::pin(async move { f(endpoint).await })
            }))),
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl QuotaService for LazyQuotaService {
    async fn initialize(&self, endpoint: ExecutorEndpoint) {
        let make_inner = self
            .make_inner
            .lock()
            .await
            .take()
            .expect("LazyQuotaService already initialized");
        let inner = make_inner(endpoint).await;
        let _ = self.inner.write().await.insert(inner);
    }

    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> LeaseInterest {
        let lock = self.inner.read().await;
        lock.as_ref()
            .expect("LazyQuotaService not initialized")
            .acquire(
                environment_id,
                resource_name,
                expected_use,
                previous_credit,
                previous_credit_at,
            )
            .await
    }

    async fn reserve_grant(&self, interest: LeaseInterest, amount: u64) -> QuotaAllocation {
        let lock = self.inner.read().await;
        lock.as_ref()
            .expect("LazyQuotaService not initialized")
            .reserve_grant(interest, amount)
            .await
    }

    async fn prepare_commit(
        &self,
        interest: LeaseInterest,
        reservation: Reservation,
        used: u64,
    ) -> QuotaSettlement {
        let lock = self.inner.read().await;
        lock.as_ref()
            .expect("LazyQuotaService not initialized")
            .prepare_commit(interest, reservation, used)
            .await
    }
}

/// The slot of a lease that a published refund wakes. Its holder keeps the lease interest alive.
struct SlotWakeup {
    service: Weak<GrpcQuotaService>,
    entry: Arc<LeaseEntry>,
    key: ResourceKey,
    runtime: Handle,
    interest: Arc<()>,
}

impl SlotWakeup {
    /// Offers the slot's waiters the capacity that `grants` returned, if `grants` still belongs
    /// to the slot's lease. A free slot is processed now; a busy slot is not waited for.
    fn wake(self, grants: Arc<StdMutex<UnpublishedGrants>>) {
        let Self {
            service,
            entry,
            key,
            runtime,
            interest,
        } = self;
        let process = move |slot: &mut LeaseInner| {
            if Arc::ptr_eq(&grants, &slot.grants)
                && !slot.waiters.is_empty()
                && let Some(service) = service.upgrade()
            {
                service.process_waiters(slot, &key);
            }
        };
        if Handle::try_current().is_ok()
            && let Ok(mut slot) = entry.inner.try_lock()
        {
            process(&mut slot);
            return;
        }
        runtime.spawn(async move {
            let _interest = interest;
            process(&mut *entry.inner.lock().await);
        });
    }
}

/// An unpublished usage adjustment. Dropping it leaves capacity and credit unchanged.
pub struct QuotaSettlement {
    interest: LeaseInterest,
    adjustment: Option<PreparedQuotaAdjustment>,
}

/// The adjustment holds no slot lock while its effect persists. A refund publishes through the
/// unpublished-grant counter of the exact lease it was prepared against, which a replaced lease
/// no longer reads. A debt publishes to the slot, and the lease that is current then pays it.
struct PreparedQuotaAdjustment {
    wakeup: SlotWakeup,
    debts: Arc<StdMutex<u64>>,
    amount: QuotaAdjustment,
}

enum QuotaAdjustment {
    Refund(PendingRefund),
    Debt(u64),
}

/// A prepared refund counts as an unpublished grant of its lease, so a renewal of that lease
/// that cuts after it waits for it instead of reporting its capacity as spent. Dropping it returns
/// nothing.
struct PendingRefund {
    grants: Option<Arc<StdMutex<UnpublishedGrants>>>,
    cohort: u64,
    amount: u64,
}

impl PendingRefund {
    fn publish(mut self, wakeup: SlotWakeup) {
        let grants = self.grants.take().unwrap();
        grants.lock().unwrap().settle(self.cohort, self.amount);
        wakeup.wake(grants);
    }
}

impl Drop for PendingRefund {
    fn drop(&mut self) {
        if let Some(grants) = self.grants.take() {
            grants.lock().unwrap().settle(self.cohort, 0);
        }
    }
}

impl QuotaSettlement {
    pub fn interest(&self) -> &LeaseInterest {
        &self.interest
    }

    /// Publishes the adjustment to the lease it was prepared against. The next user of the slot
    /// applies it before it grants or renews; a refund also wakes the waiters of the slot.
    pub fn publish(self) -> LeaseInterest {
        if let Some(adjustment) = self.adjustment {
            match adjustment.amount {
                QuotaAdjustment::Refund(refund) => refund.publish(adjustment.wakeup),
                QuotaAdjustment::Debt(amount) => {
                    *adjustment.debts.lock().unwrap() += amount;
                }
            }
        }
        self.interest
    }
}

/// A grant stays refundable until its caller takes ownership of the reservation.
#[derive(Debug)]
pub struct QuotaGrant {
    reservation: Option<Reservation>,
    refund: Option<GrantRefund>,
    debit: Option<u64>,
}

pub enum QuotaAllocation {
    Granted(QuotaGrant),
    InsufficientAllocation {
        enforcement_action: EnforcementAction,
        estimated_wait_nanos: Option<u64>,
    },
}

struct GrantRefund {
    wakeup: SlotWakeup,
    grants: Arc<StdMutex<UnpublishedGrants>>,
    cohort: u64,
}

impl std::fmt::Debug for GrantRefund {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrantRefund")
            .field("key", &self.wakeup.key)
            .finish_non_exhaustive()
    }
}

/// The grants and prepared refunds of one lease that have not published yet, and the capacity
/// that dropped grants returned. A renewal must not report a pending grant as spent, so it waits
/// for the grants and refunds that are pending when it starts. Each one joins the cohort that is
/// open when it is admitted, and a renewal closes the open cohort: a refund that a commit prepares
/// while the renewal waits joins a later cohort and does not extend the wait. The shard manager
/// counts the capacity of a refund that publishes after its lease renewed as spent, as it does
/// for a refund prepared against an earlier epoch.
#[derive(Debug, Default)]
struct UnpublishedGrants {
    cohort: u64,
    pending: BTreeMap<u64, usize>,
    returned: u64,
    settled: Arc<Notify>,
}

impl UnpublishedGrants {
    /// Admits a grant or refund to the open cohort and returns that cohort.
    fn admit(&mut self) -> u64 {
        *self.pending.entry(self.cohort).or_default() += 1;
        self.cohort
    }

    fn settle(&mut self, cohort: u64, returned: u64) {
        self.returned += returned;
        if let Some(count) = self.pending.get_mut(&cohort) {
            *count -= 1;
            if *count == 0 {
                self.pending.remove(&cohort);
                self.settled.notify_waiters();
            }
        }
    }

    /// Closes the open cohort and returns it. Grants and refunds admitted later do not belong to
    /// it.
    fn cut(&mut self) -> u64 {
        let closed = self.cohort;
        self.cohort += 1;
        closed
    }

    fn settled_through(&self, cohort: u64) -> bool {
        self.pending.range(..=cohort).next().is_none()
    }
}

/// The grants and refunds that a renewal waits for: those admitted up to `cohort`.
struct RenewalCutoff {
    grants: Arc<StdMutex<UnpublishedGrants>>,
    cohort: u64,
}

impl RenewalCutoff {
    /// Waits until every grant and refund up to the cutoff settles, or until `deadline`.
    async fn settle_until(self, deadline: Instant) {
        loop {
            let settled = {
                let grants = self.grants.lock().unwrap();
                if grants.settled_through(self.cohort) {
                    return;
                }
                grants.settled.clone().notified_owned()
            };
            tokio::select! {
                _ = settled => {}
                _ = tokio::time::sleep_until(deadline) => return,
            }
        }
    }
}

/// The latest time a renewal waits for its cutoff: half of the time left on the lease. The other
/// half leaves the renewal time to reach the shard manager before the lease expires and housekeeping
/// reclaims its allocation.
fn renewal_settle_deadline(now: Instant, expires_at: Instant) -> Instant {
    now + expires_at.saturating_duration_since(now) / 2
}

/// Keeps the lease that funds a grant until the guest consumes or discards the terminal. It does
/// not count the grant as pending: once the durable debit publishes, renewal may report it as
/// spent.
pub(crate) struct QuotaGrantDelivery {
    _interest: Arc<()>,
}

impl QuotaGrant {
    pub fn accept(self, interest: &mut LeaseInterest) -> Reservation {
        self.apply_debit(interest);
        self.disarm()
    }

    /// Prepare current credit without transferring ownership of the refundable grant.
    pub(crate) fn prepare(&self, mut interest: LeaseInterest) -> (Reservation, LeaseInterest) {
        self.apply_debit(&mut interest);
        (self.reservation.as_ref().unwrap().clone(), interest)
    }

    /// Keep the funding lease until the guest consumes or discards the terminal.
    pub(crate) fn protect_delivery(&self) -> Option<QuotaGrantDelivery> {
        let refund = self.refund.as_ref()?;
        Some(QuotaGrantDelivery {
            _interest: refund.wakeup.interest.clone(),
        })
    }

    fn apply_debit(&self, interest: &mut LeaseInterest) {
        if let Some(amount) = self.debit {
            interest.debit(amount);
        }
    }

    pub(crate) fn disarm(mut self) -> Reservation {
        if let Some(refund) = self.refund.take() {
            refund.grants.lock().unwrap().settle(refund.cohort, 0);
        }
        self.reservation.take().unwrap()
    }
}

impl Drop for QuotaGrant {
    fn drop(&mut self) {
        if let (
            Some(GrantRefund {
                wakeup,
                grants,
                cohort,
            }),
            Some(Reservation::Bounded { reserved, .. }),
        ) = (self.refund.take(), self.reservation.take())
        {
            // Return the capacity before waking: a renewal that takes the slot first reads it.
            grants.lock().unwrap().settle(cohort, reserved);
            wakeup.wake(grants);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum WaiterOutcome {
    #[default]
    Pending,
    Available,
    Insufficient {
        enforcement_action: EnforcementAction,
        estimated_wait_time: Option<Duration>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WaiterState {
    outcome: WaiterOutcome,
    inline_deadline: Option<(Instant, EnforcementAction)>,
    estimated_wait_time: Option<Duration>,
}

struct WaiterReceiver {
    rx: Option<watch::Receiver<WaiterState>>,
    runtime: Handle,
    service: Weak<GrpcQuotaService>,
    entry: Weak<LeaseEntry>,
    key: ResourceKey,
}

impl Drop for WaiterReceiver {
    fn drop(&mut self) {
        // Close before dispatching survivors, including on another runtime thread.
        drop(self.rx.take());
        let Some(entry) = self.entry.upgrade() else {
            return;
        };
        let service = self.service.clone();
        let key = self.key.clone();
        self.runtime.spawn(async move {
            let Some(service) = service.upgrade() else {
                return;
            };
            let mut slot = tokio::select! {
                biased;
                _ = service.shutdown_token.cancelled() => return,
                slot = entry.inner.lock() => slot,
            };
            service.process_waiters(&mut slot, &key);
        });
    }
}

/// A pending `try_reserve` call that is waiting in the queue.
///
/// Stores enough credit state to recompute priority on each
/// `process_waiters` pass, so that time spent waiting is properly
/// reflected in the ordering.
struct Waiter {
    amount: u64,
    last_credit_value: i64,
    last_credit_value_at: jiff::Timestamp,
    credit_rate: f64,
    max_credit: i64,
    // The first bounded deadline and latest estimate survive every notification.
    tx: watch::Sender<WaiterState>,
}

impl Waiter {
    fn from_interest(
        amount: u64,
        interest: &LeaseInterest,
        tx: watch::Sender<WaiterState>,
    ) -> Self {
        Self {
            amount,
            last_credit_value: interest.last_credit_value,
            last_credit_value_at: interest.last_credit_value_at,
            credit_rate: interest.credit_rate,
            max_credit: interest.max_credit,
            tx,
        }
    }

    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    fn awaits_allocation(&self) -> bool {
        self.tx.borrow().outcome == WaiterOutcome::Pending
    }

    // Available waiters still represent demand until they claim allocation.
    fn is_pending(&self) -> bool {
        !self.is_closed()
            && self
                .tx
                .borrow()
                .inline_deadline
                .is_none_or(|(deadline, _)| Instant::now() < deadline)
    }

    /// Current credit, recomputed from the waiter's accumulated state.
    fn current_credit(&self) -> i64 {
        let elapsed_ms = (jiff::Timestamp::now() - self.last_credit_value_at)
            .as_millis()
            .max(0) as f64;
        let accrued =
            (elapsed_ms * self.credit_rate).clamp(i64::MIN as f64, i64::MAX as f64) as i64;
        self.last_credit_value
            .saturating_add(accrued)
            .min(self.max_credit)
    }

    /// Priority score: credit / amount. Higher is more deserving.
    fn priority(&self) -> f64 {
        if self.amount == 0 {
            f64::MAX
        } else {
            self.current_credit() as f64 / self.amount as f64
        }
    }

    /// construct a waiter with a fixed credit value for testing.
    #[cfg(test)]
    fn with_credit(amount: u64, credit: i64, tx: watch::Sender<WaiterState>) -> Self {
        Self {
            amount,
            last_credit_value: credit,
            last_credit_value_at: jiff::Timestamp::now(),
            credit_rate: 0.0,
            max_credit: i64::MAX,
            tx,
        }
    }
}

struct LeaseEntry {
    /// Only read/written while holding the scc bucket lock via `retain_async`
    /// or `reuse_slot`.  Uses a `std::sync::Mutex` (non-async, uncontended in
    /// practice since the scc bucket lock already serialises access) so it can
    /// be accessed synchronously without async overhead.
    interest: StdMutex<Weak<()>>,
    /// Guards the mutable lease state and waiter queue.
    inner: Mutex<LeaseInner>,
}

struct LeaseInner {
    waiters: Vec<Waiter>,
    lease: TrackedLease,
    grants: Arc<StdMutex<UnpublishedGrants>>,
    /// Debt that published commits owe beyond their reservations. A replaced lease keeps it.
    debts: Arc<StdMutex<u64>>,
    next_demand: Option<Instant>,
    demand_task: Option<AbortOnDropHandle<()>>,
    /// A periodic renewal is due but waits for the grants and refunds that were pending when it
    /// started. The slot admits no new grant until the lease is renewed. A reserve that fits the
    /// lease waits for the renewal without a capacity deadline.
    draining: bool,
}

impl LeaseInner {
    fn apply_returned_grants(&mut self) {
        let returned = std::mem::take(&mut self.grants.lock().unwrap().returned);
        self.apply(returned);
    }

    /// Adds `returned` to a bounded lease and charges the published debts to it.
    fn apply(&mut self, returned: u64) {
        if let TrackedLease::Bounded(lease) = &mut self.lease {
            let owed = std::mem::take(&mut *self.debts.lock().unwrap());
            lease.remaining = (lease.remaining + returned).saturating_sub(owed);
        }
    }

    /// A renewal must not report a tentative debit as spent. The slot lock excludes new grants;
    /// check the count and drain refunds together so a final concurrent refund is not missed.
    /// When a grant or refund is still pending, closes the open cohort and returns the cutoff that
    /// the renewal waits for.
    fn prepare_renewal(&mut self) -> Result<(), RenewalCutoff> {
        let mut grants = self.grants.lock().unwrap();
        if !grants.pending.is_empty() {
            let cohort = grants.cut();
            return Err(RenewalCutoff {
                grants: self.grants.clone(),
                cohort,
            });
        }
        let returned = std::mem::take(&mut grants.returned);
        drop(grants);
        self.apply(returned);
        Ok(())
    }

    /// Applies what the grants up to a renewal's cutoff returned. A grant or refund that is still
    /// pending is reported as spent.
    fn finish_renewal_cutoff(&mut self) {
        self.apply_returned_grants();
    }

    fn replace_lease(&mut self, lease: TrackedLease) -> TrackedLease {
        // A replacement can reuse the same shard-manager epoch after expiry.
        // An outstanding grant owns the return counter for its exact lease.
        self.grants = Default::default();
        self.draining = false;
        std::mem::replace(&mut self.lease, lease)
    }

    // take the lease, replacing it with a lost lease. Should only be called immediately
    // before releasing the lease back to the shard manager.
    fn take_lease(&mut self) -> TrackedLease {
        self.apply_returned_grants();
        self.replace_lease(TrackedLease::Lost)
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum TrackedLease {
    Bounded(BoundedLease),
    Unlimited(UnlimitedLease),
    // lease was lost, treat the same as not found
    Lost,
}

#[derive(Debug, Clone)]
struct BoundedLease {
    resource_definition_id: ResourceDefinitionId,
    epoch: LeaseEpoch,
    remaining: u64,
    expires_at: Instant,
    resource_limit: ResourceLimit,
    enforcement_action: EnforcementAction,
    total_available_amount: u64,
}

#[derive(Debug, Clone)]
struct UnlimitedLease {
    expires_at: Instant,
}

fn can_grant_reservation(now: Instant, expires_at: Instant) -> bool {
    now < expires_at
}

fn needs_periodic_renewal(now: Instant, expires_at: Instant, threshold: Duration) -> bool {
    !can_grant_reservation(now, expires_at) || expires_at.duration_since(now) < threshold
}

pub struct GrpcQuotaService {
    weak_self: Weak<Self>,
    shutdown_token: CancellationToken,
    client: Arc<dyn ShardManager>,
    endpoint: ExecutorEndpoint,
    renewal_threshold: Duration,
    inline_wait_threshold: Duration,
    /// Per-resource state, each protected by its own Mutex so that
    /// `try_reserve` and `renew_all` for different resources are fully
    /// concurrent.
    state: scc::HashMap<ResourceKey, Arc<LeaseEntry>>,
}

impl GrpcQuotaService {
    pub fn new(
        client: Arc<dyn ShardManager>,
        endpoint: ExecutorEndpoint,
        config: QuotaServiceConfig,
        shutdown_token: CancellationToken,
    ) -> Arc<Self> {
        let svc = Self::new_with_shutdown(
            client,
            endpoint,
            config.renewal_threshold,
            config.inline_wait_threshold,
            shutdown_token.clone(),
        );
        svc.start_renewal_loop(shutdown_token, config.renewal_interval);
        svc
    }

    #[cfg(test)]
    fn new_inner(
        client: Arc<dyn ShardManager>,
        endpoint: ExecutorEndpoint,
        renewal_threshold: Duration,
        inline_wait_threshold: Duration,
    ) -> Arc<Self> {
        Self::new_with_shutdown(
            client,
            endpoint,
            renewal_threshold,
            inline_wait_threshold,
            CancellationToken::new(),
        )
    }

    fn new_with_shutdown(
        client: Arc<dyn ShardManager>,
        endpoint: ExecutorEndpoint,
        renewal_threshold: Duration,
        inline_wait_threshold: Duration,
        shutdown_token: CancellationToken,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak_self| Self {
            weak_self: weak_self.clone(),
            shutdown_token,
            client,
            endpoint,
            renewal_threshold,
            inline_wait_threshold,
            state: scc::HashMap::new(),
        })
    }

    fn start_renewal_loop(
        self: &Arc<Self>,
        shutdown_token: CancellationToken,
        renewal_interval: Duration,
    ) {
        let svc_weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_token.cancelled() => break,
                    _ = tokio::time::sleep(renewal_interval) => {}
                }
                let svc = match svc_weak.upgrade() {
                    Some(s) => s,
                    None => {
                        info!("QuotaService was dropped, stopping renewal loop");
                        break;
                    }
                };
                svc.renew_all().await;
            }
        });
    }

    async fn get_slot(&self, key: &ResourceKey) -> Option<Arc<LeaseEntry>> {
        self.state.read_async(key, |_, v| v.clone()).await
    }

    fn from_quota_lease(lease: &QuotaLease) -> TrackedLease {
        match lease {
            QuotaLease::Bounded {
                resource_definition_id,
                epoch,
                allocation,
                expires_at,
                resource_limit,
                enforcement_action,
                total_available_amount,
                ..
            } => TrackedLease::Bounded(BoundedLease {
                resource_definition_id: *resource_definition_id,
                epoch: *epoch,
                remaining: *allocation,
                expires_at: Instant::from_std(*expires_at),
                resource_limit: resource_limit.clone(),
                enforcement_action: *enforcement_action,
                total_available_amount: *total_available_amount,
            }),
            QuotaLease::Unlimited { expires_at, .. } => TrackedLease::Unlimited(UnlimitedLease {
                expires_at: Instant::from_std(*expires_at),
            }),
        }
    }

    fn try_grant(
        lease: &mut BoundedLease,
        key: &ResourceKey,
        amount: u64,
        resource_definition_id: ResourceDefinitionId,
    ) -> Option<Reservation> {
        if lease.remaining >= amount {
            lease.remaining -= amount;
            Some(Reservation::Bounded {
                environment_id: key.0,
                resource_name: key.1.clone(),
                resource_definition_id,
                epoch: lease.epoch,
                reserved: amount,
            })
        } else {
            None
        }
    }

    /// estimates how long it will take for `amount` units
    /// to become available, given the current global deficit and the
    /// resource's refill characteristics.
    fn estimated_wait(
        amount: u64,
        total_available: u64,
        limit: &ResourceLimit,
    ) -> Option<Duration> {
        if matches!(limit, ResourceLimit::Rate(rate) if amount > rate.max) {
            return None;
        }
        if amount <= total_available {
            return Some(Duration::ZERO);
        }
        let deficit = amount - total_available;
        match limit {
            ResourceLimit::Rate(rate) => {
                let period_duration = rate.period.duration();
                let tokens_per_refill = rate.value;
                let refills_needed = deficit.div_ceil(tokens_per_refill);
                let refills_needed_u32 = if refills_needed < u32::MAX as u64 {
                    refills_needed as u32
                } else {
                    u32::MAX
                };
                Some(
                    period_duration
                        .checked_mul(refills_needed_u32)
                        .unwrap_or(Duration::MAX),
                )
            }
            // Capacity and concurrency limits have no refill.
            ResourceLimit::Capacity(_) | ResourceLimit::Concurrency(_) => None,
        }
    }

    fn process_waiters(&self, slot: &mut LeaseInner, key: &ResourceKey) {
        slot.apply_returned_grants();
        info!("processing quota waiters");
        slot.waiters.retain(|w| !w.is_closed());
        // Budget notifications in priority order without spending the lease.
        // Only a caller that claims under the slot lock consumes allocation.
        let mut lease = slot.lease.clone();
        let draining = slot.draining;
        let waiters: Vec<Waiter> = std::mem::take(&mut slot.waiters)
            .into_iter()
            .map(|w| (w.priority(), w))
            .sorted_by(|(a, _), (b, _)| b.total_cmp(a))
            .map(|(_, w)| w)
            .collect();
        let mut remaining_waiters: Vec<Waiter> = Vec::with_capacity(waiters.len());
        let mut next_demand = None;
        for waiter in waiters {
            if waiter.is_closed() {
                continue;
            }
            let now = Instant::now();
            let mut state = *waiter.tx.borrow();
            let was_available = state.outcome == WaiterOutcome::Available;
            // A reserve that fits a draining lease waits only for the renewal: it gets no
            // capacity deadline, and the renewed lease serves it.
            let waits_for_drain = match &mut lease {
                TrackedLease::Bounded(b)
                    if draining && can_grant_reservation(now, b.expires_at) =>
                {
                    Self::try_grant(b, key, waiter.amount, b.resource_definition_id).is_some()
                }
                _ => false,
            };
            if waits_for_drain {
                state.inline_deadline = None;
            }
            if let TrackedLease::Bounded(b) = &lease {
                state.estimated_wait_time = Self::estimated_wait(
                    waiter.amount,
                    b.total_available_amount,
                    &b.resource_limit,
                );
                if let Some((_, enforcement_action)) = &mut state.inline_deadline {
                    *enforcement_action = b.enforcement_action;
                }
            }
            state.outcome = if waits_for_drain {
                WaiterOutcome::Pending
            } else if let Some((at, enforcement_action)) = state.inline_deadline
                && now >= at
            {
                WaiterOutcome::Insufficient {
                    enforcement_action,
                    estimated_wait_time: state.estimated_wait_time,
                }
            } else {
                match &mut lease {
                    TrackedLease::Bounded(b) => {
                        if draining || !can_grant_reservation(now, b.expires_at) {
                            WaiterOutcome::Pending
                        } else if Self::try_grant(b, key, waiter.amount, b.resource_definition_id)
                            .is_some()
                        {
                            WaiterOutcome::Available
                        } else if state
                            .estimated_wait_time
                            .is_some_and(|wait| wait < self.inline_wait_threshold)
                        {
                            WaiterOutcome::Pending
                        } else {
                            WaiterOutcome::Insufficient {
                                enforcement_action: b.enforcement_action,
                                estimated_wait_time: state.estimated_wait_time,
                            }
                        }
                    }
                    TrackedLease::Unlimited(u) if can_grant_reservation(now, u.expires_at) => {
                        WaiterOutcome::Available
                    }
                    _ => WaiterOutcome::Pending,
                }
            };
            if state.outcome == WaiterOutcome::Pending
                && !waits_for_drain
                && let TrackedLease::Bounded(b) = &lease
                && can_grant_reservation(now, b.expires_at)
            {
                state
                    .inline_deadline
                    .get_or_insert((now + self.inline_wait_threshold, b.enforcement_action));
            }
            let changed = waiter.tx.send_if_modified(|old| {
                if *old == state {
                    false
                } else {
                    *old = state;
                    true
                }
            });
            if changed {
                debug!(
                    amount = waiter.amount,
                    estimated_wait_nanos = state.estimated_wait_time.map(|d| d.as_nanos() as u64),
                    inline_wait_threshold_nanos = self.inline_wait_threshold.as_nanos() as u64,
                    outcome = ?state.outcome,
                    "quota waiter state changed"
                );
            }
            if waiter.is_closed() {
                if (state.outcome == WaiterOutcome::Available || waits_for_drain)
                    && let TrackedLease::Bounded(b) = &mut lease
                {
                    b.remaining += waiter.amount;
                }
                continue;
            }
            if state.outcome == WaiterOutcome::Pending {
                let due = match &lease {
                    TrackedLease::Bounded(BoundedLease {
                        resource_limit: ResourceLimit::Rate(rate),
                        ..
                    }) => {
                        // A zero estimate still needs a refill rather than a busy RPC loop.
                        state.estimated_wait_time.map(|wait| {
                            let next = now + wait.max(rate.period.duration());
                            let next = slot.next_demand.map_or(next, |old| old.min(next));
                            state.inline_deadline.map_or(next, |(at, _)| at.min(next))
                        })
                    }
                    TrackedLease::Bounded(_) | TrackedLease::Lost => {
                        if was_available {
                            Some(now)
                        } else {
                            slot.next_demand
                        }
                    }
                    _ => None,
                };
                next_demand = next_demand.into_iter().chain(due).min();
            }
            if !matches!(state.outcome, WaiterOutcome::Insufficient { .. }) {
                remaining_waiters.push(waiter);
            }
        }
        slot.waiters = remaining_waiters;
        self.schedule_demand(slot, key, next_demand);
    }

    fn schedule_demand(&self, slot: &mut LeaseInner, key: &ResourceKey, at: Option<Instant>) {
        if slot.next_demand == at {
            return;
        }
        slot.next_demand = at;
        slot.demand_task = at.map(|at| {
            let weak_self = self.weak_self.clone();
            let shutdown_token = self.shutdown_token.clone();
            let key = key.clone();
            AbortOnDropHandle::new(tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return,
                    _ = tokio::time::sleep_until(at) => {}
                }
                let Some(svc) = weak_self.upgrade() else {
                    return;
                };
                let Some(entry) = svc.get_slot(&key).await else {
                    return;
                };
                let mut slot = tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return,
                    slot = entry.inner.lock() => slot,
                };
                if slot.next_demand != Some(at) {
                    return;
                }
                // The in-flight renewal must survive cancellation of its waiters.
                if let Some(task) = slot.demand_task.take() {
                    drop(task.detach());
                }
                slot.next_demand = None;
                svc.process_waiters(&mut slot, &key);
                if slot.waiters.iter().any(Waiter::awaits_allocation)
                    && !shutdown_token.is_cancelled()
                {
                    async {
                        svc.notify_demand(&key, &mut slot).await;
                        svc.process_waiters(&mut slot, &key);
                    }
                    .instrument(info_span!("quota_demand_renewal"))
                    .await;
                }
            }))
        });
    }

    /// Notify the shard manager of pending demand immediately.
    ///
    /// Called with the slot lock held, both for a new reservation and at a
    /// retained waiter's refill deadline. The renewal sees the complete waiter
    /// list and dispatches the new allocation before releasing the lock.
    async fn notify_demand(&self, key: &ResourceKey, slot: &mut LeaseInner) {
        let (environment_id, resource_name) = key;
        match &slot.lease {
            TrackedLease::Unlimited(_) => {
                // The renewal loop reacquires unlimited leases by name.
            }
            TrackedLease::Lost => {
                // Re-acquire immediately so waiters can be served sooner.
                match self
                    .client
                    .acquire_quota_lease(*environment_id, resource_name.clone(), self.endpoint)
                    .await
                {
                    Ok(new_lease) => {
                        slot.replace_lease(Self::from_quota_lease(&new_lease));
                        self.process_waiters(slot, key);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "Re-acquire in notify_demand failed");
                        return;
                    }
                }
                // The acquire carries no pending reservations, so it can grant
                // only the baseline share of the pool. If waiters remain queued,
                // follow up with a demand-carrying renewal so they are served now
                // instead of at the lease's near-expiry renewal.
                if slot.waiters.iter().any(Waiter::awaits_allocation)
                    && !self.shutdown_token.is_cancelled()
                {
                    self.demand_renewal(key, slot).await;
                }
            }
            TrackedLease::Bounded(_) => {
                self.demand_renewal(key, slot).await;
            }
        }
    }

    /// Renew the bounded lease carrying the queued demand so the shard manager
    /// can refund the unused allocation and re-grant one sized to the waiters.
    /// Called with the slot lock held; a no-op for non-bounded leases.
    async fn demand_renewal(&self, key: &ResourceKey, slot: &mut LeaseInner) {
        // A draining lease renews when its drain ends, and that renewal carries the demand.
        if slot.draining {
            return;
        }
        if let Err(cutoff) = slot.prepare_renewal() {
            // An unpublished grant cannot be reported as spent; renew once the grants and refunds
            // pending now settle.
            let TrackedLease::Bounded(b) = &slot.lease else {
                return;
            };
            let deadline = renewal_settle_deadline(Instant::now(), b.expires_at);
            self.renew_demand_after(key, cutoff, deadline);
            return;
        }
        self.renew_bounded_lease(key, slot).await;
    }

    /// Renews the bounded lease of a slot whose grants are all published, carrying its queued
    /// demand. Called with the slot lock held; a no-op for non-bounded leases.
    async fn renew_bounded_lease(&self, key: &ResourceKey, slot: &mut LeaseInner) {
        let TrackedLease::Bounded(b) = &slot.lease else {
            return;
        };
        let entry = BatchRenewalEntry {
            resource_definition_id: b.resource_definition_id,
            epoch: b.epoch.0,
            unused: b.remaining,
            pending_reservations: slot
                .waiters
                .iter()
                .filter(|w| w.is_pending())
                .map(|w| PendingReservation {
                    amount: w.amount,
                    priority: w.priority(),
                })
                .collect(),
        };
        match self
            .client
            .batch_renew_quota_leases(self.endpoint, vec![entry])
            .await
        {
            Ok(mut results) => {
                if let Some(result) = results.pop() {
                    match result {
                        Ok(new_lease) => {
                            if let TrackedLease::Bounded(b) = Self::from_quota_lease(&new_lease) {
                                debug!(
                                    resource_definition_id = %b.resource_definition_id,
                                    allocation = b.remaining,
                                    total_available = b.total_available_amount,
                                    "demand renewal: received new allocation"
                                );
                                slot.replace_lease(TrackedLease::Bounded(b));
                            } else {
                                slot.replace_lease(Self::from_quota_lease(&new_lease));
                            }
                            self.process_waiters(slot, key);
                            return;
                        }
                        Err(QuotaError::LeaseNotFound(_) | QuotaError::StaleEpoch(_)) => {
                            slot.replace_lease(TrackedLease::Lost);
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "Demand renewal failed");
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "Demand renewal batch renew failed");
            }
        }
        if slot.waiters.iter().any(Waiter::awaits_allocation)
            && let TrackedLease::Bounded(b) = &slot.lease
            && let ResourceLimit::Rate(rate) = &b.resource_limit
        {
            // The old deficit estimate does not include refills since the last
            // successful renewal. Retry after one period, within the inline budget.
            let retry = Instant::now() + rate.period.duration();
            let next = slot.next_demand.map_or(retry, |next| retry.min(next));
            self.schedule_demand(slot, key, Some(next));
        }
    }

    /// Notifies the shard manager of the slot's demand once the grants and refunds up to `cutoff`
    /// settle or `deadline` passes, outside the caller's slot lock.
    fn renew_demand_after(&self, key: &ResourceKey, cutoff: RenewalCutoff, deadline: Instant) {
        let weak_self = self.weak_self.clone();
        let shutdown_token = self.shutdown_token.clone();
        let key = key.clone();
        tokio::spawn(
            async move {
                tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return,
                    _ = cutoff.settle_until(deadline) => {}
                }
                let Some(svc) = weak_self.upgrade() else {
                    return;
                };
                let Some(entry) = svc.get_slot(&key).await else {
                    return;
                };
                let mut slot = tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return,
                    slot = entry.inner.lock() => slot,
                };
                svc.process_waiters(&mut slot, &key);
                if slot.waiters.iter().any(Waiter::awaits_allocation)
                    && !shutdown_token.is_cancelled()
                {
                    if matches!(slot.lease, TrackedLease::Bounded(_)) {
                        // Grants and refunds admitted after the cutoff do not defer the renewal
                        // again.
                        if !slot.draining {
                            slot.finish_renewal_cutoff();
                            svc.renew_bounded_lease(&key, &mut slot).await;
                        }
                    } else {
                        svc.notify_demand(&key, &mut slot).await;
                    }
                    svc.process_waiters(&mut slot, &key);
                }
            }
            .instrument(info_span!("quota_demand_renewal")),
        );
    }

    /// Renews a draining lease, outside the caller's slot lock, once the grants and refunds up to
    /// `cutoff` settle or `deadline` passes. A refund prepared in the meantime does not defer the
    /// renewal, and a grant or refund that is still pending is reported as spent.
    fn renew_after_drain(&self, key: &ResourceKey, cutoff: RenewalCutoff, deadline: Instant) {
        let weak_self = self.weak_self.clone();
        let shutdown_token = self.shutdown_token.clone();
        let key = key.clone();
        tokio::spawn(
            async move {
                tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return,
                    _ = cutoff.settle_until(deadline) => {}
                }
                let Some(svc) = weak_self.upgrade() else {
                    return;
                };
                let Some(entry) = svc.get_slot(&key).await else {
                    return;
                };
                let mut slot = tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => return,
                    slot = entry.inner.lock() => slot,
                };
                if !slot.draining {
                    return;
                }
                slot.finish_renewal_cutoff();
                svc.renew_bounded_lease(&key, &mut slot).await;
                slot.draining = false;
                svc.process_waiters(&mut slot, &key);
            }
            .instrument(info_span!("quota_renewal")),
        );
    }

    /// Reuse an existing entry. Called while holding the scc bucket lock.
    /// The `StdMutex` on `interest` is uncontended in practice (the bucket
    /// lock already serialises access) so this never actually blocks.
    fn reuse_slot<F>(entry: &Arc<LeaseEntry>, make_interest: &F) -> LeaseInterest
    where
        F: Fn(Arc<()>) -> LeaseInterest,
    {
        let mut interest = entry.interest.lock().unwrap();
        if let Some(arc) = interest.upgrade() {
            make_interest(arc)
        } else {
            let arc = Arc::new(());
            *interest = Arc::downgrade(&arc);
            make_interest(arc)
        }
    }

    /// Performs one renewal pass, spanned per pass rather than per loop: a span
    /// wrapping the loop would never close, so it would never be exported.
    async fn renew_all(&self) {
        async {
            // phase 1: collect live and dead slots
            let mut entries_to_renew: Vec<(ResourceKey, Arc<LeaseEntry>)> = Vec::new();
            let mut leases_to_release: Vec<TrackedLease> = Vec::new();

            self.state
                .retain_async(|key, entry| {
                    let is_dead = entry.interest.lock().unwrap().strong_count() == 0;
                    if is_dead {
                        // Try to take the lease for release; skip if inner is locked.
                        if let Ok(mut inner) = entry.inner.try_lock() {
                            leases_to_release.push(inner.take_lease());
                            false
                        } else {
                            // Inner is locked — keep for next pass.
                            true
                        }
                    } else {
                        entries_to_renew.push((key.clone(), entry.clone()));
                        true
                    }
                })
                .await;

            // phase 2: release dead leases
            if !leases_to_release.is_empty() {
                debug!("releasing {} unneeded leases", leases_to_release.len());
            }

            for lease in leases_to_release {
                self.try_release_lease_if_needed(lease).await;
            }

            // phase 3: renew live leases before they expire.
            // Bounded leases are batched; unlimited leases are re-acquired individually.
            let mut bounded_to_renew: Vec<(ResourceKey, Arc<LeaseEntry>)> = Vec::new();
            let mut unlimited_to_renew: Vec<(ResourceKey, Arc<LeaseEntry>)> = Vec::new();

            for (key, slot_mutex) in &entries_to_renew {
                let slot = slot_mutex.inner.lock().await;
                let now = Instant::now();
                match &slot.lease {
                    TrackedLease::Bounded(b)
                        if needs_periodic_renewal(now, b.expires_at, self.renewal_threshold) =>
                    {
                        bounded_to_renew.push((key.clone(), slot_mutex.clone()));
                    }
                    TrackedLease::Unlimited(u)
                        if needs_periodic_renewal(now, u.expires_at, self.renewal_threshold) =>
                    {
                        unlimited_to_renew.push((key.clone(), slot_mutex.clone()));
                    }
                    _ => {}
                }
            }

            // Batch-renew all bounded leases in one RPC.
            // Lock all slots first, hold the locks across the RPC, then apply
            // results. This prevents concurrent try_reserve/commit/notify_demand
            // from modifying state between when we snapshot it and when we write
            // the new allocation back.
            let mut locked = Vec::with_capacity(bounded_to_renew.len());
            for (key, entry) in &bounded_to_renew {
                locked.push((key, entry.inner.lock().await));
            }

            let now = Instant::now();
            let (destinations, batch): (Vec<_>, Vec<_>) = locked
                .into_iter()
                .filter_map(|(key, mut slot)| {
                    let TrackedLease::Bounded(b) = &slot.lease else {
                        return None;
                    };
                    if !needs_periodic_renewal(now, b.expires_at, self.renewal_threshold) {
                        return None;
                    }
                    // A draining lease renews when its drain ends.
                    if slot.draining {
                        return None;
                    }
                    // A pending grant or refund drains the lease: it admits no new grant and
                    // renews once the grants and refunds pending now settle, or at the latest
                    // halfway to expiry.
                    let deadline = renewal_settle_deadline(now, b.expires_at);
                    if let Err(cutoff) = slot.prepare_renewal() {
                        slot.draining = true;
                        self.renew_after_drain(key, cutoff, deadline);
                        return None;
                    }
                    let TrackedLease::Bounded(b) = &slot.lease else {
                        return None;
                    };
                    let request = BatchRenewalEntry {
                        resource_definition_id: b.resource_definition_id,
                        epoch: b.epoch.0,
                        unused: b.remaining,
                        pending_reservations: slot
                            .waiters
                            .iter()
                            .filter(|w| w.is_pending())
                            .map(|w| PendingReservation {
                                amount: w.amount,
                                priority: w.priority(),
                            })
                            .collect(),
                    };
                    let destination = (key, b.expires_at, b.resource_definition_id, slot);
                    Some((destination, request))
                })
                .unzip();

            if !batch.is_empty() {
                let rpc_result = self
                    .client
                    .batch_renew_quota_leases(self.endpoint, batch)
                    .await;

                match rpc_result {
                    Ok(results) => {
                        for ((key, expires_at, resource_definition_id, mut slot), result) in
                            destinations.into_iter().zip(results)
                        {
                            match result {
                                Ok(new_lease) => {
                                    if let QuotaLease::Bounded {
                                        allocation,
                                        total_available_amount,
                                        ..
                                    } = &new_lease
                                    {
                                        debug!(
                                            resource_definition_id = %resource_definition_id,
                                            allocation,
                                            total_available = total_available_amount,
                                            waiters = slot.waiters.len(),
                                            "renew_all: received new allocation"
                                        );
                                    }
                                    slot.replace_lease(Self::from_quota_lease(&new_lease));
                                    self.process_waiters(&mut slot, key);
                                }
                                Err(QuotaError::LeaseNotFound(_) | QuotaError::StaleEpoch(_)) => {
                                    tracing::warn!(
                                        resource_definition_id = %resource_definition_id,
                                        "Lease lost during batch renewal"
                                    );
                                    slot.replace_lease(TrackedLease::Lost);
                                }
                                Err(err) => {
                                    tracing::error!(
                                        resource_definition_id = %resource_definition_id,
                                        error = %err,
                                        "Failed to renew bounded quota lease in batch"
                                    );
                                    if Instant::now() >= expires_at {
                                        slot.replace_lease(TrackedLease::Lost);
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        drop(destinations);
                        tracing::error!(error = %err, "batch_renew_quota_leases failed entirely");
                    }
                }
            }

            // Renew unlimited leases individually
            for (key, slot_mutex) in &unlimited_to_renew {
                let (environment_id, resource_name) = key;
                let mut slot = slot_mutex.inner.lock().await;
                if let TrackedLease::Unlimited(u) = &slot.lease {
                    let expires_at = u.expires_at;
                    match self
                        .client
                        .acquire_quota_lease(*environment_id, resource_name.clone(), self.endpoint)
                        .await
                    {
                        Ok(new_lease) => {
                            slot.replace_lease(Self::from_quota_lease(&new_lease));
                            self.process_waiters(&mut slot, key);
                            if slot.waiters.iter().any(Waiter::awaits_allocation)
                                && !self.shutdown_token.is_cancelled()
                                && matches!(&slot.lease, TrackedLease::Bounded(lease)
                                    if can_grant_reservation(Instant::now(), lease.expires_at))
                            {
                                self.demand_renewal(key, &mut slot).await;
                            }
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "Failed to renew unlimited quota lease");
                            if Instant::now() >= expires_at {
                                slot.replace_lease(TrackedLease::Lost);
                            }
                        }
                    }
                }
            }

            // phase 4: re-acquire all Lost leases that still have live interest.
            // Waiters are kept in place and served once a new lease arrives.
            // If re-acquire fails we leave the entry as Lost and retry next loop.
            for (key, slot_mutex) in &entries_to_renew {
                let (environment_id, resource_name) = key;
                // Keep acquisition serialized with notify_demand: acquiring twice
                // replaces the remote lease and can forfeit its unused allocation.
                let mut slot = slot_mutex.inner.lock().await;
                if !matches!(slot.lease, TrackedLease::Lost) {
                    continue;
                }

                debug!("trying to reacquire lost lease {environment_id}/{resource_name}");

                match self
                    .client
                    .acquire_quota_lease(*environment_id, resource_name.clone(), self.endpoint)
                    .await
                {
                    Ok(new_lease) => {
                        tracing::info!(
                            environment_id = %environment_id,
                            resource_name = %resource_name,
                            "Re-acquired lost lease"
                        );
                        slot.replace_lease(Self::from_quota_lease(&new_lease));
                        self.process_waiters(&mut slot, key);
                        // The re-acquire carries no pending reservations, so it
                        // can grant only the baseline share of the pool. If waiters
                        // remain queued, follow up with a demand-carrying renewal
                        // so they are served now instead of at the lease's
                        // near-expiry renewal.
                        if slot.waiters.iter().any(Waiter::awaits_allocation)
                            && !self.shutdown_token.is_cancelled()
                        {
                            self.demand_renewal(key, &mut slot).await;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            environment_id = %environment_id,
                            resource_name = %resource_name,
                            error = %err,
                            "Re-acquire of lost lease failed, will retry next loop"
                        );
                        // Leave as Lost — the next renewal cycle will try again.
                    }
                }
            }
        }
        .instrument(info_span!("quota_renewal"))
        .await
    }

    async fn try_release_lease_if_needed(&self, tracked_lease: TrackedLease) {
        // unlimited leases do not reserve any capacity, so we can just let them expire
        if let TrackedLease::Bounded(lease) = tracked_lease
            && let Err(err) = self
                .client
                .release_quota_lease(
                    lease.resource_definition_id,
                    self.endpoint,
                    lease.epoch.0,
                    lease.remaining,
                )
                .await
        {
            tracing::warn!(
                resource_definition_id = %lease.resource_definition_id,
                error = %err,
                "Failed to release dead quota lease"
            );
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl QuotaService for GrpcQuotaService {
    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> LeaseInterest {
        debug!("acquiring lease for {}/{}", environment_id, resource_name);

        let key: ResourceKey = (environment_id, resource_name.clone());

        let credit_rate = expected_use as f64 * CREDIT_RATE_FACTOR;
        let max_credit = max_credit_for(expected_use);
        let make_interest = |arc: Arc<()>| LeaseInterest {
            environment_id: key.0,
            resource_name: key.1.clone(),
            expected_use,
            last_credit_value: previous_credit.min(max_credit),
            last_credit_value_at: previous_credit_at.unwrap_or_else(jiff::Timestamp::now),
            credit_rate,
            max_credit,
            _token: arc,
        };

        match self.state.entry_async(key.clone()).await {
            scc::hash_map::Entry::Occupied(occ) => {
                let slot = occ.get();
                return Self::reuse_slot(slot, &make_interest);
            }
            scc::hash_map::Entry::Vacant(vac) => {
                // We are first — insert a placeholder with a lost lease.
                // it will either be reacquired on the next renew_all loop or inline in the next reserve
                let arc = Arc::new(());
                let entry = Arc::new(LeaseEntry {
                    interest: StdMutex::new(Arc::downgrade(&arc)),
                    inner: Mutex::new(LeaseInner {
                        waiters: Vec::new(),
                        lease: TrackedLease::Lost,
                        grants: Default::default(),
                        debts: Default::default(),
                        next_demand: None,
                        demand_task: None,
                        draining: false,
                    }),
                });
                vac.insert_entry(entry);
                make_interest(arc)
            }
        }
    }

    async fn reserve_grant(&self, interest: LeaseInterest, amount: u64) -> QuotaAllocation {
        let key: ResourceKey = (interest.environment_id, interest.resource_name.clone());
        debug!(amount, environment_id = %key.0, resource_name = %key.1, "reserving quota units");

        let slot_mutex = self
            .get_slot(&key)
            .await
            .expect("try_reserve called without a prior acquire for this resource");

        let mut locked = Some(slot_mutex.inner.lock().await);
        let (tx, rx) = watch::channel(WaiterState::default());
        let mut receiver = WaiterReceiver {
            rx: Some(rx),
            runtime: Handle::current(),
            service: self.weak_self.clone(),
            entry: Arc::downgrade(&slot_mutex),
            key: key.clone(),
        };
        locked
            .as_mut()
            .unwrap()
            .waiters
            .push(Waiter::from_interest(amount, &interest, tx.clone()));
        let mut first_attempt = true;
        let mut waited = false;
        loop {
            if let Some(slot) = locked.as_mut() {
                self.process_waiters(slot, &key);
            }
            let rx = receiver.rx.as_mut().unwrap();
            let state = *rx.borrow_and_update();
            if waited
                && !matches!(state.outcome, WaiterOutcome::Insufficient { .. })
                && let Some((at, enforcement_action)) = state.inline_deadline
                && Instant::now() >= at
            {
                return QuotaAllocation::InsufficientAllocation {
                    enforcement_action,
                    estimated_wait_nanos: state.estimated_wait_time.map(|d| d.as_nanos() as u64),
                };
            }
            match state.outcome {
                WaiterOutcome::Available if locked.is_some() => {
                    let slot = locked.as_mut().unwrap();
                    let live = match &slot.lease {
                        TrackedLease::Bounded(lease) => {
                            !slot.draining
                                && can_grant_reservation(Instant::now(), lease.expires_at)
                        }
                        TrackedLease::Unlimited(lease) => {
                            can_grant_reservation(Instant::now(), lease.expires_at)
                        }
                        TrackedLease::Lost => false,
                    };
                    if !live {
                        continue;
                    }
                    // Arbitration and claim use the same current lease under one lock.
                    let index = slot
                        .waiters
                        .iter()
                        .position(|w| w.tx.same_channel(&tx))
                        .unwrap();
                    slot.waiters.remove(index);
                    let reservation = match &mut slot.lease {
                        TrackedLease::Bounded(lease) => {
                            Self::try_grant(lease, &key, amount, lease.resource_definition_id)
                                .unwrap()
                        }
                        TrackedLease::Unlimited(_) => Reservation::Unlimited,
                        TrackedLease::Lost => unreachable!(),
                    };
                    // A bounded claim stays refundable until its caller accepts it.
                    let refund = matches!(reservation, Reservation::Bounded { .. }).then(|| {
                        let cohort = slot.grants.lock().unwrap().admit();
                        GrantRefund {
                            wakeup: SlotWakeup {
                                service: self.weak_self.clone(),
                                entry: slot_mutex.clone(),
                                key: key.clone(),
                                runtime: Handle::current(),
                                interest: interest._token.clone(),
                            },
                            grants: slot.grants.clone(),
                            cohort,
                        }
                    });
                    receiver.entry = Weak::new();
                    return QuotaAllocation::Granted(QuotaGrant {
                        reservation: Some(reservation),
                        refund,
                        debit: Some(amount),
                    });
                }
                WaiterOutcome::Insufficient {
                    enforcement_action,
                    estimated_wait_time,
                } => {
                    receiver.entry = Weak::new();
                    return QuotaAllocation::InsufficientAllocation {
                        enforcement_action,
                        estimated_wait_nanos: estimated_wait_time.map(|d| d.as_nanos() as u64),
                    };
                }
                _ => {}
            }
            drop(locked.take());
            if first_attempt && state.outcome == WaiterOutcome::Pending {
                let service = self.weak_self.clone();
                let key = key.clone();
                let slot_mutex = slot_mutex.clone();
                // A started RPC must finish even if the caller's deadline elapses.
                let mut demand = Box::pin(
                    async move {
                        let Some(service) = service.upgrade() else {
                            return;
                        };
                        let mut slot = tokio::select! {
                            biased;
                            _ = service.shutdown_token.cancelled() => return,
                            slot = slot_mutex.inner.lock() => slot,
                        };
                        service.process_waiters(&mut slot, &key);
                        if slot.waiters.iter().any(Waiter::awaits_allocation)
                            && !service.shutdown_token.is_cancelled()
                        {
                            service.notify_demand(&key, &mut slot).await;
                        }
                    }
                    .instrument(info_span!("quota_demand_renewal")),
                );
                if futures::poll!(&mut demand).is_pending() {
                    tokio::spawn(demand);
                }
            }
            first_attempt = false;
            waited = true;
            tokio::select! {
                biased;
                _ = rx.changed() => {}
                _ = async {
                    if let Some((at, _)) = state.inline_deadline {
                        tokio::time::sleep_until(at).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                slot = slot_mutex.inner.lock(), if state.outcome == WaiterOutcome::Available => {
                    locked = Some(slot);
                }
            }
        }
    }

    async fn prepare_commit(
        &self,
        mut interest: LeaseInterest,
        reservation: Reservation,
        used: u64,
    ) -> QuotaSettlement {
        let (key, reserved, reservation_epoch) = match reservation {
            Reservation::Unlimited => {
                return QuotaSettlement {
                    interest,
                    adjustment: None,
                };
            }
            Reservation::Bounded {
                environment_id,
                resource_name,
                epoch,
                reserved,
                resource_definition_id: _,
            } => ((environment_id, resource_name), reserved, epoch),
        };

        assert_eq!(
            key.0, interest.environment_id,
            "commit must be called with consistent interest and reservation"
        );
        assert_eq!(
            key.1, interest.resource_name,
            "commit must be called with consistent interest and reservation"
        );

        let mut adjustment = None;
        if let Some(slot_mutex) = self.get_slot(&key).await {
            let mut slot = slot_mutex.inner.lock().await;
            slot.apply_returned_grants();
            let amount = match &slot.lease {
                TrackedLease::Bounded(lease) => match used.cmp(&reserved) {
                    std::cmp::Ordering::Greater => Some(QuotaAdjustment::Debt(used - reserved)),
                    std::cmp::Ordering::Less => {
                        // we can only process refunds if the epochs match, otherwise the capacity
                        // might have already been lost due to bucket limits etc.
                        if lease.epoch == reservation_epoch {
                            let credit = reserved - used;
                            debug!("Returning {credit} credits to {}/{}", key.0, key.1);
                            interest.credit_back(credit);
                            let cohort = slot.grants.lock().unwrap().admit();
                            Some(QuotaAdjustment::Refund(PendingRefund {
                                grants: Some(slot.grants.clone()),
                                cohort,
                                amount: credit,
                            }))
                        } else {
                            None
                        }
                    }
                    std::cmp::Ordering::Equal => None,
                },
                TrackedLease::Unlimited(_) | TrackedLease::Lost => None,
            };

            if let Some(amount) = amount {
                adjustment = Some(PreparedQuotaAdjustment {
                    wakeup: SlotWakeup {
                        service: self.weak_self.clone(),
                        entry: slot_mutex.clone(),
                        key: key.clone(),
                        runtime: Handle::current(),
                        interest: interest._token.clone(),
                    },
                    debts: slot.debts.clone(),
                    amount,
                });
            }
        }
        QuotaSettlement {
            interest,
            adjustment,
        }
    }
}

pub struct UnlimitedQuotaService;

#[async_trait]
#[golem_async_trait::region_simple]
impl QuotaService for UnlimitedQuotaService {
    async fn acquire(
        &self,
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        expected_use: u64,
        previous_credit: i64,
        previous_credit_at: Option<jiff::Timestamp>,
    ) -> LeaseInterest {
        let max_credit = max_credit_for(expected_use);
        LeaseInterest {
            environment_id,
            resource_name,
            expected_use,
            last_credit_value: previous_credit.min(max_credit),
            last_credit_value_at: previous_credit_at.unwrap_or_else(jiff::Timestamp::now),
            credit_rate: expected_use as f64 * CREDIT_RATE_FACTOR,
            max_credit,
            _token: Arc::new(()),
        }
    }

    async fn reserve_grant(&self, _interest: LeaseInterest, _amount: u64) -> QuotaAllocation {
        QuotaAllocation::Granted(QuotaGrant {
            reservation: Some(Reservation::Unlimited),
            refund: None,
            debit: None,
        })
    }

    async fn prepare_commit(
        &self,
        interest: LeaseInterest,
        _reservation: Reservation,
        _used: u64,
    ) -> QuotaSettlement {
        QuotaSettlement {
            interest,
            adjustment: None,
        }
    }
}

#[cfg(test)]
mod tests;
