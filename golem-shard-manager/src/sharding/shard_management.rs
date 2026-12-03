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

use super::error::ShardManagerError;
use super::healthcheck::{HealthCheck, get_unhealthy_executors_within};
use super::model::{
    ExecutorAddr, ExecutorAddrs, ExecutorId, RegisterAck, ShardAssignmentPush, ShardEpoch,
    ShardLeaseGrant, ShardLeaseRevision, ShardLeaseState,
};
use super::persistence::{ExternalRevision, NO_REVISION, RoutingTablePersistence};
use super::rebalancing::Rebalance;
use super::worker_executor::{WorkerExecutorService, assign_shards, revoke_shards};
use crate::metrics;
use async_rwlock::RwLock;
use golem_common::base_model::shard_lease;
use golem_common::model::ShardId;
use itertools::Itertools;
use jiff::Timestamp;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{Instrument, debug, error, info, warn};

/// Bounds the startup read of the shard lease state.
///
/// Generous on purpose, and deliberately not the write budget below: nothing is serving yet, so a
/// slow read costs a slow start rather than a stalled cluster, and the retry budget in the etcd
/// backend is sized against this.
pub(crate) const DEFAULT_STATE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds one write of the shard lease state.
///
/// A write holds the state lock while every [`ShardManagement::current_snapshot`] reader queues
/// behind it and, for a lease RPC, while an executor waits on the answer. Exceeding it is a
/// fail-stop: a standby takes over from the persisted state rather than a wedged leader serving a
/// routing table it can no longer update.
///
/// The executor's per-attempt deadline is built to outlast the configurable maximum; the ordering
/// is asserted in [`golem_common::base_model::shard_lease`].
const _: () = assert!(
    shard_lease::MAX_SHARD_LEASE_STATE_WRITE_TIMEOUT_MILLIS
        < DEFAULT_STATE_READ_TIMEOUT.as_millis() as u64
);

/// How long a new leader waits for the initial health check. The check runs only when a stored
/// lease has expired, so serving is delayed by it only after an outage longer than a lease.
pub(crate) const DEFAULT_INITIAL_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct ShardManagement {
    shard_state: Arc<RwLock<ShardLeaseState>>,
    change: Arc<Notify>,
    updates: Arc<Mutex<ShardManagementChanges>>,
    persistence: Arc<dyn RoutingTablePersistence>,
    /// Compare-and-swap token of the persisted state; see [`Self::mutate_and_persist`].
    external_revision: Arc<Mutex<ExternalRevision>>,
    /// How long a granted shard lease lasts. Read by every writer that grants one, so they all
    /// use the same value.
    lease_ttl: Duration,
    state_write_timeout: Duration,
    state_write_uncertain: Arc<AtomicBool>,
    /// The persistence failure of an out-of-loop writer, waiting to be picked up by the loop.
    ///
    /// A failed write means the state may or may not have been stored and, for a lost fence, that
    /// another shard manager owns the topology. That has to end the process, but an out-of-loop
    /// writer only ends its own request. It records the error here and wakes the loop, which
    /// checks the slot at the top of every pass and returns it.
    fatal: Arc<Mutex<Option<ShardManagerError>>>,
}

/// A [`ShardManagement`] whose state is loaded and whose executors are checked, but whose worker
/// is not running yet. Built by [`ShardManagement::prepare`].
pub struct PreparedShardManagement {
    shard_management: ShardManagement,
    worker_executors: Arc<dyn WorkerExecutorService>,
    threshold: f64,
}

impl PreparedShardManagement {
    /// Spawns the worker into `join_set`. Synchronous, so nothing can interrupt it half done.
    pub fn start(self, join_set: &mut JoinSet<anyhow::Result<()>>) -> ShardManagement {
        let Self {
            shard_management,
            worker_executors,
            threshold,
        } = self;

        {
            let shard_management = shard_management.clone();
            join_set.spawn(
                async move {
                    shard_management
                        .worker(worker_executors, threshold)
                        .await
                        .map_err(anyhow::Error::from)
                }
                .in_current_span(),
            );
        }

        shard_management.change.notify_one();

        shard_management
    }
}

