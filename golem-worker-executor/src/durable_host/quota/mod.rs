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

pub(crate) mod recipe;
pub mod types;

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::{
    AccessorContext, CallReplayOutcome, Cancellable, DeferredCallReplayOutcome, DurableCallSession,
    NotCancellable,
};
use crate::durable_host::quota::types::{
    LeaseInterestHandle, QuotaTokenEntry, QuotaTokenHandle, ReservationEntry,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::preview2::golem::quota::types::{
    FailedReservation, Host, HostReservation, HostReservationWithStore, HostWithStore,
};
use crate::services::HasWorker;
use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
use crate::services::quota::{LeaseInterest, QuotaAllocation, QuotaGrant, QuotaService};
use crate::workerctx::WorkerCtx;

use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::host_functions;
use golem_common::model::oplog::payload::{
    HostRequestQuotaCommitRequest, HostRequestQuotaMergeRequest, HostRequestQuotaReserveRequest,
    HostRequestQuotaSplitRequest, HostRequestQuotaTokenRequest, HostResponseQuotaCommitResult,
    HostResponseQuotaMergeResult, HostResponseQuotaReserveResult, HostResponseQuotaSplitResult,
    HostResponseQuotaTokenAcquired, QuotaSplitCredit, QuotaTokenId,
};
use golem_common::model::quota::ReserveResult;
use golem_common::model::quota::ResourceName;
use golem_common::model::{ScheduledAction, Timestamp};
use golem_schema::schema::schema_value::QuotaTokenValuePayload;
use golem_schema::schema::wit::wire::HostQuotaTokenWithStore;
use golem_schema::schema::wit::{QuotaTokenHandleRep, QuotaTokenResolver};
use golem_service_base::error::worker_executor::GolemSpecificWasmTrap;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use tracing::debug;
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::durable_host::schema_value_stream::CoreTypesHost;

fn token_entry<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    token: &Resource<QuotaTokenHandleRep>,
) -> anyhow::Result<QuotaTokenHandle> {
    ctx.table()
        .get(token)?
        .downcast_ref::<QuotaTokenHandle>()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("quota-token resource had unexpected payload type"))
}

async fn lock_token_terminal(entry: &QuotaTokenHandle) -> tokio::sync::OwnedMutexGuard<()> {
    let terminal = entry.lock().unwrap().terminal.clone();
    terminal.lock_owned().await
}

/// Keeps the grant refundable and other token mutations excluded until publication.
struct ReservePublication {
    grant: Option<QuotaGrant>,
    entry: QuotaTokenHandle,
    interest: LeaseInterest,
    _terminal: tokio::sync::OwnedMutexGuard<()>,
}

impl ReservePublication {
    fn publish(self) {
        if let Some(grant) = self.grant {
            grant.disarm();
        }
        self.entry.lock().unwrap().lease = LeaseInterestHandle::Live(self.interest);
    }

    /// Gives up a reserve whose persistence is unknown: the grant stays charged to the lease,
    /// and the token keeps its previous interest.
    fn forfeit(self) {
        if let Some(grant) = self.grant {
            grant.disarm();
        }
    }
}

async fn prepare_reserve_publication(
    svc: &dyn QuotaService,
    entry: QuotaTokenHandle,
    allocation: QuotaAllocation,
) -> (HostResponseQuotaReserveResult, ReservePublication) {
    let terminal = lock_token_terminal(&entry).await;
    let interest = get_live_lease_interest(svc, &entry).await;
    let (result, interest, grant) = match allocation {
        QuotaAllocation::Granted(grant) => {
            let (reservation, interest) = grant.prepare(interest);
            (ReserveResult::Ok(reservation), interest, Some(grant))
        }
        QuotaAllocation::InsufficientAllocation {
            enforcement_action,
            estimated_wait_nanos,
        } => (
            ReserveResult::InsufficientAllocation {
                enforcement_action,
                estimated_wait_nanos,
            },
            interest,
            None,
        ),
    };
    let at = interest.last_credit_value_at;
    (
        HostResponseQuotaReserveResult {
            result,
            credit_after: interest.last_credit_value,
            credit_at_seconds: at.as_second(),
            credit_at_nanos: at.subsec_nanosecond(),
        },
        ReservePublication {
            grant,
            entry,
            interest,
            _terminal: terminal,
        },
    )
}

