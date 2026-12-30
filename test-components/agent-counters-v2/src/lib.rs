pub mod repository;
mod snapshot_test;

use golem_rust::bindings::golem::agent::host::Datetime;
use golem_rust::bindings::golem::api::context::start_span;
use golem_rust::quota::QuotaToken;
use golem_rust::{agent_definition, agent_implementation, generate_idempotency_key};

#[derive(golem_rust::ConfigSchema)]
#[allow(dead_code)] // The CLI exercises these declarations without invoking the agent.
struct PackageFileConfig {
    file: golem_rust::schema::File,
    text: String,
}

#[agent_definition(serial = true)]
trait PackageFileAgent {
    fn new(#[agent_config] config: golem_rust::agentic::Config<PackageFileConfig>) -> Self;
    fn ping(&self);
}

struct PackageFileAgentImpl;

#[agent_implementation]
impl PackageFileAgent for PackageFileAgentImpl {
    fn new(#[agent_config] _config: golem_rust::agentic::Config<PackageFileConfig>) -> Self {
        Self
    }

    fn ping(&self) {}
}

/// Resource name the chaos suite's quota stream reserves against. Must match the
/// resource the chaos prep creates on the environment — see
/// `integration_tests::chaos::prep`.
const CHAOS_QUOTA_RESOURCE: &str = "chaos-quota";

/// Page size used when touching retained memory so the OS backs it with real
/// resident pages rather than leaving it as untouched (non-resident) reservation.
const PAGE_SIZE: usize = 4096;

/// [`busy_loop`] that reads the clock only after about 50 million iterations, so a long run
/// writes few oplog entries and a scan of a running ephemeral agent stays fast.
fn quiet_busy_loop(millis: u32) -> u32 {
    let deadline = std::time::Duration::from_millis(millis as u64);
    let start = std::time::Instant::now();
    let mut acc: u32 = 0;
    loop {
        for i in 0..50_000_000u32 {
            acc = std::hint::black_box(acc.wrapping_add(i).wrapping_mul(31).wrapping_add(7));
        }
        if start.elapsed() >= deadline {
            break;
        }
    }
    acc
}

/// Spins doing cheap arithmetic for approximately `millis` milliseconds, polling
/// the monotonic clock between batches of work rather than on every iteration so
/// the workload is CPU-bound, not clock-syscall-bound. Returns an accumulated
/// value so the work cannot be optimised away.
fn busy_loop(millis: u32) -> u32 {
    let deadline = std::time::Duration::from_millis(millis as u64);
    let start = std::time::Instant::now();
    let mut acc: u32 = 0;
    loop {
        for i in 0..10_000u32 {
            acc = acc.wrapping_add(i).wrapping_mul(31).wrapping_add(7);
        }
        if start.elapsed() >= deadline {
            break;
        }
    }
    acc
}

/// Grows `buffer` to hold `bytes` and touches one byte per page so the memory
/// becomes resident (real RSS), not just reserved address space.
fn retain_memory(buffer: &mut Vec<u8>, bytes: u32) {
    let bytes = bytes as usize;
    buffer.clear();
    buffer.shrink_to_fit();
    buffer.resize(bytes, 0);
    let mut page = 0;
    while page < bytes {
        buffer[page] = buffer[page].wrapping_add(1);
        page += PAGE_SIZE;
    }
}

#[ctor::ctor]
fn reserve_instantiation_memory_for_growth_counter() {
    // This constructor runs for every agent exported by the component. The agent
    // type check keeps the extra allocation from changing the memory footprint of
    // the other agent types.
    if std::env::var("GOLEM_AGENT_TYPE")
        .is_ok_and(|agent_type| agent_type == "InstantiationGrowthCounter")
    {
        let previous_pages = core::arch::wasm32::memory_grow::<0>(16);
        assert_ne!(previous_pages, usize::MAX, "test memory growth failed");
    }
}

#[agent_definition(serial = true)]
trait InstantiationGrowthCounter {
    fn new(id: String) -> Self;
    fn increment(&mut self) -> u32;
    fn delayed_increment(&mut self, delay_millis: u64) -> u32;
}

struct InstantiationGrowthCounterImpl {
    count: u32,
    _id: String,
}

#[agent_implementation]
impl InstantiationGrowthCounter for InstantiationGrowthCounterImpl {
    fn new(id: String) -> Self {
        Self { count: 0, _id: id }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }

