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

use super::*;
use crate::durable_host::authorization::context::OperatorBypass;
use crate::durable_host::concurrent::initiation::{InitiationAccess, InlineInitiationAccess};
use crate::durable_host::concurrent::{AccessorContext, DurableAccess};
use crate::durable_host::{
    LiveAuthorizationPermit, authorize_effective_surface, record_permission_decisions,
};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::sync::atomic::Ordering;
use wasmtime::component::HasData;

/// Inputs checked before a durable host call may write or claim its `Start` record.
///
/// The function type selects read-only and durable-scope behavior, while the fully qualified host
/// function name identifies any read-only violation.
#[derive(Clone, Copy)]
pub(crate) struct DurableCallAdmission<'a> {
    function_type: &'a DurableFunctionType,
    host_function: &'a str,
    invocation_id: Option<DurableInvocationId>,
}

impl<'a> DurableCallAdmission<'a> {
    pub(crate) fn new(function_type: &'a DurableFunctionType, host_function: &'a str) -> Self {
        Self {
            function_type,
            host_function,
            invocation_id: None,
        }
    }

    /// The invocation id of the call, recorded in the durable scope `Start` the call opens.
    pub(crate) fn with_invocation_id(mut self, invocation_id: Option<DurableInvocationId>) -> Self {
        self.invocation_id = invocation_id;
        self
    }

    fn wallet_admission(
        self,
        runtime: &OwnerRuntime,
        snapshotting: bool,
        durable_call_is_live: bool,
        automatic_update_unsettled: bool,
    ) -> WalletAdmission {
        if self.is_wallet_independent_value_read()
            && *runtime == OwnerRuntime::Agent
            && !snapshotting
            && durable_call_is_live
        {
            if automatic_update_unsettled {
                WalletAdmission::FinalizeUpdate
            } else {
                WalletAdmission::Independent
            }
        } else {
            WalletAdmission::Synchronize
        }
    }

