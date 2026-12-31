use bytes::Bytes;
use golem_rust::agentic::{
    AgentStream, Cancelled, Config, InvocationContext, IsCancelled, spawn_local,
};
use golem_rust::bindings::golem::agent::host::{Datetime, RpcError, WasmRpc};
use golem_rust::bindings::golem::api::context::{AttributeValue, current_context, start_span};
use golem_rust::bindings::wasi::config::store as wasi_config;
use golem_rust::bindings::wasi::keyvalue::eventual::{Bucket, OutgoingValue, get, set};
use golem_rust::retry::{NamedPolicy, Policy, set_named_policy};
use golem_rust::secrets::GuestSecretHandle;
use golem_rust::{
    ConfigSchema, FromSchema, FromWire, IntoSchema, IntoWire, PromiseId, SchemaValue, Uuid,
    WireSchema, actor_definition, actor_implementation, agent_definition, agent_implementation,
    encode_schema_value, oplog_commit,
};
use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod gc_timing;
mod handle_probe;
mod http_router;
mod input_gc;

fn encode_single_parameter<T: IntoSchema>(
    value: T,
) -> golem_rust::schema::wit::wire::SchemaValueTree {
    encode_schema_value(&SchemaValue::Record {
        fields: vec![value.to_value()],
    })
    .expect("failed to encode RPC parameter")
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum State {
    Initial,
    Ongoing,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct Payload {
    pub field1: String,
    pub field2: Uuid,
    pub field3: State,
}

#[agent_definition(serial = true)]
pub trait RustParent {
    fn new(name: String) -> Self;

    async fn spawn_child(&self, data: String) -> Uuid;
    async fn call_ts_agent(&self, name: String) -> f64;
    async fn inspect_missing_rpc_type(&self) -> String;
    /// Looks up a `RustChild` by ID: "found", or the error of the lookup.
    async fn get_child_by_id(&self, agent_id: Uuid) -> String;
}

struct RustParentImpl {
    _name: String,
}

#[agent_implementation]
impl RustParent for RustParentImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn spawn_child(&self, data: String) -> Uuid {
        let uuid = Uuid::new_v4();
        let payload = Payload {
            field1: data,
            field2: uuid,
            field3: State::Initial,
        };
        let mut child = RustChildClient::upsert(uuid.clone()).await;
        child.set(payload).await;
        uuid
    }

    async fn call_ts_agent(&self, name: String) -> f64 {
        let client = SimpleChildAgentClient::upsert(name).await;
        client.value().await
    }

    async fn inspect_missing_rpc_type(&self) -> String {
        let constructor = encode_schema_value(&SchemaValue::Record { fields: Vec::new() })
            .expect("failed to encode empty RPC constructor");
        match WasmRpc::upsert("MissingReflectedType".into(), constructor).await {
            Ok(_) => "unexpected success".to_string(),
            Err(error) => format!("{error:?}"),
        }
    }

    async fn get_child_by_id(&self, agent_id: Uuid) -> String {
        match RustChildClient::get_by_id(&golem_rust::AgentId::new(agent_id)).await {
            Ok(_) => "found".to_string(),
            Err(error) => format!("{error:?}"),
        }
    }
}

#[agent_definition(serial = true)]
pub trait RustChild {
    fn new(id: Uuid) -> Self;
    fn set(&mut self, payload: Payload);
    fn get(&self) -> Option<Payload>;
}

struct RustChildImpl {
    _id: Uuid,
    payload: Option<Payload>,
}

#[agent_implementation]
impl RustChild for RustChildImpl {
    fn new(id: Uuid) -> Self {
        Self {
            _id: id,
            payload: None,
        }
    }

    fn set(&mut self, payload: Payload) {
        self.payload = Some(payload);
    }

    fn get(&self) -> Option<Payload> {
        self.payload.clone()
    }
}

#[agent_definition(serial = true)]
pub trait SimpleChildAgent {
    fn new(name: String) -> Self;
    fn value(&self) -> f64;
}
// implemented in `golem-it-agent-rpc`

#[agent_definition(serial = true)]
pub trait Counter {
    fn new(id: String) -> Self;
    fn get_value(&self) -> String;
}

struct CounterImpl {
    id: String,
}

#[agent_implementation]
impl Counter for CounterImpl {
    fn new(id: String) -> Self {
        Self { id }
    }

    fn get_value(&self) -> String {
        format!("counter-{}", self.id)
    }
}

// -- Scheduled invocation agents --

fn datetime_200ms_from_now() -> Datetime {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards");
    let scheduled = now + Duration::from_millis(200);
    Datetime {
        seconds: scheduled.as_secs() as i64,
        nanoseconds: scheduled.subsec_nanos(),
    }
}

#[agent_definition(serial = true)]
pub trait ScheduledInvocationServer {
    fn new(name: String) -> Self;
    fn inc_global_by(&mut self, value: u64);
    fn get_global_value(&self) -> u64;
}

struct ScheduledInvocationServerImpl {
    _name: String,
    global: u64,
}

#[agent_implementation]
impl ScheduledInvocationServer for ScheduledInvocationServerImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            global: 0,
        }
    }

    fn inc_global_by(&mut self, value: u64) {
        self.global += value;
    }

    fn get_global_value(&self) -> u64 {
        self.global
    }
}

/// Schedules `inc_global_by(1)` on itself from its constructor, at `seconds` since the epoch
#[agent_definition(serial = true)]
pub trait ConstructorSelfScheduler {
    async fn new(name: String, seconds: u64) -> Self;
    fn inc_global_by(&mut self, value: u64);
    fn get_global_value(&self) -> u64;
    async fn bind_and_schedule(&mut self) -> String;
    fn last_binding_id(&self) -> Option<String>;
}

struct ConstructorSelfSchedulerImpl {
    global: u64,
    last_binding_id: Option<String>,
}

#[agent_implementation]
impl ConstructorSelfScheduler for ConstructorSelfSchedulerImpl {
    async fn new(_name: String, seconds: u64) -> Self {
        assert!(
            matches!(
                RustParentClient::bind_self().await,
                Err(golem_rust::GolemReflectError::InvalidType(_))
            ),
            "self binding must reject another agent type"
        );
        let mut this = ConstructorSelfSchedulerClient::bind_self()
            .await
            .expect("bind current incarnation");
        assert_eq!(
            this.agent_id().await.expect("bound agent ID"),
            golem_rust::agentic::get_agent_id()
        );
        this.schedule_inc_global_by(
            1,
            Datetime {
                seconds: seconds as i64,
                nanoseconds: 0,
            },
        )
        .await
        .expect("failed to schedule an invocation on itself from the constructor");
        Self {
            global: 0,
            last_binding_id: None,
        }
    }

    fn inc_global_by(&mut self, value: u64) {
        self.global += value;
    }

    fn get_global_value(&self) -> u64 {
        self.global
    }

    async fn bind_and_schedule(&mut self) -> String {
        let mut this = ConstructorSelfSchedulerClient::bind_self()
            .await
            .expect("bind current incarnation");
        this.schedule_inc_global_by(
            7,
            Datetime {
                seconds: 0,
                nanoseconds: 0,
            },
        )
        .await
        .expect("schedule on bound incarnation");
        let id = this
            .agent_id()
            .await
            .expect("bound agent ID")
            .uuid
            .to_string();
        self.last_binding_id = Some(id.clone());
        id
    }

    fn last_binding_id(&self) -> Option<String> {
        self.last_binding_id.clone()
    }
}

#[agent_definition(serial = true)]
pub trait ScheduledInvocationClient {
    fn new(name: String) -> Self;

    /// Schedule inc_global_by on the server agent 200ms in the future
    async fn test1(&self, server_agent_name: String);

    /// Schedule inc_global_by on the server agent 200ms in the future, then cancel it
    async fn test2(&self, server_agent_name: String);

    /// Schedule inc_global_by on self 200ms in the future
    async fn test3(&mut self);

    /// Schedules `inc_global_by(17)` on the server and keeps the ID of the invocation
    async fn schedule_at(&mut self, server_agent_name: String, seconds: u64, nanoseconds: u32);
    /// Cancels the kept invocation through a handle rebuilt from its ID
    async fn cancel_scheduled(&self) -> bool;
    /// The ID of the invocation kept by `schedule_at`, in its text form
    fn scheduled_invocation_id(&self) -> Option<String>;

    /// Schedules `inc(hold_ms)` on a new ephemeral target and keeps the ID of the invocation
    async fn schedule_ephemeral_at(
        &mut self,
        target_name: String,
        hold_ms: u64,
        seconds: u64,
        nanoseconds: u32,
    );
    /// Constructor and `inc` effect counts of the ephemeral targets named `target_name`
    async fn read_effects(&self, target_name: String) -> (u64, u64);

    fn inc_global_by(&mut self, value: u64);
    fn get_global_value(&self) -> u64;
}

struct ScheduledInvocationClientImpl {
    _name: String,
    global: u64,
    scheduled: Option<golem_rust::OwnedInvocationId>,
}

#[agent_implementation]
impl ScheduledInvocationClient for ScheduledInvocationClientImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            global: 0,
            scheduled: None,
        }
    }

    async fn test1(&self, server_agent_name: String) {
        let mut server = ScheduledInvocationServerClient::upsert(server_agent_name).await;
        let scheduled_for = datetime_200ms_from_now();
        server
            .schedule_inc_global_by(1, scheduled_for)
            .await
            .expect("failed to schedule invocation");
    }

    async fn test2(&self, server_agent_name: String) {
        let mut server = ScheduledInvocationServerClient::upsert(server_agent_name).await;
        let scheduled_for = datetime_200ms_from_now();
        let invocation = server
            .schedule_inc_global_by(1, scheduled_for)
            .await
            .expect("failed to schedule invocation");
        assert!(
            invocation
                .cancel()
                .await
                .expect("failed to cancel the scheduled invocation"),
            "a scheduled invocation that has not started must be cancellable"
        );
    }

    async fn test3(&mut self) {
        let mut self_client = ScheduledInvocationClientClient::upsert(self._name.clone()).await;
        let scheduled_for = datetime_200ms_from_now();
        self_client
            .schedule_inc_global_by(1, scheduled_for)
            .await
            .expect("failed to schedule invocation");
    }

    async fn schedule_at(&mut self, server_agent_name: String, seconds: u64, nanoseconds: u32) {
        let mut server = ScheduledInvocationServerClient::upsert(server_agent_name).await;
        let invocation = server
            .schedule_inc_global_by(
                17,
                Datetime {
                    seconds: seconds as i64,
                    nanoseconds,
                },
            )
            .await
            .expect("failed to schedule invocation");
        self.scheduled = Some(invocation.id().clone());
    }

    async fn cancel_scheduled(&self) -> bool {
        let id = self.scheduled.as_ref().expect("no scheduled invocation");
        golem_rust::Invocation::<()>::get(id)
            .cancel()
            .await
            .expect("failed to cancel the scheduled invocation")
    }

    fn scheduled_invocation_id(&self) -> Option<String> {
        self.scheduled.as_ref().map(ToString::to_string)
    }

    async fn schedule_ephemeral_at(
        &mut self,
        target_name: String,
        hold_ms: u64,
        seconds: u64,
        nanoseconds: u32,
    ) {
        let target = ScheduledEphemeralTargetClient::upsert(target_name).await;
        let invocation = target
            .schedule_inc(
                hold_ms,
                Datetime {
                    seconds: seconds as i64,
                    nanoseconds,
                },
            )
            .await
            .expect("failed to schedule ephemeral invocation");
        self.scheduled = Some(invocation.id().clone());
    }

    async fn read_effects(&self, target_name: String) -> (u64, u64) {
        (
            read_effect(&format!("constructed:{target_name}")).await,
            read_effect(&format!("inc:{target_name}")).await,
        )
    }

    fn inc_global_by(&mut self, value: u64) {
        self.global += value;
    }

    fn get_global_value(&self) -> u64 {
        self.global
    }
}