impl ShardManagement {
    /// Initializes the shard management with the persisted shard lease state.
    ///
    /// Executors found in the persisted state are health checked once: unhealthy ones are
    /// removed, healthy ones receive their authoritative full shard assignment (they might be
    /// lagging after interleaved shard-manager and executor restarts).
    pub async fn new(
        persistence_service: Arc<dyn RoutingTablePersistence>,
        worker_executors: Arc<dyn WorkerExecutorService>,
        health_check: Arc<dyn HealthCheck>,
        threshold: f64,
        lease_ttl: Duration,
        number_of_shards: usize,
        join_set: &mut JoinSet<anyhow::Result<()>>,
    ) -> Result<Self, ShardManagerError> {
        Self::new_with_initial_health_check_timeout(
            persistence_service,
            worker_executors,
            health_check,
            threshold,
            lease_ttl,
            number_of_shards,
            join_set,
            DEFAULT_INITIAL_HEALTH_CHECK_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new_with_timeouts(
        persistence_service: Arc<dyn RoutingTablePersistence>,
        worker_executors: Arc<dyn WorkerExecutorService>,
        health_check: Arc<dyn HealthCheck>,
        threshold: f64,
        lease_ttl: Duration,
        state_read_timeout: Duration,
        state_write_timeout: Duration,
        initial_health_check_timeout: Duration,
        number_of_shards: usize,
        join_set: &mut JoinSet<anyhow::Result<()>>,
    ) -> Result<Self, ShardManagerError> {
        Ok(Self::prepare(
            persistence_service,
            worker_executors,
            health_check,
            threshold,
            lease_ttl,
            state_read_timeout,
            state_write_timeout,
            initial_health_check_timeout,
            number_of_shards,
            false,
        )
        .await?
        .start(join_set))
    }

    /// [`Self::new`] with the startup health check bound taken as a parameter, so that a test does
    /// not have to wait out the production budget.
    #[allow(clippy::too_many_arguments)]
    pub async fn new_with_initial_health_check_timeout(
        persistence_service: Arc<dyn RoutingTablePersistence>,
        worker_executors: Arc<dyn WorkerExecutorService>,
        health_check: Arc<dyn HealthCheck>,
        threshold: f64,
        lease_ttl: Duration,
        number_of_shards: usize,
        join_set: &mut JoinSet<anyhow::Result<()>>,
        initial_health_check_timeout: Duration,
    ) -> Result<Self, ShardManagerError> {
        Self::new_with_timeouts(
            persistence_service,
            worker_executors,
            health_check,
            threshold,
            lease_ttl,
            DEFAULT_STATE_READ_TIMEOUT,
            shard_lease::default_state_write_timeout(),
            initial_health_check_timeout,
            number_of_shards,
            join_set,
        )
        .await
    }

    /// Everything [`Self::new_with_timeouts`] does before it spawns the worker: reads the state,
    /// health checks the executors and restarts their leases.
    ///
    /// With `discard_stored_executors`, removes all stored executors instead: an embedded
    /// executor cannot survive the server process that owned it. The reset is persisted before
    /// this returns, preserving shard epoch history and storage revision fencing.
    ///
    /// Split from [`PreparedShardManagement::start`] so that a caller can await this under its own
    /// supervision, which it cannot do while this holds the task set.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare(
        persistence_service: Arc<dyn RoutingTablePersistence>,
        worker_executors: Arc<dyn WorkerExecutorService>,
        health_check: Arc<dyn HealthCheck>,
        threshold: f64,
        lease_ttl: Duration,
        state_read_timeout: Duration,
        state_write_timeout: Duration,
        initial_health_check_timeout: Duration,
        number_of_shards: usize,
        discard_stored_executors: bool,
    ) -> Result<PreparedShardManagement, ShardManagerError> {
        let (shard_state, external_revision) =
            match timeout(state_read_timeout, persistence_service.read()).await {
                Ok(read) => read?,
                Err(_) => {
                    return Err(ShardManagerError::Internal(format!(
                        "reading the shard lease state timed out after {state_read_timeout:?}"
                    )));
                }
            };

        // Before the health check and before the worker is spawned: past this point the worker can
        // persist state and command executors, and a replica that disagrees with the stored shard
        // count must do neither.
        crate::ensure_shard_count_matches(shard_state.number_of_shards, number_of_shards)?;

        let executors: Vec<(ExecutorId, ExecutorAddr, Option<String>)> =
            shard_state.get_executors_with_addrs();
        // A takeover within every executor's lease learns nothing from a health check that the
        // executors' own renewals and the periodic check would not tell it, so it serves at once.
        // After a longer outage the check decides which leases are restarted below, and which
        // executors are dropped.
        let unhealthy_executors = if discard_stored_executors {
            HashSet::new()
        } else if !shard_state.has_expired_lease(Timestamp::now()) {
            info!(
                executors = executors.len(),
                "Every stored shard lease is still valid; skipping the initial health check"
            );
            HashSet::new()
        } else {
            info!("Initial healthcheck started");
            // The executors that answer "unhealthy" within the bound are dropped. The ones that
            // have not answered when it runs out count as healthy: dropping every executor
            // because their probes were slow would empty the routing table, and the periodic
            // health check loop removes the ones that are really gone.
            let outcome = get_unhealthy_executors_within(
                &health_check,
                &executors,
                Some(initial_health_check_timeout),
            )
            .await;
            if outcome.unfinished > 0 {
                warn!(
                    timeout = ?initial_health_check_timeout,
                    unfinished = outcome.unfinished,
                    unhealthy = outcome.unhealthy.len(),
                    "Initial healthcheck timed out; the executors that had not answered count as \
                     healthy"
                );
            }
            let unhealthy = outcome.unhealthy;
            info!("Initial healthcheck finished");
            unhealthy
        };
        let healthy_executors: HashSet<ExecutorId> = executors
            .iter()
            .map(|(id, _, _)| *id)
            .filter(|id| !discard_stored_executors && !unhealthy_executors.contains(id))
            .collect();

        let shard_management = ShardManagement {
            shard_state: Arc::new(RwLock::new(shard_state)),
            change: Arc::new(Notify::new()),
            updates: Arc::new(Mutex::new(ShardManagementChanges::new(
                healthy_executors.clone(),
                unhealthy_executors,
            ))),
            persistence: persistence_service,
            external_revision: Arc::new(Mutex::new(external_revision)),
            lease_ttl,
            state_write_timeout,
            state_write_uncertain: Arc::new(AtomicBool::new(false)),
            fatal: Arc::new(Mutex::new(None)),
        };

        if discard_stored_executors && !executors.is_empty() {
            let discarded = executors.len();
            shard_management
                .mutate_and_persist(move |shard_state| {
                    for (executor_id, _, _) in executors {
                        shard_state.remove_executor(executor_id);
                    }
                })
                .await?;
            info!(
                executors = discarded,
                "Discarded the shard leases of the previous embedded executors"
            );
        } else if !healthy_executors.is_empty() {
            // Lease expiries are persisted and absolute, so after any outage longer than one lease
            // every stored expiry is in the past and the first pass's housekeeping would evict the
            // whole cluster. The executors counted healthy above (all of them when the health check
            // was skipped) have their lease clock restarted before the loop can run.
            let now = Timestamp::now();
            let regranted = shard_management
                .mutate_and_persist(move |shard_state| {
                    shard_state.regrant_leases(&healthy_executors, now, lease_ttl)
                })
                .await?;
            info!(
                executors = regranted,
                "Restarted the shard leases of the executors counted alive at startup"
            );
        }

        Ok(PreparedShardManagement {
            shard_management,
            worker_executors,
            threshold,
        })
    }

    /// Registers the executor instance `executor_id`, listening at `addr`, and grants it a lease.
    ///
    /// The lease is written before this returns, so an acknowledged registration is a durable one:
    /// an executor is never told it is registered by a leader whose write is then refused.
    ///
    /// Idempotent on retry. `executor_id` is generated by the executor and stable across retries of
    /// the same registration, so the same id at the same address refreshes that lease and returns
    /// it; it neither creates a second lease nor counts as a replacement. A *different* id at a
    /// known address is a restarted instance, and inherits its predecessor's shards.
    ///
    /// Registration does not remove elapsed leases. The delivered executor count can be high
    /// until housekeeping removes them and a newer snapshot is delivered. This reduces a
    /// divided resource budget; it does not grant shard ownership.
    pub async fn register_executor(
        &self,
        executor_id: ExecutorId,
        addr: ExecutorAddr,
        pod_name: Option<String>,
    ) -> Result<RegisterAck, ShardManagerError> {
        debug!(executor_id = %executor_id, addr = %addr, "Registering executor");
        let now = Timestamp::now();
        let lease_ttl = self.lease_ttl;

        let ((already_known, replaced, number_of_shards, pending), stored_at) = self
            .persist_for_request(move |shard_state| {
                let already_known = shard_state.has_executor(executor_id);
                let replaced =
                    shard_state.add_executor(executor_id, addr, pod_name, now, lease_ttl);
                let pending = shard_state.lease_grant_for(executor_id).ok_or_else(|| {
                    ShardManagerError::Internal(format!(
                        "executor {executor_id} holds no lease right after being registered"
                    ))
                })?;
                Ok((
                    already_known,
                    replaced,
                    shard_state.number_of_shards,
                    pending,
                ))
            })
            .await?;
        // The grant was read off the clone before the persist bumped its revision; the ack names
        // the revision the state holding this set was actually stored under.
        let ack = RegisterAck {
            number_of_shards,
            grant: pending.stamp(stored_at),
        };

        if let Some(replaced) = replaced {
            // A restarted instance inherited its predecessor's shards, so it has to be told the
            // whole set it now holds.
            info!(
                executor_id = %executor_id,
                replaced_executor_id = %replaced,
                addr = %addr,
                "Executor replaced at address"
            );
            self.updates.lock().await.retry_full_assignment(executor_id);
        } else if already_known {
            // A retried registration. The lease clock restarts and the same set comes back; the
            // shards are not touched, so their epochs do not move.
            info!(executor_id = %executor_id, addr = %addr, "Executor lease refreshed");
        } else {
            info!(executor_id = %executor_id, addr = %addr, "Executor added");
        }

        self.change.notify_one();
        Ok(ack)
    }

    /// Extends `executor_id`'s shard lease and returns the manager's set for it.
    ///
    /// The claimed shards are what the executor believes it holds. A claim that does not match -
    /// a shard not assigned to this executor, or assigned at another epoch - is renewed all the
    /// same and logged: the grant returned carries the manager's set, which the executor adopts,
    /// so the renewal is the guaranteed second delivery of a push that was lost. Only a lease the
    /// manager no longer holds is refused, with [`ShardManagerError::ShardLeaseNotFound`], and
    /// that refusal stores nothing: the mutation runs on a clone that is dropped when the closure
    /// refuses.
    ///
    /// A renewal never advances an epoch: the epoch is an ownership generation, and moving it on a
    /// renewal would make a lost response permanently fatal for a shard the executor still owns.
    ///
    /// Leases that have already lapsed are reaped *before* this one is looked up, so an executor
    /// whose lease expired while its renewal was in flight is told
    /// [`ShardManagerError::ShardLeaseNotFound`] rather than silently resurrected. This does not
    /// notify the loop; the shards that reaping freed are picked up by the next tick.
    pub async fn renew_shard_lease(
        &self,
        executor_id: ExecutorId,
        claimed: BTreeMap<ShardId, ShardEpoch>,
    ) -> Result<ShardLeaseGrant, ShardManagerError> {
        debug!(
            executor_id = %executor_id,
            claimed_shards = claimed.len(),
            "Renewing shard lease"
        );
        let now = Timestamp::now();
        let lease_ttl = self.lease_ttl;

        // Reaped in a write of its own, ahead of the renewal: so that a lease which lapsed before
        // this renewal arrived is gone by the time it is looked up, and so that a renewal refused
        // below cannot discard the reaping along with it. `remove_executor` puts the freed shards
        // on `pending_rebalance`. The no-op guard skips this write when nothing had lapsed, so the
        // common path still costs a single write.
        let (expired, _stored_at) = self
            .persist_for_request(move |shard_state| {
                let expired = shard_state.housekeep(now);
                for (expired_id, released) in &expired {
                    warn!(
                        executor_id = %expired_id,
                        released_shards = released.len(),
                        "Shard lease expired; releasing its shards"
                    );
                }
                Ok(expired.len())
            })
            .await?;
        // Counted once the removal is stored: a write that fails leaves the lease in place, and
        // the next pass reaps it again.
        metrics::record_executor_leases_expired(expired);

        let (pending, stored_at) = self
            .persist_for_request(move |shard_state| {
            if !shard_state.has_executor(executor_id) {
                return Err(ShardManagerError::ShardLeaseNotFound { executor_id });
            }

            // The claim is what the executor believes it holds, not a condition of the renewal.
            // A claim that does not match is an executor that missed a push, and the grant this
            // returns is the manager's set, which the executor adopts - so the renewal is the
            // guaranteed second delivery path for a push that was lost. Refusing it would only
            // hold the executor on a picture the manager already knows is wrong. The mismatch is
            // logged because it is the one signal that pushes to this executor are not landing.
            let mismatched: Vec<ShardId> = claimed
                .iter()
                .filter(|(shard_id, provided)| {
                    shard_state
                        .shard_assignments
                        .get(*shard_id)
                        .filter(|entry| entry.executor_id == executor_id)
                        .map(|entry| entry.epoch)
                        != Some(**provided)
                })
                .map(|(shard_id, _)| *shard_id)
                .collect();
            if !mismatched.is_empty() {
                warn!(
                    executor_id = %executor_id,
                    mismatched_shards = mismatched.iter().join(", "),
                    "Shard lease claim does not match the manager's view; renewing and correcting"
                );
            }

            if !shard_state.renew_lease(executor_id, now, lease_ttl) {
                return Err(ShardManagerError::Internal(format!(
                    "executor {executor_id} holds no lease right after it was found"
                )));
            }

            // Read off the mutated clone, so the grant this returns is exactly the state that is
            // about to be stored - never a state that a failed write then rolls back.
            shard_state.lease_grant_for(executor_id).ok_or_else(|| {
                ShardManagerError::Internal(format!(
                    "executor {executor_id} holds no lease right after it was renewed"
                ))
            })
        })
        .await?;
        // Read off the clone before its revision was bumped; stamped with the revision the state
        // was then stored at, so the grant names exactly the persisted state it describes.
        Ok(pending.stamp(stored_at))
    }

    /// Releases `executor_id`'s shard lease on a graceful shutdown.
    ///
    /// Lenient by contract: an executor the manager does not know, and a `claimed` set that no
    /// longer matches what it records, are both `Ok`. A shutdown must never fail on bookkeeping,
    /// so the claim is only logged.
    ///
    /// Removing the lease drops its shard assignments and leaves them on `pending_rebalance`.
    /// This does not notify the loop: the next tick re-homes them, which bounds a graceful
    /// shutdown's hand-off by one tick without an extra wake-up.
    pub async fn deregister_executor(
        &self,
        executor_id: ExecutorId,
        claimed: BTreeMap<ShardId, ShardEpoch>,
    ) -> Result<(), ShardManagerError> {
        debug!(
            executor_id = %executor_id,
            claimed_shards = claimed.len(),
            "Deregistering executor"
        );

        self.persist_for_request(move |shard_state| {
            if !shard_state.has_executor(executor_id) {
                debug!(
                    executor_id = %executor_id,
                    "Deregistered executor holds no lease; nothing to release"
                );
                return Ok(());
            }

            let stale: Vec<ShardId> = claimed
                .iter()
                .filter(|(shard_id, epoch)| {
                    shard_state
                        .shard_assignments
                        .get(shard_id)
                        .filter(|entry| entry.executor_id == executor_id)
                        .map(|entry| entry.epoch)
                        != Some(**epoch)
                })
                .map(|(shard_id, _)| *shard_id)
                .collect();
            if !stale.is_empty() {
                warn!(
                    executor_id = %executor_id,
                    shards = stale.iter().join(", "),
                    "Deregistering executor handed back shards it no longer owns; releasing its \
                     lease anyway"
                );
            }

            let released = shard_state.remove_executor(executor_id);
            info!(
                executor_id = %executor_id,
                released_shards = released.len(),
                "Executor deregistered"
            );
            Ok(())
        })
        .await
        .map(|((), _stored_at)| ())
    }

    /// Marks an executor to be removed
    pub async fn unregister_executor(&self, executor_id: ExecutorId) {
        debug!(executor_id = %executor_id, "Unregistering executor");
        self.updates.lock().await.remove_executor(executor_id);
        self.change.notify_one();
    }

    /// Gets the current snapshot of the shard lease state
    pub async fn current_snapshot(&self) -> ShardLeaseState {
        self.shard_state.read().await.clone()
    }

    pub(crate) async fn live_shard_epoch(
        &self,
        shard: ShardId,
    ) -> Result<Option<ShardEpoch>, ShardManagerError> {
        let state = self.shard_state.read().await;
        if self.state_write_uncertain.load(Ordering::Relaxed) {
            return Err(ShardManagerError::Internal(
                "the persisted shard lease state is uncertain".to_string(),
            ));
        }
        let revision = *self.external_revision.lock().await;
        let epoch = state.live_shard_epoch(shard, Timestamp::now());
        timeout(
            self.state_write_timeout,
            self.persistence.validate_authoritative_revision(revision),
        )
        .await
        .map_err(|_| ShardManagerError::Internal("shard authority check timed out".into()))??;
        if epoch != state.live_shard_epoch(shard, Timestamp::now()) {
            return Err(ShardManagerError::Internal(
                "shard lease expired during the authority check".into(),
            ));
        }
        Ok(epoch)
    }

    async fn worker(
        self,
        worker_executors: Arc<dyn WorkerExecutorService>,
        threshold: f64,
    ) -> Result<(), ShardManagerError> {
        // The timer is what makes the pull-based half of the lease protocol work. `RenewShardLease`
        // and `Deregister` never wake the loop - they only leave shards behind - so without a tick
        // an expired lease in a quiet cluster would never be reaped and a graceful shutdown's
        // shards would never be re-homed. A third of the lease is the same cadence the executors
        // renew at, and it is derived rather than configured so there is no second knob to keep
        // consistent with the lease duration.
        let tick_period = shard_lease::renewal_interval(self.lease_ttl);
        // `interval_at`, not `interval`: the latter's first tick completes immediately and would
        // add a redundant pass on top of the startup notification. `Delay` so that a pass slower
        // than the period cannot queue a burst of catch-up ticks behind it.
        let mut tick =
            tokio::time::interval_at(tokio::time::Instant::now() + tick_period, tick_period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            debug!("Shard management loop awaiting changes");
            tokio::select! {
                _ = self.change.notified() => {}
                _ = tick.tick() => {}
            }

            // An out-of-loop writer's persist failed. The store may or may not hold what it tried
            // to write, and a refused fenced write means another shard manager owns the topology,
            // so this process has to stop rather than command executors from here on.
            if let Some(fatal) = self.fatal.lock().await.take() {
                error!(
                    error = %fatal,
                    "Persisting the shard lease state failed outside the shard management loop; \
                     stopping"
                );
                return Err(fatal);
            }

            let (removed_executors, full_assignment_requests) = self.updates.lock().await.reset();
            debug!(
                removed_executors = removed_executors.iter().join(", "),
                full_assignment_requests = full_assignment_requests.iter().join(", "),
                "Shard management loop woken up",
            );
            // The write lock is taken twice, for the plan and for its apply, and is free during the
            // fan-out, so a renewal is never queued behind the executor round trips.
            let now = Timestamp::now();
            let (rebalance, full_assignment_executors, expired) = self
                .mutate_and_persist(|current_shard_state| {
                    // Every pass begins by reaping the leases that lapsed since the last one.
                    // Removing a lease drops its shard assignments, so the plan computed below
                    // sees those shards as unassigned and re-homes them.
                    let expired = current_shard_state.housekeep(now);
                    for (executor_id, released) in &expired {
                        warn!(
                            executor_id = %executor_id,
                            released_shards = released.len(),
                            "Shard lease expired; releasing its shards"
                        );
                    }

                    // Shards orphaned by lease removals since the last pass. The rebalance plan
                    // below recomputes all unassigned shards from scratch, so this is only logged.
                    let pending = current_shard_state.take_pending_rebalance();
                    if !pending.is_empty() {
                        debug!(
                            shards = pending.iter().join(", "),
                            "Redistributing shards orphaned since the last pass"
                        );
                    }

                    let full_assignment_executors = apply_executor_changes(
                        current_shard_state,
                        removed_executors,
                        full_assignment_requests,
                    );

                    let rebalance = Rebalance::from_shard_state(current_shard_state, threshold);

                    (rebalance, full_assignment_executors, expired.len())
                })
                .await?;
            metrics::record_executor_leases_expired(expired);

            debug!(rebalance=%rebalance, "Applying rebalance plan");

            // The plan is applied and persisted *before* anything is sent, and every delivery
            // below is read off the stored state. Two things rest on that order. Every delivery
            // names a revision the store already holds, so no renewal persisting meanwhile can get
            // ahead of it. And a renewal served while the fan-out is in flight reads that same
            // stored state, so a losing executor is handed a set that already excludes the shard
            // being moved.
            self.mutate_and_persist(|current_shard_state| {
                current_shard_state.apply_rebalance(&rebalance)
            })
            .await?;

            // Read after the persist rather than out of the closure, so the snapshot's `revision`
            // field is consistent with what was stored.
            let shard_state_snapshot = self.shard_state.read().await.clone();
            let addrs = shard_state_snapshot.executor_addrs();

            // One fan-out for every reason an executor needs its set: it gained shards in this
            // plan; it lost some - a revoke is a delta stamped with the latest revision, and only
            // the full set sent alongside it makes the rest of that executor's picture current at
            // that revision; or it is owed an authoritative copy after a registration or a failed
            // delivery.
            let push_to: BTreeSet<ExecutorId> = rebalance
                .get_assignments()
                .assignments
                .keys()
                .chain(rebalance.get_unassignments().unassignments.keys())
                .copied()
                .chain(full_assignment_executors.iter().copied())
                .collect();

            let failures = Self::execute_rebalance(
                worker_executors.clone(),
                &shard_state_snapshot,
                &rebalance,
                &push_to,
                &addrs,
            )
            .await?;

            // Both halves are repaired the same way: the store already holds the new ownership,
            // so an executor that missed a delivery is pushed the set it is recorded as holding.
            // Its own next renewal carries that same set, which bounds the repair even if the push
            // fails again.
            let mut needs_retry = false;
            let unreached: BTreeSet<ExecutorId> = failures
                .failed_unassignments
                .iter()
                .chain(failures.failed_assignments.iter())
                .copied()
                .collect();
            if !unreached.is_empty() {
                warn!(
                    failed_executors = unreached.iter().join(", "),
                    "Some executors could not be given their shard set and will be pushed it again"
                );
                {
                    let mut updates_guard = self.updates.lock().await;
                    for executor_id in &unreached {
                        updates_guard.retry_full_assignment(*executor_id);
                    }
                }
                needs_retry = true;
            }

            if needs_retry {
                self.change.notify_one();
            }

            // After the pass, so it never delays a rebalance. Only the leader runs this loop, so
            // only the leader compacts, and a failure here costs history, not correctness.
            let latest = *self.external_revision.lock().await;
            if let Err(error) = self.persistence.compact(latest).await {
                warn!(error = %error, "Compacting the shard lease state's history failed");
            }
        }
    }

    /// Applies `mutate` to a *clone* of the shard lease state, persists it compare-and-swap style
    /// guarded on the cached external revision, and swaps it into the live state only once the
    /// write is durable.
    ///
    /// A clone rather than mutate-in-place with rollback: a caller dropped mid-persist never runs
    /// its rollback, but the guard's `Drop` publishes the mutation anyway. The writers that run
    /// inside a request handler - the ones a client can drop - go through
    /// [`Self::persist_for_request`], which keeps the write itself from being dropped at all.
    ///
    /// The write lock is held across the persistence round-trip so that readers of
    /// [`Self::current_snapshot`] can never observe a state that was not durably stored and then
    /// watch it go backwards. Lock order is `shard_state`, then `external_revision`. Every writer
    /// of the persisted state must go through here, which is what makes in-process conflicts
    /// impossible.
    ///
    /// A [`ShardManagerError::ConcurrentModification`] therefore means another shard manager
    /// *process* wrote the state. The cached revision is deliberately not refreshed on failure: it
    /// is the fencing token, and a writer that lost it must stop, not adopt the winner's and go on.
    async fn mutate_and_persist<T, F>(&self, mutate: F) -> Result<T, ShardManagerError>
    where
        F: FnOnce(&mut ShardLeaseState) -> T,
    {
        self.try_mutate_and_persist(|shard_state| Ok(mutate(shard_state)))
            .await
    }

    /// [`Self::mutate_and_persist`] for a mutation that can refuse.
    ///
    /// When `mutate` returns `Err`, the clone is dropped: the revision is not bumped, nothing is
    /// written, and the live state is untouched. That is what makes a validating writer atomic
    /// without the caller having to unwind anything - the alternative, validating and then
    /// mutating, would persist a half-applied change the moment a future edit mutates before it
    /// decides to fail.
    async fn try_mutate_and_persist<T, F>(&self, mutate: F) -> Result<T, ShardManagerError>
    where
        F: FnOnce(&mut ShardLeaseState) -> Result<T, ShardManagerError>,
    {
        self.try_mutate_and_persist_stamped(mutate)
            .await
            .map(|(outcome, _stored_at)| outcome)
    }

    /// [`Self::try_mutate_and_persist`] for a writer that runs inside a request handler.
    ///
    /// A handler's future is dropped when its client goes away, and a write that was already on
    /// the wire then lands with nobody left to record its revision - after which every later
    /// compare-and-swap fails against a cache that is one behind, and the leader stops for a
    /// conflict that never happened. So the mutation runs on a task of its own and the handler
    /// only awaits its outcome: dropping the handler cannot abandon the write.
    ///
    /// Also returns the revision the state was stored at, for the writers that hand an executor
    /// a copy of the state and must label it with the revision it holds.
    async fn persist_for_request<T, F>(
        &self,
        mutate: F,
    ) -> Result<(T, ShardLeaseRevision), ShardManagerError>
    where
        F: FnOnce(&mut ShardLeaseState) -> Result<T, ShardManagerError> + Send + 'static,
        T: Send + 'static,
    {
        // Must not be called while holding `shard_state`: the spawned task takes the write lock
        // and this awaits it, so the two would wait on each other. Not checkable at runtime - the
        // lock has no notion of which task holds it, and a `try_write` probe fails for any holder,
        // including the loop and other requests running legitimately alongside this one.
        let this = self.clone();
        match tokio::spawn(async move { this.try_mutate_and_persist_stamped(mutate).await }).await {
            Ok(outcome) => outcome,
            // A panic must not become an ordinary error: `panic = "abort"` makes this unreachable
            // in the shipped profiles, but under an unwinding one the mutation's own invariant
            // assertions run, and laundering those into a `Result` would let a test assert `Err`
            // over a genuine state corruption.
            Err(join_error) if join_error.is_panic() => {
                std::panic::resume_unwind(join_error.into_panic())
            }
            Err(join_error) => Err(ShardManagerError::Internal(format!(
                "persisting the shard lease state did not complete: {join_error}"
            ))),
        }
    }

    /// The persist itself: `mutate` is applied to a clone, the clone is stored compare-and-swap
    /// style and, once durable, swapped in. Returns the outcome with the revision the state now
    /// carries - the one just stored, or the current one when nothing needed storing.
    async fn try_mutate_and_persist_stamped<T, F>(
        &self,
        mutate: F,
    ) -> Result<(T, ShardLeaseRevision), ShardManagerError>
    where
        F: FnOnce(&mut ShardLeaseState) -> Result<T, ShardManagerError>,
    {
        let mut current_shard_state = self.shard_state.write().await;
        let mut external_revision = self.external_revision.lock().await;

        let mut next_shard_state = current_shard_state.clone();
        let prev_external_revision = *external_revision;
        let outcome = mutate(&mut next_shard_state)?;

        // Nothing changed, so there is nothing to store. Without this the periodic tick would
        // write a fresh full blob for an idle cluster every period forever, each one a new
        // revision the backend then has to compact. Draining `pending_rebalance` is a mutation
        // like any other, so a pass that took work off it is never skipped here.
        //
        // The exception is the very first write against a store that holds nothing. The persisted
        // state is also the only record of `number_of_shards`, and a replica configured for a
        // different count is refused by comparing against it, so a cluster whose first executor has
        // not registered yet would have nothing for that check to disagree with. One write on first
        // boot; from then on the revision is set and an idle pass writes nothing.
        if next_shard_state == *current_shard_state && *external_revision != NO_REVISION {
            return Ok((outcome, current_shard_state.revision));
        }

        let written = match next_shard_state.bump_revision() {
            Ok(_) => {
                let write = self
                    .persistence
                    .write(&next_shard_state, prev_external_revision);

                match timeout(self.state_write_timeout, write).await {
                    Ok(written) => written,
                    Err(_) => Err(ShardManagerError::Internal(format!(
                        "persisting the shard lease state timed out after {:?}",
                        self.state_write_timeout
                    ))),
                }
            }
            Err(err) => Err(err),
        };

        match written {
            Ok(new_external_revision) => {
                let stored_at = next_shard_state.revision;
                *current_shard_state = next_shard_state;
                *external_revision = new_external_revision;
                Ok((outcome, stored_at))
            }
            Err(err) => {
                // A lost persistence acknowledgement can leave a newer state in storage.
                self.state_write_uncertain.store(true, Ordering::Relaxed);
                match &err {
                    ShardManagerError::ConcurrentModification => error!(
                        prev_external_revision,
                        "Revision conflict: another shard manager wrote the shard lease state; \
                         the in-memory state is unchanged"
                    ),
                    other => error!(
                        error = %other,
                        "Persisting the shard lease state failed; the in-memory state is unchanged"
                    ),
                }
                // Fail-stop. The loop returns this at the top of its next pass, whether the writer
                // was the loop itself (which also gets it back here) or an out-of-loop one whose
                // own error only ends its request.
                self.record_fatal(err.duplicate()).await;
                Err(err)
            }
        }
    }

    /// Hands a persistence failure to the loop and wakes it. The first one wins: what stops the
    /// process is the first refused write, and a later error is a consequence of it.
    async fn record_fatal(&self, err: ShardManagerError) {
        let mut fatal = self.fatal.lock().await;
        if fatal.is_none() {
            *fatal = Some(err);
        }
        drop(fatal);
        self.change.notify_one();
    }

    /// Revokes the shards that moved away from their old owners, then pushes every executor that
    /// needs one its complete shard set.
    ///
    /// Both are taken from `shard_state`, the state the plan has already been persisted into, so
    /// every delivery names a revision the store holds: a push the one its set was read at, a
    /// revoke the one the move was stored under.
    ///
    /// Revokes are awaited before any push goes out, so a losing executor that could be reached
    /// has dropped a shard before its new owner is told it holds it. One that could not be
    /// reached is reported back and repaired with a full push; until that lands the two hold the
    /// shard at different epochs.
    async fn execute_rebalance(
        worker_executors: Arc<dyn WorkerExecutorService + Send + Sync>,
        shard_state: &ShardLeaseState,
        rebalance: &Rebalance,
        push_to: &BTreeSet<ExecutorId>,
        addrs: &ExecutorAddrs,
    ) -> Result<RebalanceFailures, ShardManagerError> {
        // An idle pass reaches here with nothing planned and nobody owed a copy. Returning before
        // the log keeps a cluster where nothing is happening from announcing a rebalance every
        // tick for as long as it runs.
        if rebalance.get_unassignments().is_empty() && push_to.is_empty() {
            return Ok(RebalanceFailures {
                failed_assignments: BTreeSet::new(),
                failed_unassignments: BTreeSet::new(),
            });
        }

        info!("Beginning rebalance...");

        let failed_unassignments = if rebalance.get_unassignments().is_empty() {
            BTreeSet::new()
        } else {
            info!(
                unassignments = %rebalance.get_unassignments(),
                "Executing shard unassignments",
            );
            revoke_shards(
                worker_executors.clone(),
                rebalance.get_unassignments(),
                shard_state.revision,
                shard_state.executor_count(),
                addrs,
            )
            .await
        };

        if !rebalance.get_assignments().is_empty() {
            info!(
                assignments=%rebalance.get_assignments(),
                "Executing shard assignments",
            );
        }

        let pushes = pushes_for(shard_state, push_to.iter().copied())?;
        let failed_assignments = if pushes.is_empty() {
            BTreeSet::new()
        } else {
            assign_shards(worker_executors.clone(), &pushes, addrs).await
        };

        Ok(RebalanceFailures {
            failed_assignments,
            failed_unassignments,
        })
    }
}

/// The full-replace payloads for `executor_ids`, read off `shard_state`.
///
/// The one place a push is built, so the never-zero `number_of_shards` guard has a single home.
/// An executor's `set_shards` divides by that count, so a push that latched zero would make it
/// divide by zero on its next routing decision. The count is validated against the configuration
/// at startup, which makes a zero here an impossible state rather than a bad request - hence an
/// error that stops the loop rather than a skipped push.
fn pushes_for(
    shard_state: &ShardLeaseState,
    executor_ids: impl Iterator<Item = ExecutorId>,
) -> Result<BTreeMap<ExecutorId, ShardAssignmentPush>, ShardManagerError> {
    let pushes: BTreeMap<ExecutorId, ShardAssignmentPush> = executor_ids
        .filter_map(|executor_id| {
            shard_state
                .assignment_push_for(executor_id)
                .map(|push| (executor_id, push))
        })
        .collect();

    if !pushes.is_empty() && shard_state.number_of_shards == 0 {
        return Err(ShardManagerError::Internal(
            "refusing to push a shard assignment with number_of_shards = 0".to_string(),
        ));
    }

    Ok(pushes)
}

/// Applies the executor removals queued since the last pass and returns the executors that must
/// receive their full shard assignment.
///
/// Registrations are not queued: since `Register` acknowledges only after its own persist, an
/// executor is already in the state by the time the loop runs, and a replacement queues its full
/// assignment through [`ShardManagementChanges::retry_full_assignment`] like any other repair.
fn apply_executor_changes(
    shard_state: &mut ShardLeaseState,
    removed_executors: HashSet<ExecutorId>,
    full_assignment_requests: HashSet<ExecutorId>,
) -> HashSet<ExecutorId> {
    let mut full_assignment_executors: HashSet<ExecutorId> = HashSet::new();

    for executor_id in removed_executors {
        if !shard_state.has_executor(executor_id) {
            debug!(
                executor_id = %executor_id,
                "Executor to be removed is no longer registered"
            );
            continue;
        }
        let released = shard_state.remove_executor(executor_id);
        info!(
            executor_id = %executor_id,
            released_shards = released.len(),
            "Executor removed"
        );
    }

    for executor_id in full_assignment_requests {
        if shard_state.has_executor(executor_id) {
            full_assignment_executors.insert(executor_id);
        }
    }

    full_assignment_executors
}

/// The executors an operation of the pass did not reach. Each is queued for a full push of the
/// set the store records for it.
#[derive(Debug)]
struct RebalanceFailures {
    failed_assignments: BTreeSet<ExecutorId>,
    failed_unassignments: BTreeSet<ExecutorId>,
}

/// Changes accumulated between two passes of the shard management loop.
#[derive(Debug)]
struct ShardManagementChanges {
    removed_executors: HashSet<ExecutorId>,
    full_assignment_requests: HashSet<ExecutorId>,
}

impl ShardManagementChanges {
    pub fn new(
        full_assignment_requests: HashSet<ExecutorId>,
        removed_executors: HashSet<ExecutorId>,
    ) -> Self {
        ShardManagementChanges {
            removed_executors,
            full_assignment_requests,
        }
    }

