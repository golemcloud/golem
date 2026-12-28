// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use crate::durable_host::InvocationAttribution;
use crate::durable_host::durability::GuestImportNumbering;
use futures::future::Either;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use golem_common::model::InterruptKind;
use golem_common::model::entity::EntityInvocationId;
use tokio::sync::Notify;
use wasmtime::component::{
    RuntimeActivityId, RuntimeActivityKind, RuntimeInvalidation, RuntimeObservation,
    RuntimeObserver, RuntimeRunId,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ActivityId(u64);

#[derive(Clone, Debug)]
enum ActivityClass {
    Unknown,
    SourceWait {
        store_id: u64,
    },
    Neutral {
        classification: u64,
        dependencies: Vec<ActivityId>,
    },
    Wait {
        wakeup: Wakeup,
        classification: u64,
    },
    RpcWait {
        eligible_at: Instant,
        resume: RpcResume,
        classification: u64,
    },
}

/// When the owner of an eligible RPC wait resumes.
#[derive(Clone, Debug)]
enum RpcResume {
    /// After this delay, or after the wake fallback once the wait's target registered it.
    After(Duration),
    /// With the RPC task of this activity: the wait is eligible while that activity exists, and
    /// that activity's wait sets the deadline.
    With(ActivityId),
}

/// How the owner of an RPC wait on a guest import resumes.
pub(crate) enum RpcWaitResume {
    /// After `resume_after`, or after the target's wake fallback once the target registered the
    /// wait.
    After {
        resume_after: Duration,
        target: Option<RpcWaitTarget>,
    },
    /// With the RPC task that the import awaits, which carries the deadline and the target.
    With(RpcActivityRevoker),
}

/// The answer of the owner of an awaited invocation to a waiter's registration.
pub(crate) enum WaiterRegistration {
    /// The owner wakes the waiter when the invocation's result is committed.
    Registered,
    /// The invocation has a result, so the live RPC returns it.
    Finished,
    /// The owner does not wake this waiter, so the wait polls.
    Failed,
}

/// How long a suspension attempt waits for the answer to a waiter's registration. A wait whose
/// registration does not answer in time polls.
const RPC_WAITER_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Registers the waiting agent with the owner of the awaited invocation. Registering again is
/// harmless: the owner keeps one entry per waiter.
pub(crate) type RegisterWaiter =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, WaiterRegistration> + Send + Sync>;

/// The owner of the invocation that an RPC wait awaits: before each attempt to suspend the
/// waiting agent, the coordinator runs `register`, and while the last registration holds, the
/// wait resumes after `wake_fallback_after` instead of polling. Registering at every attempt
/// recovers from an owner that dropped the registration, as a wake of a caller that was still
/// running does.
pub(crate) struct RpcWaitTarget {
    pub register: RegisterWaiter,
    pub wake_fallback_after: Duration,
}

/// The target of the RPC wait on an activity.
struct RpcTarget {
    /// The wait that the target belongs to, when later waits can reuse the activity.
    classification: Option<u64>,
    register: RegisterWaiter,
    wake_fallback_after: Duration,
    /// Whether the last registration was accepted.
    registered: bool,
}

impl RpcTarget {
    fn new(target: RpcWaitTarget, classification: Option<u64>) -> Self {
        Self {
            classification,
            register: target.register,
            wake_fallback_after: target.wake_fallback_after,
            registered: false,
        }
    }

    fn belongs_to(&self, classification: u64) -> bool {
        self.classification.is_none_or(|own| own == classification)
    }
}

/// What the registrations of the eligible RPC waits found.
#[derive(Debug, PartialEq, Eq)]
enum Registrations {
    /// No eligible wait has a target.
    None,
    /// Registrations ran; the owner prepares again with their outcome.
    Ran,
    /// An awaited invocation has a result: its RPC returns soon, so the owner does not suspend
    /// now.
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wakeup {
    At(Instant),
    OnActivation,
}

#[derive(Clone)]
struct Attempt {
    revision: u64,
    wakeup: Wakeup,
    suspend_at: golem_common::model::Timestamp,
}

struct RuntimeActivity {
    activity: ActivityId,
    kind: RuntimeActivityKind,
    root: bool,
    /// A host transfer started inside [`RuntimeStore::relays`]: it moves a value between ends
    /// that the guest owns, so only a guest action lets it progress.
    relay: bool,
    /// An import that its guest caller lowered synchronously and that did not complete at once:
    /// the caller waits until it returns.
    holds_caller: bool,
}

/// What waits for a guest block in [`RuntimeStore::await_guest_blocked`].
#[derive(Clone, Copy, Debug)]
pub enum GuestBlockWaiter {
    /// An async input of the guest, such as a completion, a stream observation or an invocation
    /// start. Only a block that no import holds releases it.
    Input,
    /// Work of the guest import with this runtime activity that its caller waits for, such as
    /// the import's effect or the delivery of its result. A block that this import holds
    /// releases it too.
    Import(RuntimeActivityId),
}

impl GuestBlockWaiter {
    /// The waiter for work of the host code that runs as the runtime activity `activity`: the
    /// work of that import, or an input when the code runs as no activity.
    pub fn of_activity(activity: Option<RuntimeActivityId>) -> Self {
        activity.map_or(Self::Input, Self::Import)
    }
}

/// The blocked polls of a Store's runs, numbered from 1, and the last one that released an
/// async input of the guest.
///
/// A guest thread that made a synchronous call waits until the call returns, and no other guest
/// code of the instance runs meanwhile. A block during the call (a block the import holds)
/// therefore releases only the import's own work: an input released to another task would reach
/// it only after the call returned, at a point that the recorded history does not hold, so replay
/// could not release it at the same block.
#[derive(Default)]
struct GuestBlocks {
    /// The number of the last blocked poll.
    last: u64,
    /// The imports that held the last blocked poll.
    last_holders: Vec<RuntimeActivityId>,
    /// The number of the last blocked poll that no import held.
    last_free: u64,
    /// The number of the last block that released an input.
    consumed: u64,
}

impl GuestBlocks {
    /// Records a blocked poll that `holders` held.
    fn record(&mut self, holders: Vec<RuntimeActivityId>) {
        self.last += 1;
        if holders.is_empty() {
            self.last_free = self.last;
        }
        self.last_holders = holders;
    }

    /// Consumes the newest block that `waiter` may use, when it is newer than both `after` and
    /// the last consumed one.
    fn consume(&mut self, after: u64, waiter: GuestBlockWaiter) -> bool {
        let usable = match waiter {
            GuestBlockWaiter::Import(activity) if self.last_holders.contains(&activity) => {
                self.last
            }
            GuestBlockWaiter::Import(_) | GuestBlockWaiter::Input => self.last_free,
        };
        if usable > self.consumed.max(after) {
            self.consumed = usable;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct DriverState {
    active_poll: bool,
    generation: u64,
    blocked_generation: Option<u64>,
    blocks: GuestBlocks,
    runtime_run: Option<RuntimeRunId>,
    runtime_run_retired: bool,
    runtime_watermark: usize,
    runtime_candidate: Option<usize>,
    /// The [`RootOutsideWait`]s held and not parked: the root waits for work outside the Store's
    /// runtime, so a blocked poll is not a deadlock.
    root_outside_waits: usize,
    /// The waker of a run whose last poll blocked while work outside this Store's runtime was
    /// open and the run waits for that work to end: a run with deadlock detection with only
    /// its root open, or a run whose root waits in [`RuntimeStore::idle_or`] and that did not
    /// end the wait. The end of that work wakes it, so that the run checks again.
    outside_recheck: Option<std::task::Waker>,
    /// The number of the last blocked poll of the run that ended the wait of the root in
    /// [`RuntimeStore::idle_or`]: it found the owner idle, or the root's own work ended.
    reached_seq: Option<u64>,
    /// The waker of the run's last poll that returned pending.
    run_waker: Option<std::task::Waker>,
    /// The number of the last blocked poll before the current run started.
    run_start: u64,
}

#[derive(Default)]
struct StoreState {
    driver: DriverState,
    activities: HashMap<RuntimeActivityId, RuntimeActivity>,
    delegated: HashSet<ActivityId>,
    /// The open [`Relays`] scopes of the Store.
    relaying: usize,
    /// The [`CancelDeliveryHold`]s of the Store: committed cancel requests that wait for a guest
    /// block to reach the guest.
    cancel_deliveries: usize,
}

#[derive(Default)]
struct State {
    next_id: u64,
    next_store_id: u64,
    next_classification: u64,
    revision: u64,
    stopped: Option<Attempt>,
    stores: HashMap<u64, StoreState>,
    activities: HashMap<ActivityId, ActivityClass>,
    external_activities: HashSet<ActivityId>,
    entity_activities: HashMap<EntityInvocationId, ActivityId>,
    rpc_targets: HashMap<ActivityId, RpcTarget>,
}

pub(crate) struct OwnerSuspension {
    state: Mutex<State>,
    changed: Notify,
}

impl OwnerSuspension {
    /// Whether the owner is idle at a blocked poll of the Store `store_id`; see
    /// [`RuntimeStore::idle`].
    fn is_idle(state: &State, store_id: u64) -> bool {
        let Some(store) = state.stores.get(&store_id) else {
            return false;
        };
        store.driver.root_outside_waits == 0
            && store.delegated.is_empty()
            && store
                .activities
                .values()
                .all(|activity| match activity.kind {
                    RuntimeActivityKind::Root => true,
                    RuntimeActivityKind::Background => !activity.root,
                    RuntimeActivityKind::Transfer => activity.relay,
                    RuntimeActivityKind::Import
                    | RuntimeActivityKind::StoreRetainingFiber
                    | RuntimeActivityKind::GuestCall
                    | RuntimeActivityKind::WorkerFunction => false,
                })
            && state.external_activities.is_empty()
            && state.stores.iter().all(|(id, other)| {
                *id == store_id || (other.activities.is_empty() && other.delegated.is_empty())
            })
    }

    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            changed: Notify::new(),
        })
    }

    fn invalidate(state: &mut State) {
        state.revision = state.revision.wrapping_add(1);
    }

    /// Takes the wakers of the runs that wait to check again for a deadlock or for idle. The
    /// caller wakes them after it releases the state lock, when work outside their Store's
    /// runtime ended.
    fn take_outside_rechecks(state: &mut State) -> Vec<std::task::Waker> {
        state
            .stores
            .values_mut()
            .filter_map(|store| store.driver.outside_recheck.take())
            .collect()
    }

    fn classify_wait(&self, activity: &ActivityId, wakeup: Wakeup) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        if !state.activities.contains_key(activity) || state.stopped.is_some() {
            return None;
        }
        state.next_classification = state.next_classification.wrapping_add(1);
        let classification = state.next_classification;
        state.activities.insert(
            activity.clone(),
            ActivityClass::Wait {
                wakeup,
                classification,
            },
        );
        OwnerSuspension::invalidate(&mut state);
        Some(classification)
    }

    fn revoke_wait(&self, activity: &ActivityId, classification: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.stopped.is_some() {
            return false;
        }
        if state
            .rpc_targets
            .get(activity)
            .is_some_and(|target| target.classification == Some(classification))
        {
            state.rpc_targets.remove(activity);
        }
        if matches!(
            state.activities.get(activity),
            Some(ActivityClass::Wait { classification: current, .. }
                | ActivityClass::RpcWait { classification: current, .. })
                if *current == classification
        ) {
            state
                .activities
                .insert(activity.clone(), ActivityClass::Unknown);
            Self::invalidate(&mut state);
        }
        // A finished activity or a replacement classification is not a stopped owner.
        // Leave a newer classification intact while releasing this wait's result.
        true
    }

    fn eligible(state: &State, now: Instant, suspend_after: Duration) -> Option<Wakeup> {
        if state.stopped.is_some() || state.stores.is_empty() {
            return None;
        }
        let mut earliest = None;
        let mut eligible_waits = 0;
        for store in state.stores.values() {
            if store.driver.active_poll {
                return None;
            }
            // A committed cancel request reaches the guest at its next block that no import
            // holds. A guest inside a synchronous import cannot receive it until the import
            // returns, so that wait does not keep the agent in memory.
            if store.cancel_deliveries > 0 && store.driver.blocks.last_holders.is_empty() {
                return None;
            }
            if store.activities.is_empty()
                && store.driver.runtime_run.is_none()
                && store.delegated.is_empty()
            {
                continue;
            }
            if store.driver.blocked_generation != Some(store.driver.generation)
                || !store.activities.values().any(|activity| activity.root)
            {
                return None;
            }
            for activity in store.activities.values() {
                match state.activities.get(&activity.activity) {
                    Some(ActivityClass::Wait {
                        wakeup: Wakeup::At(deadline),
                        ..
                    }) if *deadline > now
                        && deadline.saturating_duration_since(now) >= suspend_after =>
                    {
                        earliest =
                            Some(earliest.map_or(*deadline, |old: Instant| old.min(*deadline)));
                        eligible_waits += 1;
                    }
                    Some(ActivityClass::Wait {
                        wakeup: Wakeup::OnActivation,
                        ..
                    }) => {
                        eligible_waits += 1;
                    }
                    Some(class @ ActivityClass::RpcWait { .. }) => {
                        let deadline =
                            Self::rpc_wait_deadline(state, &activity.activity, class, now)?;
                        if let Some(deadline) = deadline {
                            earliest =
                                Some(earliest.map_or(deadline, |old: Instant| old.min(deadline)));
                        }
                        eligible_waits += 1;
                    }
                    Some(ActivityClass::Neutral { dependencies, .. })
                        if !dependencies.is_empty()
                            && dependencies
                                .iter()
                                .all(|id| state.activities.contains_key(id)) => {}
                    Some(ActivityClass::Unknown) if activity.root => {}
                    _ => return None,
                }
            }
        }
        for activity in &state.external_activities {
            match state.activities.get(activity) {
                Some(ActivityClass::Neutral { dependencies, .. })
                    if !dependencies.is_empty()
                        && dependencies
                            .iter()
                            .all(|id| state.activities.contains_key(id)) => {}
                Some(ActivityClass::SourceWait { store_id })
                    if state.stores.get(store_id).is_some_and(|store| {
                        store.driver.runtime_run.is_some()
                            && !store.driver.runtime_run_retired
                            && store.driver.blocked_generation == Some(store.driver.generation)
                            && store.activities.values().any(|activity| activity.root)
                    }) => {}
                Some(class @ ActivityClass::RpcWait { .. }) => {
                    let deadline = Self::rpc_wait_deadline(state, activity, class, now)?;
                    if let Some(deadline) = deadline {
                        earliest =
                            Some(earliest.map_or(deadline, |old: Instant| old.min(deadline)));
                    }
                    eligible_waits += 1;
                }
                _ => return None,
            }
        }
        if eligible_waits == 0 {
            None
        } else {
            Some(earliest.map_or(Wakeup::OnActivation, Wakeup::At))
        }
    }

    /// The deadline that the RPC wait `class` on `activity` adds: `None` when the wait is not
    /// eligible, `Some(None)` when it is eligible and its RPC task's wait sets the deadline.
    fn rpc_wait_deadline(
        state: &State,
        activity: &ActivityId,
        class: &ActivityClass,
        now: Instant,
    ) -> Option<Option<Instant>> {
        let ActivityClass::RpcWait {
            eligible_at,
            resume,
            classification,
        } = class
        else {
            return None;
        };
        if now < *eligible_at {
            return None;
        }
        match resume {
            RpcResume::After(resume_after) => {
                let resume_after = match state.rpc_targets.get(activity) {
                    Some(target) if target.registered && target.belongs_to(*classification) => {
                        target.wake_fallback_after
                    }
                    _ => *resume_after,
                };
                Some(Some(now + resume_after))
            }
            RpcResume::With(task) => state.activities.contains_key(task).then_some(None),
        }
    }

    /// The registrations of the eligible RPC waits that have a target. Drops the targets of
    /// finished activities.
    fn eligible_registrations(
        &self,
        now: Instant,
    ) -> Vec<((ActivityId, Option<u64>), RegisterWaiter)> {
        let mut state = self.state.lock().unwrap();
        let State {
            activities,
            rpc_targets,
            ..
        } = &mut *state;
        rpc_targets.retain(|activity, _| activities.contains_key(activity));
        rpc_targets
            .iter()
            .filter_map(|(activity, target)| match activities.get(activity) {
                Some(ActivityClass::RpcWait {
                    eligible_at,
                    resume: RpcResume::After(_),
                    classification,
                }) if now >= *eligible_at && target.belongs_to(*classification) => Some((
                    (activity.clone(), target.classification),
                    target.register.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Registers every eligible RPC wait that has a target with that target, and records the
    /// outcome: a wait whose registration was refused, failed, or did not answer within
    /// `timeout` polls again. The bound keeps a slow or unreachable target from holding off the
    /// suspension.
    async fn register_waits(&self, now: Instant, timeout: Duration) -> Registrations {
        let registrations = self.eligible_registrations(now);
        if registrations.is_empty() {
            return Registrations::None;
        }
        let (waits, registrations): (Vec<_>, Vec<_>) = registrations.into_iter().unzip();
        let outcomes = futures::future::join_all(registrations.iter().map(|register| async {
            tokio::time::timeout(timeout, register())
                .await
                .unwrap_or(WaiterRegistration::Failed)
        }))
        .await;
        let mut finished = false;
        let mut state = self.state.lock().unwrap();
        for ((activity, classification), outcome) in waits.iter().zip(outcomes) {
            finished |= matches!(outcome, WaiterRegistration::Finished);
            // The wait may have ended, and a later wait taken its activity, meanwhile.
            if let Some(target) = state.rpc_targets.get_mut(activity)
                && target.classification == *classification
            {
                target.registered = matches!(outcome, WaiterRegistration::Registered);
            }
        }
        Self::invalidate(&mut state);
        if finished {
            Registrations::Finished
        } else {
            Registrations::Ran
        }
    }

    fn prepare(&self, now: Instant, suspend_after: Duration) -> Option<Attempt> {
        let state = self.state.lock().unwrap();
        let wakeup = Self::eligible(&state, now, suspend_after)?;
        Some(Attempt {
            revision: state.revision,
            wakeup,
            suspend_at: golem_common::model::Timestamp::now_utc(),
        })
    }

    fn commit(&self, attempt: &Attempt, now: Instant, suspend_after: Duration) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.revision != attempt.revision
            || Self::eligible(&state, now, suspend_after).is_none()
            || matches!(attempt.wakeup, Wakeup::At(deadline) if deadline <= now)
        {
            return false;
        }
        state.stopped = Some(attempt.clone());
        drop(state);
        self.changed.notify_waiters();
        true
    }

    fn register_rpc(
        self: &Arc<Self>,
        eligible_after: Duration,
        resume_after: Duration,
        target: Option<RpcWaitTarget>,
    ) -> RpcActivity {
        let activity = {
            let mut state = self.state.lock().unwrap();
            state.next_id = state.next_id.wrapping_add(1);
            let activity = ActivityId(state.next_id);
            state
                .activities
                .insert(activity.clone(), ActivityClass::Unknown);
            state.external_activities.insert(activity.clone());
            if let Some(target) = target {
                state
                    .rpc_targets
                    .insert(activity.clone(), RpcTarget::new(target, None));
            }
            Self::invalidate(&mut state);
            activity
        };
        RpcActivity {
            shared: Arc::new(RpcActivityShared {
                owner: self.clone(),
                activity,
                eligible_after,
                resume_after,
                poll: Mutex::new(RpcPollState::default()),
            }),
        }
    }

    pub(crate) fn register_entity(
        self: &Arc<Self>,
        invocation: EntityInvocationId,
    ) -> EntityActivity {
        let activity = {
            let mut state = self.state.lock().unwrap();
            state.next_id = state.next_id.wrapping_add(1);
            let activity = ActivityId(state.next_id);
            state
                .activities
                .insert(activity.clone(), ActivityClass::Unknown);
            state.external_activities.insert(activity.clone());
            state
                .entity_activities
                .insert(invocation.clone(), activity.clone());
            Self::invalidate(&mut state);
            activity
        };
        EntityActivity {
            owner: self.clone(),
            invocation,
            activity,
        }
    }

    pub(crate) fn register_external(self: &Arc<Self>) -> ExternalActivity {
        let activity = {
            let mut state = self.state.lock().unwrap();
            state.next_id = state.next_id.wrapping_add(1);
            let activity = ActivityId(state.next_id);
            state
                .activities
                .insert(activity.clone(), ActivityClass::Unknown);
            state.external_activities.insert(activity.clone());
            Self::invalidate(&mut state);
            activity
        };
        ExternalActivity {
            owner: self.clone(),
            activity,
            invalidated: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    async fn stopped(&self) -> Attempt {
        loop {
            let notified = self.changed.notified();
            if let Some(stop) = self.state.lock().unwrap().stopped.clone() {
                return stop;
            }
            notified.await;
        }
    }
}

pub(crate) struct EntityActivity {
    owner: Arc<OwnerSuspension>,
    invocation: EntityInvocationId,
    activity: ActivityId,
}

pub(crate) struct ExternalActivity {
    owner: Arc<OwnerSuspension>,
    activity: ActivityId,
    invalidated: Arc<std::sync::atomic::AtomicBool>,
}

/// Identifies an accounted source without retaining its resident Store or driver.
#[derive(Clone)]
pub(crate) struct RuntimeSource {
    owner: Arc<OwnerSuspension>,
    store_id: u64,
}

impl RuntimeSource {
    pub(crate) fn external_activity(&self) -> ExternalActivity {
        self.owner.register_external()
    }
}

impl ExternalActivity {
    pub(crate) fn coordinate_entity<'a, F: Future>(
        &'a self,
        invocation: &'a EntityInvocationId,
        future: F,
    ) -> EntityCoordinate<'a, F> {
        EntityCoordinate {
            activity: self,
            invocation,
            future,
            enabled: None,
        }
    }

    /// Only the receive is passive; the caller retains the activity for all processing.
    /// The source must identify the runtime that can produce this receive's next event.
    pub(crate) fn receive<'a, F: Future>(
        &'a mut self,
        source: &'a RuntimeSource,
        future: F,
    ) -> ExternalReceive<'a, F> {
        ExternalReceive {
            activity: self,
            source,
            future,
            fence_delivery: true,
        }
    }

    /// Accounts a join of already-registered children without fencing their cleanup.
    /// Every queued child must veto suspension until it independently becomes passive.
    pub(crate) fn coordinate<'a, F: Future>(
        &'a mut self,
        source: &'a RuntimeSource,
        future: F,
    ) -> ExternalReceive<'a, F> {
        ExternalReceive {
            activity: self,
            source,
            future,
            fence_delivery: false,
        }
    }

    fn active(&self) {
        let mut state = self.owner.state.lock().unwrap();
        if state.activities.contains_key(&self.activity) {
            state
                .activities
                .insert(self.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
    }
}

pub(crate) struct ExternalReceive<'a, F> {
    activity: &'a mut ExternalActivity,
    source: &'a RuntimeSource,
    future: F,
    fence_delivery: bool,
}

pub(crate) struct EntityCoordinate<'a, F> {
    activity: &'a ExternalActivity,
    invocation: &'a EntityInvocationId,
    future: F,
    enabled: Option<&'a std::sync::atomic::AtomicBool>,
}

impl<'a, F> EntityCoordinate<'a, F> {
    pub(crate) fn after(mut self, enabled: &'a std::sync::atomic::AtomicBool) -> Self {
        self.enabled = Some(enabled);
        self
    }
}

impl<F: Future> Future for EntityCoordinate<'_, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: the inner future is structurally pinned and never moved.
        let this = unsafe { self.get_unchecked_mut() };
        {
            let mut state = this.activity.owner.state.lock().unwrap();
            this.activity
                .invalidated
                .store(false, std::sync::atomic::Ordering::Relaxed);
            state
                .activities
                .insert(this.activity.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
        let wake = Arc::new(ExternalReceiveWake {
            owner: this.activity.owner.clone(),
            activity: this.activity.activity.clone(),
            invalidated: this.activity.invalidated.clone(),
            forward: cx.waker().clone(),
        });
        let waker = futures::task::waker_ref(&wake);
        let result =
            unsafe { Pin::new_unchecked(&mut this.future) }.poll(&mut Context::from_waker(&waker));
        if result.is_pending()
            && this
                .enabled
                .is_none_or(|enabled| enabled.load(std::sync::atomic::Ordering::Relaxed))
        {
            let mut state = this.activity.owner.state.lock().unwrap();
            if !wake.invalidated.load(std::sync::atomic::Ordering::Relaxed)
                && state.stopped.is_none()
                && let Some(dependency) = state.entity_activities.get(this.invocation).cloned()
            {
                state.next_classification = state.next_classification.wrapping_add(1);
                let classification = state.next_classification;
                state.activities.insert(
                    this.activity.activity.clone(),
                    ActivityClass::Neutral {
                        classification,
                        dependencies: vec![dependency],
                    },
                );
                OwnerSuspension::invalidate(&mut state);
            }
        }
        result
    }
}

impl<F> Drop for EntityCoordinate<'_, F> {
    fn drop(&mut self) {
        self.activity.active();
    }
}

