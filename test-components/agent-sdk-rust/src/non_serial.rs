use golem_rust::agentic::{AgentStream, Principal, spawn_local};
use golem_rust::durability::{Durability, DurableFunctionType};
use golem_rust::golem_agentic::golem::agent::invocation_context;
use golem_rust::quota::QuotaToken;
use golem_rust::retry::{
    CountBoxConfig, NamedRetryPolicy, PolicyNode, PredicateNode, RetryPolicy, RetryPredicate,
    get_retry_policies, remove_retry_policy, set_retry_policy,
};
use golem_rust::schema::wit::wire::InvocationOwner;
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise, read_only,
};

use crate::invocation_context_probe::InvocationContextProbeClient;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// An agent with `serial = false`. Its methods take `&self` and share one agent value, which
/// keeps its state in a `Cell` and a `RefCell`. Background work spawned with `spawn_local`
/// updates the same value.
#[agent_definition(serial = false)]
pub trait SharedTally {
    fn new(name: String) -> Self;

    /// Creates a promise that the other methods can wait for.
    fn create_release(&self) -> PromiseId;

    /// Waits for `release` when it is given, then adds `amount` and returns the new total.
    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then adds `amount`.
    async fn add_in_background(&self, release: PromiseId, amount: u64) -> String;

    /// Waits for `release` when it is given, then adds `amount`. Returns what the host
    /// attributes to this call after the wait: `<invocation id> <original caller>`, where the
    /// invocation id is `<agent uuid>.<id>`.
    async fn observe_when_released(&self, release: Option<PromiseId>, amount: u64) -> String;

    /// Returns what the host attributes to this call, in the form of `observe_when_released`,
    /// and whether the wallet lists a scope card lent to the call:
    /// `<invocation id> <original caller> scope=<yes|no>`.
    fn observe_scope(&self) -> String;

    /// Waits `secs` seconds on a durable timer, then adds `amount` and returns the new total.
    async fn add_after_sleep(&self, secs: u64, amount: u64) -> u64;

    /// Waits for `release` when it is given, then panics, which traps the agent.
    async fn trap_when_released(&self, release: Option<PromiseId>) -> u64;

    /// Writes `lines` numbered lines to stderr and returns `lines`.
    fn write_stderr(&self, lines: u32) -> u32;

    /// Sends a `POST` to `url` and reads the response, then adds `amount` and returns the new
    /// total.
    async fn add_after_http(&self, url: String, amount: u64) -> u64;

    /// Sends `n` `POST`s to `url` one after another, reads each response, and returns their
    /// status codes in order. Each request carries the same `idempotency-key` header, so two
    /// runs send the same requests.
    async fn post_each(&self, url: String, n: u64) -> Vec<u16>;

    /// Reads `input` to its end, then adds the sum of its items and returns the new total.
    async fn add_stream(&self, input: AgentStream<u64>) -> u64;

    /// Returns a stream at once. Its producer waits for `release` when it is given, writes
    /// `1..=n` and closes the stream, then adds `n`.
    fn count_to(&self, release: Option<PromiseId>, n: u64) -> AgentStream<u64>;

    fn total(&self) -> u64;

    /// The total, as a read-only method whose result the executor may cache.
    #[read_only]
    fn read_total(&self) -> u64;

    /// The amounts added, in the order they were added.
    fn additions(&self) -> Vec<u64>;

    /// Yields to the host `n` times, counting each yield, then waits for `release` and returns
    /// the count. It does not block while it yields.
    async fn spin_then_wait(&self, n: u64, release: PromiseId) -> u64;

    /// Adds the yields counted so far and returns their count.
    fn add_spins(&self) -> u64;

    /// Waits on a short timer, then spawns background work and returns. The background work
    /// waits on a local channel that only `wake_waiters` completes, so until then it waits on
    /// in-guest state alone. Once woken, it waits `millis` milliseconds on a timer, adds
    /// `amount` and commits the oplog, so its entries are visible without another invocation.
    async fn leave_waiter(&self, millis: u64, amount: u64) -> String;