    fn delayed_increment(&mut self, delay_millis: u64) -> u32 {
        std::thread::sleep(std::time::Duration::from_millis(delay_millis));
        self.increment()
    }
}

#[agent_definition(serial = true)]
trait Counter {
    fn new(id: String) -> Self;
    fn increment(&mut self) -> u32;
    async fn increment_through_rpc(&mut self) -> u32;
    async fn increment_through_rpc_to_ephemeral(&mut self) -> u32;
    async fn increment_through_rpc_to_ephemeral_phantom(&mut self) -> u32;
    /// Spins for `millis` milliseconds of cheap CPU work, then increments and
    /// returns the counter. Used to define an "active" agent without making the
    /// workload oplog-bound on a tight loop.
    fn busy_for(&mut self, millis: u32) -> u32;

    /// Retains `bytes` of resident linear memory in the agent's state and
    /// increments the counter. The memory stays resident across invocations so
    /// the agent contributes a controllable footprint to the executor's pool.
    fn allocate_memory(&mut self, bytes: u32) -> u32;

    /// Performs `entries` cheap host calls under smart persistence. Used by
    /// oplog recovery benchmarks to grow replay history without CPU burn.
    fn oplog_heavy(&mut self, entries: u32) -> u32;

    async fn ephemeral_ids_through_rpc(&mut self) -> (String, String);

    /// Reads the counter without touching it. Chaos scenarios compare this
    /// against the number of increments they submitted, so the read itself must
    /// not move the number it is measuring.
    ///
    /// Named `count` rather than `get` because the generated RPC client already
    /// exposes `CounterClient::upsert(name)` as its constructor — an agent method
    /// called `get` shadows it and breaks every client call site.
    fn count(&self) -> u32;

    /// Which build of this component is serving the agent.
    ///
    /// Read back by S5, which updates the component underneath running agents
    /// and then has to prove they came up on the new one. Component metadata
    /// reports the revision the platform *believes* an agent is on; this
    /// reports what the code actually executing says it is, which is the claim
    /// the scenario needs. `agent-counters-v2` is byte-for-byte this component
    /// with the number changed.
    fn component_version(&self) -> u32;

    /// Waits `millis`, then increments, returning the post-increment count.
    ///
    /// The in-flight chaos scenarios need an operation that is still running
    /// when a pod is killed. Sleeping rather than spinning is the point: a
    /// spin would pin a core per concurrent operation, which turns a
    /// crash-recovery experiment into a saturation experiment.
    ///
    /// The increment lands *after* the wait, so the state change falls inside
    /// the fault window rather than before it — that is the mutation whose
    /// exactly-once behaviour is under test.
    fn sleep_and_increment(&mut self, millis: u32) -> u32;

    /// Creates a promise, waits until it is completed, then increments and returns the
    /// counter. Lifecycle tests stop the agent while the invocation waits for the promise.
    async fn increment_after_promise(&mut self) -> u32;
}

struct CounterImpl {
    count: u32,
    id: String,
    retained: Vec<u8>,
}

#[agent_implementation]
impl Counter for CounterImpl {
    fn new(id: String) -> Self {
        Self {
            id,
            count: 0,
            retained: Vec::new(),
        }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }

    async fn increment_through_rpc(&mut self) -> u32 {
        let mut client = CounterClient::upsert(format!("{}-inner", self.id)).await;
        client.increment().await
    }