struct ExternalReceiveWake {
    owner: Arc<OwnerSuspension>,
    activity: ActivityId,
    invalidated: Arc<std::sync::atomic::AtomicBool>,
    forward: Waker,
}

impl futures::task::ArcWake for ExternalReceiveWake {
    fn wake_by_ref(this: &Arc<Self>) {
        let mut state = this.owner.state.lock().unwrap();
        this.invalidated
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if state.activities.contains_key(&this.activity) {
            state
                .activities
                .insert(this.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
        drop(state);
        this.forward.wake_by_ref();
    }
}

impl<F: Future> Future for ExternalReceive<'_, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `future` is structurally pinned and never moved.
        let this = unsafe { self.get_unchecked_mut() };
        {
            let mut state = this.activity.owner.state.lock().unwrap();
            if this.fence_delivery && state.stopped.is_some() {
                // Keep custody until the existing cancellation/teardown path drops this wait.
                return Poll::Pending;
            }
            this.activity
                .invalidated
                .store(false, std::sync::atomic::Ordering::Relaxed);
            state
                .activities
                .insert(this.activity.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
        let wake = Arc::new(ExternalReceiveWake {
            owner: this.activity.owner.clone(),
            activity: this.activity.activity.clone(),
            invalidated: this.activity.invalidated.clone(),
            forward: cx.waker().clone(),
        });
        let waker = futures::task::waker_ref(&wake);
        let result =
            unsafe { Pin::new_unchecked(&mut this.future) }.poll(&mut Context::from_waker(&waker));
        if result.is_pending() && Arc::ptr_eq(&this.activity.owner, &this.source.owner) {
            let mut state = this.activity.owner.state.lock().unwrap();
            if !wake.invalidated.load(std::sync::atomic::Ordering::Relaxed)
                && state.stopped.is_none()
            {
                state.activities.insert(
                    this.activity.activity.clone(),
                    ActivityClass::SourceWait {
                        store_id: this.source.store_id,
                    },
                );
                OwnerSuspension::invalidate(&mut state);
            }
        }
        result
    }
}

impl<F> Drop for ExternalReceive<'_, F> {
    fn drop(&mut self) {
        self.activity.active();
    }
}

impl Drop for ExternalActivity {
    fn drop(&mut self) {
        let rechecks = {
            let mut state = self.owner.state.lock().unwrap();
            state.external_activities.remove(&self.activity);
            state.activities.remove(&self.activity);
            OwnerSuspension::invalidate(&mut state);
            OwnerSuspension::take_outside_rechecks(&mut state)
        };
        rechecks.into_iter().for_each(std::task::Waker::wake);
    }
}

impl Drop for EntityActivity {
    fn drop(&mut self) {
        let rechecks = {
            let mut state = self.owner.state.lock().unwrap();
            state.external_activities.remove(&self.activity);
            state.activities.remove(&self.activity);
            if state.entity_activities.get(&self.invocation) == Some(&self.activity) {
                state.entity_activities.remove(&self.invocation);
            }
            for store in state.stores.values_mut() {
                store.delegated.remove(&self.activity);
            }
            OwnerSuspension::invalidate(&mut state);
            OwnerSuspension::take_outside_rechecks(&mut state)
        };
        rechecks.into_iter().for_each(std::task::Waker::wake);
    }
}

pub(crate) struct NeutralActivity {
    owner: Arc<OwnerSuspension>,
    activity: ActivityId,
    classification: u64,
}

impl Drop for NeutralActivity {
    fn drop(&mut self) {
        let mut state = self.owner.state.lock().unwrap();
        if matches!(state.activities.get(&self.activity), Some(ActivityClass::Neutral { classification, .. }) if *classification == self.classification)
        {
            state
                .activities
                .insert(self.activity.clone(), ActivityClass::Unknown);
        }
        OwnerSuspension::invalidate(&mut state);
    }
}

#[derive(Default)]
struct RpcPollState {
    generation: u64,
    remote_candidate: bool,
    invalidated: bool,
    revoked: bool,
    passive_since: Option<Instant>,
}

struct RpcActivityShared {
    owner: Arc<OwnerSuspension>,
    activity: ActivityId,
    eligible_after: Duration,
    resume_after: Duration,
    poll: Mutex<RpcPollState>,
}

impl RpcActivityShared {
    fn finish_poll(&self, pending: bool, generation: u64) {
        let mut poll = self.poll.lock().unwrap();
        let passive = pending
            && poll.generation == generation
            && poll.remote_candidate
            && !poll.invalidated
            && !poll.revoked;
        if !passive {
            poll.passive_since = None;
        } else {
            let passive_since = *poll.passive_since.get_or_insert_with(Instant::now);
            let mut state = self.owner.state.lock().unwrap();
            state.next_classification = state.next_classification.wrapping_add(1);
            let classification = state.next_classification;
            state.activities.insert(
                self.activity.clone(),
                ActivityClass::RpcWait {
                    eligible_at: passive_since + self.eligible_after,
                    resume: RpcResume::After(self.resume_after),
                    classification,
                },
            );
            OwnerSuspension::invalidate(&mut state);
        }
    }
}

pub(crate) struct RpcActivity {
    shared: Arc<RpcActivityShared>,
}

#[derive(Clone)]
pub(crate) struct RpcActivityRevoker {
    shared: Arc<RpcActivityShared>,
}

impl RpcActivity {
    pub(crate) fn revoker(&self) -> RpcActivityRevoker {
        RpcActivityRevoker {
            shared: self.shared.clone(),
        }
    }