/// Ensure the token is live while the caller holds its terminal gate.
async fn get_live_lease_interest(
    svc: &dyn QuotaService,
    entry: &QuotaTokenHandle,
) -> LeaseInterest {
    let lease = entry.lock().unwrap().lease.clone();
    match lease {
        LeaseInterestHandle::Pending(p) => {
            let interest = svc
                .acquire(
                    p.environment_id,
                    p.resource_name,
                    p.expected_use,
                    p.last_credit,
                    Some(p.last_credit_at),
                )
                .await;
            entry.lock().unwrap().lease = LeaseInterestHandle::Live(interest.clone());
            interest
        }
        LeaseInterestHandle::Live(interest) => interest,
    }
}

pub(crate) fn schedule_quota_retry_for_trap<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    error: &anyhow::Error,
) -> impl Future<Output = ()> + Send + use<Ctx> {
    let at = match error.root_cause().downcast_ref::<GolemSpecificWasmTrap>() {
        Some(GolemSpecificWasmTrap::AgentThrottledByQuota { retry_at, .. }) => *retry_at,
        _ => None,
    };
    let retry = (ctx.agent_mode() == AgentMode::Durable)
        .then_some(at)
        .flatten()
        .map(|at| {
            (
                ctx.scheduler_service(),
                at,
                ScheduledAction::Resume {
                    agent_created_by: ctx.created_by(),
                    owned_agent_id: ctx.owned_agent_id().clone(),
                    target_worker_fingerprint: ctx
                        .public_state
                        .worker()
                        .get_initial_worker_metadata()
                        .fingerprint,
                },
            )
        });
    async move {
        if let Some((scheduler, at, action)) = retry {
            scheduler.schedule(at, action).await;
        }
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn reserve(
        accessor: &Accessor<U, Self>,
        self_: Resource<QuotaTokenHandleRep>,
        amount: u64,
    ) -> anyhow::Result<Result<Resource<ReservationEntry>, FailedReservation>> {
        let (entry, svc, worker) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            Ok::<_, anyhow::Error>((
                token_entry(ctx, &self_)?,
                ctx.state.quota_service.clone(),
                ctx.public_state.worker(),
            ))
        })?;
        let token = entry.lock().unwrap().id;
        let mut handle =
            DurableCallSession::<host_functions::GolemQuotaTokenReserve, Cancellable>::start_access(
                accessor,
                accessor.getter(),
                HostRequestQuotaReserveRequest { token, amount },
                DurableFunctionType::WriteRemote,
            )
            .await?;

        let reserve_start = handle.start_index();
        let (reserve_result, delivery, grant_delivery) = 'reserve: {
            if !handle.is_live() {
                let request = handle
                    .recorded_request_access(accessor, accessor.getter())
                    .await
                    .map_err(|err| {
                        handle.trap(with_import_access(accessor, |mut access| {
                            access
                                .get()
                                .classify_quota_request_error(reserve_start, err)
                        }))
                    })?;
                if request.token != token || request.amount != amount {
                    return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                        reserve_start,
                        format!("reserve {} units from {:?}", request.amount, request.token),
                        format!("reserve {amount} units from {token:?}"),
                    )));
                }
                match handle
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(replayed, delivery) => {
                        let credit_at = jiff::Timestamp::new(
                            replayed.credit_at_seconds,
                            replayed.credit_at_nanos,
                        )?;

                        if token.is_none() {
                            entry
                                .lock()
                                .unwrap()
                                .update_replayed_credit(replayed.credit_after, credit_at)?;
                        }

                        break 'reserve (replayed.result, delivery, None);
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let prepared = if handle.is_persisted() {
                Some(
                    handle
                        .prepare_effect_completion(
                            &mut AccessorContext::new(accessor, accessor.getter()),
                            true,
                        )
                        .await?,
                )
            } else {
                None
            };
            let (durable, throttle_allowed) = with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.agent_mode() == AgentMode::Durable,
                    ctx.state
                        .refuse_native_peer_effect("quota::throttle-resume"),
                )
            });
            let prepare_entry = entry.clone();
            let prepare = async move {
                let snapshot = {
                    let _terminal = lock_token_terminal(&prepare_entry).await;
                    get_live_lease_interest(&*svc, &prepare_entry).await
                };
                let allocation = svc.reserve_grant(snapshot, amount).await;
                if let QuotaAllocation::InsufficientAllocation {
                    enforcement_action: golem_common::model::quota::EnforcementAction::Throttle,
                    estimated_wait_nanos,
                } = &allocation
                    && durable
                {
                    // Suspension leaves the Start open for a fresh allocation on resume.
                    throttle_allowed?;
                    return Err(quota_throttle_trap(&prepare_entry, *estimated_wait_nanos).into());
                }
                let (response, publication) =
                    prepare_reserve_publication(&*svc, prepare_entry, allocation).await;
                let grant_delivery = publication
                    .grant
                    .as_ref()
                    .and_then(QuotaGrant::protect_delivery);
                Ok((response, publication, grant_delivery))
            };
            let (response, delivery, grant_delivery) = if let Some(prepared) = prepared {
                handle
                    .complete_owned_effect(
                        &mut AccessorContext::new(accessor, accessor.getter()),
                        prepared,
                        prepare,
                        |publication, _| publication.publish(),
                        move |error| {
                            worker.retire_if_shard_lost(&error);
                            std::future::ready(())
                        },
                        ReservePublication::forfeit,
                    )
                    .await?
            } else {
                let (response, publication, grant_delivery) =
                    prepare.await.map_err(|err| handle.trap(err))?;
                publication.publish();
                let (response, delivery) = handle
                    .complete_access_deferred(accessor, accessor.getter(), response)
                    .await?;
                (response, delivery, grant_delivery)
            };
            (response.result, delivery, grant_delivery)
        };

        let result = match reserve_result {
            ReserveResult::Ok(reservation) => {
                let res_entry = ReservationEntry {
                    reservation,
                    reserve_start,
                    token_id: token,
                    token: entry.clone(),
                    token_rep: self_.rep(),
                };
                return delivery
                    .deliver_at_accessor_terminal_with_result(
                        accessor,
                        || {
                            with_import_access(accessor, |mut access| {
                                access
                                    .get()
                                    .table()
                                    .push_resource(res_entry)
                                    .map(Ok)
                                    .map_err(anyhow::Error::from)
                            })
                        },
                        Box::new(move |_| drop(grant_delivery)),
                    )
                    .await;
            }
            ReserveResult::InsufficientAllocation {
                enforcement_action,
                estimated_wait_nanos,
            } => {
                if delivery.is_replay_discarded() {
                    return std::future::pending().await;
                }
                use golem_common::model::quota::EnforcementAction;
                match enforcement_action {
                    EnforcementAction::Reject => {
                        debug!("Rejecting reservation ({estimated_wait_nanos:?})");
                        Ok(Err(FailedReservation {
                            estimated_wait_nanos,
                        }))
                    }
                    EnforcementAction::Throttle => {
                        with_import_access(accessor, |mut access| {
                            access
                                .get()
                                .state
                                .refuse_native_peer_effect("quota::throttle-resume")
                        })?;
                        debug!(
                            "Throttling agent due to failed quota reservation ({estimated_wait_nanos:?})"
                        );
                        Err(quota_throttle_trap(&entry, estimated_wait_nanos).into())
                    }
                    EnforcementAction::Terminate => {
                        debug!(
                            "Terminating agent due to failed quota reservation ({estimated_wait_nanos:?})"
                        );
                        let quota_token = entry.lock().unwrap();
                        Err(GolemSpecificWasmTrap::AgentTerminatedByQuota {
                            environment_id: quota_token.environment_id(),
                            resource_name: quota_token.resource_name().clone(),
                        }
                        .into())
                    }
                }
            }
        };
        delivery.deliver_at_accessor_terminal(accessor).await?;
        result
    }
}