    async fn increment_through_rpc_to_ephemeral(&mut self) -> u32 {
        let mut client = EphemeralCounterClient::upsert(format!("{}-ephemeral", self.id)).await;
        client.increment().await.value
    }

    async fn increment_through_rpc_to_ephemeral_phantom(&mut self) -> u32 {
        let mut client = EphemeralSingletonCounterClient::upsert().await;
        client.increment().await.value
    }

    fn busy_for(&mut self, millis: u32) -> u32 {
        let _ = busy_loop(millis);
        self.count += 1;
        self.count
    }

    fn allocate_memory(&mut self, bytes: u32) -> u32 {
        retain_memory(&mut self.retained, bytes);
        self.count += 1;
        self.count
    }

    fn oplog_heavy(&mut self, entries: u32) -> u32 {
        for _ in 0..entries {
            let mut buf = [0u8; 4];
            wstd::rand::get_random_bytes(&mut buf);
            self.count = self.count.wrapping_add(u32::from_le_bytes(buf));
        }
        self.count
    }

    async fn ephemeral_ids_through_rpc(&mut self) -> (String, String) {
        let client = EphemeralCounterClient::upsert(format!("{}-ephemeral-ids", self.id)).await;
        let id1 = client.get_id().await.value;
        let id2 = client.get_id().await.value;
        (id1, id2)
    }

    fn count(&self) -> u32 {
        self.count
    }

    fn component_version(&self) -> u32 {
        1
    }

    fn sleep_and_increment(&mut self, millis: u32) -> u32 {
        std::thread::sleep(std::time::Duration::from_millis(millis as u64));
        self.count += 1;
        self.count
    }

    async fn increment_after_promise(&mut self) -> u32 {
        let promise = golem_rust::create_promise().await;
        golem_rust::blocking_await_promise(&promise);
        self.count += 1;
        self.count
    }
}

/// Counter that holds a quota token for its whole lifetime.
///
/// The point is the *lease*, not the counting. Acquiring a `QuotaToken` makes
/// the executor take a quota lease from the shard-manager and keep renewing it
/// — on golem-dev, every 10s against a 60s lease. Holding the token in agent
/// state keeps that lease live, which is what puts continuous traffic on the
/// executor→shard-manager link.
///
/// That link is otherwise idle during a chaos run: `invoke_and_await` goes
/// client → worker-service → executor and never touches the shard-manager, and
/// the shard-manager's health check asks the Kubernetes API rather than the
/// executor. A partition between the two is invisible to everything else, which
/// is exactly why S1's first three runs measured nothing.
#[agent_definition(serial = true)]
trait QuotaCounter {
    fn new(id: String) -> Self;

    /// Reserves and commits one unit against the held token, then increments.
    ///
    /// Returns the post-increment count, like `Counter.increment`, so the same
    /// read-back and exactly-once machinery applies unchanged. A reservation
    /// the platform refuses is reported rather than panicking: under a
    /// partition, refusal is a legitimate outcome and the scenario needs to
    /// record it, not die of it.
    async fn reserve_and_increment(&mut self) -> u32;

    /// How many reservations were refused. Read back after the run to see what
    /// losing the lease actually cost.
    fn refused(&self) -> u32;

    fn count(&self) -> u32;
}

struct QuotaCounterImpl {
    _id: String,
    count: u32,
    refused: u32,
    /// Held for the agent's lifetime — dropping it would release the lease and
    /// stop the renewal traffic this agent exists to generate.
    token: QuotaToken,
}

#[agent_implementation]
impl QuotaCounter for QuotaCounterImpl {
    fn new(id: String) -> Self {
        Self {
            _id: id,
            count: 0,
            refused: 0,
            token: QuotaToken::new(CHAOS_QUOTA_RESOURCE, 1),
        }
    }

