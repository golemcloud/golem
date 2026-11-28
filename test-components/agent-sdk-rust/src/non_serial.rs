use golem_rust::agentic::{AgentStream, Principal, spawn_local};
use golem_rust::golem_agentic::golem::agent::invocation_context;
use golem_rust::schema::wit::wire::InvocationOwner;
use golem_rust::{
    PromiseId, agent_definition, agent_implementation, await_promise, create_promise, read_only,
};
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

    /// Waits `secs` seconds on a durable timer, then adds `amount` and returns the new total.
    async fn add_after_sleep(&self, secs: u64, amount: u64) -> u64;

    /// Waits for `release` when it is given, then panics, which traps the agent.
    async fn trap_when_released(&self, release: Option<PromiseId>) -> u64;

    /// Sends a `POST` to `url` and reads the response, then adds `amount` and returns the new
    /// total.
    async fn add_after_http(&self, url: String, amount: u64) -> u64;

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
}

struct SharedTallyImpl {
    total: Rc<Cell<u64>>,
    additions: Rc<RefCell<Vec<u64>>>,
}

impl SharedTallyImpl {
    fn add(total: &Cell<u64>, additions: &RefCell<Vec<u64>>, amount: u64) -> u64 {
        total.set(total.get() + amount);
        additions.borrow_mut().push(amount);
        total.get()
    }
}

#[agent_implementation]
impl SharedTally for SharedTallyImpl {
    fn new(_name: String) -> Self {
        Self {
            total: Rc::default(),
            additions: Rc::default(),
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
        let invocation_id = invocation_context::invocation_id().map(|id| {
            let owner = match id.owner {
                InvocationOwner::Agent(agent_id) => {
                    golem_rust::Uuid::from(agent_id.uuid).to_string()
                }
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
}