    pub(crate) async fn coordinate<T>(
        self,
        future: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let owner = self.shared.owner.clone();
        let coordinated = CoordinatedRpc {
            future,
            activity: Some(self),
        };
        tokio::select! {
            biased;
            stop = owner.stopped() => Err(InterruptKind::Suspend(stop.suspend_at).into()),
            result = coordinated => result,
        }
    }
}

impl RpcActivityRevoker {
    pub(crate) fn active(&self) {
        let mut poll = self.shared.poll.lock().unwrap();
        poll.remote_candidate = false;
        poll.passive_since = None;
        let mut state = self.shared.owner.state.lock().unwrap();
        if state.activities.contains_key(&self.shared.activity) && state.stopped.is_none() {
            state
                .activities
                .insert(self.shared.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
    }

    pub(crate) fn revoke(&self) {
        let mut poll = self.shared.poll.lock().unwrap();
        if poll.revoked {
            return;
        }
        poll.revoked = true;
        poll.remote_candidate = false;
        poll.passive_since = None;
        let mut state = self.shared.owner.state.lock().unwrap();
        if state.activities.contains_key(&self.shared.activity) && state.stopped.is_none() {
            state
                .activities
                .insert(self.shared.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
    }

    pub(crate) fn remote_wait<F: Future>(&self, future: F) -> RpcRemoteWait<F> {
        RpcRemoteWait {
            future,
            shared: self.shared.clone(),
        }
    }
}

impl Drop for RpcActivity {
    fn drop(&mut self) {
        let rechecks = {
            let mut state = self.shared.owner.state.lock().unwrap();
            state.external_activities.remove(&self.shared.activity);
            state.activities.remove(&self.shared.activity);
            state.rpc_targets.remove(&self.shared.activity);
            OwnerSuspension::invalidate(&mut state);
            OwnerSuspension::take_outside_rechecks(&mut state)
        };
        rechecks.into_iter().for_each(std::task::Waker::wake);
    }
}

pub(crate) struct RpcRemoteWait<F> {
    future: F,
    shared: Arc<RpcActivityShared>,
}

impl<F: Future> Future for RpcRemoteWait<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `future` is structurally pinned and never moved.
        let this = unsafe { self.get_unchecked_mut() };
        let result = unsafe { Pin::new_unchecked(&mut this.future) }.poll(cx);
        if result.is_ready() {
            RpcActivityRevoker {
                shared: this.shared.clone(),
            }
            .active();
        } else {
            this.shared.poll.lock().unwrap().remote_candidate = true;
        }
        result
    }
}

impl<F> Drop for RpcRemoteWait<F> {
    fn drop(&mut self) {
        RpcActivityRevoker {
            shared: self.shared.clone(),
        }
        .active();
    }
}

pub(crate) struct CoordinatedRpc<F> {
    future: F,
    activity: Option<RpcActivity>,
}

struct RpcWake {
    shared: Arc<RpcActivityShared>,
    forward: Waker,
}

impl futures::task::ArcWake for RpcWake {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        let mut poll = arc_self.shared.poll.lock().unwrap();
        poll.invalidated = true;
        poll.remote_candidate = false;
        let mut state = arc_self.shared.owner.state.lock().unwrap();
        if state.activities.contains_key(&arc_self.shared.activity) && state.stopped.is_none() {
            state
                .activities
                .insert(arc_self.shared.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
        }
        drop(state);
        drop(poll);
        arc_self.forward.wake_by_ref();
    }
}

impl<F: Future> Future for CoordinatedRpc<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `future` is structurally pinned and never moved.
        let this = unsafe { self.get_unchecked_mut() };
        let activity = this
            .activity
            .as_ref()
            .expect("polled completed RPC activity");
        let generation = {
            let mut poll = activity.shared.poll.lock().unwrap();
            poll.generation = poll.generation.wrapping_add(1);
            poll.remote_candidate = false;
            poll.invalidated = false;
            let mut state = activity.shared.owner.state.lock().unwrap();
            if state.stopped.is_some() {
                return Poll::Pending;
            }
            state
                .activities
                .insert(activity.shared.activity.clone(), ActivityClass::Unknown);
            OwnerSuspension::invalidate(&mut state);
            poll.generation
        };
        let wake = Arc::new(RpcWake {
            shared: activity.shared.clone(),
            forward: cx.waker().clone(),
        });
        let waker = futures::task::waker_ref(&wake);
        let mut inner_cx = Context::from_waker(&waker);
        let result = unsafe { Pin::new_unchecked(&mut this.future) }.poll(&mut inner_cx);
        activity.shared.finish_poll(result.is_pending(), generation);
        if result.is_ready() {
            this.activity.take();
        }
        result
    }
}

/// Decides whether a suspension that the owner is ready for waits for the root of the run
/// ([`RuntimeStore::before_suspension`]).
pub(crate) type SuspensionHold =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, bool> + Send + Sync>;

/// Persists a wakeup that starts the suspended owner at the given time.
pub(crate) type ScheduleWakeup = Arc<
    dyn Fn(
            jiff::Timestamp,
        ) -> futures::future::BoxFuture<
            'static,
            Result<(), golem_service_base::error::worker_executor::WorkerExecutorError>,
        > + Send
        + Sync,
>;

/// Held by an attempt to suspend the owner, or by a root that is about to end the run only to look
/// at the Store. The other one waits, so such a root does not throw away what the attempt did.
pub(crate) type SuspensionTurn = tokio::sync::OwnedMutexGuard<()>;

pub(crate) struct RuntimeStore {
    owner: Arc<OwnerSuspension>,
    store_id: u64,
    guest_imports: Arc<GuestImportNumbering>,
    attribution: InvocationAttribution,
    guest_blocked: tokio::sync::Notify,
    /// What the root that waits in [`Self::idle_or`] waits for.
    idle_waiter: Mutex<Option<Arc<IdleWait>>>,
    /// Notified at a blocked poll that ends the wait of [`Self::idle_or`].
    idle_reached: tokio::sync::Notify,
    /// Whether a suspension waits for the root in [`Self::before_suspension`], while one waits.
    suspension_hold: Mutex<Option<SuspensionHold>>,
    /// Notified when the owner would suspend, but the root holds the suspension.
    suspension_held: tokio::sync::Notify,
    suspension_checks: Mutex<SuspensionChecks>,
    suspension_turn: Arc<tokio::sync::Mutex<()>>,
}

/// When the policy of a run of the event loop checks whether the owner can suspend.
#[derive(Default)]
struct SuspensionChecks {
    /// The next check of the current run or of the last one, or the check that runs.
    next: Option<tokio::time::Instant>,
    /// A check of an earlier run that the next run makes too.
    kept: Option<tokio::time::Instant>,
}

impl SuspensionChecks {
    /// The first check of a run whose own checks start at `start`. A kept check that is due earlier
    /// comes before them.
    fn first(&mut self, start: tokio::time::Instant) -> tokio::time::Instant {
        self.kept
            .take()
            .filter(|kept| *kept < start)
            .unwrap_or(start)
    }
}

/// The wait of a root in [`RuntimeStore::idle_or`]: the owner is idle and `quiet` holds, or
/// `ended` holds.
struct IdleWait {
    quiet: Box<dyn Fn() -> bool + Send + Sync>,
    ended: Box<dyn Fn() -> bool + Send + Sync>,
}

/// What a blocked poll found for the root that waits in [`RuntimeStore::idle_or`].
#[derive(Clone, Copy)]
struct IdleCheck {
    quiet: bool,
    ended: bool,
}

impl RuntimeStore {
    pub(crate) fn source(&self) -> RuntimeSource {
        RuntimeSource {
            owner: self.owner.clone(),
            store_id: self.store_id,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(owner: Arc<OwnerSuspension>) -> Arc<Self> {
        Self::with_guest_imports(owner, Default::default(), Default::default())
    }

    /// A Store whose guest import calls are numbered by `guest_imports`, and whose guest imports
    /// `attribution` tracks for the authority cut-off.
    pub(crate) fn with_guest_imports(
        owner: Arc<OwnerSuspension>,
        guest_imports: Arc<GuestImportNumbering>,
        attribution: InvocationAttribution,
    ) -> Arc<Self> {
        let store_id = {
            let mut state = owner.state.lock().unwrap();
            state.next_store_id = state.next_store_id.wrapping_add(1);
            let store_id = state.next_store_id;
            state.stores.insert(store_id, StoreState::default());
            OwnerSuspension::invalidate(&mut state);
            store_id
        };
        Arc::new(Self {
            owner,
            store_id,
            guest_imports,
            attribution,
            guest_blocked: tokio::sync::Notify::new(),
            idle_waiter: Mutex::new(None),
            idle_reached: tokio::sync::Notify::new(),
            suspension_hold: Mutex::new(None),
            suspension_held: tokio::sync::Notify::new(),
            suspension_checks: Mutex::new(SuspensionChecks::default()),
            suspension_turn: Arc::default(),
        })
    }

    /// Completes when the owner is ready to suspend and `hold` gives true, and holds that
    /// suspension. The policy asks `hold` for each suspension, so a root that already took the
    /// image of the agent for one wait still holds the suspension of a later wait. The root that
    /// waits here ends its run, takes the image, and runs the Store again.
    pub async fn before_suspension(&self, hold: SuspensionHold) {
        struct Released<'a>(&'a RuntimeStore);
        impl Drop for Released<'_> {
            fn drop(&mut self) {
                *self.0.suspension_hold.lock().unwrap() = None;
            }
        }
        let held = self.suspension_held.notified();
        tokio::pin!(held);
        held.as_mut().enable();
        *self.suspension_hold.lock().unwrap() = Some(hold);
        let _released = Released(self);
        held.await;
    }