    async fn reserve_and_increment(&mut self) -> u32 {
        match self.token.reserve(1).await {
            Ok(reservation) => {
                reservation.commit(1).await;
                self.count += 1;
            }
            Err(_) => {
                self.refused += 1;
            }
        }
        self.count
    }

    fn refused(&self) -> u32 {
        self.refused
    }

    fn count(&self) -> u32 {
        self.count
    }
}

#[agent_definition(serial = true, ephemeral)]
trait EphemeralCounter {
    fn new(id: String) -> Self;
    fn increment(&mut self) -> u32;
    /// See [`Counter::busy_for`].
    fn busy_for(&mut self, millis: u32) -> u32;

    /// Runs until the durable `Counter(gate)` counts at least one, so a test keeps the agent
    /// running until it releases it. It works with few oplog entries: it spins and reads the
    /// gate about twice a second. It panics after `timeout_millis` without a release.
    async fn spin_until_released(&mut self, gate: String, timeout_millis: u32) -> u32;

    /// See [`Counter::allocate_memory`].
    fn allocate_memory(&mut self, bytes: u32) -> u32;

    fn allocate_memory_and_busy_for(&mut self, bytes: u32, millis: u32) -> u32;

    fn get_id(&self) -> String;
    async fn increment_via_self_rpc(&mut self) -> u32;
    async fn increment_remote_then_fail(&mut self, target: String) -> u32;
}

struct EphemeralCounterImpl {
    count: u32,
    id: String,
    retained: Vec<u8>,
}

#[agent_implementation]
impl EphemeralCounter for EphemeralCounterImpl {
    fn new(id: String) -> Self {
        Self {
            id,
            count: 0,
            retained: Vec::new(),
        }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }

    fn busy_for(&mut self, millis: u32) -> u32 {
        let _ = busy_loop(millis);
        self.count += 1;
        self.count
    }

    async fn spin_until_released(&mut self, gate: String, timeout_millis: u32) -> u32 {
        let timeout = std::time::Duration::from_millis(timeout_millis as u64);
        let start = std::time::Instant::now();
        let client = CounterClient::upsert(gate).await;
        while client.count().await == 0 {
            assert!(
                start.elapsed() < timeout,
                "not released in {timeout_millis} ms"
            );
            let _ = quiet_busy_loop(500);
        }
        self.count += 1;
        self.count
    }

    fn allocate_memory(&mut self, bytes: u32) -> u32 {
        retain_memory(&mut self.retained, bytes);
        self.count += 1;
        self.count
    }

    fn allocate_memory_and_busy_for(&mut self, bytes: u32, millis: u32) -> u32 {
        retain_memory(&mut self.retained, bytes);
        self.busy_for(millis)
    }

    fn get_id(&self) -> String {
        golem_rust::agentic::get_agent_id().uuid.to_string()
    }

    async fn increment_via_self_rpc(&mut self) -> u32 {
        self.count += 1;
        let mut client = EphemeralCounterClient::upsert(self.id.clone()).await;
        self.count + client.increment().await.value
    }

    async fn increment_remote_then_fail(&mut self, target: String) -> u32 {
        let mut client = CounterClient::upsert(target).await;
        let count = client.increment().await;
        panic!("failing after remote increment to {count}")
    }
}

#[agent_definition(serial = true, ephemeral)]
trait EphemeralSingletonCounter {
    fn new() -> Self;
    fn increment(&mut self) -> u32;
}

struct EphemeralSingletonCounterImpl {
    count: u32,
}

#[agent_implementation]
impl EphemeralSingletonCounter for EphemeralSingletonCounterImpl {
    fn new() -> Self {
        Self { count: 0 }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }
}

/// Ceiling on the fire log below.
///
/// Far above what a chaos run produces — a few hundred fires per target — so it
/// only stops a misconfigured cadence from growing agent state without bound.
/// `polls` keeps counting past it, which is what makes truncation visible: a
/// reader that gets fewer entries than polls knows the log is short rather than
/// the fires missing.
const MAX_FIRE_LOG: usize = 10_000;

/// Wall clock in milliseconds since the epoch.
///
/// Read inside the agent rather than passed in, because the question S10 asks is
/// when the *platform* ran the action. The read is durable, so an agent that
/// replays reports the original fire time instead of the replay's.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

/// Near-no-op target for scheduled actions. The scheduled action under test is
/// dispatching this method, not its guest-side work.
#[agent_definition(serial = true)]
trait ScheduleCounter {
    fn new(id: String) -> Self;