    pub fn remove_executor(&mut self, executor_id: ExecutorId) {
        self.full_assignment_requests.remove(&executor_id);
        self.removed_executors.insert(executor_id);
    }

    pub fn retry_full_assignment(&mut self, executor_id: ExecutorId) {
        if !self.removed_executors.contains(&executor_id) {
            self.full_assignment_requests.insert(executor_id);
        }
    }

    pub fn reset(&mut self) -> (HashSet<ExecutorId>, HashSet<ExecutorId>) {
        let removed = std::mem::take(&mut self.removed_executors);
        let full = std::mem::take(&mut self.full_assignment_requests);
        (removed, full)
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use super::*;
    use crate::sharding::model::ShardEpoch;
    use golem_common::model::ShardId;
    use std::net::{IpAddr, Ipv4Addr};
    use uuid::Uuid;

    const TTL: Duration = Duration::from_secs(60);

    fn t0() -> jiff::Timestamp {
        jiff::Timestamp::new(1_700_000_000, 0).unwrap()
    }

    fn executor(idx: u128) -> ExecutorId {
        ExecutorId(Uuid::from_u128(idx))
    }

    fn addr(idx: u8) -> ExecutorAddr {
        ExecutorAddr {
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, idx)),
            port: 9000 + idx as u16,
        }
    }