const SCHEDULED_EPHEMERAL_EFFECTS: &str = "scheduled-ephemeral-effects";

async fn read_effect(key: &str) -> u64 {
    let bucket = Bucket::open_bucket(SCHEDULED_EPHEMERAL_EFFECTS).unwrap();
    get(&bucket, key.to_string())
        .await
        .unwrap()
        .map(|value| {
            String::from_utf8(value.incoming_value_consume_sync().unwrap())
                .unwrap()
                .parse()
                .unwrap()
        })
        .unwrap_or(0)
}

async fn record_effect(key: &str) {
    let next = read_effect(key).await + 1;
    let bucket = Bucket::open_bucket(SCHEDULED_EPHEMERAL_EFFECTS).unwrap();
    let value = OutgoingValue::new_outgoing_value();
    value
        .outgoing_value_write_body_sync(next.to_string().as_bytes())
        .unwrap();
    set(&bucket, key.to_string(), &value).await.unwrap();
}

/// Counts its constructor and `inc` runs in key-value storage, which survives the agent.
#[agent_definition(mode = "ephemeral", serial = true)]
pub trait ScheduledEphemeralTarget {
    async fn new(name: String) -> Self;
    /// Counts the run, then waits `hold_ms` before returning
    async fn inc(&self, hold_ms: u64);
}

struct ScheduledEphemeralTargetImpl {
    name: String,
}

#[agent_implementation]
impl ScheduledEphemeralTarget for ScheduledEphemeralTargetImpl {
    async fn new(name: String) -> Self {
        record_effect(&format!("constructed:{name}")).await;
        Self { name }
    }

    async fn inc(&self, hold_ms: u64) {
        record_effect(&format!("inc:{}", self.name)).await;
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(hold_ms * 1_000_000).await;
    }
}

fn agent_stream<T: IntoWire + FromWire + 'static>(values: Vec<T>) -> AgentStream<T> {
    let (mut writer, stream) = AgentStream::new();
    spawn_local(async move {
        let _ = writer.write_all(values).await;
        let _ = writer.close().await;
    });
    stream
}