    fn is_wallet_independent_value_read(self) -> bool {
        use golem_common::model::oplog::host_functions::HostFunctionName;
        matches!(
            HostFunctionName::from(self.host_function),
            HostFunctionName::WallClockNow
                | HostFunctionName::WallClockResolution
                | HostFunctionName::MonotonicClockNow
                | HostFunctionName::MonotonicClockResolution
                | HostFunctionName::P3SystemClockNow
                | HostFunctionName::P3SystemClockGetResolution
                | HostFunctionName::P3MonotonicClockNow
                | HostFunctionName::P3MonotonicClockGetResolution
                | HostFunctionName::RandomGetRandomBytes
                | HostFunctionName::RandomGetRandomU64
                | HostFunctionName::RandomInsecureGetInsecureRandomBytes
                | HostFunctionName::RandomInsecureGetInsecureRandomU64
                | HostFunctionName::RandomInsecureSeedInsecureSeed
                | HostFunctionName::P3RandomRandomGetRandomBytes
                | HostFunctionName::P3RandomRandomGetRandomU64
                | HostFunctionName::P3RandomInsecureGetInsecureRandomBytes
                | HostFunctionName::P3RandomInsecureGetInsecureRandomU64
                | HostFunctionName::P3RandomInsecureSeedGetInsecureSeed
                | HostFunctionName::GolemPermissionsCardLiveness
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WalletAdmission {
    Independent,
    FinalizeUpdate,
    Synchronize,
}

/// Owns the ordering around a durable host call on [`DurableWorkerCtx`].
///
/// Before writing or claiming `Start`, it checks read-only access, stabilizes wallet and authority
/// state, and then opens or recovers the durable scope. After a terminal record, it closes the
/// scope, commits durability, and only then permits a safe checkpoint. This ordering must not move
/// relative to the host call's `Start` and terminal records.
pub(crate) struct DurableCallCoordinator<'a, Ctx: WorkerCtx> {
    ctx: &'a mut DurableWorkerCtx<Ctx>,
}

impl<'a, Ctx: WorkerCtx> DurableCallCoordinator<'a, Ctx> {
    pub(crate) fn new(ctx: &'a mut DurableWorkerCtx<Ctx>) -> Self {
        Self { ctx }
    }

    pub(crate) async fn admit(
        self,
        admission: DurableCallAdmission<'_>,
    ) -> Result<(), WorkerExecutorError> {
        self.check_allowed(admission)?;
        match admission.wallet_admission(
            &self.ctx.runtime,
            self.ctx.state.snapshotting_mode,
            self.ctx.state.durable_call_is_live(),
            self.ctx.state.automatic_update_unsettled,
        ) {
            // A fresh clock/random value or a card's registry liveness needs no authority.
            // Waiting for an accessor's wallet reconciliation here can deadlock: this call owns
            // the Store that accessor needs.
            // Automatic updates still fence target-only history until success is committed.
            WalletAdmission::Independent => {}
            WalletAdmission::FinalizeUpdate => {
                let _boundary = self.ctx.lock_synchronized_card_event_boundary().await?;
                if self.ctx.state.automatic_update_unsettled {
                    return Err(WorkerExecutorError::runtime(
                        "automatic update did not finalize before live host-call admission",
                    ));
                }
            }
            WalletAdmission::Synchronize => {
                self.ctx.synchronize_agent_wallet_at_boundary().await?;
            }
        }
        self.ctx.begin_function(admission.function_type).await
    }

    pub(crate) async fn admit_with_agent_authority_capture<T>(
        self,
        admission: DurableCallAdmission<'_>,
        mut capture: impl FnMut(&mut DurableWorkerCtx<Ctx>) -> T,
    ) -> Result<Option<T>, WorkerExecutorError> {
        self.check_allowed(admission)?;
        let mut captured = self
            .ctx
            .capture_live_agent_authority_at_boundary(&mut capture)
            .await?;
        self.ctx.begin_function(admission.function_type).await?;
        if captured.is_none() {
            if self.ctx.state.snapshotting_mode && self.ctx.state.is_replay() {
                // Snapshot loading executes guest code without durable host-call records while
                // replay is positioned at the snapshot. Use the authority reconstructed from the
                // persisted snapshot rather than consulting current card state.
                captured = Some(capture(self.ctx));
            } else if self.ctx.state.is_live() {
                captured = self
                    .ctx
                    .capture_live_agent_authority_at_boundary(&mut capture)
                    .await?;
            }
        }
        Ok(captured)
    }

    pub(crate) async fn finish(
        self,
        function_type: &DurableFunctionType,
        forced_commit: bool,
    ) -> Result<(), WorkerExecutorError> {
        if !self.ctx.state.snapshotting_mode
            && (function_type == &DurableFunctionType::WriteRemote || forced_commit)
        {
            self.ctx
                .public_state
                .worker()
                .commit_oplog_and_update_state(CommitLevel::DurableOnly)
                .await?;
            // The status checkpoint is only safe after the durable boundary has committed.
            self.ctx.maybe_mid_invocation_checkpoint().await;
        }
        Ok(())
    }

    fn check_allowed(
        &self,
        admission: DurableCallAdmission<'_>,
    ) -> Result<(), WorkerExecutorError> {
        let host_function = golem_common::model::oplog::host_functions::HostFunctionName::from(
            admission.host_function,
        );
        self.ctx
            .state
            .check_never_live_admission(admission.function_type, &host_function)?;
        self.ctx
            .state
            .check_bootstrap_admission(admission.function_type, &host_function)?;
        if durability::is_write_side_effect(admission.function_type)
            && let Err(GolemSpecificWasmTrap::WorkerReadOnlyViolation {
                method,
                host_function,
            }) = DurableWorkerCtx::check_read_only_allows(self.ctx, admission.host_function)
        {
            return Err(WorkerExecutorError::ReadOnlyViolation {
                method,
                host_function,
            });
        }

        Ok(())
    }
}

pub(crate) async fn authorize_live_permissions_at_serialized_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    targets: &[golem_common::model::card::PermissionTarget],
) -> Result<Result<LiveAuthorizationPermit, AuthorizationError>, WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    authorize_live_permissions_at_serialized_access_with(
        store,
        get_ctx,
        targets,
        OperatorBypass::Allowed,
    )
    .await
}