    /// When the last run of the event loop would have checked next whether the owner can suspend.
    pub fn next_suspension_check(&self) -> Option<tokio::time::Instant> {
        self.suspension_checks.lock().unwrap().next
    }

    /// Makes the next run of the event loop also check for a suspension at `check`, if that is
    /// before its own first check. A root that ends a run only to look at the Store does not put
    /// off the suspension with it. With `None`, the next run makes only its own checks.
    pub fn keep_suspension_check(&self, check: Option<tokio::time::Instant>) {
        self.suspension_checks.lock().unwrap().kept = check;
    }

    /// Completes when no attempt to suspend the owner is in progress. None starts while the result is
    /// held. An attempt is in progress from the check that the root did not hold until it failed, or
    /// until the end of the run. A caller waits outside the run: a wake of the run invalidates the
    /// attempt.
    pub async fn suspension_turn(&self) -> SuspensionTurn {
        self.suspension_turn.clone().lock_owned().await
    }

    /// Whether the root holds a suspension of the owner now; it then ends its run.
    async fn suspension_is_held(&self) -> bool {
        let hold = self.suspension_hold.lock().unwrap().clone();
        let Some(hold) = hold else {
            return false;
        };
        let held = hold().await;
        if held {
            self.suspension_held.notify_waiters();
        }
        held
    }