fn quota_throttle_trap(
    entry: &QuotaTokenHandle,
    estimated_wait_nanos: Option<u64>,
) -> GolemSpecificWasmTrap {
    let token = entry.lock().unwrap();
    GolemSpecificWasmTrap::AgentThrottledByQuota {
        environment_id: token.environment_id(),
        resource_name: token.resource_name().clone(),
        timestamp: Timestamp::now_utc(),
        retry_at: estimated_wait_nanos.map(|nanos| {
            jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_nanos(
                    nanos.min(i64::MAX as u64) as i64
                ))
                .unwrap_or(jiff::Timestamp::MAX)
        }),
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

        let token_id = handle
            .is_persisted()
            .then(|| QuotaTokenId::CreatedAt(handle.start_index()));
        let mut token_entry = 'token: {
            if !handle.is_live() {
                match handle.replay(self).await? {
                    CallReplayOutcome::Replayed(replayed) => {
                        let credit_at = jiff::Timestamp::new(
                            replayed.credit_at_seconds,
                            replayed.credit_at_nanos,
                        )?;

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
            handle
                .complete(
                    self,
                    HostResponseQuotaTokenAcquired {
                        credit_at_seconds: interest.last_credit_value_at.as_second(),
                        credit_at_nanos: interest.last_credit_value_at.subsec_nanosecond(),
                    },
                )
                .await?;
            QuotaTokenEntry::live(interest)
        };

        token_entry.id = token_id;
        Ok(self.push_quota_token(token_entry)?)
    }

    async fn split(
        &mut self,
        self_: Resource<QuotaTokenHandleRep>,
        child_expected_use: u64,
    ) -> anyhow::Result<Resource<QuotaTokenHandleRep>> {
        let parent = token_entry(self, &self_)?;
        let parent_id = parent.lock().unwrap().id;
        let insufficient = |expected_use| {
            anyhow::anyhow!(
                "cannot split {child_expected_use} units from a token with only {expected_use} expected-use"
            )
        };
        let mut call =
            DurableCallSession::<host_functions::GolemQuotaTokenSplit, NotCancellable>::start(
                self,
                HostRequestQuotaSplitRequest {
                    parent: parent_id,
                    child_expected_use,
                },
                DurableFunctionType::ReadLocal,
            )
            .await?;
        let child_id = call
            .is_persisted()
            .then(|| QuotaTokenId::CreatedAt(call.start_index()));
        if !call.is_live() {
            let request = call.recorded_request(self).await.map_err(|err| {
                call.trap(self.classify_quota_request_error(call.start_index(), err))
            })?;
            if request.parent != parent_id || request.child_expected_use != child_expected_use {
                return Err(call.trap(WorkerExecutorError::unexpected_oplog_entry(
                    call.start_index(),
                    format!(
                        "quota split of {:?} with {} child units",
                        request.parent, request.child_expected_use
                    ),
                    format!("quota split of {parent_id:?} with {child_expected_use} child units"),
                )));
            }
            match call.replay(self).await? {
                CallReplayOutcome::Replayed(recorded) => {
                    let recorded = recorded.result.map_err(insufficient)?;
                    let at =
                        jiff::Timestamp::new(recorded.credit_at_seconds, recorded.credit_at_nanos)?;
                    let mut parent = parent.lock().unwrap();
                    if parent_id.is_none() {
                        parent.set_expected_use(recorded.parent_expected_use);
                        parent.update_replayed_credit(recorded.parent_credit, at)?;
                    }
                    let mut child = QuotaTokenEntry::pending(
                        parent.environment_id(),
                        parent.resource_name().clone(),
                        child_expected_use,
                        recorded.child_credit,
                        at,
                    );
                    child.id = child_id;
                    drop(parent);
                    return Ok(self.push_quota_token(child)?);
                }
                CallReplayOutcome::Incomplete(live) => call = live,
            }
        }

        let _terminal = lock_token_terminal(&parent).await;
        let split = 'split: {
            let mut entry = parent.lock().unwrap();
            let expected_use = entry.expected_use();
            let Some(parent_expected_use) = expected_use.checked_sub(child_expected_use) else {
                break 'split Err(expected_use);
            };
            let child = match &mut entry.lease {
                LeaseInterestHandle::Live(interest) => {
                    let child_interest = interest
                        .split(child_expected_use)
                        .map_err(|e| call.trap(anyhow::anyhow!("{e}")))?;
                    QuotaTokenEntry::live(child_interest)
                }
                LeaseInterestHandle::Pending(p) => {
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
            };
            let response = QuotaSplitCredit {
                parent_expected_use: entry.expected_use(),
                parent_credit: entry.last_credit(),
                child_credit: child.last_credit(),
                credit_at_seconds: entry.last_credit_at().as_second(),
                credit_at_nanos: entry.last_credit_at().subsec_nanosecond(),
            };
            Ok((child, response))
        };
        let (mut child_entry, response) = match split {
            Ok(split) => split,
            Err(expected_use) => {
                call.complete(
                    self,
                    HostResponseQuotaSplitResult {
                        result: Err(expected_use),
                    },
                )
                .await?;
                return Err(insufficient(expected_use));
            }
        };
        call.complete(
            self,
            HostResponseQuotaSplitResult {
                result: Ok(response),
            },
        )
        .await?;
        child_entry.id = child_id;
        let child_resource = self.push_quota_token(child_entry)?;
        Ok(child_resource)
    }

    async fn merge(
        &mut self,
        self_: Resource<QuotaTokenHandleRep>,
        other: Resource<QuotaTokenHandleRep>,
    ) -> anyhow::Result<()> {
        // Reject merging a token into itself before deleting any entry: `self_`
        // is borrowed and `other` is owned, but a caller can pass the same
        // underlying resource as both. Without this guard `delete(other)` would
        // remove the entry and the subsequent `token_entry(self, &self_)` would
        // fail, losing the token on a malformed call.
        if self_.rep() == other.rep() {
            anyhow::bail!("cannot merge a quota token with itself");
        }

        // Validate that both tokens refer to the same resource before consuming `other`.
        let (survivor, self_env, self_rn) = {
            let e = token_entry(self, &self_)?;
            let e = e.lock().unwrap();
            (e.id, e.environment_id(), e.resource_name().clone())
        };
        let (other_id, other_env, other_rn) = {
            let e = token_entry(self, &other)?;
            let e = e.lock().unwrap();
            (e.id, e.environment_id(), e.resource_name().clone())
        };
        if self_env != other_env || self_rn != other_rn {
            anyhow::bail!(
                "cannot merge tokens for different resources: `{}` vs `{}`",
                self_rn,
                other_rn
            );
        }

        let mut call =
            DurableCallSession::<host_functions::GolemQuotaTokenMerge, NotCancellable>::start(
                self,
                HostRequestQuotaMergeRequest {
                    survivor,
                    other: other_id,
                },
                DurableFunctionType::ReadLocal,
            )
            .await?;
        if !call.is_live() {
            let request = call.recorded_request(self).await.map_err(|err| {
                call.trap(self.classify_quota_request_error(call.start_index(), err))
            })?;
            if request.survivor != survivor || request.other != other_id {
                return Err(call.trap(WorkerExecutorError::unexpected_oplog_entry(
                    call.start_index(),
                    format!(
                        "quota merge of {:?} into {:?}",
                        request.other, request.survivor
                    ),
                    format!("quota merge of {other_id:?} into {survivor:?}"),
                )));
            }
            match call.replay(self).await? {
                CallReplayOutcome::Replayed(recorded) => {
                    let at =
                        jiff::Timestamp::new(recorded.credit_at_seconds, recorded.credit_at_nanos)?;
                    self.table().delete(other)?;
                    if survivor.is_none() {
                        let entry = token_entry(self, &self_)?;
                        let mut entry = entry.lock().unwrap();
                        entry.set_expected_use(recorded.expected_use);
                        entry.update_replayed_credit(recorded.credit, at)?;
                    }
                    return Ok(());
                }
                CallReplayOutcome::Incomplete(live) => call = live,
            }
        }

        let self_entry = token_entry(self, &self_).map_err(|err| call.trap(err))?;
        let other_entry = token_entry(self, &other).map_err(|err| call.trap(err))?;
        let _self_terminal = lock_token_terminal(&self_entry).await;
        let _other_terminal = lock_token_terminal(&other_entry).await;
        // Consume `other` from the resource table before merging its lease state.
        self.table().delete(other).map_err(|err| call.trap(err))?;
        let other_lease = other_entry.lock().unwrap().lease.clone();
        drop(other_entry);
        let response = {
            let mut self_entry = self_entry.lock().unwrap();
            match (&mut self_entry.lease, other_lease) {
                (
                    LeaseInterestHandle::Live(self_interest),
                    LeaseInterestHandle::Live(other_interest),
                ) => {
                    self_interest
                        .merge(other_interest)
                        .map_err(|e| call.trap(anyhow::anyhow!("{e}")))?;
                }
                (LeaseInterestHandle::Pending(p), LeaseInterestHandle::Pending(other_p)) => {
                    p.expected_use = p.expected_use.saturating_add(other_p.expected_use);
                    p.last_credit = p.last_credit.saturating_add(other_p.last_credit);
                }
                (LeaseInterestHandle::Live(interest), LeaseInterestHandle::Pending(other_p)) => {
                    interest.expected_use =
                        interest.expected_use.saturating_add(other_p.expected_use);
                    interest.credit_rate =
                        interest.expected_use as f64 * crate::services::quota::CREDIT_RATE_FACTOR;
                    interest.max_credit =
                        crate::services::quota::max_credit_for(interest.expected_use);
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

            HostResponseQuotaMergeResult {
                expected_use: self_entry.expected_use(),
                credit: self_entry.last_credit(),
                credit_at_seconds: self_entry.last_credit_at().as_second(),
                credit_at_nanos: self_entry.last_credit_at().subsec_nanosecond(),
            }
        };
        call.complete(self, response).await?;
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
            .into_payload::<QuotaTokenHandle>()
            .map_err(|_| {
                WorkerExecutorError::runtime("quota-token resource had unexpected payload type")
            })?;

        let entry = entry.lock().unwrap();
        let transfer_id = entry
            .id
            .map(|id| {
                let encoded = golem_common::serialization::serialize(&id)
                    .map_err(WorkerExecutorError::runtime)?;
                Ok::<_, WorkerExecutorError>(uuid::Uuid::new_v5(
                    &uuid::Uuid::from_u128(0x900da238cba64be8b7546a157274e226),
                    &encoded,
                ))
            })
            .transpose()?;
        Ok(QuotaTokenValuePayload {
            environment_id: golem_schema::model::EnvironmentId::new(entry.environment_id().0),
            resource_name: entry.resource_name().clone().0,
            expected_use: entry.expected_use(),
            last_credit: entry.last_credit(),
            last_credit_at: *entry.last_credit_at(),
            transfer_id,
        })
    }

    fn handle_from_snapshot(
        &mut self,
        snapshot: &QuotaTokenValuePayload,
    ) -> Result<Resource<QuotaTokenHandleRep>, Self::Error> {
        self.restore_quota_token(snapshot, None)
    }

    fn drop_handle(&mut self, handle: Resource<QuotaTokenHandleRep>) {
        let _ = self.table().delete(handle);
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Wait for accepted quota completions before consuming the tree's owned handles.
    /// The candidate owner publishes without accessing the Store.
    pub(crate) fn await_quota_snapshots(
        &mut self,
        tree: &golem_schema::schema::wit::wire::SchemaValueTree,
    ) -> impl Future<Output = ()> + Send + use<Ctx> {
        use golem_schema::schema::wit::wire::SchemaValueNode;

        // Leave malformed handles to the decoder, which also cleans up the remaining handles.
        let gates: Vec<_> = tree
            .value_nodes
            .iter()
            .filter_map(|node| match node {
                SchemaValueNode::QuotaTokenHandle(resource) => token_entry(self, resource)
                    .ok()
                    .map(|entry| entry.lock().unwrap().terminal.clone()),
                _ => None,
            })
            .collect();
        async move {
            for gate in gates {
                drop(gate.lock_owned().await);
            }
        }
    }

    fn classify_quota_request_error(
        &self,
        index: golem_common::model::OplogIndex,
        error: WorkerExecutorError,
    ) -> WorkerExecutorError {
        if matches!(error, WorkerExecutorError::UnexpectedOplogEntry { .. }) {
            UnreadableOplog::new(
                &self.owned_agent_id.agent_id,
                OplogReadError::corruption(
                    OplogReadSource::Other("quota call"),
                    format!("missing or wrong quota request variant at oplog index {index}"),
                ),
            )
            .into()
        } else {
            error
        }
    }

    fn push_quota_token(
        &mut self,
        entry: QuotaTokenEntry,
    ) -> Result<Resource<QuotaTokenHandleRep>, WorkerExecutorError> {
        let id = entry.id;
        let entry = Arc::new(std::sync::Mutex::new(entry));
        if let Some(id) = id {
            self.state.replay_state.register_quota_token(id, &entry)?;
        }
        self.table()
            .push_resource(QuotaTokenHandleRep::new(entry))
            .map_err(|e| {
                WorkerExecutorError::runtime(format!("failed to create quota-token handle: {e}"))
            })
    }

    pub(super) fn restore_quota_token(
        &mut self,
        snapshot: &QuotaTokenValuePayload,
        id: Option<QuotaTokenId>,
    ) -> Result<Resource<QuotaTokenHandleRep>, WorkerExecutorError> {
        let mut entry = QuotaTokenEntry::pending(
            EnvironmentId(snapshot.environment_id.uuid),
            ResourceName(snapshot.resource_name.clone()),
            snapshot.expected_use,
            snapshot.last_credit,
            snapshot.last_credit_at,
        );
        entry.id = id.or_else(|| snapshot.transfer_id.map(QuotaTokenId::LocalTransfer));
        self.push_quota_token(entry)
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostReservationWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn commit(
        accessor: &Accessor<U, Self>,
        self_: Resource<ReservationEntry>,
        used: u64,
    ) -> anyhow::Result<()> {
        let (entry, token, svc, worker) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let entry = ctx.table().delete(self_)?;
            let token = entry.token.clone();
            Ok::<_, anyhow::Error>((
                entry,
                token,
                ctx.state.quota_service.clone(),
                ctx.public_state.worker(),
            ))
        })?;

        let mut handle = DurableCallSession::<
            host_functions::GolemQuotaReservationCommit,
            Cancellable,
        >::start_access(
            accessor,
            accessor.getter(),
            HostRequestQuotaCommitRequest {
                token: entry.token_id,
                reserve_start: entry.reserve_start,
                used,
            },
            DurableFunctionType::WriteRemote,
        )
        .await?;

        if !handle.is_live() {
            let request = handle
                .recorded_request_access(accessor, accessor.getter())
                .await
                .map_err(|err| {
                    handle.trap(with_import_access(accessor, |mut access| {
                        access
                            .get()
                            .classify_quota_request_error(handle.start_index(), err)
                    }))
                })?;
            if request.token != entry.token_id
                || request.reserve_start != entry.reserve_start
                || request.used != used
            {
                return Err(handle.trap(WorkerExecutorError::unexpected_oplog_entry(
                    handle.start_index(),
                    format!(
                        "commit {} units for reservation at {} on {:?}",
                        request.used, request.reserve_start, request.token
                    ),
                    format!(
                        "commit {used} units for reservation at {} on {:?}",
                        entry.reserve_start, entry.token_id
                    ),
                )));
            }
        }
        if !handle.is_live() {
            match handle
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(replayed, delivery) => {
                    let credit_at =
                        jiff::Timestamp::new(replayed.credit_at_seconds, replayed.credit_at_nanos)?;

                    if entry.token_id.is_none() {
                        token
                            .lock()
                            .unwrap()
                            .update_replayed_credit(replayed.credit_after, credit_at)?;
                    }

                    delivery.deliver_at_accessor_terminal(accessor).await?;
                    return Ok(());
                }
                DeferredCallReplayOutcome::Incomplete(live) => handle = live,
            }
        }

        let prepared = if handle.is_persisted() {
            Some(
                handle
                    .prepare_effect_completion(
                        &mut AccessorContext::new(accessor, accessor.getter()),
                        true,
                    )
                    .await?,
            )
        } else {
            None
        };
        let prepare = async move {
            let terminal = lock_token_terminal(&token).await;
            let interest = get_live_lease_interest(&*svc, &token).await;
            let settlement = svc.prepare_commit(interest, entry.reservation, used).await;
            let credit_at = settlement.interest().last_credit_value_at;
            let response = HostResponseQuotaCommitResult {
                credit_after: settlement.interest().last_credit_value,
                credit_at_seconds: credit_at.as_second(),
                credit_at_nanos: credit_at.subsec_nanosecond(),
            };
            let publish = move || {
                token.lock().unwrap().lease = LeaseInterestHandle::Live(settlement.publish());
                drop(terminal);
            };
            Ok((response, publish, ()))
        };
        let (_, delivery) = if let Some(prepared) = prepared {
            let (response, delivery, ()) = handle
                .complete_owned_effect(
                    &mut AccessorContext::new(accessor, accessor.getter()),
                    prepared,
                    prepare,
                    |publish, _| publish(),
                    move |error| {
                        worker.retire_if_shard_lost(&error);
                        std::future::ready(())
                    },
                    // Dropping the settlement leaves capacity and credit unchanged.
                    drop,
                )
                .await?;
            (response, delivery)
        } else {
            let (response, publish, ()) = prepare.await?;
            publish();
            handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?
        };
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(())
    }
}

impl<Ctx: WorkerCtx> HostReservation for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, rep: Resource<ReservationEntry>) -> anyhow::Result<()> {
        DurabilityHost::observe_function_call(self, "golem::quota::reservation", "drop");
        self.table().delete(rep)?;
        Ok(())
    }
}