pub(crate) async fn authorize_live_permissions_at_serialized_access_with<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    targets: &[golem_common::model::card::PermissionTarget],
    bypass: OperatorBypass,
) -> Result<Result<LiveAuthorizationPermit, AuthorizationError>, WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let mut context = AccessorContext::new(store, get_ctx);
    authorize_live_permissions_at_serialized_initiation_with(
        &mut InlineInitiationAccess::new(&mut context),
        targets,
        bypass,
    )
    .await
}

pub(crate) async fn authorize_live_permissions_at_serialized_initiation<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    targets: &[golem_common::model::card::PermissionTarget],
) -> Result<Result<LiveAuthorizationPermit, AuthorizationError>, WorkerExecutorError> {
    authorize_live_permissions_at_serialized_initiation_with(
        access,
        targets,
        OperatorBypass::Allowed,
    )
    .await
}

pub(crate) async fn authorize_live_permissions_at_serialized_initiation_with<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    targets: &[golem_common::model::card::PermissionTarget],
    bypass: OperatorBypass,
) -> Result<Result<LiveAuthorizationPermit, AuthorizationError>, WorkerExecutorError> {
    enum FastResult {
        OperatorAuthorized,
        Stable(Result<(), AuthorizationError>),
        Slow,
    }

    process_pending_replay_events_initiation(access).await?;
    let owned_targets = targets.to_vec();
    let fast_result = access
        .window(move |ctx| {
            assert!(
                ctx.state.is_live(),
                "live permission authorization must not run during replay"
            );
            if !ctx.state.replay_applications.is_empty() {
                return FastResult::Slow;
            }
            if bypass == OperatorBypass::Allowed && ctx.operator_authorizes_current_invocation() {
                return FastResult::OperatorAuthorized;
            }
            let published_generation = ctx
                .state
                .published_authority_generation
                .load(Ordering::Acquire);
            let now = jiff::Timestamp::now();
            if ctx.state.authority().is_current_at(
                ctx.state.card_interest_index.authority_is_open(),
                published_generation,
                now,
            ) {
                let result = authorize_effective_surface(
                    ctx.state.authority().effective_surface(),
                    &owned_targets,
                );
                if ctx.authority_snapshot_is_stable(published_generation) {
                    FastResult::Stable(result)
                } else {
                    FastResult::Slow
                }
            } else {
                FastResult::Slow
            }
        })
        .await?;
    match fast_result {
        FastResult::OperatorAuthorized => {
            record_permission_decisions(targets, true);
            return Ok(Ok(LiveAuthorizationPermit { _private: () }));
        }
        FastResult::Stable(result) => {
            crate::metrics::wasm::record_agent_permission_authority_fast_path();
            record_permission_decisions(targets, result.is_ok());
            return Ok(result.map(|()| LiveAuthorizationPermit { _private: () }));
        }
        FastResult::Slow => {}
    }

    let started = std::time::Instant::now();
    loop {
        let boundary_guard =
            lock_synchronized_card_event_boundary_initiation_inner(access, true, true)
                .await?
                .expect("waiting authority boundary always returns a guard");
        let owned_targets = targets.to_vec();
        let result = access
            .window(move |ctx| {
                if bypass == OperatorBypass::Allowed && ctx.operator_authorizes_current_invocation()
                {
                    return Some(Ok(()));
                }
                let generation = ctx
                    .state
                    .published_authority_generation
                    .load(Ordering::Acquire);
                let result = authorize_effective_surface(
                    ctx.state.authority().effective_surface(),
                    &owned_targets,
                );
                // A due cached deadline sent us through synchronization. Recompute it from the
                // synchronized wallet before deciding whether the snapshot is stable.
                ctx.refresh_authority_expiration_deadline();
                if ctx.authority_snapshot_is_stable(generation) {
                    ctx.adopt_authority_generation(generation);
                    Some(result)
                } else {
                    None
                }
            })
            .await?;
        if let Some(result) = result {
            crate::metrics::wasm::record_agent_permission_authority_slow_path(started.elapsed());
            record_permission_decisions(targets, result.is_ok());
            return Ok(result.map(|()| LiveAuthorizationPermit { _private: () }));
        }
        drop(boundary_guard);
    }
}