    /// Spawns background work and returns at once. The background work waits on a local
    /// channel that only `wake_waiters` completes. Once woken, it does `action`: `set-policy`
    /// sets the named retry policy `woken`, `custom` runs a root custom durable invocation,
    /// `http` sends a `POST` with a guest-written body to `url`, `print` writes the line
    /// `woken line` to stdout and completes the channels of `wake_until_woken_line`, and
    /// `print-later` waits one second on a timer and then writes the line `late woken line` to
    /// stdout. Then it adds 1 and commits the oplog.
    async fn leave_worker(&self, action: String, url: String) -> String;

    /// Completes the channels of the background work that `leave_waiter` left, and returns how
    /// many it completed.
    fn wake_waiters(&self) -> u64;

    /// Writes the line `waking line` to stdout, wakes the waiters as `wake_waiters` does, and
    /// returns how many it woke only after a woken `print` work of `leave_worker` wrote its line,
    /// so that line is written while this invocation runs.
    async fn wake_until_woken_line(&self) -> u64;

    /// Waits on a local channel that only `wake_waiters` completes, so until then the invocation
    /// waits on in-guest state alone, then adds `amount` and returns the new total.
    async fn wait_local(&self, amount: u64) -> u64;

    /// Waits for `release` when it is given, then calls `caller_summary` on
    /// `InvocationContextProbe(probe)` and returns what the probe saw. Keeps it in the probe
    /// reports too.
    async fn probe_when_released(&self, release: Option<PromiseId>, probe: String) -> String;

    /// Spawns background work and returns at once. The background work waits for `release`,
    /// then on a short timer, then calls `caller_summary` on `InvocationContextProbe(probe)` and
    /// keeps what the probe saw in the probe reports.
    async fn probe_in_background(&self, release: PromiseId, probe: String) -> String;

    /// Spawns background work and returns at once. The background work waits on a local
    /// channel that only `wake_waiters` or `wake_waiters_and_wait` completes, so until then it
    /// waits on in-guest state alone. Once woken, it waits `millis` milliseconds on a timer when
    /// `millis` is not zero. Then it keeps the caller that `invocation-context` gives it, calls
    /// `caller_summary` on `InvocationContextProbe(probe)` and keeps what the probe saw.
    async fn leave_probe_waiter(&self, millis: u64, probe: String) -> String;

    /// Like `leave_probe_waiter`, but once woken, the background work waits for `release` in
    /// place of a timer, so it reads its caller and calls the probe only when `release` completes.
    async fn leave_probe_waiter_until_released(&self, release: PromiseId, probe: String) -> String;

    /// Completes the channels of the waiting background work, then waits for `release`.
    /// Returns how many channels it completed.
    async fn wake_waiters_and_wait(&self, release: PromiseId) -> u64;

    /// What the probes saw (`probe <summary>`) and the callers that the background work read
    /// (`read <summary>`), in the order they were kept. A probe's summary is
    /// `original=<text> immediate=<text> tokens=<count>`; a read is
    /// `original=<text> immediate=<text>`.
    fn probe_reports(&self) -> Vec<String>;

    /// Waits for `release`, then sets a named retry policy called `name`.
    async fn set_policy_when_released(&self, release: PromiseId, name: String);

    /// Waits for `release`, then removes the named retry policy called `name`.
    async fn remove_policy_when_released(&self, release: PromiseId, name: String);

    /// The sorted names of the named retry policies.
    fn policy_names(&self) -> Vec<String>;

    /// Waits for `release`, then creates the directories `<prefix>0` .. `<prefix><n - 1>` in
    /// the root of the agent's filesystem with Preview 3 calls, yielding to the host after each.
    async fn make_directories(&self, release: PromiseId, prefix: String, n: u64) -> u64;

    /// Waits for `release`, then `rounds` times counts which of the directories `<prefix>0` ..
    /// `<prefix><rounds - 1>` exist, opening each in turn with a Preview 3 call and yielding to
    /// the host after each round. Keeps the counts in the agent value and returns them.
    async fn count_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64>;

    /// Waits for `release`, then `rounds` times lists the root of the agent's filesystem with the
    /// synchronous Preview 3 `read-directory` and counts the entries whose names start with
    /// `prefix`, yielding to the host after each round. Keeps the counts in the agent value and
    /// returns them.
    async fn list_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64>;

    /// The counts that `count_directories` and `list_directories` kept, in the order they kept
    /// them.
    fn directory_counts(&self) -> Vec<u64>;

    /// Creates the file `name`, then, after the release, grows it to 1, 2, …, `n` bytes with
    /// asynchronous Preview 3 calls.
    async fn grow_file(&self, release: PromiseId, name: String, n: u64) -> u64;

