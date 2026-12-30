use futures::FutureExt;
use golem_rust::agentic::spawn_local;
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise, read_only,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Counts the amounts other agents add, so tests count effects instead of echoes.
#[agent_definition(serial = true)]
pub trait Tally {
    fn new(name: String) -> Self;

    /// Creates a promise that `add_when_released` can wait for.
    async fn create_release(&self) -> PromiseId;

    /// Waits for `release` when it is given, then adds `amount` and returns the new total.
    async fn add_when_released(&mut self, release: Option<PromiseId>, amount: u64) -> u64;

    fn total(&self) -> u64;
}

struct TallyImpl {
    total: u64,
}

#[agent_implementation]
impl Tally for TallyImpl {
    fn new(_name: String) -> Self {
        Self { total: 0 }
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn add_when_released(&mut self, release: Option<PromiseId>, amount: u64) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        self.total += amount;
        self.total
    }

    fn total(&self) -> u64 {
        self.total
    }
}

/// Methods whose background work outlives their result.
#[agent_definition(serial = true)]
pub trait BackgroundWork {
    fn new(name: String) -> Self;

    /// Creates a promise that background work can wait for.
    async fn create_release(&self) -> PromiseId;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then adds `amount` on the tally agent named `tally` (which first waits for
    /// `tally_release` when it is given), then counts one completed background run.
    async fn add_after_release(
        &self,
        release: PromiseId,
        tally: String,
        tally_release: Option<PromiseId>,
        amount: u64,
    ) -> String;

    /// Waits for `release` in the method itself, then adds `amount` on the tally agent named
    /// `tally` and returns the new total.
    async fn add_before_return(&self, release: PromiseId, tally: String, amount: u64) -> u64;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then sends a POST request to `url` and reads its response, then adds `amount` on the tally
    /// agent named `tally`, then counts one completed background run.
    async fn add_after_http(
        &self,
        release: PromiseId,
        url: String,
        tally: String,
        amount: u64,
    ) -> String;

    /// Spawns background work and returns at once. The background work waits for a timer of
    /// `millis` milliseconds, then adds `amount` on the tally agent named `tally`, then counts
    /// one completed background run.
    async fn add_after_timer(&self, millis: u64, tally: String, amount: u64) -> String;

    /// Spawns background work and returns at once. The background work waits for `release` and
    /// then panics.
    async fn trap_after_release(&self, release: PromiseId) -> String;

    /// Awaits its own spawned task, which awaits a local channel that nothing completes, so the
    /// method never returns.
    async fn deadlock_before_return(&self) -> String;

    /// Waits for `release` and for a short timer at once. The timer wins, and the method returns
    /// with no further host call, dropping the unfinished wait for `release`. With `background`,
    /// it first spawns background work that waits for `background`.
    async fn drop_unfinished_wait(
        &self,
        release: PromiseId,
        background: Option<PromiseId>,
    ) -> String;

    /// Spawns background work and returns at once. The background work waits on a local
    /// channel that only `wake_waiters` completes, so until then it waits on in-guest state
    /// alone. Once woken, it waits for a timer of one millisecond and counts one completed
    /// background run.
    async fn leave_waiter(&self) -> String;

    /// Completes the channels of the background work that `leave_waiter` left, and returns how
    /// many it completed.
    fn wake_waiters(&self) -> u64;

    /// The number of background runs that completed.
    fn completions(&self) -> u64;

    /// The number of background runs that completed, as a read-only method whose result the
    /// executor may cache.
    #[read_only]
    fn read_completions(&self) -> u64;
}

struct BackgroundWorkImpl {
    completions: Rc<Cell<u64>>,
    waiters: RefCell<Vec<futures::channel::oneshot::Sender<()>>>,
}

#[agent_implementation]
impl BackgroundWork for BackgroundWorkImpl {
    fn new(_name: String) -> Self {
        Self {
            completions: Rc::default(),
            waiters: RefCell::default(),
        }
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn add_after_release(
        &self,
        release: PromiseId,
        tally: String,
        tally_release: Option<PromiseId>,
        amount: u64,
    ) -> String {
        let completions = self.completions.clone();
        spawn_local(async move {
            await_promise(&release).await;
            TallyClient::upsert(tally)
                .await
                .add_when_released(tally_release, amount)
                .await;
            completions.set(completions.get() + 1);
        });
        "returned".to_string()
    }

    async fn add_before_return(&self, release: PromiseId, tally: String, amount: u64) -> u64 {
        await_promise(&release).await;
        TallyClient::upsert(tally)
            .await
            .add_when_released(None, amount)
            .await
    }

    async fn add_after_http(
        &self,
        release: PromiseId,
        url: String,
        tally: String,
        amount: u64,
    ) -> String {
        let completions = self.completions.clone();
        spawn_local(async move {
            await_promise(&release).await;
            let request = golem_rust::http::Request::post(url)
                .body(Vec::new())
                .expect("the request is valid");
            let response = golem_rust::http::send(request)
                .await
                .expect("the request succeeds");
            golem_rust::http::response_bytes(response)
                .await
                .expect("the response body is read");
            TallyClient::upsert(tally)
                .await
                .add_when_released(None, amount)
                .await;
            completions.set(completions.get() + 1);
        });
        "returned".to_string()
    }

    async fn add_after_timer(&self, millis: u64, tally: String, amount: u64) -> String {
        let completions = self.completions.clone();
        spawn_local(async move {
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(millis * 1_000_000).await;
            TallyClient::upsert(tally)
                .await
                .add_when_released(None, amount)
                .await;
            completions.set(completions.get() + 1);
        });
        "returned".to_string()
    }

    async fn trap_after_release(&self, release: PromiseId) -> String {
        spawn_local(async move {
            await_promise(&release).await;
            panic!("background work trapped after the result");
        });
        "returned".to_string()
    }

    async fn deadlock_before_return(&self) -> String {
        let (done, finished) = futures::channel::oneshot::channel::<()>();
        let (never, never_completed) = futures::channel::oneshot::channel::<()>();
        spawn_local(async move {
            let _never = never;
            let _ = never_completed.await;
            let _ = done.send(());
        });
        let _ = finished.await;
        "returned".to_string()
    }

    async fn drop_unfinished_wait(
        &self,
        release: PromiseId,
        background: Option<PromiseId>,
    ) -> String {
        if let Some(background) = background {
            let completions = self.completions.clone();
            spawn_local(async move {
                await_promise(&background).await;
                completions.set(completions.get() + 1);
            });
        }
        let released = await_promise(&release).fuse();
        let timer = golem_rust::wasip3::clocks::monotonic_clock::wait_for(10_000_000).fuse();
        futures::pin_mut!(released, timer);
        futures::select! {
            _ = released => "released".to_string(),
            _ = timer => "timed out".to_string(),
        }
    }

    async fn leave_waiter(&self) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let completions = self.completions.clone();
        spawn_local(async move {
            let _ = woken.await;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000_000).await;
            completions.set(completions.get() + 1);
        });
        "returned".to_string()
    }

    fn wake_waiters(&self) -> u64 {
        let waiters = std::mem::take(&mut *self.waiters.borrow_mut());
        let count = waiters.len() as u64;
        for waiter in waiters {
            let _ = waiter.send(());
        }
        count
    }

    fn completions(&self) -> u64 {
        self.completions.get()
    }

    fn read_completions(&self) -> u64 {
        self.completions.get()
    }
}