pub(crate) async fn agent_auth_ctx_at_serialized_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
) -> Result<AuthCtx, WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let mut context = AccessorContext::new(store, get_ctx);
    let mut access = InlineInitiationAccess::new(&mut context);
    let _boundary_guard =
        lock_synchronized_card_event_boundary_initiation_inner(&mut access, true, true)
            .await?
            .expect("waiting authority boundary always returns a guard");
    access.window(|ctx| ctx.agent_auth_ctx()).await
}

pub(crate) async fn synchronize_live_agent_authority_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
) -> Result<(), WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    capture_live_agent_authority_access(store, get_ctx, |_| ()).await?;
    Ok(())
}

pub(crate) async fn capture_live_agent_authority_access<T, D, Ctx, R>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    capture: impl FnMut(&mut DurableWorkerCtx<Ctx>) -> R + Send + 'static,
) -> Result<Option<R>, WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
    R: Send + 'static,
{
    let mut context = AccessorContext::new(store, get_ctx);
    capture_live_agent_authority_initiation(&mut InlineInitiationAccess::new(&mut context), capture)
        .await
        .map(|(_, captured)| captured)
}

pub(crate) async fn capture_live_agent_authority_initiation<Ctx, R, C>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    mut capture: C,
) -> Result<(C, Option<R>), WorkerExecutorError>
where
    Ctx: WorkerCtx,
    R: Send + 'static,
    C: FnMut(&mut DurableWorkerCtx<Ctx>) -> R + Send + 'static,
{
    if !access.window(|ctx| ctx.state.is_live()).await? {
        return Ok((capture, None));
    }
    loop {
        let boundary_guard =
            lock_synchronized_card_event_boundary_initiation_inner(access, true, true)
                .await?
                .expect("waiting authority boundary always returns a guard");
        let (returned_capture, captured, stable) = access
            .window(move |ctx| {
                let generation = ctx
                    .state
                    .published_authority_generation
                    .load(Ordering::Acquire);
                let captured = ctx.state.is_live().then(|| capture(ctx));
                ctx.refresh_authority_expiration_deadline();
                if ctx.authority_snapshot_is_stable(generation) {
                    ctx.adopt_authority_generation(generation);
                    (capture, captured, true)
                } else {
                    (capture, captured, false)
                }
            })
            .await?;
        capture = returned_capture;
        drop(boundary_guard);
        if stable {
            return Ok((capture, captured));
        }
    }
}

/// Runs `capture` in short Store windows on authority synchronized at the card-event boundary,
/// then invalidates the authority. A live Store captures only a stable synchronized snapshot,
/// and synchronizes again otherwise.
pub(crate) async fn with_agent_authority_at_boundary_initiation<Ctx, R, C>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    mut capture: C,
) -> Result<R, WorkerExecutorError>
where
    Ctx: WorkerCtx,
    R: Send + 'static,
    C: FnMut(&mut DurableWorkerCtx<Ctx>) -> R + Send + 'static,
{
    loop {
        lock_synchronized_card_event_boundary_initiation_inner(access, true, true)
            .await?
            .expect("waiting authority boundary always returns a guard");
        let (returned_capture, captured) = access
            .window(move |ctx| {
                if ctx.state.is_live() {
                    let generation = ctx
                        .state
                        .published_authority_generation
                        .load(Ordering::Acquire);
                    ctx.refresh_authority_expiration_deadline();
                    if !ctx.authority_snapshot_is_stable(generation) {
                        return (capture, None);
                    }
                }
                let captured = capture(ctx);
                ctx.state.invalidate_authority();
                (capture, Some(captured))
            })
            .await?;
        if let Some(captured) = captured {
            return Ok(captured);
        }
        capture = returned_capture;
    }
}