    /// After the release, reads the whole file `name` in each of `rounds` rounds through a
    /// Preview 2 input stream, whose calls hold the instance, and returns the lengths it read.
    /// Each read first polls a long Preview 2 timer and the stream, and only the stream may be
    /// ready. Each round ends with a short timer wait, where the other invocation runs.
    async fn measure_file(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64>;

    /// Creates the file `name`, then, after the release, appends `n` bytes one by one through
    /// one Preview 3 write stream, yielding to the host after each, and waits for the stream's
    /// result.
    async fn append_bytes(&self, release: PromiseId, name: String, n: u64) -> u64;

    /// After the release, reads the whole file `name` in each of `rounds` rounds through a
    /// Preview 3 read stream, yielding to the host after each, and returns the lengths it read.
    async fn read_lengths(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64>;

    /// The lengths that `measure_file` and `read_lengths` kept, in the order they kept them.
    fn file_lengths(&self) -> Vec<u64>;

    /// Writes `n` bytes one by one to `name.p2` through a Preview 2 output stream and to
    /// `name.p3` through a Preview 3 write stream, opens a Preview 2 input stream on `name.p2`
    /// and a Preview 3 read stream on `name.p3` and reads `n` bytes from each, and waits for the
    /// release with all four streams open. Then it writes and reads `n` more bytes through the
    /// same streams, closes them, and returns the two file sizes and the bytes read from each.
    async fn write_across_release(&self, release: PromiseId, name: String, n: u64) -> Vec<u64>;
}

fn filesystem_root() -> golem_rust::wasip3::filesystem::types::Descriptor {
    golem_rust::wasip3::filesystem::preopens::get_directories()
        .into_iter()
        .next()
        .expect("a preopened directory")
        .0
}

struct SharedTallyImpl {
    name: String,
    total: Rc<Cell<u64>>,
    additions: Rc<RefCell<Vec<u64>>>,
    spins: Rc<Cell<u64>>,
    waiters: RefCell<Vec<futures::channel::oneshot::Sender<()>>>,
    woken_line_waiters: Rc<RefCell<Vec<futures::channel::oneshot::Sender<()>>>>,
    directory_counts: RefCell<Vec<u64>>,
    file_lengths: RefCell<Vec<u64>>,
    probe_reports: Rc<RefCell<Vec<String>>>,
    shared_quota_token: RefCell<Option<Rc<QuotaToken>>>,
}

impl SharedTallyImpl {
    fn add(total: &Cell<u64>, additions: &RefCell<Vec<u64>>, amount: u64) -> u64 {
        total.set(total.get() + amount);
        additions.borrow_mut().push(amount);
        total.get()
    }

    /// `original=<text> immediate=<text>` of the caller that `invocation-context` gives now.
    fn read_caller() -> String {
        let caller = invocation_context::caller();
        format!(
            "original={} immediate={}",
            Principal::from(caller.original),
            Principal::from(caller.immediate)
        )
    }

    /// Calls `caller_summary` on `InvocationContextProbe(probe)` and keeps what it saw.
    async fn call_probe(reports: &RefCell<Vec<String>>, probe: String) -> String {
        let summary = InvocationContextProbeClient::upsert(probe)
            .caller_summary()
            .await;
        reports.borrow_mut().push(format!("probe {summary}"));
        summary
    }
}

/// What the host attributes to the running call: `<invocation id> <original caller>`, where the
/// invocation id is `<agent uuid>.<id>`, or `none`.
fn observed_attribution() -> String {
    let invocation_id = invocation_context::invocation_id().map(|id| {
        let owner = match id.owner {
            InvocationOwner::Agent(agent_id) => golem_rust::Uuid::from(agent_id.uuid).to_string(),
            InvocationOwner::Tool(name) => format!("tool:{name}"),
        };
        format!("{owner}.{}", golem_rust::Uuid::from(id.id))
    });
    let caller = Principal::from(invocation_context::caller().original);
    format!(
        "{} {caller}",
        invocation_id.unwrap_or_else(|| "none".to_string())
    )
}

#[agent_implementation]
impl SharedTally for SharedTallyImpl {
    fn new(name: String) -> Self {
        Self {
            name,
            total: Rc::default(),
            additions: Rc::default(),
            spins: Rc::default(),
            waiters: RefCell::default(),
            woken_line_waiters: Rc::default(),
            directory_counts: RefCell::default(),
            file_lengths: RefCell::default(),
            probe_reports: Rc::default(),
            shared_quota_token: RefCell::default(),
        }
    }

    fn create_release(&self) -> PromiseId {
        create_promise()
    }

    async fn add_when_released(&self, release: Option<PromiseId>, amount: u64) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.total, &self.additions, amount)
    }