    /// Completes at the first blocked poll of this Store's run that finds the owner idle (D8)
    /// and `quiet` true: no export of the Store runs; no import, host transfer, queued guest
    /// call, worker function or Store-retaining fiber of the Store is active; and no other
    /// Store, external activity or delegated activity of the owner is open. A guest task still
    /// alive then waits only on in-guest state. Store tasks
    /// ([`RuntimeActivityKind::Background`]) are not part of this check: `quiet` covers them,
    /// such as the tail-work tracker's count of the active ones, while a parked one waits for
    /// guest demand.
    ///
    /// The run checks `quiet` at every blocked poll while this future waits, and wakes it only
    /// at an idle one, so the run stays blocked otherwise. Only a root that waits here lets the
    /// owner be idle, so a run whose root waits here must not use deadlock detection, which
    /// would take the idle owner for a deadlock.
    pub async fn idle(&self, quiet: impl Fn() -> bool + Send + Sync + 'static) {
        self.idle_or(quiet, || false).await
    }

    /// Completes as [`Self::idle`] does, or at the first blocked poll that finds `ended` true,
    /// whether the owner is idle or not. The run checks `ended` at every blocked poll too.
    pub async fn idle_or(
        &self,
        quiet: impl Fn() -> bool + Send + Sync + 'static,
        ended: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        struct Waiting<'a>(&'a RuntimeStore);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                *self.0.idle_waiter.lock().unwrap() = None;
            }
        }
        *self.idle_waiter.lock().unwrap() = Some(Arc::new(IdleWait {
            quiet: Box::new(quiet),
            ended: Box::new(ended),
        }));
        let _waiting = Waiting(self);
        loop {
            let notified = self.idle_reached.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.owner.state.lock().unwrap();
                let driver = &state.stores[&self.store_id].driver;
                if driver.reached_seq == Some(driver.blocks.last) {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Releases one async input per fresh driver block that `waiter` may use (see
    /// [`GuestBlocks`]). Waking this future invalidates the driver's blocked generation, so
    /// delivery consumes an edge, not the current level.
    pub(crate) async fn await_guest_blocked(&self, waiter: GuestBlockWaiter) {
        self.await_guest_blocked_after(0, waiter).await
    }

    /// Completes at the first blocked poll of this Store's run after the call that no import
    /// holds, and consumes its edge as [`Self::await_guest_blocked`] does. A block published
    /// before the call does not release it, even when no input consumed that block: the guest
    /// may have run since.
    pub fn next_guest_block(self: &Arc<Self>) -> impl Future<Output = ()> + Send + 'static {
        let after = self
            .owner
            .state
            .lock()
            .unwrap()
            .stores
            .get(&self.store_id)
            .map_or(0, |store| store.driver.blocks.last);
        let runtime = self.clone();
        async move {
            runtime
                .await_guest_blocked_after(after, GuestBlockWaiter::Input)
                .await
        }
    }

    /// Consumes the edge of the first blocked poll that `waiter` may use and whose number is
    /// greater than both `after` and the last consumed one.
    async fn await_guest_blocked_after(&self, after: u64, waiter: GuestBlockWaiter) {
        loop {
            let notified = self.guest_blocked.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.owner.state.lock().unwrap();
                let driver = &mut state.stores.get_mut(&self.store_id).unwrap().driver;
                if driver.blocks.consume(after, waiter) {
                    return;
                }
            }
            notified.await;
        }
    }

    pub(crate) fn timer(
        &self,
        runtime: RuntimeActivityId,
        deadline: Instant,
    ) -> Option<SuspensionWait> {
        self.wait(runtime, Wakeup::At(deadline))
    }

    pub(crate) fn promise(&self, runtime: RuntimeActivityId) -> Option<SuspensionWait> {
        self.wait(runtime, Wakeup::OnActivation)
    }

    /// Completes once the agent committed to suspend, with the interrupt that stops the guest. For
    /// a wait that a producer polls, which cannot use [`SuspensionWait::wait`].
    pub fn suspended(self: &Arc<Self>) -> impl Future<Output = InterruptKind> + Send + 'static {
        let owner = self.owner.clone();
        async move { InterruptKind::Suspend(owner.stopped().await.suspend_at) }
    }

    pub(crate) fn rpc_activity(
        &self,
        eligible_after: Duration,
        resume_after: Duration,
        target: Option<RpcWaitTarget>,
    ) -> RpcActivity {
        self.owner
            .register_rpc(eligible_after, resume_after, target)
    }

    #[cfg(test)]
    pub(crate) fn neutral_runtime(
        &self,
        runtime: RuntimeActivityId,
        dependencies: &[RuntimeActivityId],
    ) -> Option<NeutralActivity> {
        let mut state = self.owner.state.lock().unwrap();
        let store = state.stores.get(&self.store_id)?;
        let dependencies = dependencies
            .iter()
            .map(|id| {
                store
                    .activities
                    .get(id)
                    .map(|activity| activity.activity.clone())
            })
            .collect::<Option<Vec<_>>>()?;
        self.neutral(&mut state, runtime, dependencies)
    }

    #[cfg(test)]
    pub(crate) fn neutral_entity(
        &self,
        runtime: RuntimeActivityId,
        invocation: &EntityInvocationId,
    ) -> Option<NeutralActivity> {
        self.neutral_entities(runtime, std::slice::from_ref(invocation))
    }

    #[cfg(test)]
    pub(crate) fn neutral_entities(
        &self,
        runtime: RuntimeActivityId,
        invocations: &[EntityInvocationId],
    ) -> Option<NeutralActivity> {
        let mut state = self.owner.state.lock().unwrap();
        let dependencies = invocations
            .iter()
            .map(|invocation| state.entity_activities.get(invocation).cloned())
            .collect::<Option<Vec<_>>>()?;
        self.neutral(&mut state, runtime, dependencies)
    }

    fn neutral(
        &self,
        state: &mut State,
        runtime: RuntimeActivityId,
        dependencies: Vec<ActivityId>,
    ) -> Option<NeutralActivity> {
        let activity = state
            .stores
            .get(&self.store_id)?
            .activities
            .get(&runtime)?
            .activity
            .clone();
        if state.stopped.is_some() || dependencies.is_empty() || dependencies.contains(&activity) {
            return None;
        }
        state.next_classification = state.next_classification.wrapping_add(1);
        let classification = state.next_classification;
        state.activities.insert(
            activity.clone(),
            ActivityClass::Neutral {
                classification,
                dependencies,
            },
        );
        OwnerSuspension::invalidate(state);
        Some(NeutralActivity {
            owner: self.owner.clone(),
            activity,
            classification,
        })
    }

    pub(crate) fn external_activity(&self) -> ExternalActivity {
        self.owner.register_external()
    }

    pub(crate) fn neutral_externals<'a>(
        &self,
        runtime: RuntimeActivityId,
        external: impl IntoIterator<Item = &'a ExternalActivity>,
    ) -> Option<NeutralActivity> {
        let mut state = self.owner.state.lock().unwrap();
        let dependencies = external
            .into_iter()
            .map(|external| {
                (Arc::ptr_eq(&self.owner, &external.owner)
                    && state.activities.contains_key(&external.activity))
                .then(|| external.activity.clone())
            })
            .collect::<Option<Vec<_>>>()?;
        self.neutral(&mut state, runtime, dependencies)
    }

    fn delegate(&self, invocation: &EntityInvocationId) -> Option<DelegatedActivity> {
        let mut state = self.owner.state.lock().unwrap();
        let activity = state.entity_activities.get(invocation)?.clone();
        if state.stopped.is_some() || !state.external_activities.remove(&activity) {
            return None;
        }
        state
            .stores
            .get_mut(&self.store_id)?
            .delegated
            .insert(activity.clone());
        OwnerSuspension::invalidate(&mut state);
        Some(DelegatedActivity {
            store: Arc::new((self.owner.clone(), self.store_id)),
            activity,
        })
    }

    pub(crate) fn rpc_wait(
        &self,
        runtime: RuntimeActivityId,
        eligible_after: Duration,
        resume: RpcWaitResume,
    ) -> Option<SuspensionWait> {
        let activity = self
            .owner
            .state
            .lock()
            .unwrap()
            .stores
            .get(&self.store_id)?
            .activities
            .get(&runtime)?
            .activity
            .clone();
        let mut state = self.owner.state.lock().unwrap();
        if state.stopped.is_some() {
            return None;
        }
        state.next_classification = state.next_classification.wrapping_add(1);
        let classification = state.next_classification;
        let resume = match resume {
            RpcWaitResume::After {
                resume_after,
                target,
            } => {
                match target {
                    Some(target) => state.rpc_targets.insert(
                        activity.clone(),
                        RpcTarget::new(target, Some(classification)),
                    ),
                    None => state.rpc_targets.remove(&activity),
                };
                RpcResume::After(resume_after)
            }
            RpcWaitResume::With(task) => {
                state.rpc_targets.remove(&activity);
                RpcResume::With(task.shared.activity.clone())
            }
        };
        state.activities.insert(
            activity.clone(),
            ActivityClass::RpcWait {
                eligible_at: Instant::now() + eligible_after,
                resume,
                classification,
            },
        );
        OwnerSuspension::invalidate(&mut state);
        Some(SuspensionWait {
            owner: self.owner.clone(),
            activity,
            classification,
            armed: true,
        })
    }

    fn wait(&self, runtime: RuntimeActivityId, wakeup: Wakeup) -> Option<SuspensionWait> {
        let activity = self
            .owner
            .state
            .lock()
            .unwrap()
            .stores
            .get(&self.store_id)?
            .activities
            .get(&runtime)?
            .activity
            .clone();
        let classification = self.owner.classify_wait(&activity, wakeup)?;
        Some(SuspensionWait {
            owner: self.owner.clone(),
            activity,
            classification,
            armed: true,
        })
    }

    pub(crate) fn certify_root(&self, runtime: RuntimeActivityId) {
        let mut state = self.owner.state.lock().unwrap();
        if let Some(activity) = state
            .stores
            .get_mut(&self.store_id)
            .and_then(|store| store.activities.get_mut(&runtime))
        {
            activity.root = true;
            OwnerSuspension::invalidate(&mut state);
        }
    }

    /// Marks every host transfer that this Store starts until the scope drops as a relay: a pipe
    /// between ends that the guest owns, such as the transmission result of an HTTP body that a
    /// guest-owned request or response holds. Only a guest action lets a relay progress, so it
    /// does not keep the owner busy ([`Self::idle`], D8). Open the scope only around a host call
    /// whose transfers do no I/O of their own; work they wait on that does I/O keeps the owner
    /// busy through its own activity. An undemanded request-body upload after send is an
    /// exception: its transmission pipe remains a relay, so the upload does not hold invocation
    /// settlement or the owner's idle. Awaiting the transmission result keeps that upload active.
    pub fn relays(self: &Arc<Self>) -> Relays {
        self.update_store(|store| store.relaying += 1);
        Relays {
            store: self.clone(),
        }
    }

    fn update_store(&self, update: impl FnOnce(&mut StoreState)) {
        if let Some(store) = self
            .owner
            .state
            .lock()
            .unwrap()
            .stores
            .get_mut(&self.store_id)
        {
            update(store);
        }
    }

    /// Holds back automatic suspension of the owner while a committed cancel request waits for a
    /// guest block of this Store, and polls the run again, so a guest that is already blocked
    /// blocks afresh and the request can reach it. A block that an import holds does not hold
    /// suspension back.
    pub fn hold_cancel_delivery(self: &Arc<Self>) -> CancelDeliveryHold {
        let (after, waker) = {
            let mut state = self.owner.state.lock().unwrap();
            OwnerSuspension::invalidate(&mut state);
            state
                .stores
                .get_mut(&self.store_id)
                .map_or((0, None), |store| {
                    store.cancel_deliveries += 1;
                    (store.driver.blocks.last, store.driver.run_waker.take())
                })
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        CancelDeliveryHold {
            store: self.clone(),
            after,
        }
    }

    /// Marks that the root of this Store's run waits for work outside the Store's runtime, such
    /// as a spawned cursor operation or an oplog read, until the mark drops.
    pub(crate) fn root_waits_outside(self: &Arc<Self>) -> RootOutsideWait {
        self.update_root_outside_waits(|waits| waits + 1);
        RootOutsideWait {
            store: self.clone(),
        }
    }

    fn update_root_outside_waits(&self, update: impl FnOnce(usize) -> usize) {
        let recheck = {
            let mut state = self.owner.state.lock().unwrap();
            state.stores.get_mut(&self.store_id).and_then(|store| {
                let waits = update(store.driver.root_outside_waits);
                let decreased = waits < store.driver.root_outside_waits;
                store.driver.root_outside_waits = waits;
                decreased
                    .then(|| store.driver.outside_recheck.take())
                    .flatten()
            })
        };
        if let Some(recheck) = recheck {
            recheck.wake();
        }
    }

    /// Drives `future`, the run of this Store's concurrent event loop, under the owner's
    /// suspension policy.
    ///
    /// With `detect_deadlock`, a poll that blocks while the roots of the run are the only open
    /// activities of this Store traps with [`wasmtime::Trap::AsyncDeadlock`]: the root of a plain
    /// `run_concurrent` can then wait only for work that no longer exists. A root is the driver's
    /// future, or an activity certified as a root ([`Self::certify_root`]), such as the task of
    /// an export that the run spawned. It is not a deadlock
    /// while the root waits outside the Store ([`Self::root_waits_outside`]), or while another
    /// Store or an external or delegated activity of the owner is open, because their work can
    /// still wake the root. When that work ends, the run is woken and checks again.
    pub(crate) async fn drive<R>(
        self: &Arc<Self>,
        future: impl Future<Output = wasmtime::Result<R>>,
        entity: Option<&EntityInvocationId>,
        policy: Option<(ScheduleWakeup, crate::services::golem_config::SuspendConfig)>,
        detect_deadlock: bool,
    ) -> wasmtime::Result<R> {
        let _delegated = entity.and_then(|entity| self.delegate(entity));
        // The Store ran outside the event loop since the last run, so an idle block of that run
        // says nothing about this one.
        if let Some(store) = self
            .owner
            .state
            .lock()
            .unwrap()
            .stores
            .get_mut(&self.store_id)
        {
            store.driver.reached_seq = None;
            store.driver.run_start = store.driver.blocks.last;
        }
        let mut future = std::pin::pin!(future);
        let driver = std::pin::pin!(std::future::poll_fn(|cx| {
            // A poll that finds the owner idle wakes the root that waits in `idle`. Polling once
            // more at once lets the root end the run in this poll, without a round trip through
            // the scheduler between the result of an invocation and its settlement.
            let mut repolled = false;
            loop {
                {
                    let mut state = self.owner.state.lock().unwrap();
                    let Some(store) = state.stores.get_mut(&self.store_id) else {
                        return std::task::Poll::Ready(Err(wasmtime::Error::msg(
                            "runtime store was retired",
                        )));
                    };
                    store.driver.active_poll = true;
                    store.driver.outside_recheck = None;
                    store.driver.generation = store.driver.generation.wrapping_add(1);
                    store.driver.blocked_generation = None;
                    OwnerSuspension::invalidate(&mut state);
                }
                let result = future.as_mut().poll(cx);
                // Checked outside the owner state lock: `quiet` and `ended` may take locks of
                // their own.
                let waiter = self.idle_waiter.lock().unwrap().clone();
                let check = waiter.map(|wait| IdleCheck {
                    quiet: (wait.quiet)(),
                    ended: (wait.ended)(),
                });
                let mut blocked = false;
                let mut deadlocked = false;
                let mut reached_idle = false;
                {
                    let mut state = self.owner.state.lock().unwrap();
                    let mut only_root = false;
                    if let Some(store) = state.stores.get_mut(&self.store_id) {
                        store.driver.active_poll = false;
                        store.driver.run_waker = result.is_pending().then(|| cx.waker().clone());
                        if result.is_pending() && store.driver.runtime_candidate.is_some() {
                            store.driver.blocked_generation = Some(store.driver.generation);
                            let holders = store
                                .activities
                                .iter()
                                .filter(|(_, activity)| activity.holds_caller)
                                .map(|(id, _)| *id)
                                .collect();
                            store.driver.blocks.record(holders);
                            blocked = true;
                            only_root = detect_deadlock
                                && !store.activities.is_empty()
                                && store.activities.values().all(|activity| {
                                    activity.kind == RuntimeActivityKind::Root || activity.root
                                });
                            deadlocked = only_root
                                && store.driver.root_outside_waits == 0
                                && store.delegated.is_empty();
                        }
                    }
                    if blocked && let Some(check) = check {
                        let reached = check.ended
                            || (check.quiet && OwnerSuspension::is_idle(&state, self.store_id));
                        if let Some(store) = state.stores.get_mut(&self.store_id) {
                            store.driver.reached_seq = reached.then_some(store.driver.blocks.last);
                            // The end of an outside wait, of an external activity, or of work in
                            // another Store does not poll this run, so it wakes the run to check
                            // for idle again.
                            if !reached {
                                store.driver.outside_recheck = Some(cx.waker().clone());
                            }
                        }
                        reached_idle = reached;
                    }
                    deadlocked = deadlocked
                        && state.external_activities.is_empty()
                        && state.stores.iter().all(|(store_id, store)| {
                            *store_id == self.store_id
                                || (store.activities.is_empty() && store.delegated.is_empty())
                        });
                    // Only work outside this Store's runtime can still wake the root. Its end does
                    // not wake the root, so it wakes this run to check again.
                    if only_root
                        && !deadlocked
                        && let Some(store) = state.stores.get_mut(&self.store_id)
                    {
                        store.driver.outside_recheck = Some(cx.waker().clone());
                    }
                }
                if deadlocked {
                    return std::task::Poll::Ready(Err(wasmtime::Trap::AsyncDeadlock.into()));
                }
                // A probe waker can re-enter the owner state lock.
                if blocked {
                    self.guest_blocked.notify_waiters();
                }
                if reached_idle {
                    self.idle_reached.notify_waiters();
                }
                if reached_idle && result.is_pending() && !repolled {
                    repolled = true;
                    continue;
                }
                return result;
            }
        }));

        // Keep policy in the same task as the Wasmtime driver: dropping this future drops both.
        let Some((schedule_wakeup, config)) = policy else {
            return driver.await;
        };
        let policy = async {
            let start = tokio::time::Instant::now() + config.wait_suspend_grace;
            let mut due = Some(self.suspension_checks.lock().unwrap().first(start));
            loop {
                let check = due.take().unwrap_or_else(|| {
                    tokio::time::Instant::now() + config.wait_suspend_check_interval
                });
                self.suspension_checks.lock().unwrap().next = Some(check);
                tokio::time::sleep_until(check).await;
                if check < start {
                    due = Some(start);
                }
                let Some(attempt) = self.owner.prepare(Instant::now(), config.suspend_after) else {
                    continue;
                };
                if self.suspension_is_held().await {
                    continue;
                }
                let turn = self.suspension_turn().await;
                // Each eligible RPC wait registers with its target before the owner suspends, so
                // that the target's wake, not a poll, resumes the owner; the attempt is then
                // prepared again with the registrations' outcome.
                let attempt = match self
                    .owner
                    .register_waits(Instant::now(), RPC_WAITER_REGISTRATION_TIMEOUT)
                    .await
                {
                    Registrations::None => attempt,
                    Registrations::Finished => continue,
                    Registrations::Ran => {
                        let Some(attempt) =
                            self.owner.prepare(Instant::now(), config.suspend_after)
                        else {
                            continue;
                        };
                        // The guest can have gone on to another wait during the registration.
                        if self.suspension_is_held().await {
                            continue;
                        }
                        attempt
                    }
                };
                if let Wakeup::At(deadline) = attempt.wakeup {
                    let when = jiff::Timestamp::now()
                        + jiff::SignedDuration::try_from(
                            deadline.saturating_duration_since(Instant::now()),
                        )?;
                    schedule_wakeup(when).await?;
                }
                if self
                    .owner
                    .commit(&attempt, Instant::now(), config.suspend_after)
                {
                    return Ok::<SuspensionTurn, anyhow::Error>(turn);
                }
            }
        };
        enum Completion<R> {
            Driver(wasmtime::Result<R>),
            Policy(anyhow::Result<SuspensionTurn>),
        }
        // Separate wake registration prevents scheduler persistence from spuriously polling
        // the driver and invalidating the very blocked evidence being persisted.
        let mut tasks = FuturesUnordered::new();
        tasks.push(Either::Left(driver.map(Completion::Driver)));
        tasks.push(Either::Right(policy.map(Completion::Policy)));
        // The owner stops now, and this run still has to end with that.
        let mut _committed = None;
        while let Some(completion) = tasks.next().await {
            match completion {
                Completion::Driver(result) => return result,
                Completion::Policy(result) => {
                    _committed = Some(result.map_err(wasmtime::Error::from_anyhow)?);
                }
            }
        }
        unreachable!("driver completion returns from the loop")
    }
}