/// [`DurableWorkerCtx::active_agent_wallet_cards_snapshot`] in short Store windows. As in the
/// direct form, the owner's card-event boundary stays held from the post-replay liveness check
/// until the wallet is filtered by the card service, so a card event queued meanwhile applies
/// after this read. Those steps run in one worker task that opens no Store window, so a
/// Store-holding host call that waits for the boundary cannot block them.
pub(crate) async fn active_agent_wallet_cards_snapshot_initiation<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
) -> Result<Vec<StoredCard>, WorkerExecutorError> {
    lock_synchronized_card_event_boundary_initiation_inner(access, true, true)
        .await?
        .expect("waiting authority boundary always returns a guard");
    let live = access
        .window(|ctx| {
            if ctx.state.is_replay() {
                return Err(ctx.agent_wallet_cards_snapshot());
            }
            let interested_card_ids = if ctx.state.card_interest_index.authority_is_open() {
                ctx.interested_card_ids()
            } else {
                Vec::new()
            };
            Ok((
                ctx.state.owner_wallet.clone(),
                ctx.public_state.worker(),
                ctx.state.card_service.clone(),
                interested_card_ids,
                ctx.entity_parent_start_index(),
                admitted_scope_card_id(ctx),
            ))
        })
        .await?;
    let (owner, worker, card_service, interested_card_ids, parent, checked_scope_card_id) =
        match live {
            Ok(live) => live,
            Err(historical) => return Ok(historical),
        };

    let task_worker = worker.clone();
    let (interested_card_states, wallet) = run_in_worker_task(&task_worker, async move {
        let boundary = owner.lock_boundary().await?;
        worker
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await?;
        let interested_card_states = if interested_card_ids.is_empty() {
            None
        } else {
            let card_states = card_service.check_cards(interested_card_ids).await?;
            let revoked_card_ids = card_states
                .iter()
                .filter_map(|(card_id, state)| (*state == CardState::Revoked).then_some(*card_id))
                .collect::<Vec<_>>();
            worker
                .queue_card_revocations_locked(&revoked_card_ids)
                .await?;
            Some(card_states)
        };
        owner
            .synchronize_locked(&worker, boundary.clone(), parent)
            .await?;
        let pending_revoked_cards = worker
            .get_last_known_status()
            .await
            .pending_card_events
            .iter()
            .filter_map(|pending_event| match &pending_event.event {
                QueuedCardEvent::Revoke(event) => Some(event.card_id),
                QueuedCardEvent::Install(_)
                | QueuedCardEvent::TransferStarted(_)
                | QueuedCardEvent::TransferReceived(_) => None,
            })
            .collect::<HashSet<_>>();
        let wallet = owner
            .snapshot()
            .cards
            .values()
            .filter(|card| !pending_revoked_cards.contains(&card.card_id()))
            .map(|card| card.as_ref().clone())
            .collect::<Vec<_>>();
        let wallet = if wallet.is_empty() {
            wallet
        } else {
            let card_states = card_service
                .check_cards(wallet.iter().map(StoredCard::card_id).collect())
                .await?;
            wallet
                .into_iter()
                .filter(|card| matches!(card_states.get(&card.card_id()), Some(CardState::Live(_))))
                .collect()
        };
        drop(boundary);
        Ok((interested_card_states, wallet))
    })
    .await?;
    access
        .window(move |ctx| {
            if let Some(card_states) = &interested_card_states {
                if let Some(live_roots) = checked_scope_root_cards(
                    checked_scope_card_id,
                    ctx.state.authority().admitted_scope_card(),
                    card_states,
                )? {
                    ctx.state
                        .authority_mut()
                        .replace_scope_root_cards(live_roots);
                }
                if card_states
                    .values()
                    .any(|state| *state == CardState::Revoked)
                {
                    ctx.state.invalidate_authority();
                }
            }
            // The read applied the owner's card events without a boundary of this Store, so its
            // authority is synchronized again at its next boundary. That boundary, not this read,
            // applies a card event queued after the read released the owner's boundary.
            if !Arc::ptr_eq(
                &ctx.state.authority_wallet,
                &ctx.state.owner_wallet.snapshot(),
            ) {
                ctx.state.invalidate_authority();
            }
            Ok::<_, WorkerExecutorError>(())
        })
        .await??;
    Ok(wallet)
}