    fn shards(ids: &[i64]) -> BTreeSet<ShardId> {
        ids.iter().copied().map(ShardId::new).collect()
    }

    #[test]
    async fn live_shard_epoch_refuses_a_committed_move_with_a_lost_reply() {
        struct LostWriteReply(Mutex<ShardLeaseState>);

        #[async_trait::async_trait]
        impl RoutingTablePersistence for LostWriteReply {
            async fn read(&self) -> Result<(ShardLeaseState, ExternalRevision), ShardManagerError> {
                let state = self.0.lock().await;
                Ok((state.clone(), state.revision.0 as i64 + 1))
            }

            async fn write(
                &self,
                state: &ShardLeaseState,
                _: ExternalRevision,
            ) -> Result<ExternalRevision, ShardManagerError> {
                *self.0.lock().await = state.clone();
                Err(ShardManagerError::Internal("lost reply".into()))
            }
        }

        let shard = ShardId::new(0);
        let mut initial = ShardLeaseState::new(1);
        for id in [1, 2] {
            initial.add_executor(executor(id.into()), addr(id), None, Timestamp::now(), TTL);
        }
        initial.assign_shard(executor(1), shard);
        let persistence = Arc::new(LostWriteReply(Mutex::new(initial.clone())));
        let manager = ShardManagement {
            shard_state: Arc::new(RwLock::new(initial)),
            change: Arc::new(Notify::new()),
            updates: Arc::new(Mutex::new(ShardManagementChanges::new(
                HashSet::new(),
                HashSet::new(),
            ))),
            persistence: persistence.clone(),
            external_revision: Arc::new(Mutex::new(1)),
            lease_ttl: TTL,
            state_write_timeout: TTL,
            state_write_uncertain: Arc::new(AtomicBool::new(false)),
            fatal: Arc::new(Mutex::new(None)),
        };
        assert_eq!(
            manager.live_shard_epoch(shard).await.unwrap(),
            Some(ShardEpoch(0))
        );

        assert!(
            manager
                .mutate_and_persist(|state| state.assign_shard(executor(2), shard))
                .await
                .is_err()
        );
        assert_eq!(
            persistence.read().await.unwrap().0.epoch_for_shard(shard),
            Some(ShardEpoch(1))
        );
        assert!(manager.fatal.lock().await.take().is_some());
        assert!(matches!(
            manager.live_shard_epoch(shard).await,
            Err(ShardManagerError::Internal(message))
                if message == "the persisted shard lease state is uncertain"
        ));
    }