fn agent_error_stream() -> AgentStream<u32> {
    let (mut writer, output) = AgentStream::new();
    spawn_local(async move {
        writer.write_one(1).await.unwrap();
        let value = golem_rust::schema::try_into_typed_schema_value(&73u32).unwrap();
        writer
            .finish(Err(golem_rust::agentic::StreamError::Failed(Box::new(
                value,
            ))))
            .await
            .unwrap();
    });
    output
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct NestedStreamInput {
    pub labels: AgentStream<String>,
    pub values: Option<AgentStream<u32>>,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct NestedStreamItem {
    pub label: String,
    pub values: AgentStream<u32>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct StreamingRpcReport {
    pub input_only: Vec<u32>,
    pub output_only: Vec<u32>,
    pub simultaneous: Vec<u32>,
    pub nested_labels: Vec<String>,
    pub nested_values: Vec<u32>,
    pub nested_item_labels: Vec<String>,
    pub nested_item_values: Vec<Vec<u32>>,
    pub first_sibling: Vec<String>,
    pub second_sibling: Vec<u32>,
    pub after_consumer_drop: u64,
}

#[derive(ConfigSchema)]
pub struct ConfiguredRpcTargetConfig {
    pub label: String,
    pub count: u32,
}

#[agent_definition(serial = true)]
pub trait ConfiguredRpcTarget {
    fn new(name: String, #[agent_config] config: Config<ConfiguredRpcTargetConfig>) -> Self;

    fn describe(&self) -> (String, String, u32);
}

struct ConfiguredRpcTargetImpl {
    name: String,
    config: Config<ConfiguredRpcTargetConfig>,
}

#[agent_implementation]
impl ConfiguredRpcTarget for ConfiguredRpcTargetImpl {
    fn new(name: String, #[agent_config] config: Config<ConfiguredRpcTargetConfig>) -> Self {
        Self { name, config }
    }

    fn describe(&self) -> (String, String, u32) {
        let config = self.config.get().expect("config access should be allowed");
        (self.name.clone(), config.label.clone(), config.count)
    }
}

#[agent_definition(serial = true)]
pub trait StreamingRpcTarget {
    fn new(name: String) -> Self;

    async fn consume(&self, input: AgentStream<u32>) -> Vec<u32>;
    async fn fail_with_retries(&self, input: AgentStream<u32>) -> Vec<u32>;
    async fn exit_after_input(&self, input: AgentStream<u32>) -> Vec<u32>;
    async fn observe_input_terminal(
        &mut self,
        input: AgentStream<u32>,
        gate: PromiseId,
    ) -> Result<u64, String>;
    /// Polls an awaited `inc_by(1)` call on `RpcCounter` once, drops it, and returns a declared
    /// error. The stream in its declared result makes the method record its result after its
    /// background work drained.
    async fn drop_awaited_call_then_return_error(
        &self,
        counter_name: String,
    ) -> Result<AgentStream<u32>, String>;
    fn produce_drop_probe(&mut self, gate: PromiseId) -> AgentStream<u32>;
    /// Returns its stream only when `gate` opens, and expects that the stream has no reader.
    async fn return_drop_probe_after_gate(&mut self, gate: PromiseId) -> AgentStream<u32>;
    async fn consume_before_timer(&mut self, input: AgentStream<u32>) -> Vec<u32>;
    async fn consume_bytes_before_timer(&mut self, input: AgentStream<u8>) -> Vec<u8>;
    async fn consume_nested_before_timer(
        &mut self,
        input: NestedStreamInput,
    ) -> (Vec<String>, Vec<u32>);
    async fn consume_strings(&self, input: AgentStream<String>) -> Vec<String>;
    async fn drop_input(&self, input: AgentStream<u32>) -> u64;
    async fn drop_input_u64(&self, input: AgentStream<u64>) -> u64;
    async fn hold_input(&self, input: AgentStream<u32>) -> u64;
    async fn consume_prefix(&mut self, input: AgentStream<u32>, gate: PromiseId) -> Vec<u32>;
    fn consume_in_background(&mut self, input: AgentStream<u32>, gate: PromiseId) -> u64;
    fn consume_until_failure_in_background(
        &mut self,
        input: AgentStream<u32>,
        gate: PromiseId,
    ) -> u64;
    fn forward_in_background(&mut self, input: AgentStream<u32>, gate: PromiseId) -> u64;
    fn observed_input(&self) -> Vec<u32>;
    fn retain_input(&mut self, input: AgentStream<u32>, gate: PromiseId) -> u64;
    async fn read_retained_input(&mut self) -> Result<Option<u32>, String>;
    fn optional_output(&self) -> Option<AgentStream<u32>>;
    fn produce(&self, values: Vec<u32>) -> AgentStream<u32>;
    fn produce_context_stream(&self, gate: PromiseId) -> AgentStream<(String, String, String)>;
    fn produce_binary_chunks(&self, chunk_count: u32, chunk_size: u32) -> AgentStream<Bytes>;
    fn transform(&self, input: AgentStream<u32>) -> AgentStream<u32>;
    async fn consume_bytes(&self, input: AgentStream<u8>) -> Vec<u8>;
    fn produce_bytes(&self, values: Vec<u8>) -> AgentStream<u8>;
    fn produce_byte_then_wait(&self) -> AgentStream<u8>;
    fn produce_after_timer(&self) -> AgentStream<u32>;
    fn produce_bytes_after_prefix_timer(&self) -> AgentStream<u8>;
    fn produce_nested_after_prefix_timer(&self) -> AgentStream<NestedStreamItem>;
    fn produce_then_spin(&self, input: AgentStream<u32>) -> AgentStream<u32>;
    fn produce_many_bytes(&self, count: u32) -> AgentStream<u8>;
    fn transform_bytes(&self, input: AgentStream<u8>) -> AgentStream<u8>;
    fn transform_binary(&self, input: AgentStream<Bytes>) -> AgentStream<Bytes>;
    async fn consume_binary_chunks(&self, input: AgentStream<Bytes>) -> Vec<u64>;
    async fn consume_nested(&self, input: NestedStreamInput) -> (Vec<String>, Vec<u32>);
    fn produce_scalar_and_stream(&self) -> (String, AgentStream<u32>);
    fn produce_nested_items(&self) -> AgentStream<NestedStreamItem>;
    fn produce_nested_siblings(
        &self,
    ) -> (AgentStream<NestedStreamItem>, AgentStream<NestedStreamItem>);
    fn produce_siblings(&self) -> (AgentStream<String>, AgentStream<u32>);
    async fn create_output_gate(&self) -> PromiseId;
    fn produce_gated_siblings(&self, gate: PromiseId) -> (AgentStream<String>, AgentStream<u32>);
    fn benchmark_output(&self, length: u32, domain: u32) -> AgentStream<u32>;
    fn benchmark_gated_output(&self, length: u32, domain: u32, gate: PromiseId)
    -> AgentStream<u32>;
    fn benchmark_gated_siblings(
        &self,
        length: u32,
        left_gate: PromiseId,
        right_gate: PromiseId,
    ) -> (AgentStream<u32>, AgentStream<u32>);
    fn benchmark_gated_nested_siblings(
        &self,
        length: u32,
        left_gate: PromiseId,
        right_gate: PromiseId,
    ) -> (AgentStream<NestedStreamItem>, AgentStream<NestedStreamItem>);
    fn produce_sibling_error(&self) -> (AgentStream<u32>, AgentStream<u32>);
    fn produce_error(&self) -> AgentStream<u32>;
    fn produce_outcome(&self, kind: u8) -> AgentStream<u32>;
    fn forward_outcome(&self, input: AgentStream<u32>) -> AgentStream<u32>;
    fn ping(&self) -> u64;
    fn increment_scalar(&mut self) -> u64;
    fn increment_stream(&mut self) -> AgentStream<u64>;
    async fn increment_stream_input(&mut self, input: AgentStream<u64>) -> AgentStream<u64>;
    fn increment_gated_stream(&mut self, gate: PromiseId) -> AgentStream<u64>;
    fn increment_many_stream(&mut self) -> AgentStream<u64>;
    fn scalar_value(&self) -> u64;
    fn noop(&self);
}

struct StreamingRpcTargetImpl {
    _name: String,
    scalar: u64,
    retained_input: Option<AgentStream<u32>>,
    observed_input: Rc<RefCell<Vec<u32>>>,
}

#[agent_implementation]
impl StreamingRpcTarget for StreamingRpcTargetImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            scalar: 0,
            retained_input: None,
            observed_input: Rc::new(RefCell::new(Vec::new())),
        }
    }

    async fn consume_prefix(&mut self, mut input: AgentStream<u32>, gate: PromiseId) -> Vec<u32> {
        self.scalar += 1;
        golem_rust::await_promise(&gate).await;
        vec![
            input.next().await.unwrap().unwrap(),
            input.next().await.unwrap().unwrap(),
        ]
    }

    fn consume_in_background(&mut self, mut input: AgentStream<u32>, gate: PromiseId) -> u64 {
        self.scalar += 1;
        let observed = self.observed_input.clone();
        spawn_local(async move {
            golem_rust::await_promise(&gate).await;
            while let Some(item) = input.next().await {
                observed.borrow_mut().push(item.unwrap());
            }
        });
        self.scalar
    }

    fn consume_until_failure_in_background(
        &mut self,
        mut input: AgentStream<u32>,
        gate: PromiseId,
    ) -> u64 {
        self.scalar += 1;
        let observed = self.observed_input.clone();
        spawn_local(async move {
            golem_rust::await_promise(&gate).await;
            while let Some(Ok(item)) = input.next().await {
                observed.borrow_mut().push(item);
            }
        });
        self.scalar
    }

    fn forward_in_background(&mut self, input: AgentStream<u32>, gate: PromiseId) -> u64 {
        self.scalar += 1;
        let observed = self.observed_input.clone();
        let target = format!("{}-forwarded-input", self._name);
        spawn_local(async move {
            golem_rust::await_promise(&gate).await;
            let values = StreamingRpcTargetClient::upsert(target)
                .await
                .consume(input)
                .await;
            observed.borrow_mut().extend(values);
        });
        self.scalar
    }

    fn observed_input(&self) -> Vec<u32> {
        self.observed_input.borrow().clone()
    }

    fn retain_input(&mut self, input: AgentStream<u32>, gate: PromiseId) -> u64 {
        self.retained_input = Some(input);
        spawn_local(async move {
            golem_rust::await_promise(&gate).await;
        });
        73
    }

    async fn read_retained_input(&mut self) -> Result<Option<u32>, String> {
        match self.retained_input.as_mut().unwrap().next().await {
            Some(Ok(value)) => Ok(Some(value)),
            Some(Err(error)) => Err(format!("{error:?}")),
            None => Ok(None),
        }
    }

    fn optional_output(&self) -> Option<AgentStream<u32>> {
        None
    }

    async fn consume(&self, input: AgentStream<u32>) -> Vec<u32> {
        input
            .collect()
            .await
            .expect("failed to consume input stream")
    }

    async fn fail_with_retries(&self, input: AgentStream<u32>) -> Vec<u32> {
        let port = std::env::var("SESSION_FAILURE_RETRY_PORT").unwrap();
        let _ = wasi_fetch::Client::new()
            .post(&format!("http://localhost:{port}/session-failure"))
            .send()
            .await
            .expect("session failure after exhausted HTTP retry policy");
        drop(input);
        panic!("the failing HTTP endpoint unexpectedly succeeded")
    }

    async fn exit_after_input(&self, input: AgentStream<u32>) -> Vec<u32> {
        input
            .collect()
            .await
            .expect("failed to consume input stream");
        std::process::exit(0)
    }

    async fn observe_input_terminal(
        &mut self,
        mut input: AgentStream<u32>,
        gate: PromiseId,
    ) -> Result<u64, String> {
        self.scalar += 1;
        assert_eq!(input.next().await, Some(Ok(17)));
        golem_rust::await_promise(&gate).await;
        let result = match input.next().await {
            None => Ok(self.scalar),
            Some(Err(error)) => Err(format!("{error:?}")),
            Some(Ok(value)) => panic!("unexpected second item: {value}"),
        };
        assert_eq!(input.next().await, None);
        result
    }

    async fn drop_awaited_call_then_return_error(
        &self,
        counter_name: String,
    ) -> Result<AgentStream<u32>, String> {
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        let mut call = Box::pin(rpc.invoke_and_await(
            "inc_by".to_string(),
            encode_single_parameter(1u64),
            None,
        ));
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending()))
                .await;
        Err(format!("dropped a pending awaited call: {pending}"))
    }

    fn produce_drop_probe(&mut self, gate: PromiseId) -> AgentStream<u32> {
        self.scalar += 1;
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            writer.write_one(17).await.unwrap();
            golem_rust::await_promise(&gate).await;
            assert_eq!(
                writer.write_one(29).await.unwrap_err(),
                "agent stream reader was dropped"
            );
        });
        output
    }

    async fn return_drop_probe_after_gate(&mut self, gate: PromiseId) -> AgentStream<u32> {
        self.scalar += 1;
        golem_rust::await_promise(&gate).await;
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            assert_eq!(
                writer.write_one(29).await.unwrap_err(),
                "agent stream reader was dropped"
            );
        });
        output
    }

    async fn consume_strings(&self, input: AgentStream<String>) -> Vec<String> {
        input
            .collect()
            .await
            .expect("failed to consume string input stream")
    }

    async fn consume_before_timer(&mut self, input: AgentStream<u32>) -> Vec<u32> {
        self.scalar += 1;
        let values = self.consume(input).await;
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
        values
    }

    async fn consume_bytes_before_timer(&mut self, input: AgentStream<u8>) -> Vec<u8> {
        self.scalar += 1;
        let values = self.consume_bytes(input).await;
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
        values
    }

    async fn consume_nested_before_timer(
        &mut self,
        input: NestedStreamInput,
    ) -> (Vec<String>, Vec<u32>) {
        self.scalar += 1;
        let values = self.consume_nested(input).await;
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
        values
    }

    async fn drop_input(&self, input: AgentStream<u32>) -> u64 {
        drop(input);
        42
    }

    async fn drop_input_u64(&self, input: AgentStream<u64>) -> u64 {
        drop(input);
        42
    }

    async fn hold_input(&self, input: AgentStream<u32>) -> u64 {
        let _input = input;
        std::future::pending().await
    }

    fn produce(&self, values: Vec<u32>) -> AgentStream<u32> {
        agent_stream(values)
    }

    fn produce_context_stream(&self, gate: PromiseId) -> AgentStream<(String, String, String)> {
        let snapshot = || {
            let context = current_context();
            let Some(AttributeValue::String(name)) = context.get_attribute("name", false) else {
                panic!("current span has no name");
            };
            (context.trace_id(), context.span_id(), name)
        };
        let before_return = snapshot();
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            writer.write_one(before_return).await.unwrap();
            golem_rust::await_promise(&gate).await;
            writer.write_one(snapshot()).await.unwrap();
            let span = start_span("stream-child");
            writer.write_one(snapshot()).await.unwrap();
            span.finish();
            writer.write_one(snapshot()).await.unwrap();
            writer.close().await.unwrap();
        });
        output
    }

    fn produce_binary_chunks(&self, chunk_count: u32, chunk_size: u32) -> AgentStream<Bytes> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            for index in 0..chunk_count {
                writer
                    .write_one(Bytes::from(vec![(index % 251) as u8; chunk_size as usize]))
                    .await
                    .expect("failed to write benchmark chunk");
            }
            writer.close().await.unwrap();
        });
        output
    }

    fn transform(&self, mut input: AgentStream<u32>) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            while let Some(value) = input.next().await {
                let value = value.expect("failed to consume transform input");
                writer
                    .write_one(value * 10)
                    .await
                    .expect("failed to write transformed value");
            }
            writer.close().await.unwrap();
        });
        output
    }

    async fn consume_bytes(&self, input: AgentStream<u8>) -> Vec<u8> {
        input
            .collect()
            .await
            .expect("failed to consume byte input stream")
    }

    fn produce_bytes(&self, values: Vec<u8>) -> AgentStream<u8> {
        agent_stream(values)
    }

    fn produce_byte_then_wait(&self) -> AgentStream<u8> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(1)
                .await
                .expect("failed to write byte before waiting");
            std::future::pending::<()>().await;
        });
        output
    }

    fn produce_after_timer(&self) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
            for value in [23, 169, 7] {
                writer
                    .write_one(value)
                    .await
                    .expect("failed to write delayed output");
            }
            writer.close().await.unwrap();
        });
        output
    }

    fn produce_bytes_after_prefix_timer(&self) -> AgentStream<u8> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            writer.write_one(23).await.unwrap();
            writer.write_one(169).await.unwrap();
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
            writer.write_one(7).await.unwrap();
            writer.write_one(201).await.unwrap();
            writer.close().await.unwrap();
        });
        output
    }

    fn produce_nested_after_prefix_timer(&self) -> AgentStream<NestedStreamItem> {
        let (mut writer, output) = AgentStream::new();
        let (mut nested_writer, nested) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(NestedStreamItem {
                    label: "asymmetric".to_string(),
                    values: nested,
                })
                .await
                .unwrap();
            nested_writer.write_one(169).await.unwrap();
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
            nested_writer.write_one(7).await.unwrap();
            nested_writer.write_one(201).await.unwrap();
            nested_writer.close().await.unwrap();
            writer.close().await.unwrap();
        });
        output
    }

    fn produce_then_spin(&self, mut input: AgentStream<u32>) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            assert_eq!(input.next().await, Some(Ok(7)));
            writer.write_one(7).await.expect("output attached");
            assert_eq!(input.next().await, Some(Ok(8)));
            writer.write_one(8).await.expect("output attached");
            let mut value = 0u64;
            loop {
                value = std::hint::black_box(value.wrapping_add(1));
            }
        });
        output
    }

    fn produce_many_bytes(&self, count: u32) -> AgentStream<u8> {
        agent_stream((0..count).map(|value| value as u8).collect())
    }

    fn transform_bytes(&self, mut input: AgentStream<u8>) -> AgentStream<u8> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            while let Some(value) = input.next().await {
                let value = value.expect("failed to consume byte transform input");
                writer
                    .write_one(value)
                    .await
                    .expect("failed to write transformed byte");
            }
            writer.close().await.unwrap();
        });
        output
    }

    fn transform_binary(&self, mut input: AgentStream<Bytes>) -> AgentStream<Bytes> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            while let Some(value) = input.next().await {
                let value = value.expect("failed to consume binary transform input");
                writer
                    .write_one(value)
                    .await
                    .expect("failed to write transformed binary value");
            }
            writer.close().await.unwrap();
        });
        output
    }

    async fn consume_binary_chunks(&self, input: AgentStream<Bytes>) -> Vec<u64> {
        input
            .collect()
            .await
            .expect("failed to consume binary input")
            .into_iter()
            .map(|chunk| chunk.len() as u64)
            .collect()
    }

    async fn consume_nested(&self, input: NestedStreamInput) -> (Vec<String>, Vec<u32>) {
        let labels = input
            .labels
            .collect()
            .await
            .expect("failed to consume nested labels");
        let values = match input.values {
            Some(values) => values
                .collect()
                .await
                .expect("failed to consume nested values"),
            None => Vec::new(),
        };
        (labels, values)
    }

    fn produce_scalar_and_stream(&self) -> (String, AgentStream<u32>) {
        ("metadata".to_string(), agent_stream(vec![11, 12]))
    }

    fn produce_nested_items(&self) -> AgentStream<NestedStreamItem> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(NestedStreamItem {
                    label: "first".to_string(),
                    values: agent_stream(vec![1, 2]),
                })
                .await
                .expect("failed to write first nested stream item");
            writer
                .write_one(NestedStreamItem {
                    label: "second".to_string(),
                    values: agent_stream(vec![3, 4, 5]),
                })
                .await
                .expect("failed to write second nested stream item");
            writer.close().await.unwrap();
        });
        output
    }

    fn produce_nested_siblings(
        &self,
    ) -> (AgentStream<NestedStreamItem>, AgentStream<NestedStreamItem>) {
        let (mut left_writer, left) = AgentStream::new();
        let (mut right_writer, right) = AgentStream::new();
        spawn_local(async move {
            left_writer
                .write_one(NestedStreamItem {
                    label: "left".to_string(),
                    values: agent_stream(vec![1, 2]),
                })
                .await
                .expect("failed to write left nested sibling");
            left_writer.close().await.unwrap();
        });
        spawn_local(async move {
            right_writer
                .write_one(NestedStreamItem {
                    label: "right".to_string(),
                    values: agent_stream(vec![10, 20, 30]),
                })
                .await
                .expect("failed to write right nested sibling");
            right_writer.close().await.unwrap();
        });
        (left, right)
    }

    fn produce_siblings(&self) -> (AgentStream<String>, AgentStream<u32>) {
        (
            agent_stream(vec!["a".to_string(), "b".to_string()]),
            agent_stream((0..64).collect()),
        )
    }

    async fn create_output_gate(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    fn produce_gated_siblings(&self, gate: PromiseId) -> (AgentStream<String>, AgentStream<u32>) {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            writer.write_all(0..16).await.unwrap();
            golem_rust::await_promise(&gate).await;
            writer.write_all(16..64).await.unwrap();
            writer.close().await.unwrap();
        });
        (agent_stream(vec!["a".to_string(), "b".to_string()]), stream)
    }

    fn benchmark_output(&self, length: u32, domain: u32) -> AgentStream<u32> {
        agent_stream((0..length).map(|index| domain + index * 3).collect())
    }

    fn benchmark_gated_output(
        &self,
        length: u32,
        domain: u32,
        gate: PromiseId,
    ) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            let prefix = (length / 4).clamp(1, 8).min(length);
            for index in 0..length {
                if index == prefix {
                    golem_rust::await_promise(&gate).await;
                }
                writer.write_one(domain + index * 3).await.unwrap();
            }
            writer.close().await.unwrap();
        });
        output
    }

    fn benchmark_gated_siblings(
        &self,
        length: u32,
        left_gate: PromiseId,
        right_gate: PromiseId,
    ) -> (AgentStream<u32>, AgentStream<u32>) {
        (
            self.benchmark_gated_output(length, 1000, left_gate),
            self.benchmark_gated_output(length + 3, 100_000, right_gate),
        )
    }

    fn benchmark_gated_nested_siblings(
        &self,
        length: u32,
        left_gate: PromiseId,
        right_gate: PromiseId,
    ) -> (AgentStream<NestedStreamItem>, AgentStream<NestedStreamItem>) {
        let (left, right) = self.benchmark_gated_siblings(length, left_gate, right_gate);
        (
            agent_stream(vec![NestedStreamItem {
                label: "left".to_string(),
                values: left,
            }]),
            agent_stream(vec![NestedStreamItem {
                label: "right".to_string(),
                values: right,
            }]),
        )
    }

    fn produce_sibling_error(&self) -> (AgentStream<u32>, AgentStream<u32>) {
        (agent_error_stream(), agent_stream((0..64).collect()))
    }

    fn produce_error(&self) -> AgentStream<u32> {
        agent_error_stream()
    }

    fn produce_outcome(&self, kind: u8) -> AgentStream<u32> {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            writer.write_all([17, 29]).await.unwrap();
            match kind {
                0 => {
                    let value = golem_rust::schema::try_into_typed_schema_value(&73u32).unwrap();
                    writer
                        .finish(Err(golem_rust::agentic::StreamError::Failed(Box::new(
                            value,
                        ))))
                        .await
                        .unwrap();
                }
                1 => drop(writer),
                2 => {
                    drop(writer);
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(5_000_000).await;
                    panic!("producer trapped after dropping its writer");
                }
                3 => {
                    let _ = writer
                        .finish(Err(golem_rust::agentic::StreamError::Cancelled))
                        .await;
                }
                _ => writer.close().await.unwrap(),
            }
        });
        stream
    }

    fn forward_outcome(&self, input: AgentStream<u32>) -> AgentStream<u32> {
        input
    }

    fn ping(&self) -> u64 {
        42
    }

    fn increment_scalar(&mut self) -> u64 {
        self.scalar += 1;
        self.scalar
    }

    fn increment_stream(&mut self) -> AgentStream<u64> {
        self.scalar += 1;
        agent_stream(vec![self.scalar])
    }

    async fn increment_stream_input(&mut self, input: AgentStream<u64>) -> AgentStream<u64> {
        assert_eq!(input.collect().await.unwrap(), vec![13, 29]);
        self.increment_stream()
    }

    fn increment_gated_stream(&mut self, gate: PromiseId) -> AgentStream<u64> {
        self.scalar += 1;
        let value = self.scalar;
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            writer.write_one(value).await.unwrap();
            golem_rust::await_promise(&gate).await;
            writer.write_one(value).await.unwrap();
            writer.close().await.unwrap();
        });
        stream
    }

    fn increment_many_stream(&mut self) -> AgentStream<u64> {
        self.scalar += 1;
        agent_stream(std::iter::repeat_n(self.scalar, 10_000).collect())
    }

    fn scalar_value(&self) -> u64 {
        self.scalar
    }

    fn noop(&self) {}
}

