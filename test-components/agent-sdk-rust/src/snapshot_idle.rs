use golem_rust::agentic::{Cancelled, InvocationContext, SnapshotRestoreContext, spawn_local};
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// An agent with `serial = false` and snapshots. Its snapshot holds the amounts added, and neither
/// its parked tasks nor the note that `leave_note` leaves.
#[agent_definition(snapshotting = "enabled", serial = false)]
pub trait SnapshotTally {
    fn new(name: String) -> Self;

    /// Creates a promise that the other methods can wait for.
    async fn create_release(&self) -> PromiseId;

    /// Waits for `release` when it is given, then adds `amount`.
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64;

    /// Returns at once. Its background work waits for `release`, then adds `amount`.
    async fn add_in_background(&self, release: PromiseId, amount: u64);

    /// Adds `amount` once `release` completes, or fails when the invocation is asked to cancel
    /// first.
    async fn add_unless_cancelled(
        &self,
        ctx: InvocationContext,
        release: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled>;

    /// Returns at once. Its background work waits for the request to cancel this invocation, then
    /// adds `amount`.
    async fn add_in_background_when_cancelled(&self, ctx: InvocationContext, amount: u64);

    /// Returns at once. Its background work sleeps for `millis` milliseconds, again and again.
    async fn start_interval(&self, millis: u64);

    /// Returns at once. Its background work waits on in-guest state for `wake_waiters`, then
    /// creates a promise and commits the oplog.
    async fn leave_waiter(&self);

    /// Returns at once. Its background work waits on in-guest state for `wake_waiters`, then for
    /// `release`, and then adds `amount`.
    async fn add_after_wake(&self, release: PromiseId, amount: u64);

    /// Wakes the work that `leave_waiter` and `add_after_wake` left.
    async fn wake_waiters(&self);

    /// Leaves a note that `create_promise_for_note` finds.
    fn leave_note(&self);

    /// Creates a promise when it finds a note.
    async fn create_promise_for_note(&self);

    /// The amounts added, in the order they were added.
    fn additions(&self) -> Vec<u64>;
}

struct SnapshotTallyImpl {
    additions: Rc<RefCell<Vec<u64>>>,
    waiters: RefCell<Vec<futures::channel::oneshot::Sender<()>>>,
    note: Cell<bool>,
}

impl SnapshotTallyImpl {
    fn with_additions(additions: Vec<u64>) -> Self {
        Self {
            additions: Rc::new(RefCell::new(additions)),
            waiters: RefCell::default(),
            note: Cell::new(false),
        }
    }

    fn add(additions: &RefCell<Vec<u64>>, amount: u64) -> u64 {
        additions.borrow_mut().push(amount);
        additions.borrow().iter().sum()
    }
}

#[agent_implementation]
impl SnapshotTally for SnapshotTallyImpl {
    fn new(_name: String) -> Self {
        Self::with_additions(Vec::new())
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.additions, amount)
    }

    async fn add_in_background(&self, release: PromiseId, amount: u64) {
        let additions = self.additions.clone();
        spawn_local(async move {
            await_promise(&release).await;
            Self::add(&additions, amount);
        });
    }

    async fn add_unless_cancelled(
        &self,
        ctx: InvocationContext,
        release: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled> {
        let signal = ctx.signal();
        let mut cancelled = std::pin::pin!(signal.cancelled());
        let mut released = std::pin::pin!(await_promise(&release));
        std::future::poll_fn(|cx| {
            if let std::task::Poll::Ready(cancelled) = cancelled.as_mut().poll(cx) {
                return std::task::Poll::Ready(Err(cancelled));
            }
            released.as_mut().poll(cx).map(|_| Ok(()))
        })
        .await?;
        Ok(Self::add(&self.additions, amount))
    }

    async fn add_in_background_when_cancelled(&self, ctx: InvocationContext, amount: u64) {
        let additions = self.additions.clone();
        let signal = ctx.signal();
        spawn_local(async move {
            signal.cancelled().await;
            Self::add(&additions, amount);
        });
    }

    async fn start_interval(&self, millis: u64) {
        spawn_local(async move {
            loop {
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                    millis.saturating_mul(1_000_000),
                )
                .await;
            }
        });
    }

    async fn leave_waiter(&self) {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        spawn_local(async move {
            if woken.await.is_ok() {
                create_promise().await;
                // Nothing else commits the entries of the promise while the agent stays idle.
                golem_rust::oplog_commit(1).await;
            }
        });
    }

    async fn add_after_wake(&self, release: PromiseId, amount: u64) {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let additions = self.additions.clone();
        spawn_local(async move {
            if woken.await.is_ok() {
                await_promise(&release).await;
                Self::add(&additions, amount);
            }
        });
    }

    async fn wake_waiters(&self) {
        for waiter in std::mem::take(&mut *self.waiters.borrow_mut()) {
            let _ = waiter.send(());
        }
    }

    fn leave_note(&self) {
        self.note.set(true);
    }

    async fn create_promise_for_note(&self) {
        if self.note.get() {
            create_promise().await;
        }
    }

    fn additions(&self) -> Vec<u64> {
        self.additions.borrow().clone()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(self
            .additions
            .borrow()
            .iter()
            .flat_map(|amount| amount.to_be_bytes())
            .collect())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: SnapshotRestoreContext,
    ) -> Result<Self, String> {
        bytes
            .chunks(8)
            .map(|chunk| {
                chunk
                    .try_into()
                    .map(u64::from_be_bytes)
                    .map_err(|_| "invalid snapshot".to_string())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Self::with_additions)
    }
}