    #[test]
    async fn epoch_lookup_refuses_expiry_during_validation() {
        struct SlowValidation;

        #[async_trait::async_trait]
        impl RoutingTablePersistence for SlowValidation {
            async fn read(&self) -> Result<(ShardLeaseState, ExternalRevision), ShardManagerError> {
                tokio::time::sleep(Duration::from_millis(1100)).await;
                Ok((ShardLeaseState::new(1), 1))
            }

            async fn write(
                &self,
                _: &ShardLeaseState,
                _: ExternalRevision,
            ) -> Result<ExternalRevision, ShardManagerError> {
                panic!("epoch lookup must not write")
            }
        }

        let shard = ShardId::new(0);
        let mut initial = ShardLeaseState::new(1);
        initial.add_executor(
            executor(1),
            addr(1),
            None,
            Timestamp::now(),
            Duration::from_secs(1),
        );
        initial.assign_shard(executor(1), shard);
        let manager = ShardManagement {
            shard_state: Arc::new(RwLock::new(initial)),
            change: Arc::new(Notify::new()),
            updates: Arc::new(Mutex::new(ShardManagementChanges::new(
                HashSet::new(),
                HashSet::new(),
            ))),
            persistence: Arc::new(SlowValidation),
            external_revision: Arc::new(Mutex::new(1)),
            lease_ttl: TTL,
            state_write_timeout: TTL,
            state_write_uncertain: Arc::new(AtomicBool::new(false)),
            fatal: Arc::new(Mutex::new(None)),
        };
        assert!(matches!(
            manager.live_shard_epoch(shard).await,
            Err(ShardManagerError::Internal(message))
                if message == "shard lease expired during the authority check"
        ));
    }