#[agent_definition(mode = "ephemeral", serial = true)]
pub trait EphemeralStreamingRpcTarget {
    fn new(name: String) -> Self;

    fn transform(&self, input: AgentStream<u32>) -> AgentStream<u32>;
    fn produce_siblings(&self) -> (AgentStream<String>, AgentStream<u32>);
    async fn produce_gated_siblings(&self) -> (PromiseId, AgentStream<String>, AgentStream<u32>);
    fn produce_then_spin(&self, input: AgentStream<u32>) -> AgentStream<u32>;
    async fn hold_input(&self, input: AgentStream<u32>) -> u64;
    fn spin(&self) -> u64;
}

struct EphemeralStreamingRpcTargetImpl {
    inner: StreamingRpcTargetImpl,
}

#[agent_implementation]
impl EphemeralStreamingRpcTarget for EphemeralStreamingRpcTargetImpl {
    fn new(name: String) -> Self {
        Self {
            inner: StreamingRpcTargetImpl::new(name),
        }
    }

    fn transform(&self, input: AgentStream<u32>) -> AgentStream<u32> {
        self.inner.transform(input)
    }

    fn produce_siblings(&self) -> (AgentStream<String>, AgentStream<u32>) {
        self.inner.produce_siblings()
    }

    async fn produce_gated_siblings(&self) -> (PromiseId, AgentStream<String>, AgentStream<u32>) {
        let gate = golem_rust::create_promise().await;
        let (strings, numbers) = self.inner.produce_gated_siblings(gate.clone());
        (gate, strings, numbers)
    }

    fn produce_then_spin(&self, input: AgentStream<u32>) -> AgentStream<u32> {
        self.inner.produce_then_spin(input)
    }

    async fn hold_input(&self, input: AgentStream<u32>) -> u64 {
        let _input = input;
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(30_000_000_000).await;
        42
    }

    fn spin(&self) -> u64 {
        let mut value = 0u64;
        loop {
            value = std::hint::black_box(value.wrapping_add(1));
        }
    }
}

#[agent_definition(serial = true)]
pub trait StreamingRpcCaller {
    fn new(name: String) -> Self;

    async fn run(&self) -> StreamingRpcReport;
    async fn run_ephemeral(&self, synchronous: bool) -> Vec<u32>;
    async fn benchmark_producer(
        &self,
        chunk_count: u32,
        chunk_size: u32,
    ) -> StreamingRpcBenchmarkResult;
    async fn create_input_gate(&self) -> PromiseId;
    async fn recover_input_after_caller_crash(&self, gate: PromiseId) -> Vec<u32>;
    async fn recover_cancelled_output(
        &self,
        source_gate: PromiseId,
        resume_gate: PromiseId,
        after_delivery: bool,
        pending_gate: Option<PromiseId>,
    ) -> Vec<u32>;
    async fn recover_ready_output(
        &self,
        source_gate: PromiseId,
        cancel_gate: PromiseId,
        resume_gate: PromiseId,
    ) -> Vec<u32>;
    async fn transfer_input_after_timer(&self) -> Vec<u32>;
    async fn fork_drop_inherited_output(
        &self,
        gate: PromiseId,
        original_agent_id: String,
        forwarded_drop: bool,
    ) -> Vec<u64>;
    async fn drop_new_increment_output(&self);
    async fn drop_gated_output(&self, gate: PromiseId) -> u64;
    async fn call_drop_awaited_call_then_return_error(&self, counter_name: String) -> String;
    async fn streaming_increment(&self, synchronous: bool) -> Vec<u64>;
    async fn call_producer_error(&self) -> Vec<u32>;
    async fn catch_producer_outcome(&self, kind: u8) -> Vec<u32>;
    async fn call_producer_error_after_gate(&self, gate: PromiseId) -> Vec<u32>;
    async fn call_stream_free(&self) -> u64;
    async fn collect_context_stream(&self, gate: PromiseId) -> Vec<(String, String, String)>;
    async fn call_stream_free_while_fetching(&self, host: String, port: u16) -> u64;
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct StreamingRpcBenchmarkResult {
    pub first_chunk_nanos: u64,
    pub total_nanos: u64,
    pub chunks_read: u32,
}

struct StreamingRpcCallerImpl {
    name: String,
}

#[agent_implementation]
impl StreamingRpcCaller for StreamingRpcCallerImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    async fn run_ephemeral(&self, synchronous: bool) -> Vec<u32> {
        let input = agent_stream(vec![2, 7, 13]);
        let output = if synchronous {
            let rpc = WasmRpc::upsert(
                "EphemeralStreamingRpcTarget".into(),
                encode_single_parameter(self.name.clone()),
            )
            .await
            .expect("failed to create the RPC client");
            let input = golem_rust::encode_schema_value_async(&SchemaValue::Record {
                fields: vec![input.to_value()],
            })
            .await
            .unwrap();
            let result = rpc
                .invoke_and_await("transform".to_string(), input, None)
                .await
                .unwrap();
            AgentStream::<u32>::from_value(
                &golem_rust::decode_schema_value(result.result.unwrap()).unwrap(),
            )
            .unwrap()
        } else {
            EphemeralStreamingRpcTargetClient::upsert(self.name.clone())
                .await
                .transform(input)
                .await
                .value
        };
        output
            .collect()
            .await
            .expect("failed to collect ephemeral RPC stream")
    }

    async fn collect_context_stream(&self, gate: PromiseId) -> Vec<(String, String, String)> {
        StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .produce_context_stream(gate)
            .await
            .collect()
            .await
            .expect("failed to collect invocation context stream")
    }

    async fn benchmark_producer(
        &self,
        chunk_count: u32,
        chunk_size: u32,
    ) -> StreamingRpcBenchmarkResult {
        assert!(chunk_count > 0);
        let target = StreamingRpcTargetClient::upsert(self.name.clone()).await;
        let started = std::time::Instant::now();
        let mut output = target.produce_binary_chunks(chunk_count, chunk_size).await;
        let mut chunks_read = 0;
        let mut first_chunk_nanos = 0;
        while let Some(chunk) = output.next().await {
            let chunk = chunk.expect("benchmark RPC stream failed");
            if chunks_read == 0 {
                first_chunk_nanos = started.elapsed().as_nanos() as u64;
            }
            assert_eq!(chunk.len(), chunk_size as usize);
            assert!(chunk.iter().all(|byte| *byte == (chunks_read % 251) as u8));
            chunks_read += 1;
        }
        assert_eq!(chunks_read, chunk_count);
        StreamingRpcBenchmarkResult {
            first_chunk_nanos,
            total_nanos: started.elapsed().as_nanos() as u64,
            chunks_read,
        }
    }

    async fn run(&self) -> StreamingRpcReport {
        let target = StreamingRpcTargetClient::upsert(self.name.clone()).await;

        let input_only = target.consume(agent_stream(vec![1, 2, 3])).await;
        let output_only = target
            .produce(vec![4, 5, 6])
            .await
            .collect()
            .await
            .expect("failed to consume output-only stream");
        let simultaneous = target
            .transform(agent_stream(vec![7, 8, 9]))
            .await
            .collect()
            .await
            .expect("failed to consume simultaneous input/output stream");

        let (nested_labels, nested_values) = target
            .consume_nested(NestedStreamInput {
                labels: agent_stream(vec!["left".to_string(), "right".to_string()]),
                values: Some(agent_stream(vec![10, 11])),
            })
            .await;

        let mut nested_items = target.produce_nested_items().await;
        let mut nested_item_labels = Vec::new();
        let mut nested_item_values = Vec::new();
        while let Some(item) = nested_items.next().await {
            let item = item.expect("failed to consume outer nested-item stream");
            nested_item_labels.push(item.label);
            nested_item_values.push(
                item.values
                    .collect()
                    .await
                    .expect("failed to consume stream inside streamed item"),
            );
        }

        let (first, second) = target.produce_siblings().await;
        let first_sibling = first
            .collect()
            .await
            .expect("failed to consume first sibling stream");
        let second_sibling = second
            .collect()
            .await
            .expect("failed to consume second sibling stream");

        let mut dropped = target.produce(vec![20, 21, 22]).await;
        assert_eq!(dropped.next().await, Some(Ok(20)));
        drop(dropped);
        let after_consumer_drop = target.ping().await;

        StreamingRpcReport {
            input_only,
            output_only,
            simultaneous,
            nested_labels,
            nested_values,
            nested_item_labels,
            nested_item_values,
            first_sibling,
            second_sibling,
            after_consumer_drop,
        }
    }