/// Held while the root of a Store's run waits for work outside the Store's runtime; see
/// [`RuntimeStore::root_waits_outside`].
pub(crate) struct RootOutsideWait {
    store: Arc<RuntimeStore>,
}

impl RootOutsideWait {
    /// Lifts the mark while the returned value is held, when the root waits only for work of
    /// the owner's runtime again.
    pub(crate) fn parked(&self) -> RootParked<'_> {
        self.store.update_root_outside_waits(|waits| waits - 1);
        RootParked { wait: self }
    }
}

impl Drop for RootOutsideWait {
    fn drop(&mut self) {
        self.store.update_root_outside_waits(|waits| waits - 1);
    }
}

/// See [`RuntimeStore::hold_cancel_delivery`].
pub struct CancelDeliveryHold {
    store: Arc<RuntimeStore>,
    /// The last blocked poll before the hold woke the run.
    after: u64,
}

impl CancelDeliveryHold {
    /// Completes at the first blocked poll after the hold woke the run that no import holds, and
    /// consumes its edge. A block published before the hold does not release it: the guest may
    /// have entered a synchronous import since, and cannot receive the request there.
    ///
    /// When another input took the newest free block, the guest may not run again on its own:
    /// a cancel delivery gives it nothing to run. The hold then polls the run again, so the guest
    /// blocks afresh.
    pub async fn guest_block(&mut self) {
        loop {
            let notified = self.store.guest_blocked.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (retired, waker) = {
                let mut state = self.store.owner.state.lock().unwrap();
                match state.stores.get_mut(&self.store.store_id) {
                    None => (true, None),
                    Some(store) => {
                        // A block of a run that ended does not deliver: the request must reach
                        // the guest in a run that polls the delivery.
                        let after = self.after.max(store.driver.run_start);
                        let blocks = &mut store.driver.blocks;
                        if blocks.consume(after, GuestBlockWaiter::Input) {
                            return;
                        }
                        if blocks.last_free > after {
                            self.after = blocks.last;
                            (false, store.driver.run_waker.take())
                        } else {
                            (false, None)
                        }
                    }
                }
            };
            if retired {
                // A retired Store has no guest left to deliver to.
                return std::future::pending().await;
            }
            if let Some(waker) = waker {
                waker.wake();
            }
            notified.await;
        }
    }
}