fn admitted_scope_card_id<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Option<CardId> {
    ctx.state
        .authority()
        .admitted_scope_card()
        .map(|card| card.scope_card_id)
}

/// The live roots that a wallet read applies to the admitted scope card `admitted`, from the
/// `card_states` it checked for the scope card `checked_scope_card_id`, admitted when the check
/// started. `None` when the admission changed since then: the new admission keeps its roots until
/// its own boundary checks them.
fn checked_scope_root_cards(
    checked_scope_card_id: Option<CardId>,
    admitted: Option<&ScopeCard>,
    card_states: &HashMap<CardId, CardState>,
) -> Result<Option<BTreeMap<CardId, StoredCard>>, WorkerExecutorError> {
    if admitted.map(|card| card.scope_card_id) != checked_scope_card_id {
        return Ok(None);
    }
    live_scope_root_cards_from_states(admitted, card_states).map(Some)
}

/// Runs `work` in a task of `worker` and returns its result. The task does not belong to the
/// caller's future, so dropping the caller does not stop `work` while it holds the owner's
/// card-event boundary.
pub(crate) async fn run_in_worker_task<Ctx: WorkerCtx, R: Send + 'static>(
    worker: &Arc<Worker<Ctx>>,
    work: impl Future<Output = Result<R, WorkerExecutorError>> + Send + 'static,
) -> Result<R, WorkerExecutorError> {
    let (send, receive) = tokio::sync::oneshot::channel();
    worker.tasks.spawn(async move {
        let _ = send.send(work.await);
    });
    receive
        .await
        .map_err(|_| WorkerExecutorError::Interrupted {
            kind: InterruptKind::Jump,
        })?
}

/// [`DurableWorkerCtx::commit_wallet_entry`] in short Store windows. The commit runs in a worker
/// task that holds the owner's card-event boundary and opens no Store window; the Store then
/// adopts the committed wallet.
pub(crate) async fn commit_wallet_entry_initiation<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    entry: OplogEntry,
) -> Result<(), WorkerExecutorError> {
    let (owner, worker) = access
        .window(|ctx| (ctx.state.owner_wallet.clone(), ctx.public_state.worker()))
        .await?;
    let task_worker = worker.clone();
    let task_owner = owner.clone();
    run_in_worker_task(&task_worker, async move {
        let boundary = task_owner.lock_boundary().await?;
        task_owner.commit(&worker, boundary, entry).await
    })
    .await?;
    access
        .window(move |ctx| {
            ctx.state.invalidate_authority();
            ctx.state.authority_wallet = owner.snapshot();
            ctx.rederive_agent_effective_surface_from_wallet();
        })
        .await
}

/// [`DurableWorkerCtx::apply_card_revoked_cascade`] in short Store windows.
pub(crate) async fn apply_card_revoked_cascade_initiation<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    entity_parent_start_index: Option<OplogIndex>,
    card_ids: &[CardId],
) -> Result<(), WorkerExecutorError> {
    let mut card_ids = card_ids.to_vec();
    card_ids.sort_unstable();
    card_ids.dedup();
    if card_ids.is_empty() {
        return Ok(());
    }

    if access.window(|ctx| ctx.state.is_live()).await? {
        commit_wallet_entry_initiation(
            access,
            OplogEntry::CardRevokedCascade {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index,
                revoked_card_ids: card_ids.clone(),
                affected_wallets: Vec::new(),
                local_wallet_generation: 0,
            },
        )
        .await?;
        return access
            .window(move |ctx| {
                ctx.clear_invocation_scope_if_roots_include(&card_ids);
                ctx.rederive_agent_effective_surface_from_wallet();
            })
            .await;
    }

    let (worker, entry) = access
        .window(move |ctx| {
            let wallet_changed = remove_wallet_cards(
                &mut ctx.state.agent_wallet_cards,
                &mut ctx.state.wallet_generation,
                &card_ids,
            )?;
            let scope_changed = ctx.clear_invocation_scope_if_roots_include(&card_ids);
            if wallet_changed || scope_changed {
                ctx.rederive_agent_effective_surface_from_wallet();
            }
            let affected_wallets = if wallet_changed {
                vec![CardHolder::Agent(AgentCardHolder {
                    environment_id: ctx.owned_agent_id.environment_id,
                    agent_id: ctx.owned_agent_id.agent_id,
                })]
            } else {
                Vec::new()
            };
            Ok::<_, WorkerExecutorError>((
                ctx.public_state.worker(),
                OplogEntry::CardRevokedCascade {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index,
                    revoked_card_ids: card_ids,
                    affected_wallets,
                    local_wallet_generation: ctx.state.wallet_generation,
                },
            ))
        })
        .await??;
    worker.add_and_commit_oplog(entry).await?;
    Ok(())
}