    async fn create_input_gate(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    async fn drop_gated_output(&self, gate: PromiseId) -> u64 {
        let mut output = StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .produce_drop_probe(gate)
            .await;
        assert_eq!(output.next().await, Some(Ok(17)));
        drop(output);
        42
    }

    async fn call_drop_awaited_call_then_return_error(&self, counter_name: String) -> String {
        match StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .drop_awaited_call_then_return_error(counter_name)
            .await
        {
            Ok(_) => panic!("the target method fails"),
            Err(error) => error,
        }
    }

    async fn transfer_input_after_timer(&self) -> Vec<u32> {
        let (mut writer, input) = AgentStream::new();
        spawn_local(async move {
            writer.write_one(23).await.unwrap();
            writer.write_one(169).await.unwrap();
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(20_000_000_000).await;
            writer.write_all([7, 201]).await.unwrap();
            writer.close().await.unwrap();
        });
        StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .consume(input)
            .await
    }

    async fn streaming_increment(&self, synchronous: bool) -> Vec<u64> {
        let output = if synchronous {
            let rpc = WasmRpc::upsert(
                "StreamingRpcTarget".into(),
                encode_single_parameter(self.name.clone()),
            )
            .await
            .expect("failed to create the RPC client");
            let input = encode_schema_value(&SchemaValue::Record { fields: vec![] }).unwrap();
            let result = rpc
                .invoke_and_await("increment_stream".to_string(), input, None)
                .await
                .unwrap();
            AgentStream::<u64>::from_value(
                &golem_rust::decode_schema_value(result.result.unwrap()).unwrap(),
            )
            .unwrap()
        } else {
            StreamingRpcTargetClient::upsert(self.name.clone())
                .await
                .increment_stream_input(agent_stream(vec![13, 29]))
                .await
        };
        output
            .collect()
            .await
            .expect("failed to drain increment stream")
    }

    async fn recover_input_after_caller_crash(&self, gate: PromiseId) -> Vec<u32> {
        let target = StreamingRpcTargetClient::upsert(self.name.clone()).await;
        let (mut writer, input) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(1)
                .await
                .expect("failed to write input before caller recovery gate");
            golem_rust::await_promise(&gate).await;
            writer
                .write_all(vec![2, 3])
                .await
                .expect("failed to write input after caller recovery gate");
            writer.close().await.unwrap();
        });
        target
            .transform(input)
            .await
            .collect()
            .await
            .expect("failed to collect transformed input after caller recovery")
    }

    async fn recover_cancelled_output(
        &self,
        source_gate: PromiseId,
        resume_gate: PromiseId,
        after_delivery: bool,
        pending_gate: Option<PromiseId>,
    ) -> Vec<u32> {
        use std::future::poll_fn;
        use std::task::Poll;

        let output = StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .benchmark_gated_output(7, 17, source_gate)
            .await;
        let (mut reader, outcome) = output.into_raw().await.expect("unwrap durable output");
        let decode = |tree| {
            u32::from_value(&golem_rust::decode_schema_value(tree).expect("decode raw item"))
                .expect("decode u32 item")
        };
        let (_, prefix) = reader.read(Vec::with_capacity(1)).await;
        assert_eq!(prefix.len(), 1);
        let mut values = prefix.into_iter().map(decode).collect::<Vec<_>>();
        assert_eq!(values, [17]);
        for capacity in [3, 2] {
            let mut read = Box::pin(reader.read(Vec::with_capacity(capacity)));
            poll_fn(|cx| match read.as_mut().poll(cx) {
                Poll::Pending => Poll::Ready(()),
                Poll::Ready(result) => panic!("read completed before source gate: {result:?}"),
            })
            .await;
            if capacity == 3
                && let Some(gate) = &pending_gate
            {
                log::info!("native read pending");
                golem_rust::await_promise(gate).await;
            }
            let (result, buffer) = read.as_mut().cancel();
            assert_eq!(format!("{result:?}"), "Cancelled");
            assert!(buffer.is_empty());
        }
        log::info!("native reads cancelled");
        if !after_delivery {
            golem_rust::await_promise(&resume_gate).await;
        }
        let (_, first) = reader.read(Vec::with_capacity(1)).await;
        assert_eq!(
            first.len(),
            1,
            "retained output must deliver after cancellation"
        );
        values.extend(first.into_iter().map(decode));
        if after_delivery {
            golem_rust::await_promise(&resume_gate).await;
        }
        loop {
            let (result, buffer) = reader.read(Vec::with_capacity(1)).await;
            if format!("{result:?}") == "Dropped" {
                assert!(buffer.is_empty());
                break;
            }
            assert_eq!(buffer.len(), 1);
            values.extend(buffer.into_iter().map(decode));
        }
        assert!(outcome.await.is_ok());
        values
    }

    async fn recover_ready_output(
        &self,
        source_gate: PromiseId,
        cancel_gate: PromiseId,
        resume_gate: PromiseId,
    ) -> Vec<u32> {
        use std::future::poll_fn;
        use std::task::Poll;

        let output = StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .benchmark_gated_output(7, 17, source_gate)
            .await;
        let (mut reader, outcome) = output.into_raw().await.expect("unwrap durable output");
        let decode = |tree| {
            u32::from_value(&golem_rust::decode_schema_value(tree).expect("decode raw item"))
                .expect("decode u32 item")
        };
        let (_, prefix) = reader.read(Vec::with_capacity(1)).await;
        let mut values = prefix.into_iter().map(decode).collect::<Vec<_>>();
        assert_eq!(values, [17]);
        let mut read = Box::pin(reader.read(Vec::with_capacity(3)));
        poll_fn(|cx| match read.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(result) => panic!("read completed before source gate: {result:?}"),
        })
        .await;
        golem_rust::await_promise(&cancel_gate).await;
        let (result, buffer) = read.as_mut().cancel();
        assert_eq!(format!("{result:?}"), "Complete(1)");
        assert_eq!(buffer.len(), 1, "ready cancellation must retain its item");
        values.extend(buffer.into_iter().map(decode));
        assert_eq!(values, [17, 20]);
        drop(read);
        golem_rust::await_promise(&resume_gate).await;
        loop {
            let (result, buffer) = reader.read(Vec::with_capacity(1)).await;
            if format!("{result:?}") == "Dropped" {
                assert!(buffer.is_empty());
                break;
            }
            assert_eq!(buffer.len(), 1);
            values.extend(buffer.into_iter().map(decode));
        }
        assert!(outcome.await.is_ok());
        values
    }

    async fn fork_drop_inherited_output(
        &self,
        gate: PromiseId,
        original_agent_id: String,
        forwarded_drop: bool,
    ) -> Vec<u64> {
        let output = StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .increment_gated_stream(gate)
            .await;
        if golem_rust::get_self_metadata().await
            .unwrap()
            .agent_id
            .uuid
            .to_string()
            == original_agent_id
        {
            output.collect().await.expect("original caller output")
        } else if forwarded_drop {
            assert_eq!(
                StreamingRpcTargetClient::upsert(format!("{}-forwarded-drop", self.name))
                    .await
                    .drop_input_u64(output)
                    .await,
                42
            );
            Vec::new()
        } else {
            drop(output);
            Vec::new()
        }
    }

    async fn drop_new_increment_output(&self) {
        drop(
            StreamingRpcTargetClient::upsert(self.name.clone())
                .await
                .increment_many_stream()
                .await,
        );
    }

    async fn call_producer_error(&self) -> Vec<u32> {
        let target = StreamingRpcTargetClient::upsert(self.name.clone()).await;
        target
            .produce_error()
            .await
            .collect()
            .await
            .expect("producer stream must fail")
    }

    async fn catch_producer_outcome(&self, kind: u8) -> Vec<u32> {
        use golem_rust::agentic::StreamError;
        let mut effect =
            StreamingRpcTargetClient::upsert(format!("{}-outcome-effect", self.name)).await;
        let sibling = effect.produce(vec![101, 307]).await;
        let source = StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .produce_outcome(kind)
            .await;
        let mut output = StreamingRpcTargetClient::upsert(format!("{}-forward", self.name))
            .await
            .forward_outcome(source)
            .await;
        assert_eq!(output.next().await, Some(Ok(17)));
        assert_eq!(output.next().await, Some(Ok(29)));
        let expected = match (kind, output.next().await) {
            (0, Some(Err(StreamError::Failed(value)))) => {
                assert_eq!(value.value(), &SchemaValue::U32(73));
                73
            }
            (1, Some(Err(StreamError::Abandoned))) => 1,
            (2 | 3, Some(Err(StreamError::Trapped(_)))) => 2,
            (_, outcome) => panic!("unexpected producer outcome: {outcome:?}"),
        };
        assert!(output.next().await.is_none());
        assert_eq!(sibling.collect().await.unwrap(), vec![101, 307]);
        let count = effect.increment_scalar().await;
        vec![17, 29, expected, count as u32]
    }

    async fn call_producer_error_after_gate(&self, gate: PromiseId) -> Vec<u32> {
        let mut output = StreamingRpcTargetClient::upsert(self.name.clone())
            .await
            .produce_error()
            .await;
        assert_eq!(output.next().await, Some(Ok(1)));
        golem_rust::await_promise(&gate).await;
        output.collect().await.expect("producer stream must fail")
    }

    async fn call_stream_free(&self) -> u64 {
        let mut target = StreamingRpcTargetClient::upsert(self.name.clone()).await;
        target.increment_scalar().await
    }

    async fn call_stream_free_while_fetching(&self, host: String, port: u16) -> u64 {
        let mut target = StreamingRpcTargetClient::upsert(self.name.clone()).await;
        let mut rpc = Box::pin(target.increment_scalar());
        let mut request = Box::pin(
            wasi_fetch::Client::new()
                .post(&format!("http://{host}:{port}/gate"))
                .send(),
        );
        let mut rpc_result = None;
        let mut request_complete = false;

        std::future::poll_fn(|cx| {
            if rpc_result.is_none()
                && let std::task::Poll::Ready(result) = rpc.as_mut().poll(cx)
            {
                rpc_result = Some(result);
            }
            if !request_complete && request.as_mut().poll(cx).is_ready() {
                request_complete = true;
            }

            if request_complete {
                if let Some(result) = rpc_result {
                    std::task::Poll::Ready(result)
                } else {
                    std::task::Poll::Pending
                }
            } else {
                std::task::Poll::Pending
            }
        })
        .await
    }
}

// -- RPC test agents (replacing old caller/counters components) --

#[agent_definition(serial = true)]
pub trait RpcCounter {
    fn new(name: String) -> Self;
    fn inc_by(&mut self, value: u64);
    fn inc_and_return_text(&mut self, bytes: u32) -> String;
    fn get_value(&self) -> u64;
    fn get_args(&self) -> Vec<String>;
    fn get_env(&self) -> Vec<(String, String)>;
    async fn probe_secret_reveal(&self, secret: GuestSecretHandle) -> Result<(), String>;
}

struct RpcCounterImpl {
    _name: String,
    value: u64,
}

#[agent_implementation]
impl RpcCounter for RpcCounterImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            value: 0,
        }
    }

    fn inc_by(&mut self, value: u64) {
        self.value += value;
    }

    fn inc_and_return_text(&mut self, bytes: u32) -> String {
        self.value += 1;
        "x".repeat(bytes as usize)
    }

    fn get_value(&self) -> u64 {
        self.value
    }

    fn get_args(&self) -> Vec<String> {
        std::env::args().collect()
    }

    fn get_env(&self) -> Vec<(String, String)> {
        std::env::vars().collect()
    }

    async fn probe_secret_reveal(&self, secret: GuestSecretHandle) -> Result<(), String> {
        let graph = golem_rust::schema::try_into_schema_graph::<String>().unwrap();
        let expected = golem_rust::encode_schema_graph(&graph).unwrap();
        let borrowed = secret.borrow_handle().expect("secret handle must be owned");
        golem_rust::bindings::golem::secrets::reveal::reveal(&borrowed, expected)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum TimelineNode {
    Leaf,
}

#[agent_definition(serial = true)]
pub trait RpcGlobalState {
    fn new(name: String) -> Self;
    fn inc_global_by(&mut self, value: u64);
    fn get_global_value(&self) -> u64;
    fn bug_wasm_rpc_i32(&self, node: TimelineNode) -> TimelineNode;
    fn bug_golem1265(&self, s: String) -> Result<(), String>;
}

struct RpcGlobalStateImpl {
    _name: String,
    global: u64,
}

#[agent_implementation]
impl RpcGlobalState for RpcGlobalStateImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            global: 0,
        }
    }

    fn inc_global_by(&mut self, value: u64) {
        self.global += value;
    }

    fn get_global_value(&self) -> u64 {
        self.global
    }

    fn bug_wasm_rpc_i32(&self, node: TimelineNode) -> TimelineNode {
        node
    }

    fn bug_golem1265(&self, s: String) -> Result<(), String> {
        log::info!("Got {s}");
        Ok(())
    }
}

