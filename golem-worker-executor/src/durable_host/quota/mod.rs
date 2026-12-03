// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source Available License v1.1 (the "License");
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

pub mod types;

use crate::durable_host::concurrent::{CallReplayOutcome, DurableCallSession, NotCancellable};
use crate::durable_host::quota::types::{LeaseInterestHandle, QuotaTokenEntry, ReservationEntry};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::preview2::golem::quota::types::{FailedReservation, Host, HostReservation};
use crate::services::HasWorker;
use crate::services::quota::LeaseInterest;
use crate::workerctx::WorkerCtx;

use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::host_functions;
use golem_common::model::oplog::payload::{
    HostRequestQuotaCommitRequest, HostRequestQuotaReserveRequest, HostRequestQuotaTokenRequest,
    HostResponseQuotaCommitResult, HostResponseQuotaReserveResult, HostResponseQuotaTokenAcquired,
};
use golem_common::model::quota::ReserveResult;
use golem_common::model::quota::ResourceName;
use golem_common::model::{ScheduledAction, Timestamp};
use golem_schema::schema::schema_value::QuotaTokenValuePayload;
use golem_schema::schema::wit::wire::HostQuotaTokenWithStore;
use golem_schema::schema::wit::{QuotaTokenHandleRep, QuotaTokenResolver};
use golem_service_base::error::worker_executor::GolemSpecificWasmTrap;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use tracing::debug;
use wasmtime::component::{Accessor, Resource};

use crate::durable_host::schema_value_stream::CoreTypesHost;

/// Borrow the [`QuotaTokenEntry`] stored inside a `quota-token` resource handle.
///
/// The resource's table representation is the opaque
/// [`QuotaTokenHandleRep`]; this downcasts it back to the executor's real lease
/// state. A type mismatch is a host invariant violation and fails loudly.
fn token_entry<'a, Ctx: WorkerCtx>(
    ctx: &'a mut DurableWorkerCtx<Ctx>,
    token: &Resource<QuotaTokenHandleRep>,
) -> anyhow::Result<&'a QuotaTokenEntry> {
    ctx.table()
        .get(token)?
        .downcast_ref::<QuotaTokenEntry>()
        .ok_or_else(|| anyhow::anyhow!("quota-token resource had unexpected payload type"))
}

/// Mutable variant of [`token_entry`].
fn token_entry_mut<'a, Ctx: WorkerCtx>(
    ctx: &'a mut DurableWorkerCtx<Ctx>,
    token: &Resource<QuotaTokenHandleRep>,
) -> anyhow::Result<&'a mut QuotaTokenEntry> {
    ctx.table()
        .get_mut(token)?
        .downcast_mut::<QuotaTokenEntry>()
        .ok_or_else(|| anyhow::anyhow!("quota-token resource had unexpected payload type"))
}