    #[test]
    // Registration is applied inline by `register_executor`, before the loop runs, so by the time
    // the pass applies the queued removal of the instance that was replaced, that instance is
    // already gone and the removal must not take the transferred shards away again.
    fn a_removal_queued_for_an_instance_replaced_inline_releases_nothing() {
        let mut shard_state = ShardLeaseState::new(4);
        shard_state.add_executor(executor(1), addr(1), None, t0(), TTL);
        shard_state.add_executor(executor(2), addr(2), None, t0(), TTL);
        for shard_id in [0, 1] {
            shard_state.assign_shard(executor(1), ShardId::new(shard_id));
        }
        for shard_id in [2, 3] {
            shard_state.assign_shard(executor(2), ShardId::new(shard_id));
        }

        // the health check reported executor 1 unhealthy, and the restarted process at the same
        // address registered (as executor 3) - which persists immediately and asks for a full
        // assignment - before the loop woke up
        shard_state.add_executor(executor(3), addr(1), None, t0(), TTL);
        assert_eq!(
            shard_state.shards_for_executor(executor(3)),
            Some(shards(&[0, 1]))
        );

        let full = apply_executor_changes(
            &mut shard_state,
            HashSet::from([executor(1)]),
            HashSet::from([executor(3)]),
        );

        assert_eq!(full, HashSet::from([executor(3)]));
        assert!(!shard_state.has_executor(executor(1)));
        assert_eq!(
            shard_state.shards_for_executor(executor(3)),
            Some(shards(&[0, 1]))
        );
        assert_eq!(
            shard_state.shards_for_executor(executor(2)),
            Some(shards(&[2, 3]))
        );
        assert_eq!(
            shard_state.epoch_for_shard(ShardId::new(0)),
            Some(ShardEpoch(1))
        );
        assert!(shard_state.get_unassigned_shards().is_empty());
        assert!(shard_state.pending_rebalance.is_empty());
        assert!(shard_state.check_invariants().is_ok());
    }