#[agent_definition(serial = true)]
pub trait RpcCaller {
    fn new(name: String) -> Self;

    /// test1: Create 3 counter agents, increment them, return their values
    async fn test1(&self) -> Vec<(String, u64)>;

    /// test2: Use a persistent counter agent, increment on each call
    async fn test2(&mut self) -> u64;

    /// test3: Use a global state agent, increment on each call
    async fn test3(&self) -> u64;

    /// test4: Get args and env from a counter agent (context inheritance)
    async fn test4(&self) -> (Vec<String>, Vec<(String, String)>);

    /// test5: Create 3 counter agents in separate workers, increment them independently, return values
    async fn test5(&self) -> Vec<u64>;

    /// bug-wasm-rpc-i32: Pass a variant through RPC
    async fn bug_wasm_rpc_i32(&self, node: TimelineNode) -> TimelineNode;

    /// bug-golem1265: Pass a string through RPC and get Result back
    async fn bug_golem1265(&self, s: String) -> Result<(), String>;
}

struct RpcCallerImpl {
    name: String,
    counter_name: Option<String>,
}

#[agent_implementation]
impl RpcCaller for RpcCallerImpl {
    fn new(name: String) -> Self {
        Self {
            name,
            counter_name: None,
        }
    }

    async fn test1(&self) -> Vec<(String, u64)> {
        let counter_prefix = format!("{}_test1", self.name);

        let mut counter1 = RpcCounterClient::upsert(format!("{counter_prefix}_counter1")).await;
        let mut counter2 = RpcCounterClient::upsert(format!("{counter_prefix}_counter2")).await;
        let mut counter3 = RpcCounterClient::upsert(format!("{counter_prefix}_counter3")).await;

        counter1.inc_by(1).await;
        counter1.inc_by(1).await;
        counter1.inc_by(1).await;

        counter2.inc_by(2).await;
        counter2.inc_by(1).await;

        counter3.inc_by(3).await;

        let value1 = counter1.get_value().await;
        let value2 = counter2.get_value().await;
        let value3 = counter3.get_value().await;

        vec![
            (format!("{counter_prefix}_counter3"), value3),
            (format!("{counter_prefix}_counter2"), value2),
            (format!("{counter_prefix}_counter1"), value1),
        ]
    }

    async fn test2(&mut self) -> u64 {
        let counter_name = match &self.counter_name {
            Some(n) => n.clone(),
            None => {
                let n = format!("{}_test2_counter", self.name);
                self.counter_name = Some(n.clone());
                n
            }
        };
        let mut counter = RpcCounterClient::upsert(counter_name).await;
        counter.inc_by(1).await;
        counter.get_value().await
    }

    async fn test3(&self) -> u64 {
        let mut global = RpcGlobalStateClient::upsert(format!("{}_test3", self.name)).await;
        global.inc_global_by(1).await;
        global.get_global_value().await
    }

    async fn test4(&self) -> (Vec<String>, Vec<(String, String)>) {
        let counter = RpcCounterClient::upsert(format!("{}_test4_counter", self.name)).await;
        let args = counter.get_args().await;
        let env = counter.get_env().await;
        (args, env)
    }

    async fn test5(&self) -> Vec<u64> {
        let counter_prefix = format!("{}_test5", self.name);

        let mut counter1 = RpcCounterClient::upsert(format!("{counter_prefix}_counter1")).await;
        let mut counter2 = RpcCounterClient::upsert(format!("{counter_prefix}_counter2")).await;
        let mut counter3 = RpcCounterClient::upsert(format!("{counter_prefix}_counter3")).await;

        counter1.inc_by(1).await;
        counter1.inc_by(1).await;
        counter1.inc_by(1).await;

        counter2.inc_by(2).await;
        counter2.inc_by(1).await;

        counter3.inc_by(3).await;

        let value1 = counter1.get_value().await;
        let value2 = counter2.get_value().await;
        let value3 = counter3.get_value().await;

        vec![value1, value2, value3]
    }

    async fn bug_wasm_rpc_i32(&self, node: TimelineNode) -> TimelineNode {
        let global = RpcGlobalStateClient::upsert(format!("{}_bug32", self.name)).await;
        global.bug_wasm_rpc_i32(node).await
    }

    async fn bug_golem1265(&self, s: String) -> Result<(), String> {
        let global = RpcGlobalStateClient::upsert(format!("{}_bug1265", self.name)).await;
        global.bug_golem1265(s).await
    }
}

#[actor_definition(serial = true)]
pub trait RpcBlockingCounter {
    fn new(name: String) -> Self;
    fn inc_by(&mut self, value: u64);
    fn get_value(&self) -> u64;
    /// Creates a promise and returns its ID so the test can complete it later
    async fn create_promise(&self) -> PromiseId;
    /// Blocks on a previously created promise
    fn await_promise(&self, promise_id: PromiseId);
    /// Waits until the cancel request of this invocation reaches it
    async fn await_cancel_request(&self) -> String;
    /// Awaits the promise while it waits for a cancel request of this invocation, and returns
    /// whether the request reached it first
    async fn await_promise_noting_cancel(&self, promise_id: PromiseId) -> bool;
    /// Starts to wait for a cancel request, sleeps in a synchronous import, and then waits for
    /// the request. Returns whether the request reached it before the sleep
    async fn sleep_sync_then_await_cancel(&self, millis: u64) -> bool;
    /// Polls for a cancel request of this invocation every `interval_ms` without waiting for
    /// its delivery, adds the number of polls that saw no request to the value and returns it
    async fn poll_cancel_request(&mut self, interval_ms: u64) -> u32;
    /// Waits for a cancel request with a fresh future in each round of a loop that ticks every
    /// `interval_ms`, dropping the future when the tick wins. Adds the number of ticks to the
    /// value and returns it
    async fn tick_until_cancel(&mut self, interval_ms: u64) -> u32;
    fn inc_after_promise(&mut self, promise_id: PromiseId) -> u64;
    /// Grows the linear memory by one page
    fn grow_memory(&self);
    /// Adds `amount` to the value, then waits for the promise or for the cancel request of this
    /// invocation. On the request it ends as cancelled; on the promise it adds `amount` again
    /// and returns the value
    async fn add_unless_cancelled(
        &mut self,
        ctx: InvocationContext,
        promise_id: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled>;
    /// Adds `amount` and ends as cancelled at once, whether or not a request was recorded
    fn add_and_claim_cancelled(&mut self, amount: u64) -> Result<u64, Cancelled>;
    /// Waits for the cancel request of this invocation, then adds `amount` and returns the value
    /// instead of ending as cancelled
    async fn add_after_cancel_request(&mut self, ctx: InvocationContext, amount: u64) -> u64;
    /// Adds 1 every `interval_ms` until `ctx.signal().check()` reports the request, and then ends
    /// with the error that the request converts to
    async fn count_until_cancelled(
        &mut self,
        ctx: InvocationContext,
        interval_ms: u64,
    ) -> Result<u64, CountError>;
}

/// An error of its own that a cancel request converts to through `?`
#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum CountError {
    Stopped { counted: u64 },
    Cancelled,
}

impl From<Cancelled> for CountError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl IsCancelled for CountError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

struct RpcBlockingCounterImpl {
    _name: String,
    value: u64,
}

#[agent_implementation]
impl RpcBlockingCounter for RpcBlockingCounterImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            value: 0,
        }
    }

    fn inc_by(&mut self, value: u64) {
        self.value += value;
    }

    fn get_value(&self) -> u64 {
        self.value
    }

    async fn create_promise(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    fn await_promise(&self, promise_id: PromiseId) {
        golem_rust::blocking_await_promise(&promise_id);
    }

    async fn await_cancel_request(&self) -> String {
        golem_rust::bindings::golem::agent::invocation_context::cancel_requested().await;
        // A future taken after the request reached the invocation resolves at once.
        golem_rust::bindings::golem::agent::invocation_context::cancel_requested().await;
        "cancel request received".to_string()
    }

    async fn await_promise_noting_cancel(&self, promise_id: PromiseId) -> bool {
        let mut cancel = std::pin::pin!(async {
            golem_rust::bindings::golem::agent::invocation_context::cancel_requested().await
        });
        let mut promise = std::pin::pin!(golem_rust::await_promise(&promise_id));
        let mut cancelled = false;
        std::future::poll_fn(|cx| {
            if !cancelled && cancel.as_mut().poll(cx).is_ready() {
                cancelled = true;
            }
            promise.as_mut().poll(cx).map(|_| ())
        })
        .await;
        cancelled
    }

    async fn sleep_sync_then_await_cancel(&self, millis: u64) -> bool {
        let mut cancel = std::pin::pin!(async {
            golem_rust::bindings::golem::agent::invocation_context::cancel_requested().await
        });
        let early =
            std::future::poll_fn(|cx| std::task::Poll::Ready(cancel.as_mut().poll(cx).is_ready()))
                .await;
        std::thread::sleep(std::time::Duration::from_millis(millis));
        cancel.await;
        early
    }

    async fn tick_until_cancel(&mut self, interval_ms: u64) -> u32 {
        let mut ticks = 0;
        loop {
            let mut cancel = std::pin::pin!(async {
                golem_rust::bindings::golem::agent::invocation_context::cancel_requested().await
            });
            let mut tick = std::pin::pin!(golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                interval_ms * 1_000_000
            ));
            let cancelled = std::future::poll_fn(|cx| {
                if cancel.as_mut().poll(cx).is_ready() {
                    return std::task::Poll::Ready(true);
                }
                tick.as_mut().poll(cx).map(|_| false)
            })
            .await;
            if cancelled {
                break;
            }
            ticks += 1;
        }
        self.value += u64::from(ticks);
        ticks
    }

    async fn poll_cancel_request(&mut self, interval_ms: u64) -> u32 {
        let mut polls = 0;
        while !golem_rust::bindings::golem::agent::invocation_context::is_cancel_requested() {
            polls += 1;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(interval_ms * 1_000_000).await;
        }
        self.value += u64::from(polls);
        polls
    }

    fn inc_after_promise(&mut self, promise_id: PromiseId) -> u64 {
        golem_rust::blocking_await_promise(&promise_id);
        self.value += 7;
        self.value
    }

    fn grow_memory(&self) {
        assert_ne!(core::arch::wasm32::memory_grow::<0>(1), usize::MAX);
    }

    async fn add_unless_cancelled(
        &mut self,
        ctx: InvocationContext,
        promise_id: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled> {
        self.value += amount;
        let signal = ctx.signal();
        let mut cancelled = std::pin::pin!(signal.cancelled());
        let mut promise = std::pin::pin!(golem_rust::await_promise(&promise_id));
        std::future::poll_fn(|cx| {
            if let std::task::Poll::Ready(cancelled) = cancelled.as_mut().poll(cx) {
                return std::task::Poll::Ready(Err(cancelled));
            }
            promise.as_mut().poll(cx).map(|_| Ok(()))
        })
        .await?;
        self.value += amount;
        Ok(self.value)
    }

    fn add_and_claim_cancelled(&mut self, amount: u64) -> Result<u64, Cancelled> {
        self.value += amount;
        Err(Cancelled)
    }

    async fn add_after_cancel_request(&mut self, ctx: InvocationContext, amount: u64) -> u64 {
        let Cancelled = ctx.signal().cancelled().await;
        self.value += amount;
        self.value
    }

    async fn count_until_cancelled(
        &mut self,
        ctx: InvocationContext,
        interval_ms: u64,
    ) -> Result<u64, CountError> {
        let signal = ctx.signal();
        loop {
            signal.check()?;
            self.value += 1;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(interval_ms * 1_000_000).await;
            if self.value > 1_000_000 {
                return Err(CountError::Stopped {
                    counted: self.value,
                });
            }
        }
    }
}