    /// Counts the fire rather than doing nothing at all: chaos scenarios need
    /// some durable trace that a scheduled action actually landed, and the
    /// increment is far cheaper than anything the dispatch itself costs.
    fn poll(&mut self);

    /// How many scheduled actions have fired, whether through `poll` or
    /// `fire`. Read after recovery to compare against the number of actions the
    /// driver scheduled.
    fn polls(&self) -> u32;

    /// `poll`, with enough recorded to identify the individual action.
    ///
    /// S10 kills the executor holding claimed but unacknowledged scheduled
    /// actions, and a count cannot answer what it asks. Two questions need the
    /// individual action: did *this* registration fire, and how far past its due
    /// time did lease recovery put it. `token` is the registering invocation's
    /// idempotency key, so a duplicate fire is a repeated token rather than an
    /// arithmetic argument about totals.
    fn fire(&mut self, token: String, scheduled_millis: u64);

    /// The fire log: one `(token, scheduled_millis, observed_millis)` per fire,
    /// in the order the actions ran.
    fn fires(&self) -> Vec<(String, u64, u64)>;
}

struct ScheduleCounterImpl {
    _id: String,
    polls: u32,
    fires: Vec<(String, u64, u64)>,
}

#[agent_implementation]
impl ScheduleCounter for ScheduleCounterImpl {
    fn new(id: String) -> Self {
        Self {
            _id: id,
            polls: 0,
            fires: Vec::new(),
        }
    }

    fn poll(&mut self) {
        self.polls += 1;
    }

    fn polls(&self) -> u32 {
        self.polls
    }

    fn fire(&mut self, token: String, scheduled_millis: u64) {
        self.polls += 1;
        if self.fires.len() < MAX_FIRE_LOG {
            self.fires.push((token, scheduled_millis, now_millis()));
        }
    }

    fn fires(&self) -> Vec<(String, u64, u64)> {
        self.fires.clone()
    }
}

/// Schedules no-op polls on durable targets. Keeping scheduling separate from
/// the target lets the benchmark prepare target residency before registration.
#[agent_definition(serial = true)]
trait ScheduleEmitter {
    fn new(id: String) -> Self;
    fn warm(&self);
    async fn schedule_poll_at(
        &self,
        target_name: String,
        seconds: u64,
        nanoseconds: u32,
        context_spans: u32,
    );

    /// Registers a `fire` carrying the token that identifies this registration.
    ///
    /// A second method rather than a payload on `schedule_poll_at`: the
    /// scenarios already on the poll path measure dispatch cost, and giving
    /// their scheduled action an argument and a growing log would change what
    /// they measure.
    async fn schedule_fire_at(
        &self,
        target_name: String,
        seconds: u64,
        nanoseconds: u32,
        token: String,
    );
}

struct ScheduleEmitterImpl {
    _id: String,
}

#[agent_implementation]
impl ScheduleEmitter for ScheduleEmitterImpl {
    fn new(id: String) -> Self {
        Self { _id: id }
    }

    fn warm(&self) {}

    async fn schedule_poll_at(
        &self,
        target_name: String,
        seconds: u64,
        nanoseconds: u32,
        context_spans: u32,
    ) {
        let _spans: Vec<_> = (0..context_spans)
            .map(|_| start_span("schedule-density"))
            .collect();
        let mut target = ScheduleCounterClient::upsert(target_name).await;
        target
            .schedule_poll(Datetime {
                seconds: i64::try_from(seconds).expect("schedule timestamp exceeds i64 range"),
                nanoseconds,
            })
            .await
            .expect("failed to schedule poll");
    }