    async fn add_in_background(&self, release: PromiseId, amount: u64) -> String {
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            await_promise(&release).await;
            Self::add(&total, &additions, amount);
        });
        "returned".to_string()
    }

    async fn observe_when_released(&self, release: Option<PromiseId>, amount: u64) -> String {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        Self::add(&self.total, &self.additions, amount);
        observed_attribution()
    }

    fn observe_scope(&self) -> String {
        let scope = golem_rust::permissions::wallet()
            .iter()
            .any(|card| matches!(card, golem_rust::permissions::WalletCard::Scope(_)));
        format!(
            "{} scope={}",
            observed_attribution(),
            if scope { "yes" } else { "no" }
        )
    }

    async fn add_after_sleep(&self, secs: u64, amount: u64) -> u64 {
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(secs.saturating_mul(1_000_000_000))
            .await;
        Self::add(&self.total, &self.additions, amount)
    }

    async fn trap_when_released(&self, release: Option<PromiseId>) -> u64 {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        panic!("trap_when_released traps")
    }

    fn write_stderr(&self, lines: u32) -> u32 {
        for line in 0..lines {
            eprintln!("write_stderr line {line}");
        }
        lines
    }

    async fn add_after_http(&self, url: String, amount: u64) -> u64 {
        let request = golem_rust::http::Request::post(url)
            .body(Vec::new())
            .expect("the request is valid");
        let response = golem_rust::http::send(request)
            .await
            .expect("the request succeeds");
        golem_rust::http::response_bytes(response)
            .await
            .expect("the response body is read");
        Self::add(&self.total, &self.additions, amount)
    }

    async fn post_each(&self, url: String, n: u64) -> Vec<u16> {
        let mut statuses = Vec::new();
        for _ in 0..n {
            let request = golem_rust::http::Request::post(url.clone())
                .header("idempotency-key", "post-each")
                .body(Vec::new())
                .expect("the request is valid");
            let response = golem_rust::http::send(request)
                .await
                .expect("the request succeeds");
            statuses.push(response.status().as_u16());
            golem_rust::http::response_bytes(response)
                .await
                .expect("the response body is read");
        }
        statuses
    }

    async fn add_stream(&self, mut input: AgentStream<u64>) -> u64 {
        let mut sum = 0;
        while let Some(item) = input.next().await {
            sum += item.expect("the input stream fails");
        }
        Self::add(&self.total, &self.additions, sum)
    }

    fn count_to(&self, release: Option<PromiseId>, n: u64) -> AgentStream<u64> {
        let (mut writer, output) = AgentStream::new();
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            if let Some(release) = release {
                await_promise(&release).await;
            }
            writer
                .write_all(1..=n)
                .await
                .expect("the output stream accepts the items");
            writer.close().await.expect("the output stream closes");
            Self::add(&total, &additions, n);
        });
        output
    }

    fn total(&self) -> u64 {
        self.total.get()
    }

    fn read_total(&self) -> u64 {
        self.total.get()
    }

    fn additions(&self) -> Vec<u64> {
        self.additions.borrow().clone()
    }

    async fn spin_then_wait(&self, n: u64, release: PromiseId) -> u64 {
        for _ in 0..n {
            self.spins.set(self.spins.get() + 1);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        await_promise(&release).await;
        self.spins.get()
    }

    fn add_spins(&self) -> u64 {
        let spins = self.spins.get();
        Self::add(&self.total, &self.additions, spins);
        spins
    }

    async fn leave_waiter(&self, millis: u64, amount: u64) -> String {
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000).await;
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let total = self.total.clone();
        let additions = self.additions.clone();
        spawn_local(async move {
            let _ = woken.await;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(millis.saturating_mul(1_000_000))
                .await;
            Self::add(&total, &additions, amount);
            golem_rust::oplog_commit(1);
        });
        "returned".to_string()
    }

    async fn leave_worker(&self, action: String, url: String) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let total = self.total.clone();
        let additions = self.additions.clone();
        let woken_line_waiters = self.woken_line_waiters.clone();
        spawn_local(async move {
            let _ = woken.await;
            match action.as_str() {
                "set-policy" => set_retry_policy(&NamedRetryPolicy {
                    name: "woken".to_string(),
                    priority: 1,
                    predicate: RetryPredicate {
                        nodes: vec![PredicateNode::PredTrue],
                    },
                    policy: RetryPolicy {
                        nodes: vec![PolicyNode::Periodic(1_000_000_000u64)],
                    },
                }),
                "custom" => {
                    let result = Durability::<String, String>::new(
                        "golem-it",
                        "woken",
                        DurableFunctionType::WriteRemote,
                        &(),
                    )
                    .run_infallible_async(|| async { "woken".to_string() })
                    .await;
                    assert_eq!(result, "woken");
                }
                "http" => {
                    let request = golem_rust::http::Request::post(url)
                        .body(b"woken".to_vec())
                        .expect("the request is valid");
                    let response = golem_rust::http::send(request)
                        .await
                        .expect("the request succeeds");
                    golem_rust::http::response_bytes(response)
                        .await
                        .expect("the response body is read");
                }
                "print" => {
                    println!("woken line");
                    for waiter in std::mem::take(&mut *woken_line_waiters.borrow_mut()) {
                        let _ = waiter.send(());
                    }
                }
                "print-later" => {
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000_000_000).await;
                    println!("late woken line");
                }
                other => panic!("unknown action {other}"),
            }
            Self::add(&total, &additions, 1);
            golem_rust::oplog_commit(1);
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

    async fn wake_until_woken_line(&self) -> u64 {
        println!("waking line");
        let (written, woken_line) = futures::channel::oneshot::channel::<()>();
        self.woken_line_waiters.borrow_mut().push(written);
        let woken = self.wake_waiters();
        let _ = woken_line.await;
        woken
    }

    async fn wait_local(&self, amount: u64) -> u64 {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let _ = woken.await;
        Self::add(&self.total, &self.additions, amount)
    }

    async fn probe_when_released(&self, release: Option<PromiseId>, probe: String) -> String {
        if let Some(release) = release {
            await_promise(&release).await;
        }
        self.probe_reports
            .borrow_mut()
            .push(format!("read {}", Self::read_caller()));
        Self::call_probe(&self.probe_reports, probe).await
    }

    async fn probe_in_background(&self, release: PromiseId, probe: String) -> String {
        let reports = self.probe_reports.clone();
        spawn_local(async move {
            await_promise(&release).await;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(10_000_000).await;
            reports
                .borrow_mut()
                .push(format!("read {}", Self::read_caller()));
            Self::call_probe(&reports, probe).await;
        });
        "returned".to_string()
    }

    async fn leave_probe_waiter(&self, millis: u64, probe: String) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let reports = self.probe_reports.clone();
        spawn_local(async move {
            let _ = woken.await;
            if millis > 0 {
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                    millis.saturating_mul(1_000_000),
                )
                .await;
            }
            reports
                .borrow_mut()
                .push(format!("read {}", Self::read_caller()));
            Self::call_probe(&reports, probe).await;
        });
        "returned".to_string()
    }

    async fn leave_probe_waiter_until_released(&self, release: PromiseId, probe: String) -> String {
        let (wake, woken) = futures::channel::oneshot::channel::<()>();
        self.waiters.borrow_mut().push(wake);
        let reports = self.probe_reports.clone();
        spawn_local(async move {
            let _ = woken.await;
            await_promise(&release).await;
            reports
                .borrow_mut()
                .push(format!("read {}", Self::read_caller()));
            Self::call_probe(&reports, probe).await;
        });
        "returned".to_string()
    }

    async fn wake_waiters_and_wait(&self, release: PromiseId) -> u64 {
        let waiters = std::mem::take(&mut *self.waiters.borrow_mut());
        let count = waiters.len() as u64;
        for waiter in waiters {
            let _ = waiter.send(());
        }
        await_promise(&release).await;
        count
    }

    fn probe_reports(&self) -> Vec<String> {
        self.probe_reports.borrow().clone()
    }

    async fn set_policy_when_released(&self, release: PromiseId, name: String) {
        await_promise(&release).await;
        set_retry_policy(&NamedRetryPolicy {
            name,
            priority: 1,
            predicate: RetryPredicate {
                nodes: vec![PredicateNode::PredTrue],
            },
            policy: RetryPolicy {
                nodes: vec![
                    PolicyNode::CountBox(CountBoxConfig {
                        max_retries: 3,
                        inner: 1,
                    }),
                    PolicyNode::Periodic(1_000_000_000u64),
                ],
            },
        });
    }

    async fn remove_policy_when_released(&self, release: PromiseId, name: String) {
        await_promise(&release).await;
        remove_retry_policy(&name);
    }

    fn policy_names(&self) -> Vec<String> {
        let mut names: Vec<String> = get_retry_policies()
            .into_iter()
            .map(|policy| policy.name)
            .collect();
        names.sort();
        names
    }

    async fn make_directories(&self, release: PromiseId, prefix: String, n: u64) -> u64 {
        await_promise(&release).await;
        let root = filesystem_root();
        for index in 0..n {
            root.create_directory_at(format!("{prefix}{index}"))
                .await
                .expect("create a directory");
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        n
    }

    async fn count_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64> {
        await_promise(&release).await;
        let root = filesystem_root();
        let mut counts = Vec::new();
        for _ in 0..rounds {
            let mut count = 0;
            for index in 0..rounds {
                let opened = root
                    .open_at(
                        golem_rust::wasip3::filesystem::types::PathFlags::empty(),
                        format!("{prefix}{index}"),
                        golem_rust::wasip3::filesystem::types::OpenFlags::DIRECTORY,
                        golem_rust::wasip3::filesystem::types::DescriptorFlags::READ,
                    )
                    .await;
                if opened.is_ok() {
                    count += 1;
                }
            }
            self.directory_counts.borrow_mut().push(count);
            counts.push(count);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        counts
    }

    async fn list_directories(&self, release: PromiseId, prefix: String, rounds: u64) -> Vec<u64> {
        await_promise(&release).await;
        let root = filesystem_root();
        let mut counts = Vec::new();
        for _ in 0..rounds {
            let (entries, result) = root.read_directory();
            let entries = entries.collect().await;
            result.await.expect("list the root directory");
            let count = entries
                .iter()
                .filter(|entry| entry.name.starts_with(&prefix))
                .count() as u64;
            self.directory_counts.borrow_mut().push(count);
            counts.push(count);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        counts
    }

    fn directory_counts(&self) -> Vec<u64> {
        self.directory_counts.borrow().clone()
    }

    async fn grow_file(&self, release: PromiseId, name: String, n: u64) -> u64 {
        use golem_rust::wasip3::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        let file = filesystem_root()
            .open_at(
                PathFlags::empty(),
                name,
                OpenFlags::CREATE,
                DescriptorFlags::WRITE,
            )
            .await
            .expect("create the file");
        await_promise(&release).await;
        for size in 1..=n {
            file.set_size(size).await.expect("grow the file");
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        n
    }

    async fn measure_file(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64> {
        use wasip2::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        await_promise(&release).await;
        let (root, _) = wasip2::filesystem::preopens::get_directories()
            .into_iter()
            .next()
            .expect("a preopened directory");
        let mut lengths = Vec::new();
        for _ in 0..rounds {
            let file = root
                .open_at(
                    PathFlags::empty(),
                    &name,
                    OpenFlags::empty(),
                    DescriptorFlags::READ,
                )
                .expect("open the file");
            let stream = file.read_via_stream(0).expect("read the file");
            let mut length = 0;
            loop {
                let timer = wasip2::clocks::monotonic_clock::subscribe_duration(3_600_000_000_000);
                let readable = stream.subscribe();
                let ready = wasip2::io::poll::poll(&[&timer, &readable]);
                assert_eq!(ready, vec![1], "only the file stream is ready");
                match stream.read(64 * 1024) {
                    Ok(bytes) => length += bytes.len() as u64,
                    Err(wasip2::io::streams::StreamError::Closed) => break,
                    Err(error) => panic!("reading the file failed: {error:?}"),
                }
            }
            self.file_lengths.borrow_mut().push(length);
            lengths.push(length);
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(1_000_000).await;
        }
        lengths
    }

    async fn append_bytes(&self, release: PromiseId, name: String, n: u64) -> u64 {
        use golem_rust::wasip3::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        let file = filesystem_root()
            .open_at(
                PathFlags::empty(),
                name,
                OpenFlags::CREATE,
                DescriptorFlags::WRITE,
            )
            .await
            .expect("create the file");
        await_promise(&release).await;
        let (mut writer, data) = golem_rust::wasip3::wit_stream::new();
        let completion = file.write_via_stream(data, 0);
        for _ in 0..n {
            let unwritten = writer.write_all(vec![b'x']).await;
            assert!(unwritten.is_empty(), "the stream accepts the byte");
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        drop(writer);
        completion.await.expect("append the bytes");
        n
    }

    async fn read_lengths(&self, release: PromiseId, name: String, rounds: u64) -> Vec<u64> {
        use golem_rust::wasip3::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
        await_promise(&release).await;
        let mut lengths = Vec::new();
        for _ in 0..rounds {
            let file = filesystem_root()
                .open_at(
                    PathFlags::empty(),
                    name.clone(),
                    OpenFlags::empty(),
                    DescriptorFlags::READ,
                )
                .await
                .expect("open the file");
            let (bytes, result) = file.read_via_stream(0);
            let length = bytes.collect().await.len() as u64;
            result.await.expect("read the file");
            self.file_lengths.borrow_mut().push(length);
            lengths.push(length);
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        lengths
    }

    fn file_lengths(&self) -> Vec<u64> {
        self.file_lengths.borrow().clone()
    }

    async fn write_across_release(&self, release: PromiseId, name: String, n: u64) -> Vec<u64> {
        use golem_rust::wasip3::filesystem::types as p3;
        use wasip2::filesystem::types as p2;
        let (root, _) = wasip2::filesystem::preopens::get_directories()
            .into_iter()
            .next()
            .expect("a preopened directory");
        let p2_file = root
            .open_at(
                p2::PathFlags::empty(),
                &format!("{name}.p2"),
                p2::OpenFlags::CREATE,
                p2::DescriptorFlags::WRITE,
            )
            .expect("create the Preview 2 file");
        let p2_stream = p2_file
            .write_via_stream(0)
            .expect("open the Preview 2 stream");
        let p3_file = filesystem_root()
            .open_at(
                p3::PathFlags::empty(),
                format!("{name}.p3"),
                p3::OpenFlags::CREATE,
                p3::DescriptorFlags::WRITE,
            )
            .await
            .expect("create the Preview 3 file");
        let (mut p3_writer, data) = golem_rust::wasip3::wit_stream::new();
        let p3_completion = p3_file.write_via_stream(data, 0);
        let mut readers = None;
        let (mut p2_read, mut p3_read) = (0, 0);
        for round in 0..2 {
            if round == 1 {
                await_promise(&release).await;
            }
            for _ in 0..n {
                p2_stream
                    .blocking_write_and_flush(b"x")
                    .expect("write to the Preview 2 stream");
                let unwritten = p3_writer.write_all(vec![b'x']).await;
                assert!(
                    unwritten.is_empty(),
                    "the Preview 3 stream accepts the byte"
                );
            }
            if readers.is_none() {
                let p2_input = root
                    .open_at(
                        p2::PathFlags::empty(),
                        &format!("{name}.p2"),
                        p2::OpenFlags::empty(),
                        p2::DescriptorFlags::READ,
                    )
                    .expect("open the Preview 2 file for reading")
                    .read_via_stream(0)
                    .expect("open the Preview 2 input stream");
                let p3_input = filesystem_root()
                    .open_at(
                        p3::PathFlags::empty(),
                        format!("{name}.p3"),
                        p3::OpenFlags::empty(),
                        p3::DescriptorFlags::READ,
                    )
                    .await
                    .expect("open the Preview 3 file for reading")
                    .read_via_stream(0);
                readers = Some((p2_input, p3_input));
            }
            let (p2_input, (p3_bytes, _)) = readers.as_mut().expect("the readers are open");
            for _ in 0..n {
                p2_read += p2_input
                    .blocking_read(1)
                    .expect("read the Preview 2 input stream")
                    .len() as u64;
                p3_read += u64::from(p3_bytes.next().await.is_some());
            }
        }
        drop(p2_stream);
        drop(p3_writer);
        p3_completion.await.expect("finish the Preview 3 stream");
        drop(readers);
        vec![
            p2_file.stat().expect("stat the Preview 2 file").size,
            p3_file.stat().await.expect("stat the Preview 3 file").size,
            p2_read,
            p3_read,
        ]
    }
}

/// A serial agent that calls the `SharedTally` methods that take or return streams.
#[agent_definition]
pub trait SharedTallyStreamCaller {
    fn new(name: String) -> Self;

    /// Creates a promise that `add_stream` can wait for.
    fn create_release(&self) -> PromiseId;

    /// Calls `add_stream` on `SharedTally(tally)` with an input stream that sends `first`, waits
    /// for `release`, then sends `rest` and closes. Returns the tally's result.
    async fn add_stream(
        &self,
        tally: String,
        first: u64,
        release: PromiseId,
        rest: Vec<u64>,
    ) -> u64;

    /// Calls `count_to` on `SharedTally(tally)` and collects the stream it returns.
    async fn collect_count(&self, tally: String, release: Option<PromiseId>, n: u64) -> Vec<u64>;

    /// Returns a stream at once. Its producer, which runs after this method returned, calls
    /// `caller_summary` on `InvocationContextProbe(probe)`, writes what the probe saw and closes
    /// the stream.
    fn probe_stream(&self, probe: String) -> AgentStream<String>;

    /// Calls `probe_stream` on `SharedTallyStreamCaller(target)` and collects the stream it
    /// returns.
    async fn collect_probe_stream(&self, target: String, probe: String) -> Vec<String>;
}

struct SharedTallyStreamCallerImpl;

#[agent_implementation]
impl SharedTallyStreamCaller for SharedTallyStreamCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    fn create_release(&self) -> PromiseId {
        create_promise()
    }

    async fn add_stream(
        &self,
        tally: String,
        first: u64,
        release: PromiseId,
        rest: Vec<u64>,
    ) -> u64 {
        let (mut writer, input) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(first)
                .await
                .expect("the input stream accepts the first item");
            await_promise(&release).await;
            writer
                .write_all(rest)
                .await
                .expect("the input stream accepts the other items");
            writer.close().await.expect("the input stream closes");
        });
        SharedTallyClient::upsert(tally).add_stream(input).await
    }

    async fn collect_count(&self, tally: String, release: Option<PromiseId>, n: u64) -> Vec<u64> {
        SharedTallyClient::upsert(tally)
            .count_to(release, n)
            .await
            .collect()
            .await
            .expect("the output stream is read to its end")
    }

    fn probe_stream(&self, probe: String) -> AgentStream<String> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            let summary = InvocationContextProbeClient::upsert(probe)
                .caller_summary()
                .await;
            writer
                .write_one(summary)
                .await
                .expect("the output stream accepts the probe's summary");
            writer.close().await.expect("the output stream closes");
        });
        output
    }

    async fn collect_probe_stream(&self, target: String, probe: String) -> Vec<String> {
        SharedTallyStreamCallerClient::upsert(target)
            .probe_stream(probe)
            .await
            .collect()
            .await
            .expect("the output stream is read to its end")
    }
}