pub(super) async fn lock_synchronized_card_event_boundary_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let mut context = AccessorContext::new(store, get_ctx);
    lock_synchronized_card_event_boundary_initiation(&mut InlineInitiationAccess::new(&mut context))
        .await
}

pub(crate) async fn lock_synchronized_card_event_boundary_initiation<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, WorkerExecutorError> {
    Ok(
        lock_synchronized_card_event_boundary_initiation_inner(access, false, true)
            .await?
            .expect("unrestricted card boundary always returns a guard"),
    )
}

async fn lock_synchronized_card_event_boundary_initiation_inner<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    requires_agent_authority: bool,
    wait_for_authority: bool,
) -> Result<Option<Option<tokio::sync::OwnedMutexGuard<()>>>, WorkerExecutorError> {
    loop {
        process_pending_replay_events_initiation(access).await?;
        let live_inputs = access
            .window(|ctx| {
                ctx.state.is_live().then(|| {
                    (
                        ctx.state.owner_wallet.clone(),
                        ctx.public_state.worker().clone(),
                        ctx.authority_scope_inputs(),
                    )
                })
            })
            .await?;
        if let Some((owner, worker, inputs)) = live_inputs {
            let work = owner.synchronize(
                worker.clone(),
                inputs,
                requires_agent_authority,
                wait_for_authority,
            );
            let (send, receive) = tokio::sync::oneshot::channel();
            worker.tasks.spawn(async move {
                let _ = send.send(work.await);
            });
            let Some(observation) =
                receive
                    .await
                    .map_err(|_| WorkerExecutorError::Interrupted {
                        kind: InterruptKind::Jump,
                    })??
            else {
                return Ok(None);
            };
            let accepted = access
                .window(move |ctx| {
                    let accepted = ctx.apply_owner_authority_snapshot(observation)?;
                    Ok::<_, WorkerExecutorError>(
                        accepted
                            && (!requires_agent_authority
                                || ctx.state.card_interest_index.authority_is_open()),
                    )
                })
                .await??;
            if accepted {
                return Ok(Some(None));
            }
            continue;
        }
        return Ok(Some(None));
    }
}

pub(super) async fn process_pending_replay_events_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
) -> Result<(), WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let mut context = AccessorContext::new(store, get_ctx);
    process_pending_replay_events_initiation(&mut InlineInitiationAccess::new(&mut context)).await
}