    async fn schedule_fire_at(
        &self,
        target_name: String,
        seconds: u64,
        nanoseconds: u32,
        token: String,
    ) {
        let mut target = ScheduleCounterClient::upsert(target_name).await;
        let scheduled_millis = seconds * 1000 + (nanoseconds / 1_000_000) as u64;
        target
            .schedule_fire(
                token,
                scheduled_millis,
                Datetime {
                    seconds: i64::try_from(seconds).expect("schedule timestamp exceeds i64 range"),
                    nanoseconds,
                },
            )
            .await
            .expect("failed to schedule fire");
    }
}

#[agent_definition(serial = true, ephemeral)]
trait HostFunctionTests {
    fn new(id: String) -> Self;
    fn generate_idempotency_keys(&mut self) -> (String, String);
}

struct HostFunctionTestsImpl {
    _id: String,
}

#[agent_implementation]
impl HostFunctionTests for HostFunctionTestsImpl {
    fn new(id: String) -> Self {
        Self { _id: id }
    }

    fn generate_idempotency_keys(&mut self) -> (String, String) {
        let key1 = generate_idempotency_key();
        let key2 = generate_idempotency_key();
        (key1.to_string(), key2.to_string())
    }
}

#[agent_definition(serial = true)]
trait FailingCounter {
    fn new(id: String) -> Self;
    fn add(&mut self, value: u64);
    fn get(&self) -> u64;
}

struct FailingCounterImpl {
    total: u64,
    _id: String,
}

#[agent_implementation]
impl FailingCounter for FailingCounterImpl {
    fn new(id: String) -> Self {
        Self { total: 0, _id: id }
    }

    fn add(&mut self, value: u64) {
        eprintln!("error log message");
        if value > 10 {
            panic!("value is too large");
        }
        self.total += value;
    }

    fn get(&self) -> u64 {
        self.total
    }
}

#[agent_definition(serial = true)]
trait ConstructorCalls {
    async fn new(name: String, self_call: bool) -> Self;
    fn increment(&mut self) -> u32;
}

struct ConstructorCallsImpl {
    count: u32,
}

#[agent_implementation]
impl ConstructorCalls for ConstructorCallsImpl {
    async fn new(name: String, self_call: bool) -> Self {
        let mut effect = CounterClient::upsert(format!("{name}-constructor-effect")).await;
        assert_eq!(effect.increment().await, 1);
        let mut this = ConstructorCallsClient::bind_self()
            .await
            .expect("bind constructor owner");
        if self_call {
            this.increment().await;
            panic!("constructor self-call unexpectedly returned");
        }
        this.schedule_increment(Datetime {
            seconds: 0,
            nanoseconds: 0,
        })
        .await
        .expect("schedule during construction");
        let promise = golem_rust::create_promise().await;
        println!("constructor-calls:promise:{}", promise.oplog_idx);
        golem_rust::await_promise(&promise).await;
        Self { count: 0 }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }
}

#[agent_definition(serial = true)]
trait ConstructorEffect {
    async fn new(name: String) -> Self;
    fn observed(&self) -> u32;
}

struct ConstructorEffectImpl {
    observed: u32,
}

#[agent_implementation]
impl ConstructorEffect for ConstructorEffectImpl {
    async fn new(name: String) -> Self {
        let mut effect = CounterClient::upsert(format!("{name}-constructor-effect")).await;
        Self {
            observed: effect.increment().await,
        }
    }