impl Drop for CancelDeliveryHold {
    fn drop(&mut self) {
        let mut state = self.store.owner.state.lock().unwrap();
        OwnerSuspension::invalidate(&mut state);
        if let Some(store) = state.stores.get_mut(&self.store.store_id) {
            store.cancel_deliveries -= 1;
        }
    }
}

/// See [`RuntimeStore::relays`].
pub struct Relays {
    store: Arc<RuntimeStore>,
}

impl Drop for Relays {
    fn drop(&mut self) {
        self.store.update_store(|store| store.relaying -= 1);
    }
}

/// See [`RootOutsideWait::parked`].
pub(crate) struct RootParked<'a> {
    wait: &'a RootOutsideWait,
}

impl Drop for RootParked<'_> {
    fn drop(&mut self) {
        self.wait.store.update_root_outside_waits(|waits| waits + 1);
    }
}

struct DelegatedActivity {
    store: Arc<(Arc<OwnerSuspension>, u64)>,
    activity: ActivityId,
}

impl Drop for DelegatedActivity {
    fn drop(&mut self) {
        let (owner, store_id) = &*self.store;
        let rechecks = {
            let mut state = owner.state.lock().unwrap();
            if let Some(store) = state.stores.get_mut(store_id) {
                store.delegated.remove(&self.activity);
            }
            if state.activities.contains_key(&self.activity) {
                state.external_activities.insert(self.activity.clone());
                state
                    .activities
                    .insert(self.activity.clone(), ActivityClass::Unknown);
            }
            OwnerSuspension::invalidate(&mut state);
            OwnerSuspension::take_outside_rechecks(&mut state)
        };
        rechecks.into_iter().for_each(std::task::Waker::wake);
    }
}