/// Ensure the token is live, acquiring a lease if it is still pending.
/// Returns a mutable reference to the `LeaseInterest`.
async fn get_live_lease_interest<'a, Ctx: WorkerCtx>(
    ctx: &'a mut DurableWorkerCtx<Ctx>,
    token_resource: &Resource<QuotaTokenHandleRep>,
) -> anyhow::Result<&'a mut LeaseInterest> {
    let svc = ctx.state.quota_service.clone();
    let entry = token_entry_mut(ctx, token_resource)?;

    if let LeaseInterestHandle::Live(ref mut interest) = entry.lease {
        return Ok(interest);
    }

    let interest = match &entry.lease {
        LeaseInterestHandle::Pending(p) => {
            svc.acquire(
                p.environment_id,
                p.resource_name.clone(),
                p.expected_use,
                p.last_credit,
                Some(p.last_credit_at),
            )
            .await
        }
        LeaseInterestHandle::Live(_) => {
            return Err(
                golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                    "unexpected live lease interest variant during pending lease acquire",
                )
                .into(),
            );
        }
    };

    entry.lease = LeaseInterestHandle::Live(interest);

    match &mut entry.lease {
        LeaseInterestHandle::Live(i) => Ok(i),
        _ => Err(
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "lease interest is not live after being set to live",
            )
            .into(),
        ),
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn new_token(
        &mut self,
        resource_name: String,
        expected_use: u64,
    ) -> anyhow::Result<Resource<QuotaTokenHandleRep>> {
        let env_id = self.owned_agent_id.environment_id;
        let rn = ResourceName(resource_name.clone());

        // `WriteLocal` (no external side effect): re-executable on an incomplete `Start`, so the
        // live acquire runs from one shared block for both the live and incomplete-replay paths.
        let mut handle =
            DurableCallSession::<host_functions::GolemQuotaTokenNew, NotCancellable>::start(
                self,
                HostRequestQuotaTokenRequest {
                    resource_name,
                    expected_use,
                },
                DurableFunctionType::WriteLocal,
            )
            .await?;

        let token_entry = 'token: {
            if !handle.is_live() {
                match handle.replay(self).await? {
                    CallReplayOutcome::Replayed(replayed) => {
                        let credit_at = jiff::Timestamp::from_millisecond(replayed.credit_at_ms)
                            .unwrap_or_else(|_| jiff::Timestamp::now());

                        // Credit is always 0 on a fresh acquire; timestamp is restored from oplog.
                        break 'token QuotaTokenEntry::pending(
                            env_id,
                            rn,
                            expected_use,
                            0,
                            credit_at,
                        );
                    }
                    CallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let svc = self.state.quota_service.clone();
            let interest = svc.acquire(env_id, rn, expected_use, 0, None).await;
            let credit_at_ms = interest
                .last_credit_value_at
                .as_nanosecond()
                .div_euclid(1_000_000) as i64;
            handle
                .complete(self, HostResponseQuotaTokenAcquired { credit_at_ms })
                .await?;
            QuotaTokenEntry::live(interest)
        };

        let resource = self.table().push(QuotaTokenHandleRep::new(token_entry))?;
        Ok(resource)
    }

    async fn reserve(
        &mut self,
        self_: Resource<QuotaTokenHandleRep>,
        amount: u64,
    ) -> anyhow::Result<Result<Resource<ReservationEntry>, FailedReservation>> {
        let mut handle =
            DurableCallSession::<host_functions::GolemQuotaTokenReserve, NotCancellable>::start(
                self,
                HostRequestQuotaReserveRequest { amount },
                DurableFunctionType::WriteRemote,
            )
            .await?;

        let reserve_result = 'reserve: {
            if !handle.is_live() {
                match handle.replay(self).await? {
                    CallReplayOutcome::Replayed(replayed) => {
                        let credit_at =
                            jiff::Timestamp::from_millisecond(replayed.credit_after_at_ms)
                                .unwrap_or_else(|_| jiff::Timestamp::now());

                        token_entry_mut(self, &self_)?
                            .update_replayed_credit(replayed.credit_after, credit_at)?;

                        break 'reserve replayed.result;
                    }
                    CallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let svc = self.state.quota_service.clone();
            let interest = match get_live_lease_interest(self, &self_).await {
                Ok(interest) => interest,
                Err(err) => {
                    return Err(handle.trap(err));
                }
            };
            let result = svc.try_reserve(interest, amount).await;

            let credit_after = interest.last_credit_value;
            let credit_after_at_ms = interest
                .last_credit_value_at
                .as_nanosecond()
                .div_euclid(1_000_000) as i64;

            handle
                .complete(
                    self,
                    HostResponseQuotaReserveResult {
                        result: result.clone(),
                        credit_after,
                        credit_after_at_ms,
                    },
                )
                .await?;

            result
        };

        match reserve_result {
            ReserveResult::Ok(reservation) => {
                let res_entry = ReservationEntry {
                    reservation,
                    token: Resource::new_own(self_.rep()),
                };
                Ok(Ok(self.table().push(res_entry)?))
            }
            ReserveResult::InsufficientAllocation {
                enforcement_action,
                estimated_wait_nanos,
            } => {
                use golem_common::model::quota::EnforcementAction;
                match enforcement_action {
                    EnforcementAction::Reject => {
                        debug!("Rejecting reservation ({estimated_wait_nanos:?})");
                        Ok(Err(FailedReservation {
                            estimated_wait_nanos,
                        }))
                    }
                    EnforcementAction::Throttle => {
                        // A recorded throttle replays into this arm too. A never-live owner
                        // refuses it before it schedules a `Resume` or suspends, either of which
                        // would leave its update without an outcome.
                        self.state
                            .refuse_native_peer_effect("quota::throttle-resume")?;
                        let agent_created_by = self.created_by();
                        let owned_agent_id = self.owned_agent_id().clone();
                        let target_worker_fingerprint = self
                            .public_state
                            .worker()
                            .get_initial_worker_metadata()
                            .fingerprint;
                        let scheduler_service = self.scheduler_service();
                        let agent_mode = self.agent_mode();

                        debug!(
                            "Throttling agent due to failed quota reservation ({estimated_wait_nanos:?})"
                        );
                        let (environment_id, resource_name) = {
                            let quota_token = token_entry(self, &self_)?;
                            (
                                quota_token.environment_id(),
                                quota_token.resource_name().clone(),
                            )
                        };
                        if agent_mode == AgentMode::Durable
                            && let Some(estimated_wait_nanos) = estimated_wait_nanos
                        {
                            // schedule a continuation for when we expect the quota to be ready to serve us. If it still doesn't have capacity
                            // we will just end up suspending again.
                            let estimated_wait_nanos_i64 = if estimated_wait_nanos > i64::MAX as u64
                            {
                                i64::MAX
                            } else {
                                estimated_wait_nanos as i64
                            };
                            let next_attempt_time: jiff::Timestamp = jiff::Timestamp::now()
                                .checked_add(jiff::SignedDuration::from_nanos(
                                    estimated_wait_nanos_i64,
                                ))
                                .unwrap_or(jiff::Timestamp::MAX);
                            scheduler_service
                                .schedule(
                                    next_attempt_time,
                                    ScheduledAction::Resume {
                                        agent_created_by,
                                        owned_agent_id,
                                        target_worker_fingerprint,
                                    },
                                )
                                .await;
                        }
                        anyhow::bail!(GolemSpecificWasmTrap::AgentThrottledByQuota {
                            environment_id,
                            resource_name,
                            timestamp: Timestamp::now_utc()
                        })
                    }
                    EnforcementAction::Terminate => {
                        debug!(
                            "Terminating agent due to failed quota reservation ({estimated_wait_nanos:?})"
                        );
                        let quota_token = token_entry(self, &self_)?;
                        anyhow::bail!(GolemSpecificWasmTrap::AgentTerminatedByQuota {
                            environment_id: quota_token.environment_id(),
                            resource_name: quota_token.resource_name().clone()
                        })
                    }
                }
            }
        }
    }

    async fn split(
        &mut self,
        self_: Resource<QuotaTokenHandleRep>,
        child_expected_use: u64,
    ) -> anyhow::Result<Resource<QuotaTokenHandleRep>> {
        DurabilityHost::observe_function_call(self, "golem::quota::quota-token", "split");

        let child_entry = {
            let entry = token_entry_mut(self, &self_)?;
            match &mut entry.lease {
                LeaseInterestHandle::Live(interest) => {
                    let child_interest = interest
                        .split(child_expected_use)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    QuotaTokenEntry::live(child_interest)
                }
                LeaseInterestHandle::Pending(p) => {
                    if child_expected_use > p.expected_use {
                        anyhow::bail!(
                            "cannot split {} units from a token with only {} expected-use",
                            child_expected_use,
                            p.expected_use
                        );
                    }
                    let parent_expected_use = p.expected_use - child_expected_use;
                    // Proportional credit split.
                    let child_credit = if p.expected_use > 0 {
                        (p.last_credit as i128 * child_expected_use as i128
                            / p.expected_use as i128) as i64
                    } else {
                        0
                    };
                    let parent_credit = p.last_credit - child_credit;
                    let credit_at = p.last_credit_at;

                    p.expected_use = parent_expected_use;
                    p.last_credit = parent_credit;

                    QuotaTokenEntry::pending(
                        p.environment_id,
                        p.resource_name.clone(),
                        child_expected_use,
                        child_credit,
                        credit_at,
                    )
                }
            }
        };

        let child_resource = self.table().push(QuotaTokenHandleRep::new(child_entry))?;
        Ok(child_resource)
    }

    async fn merge(
        &mut self,
        self_: Resource<QuotaTokenHandleRep>,
        other: Resource<QuotaTokenHandleRep>,
    ) -> anyhow::Result<()> {
        DurabilityHost::observe_function_call(self, "golem::quota::quota-token", "merge");

        // Reject merging a token into itself before deleting any entry: `self_`
        // is borrowed and `other` is owned, but a caller can pass the same
        // underlying resource as both. Without this guard `delete(other)` would
        // remove the entry and the subsequent `token_entry_mut(self_)` would
        // fail, losing the token on a malformed call.
        if self_.rep() == other.rep() {
            anyhow::bail!("cannot merge a quota token with itself");
        }

        // Validate that both tokens refer to the same resource before consuming `other`.
        let (self_env, self_rn) = {
            let e = token_entry(self, &self_)?;
            (e.environment_id(), e.resource_name().clone())
        };
        let (other_env, other_rn) = {
            let e = token_entry(self, &other)?;
            (e.environment_id(), e.resource_name().clone())
        };
        if self_env != other_env || self_rn != other_rn {
            anyhow::bail!(
                "cannot merge tokens for different resources: `{}` vs `{}`",
                self_rn,
                other_rn
            );
        }

        // Consume `other` from the resource table, taking ownership of its
        // lease state out of the opaque handle representation.
        let other_entry = self
            .table()
            .delete(other)?
            .into_payload::<QuotaTokenEntry>()
            .map_err(|_| anyhow::anyhow!("quota-token resource had unexpected payload type"))?;

        let self_entry = token_entry_mut(self, &self_)?;
        match (&mut self_entry.lease, other_entry.lease) {
            (
                LeaseInterestHandle::Live(self_interest),
                LeaseInterestHandle::Live(other_interest),
            ) => {
                self_interest
                    .merge(other_interest)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            (LeaseInterestHandle::Pending(p), LeaseInterestHandle::Pending(other_p)) => {
                p.expected_use = p.expected_use.saturating_add(other_p.expected_use);
                p.last_credit = p.last_credit.saturating_add(other_p.last_credit);
            }
            (LeaseInterestHandle::Live(interest), LeaseInterestHandle::Pending(other_p)) => {
                interest.expected_use = interest.expected_use.saturating_add(other_p.expected_use);
                interest.credit_rate =
                    interest.expected_use as f64 * crate::services::quota::CREDIT_RATE_FACTOR;
                interest.max_credit = crate::services::quota::max_credit_for(interest.expected_use);
                interest.last_credit_value = interest
                    .last_credit_value
                    .saturating_add(other_p.last_credit)
                    .min(interest.max_credit);
            }
            (LeaseInterestHandle::Pending(p), LeaseInterestHandle::Live(other_interest)) => {
                p.expected_use = p.expected_use.saturating_add(other_interest.expected_use);
                p.last_credit = p
                    .last_credit
                    .saturating_add(other_interest.last_credit_value);
            }
        }

        Ok(())
    }
}

/// Host side of the `golem:core/types@2.0.0` `quota-token` resource.
///
/// The resource itself is defined in `golem:core/types` (so it can travel
/// inside a `schema-value-tree` as an opaque owned handle) and is bound to the
/// opaque [`QuotaTokenHandleRep`] by golem-schema. The only operation the core
/// interface declares for it is `drop`, which releases the underlying lease
/// state back to the executor pool.
impl<T: Send + 'static, Ctx: WorkerCtx> HostQuotaTokenWithStore<T> for CoreTypesHost<Ctx> {
    async fn drop(
        accessor: &Accessor<T, Self>,
        rep: Resource<QuotaTokenHandleRep>,
    ) -> anyhow::Result<()> {
        accessor.with(|mut access| {
            let ctx = access.get();
            DurabilityHost::observe_function_call(ctx, "golem::core::quota-token", "drop");
            ctx.table().delete(rep)?;
            Ok(())
        })
    }
}