    #[test]
    fn removal_of_an_executor_releases_its_shards_and_full_requests_are_filtered() {
        let mut shard_state = ShardLeaseState::new(4);
        shard_state.add_executor(executor(1), addr(1), None, t0(), TTL);
        shard_state.add_executor(executor(2), addr(2), None, t0(), TTL);
        shard_state.assign_shard(executor(1), ShardId::new(0));
        shard_state.assign_shard(executor(2), ShardId::new(1));

        let full = apply_executor_changes(
            &mut shard_state,
            HashSet::from([executor(1)]),
            HashSet::from([executor(1), executor(2), executor(9)]),
        );

        assert_eq!(full, HashSet::from([executor(2)]));
        assert!(!shard_state.has_executor(executor(1)));
        assert_eq!(shard_state.pending_rebalance, shards(&[0]));
        assert_eq!(shard_state.get_unassigned_shards(), shards(&[0, 2, 3]));
    }

    #[test]
    // The other interleaving: the removal is applied while the previous instance is still
    // registered, so its shards are released and the restart that registers afterwards starts
    // empty. Nothing is lost - the released shards are unassigned and the next plan re-homes them.
    fn a_removal_applied_before_the_restart_registers_releases_the_shards() {
        let mut shard_state = ShardLeaseState::new(4);
        shard_state.add_executor(executor(1), addr(1), None, t0(), TTL);
        shard_state.assign_shard(executor(1), ShardId::new(0));
        shard_state.assign_shard(executor(1), ShardId::new(1));

        let full = apply_executor_changes(
            &mut shard_state,
            HashSet::from([executor(1)]),
            HashSet::new(),
        );
        assert!(full.is_empty());
        assert_eq!(shard_state.pending_rebalance, shards(&[0, 1]));

        // the restart registers at the same address afterwards: no predecessor to inherit from
        assert_eq!(
            shard_state.add_executor(executor(3), addr(1), None, t0(), TTL),
            None
        );
        assert_eq!(
            shard_state.shards_for_executor(executor(3)),
            Some(BTreeSet::new())
        );
        assert_eq!(shard_state.get_unassigned_shards(), shards(&[0, 1, 2, 3]));
        assert!(shard_state.check_invariants().is_ok());
    }

    #[test]
    fn unregistering_drops_a_queued_full_assignment_of_the_same_executor() {
        let mut changes = ShardManagementChanges::new(HashSet::new(), HashSet::new());
        changes.retry_full_assignment(executor(3));
        changes.remove_executor(executor(3));
        changes.retry_full_assignment(executor(3)); // ignored: queued for removal
        changes.retry_full_assignment(executor(4));

        let (removed, full) = changes.reset();
        assert_eq!(removed, HashSet::from([executor(3)]));
        assert_eq!(full, HashSet::from([executor(4)]));

        let (removed, full) = changes.reset();
        assert!(removed.is_empty() && full.is_empty());
    }
}