// -- RPC auth parity test agent --

/// Mirror of the WIT `rpc-error` variant so it can be returned from an agent
/// method and pattern-matched in integration tests.
#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum RpcCallOutcome {
    Ok,
    Denied { details: String },
    NotFound { details: String },
    ProtocolError { details: String },
    RemoteInternalError { details: String },
    ResourceExhausted { details: String },
    Conflict { details: String },
    Cancelled { details: String },
    ReentrantCall { details: String },
}

impl From<RpcError> for RpcCallOutcome {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Denied(details) => Self::Denied { details },
            RpcError::NotFound(details) => Self::NotFound { details },
            RpcError::ProtocolError(details) => Self::ProtocolError { details },
            RpcError::RemoteInternalError(details) => Self::RemoteInternalError { details },
            RpcError::RemoteAgentError(_) => Self::RemoteInternalError {
                details: "remote agent error".to_string(),
            },
            RpcError::RemoteToolError(_) => Self::ProtocolError {
                details: "unexpected tool error in an agent call".to_string(),
            },
            RpcError::ResourceExhausted(details) => Self::ResourceExhausted { details },
            RpcError::Conflict(details) => Self::Conflict { details },
            RpcError::Cancelled(details) => Self::Cancelled { details },
            RpcError::ReentrantCall(details) => Self::ReentrantCall { details },
        }
    }
}

/// Agent used to test RPC authorization parity (local vs remote path).
/// All methods return `RpcCallOutcome` so integration tests can do typed assertions
/// on the exact error variant rather than string matching.
#[agent_definition(serial = true)]
pub trait RpcAuthTester {
    fn new(name: String) -> Self;

    /// Attempt to call `inc_by(1)` on an `RpcCounter` agent with the given name.
    /// Returns `RpcCallOutcome::Ok` on success or a typed denial/error on failure.
    async fn try_call_counter(&self, counter_name: String) -> RpcCallOutcome;

    async fn try_ephemeral_call(&self) -> RpcCallOutcome;

    /// Polls an awaited call of a method that the target does not have once, and drops it
    /// if it is still pending. Returns the outcome when the first poll already completed it.
    async fn invalid_awaited_call_dropped_after_poll(&self) -> Option<RpcCallOutcome>;
}

struct RpcAuthTesterImpl {
    _name: String,
}

// -- Cancel test agents --

#[agent_definition(serial = true)]
pub trait CancelTester {
    fn new(name: String) -> Self;

    /// Triggers `inc_after_promise(promise_id)` on the blocking counter, then triggers
    /// `inc_by(1)` behind it and cancels that pending invocation. Returns the answer of the
    /// cancellation and the outcome of awaiting the cancelled invocation.
    async fn cancel_pending_trigger(
        &self,
        counter_name: String,
        promise_id: PromiseId,
    ) -> (bool, RpcCallOutcome);

    /// Polls an awaited `inc_by(1)` call once and drops it. Returns whether the call was
    /// still pending when it was dropped.
    async fn drop_awaited_call_before_completion(&self, counter_name: String) -> bool;

    /// Polls a trigger of `inc_by(1)` once, then drops it. Returns whether the first poll left
    /// the trigger pending.
    async fn drop_trigger_before_acceptance(&self, counter_name: String) -> bool;

    /// Triggers `inc_by(5)`, awaits its result, then cancels the finished invocation.
    /// Returns the answer of the cancellation and the counter value.
    async fn test_cancel_completed(&self, counter_name: String) -> (bool, u64);

    /// Polls an awaited `inc_after_promise` call until it is pending, then drops it.
    async fn drop_awaited_call_after_poll(&self, counter_name: String, promise_id: PromiseId);

    async fn create_promise(&self) -> PromiseId;

    /// Starts an awaited `add_unless_cancelled(promise_id, amount)` call on the blocking counter
    /// and keeps it pending until `drop_after` is completed, then drops it.
    async fn drop_cooperative_call_when_released(
        &self,
        counter_name: String,
        promise_id: PromiseId,
        amount: u64,
        drop_after: PromiseId,
    );

    /// Awaits `add_unless_cancelled(promise_id, amount)` on the blocking counter and races it
    /// with the cancel request of its own invocation. On the request it drops the call, which
    /// passes the request on to the counter, and ends cancelled.
    async fn forward_cancel(
        &self,
        ctx: InvocationContext,
        counter_name: String,
        promise_id: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled>;

    /// Triggers `inc_after_promise(promise_id)` on the blocking counter, polls an await of its
    /// handle once and drops the await. Keeps the ID of the invocation for `await_detached`.
    async fn drop_handle_await(&mut self, counter_name: String, promise_id: PromiseId) -> bool;

    /// Awaits the invocation kept by `drop_handle_await` through a handle rebuilt from its ID.
    async fn await_detached(&self) -> u64;

    fn name(&self) -> String;

    /// Grows the linear memory by one page
    fn grow_memory(&self);

    async fn grow_memory_before_rpc_activation(&self, counter_name: String);

    /// Activates the RPC target with `get_value`, writes to stdout, then increments the
    /// counter by 1 with `mode` (`await` or `trigger`), so a hint entry directly
    /// precedes the increment's `Start`.
    async fn inc_after_stdout(&self, counter_name: String, mode: String);

    async fn await_counter(&self, counter_name: String, promise_id: PromiseId) -> u64;

    async fn receive_large_rpc_result(&self, counter_name: String) -> u64;

    async fn await_counter_after_timer(&self, counter_name: String, promise_id: PromiseId) -> u64;

    async fn grow_memory_after_rpc_result(&self, counter_name: String);

    async fn durable_operation_after_rpc_result(&self, counter_name: String, operation: String);

    async fn replay_barrier_probe(
        &self,
        target_a: String,
        gate_a: PromiseId,
        target_b: String,
        gate_b: PromiseId,
        counter: String,
        rounds: u32,
    ) -> u64;

    /// Awaits `inc_after_promise` on two gated counters at once and returns both results in
    /// call order, whatever order they complete in.
    async fn await_two_gated(
        &self,
        target_a: String,
        gate_a: PromiseId,
        target_b: String,
        gate_b: PromiseId,
    ) -> (u64, u64);
}

struct CancelTesterImpl {
    _name: String,
    detached: Option<golem_rust::OwnedInvocationId>,
}

#[agent_definition(mode = "ephemeral", serial = true)]
pub trait EphemeralRpcCaller {
    fn new(name: String) -> Self;

    async fn await_counter(&self, counter_name: String, promise_id: PromiseId) -> u64;
}

struct EphemeralRpcCallerImpl;

#[agent_implementation]
impl EphemeralRpcCaller for EphemeralRpcCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn await_counter(&self, counter_name: String, promise_id: PromiseId) -> u64 {
        await_counter_result(counter_name, promise_id).await
    }
}

async fn await_counter_result(counter_name: String, promise_id: PromiseId) -> u64 {
    let rpc = WasmRpc::upsert(
        "RpcBlockingCounter".into(),
        encode_single_parameter(counter_name),
    )
    .await
    .expect("failed to create the RPC client");
    let input = encode_single_parameter(promise_id);
    let result = rpc
        .invoke_and_await("inc_after_promise".to_string(), input, None)
        .await
        .unwrap()
        .result
        .unwrap();
    u64::from_value(&golem_rust::decode_schema_value(result).unwrap()).unwrap()
}

fn no_rpc_input() -> golem_rust::schema::wit::wire::SchemaValueTree {
    encode_schema_value(&SchemaValue::Record { fields: Vec::new() })
        .expect("failed to encode empty RPC input")
}

#[agent_implementation]
impl RpcAuthTester for RpcAuthTesterImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn try_ephemeral_call(&self) -> RpcCallOutcome {
        let rpc = WasmRpc::upsert(
            "EphemeralStreamingRpcTarget".into(),
            encode_single_parameter("denied-target".to_string()),
        )
        .await
        .expect("failed to create the RPC client");
        match rpc
            .invoke_and_await("spin".to_string(), no_rpc_input(), None)
            .await
        {
            Ok(_) => RpcCallOutcome::Ok,
            Err(error) => RpcCallOutcome::from(error),
        }
    }

    async fn invalid_awaited_call_dropped_after_poll(&self) -> Option<RpcCallOutcome> {
        let rpc = WasmRpc::upsert(
            "RpcCounter".into(),
            encode_single_parameter("invalid-async-target".to_string()),
        )
        .await
        .expect("failed to create the RPC client");
        let mut call = Box::pin(rpc.invoke_and_await(
            "method-that-does-not-exist".to_string(),
            no_rpc_input(),
            None,
        ));
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match call.as_mut().poll(cx) {
                std::task::Poll::Ready(Ok(_)) => Some(RpcCallOutcome::Ok),
                std::task::Poll::Ready(Err(error)) => Some(RpcCallOutcome::from(error)),
                std::task::Poll::Pending => None,
            })
        })
        .await
    }

    async fn try_call_counter(&self, counter_name: String) -> RpcCallOutcome {
        let constructor = encode_single_parameter(counter_name);

        // Connect to the RpcCounter agent in the same component.
        let rpc = match WasmRpc::upsert("RpcCounter".into(), constructor).await {
            Ok(rpc) => rpc,
            Err(e) => return RpcCallOutcome::from(e),
        };

        let arg = encode_single_parameter(1u64);

        match rpc.invoke_and_await("inc_by".to_string(), arg, None).await {
            Ok(_) => RpcCallOutcome::Ok,
            Err(e) => RpcCallOutcome::from(e),
        }
    }
}