/// Boundary bridge that converts owned `quota-token` handles carried inside a
/// `schema-value-tree` to/from the trusted [`QuotaTokenValuePayload`] snapshot.
///
/// These are pure resource-table operations: lifting a handle consumes it and
/// snapshots its current credit state; lowering a snapshot materializes a fresh
/// *pending* token whose live lease is re-acquired lazily on first use (matching
/// the pre-refactor record-based transfer). No durable oplog entry is written
/// here; the durable/cross-executor representation is the snapshot embedded in
/// the surrounding value, never the live lease.
impl<Ctx: WorkerCtx> QuotaTokenResolver for DurableWorkerCtx<Ctx> {
    type Error = WorkerExecutorError;

    fn snapshot_handle(
        &mut self,
        handle: Resource<QuotaTokenHandleRep>,
    ) -> Result<QuotaTokenValuePayload, Self::Error> {
        let entry = self
            .table()
            .delete(handle)
            .map_err(|e| WorkerExecutorError::runtime(format!("invalid quota-token handle: {e}")))?
            .into_payload::<QuotaTokenEntry>()
            .map_err(|_| {
                WorkerExecutorError::runtime("quota-token resource had unexpected payload type")
            })?;

        Ok(QuotaTokenValuePayload {
            environment_id: golem_schema::model::EnvironmentId::new(entry.environment_id().0),
            resource_name: entry.resource_name().clone().0,
            expected_use: entry.expected_use(),
            last_credit: entry.last_credit(),
            last_credit_at: *entry.last_credit_at(),
        })
    }