pub(crate) async fn process_pending_replay_events_initiation<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
) -> Result<(), WorkerExecutorError> {
    loop {
        let application = access
            .window(|ctx| {
                super::replay_application::reserve(ctx)?;
                Ok::<_, WorkerExecutorError>(ctx.state.replay_applications.front().cloned())
            })
            .await??;
        let Some(application) = application else {
            let entity_receipt = access
                .window(|ctx| {
                    ctx.state
                        .entity_replay_wallet
                        .as_ref()
                        .map(|entity| entity.receipt())
                })
                .await?;
            if let Some(receipt) = entity_receipt {
                let generation = receipt.result.await?.wallet.generation;
                access
                    .window(move |ctx| {
                        ctx.state.wallet_generation = ctx.state.wallet_generation.max(generation);
                    })
                    .await?;
            }
            return Ok(());
        };
        let prepared = application.result.clone().await?;
        access
            .window(move |ctx| {
                super::replay_application::apply(ctx, &application, &prepared);
            })
            .await?;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CardId, CardState, DurableCallAdmission, DurableFunctionType, OwnerRuntime, ScopeCard,
        WalletAdmission, checked_scope_root_cards,
    };
    use golem_common::model::card::{Card, StoredCard};
    use golem_common::model::entity::{AgentEntity, ToolMiddlewareName};
    use std::collections::HashMap;
    use test_r::test;

    fn root(card_id: CardId) -> StoredCard {
        StoredCard::Concrete(Card {
            card_id,
            parent_ids: Vec::new(),
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: None,
            system_card: false,
            managed_by: None,
        })
    }

    fn scope(scope_card_id: CardId, root_card_ids: Vec<CardId>) -> ScopeCard {
        ScopeCard {
            scope_card_id,
            root_card_ids,
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            expires_at: None,
        }
    }

    #[test]
    fn scope_roots_apply_only_to_the_checked_admission() {
        let live_root = CardId(uuid::Uuid::from_u128(1));
        let revoked_root = CardId(uuid::Uuid::from_u128(2));
        let checked = scope(
            CardId(uuid::Uuid::from_u128(10)),
            vec![live_root, revoked_root],
        );
        let other = scope(CardId(uuid::Uuid::from_u128(11)), vec![live_root]);
        let states = HashMap::from([
            (live_root, CardState::Live(Box::new(root(live_root)))),
            (revoked_root, CardState::Revoked),
        ]);

        let applied =
            checked_scope_root_cards(Some(checked.scope_card_id), Some(&checked), &states)
                .unwrap()
                .expect("the checked admission gets its live roots");
        assert_eq!(applied.keys().copied().collect::<Vec<_>>(), vec![live_root]);

        assert_eq!(
            checked_scope_root_cards(Some(checked.scope_card_id), Some(&other), &states).unwrap(),
            None,
            "an admission that replaced the checked one keeps its roots"
        );
        assert_eq!(
            checked_scope_root_cards(Some(checked.scope_card_id), None, &states).unwrap(),
            None,
            "a scope that ended during the read gets no roots"
        );
        assert_eq!(
            checked_scope_root_cards(None, Some(&other), &states).unwrap(),
            None,
            "a scope admitted during the read keeps its roots"
        );
        assert_eq!(
            checked_scope_root_cards(None, None, &states).unwrap(),
            Some(Default::default())
        );
    }

    #[test]
    fn wallet_independent_reads_still_fence_updates_and_replay() {
        let clock = DurableCallAdmission::new(&DurableFunctionType::ReadLocal, "wall_clock::now");
        assert_eq!(
            clock.wallet_admission(&OwnerRuntime::Agent, false, true, false),
            WalletAdmission::Independent
        );
        assert_eq!(
            clock.wallet_admission(&OwnerRuntime::Agent, false, true, true),
            WalletAdmission::FinalizeUpdate
        );
        let entity = OwnerRuntime::Entity(AgentEntity::ToolMiddleware(
            ToolMiddlewareName::try_from("middleware").unwrap(),
        ));
        for (runtime, snapshotting, live) in [
            (OwnerRuntime::Agent, false, false),
            (OwnerRuntime::Agent, true, true),
            (entity, false, true),
        ] {
            for unsettled in [false, true] {
                assert_eq!(
                    clock.wallet_admission(&runtime, snapshotting, live, unsettled),
                    WalletAdmission::Synchronize
                );
            }
        }
        let environment = DurableCallAdmission::new(
            &DurableFunctionType::ReadLocal,
            "cli::environment::get_environment",
        );
        assert_eq!(
            environment.wallet_admission(&OwnerRuntime::Agent, false, true, false),
            WalletAdmission::Synchronize
        );
    }
}
