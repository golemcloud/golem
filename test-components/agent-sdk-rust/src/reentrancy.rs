//! Call trees that come back to an agent they already passed. `SerialHop` is serial and
//! `SharedHop` is not; both route a call along a path of hops and report how it ended as a value,
//! so a refused call reads as `err:reentrant-call` instead of a trap.

use golem_rust::agentic::spawn_local;
use golem_rust::golem_agentic::golem::agent::invocation_context;
use golem_rust::{
    FromSchema, FromWire, GolemReflectError, IntoSchema, IntoWire, PromiseId, ScheduledTime,
    WireSchema, agent_client, agent_definition, agent_implementation, await_promise,
    create_promise, read_only,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// One agent on a routed call's path, and what it does when the call reaches it.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Clone)]
pub struct Hop {
    pub name: String,
    /// Whether the hop is a `SharedHop` rather than a `SerialHop`.
    pub shared: bool,
    /// Waited for before the hop forwards the call.
    pub before: Option<PromiseId>,
    /// Waited for after the hop forwarded the call, before it reads the forwarded result.
    pub after: Option<PromiseId>,
    /// Forward with an awaited call rather than a trigger whose handle is awaited.
    pub awaited: bool,
    /// Forward with a trigger and return at once, without reading the forwarded result.
    pub detach: bool,
}

#[agent_definition(serial = true)]
pub trait SerialHop {
    fn new(name: String) -> Self;

    async fn create_release(&self) -> PromiseId;

    /// Waits for `before`, then returns and leaves a task that waits for the cancel request of
    /// this invocation, and also for the promise `beside` when it is set. The task records
    /// `cancelled` or `released` as an outcome.
    async fn leave_cancel_watcher(
        &self,
        before: Option<PromiseId>,
        beside: Option<PromiseId>,
    ) -> String;

    /// Waits for `before`, forwards the call to `path[0]` (or, with an empty path, adds `amount`),
    /// waits for `after`, and returns the outcome: `ok:<total>` from the hop that added, or
    /// `err:<rpc-error>` from the first refused call.
    async fn route(
        &self,
        before: Option<PromiseId>,
        path: Vec<Hop>,
        amount: u64,
        after: Option<PromiseId>,
    ) -> String;

    /// Schedules `route` on this agent `secs` seconds from now and awaits its handle.
    async fn schedule_self_then_await(&self, secs: u64) -> String;

    /// Triggers `chain(n - 1)` on this agent without awaiting it while `n > 0`, then adds 1.
    async fn chain(&self, n: u64) -> u64;

    /// Routes a call of `amount` 1 along `first` and one along `second` at the same time, and
    /// returns both outcomes in that order.
    async fn fan_out(&self, first: Vec<Hop>, second: Vec<Hop>) -> Vec<String>;

    /// Routes a call of `amount` 1 along `path` from background work that outlives this
    /// invocation's result, and records its outcome in `outcomes`.
    fn route_in_background(&self, path: Vec<Hop>) -> String;

    /// Schedules `route` of `amount` on the hop `target` `secs` seconds from now, and returns
    /// at once.
    async fn schedule_route_on(&self, target: Hop, amount: u64, secs: u64) -> String;

    /// Calls `CallbackOnCreate(name, <this agent>)`, whose constructor calls back into this
    /// agent, and returns the outcome of that call back.
    async fn create_callback(&self, name: String) -> String;

    /// Waits for `before`, then awaits `peek_on(<this agent>)` on the `SharedHop` named `via` and
    /// returns its outcome.
    async fn peek_via(&self, via: String, before: Option<PromiseId>) -> String;

    fn total(&self) -> u64;

    /// The total, as a read-only method whose result the executor may cache.
    #[read_only]
    fn peek(&self) -> u64;

    /// The outcomes `route` returned, in order.
    fn outcomes(&self) -> Vec<String>;
}

/// A method-only client of `SerialHop`, whose awaited calls return RPC errors instead of
/// trapping.
#[agent_client]
pub trait SerialHopPeeker {
    fn peek(&self) -> u64;
}

/// A method-only client of both hop agents, whose awaited calls return RPC errors instead of
/// trapping.
#[agent_client]
pub trait HopRouter {
    fn route(
        &self,
        before: Option<PromiseId>,
        path: Vec<Hop>,
        amount: u64,
        after: Option<PromiseId>,
    ) -> String;
}

#[agent_definition(serial = false)]
pub trait SharedHop {
    fn new(name: String) -> Self;

    async fn create_release(&self) -> PromiseId;

    /// Waits for `before`, then returns and leaves a task that waits for the cancel request of
    /// this invocation, and also for the promise `beside` when it is set. The task records
    /// `cancelled` or `released` as an outcome.
    async fn leave_cancel_watcher(
        &self,
        before: Option<PromiseId>,
        beside: Option<PromiseId>,
    ) -> String;

    /// See `SerialHop::route`.
    async fn route(
        &self,
        before: Option<PromiseId>,
        path: Vec<Hop>,
        amount: u64,
        after: Option<PromiseId>,
    ) -> String;

    /// See `SerialHop::schedule_self_then_await`.
    async fn schedule_self_then_await(&self, secs: u64) -> String;

    /// See `SerialHop::chain`.
    async fn chain(&self, n: u64) -> u64;

    /// Routes a call of `amount` 1 along `path` from background work that outlives this
    /// invocation's result, and records its outcome in `outcomes`.
    fn route_in_background(&self, path: Vec<Hop>) -> String;

    /// Schedules `route` of `amount` on the hop `target` `secs` seconds from now, and returns
    /// at once.
    async fn schedule_route_on(&self, target: Hop, amount: u64, secs: u64) -> String;

    /// Calls `CallbackOnCreate(name, <this agent>)`, whose constructor calls back into this
    /// agent, and returns the outcome of that call back.
    async fn create_callback(&self, name: String) -> String;

    /// Leaves background work that waits on in-guest state until `wake_and_wait`. Once woken, it
    /// routes a call of `amount` 1 along `path` and records its outcome in `outcomes`.
    fn route_when_woken(&self, path: Vec<Hop>) -> String;

    /// Leaves background work that waits on in-guest state until `wake_and_wait`, and routes a
    /// call of `amount` 1 along each of `paths`. Once woken, the work waits for `release`.
    async fn wait_when_woken(&self, release: PromiseId, paths: Vec<Vec<Hop>>) -> Vec<String>;

    /// Like `wait_when_woken`, but the woken work leaves a task that waits only for the cancel
    /// request of this invocation, and ends.
    async fn watch_cancel_when_woken(&self, paths: Vec<Vec<Hop>>) -> Vec<String>;

    /// Waits for `before`, wakes the background work, and waits on in-guest state until it ended.
    async fn wake_and_wait(&self, before: Option<PromiseId>) -> String;

    /// Awaits `peek` on the `SerialHop` named `target` and returns `ok:<total>`, or
    /// `err:<rpc-error>` when the call is refused.
    async fn peek_on(&self, target: String) -> String;

    fn total(&self) -> u64;

    fn outcomes(&self) -> Vec<String>;
}

/// The state and behaviour both hop agents share.
struct HopState {
    name: String,
    shared: bool,
    total: Cell<u64>,
    outcomes: Rc<RefCell<Vec<String>>>,
    parked: RefCell<Vec<ParkedWork>>,
}

/// Background work that waits on in-guest state.
struct ParkedWork {
    wake: futures::channel::oneshot::Sender<()>,
    ended: futures::channel::oneshot::Receiver<()>,
}

fn outcome_of(error: &GolemReflectError) -> String {
    match error {
        GolemReflectError::ReentrantCall(_) => "err:reentrant-call".to_string(),
        GolemReflectError::RemoteInternalError(_) => "err:remote-internal-error".to_string(),
        other => format!("err:{other}"),
    }
}

async fn wait_for(release: &Option<PromiseId>) {
    if let Some(release) = release {
        await_promise(release).await;
    }
}

fn in_secs(secs: u64) -> ScheduledTime {
    let now = golem_rust::wasip3::clocks::system_clock::now();
    ScheduledTime {
        seconds: now.seconds + secs as i64,
        nanoseconds: now.nanoseconds,
    }
}

impl HopState {
    fn new(name: String, shared: bool) -> Self {
        Self {
            name,
            shared,
            total: Cell::new(0),
            outcomes: Rc::new(RefCell::new(Vec::new())),
            parked: RefCell::default(),
        }
    }

    /// Spawns `work`, which starts when `wake_and_wait` wakes it.
    fn park(&self, work: impl Future<Output = ()> + 'static) {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        let (end, ended) = futures::channel::oneshot::channel::<()>();
        self.parked.borrow_mut().push(ParkedWork { wake, ended });
        spawn_local(async move {
            let _ = woken.await;
            work.await;
            let _ = end.send(());
        });
    }

    async fn wake_and_wait(&self, before: Option<PromiseId>) -> String {
        wait_for(&before).await;
        for work in self.parked.take() {
            let _ = work.wake.send(());
            let _ = work.ended.await;
        }
        "woken work ended".to_string()
    }

    async fn leave_cancel_watcher(
        &self,
        before: Option<PromiseId>,
        beside: Option<PromiseId>,
    ) -> String {
        wait_for(&before).await;
        let outcomes = self.outcomes.clone();
        spawn_local(async move {
            let cancelled = Box::pin(invocation_context::cancel_requested().into_future());
            let released = Box::pin(async move {
                match beside {
                    Some(release) => {
                        await_promise(&release).await;
                    }
                    None => futures::future::pending().await,
                }
            });
            let outcome = match futures::future::select(cancelled, released).await {
                futures::future::Either::Left(_) => "cancelled",
                futures::future::Either::Right(_) => "released",
            };
            outcomes.borrow_mut().push(outcome.to_string());
        });
        "returned".to_string()
    }

    fn add(&self, amount: u64) -> u64 {
        self.total.set(self.total.get() + amount);
        self.total.get()
    }

    async fn route(
        &self,
        before: Option<PromiseId>,
        mut path: Vec<Hop>,
        amount: u64,
        after: Option<PromiseId>,
    ) -> String {
        wait_for(&before).await;
        let outcome = if path.is_empty() {
            let total = self.add(amount);
            wait_for(&after).await;
            format!("ok:{total}")
        } else {
            let hop = path.remove(0);
            forward(hop, path, amount, after).await
        };
        self.outcomes.borrow_mut().push(outcome.clone());
        outcome
    }

    async fn schedule_self_then_await(&self, secs: u64) -> String {
        let hop = Hop {
            name: self.name.clone(),
            shared: self.shared,
            before: None,
            after: None,
            awaited: false,
            detach: false,
        };
        let scheduled = if hop.shared {
            SharedHopClient::upsert(hop.name.clone())
                .await
                .schedule_route(None, Vec::new(), 1, None, in_secs(secs))
                .await
        } else {
            SerialHopClient::upsert(hop.name.clone())
                .await
                .schedule_route(None, Vec::new(), 1, None, in_secs(secs))
                .await
        };
        match scheduled {
            Ok(handle) => match handle.await_result().await {
                Ok(outcome) => outcome,
                Err(error) => outcome_of(&error),
            },
            Err(error) => outcome_of(&error),
        }
    }

    async fn chain(&self, n: u64) -> u64 {
        if n > 0 {
            let triggered = if self.shared {
                SharedHopClient::upsert(self.name.clone())
                    .await
                    .trigger_chain(n - 1)
                    .await
                    .map(|_| ())
            } else {
                SerialHopClient::upsert(self.name.clone())
                    .await
                    .trigger_chain(n - 1)
                    .await
                    .map(|_| ())
            };
            if let Err(error) = triggered {
                self.outcomes.borrow_mut().push(outcome_of(&error));
            }
        }
        self.add(1)
    }

    fn route_in_background(&self, path: Vec<Hop>) -> String {
        let outcomes = self.outcomes.clone();
        spawn_local(async move {
            let outcome = route_along(path).await;
            outcomes.borrow_mut().push(outcome);
        });
        "returned".to_string()
    }

    async fn schedule_route_on(&self, target: Hop, amount: u64, secs: u64) -> String {
        let scheduled = if target.shared {
            SharedHopClient::upsert(target.name)
                .await
                .schedule_route(None, Vec::new(), amount, None, in_secs(secs))
                .await
                .map(|_| ())
        } else {
            SerialHopClient::upsert(target.name)
                .await
                .schedule_route(None, Vec::new(), amount, None, in_secs(secs))
                .await
                .map(|_| ())
        };
        match scheduled {
            Ok(()) => "scheduled".to_string(),
            Err(error) => outcome_of(&error),
        }
    }

    async fn create_callback(&self, name: String) -> String {
        CallbackOnCreateClient::upsert(name, self.name.clone(), self.shared)
            .await
            .constructor_outcome()
            .await
    }
}

async fn route_along(mut path: Vec<Hop>) -> String {
    let hop = path.remove(0);
    forward(hop, path, 1, None).await
}

/// Forwards the call to `hop`, which then routes it along `rest`, waits for `after`, and returns
/// the forwarded outcome.
async fn forward(hop: Hop, rest: Vec<Hop>, amount: u64, after: Option<PromiseId>) -> String {
    let (before_next, after_next) = (hop.before.clone(), hop.after.clone());
    if hop.awaited {
        let routed = async {
            let agent_id = if hop.shared {
                SharedHopClient::upsert(hop.name.clone())
                    .await
                    .agent_id()
                    .await?
            } else {
                SerialHopClient::upsert(hop.name.clone())
                    .await
                    .agent_id()
                    .await?
            };
            HopRouterClient::get_by_id(&agent_id)
                .await?
                .route(before_next, rest, amount, after_next)
                .await
        };
        let outcome = match routed.await {
            Ok(output) => output.value,
            Err(error) => outcome_of(&error),
        };
        wait_for(&after).await;
        return outcome;
    }
    let triggered = if hop.shared {
        SharedHopClient::upsert(hop.name.clone())
            .await
            .trigger_route(before_next, rest, amount, after_next)
            .await
    } else {
        SerialHopClient::upsert(hop.name.clone())
            .await
            .trigger_route(before_next, rest, amount, after_next)
            .await
    };
    let handle = match triggered {
        Ok(handle) => handle,
        Err(error) => {
            wait_for(&after).await;
            return outcome_of(&error);
        }
    };
    if hop.detach {
        wait_for(&after).await;
        return "triggered".to_string();
    }
    wait_for(&after).await;
    match handle.await_result().await {
        Ok(outcome) => outcome,
        Err(error) => outcome_of(&error),
    }
}

struct SerialHopImpl(HopState);

#[agent_implementation]
impl SerialHop for SerialHopImpl {
    fn new(name: String) -> Self {
        Self(HopState::new(name, false))
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn leave_cancel_watcher(
        &self,
        before: Option<PromiseId>,
        beside: Option<PromiseId>,
    ) -> String {
        self.0.leave_cancel_watcher(before, beside).await
    }

    async fn route(
        &self,
        before: Option<PromiseId>,
        path: Vec<Hop>,
        amount: u64,
        after: Option<PromiseId>,
    ) -> String {
        self.0.route(before, path, amount, after).await
    }

    async fn schedule_self_then_await(&self, secs: u64) -> String {
        self.0.schedule_self_then_await(secs).await
    }

    async fn chain(&self, n: u64) -> u64 {
        self.0.chain(n).await
    }

    fn route_in_background(&self, path: Vec<Hop>) -> String {
        self.0.route_in_background(path)
    }

    async fn schedule_route_on(&self, target: Hop, amount: u64, secs: u64) -> String {
        self.0.schedule_route_on(target, amount, secs).await
    }

    async fn create_callback(&self, name: String) -> String {
        self.0.create_callback(name).await
    }

    async fn fan_out(&self, first: Vec<Hop>, second: Vec<Hop>) -> Vec<String> {
        let (first, second) = futures::join!(route_along(first), route_along(second));
        vec![first, second]
    }

    async fn peek_via(&self, via: String, before: Option<PromiseId>) -> String {
        wait_for(&before).await;
        SharedHopClient::upsert(via)
            .await
            .peek_on(self.0.name.clone())
            .await
    }

    fn total(&self) -> u64 {
        self.0.total.get()
    }

    fn peek(&self) -> u64 {
        self.0.total.get()
    }

    fn outcomes(&self) -> Vec<String> {
        self.0.outcomes.borrow().clone()
    }
}

struct SharedHopImpl(HopState);

#[agent_implementation]
impl SharedHop for SharedHopImpl {
    fn new(name: String) -> Self {
        Self(HopState::new(name, true))
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn leave_cancel_watcher(
        &self,
        before: Option<PromiseId>,
        beside: Option<PromiseId>,
    ) -> String {
        self.0.leave_cancel_watcher(before, beside).await
    }

    async fn route(
        &self,
        before: Option<PromiseId>,
        path: Vec<Hop>,
        amount: u64,
        after: Option<PromiseId>,
    ) -> String {
        self.0.route(before, path, amount, after).await
    }

    async fn schedule_self_then_await(&self, secs: u64) -> String {
        self.0.schedule_self_then_await(secs).await
    }

    async fn chain(&self, n: u64) -> u64 {
        self.0.chain(n).await
    }

    fn route_in_background(&self, path: Vec<Hop>) -> String {
        self.0.route_in_background(path)
    }

    async fn schedule_route_on(&self, target: Hop, amount: u64, secs: u64) -> String {
        self.0.schedule_route_on(target, amount, secs).await
    }

    async fn create_callback(&self, name: String) -> String {
        self.0.create_callback(name).await
    }

    fn route_when_woken(&self, path: Vec<Hop>) -> String {
        let outcomes = self.0.outcomes.clone();
        self.0.park(async move {
            let outcome = route_along(path).await;
            outcomes.borrow_mut().push(outcome);
        });
        "returned".to_string()
    }

    async fn wait_when_woken(&self, release: PromiseId, paths: Vec<Vec<Hop>>) -> Vec<String> {
        self.0.park(async move {
            await_promise(&release).await;
        });
        let mut outcomes = Vec::new();
        for path in paths {
            outcomes.push(route_along(path).await);
        }
        outcomes
    }

    async fn watch_cancel_when_woken(&self, paths: Vec<Vec<Hop>>) -> Vec<String> {
        self.0.park(async move {
            let mut cancel = Box::pin(invocation_context::cancel_requested().into_future());
            let pending = futures::poll!(&mut cancel).is_pending();
            assert!(pending, "no cancel request arrives");
            spawn_local(async move {
                cancel.await;
            });
        });
        let mut outcomes = Vec::new();
        for path in paths {
            outcomes.push(route_along(path).await);
        }
        outcomes
    }

    async fn wake_and_wait(&self, before: Option<PromiseId>) -> String {
        self.0.wake_and_wait(before).await
    }

    async fn peek_on(&self, target: String) -> String {
        let peeked = async {
            let agent_id = SerialHopClient::upsert(target).await.agent_id().await?;
            SerialHopPeekerClient::get_by_id(&agent_id)
                .await?
                .peek()
                .await
        };
        match peeked.await {
            Ok(output) => format!("ok:{}", output.value),
            Err(error) => outcome_of(&error),
        }
    }

    fn total(&self) -> u64 {
        self.0.total.get()
    }

    fn outcomes(&self) -> Vec<String> {
        self.0.outcomes.borrow().clone()
    }
}

/// Calls `total` on the hop that created it from its constructor, and keeps the outcome.
#[agent_definition(serial = true)]
pub trait CallbackOnCreate {
    async fn new(name: String, back: String, back_shared: bool) -> Self;

    fn constructor_outcome(&self) -> String;
}

struct CallbackOnCreateImpl {
    outcome: String,
}

async fn awaited_total(
    triggered: Result<golem_rust::Invocation<u64>, GolemReflectError>,
) -> String {
    match triggered {
        Ok(handle) => match handle.await_result().await {
            Ok(total) => format!("ok:{total}"),
            Err(error) => outcome_of(&error),
        },
        Err(error) => outcome_of(&error),
    }
}

#[agent_implementation]
impl CallbackOnCreate for CallbackOnCreateImpl {
    async fn new(_name: String, back: String, back_shared: bool) -> Self {
        let triggered = if back_shared {
            SharedHopClient::upsert(back).await.trigger_total().await
        } else {
            SerialHopClient::upsert(back).await.trigger_total().await
        };
        Self {
            outcome: awaited_total(triggered).await,
        }
    }

    fn constructor_outcome(&self) -> String {
        self.outcome.clone()
    }
}

/// An agent that is not serial and calls itself from its constructor: with `schedule`, it
/// schedules `bump` a second later; otherwise it triggers `bump` and awaits it.
#[agent_definition(serial = false)]
pub trait SelfCallingConstructor {
    async fn new(name: String, schedule: bool) -> Self;

    fn bump(&self) -> u64;

    fn bumps(&self) -> u64;

    fn constructor_outcome(&self) -> String;
}

struct SelfCallingConstructorImpl {
    bumps: Cell<u64>,
    outcome: String,
}

#[agent_implementation]
impl SelfCallingConstructor for SelfCallingConstructorImpl {
    async fn new(name: String, schedule: bool) -> Self {
        let _ = name;
        let this = SelfCallingConstructorClient::bind_self()
            .await
            .expect("bind the constructing agent");
        let outcome = if schedule {
            match this.schedule_bump(in_secs(1)).await {
                Ok(_) => "scheduled".to_string(),
                Err(error) => outcome_of(&error),
            }
        } else {
            awaited_total(this.trigger_bump().await).await
        };
        Self {
            bumps: Cell::new(0),
            outcome,
        }
    }

    fn bump(&self) -> u64 {
        self.bumps.set(self.bumps.get() + 1);
        self.bumps.get()
    }

    fn bumps(&self) -> u64 {
        self.bumps.get()
    }

    fn constructor_outcome(&self) -> String {
        self.outcome.clone()
    }
}