impl Drop for RuntimeStore {
    fn drop(&mut self) {
        let rechecks = {
            let mut state = self.owner.state.lock().unwrap();
            match state.stores.remove(&self.store_id) {
                Some(store) => {
                    for activity in store.activities.values() {
                        state.activities.remove(&activity.activity);
                    }
                    OwnerSuspension::invalidate(&mut state);
                    OwnerSuspension::take_outside_rechecks(&mut state)
                }
                None => Vec::new(),
            }
        };
        rechecks.into_iter().for_each(std::task::Waker::wake);
    }
}

pub(crate) struct SuspensionWait {
    owner: Arc<OwnerSuspension>,
    activity: ActivityId,
    classification: u64,
    armed: bool,
}

impl SuspensionWait {
    fn ready(&mut self) -> bool {
        self.armed = false;
        self.owner.revoke_wait(&self.activity, self.classification)
    }

    async fn stopped(&self) -> golem_common::model::Timestamp {
        self.owner.stopped().await.suspend_at
    }

    pub(crate) async fn wait(
        mut self,
        ready: impl Future<Output = ()>,
        interrupt: impl Future<Output = InterruptKind>,
    ) -> Result<(), InterruptKind> {
        tokio::select! {
            biased;
            kind = interrupt => {
                self.ready();
                Err(kind)
            },
            suspend_at = self.stopped() => Err(InterruptKind::Suspend(suspend_at)),
            _ = ready => {
                if self.ready() {
                    Ok(())
                } else {
                    Err(InterruptKind::Suspend(self.stopped().await))
                }
            },
        }
    }

    pub(crate) async fn wait_result<T>(
        mut self,
        ready: impl Future<Output = T>,
        interrupt: impl Future<Output = InterruptKind>,
    ) -> Result<T, InterruptKind> {
        tokio::select! {
            biased;
            kind = interrupt => {
                self.ready();
                Err(kind)
            },
            suspend_at = self.stopped() => Err(InterruptKind::Suspend(suspend_at)),
            value = ready => {
                if self.ready() {
                    Ok(value)
                } else {
                    Err(InterruptKind::Suspend(self.stopped().await))
                }
            },
        }
    }
}

impl Drop for SuspensionWait {
    fn drop(&mut self) {
        if self.armed {
            self.owner.revoke_wait(&self.activity, self.classification);
        }
    }
}

impl RuntimeObserver for RuntimeStore {
    fn observe(&self, event: RuntimeObservation) {
        match &event {
            RuntimeObservation::ActivityStarted {
                activity,
                kind: RuntimeActivityKind::Import,
            } => {
                self.guest_imports.import_started(*activity);
                self.attribution.import_started(*activity);
            }
            RuntimeObservation::ActivityStarted {
                activity,
                kind: RuntimeActivityKind::Root,
            } => self.guest_imports.driver_started(*activity),
            RuntimeObservation::ActivityFinished { activity } => {
                self.guest_imports.activity_finished(*activity);
                self.attribution.activity_finished(*activity);
            }
            _ => {}
        }
        let mut state = self.owner.state.lock().unwrap();
        match event {
            RuntimeObservation::ActivityStarted { activity, kind } => {
                state.next_id = state.next_id.wrapping_add(1);
                let id = ActivityId(state.next_id);
                state.activities.insert(id.clone(), ActivityClass::Unknown);
                let Some(store) = state.stores.get_mut(&self.store_id) else {
                    return;
                };
                if let Some(old) = store.activities.insert(
                    activity,
                    RuntimeActivity {
                        activity: id,
                        kind,
                        root: false,
                        relay: kind == RuntimeActivityKind::Transfer && store.relaying > 0,
                        holds_caller: false,
                    },
                ) {
                    state.activities.remove(&old.activity);
                    OwnerSuspension::invalidate(&mut state);
                    let rechecks = OwnerSuspension::take_outside_rechecks(&mut state);
                    drop(state);
                    rechecks.into_iter().for_each(std::task::Waker::wake);
                    return;
                }
                OwnerSuspension::invalidate(&mut state);
            }
            RuntimeObservation::ActivityFinished { activity } => {
                let removed = state
                    .stores
                    .get_mut(&self.store_id)
                    .and_then(|store| store.activities.remove(&activity));
                if let Some(activity) = removed {
                    state.activities.remove(&activity.activity);
                    OwnerSuspension::invalidate(&mut state);
                    let rechecks = OwnerSuspension::take_outside_rechecks(&mut state);
                    drop(state);
                    rechecks.into_iter().for_each(std::task::Waker::wake);
                }
            }
            RuntimeObservation::ImportHoldsCaller { activity } => {
                if let Some(activity) = state
                    .stores
                    .get_mut(&self.store_id)
                    .and_then(|store| store.activities.get_mut(&activity))
                {
                    activity.holds_caller = true;
                }
            }
            RuntimeObservation::DriverBlocked { run, generation } => {
                let Some(store) = state.stores.get_mut(&self.store_id) else {
                    return;
                };
                let driver = &mut store.driver;
                if driver.runtime_run == Some(run)
                    && !driver.runtime_run_retired
                    && generation >= driver.runtime_watermark
                    && driver.active_poll
                {
                    driver.runtime_candidate = Some(generation);
                }
            }
            RuntimeObservation::DriverInvalidated {
                run,
                generation,
                reason,
            } => {
                let mut invalidated = false;
                {
                    let Some(store) = state.stores.get_mut(&self.store_id) else {
                        return;
                    };
                    let driver = &mut store.driver;
                    if driver.runtime_run.is_some_and(|current| {
                        run < current || (run == current && driver.runtime_run_retired)
                    }) {
                        return;
                    }
                    if reason == RuntimeInvalidation::Poll && driver.runtime_run != Some(run) {
                        driver.runtime_run = Some(run);
                        driver.runtime_run_retired = false;
                        driver.runtime_watermark = 0;
                    }
                    if driver.runtime_run != Some(run) {
                        return;
                    }
                    if generation > driver.runtime_watermark {
                        driver.runtime_watermark = generation;
                        driver.runtime_candidate = None;
                        driver.blocked_generation = None;
                        invalidated = true;
                    }
                    if reason == RuntimeInvalidation::DriverDrop {
                        driver.runtime_run_retired = true;
                    }
                }
                if invalidated {
                    OwnerSuspension::invalidate(&mut state);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