/// A serial agent that calls `SharedTally` methods that wait.
#[agent_definition]
pub trait SharedTallyCaller {
    fn new(name: String) -> Self;

    /// Calls `add_when_released` on `SharedTally(tally)` and returns the tally's result.
    async fn add_when_released(&self, tally: String, release: PromiseId, amount: u64) -> u64;
}

struct SharedTallyCallerImpl;

#[agent_implementation]
impl SharedTallyCaller for SharedTallyCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn add_when_released(&self, tally: String, release: PromiseId, amount: u64) -> u64 {
        SharedTallyClient::upsert(tally)
            .add_when_released(Some(release), amount)
            .await
    }
}

/// An agent with `serial = false` whose constructor creates a promise and waits for it before it
/// returns.
#[agent_definition(serial = false)]
pub trait GatedSharedTally {
    async fn new(name: String) -> Self;

    /// Whether the constructor returned before this method ran.
    fn constructed(&self) -> bool;
}

struct GatedSharedTallyImpl {
    constructed: bool,
}

#[agent_implementation]
impl GatedSharedTally for GatedSharedTallyImpl {
    async fn new(_name: String) -> Self {
        await_promise(&create_promise()).await;
        Self { constructed: true }
    }

    fn constructed(&self) -> bool {
        self.constructed
    }
}