    fn observed(&self) -> u32 {
        self.observed
    }
}

mod constructor_probe {
    use golem_rust::agentic::{
        AgentInitiator, AgentInvocationResult, AgentParameterProbe, AgentParameterSchema,
        DirectAgentInput, ExclusiveAgent, ResolvedAgent, SnapshotData, SnapshotRestoreContext,
        custom_error, invalid_input_error, invalid_method_error,
    };
    use golem_rust::caller::InvocationContext;
    use golem_rust::golem_agentic::golem::agent::common::{
        AgentConstructor, AgentMethod, AgentMode, AgentType, AgentTypeKind, InputSchema,
        OutputSchema, Snapshotting,
    };
    use golem_rust::schema::wit::wire::AgentError;
    use golem_rust::schema::wit::{direct, wire};
    use golem_rust::{PromiseId, agent_client, agent_definition, agent_implementation};
    use std::marker::PhantomData;

    #[allow(dead_code)]
    #[agent_client(type_name = "ConstructorProbe")]
    trait ConstructorProbe {
        fn new(name: String, fail: bool, block: bool) -> Self;
        fn increment(&mut self) -> u32;
    }

    struct ConstructorProbeImpl {
        count: u32,
    }

    fn definition() -> AgentType {
        let mut schema = direct::WireSchemaBuilder::default();
        let parameters = vec![
            (&AgentParameterProbe::<String>(PhantomData)).parameter_schema("name", &mut schema),
            (&AgentParameterProbe::<bool>(PhantomData)).parameter_schema("fail", &mut schema),
            (&AgentParameterProbe::<bool>(PhantomData)).parameter_schema("block", &mut schema),
        ]
        .into_iter()
        .flatten()
        .collect();
        let output = <u32 as direct::WireSchema>::append_schema(&mut schema);
        let root = schema.push(wire::SchemaTypeBody::RecordType(vec![]));
        AgentType {
            type_name: "ConstructorProbe".to_string(),
            kind: AgentTypeKind::Regular,
            description: String::new(),
            source_language: "rust".to_string(),
            schema: schema.finish(root),
            constructor: AgentConstructor {
                name: Some("new".to_string()),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(parameters),
            },
            methods: vec![AgentMethod {
                name: "increment".to_string(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
                output_schema: OutputSchema::Single(output),
                http_endpoint: vec![],
                read_only: None,
            }],
            dependencies: vec![],
            mode: AgentMode::Durable,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled,
            config: vec![],
            a2a: None,
        }
    }

    // Macro-generated constructors return Self, so a public SDK initiator is
    // required to return an AgentError from initialization without trapping.
    struct ConstructorProbeInitiator;

    #[async_trait::async_trait(?Send)]
    impl AgentInitiator for ConstructorProbeInitiator {
        async fn initiate(
            &self,
            params: wire::SchemaValueTree,
            _context: InvocationContext,
        ) -> Result<ResolvedAgent, AgentError> {
            let (name, fail, block) = (|| {
                let mut input = DirectAgentInput::new(params)?;
                let name = input.take::<String>()?;
                let fail = input.take::<bool>()?;
                let block = input.take::<bool>()?;
                input.finish()?;
                Ok::<_, direct::WireError>((name, fail, block))
            })()
            .map_err(invalid_input_error)?;

            println!("constructor-probe:entered:{name}");
            if block {
                let promise = golem_rust::create_promise().await;
                println!("constructor-probe:promise:{}", promise.oplog_idx);
                golem_rust::await_promise(&promise).await;
            }
            if fail {
                println!("constructor-probe:failed:{name}");
                return Err(custom_error(format!("constructor-probe:rejected:{name}")));
            }
            println!("constructor-probe:initialized:{name}");
            Ok(ResolvedAgent::exclusive(ConstructorProbeImpl { count: 0 }))
        }

        async fn restore(
            &self,
            _snapshot: SnapshotData,
            _context: SnapshotRestoreContext,
        ) -> Result<ResolvedAgent, String> {
            Err("ConstructorProbe snapshots are disabled".to_string())
        }
    }

    #[async_trait::async_trait(?Send)]
    impl ExclusiveAgent for ConstructorProbeImpl {
        fn get_agent_id(&self) -> golem_rust::AgentId {
            golem_rust::agentic::get_agent_id()
        }

        async fn invoke(
            &mut self,
            method_name: String,
            input: wire::SchemaValueTree,
            _context: InvocationContext,
        ) -> Result<AgentInvocationResult, AgentError> {
            if method_name != "increment" {
                return Err(invalid_method_error(method_name));
            }
            DirectAgentInput::new(input)
                .and_then(DirectAgentInput::finish)
                .map_err(invalid_input_error)?;
            self.count += 1;
            Ok(AgentInvocationResult {
                value: Some(direct::encode(&self.count).map_err(invalid_input_error)?),
            })
        }

        fn get_definition(&self) -> AgentType {
            definition()
        }

        async fn save_snapshot_base(&self) -> Result<SnapshotData, String> {
            Err("ConstructorProbe snapshots are disabled".to_string())
        }
    }

    #[ctor::ctor]
    fn register_constructor_probe() {
        golem_rust::agentic::install_agent_exports();
        golem_rust::agentic::register_wire_agent_type(
            golem_rust::agentic::AgentTypeName("ConstructorProbe".to_string()),
            definition,
        );
        golem_rust::agentic::register_agent_initiator(
            "ConstructorProbe",
            std::sync::Arc::new(ConstructorProbeInitiator),
        );
    }

    #[agent_definition(serial = true)]
    trait ConstructorExitProbe {
        fn new(name: String) -> Self;
    }

    struct ConstructorExitProbeImpl;

    #[agent_implementation]
    impl ConstructorExitProbe for ConstructorExitProbeImpl {
        fn new(_name: String) -> Self {
            std::process::exit(0)
        }
    }

    #[agent_definition(serial = true)]
    trait ConstructorProbeParent {
        fn new(name: String) -> Self;
        async fn create_child(&self, name: String, fail: bool, block: bool) -> String;
        async fn create_child_result_then_wait(
            &self,
            name: String,
            fail: bool,
        ) -> Result<String, String>;
        async fn create_child_then_wait(
            &self,
            name: String,
            fail: bool,
            block: bool,
            promise_id: PromiseId,
        ) -> String;
    }

    struct ConstructorProbeParentImpl;

    #[agent_implementation]
    impl ConstructorProbeParent for ConstructorProbeParentImpl {
        fn new(_name: String) -> Self {
            Self
        }

        async fn create_child(&self, name: String, fail: bool, block: bool) -> String {
            let child = ConstructorProbeClient::upsert(name, fail, block)
                .await
                .expect("failed to create ConstructorProbe client");
            child
                .agent_id()
                .await
                .expect("failed to get the ConstructorProbe agent ID")
                .uuid
                .to_string()
        }

        async fn create_child_result_then_wait(
            &self,
            name: String,
            fail: bool,
        ) -> Result<String, String> {
            let result = match ConstructorProbeClient::upsert(name, fail, false).await {
                Ok(child) => child.agent_id().await.map(|id| id.uuid.to_string()),
                Err(error) => Err(error),
            }
            .map_err(|error| format!("{error:?}"));
            let promise = golem_rust::create_promise().await;
            println!("constructor-parent:promise:{}", promise.oplog_idx);
            golem_rust::blocking_await_promise(&promise);
            result
        }

        async fn create_child_then_wait(
            &self,
            name: String,
            fail: bool,
            block: bool,
            promise_id: PromiseId,
        ) -> String {
            let child = ConstructorProbeClient::upsert(name, fail, block)
                .await
                .expect("failed to create ConstructorProbe client");
            golem_rust::blocking_await_promise(&promise_id);
            child
                .agent_id()
                .await
                .expect("failed to get the ConstructorProbe agent ID")
                .uuid
                .to_string()
        }
    }
}