#[actor_implementation]
impl CancelTester for CancelTesterImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            detached: None,
        }
    }

    async fn replay_barrier_probe(
        &self,
        target_a: String,
        gate_a: PromiseId,
        target_b: String,
        gate_b: PromiseId,
        counter: String,
        rounds: u32,
    ) -> u64 {
        let mut a = Box::pin(async move {
            RpcBlockingCounterClient::upsert(target_a)
                .await
                .inc_after_promise(gate_a)
                .await
        });
        let mut b = Box::pin(async move {
            let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter))
                .await
                .expect("failed to create the RPC client");
            for _ in 0..rounds {
                rpc.invoke_and_await("inc_by".to_string(), encode_single_parameter(3u64), None)
                    .await
                    .unwrap();
            }
            let value = RpcBlockingCounterClient::upsert(target_b)
                .await
                .inc_after_promise(gate_b)
                .await;
            for _ in 0..rounds {
                rpc.invoke_and_await("inc_by".to_string(), encode_single_parameter(5u64), None)
                    .await
                    .unwrap();
            }
            value
        });
        let mut result_a = None;
        let mut result_b = None;
        std::future::poll_fn(|cx| {
            if result_a.is_none()
                && let std::task::Poll::Ready(value) = a.as_mut().poll(cx)
            {
                result_a = Some(value);
            }
            if result_b.is_none()
                && let std::task::Poll::Ready(value) = b.as_mut().poll(cx)
            {
                result_b = Some(value);
            }
            match (result_a, result_b) {
                (Some(a), Some(b)) => std::task::Poll::Ready(a + b),
                _ => std::task::Poll::Pending,
            }
        })
        .await
    }

    async fn await_two_gated(
        &self,
        target_a: String,
        gate_a: PromiseId,
        target_b: String,
        gate_b: PromiseId,
    ) -> (u64, u64) {
        let mut client_a = RpcBlockingCounterClient::upsert(target_a).await;
        let mut client_b = RpcBlockingCounterClient::upsert(target_b).await;
        let mut a = Box::pin(client_a.inc_after_promise(gate_a));
        let mut b = Box::pin(client_b.inc_after_promise(gate_b));
        let mut result_a = None;
        let mut result_b = None;
        std::future::poll_fn(|cx| {
            if result_a.is_none()
                && let std::task::Poll::Ready(value) = a.as_mut().poll(cx)
            {
                result_a = Some(value);
            }
            if result_b.is_none()
                && let std::task::Poll::Ready(value) = b.as_mut().poll(cx)
            {
                result_b = Some(value);
            }
            match (result_a, result_b) {
                (Some(a), Some(b)) => std::task::Poll::Ready((a, b)),
                _ => std::task::Poll::Pending,
            }
        })
        .await
    }

    fn grow_memory(&self) {
        assert_ne!(core::arch::wasm32::memory_grow::<0>(1), usize::MAX);
    }

    async fn grow_memory_before_rpc_activation(&self, counter_name: String) {
        let constructor = encode_single_parameter(counter_name);
        let input = encode_single_parameter(1u64);
        let rpc = WasmRpc::upsert("RpcCounter".into(), constructor)
            .await
            .expect("failed to create the RPC client");
        assert_ne!(core::arch::wasm32::memory_grow::<0>(1), usize::MAX);
        rpc.invoke_and_await("inc_by".to_string(), input, None)
            .await
            .unwrap();
    }

    async fn inc_after_stdout(&self, counter_name: String, mode: String) {
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        rpc.invoke_and_await("get_value".to_string(), no_rpc_input(), None)
            .await
            .unwrap();
        println!("incrementing with {mode}");
        let input = encode_single_parameter(1u64);
        match mode.as_str() {
            "await" => {
                rpc.invoke_and_await("inc_by".to_string(), input, None)
                    .await
                    .unwrap();
            }
            "trigger" => {
                rpc.trigger("inc_by".to_string(), input).await.unwrap();
            }
            _ => panic!("unknown RPC mode: {mode}"),
        }
    }

    async fn await_counter(&self, counter_name: String, promise_id: PromiseId) -> u64 {
        await_counter_result(counter_name, promise_id).await
    }

    async fn await_counter_after_timer(&self, counter_name: String, promise_id: PromiseId) -> u64 {
        let rpc = WasmRpc::upsert(
            "RpcBlockingCounter".into(),
            encode_single_parameter(counter_name),
        )
        .await
        .expect("failed to create the RPC client");
        let mut call = Box::pin(rpc.invoke_and_await(
            "inc_after_promise".to_string(),
            encode_single_parameter(promise_id),
            None,
        ));
        let mut timer = Box::pin(golem_rust::wasip3::clocks::monotonic_clock::wait_for(
            20_000_000_000,
        ));
        let mut result = None;
        let mut timer_elapsed = false;
        std::future::poll_fn(|cx| {
            if result.is_none()
                && let std::task::Poll::Ready(value) = call.as_mut().poll(cx)
            {
                result = Some(value.unwrap().result.unwrap());
            }
            if !timer_elapsed && timer.as_mut().poll(cx).is_ready() {
                timer_elapsed = true;
            }
            if result.is_some() && timer_elapsed {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        u64::from_value(&golem_rust::decode_schema_value(result.unwrap()).unwrap()).unwrap()
    }

    async fn receive_large_rpc_result(&self, counter_name: String) -> u64 {
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        let result = rpc
            .invoke_and_await(
                "inc_and_return_text".to_string(),
                encode_single_parameter(4 * 1024 * 1024u32),
                None,
            )
            .await
            .unwrap()
            .result
            .unwrap();
        let value = golem_rust::decode_schema_value(result).unwrap();
        let text = String::from_value(&value).unwrap();
        assert!(text.bytes().all(|byte| byte == b'x'));
        text.len() as u64
    }

    async fn grow_memory_after_rpc_result(&self, counter_name: String) {
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        rpc.invoke_and_await("inc_by".to_string(), encode_single_parameter(1u64), None)
            .await
            .unwrap();
        assert_ne!(core::arch::wasm32::memory_grow::<0>(1), usize::MAX);
    }

    async fn durable_operation_after_rpc_result(&self, counter_name: String, operation: String) {
        let bucket = if operation == "kv-get" {
            Some(Bucket::open_bucket("rpc-replay-tail").unwrap())
        } else {
            None
        };
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        assert!(
            rpc.invoke_and_await("inc_by".to_string(), encode_single_parameter(1u64), None)
                .await
                .unwrap()
                .result
                .is_none()
        );
        assert_ne!(core::arch::wasm32::memory_grow::<0>(1), usize::MAX);

        match operation.as_str() {
            "kv-get" => {
                let _ = get(bucket.as_ref().unwrap(), "missing".to_string())
                    .await
                    .unwrap();
            }
            "config-get" => {
                let _ = wasi_config::get("missing").unwrap();
            }
            "trigger-rpc" => {
                rpc.trigger("inc_by".to_string(), encode_single_parameter(7u64))
                    .await
                    .unwrap();
            }
            "awaited-rpc" => {
                assert!(
                    rpc.invoke_and_await("inc_by".to_string(), encode_single_parameter(7u64), None)
                        .await
                        .unwrap()
                        .result
                        .is_none()
                );
            }
            "span" => {
                let span = start_span("rpc-replay-tail");
                drop(span);
            }
            "commit" => {
                oplog_commit(0).await;
            }
            "retry-policy" => {
                let policy = NamedPolicy::named("rpc-replay-tail", Policy::immediate());
                set_named_policy(&policy).unwrap();
            }
            _ => panic!("unknown durable operation: {operation}"),
        }
    }

    async fn cancel_pending_trigger(
        &self,
        counter_name: String,
        promise_id: PromiseId,
    ) -> (bool, RpcCallOutcome) {
        let mut counter = RpcBlockingCounterClient::upsert(counter_name).await;
        counter
            .trigger_inc_after_promise(promise_id)
            .await
            .expect("failed to trigger the blocking invocation");
        let pending = counter
            .trigger_inc_by(1)
            .await
            .expect("failed to trigger the queued invocation");
        let cancelled = pending
            .cancel()
            .await
            .expect("failed to cancel the pending invocation");
        let awaited = match pending.await_result().await {
            Ok(()) => RpcCallOutcome::Ok,
            Err(golem_rust::GolemReflectError::Cancelled(details)) => {
                RpcCallOutcome::Cancelled { details }
            }
            Err(error) => RpcCallOutcome::ProtocolError {
                details: error.to_string(),
            },
        };
        (cancelled, awaited)
    }

    async fn drop_awaited_call_before_completion(&self, counter_name: String) -> bool {
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        let mut call = Box::pin(rpc.invoke_and_await(
            "inc_by".to_string(),
            encode_single_parameter(1u64),
            None,
        ));
        std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending())).await
    }

    async fn drop_trigger_before_acceptance(&self, counter_name: String) -> bool {
        let rpc = WasmRpc::upsert("RpcCounter".into(), encode_single_parameter(counter_name))
            .await
            .expect("failed to create the RPC client");
        let mut call = Box::pin(rpc.trigger("inc_by".to_string(), encode_single_parameter(1u64)));
        std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending())).await
    }

    async fn drop_awaited_call_after_poll(&self, counter_name: String, promise_id: PromiseId) {
        let rpc = WasmRpc::upsert(
            "RpcBlockingCounter".into(),
            encode_single_parameter(counter_name),
        )
        .await
        .expect("failed to create the RPC client");
        let mut call = Box::pin(rpc.invoke_and_await(
            "inc_after_promise".to_string(),
            encode_single_parameter(promise_id),
            None,
        ));
        std::future::poll_fn(|cx| match call.as_mut().poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Ready(()),
            std::task::Poll::Ready(_) => panic!("promise-blocked RPC completed unexpectedly"),
        })
        .await;
    }

    async fn create_promise(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    async fn forward_cancel(
        &self,
        ctx: InvocationContext,
        counter_name: String,
        promise_id: PromiseId,
        amount: u64,
    ) -> Result<u64, Cancelled> {
        let signal = ctx.signal();
        let mut callee = RpcBlockingCounterClient::upsert(counter_name).await;
        let mut call = Box::pin(callee.add_unless_cancelled(promise_id, amount));
        let mut cancelled = Box::pin(signal.cancelled());
        std::future::poll_fn(|cx| {
            if let std::task::Poll::Ready(cancelled) = cancelled.as_mut().poll(cx) {
                return std::task::Poll::Ready(Err(cancelled));
            }
            call.as_mut().poll(cx)
        })
        .await
    }

    async fn drop_cooperative_call_when_released(
        &self,
        counter_name: String,
        promise_id: PromiseId,
        amount: u64,
        drop_after: PromiseId,
    ) {
        let mut callee = RpcBlockingCounterClient::upsert(counter_name).await;
        let mut call = Box::pin(callee.add_unless_cancelled(promise_id, amount));
        let mut release = Box::pin(golem_rust::await_promise(&drop_after));
        std::future::poll_fn(|cx| {
            if call.as_mut().poll(cx).is_ready() {
                panic!("the promise-blocked call completed unexpectedly");
            }
            release.as_mut().poll(cx).map(|_| ())
        })
        .await;
        drop(call);
        golem_rust::wasip3::clocks::monotonic_clock::wait_until(0).await;
    }

    async fn drop_handle_await(&mut self, counter_name: String, promise_id: PromiseId) -> bool {
        let invocation = RpcBlockingCounterClient::upsert(counter_name)
            .await
            .trigger_inc_after_promise(promise_id)
            .await
            .expect("failed to trigger the blocking invocation");
        let pending = {
            let mut awaiting = Box::pin(invocation.await_result());
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(awaiting.as_mut().poll(cx).is_pending())
            })
            .await
        };
        self.detached = Some(invocation.id().clone());
        pending
    }

    async fn await_detached(&self) -> u64 {
        let id = self.detached.as_ref().expect("no detached invocation");
        golem_rust::Invocation::<u64>::get(id)
            .await_result()
            .await
            .expect("failed to await the detached invocation")
    }

    fn name(&self) -> String {
        self._name.clone()
    }

    async fn test_cancel_completed(&self, counter_name: String) -> (bool, u64) {
        let mut counter = RpcCounterClient::upsert(counter_name).await;
        let invocation = counter
            .trigger_inc_by(5)
            .await
            .expect("failed to trigger the invocation");
        invocation
            .await_result()
            .await
            .expect("failed to await the invocation");
        let cancelled = invocation
            .cancel()
            .await
            .expect("failed to cancel the finished invocation");
        (cancelled, counter.get_value().await)
    }
}

// -- Self-scheduling HTTP poller --
//
// Agent that sends an HTTP POST to a test server on every tick, then
// immediately self-schedules the next tick ~500 ms in the future.
// Used to verify that deleting the environment stops the loop: once the
// environment is gone the scheduler can no longer activate the agent and the
// HTTP server stops receiving pings.

fn datetime_500ms_from_now() -> Datetime {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards");
    let at = now + Duration::from_millis(500);
    Datetime {
        seconds: at.as_secs() as i64,
        nanoseconds: at.subsec_nanos(),
    }
}

#[agent_definition(serial = true)]
pub trait HttpPollingSelfScheduler {
    fn new(name: String) -> Self;

    /// Ping the test server and schedule the next tick 500 ms later.
    async fn tick(&self, host: String, port: u16);
}

struct HttpPollingSelfSchedulerImpl {
    name: String,
}

#[agent_implementation]
impl HttpPollingSelfScheduler for HttpPollingSelfSchedulerImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    async fn tick(&self, host: String, port: u16) {
        let _ = wasi_fetch::Client::new()
            .post(&format!("http://{host}:{port}/ping"))
            .send()
            .await;

        let me = HttpPollingSelfSchedulerClient::upsert(self.name.clone()).await;
        me.schedule_tick(host, port, datetime_500ms_from_now())
            .await
            .expect("failed to schedule polling tick");
    }
}