    fn handle_from_snapshot(
        &mut self,
        snapshot: &QuotaTokenValuePayload,
    ) -> Result<Resource<QuotaTokenHandleRep>, Self::Error> {
        let entry = QuotaTokenEntry::pending(
            EnvironmentId(snapshot.environment_id.uuid),
            ResourceName(snapshot.resource_name.clone()),
            snapshot.expected_use,
            snapshot.last_credit,
            snapshot.last_credit_at,
        );
        self.table()
            .push(QuotaTokenHandleRep::new(entry))
            .map_err(|e| {
                WorkerExecutorError::runtime(format!("failed to create quota-token handle: {e}"))
            })
    }

    fn drop_handle(&mut self, handle: Resource<QuotaTokenHandleRep>) {
        let _ = self.table().delete(handle);
    }
}

impl<Ctx: WorkerCtx> HostReservation for DurableWorkerCtx<Ctx> {
    async fn commit(&mut self, self_: Resource<ReservationEntry>, used: u64) -> anyhow::Result<()> {
        let entry = self.table().delete(self_)?;

        let mut handle = DurableCallSession::<
            host_functions::GolemQuotaReservationCommit,
            NotCancellable,
        >::start(
            self,
            HostRequestQuotaCommitRequest { used },
            DurableFunctionType::WriteRemote,
        )
        .await?;

        if !handle.is_live() {
            match handle.replay(self).await? {
                CallReplayOutcome::Replayed(replayed) => {
                    let token_resource: Resource<QuotaTokenHandleRep> =
                        Resource::new_own(entry.token.rep());

                    let credit_at = jiff::Timestamp::from_millisecond(replayed.credit_after_at_ms)
                        .unwrap_or_else(|_| jiff::Timestamp::now());

                    token_entry_mut(self, &token_resource)?
                        .update_replayed_credit(replayed.credit_after, credit_at)?;

                    return Ok(());
                }
                CallReplayOutcome::Incomplete(live) => handle = live,
            }
        }

        let token_resource: Resource<QuotaTokenHandleRep> = Resource::new_own(entry.token.rep());
        let svc = self.state.quota_service.clone();

        let interest = match get_live_lease_interest(self, &token_resource).await {
            Ok(interest) => interest,
            Err(err) => {
                return Err(handle.trap(err));
            }
        };
        svc.commit(interest, entry.reservation, used).await;
        let credit_after = interest.last_credit_value;
        let credit_after_at_ms = interest
            .last_credit_value_at
            .as_nanosecond()
            .div_euclid(1_000_000) as i64;

        handle
            .complete(
                self,
                HostResponseQuotaCommitResult {
                    credit_after,
                    credit_after_at_ms,
                },
            )
            .await?;

        Ok(())
    }

    async fn drop(&mut self, rep: Resource<ReservationEntry>) -> anyhow::Result<()> {
        DurabilityHost::observe_function_call(self, "golem::quota::reservation", "drop");
        self.table().delete(rep)?;
        Ok(())
    }
}
