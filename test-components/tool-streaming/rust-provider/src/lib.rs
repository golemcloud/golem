use futures_concurrency::prelude::*;
use golem_rust::agentic::{
    AgentStream, Caller, InputStream, InvocationContext, OutputStream, Principal,
    Secret as ConfigSecret, pump_tool_stdin, spawn_local,
};
use golem_rust::golem_agentic::golem::agent::host as agent_host;
use golem_rust::golem_agentic::golem::tool::host::{self as tool_host, ByteStreamFailure};
use golem_rust::permissions::{self, PermissionCard};
use golem_rust::quota::QuotaToken;
use golem_rust::schema::wit::direct::{
    WireError, WirePreflight, WireReader, WireSchemaBuilder, WireWriter,
};
use golem_rust::schema::wit::wire;
use golem_rust::schema::{
    FromSchemaError, QuotaTokenSpec, SchemaBuilder, SchemaType, SchemaValue, TypeId,
};
use golem_rust::secrets::GuestSecretHandle;
use golem_rust::{
    FromSchema, FromWire, IntoSchema, IntoTypedSchemaValue, IntoWire, ToolError, WireSchema,
    agent_definition, agent_implementation, decode_schema_value, encode_schema_graph,
    tool_definition, tool_implementation,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::OnceLock;
use wasi::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};

#[path = "../../rust-caller/src/nested_call.rs"]
mod nested_call;
mod file_probe;
mod file_steps;
mod result_cache;
mod wallet_recovery;
use nested_call::{NestedRpc, Rpc as ToolRpc};

const MARKER: &[u8] = b"marker:";

// Tests change only this data byte when loading a fresh Store to model collection timing.
#[used]
static DISPOSAL_SCHEDULE: [u8; 25] = *b"tool-gc-schedule-marker:0";

// Polls `call` once, lets the host run for `turns` turns, and drops `call` while it is pending.
// Then it makes the host call of `checkpoint`, which a test can observe: the test knows that the
// guest dropped `call` when the checkpoint call starts.
async fn drop_pending_early(call: impl Future, turns: u64, checkpoint: impl AsyncFnOnce()) -> u64 {
    let mut call = Box::pin(call);
    std::future::poll_fn(|cx| {
        let _ = call.as_mut().poll(cx);
        std::task::Poll::Ready(())
    })
    .await;
    for _ in 0..turns {
        golem_rust::wasip3::wit_bindgen::yield_async().await;
    }
    drop(call);
    checkpoint().await;
    turns
}

async fn race_p3_sleeps(secs: Vec<u64>) -> u64 {
    let waits: Vec<_> = secs
        .into_iter()
        .map(|secs| async move {
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                secs.saturating_mul(1_000_000_000),
            )
            .await;
            secs
        })
        .collect();
    waits.race().await
}

async fn sleep_ms(millis: u32) {
    golem_rust::wasip3::clocks::monotonic_clock::wait_for(u64::from(millis) * 1_000_000).await;
}

async fn start_pending_return_tail(tail: impl Future<Output = ()> + 'static) {
    let started = Rc::new(Cell::new(false));
    let signal = started.clone();
    spawn_local(async move {
        let mut tail = std::pin::pin!(tail);
        std::future::poll_fn(|cx| {
            assert!(tail.as_mut().poll(cx).is_pending());
            signal.set(true);
            std::task::Poll::Ready(())
        })
        .await;
        tail.await;
    });
    while !started.get() {
        golem_rust::wasip3::wit_bindgen::yield_async().await;
    }
}

#[tool_definition(version = "1.0.0")]
pub trait ReturnBoundaryProbe {
    async fn valid(&self) -> String;
    async fn malformed(&self) -> String;
    async fn unpadded(&self) -> String;
    async fn pending_http(&self, authority: String) -> String;
}

struct ReturnBoundaryProbeImpl;

#[tool_implementation]
impl ReturnBoundaryProbe for ReturnBoundaryProbeImpl {
    async fn valid(&self) -> String {
        unreachable!("the raw invoker handles this command")
    }

    async fn malformed(&self) -> String {
        unreachable!("the raw invoker handles this command")
    }

    async fn unpadded(&self) -> String {
        unreachable!("the raw invoker handles this command")
    }

    async fn pending_http(&self, _authority: String) -> String {
        unreachable!("the raw invoker handles this command")
    }

    // Return raw wire data so the SDK cannot turn the malformed payload into a typed error.
    fn __tool_invoke(
        command_path: Vec<String>,
        input: wire::TypedSchemaValue,
        _stdin: Option<InputStream>,
        _stdout: Option<golem_rust::golem_agentic::golem::tool::streams::ToolOutputWriter>,
        _stderr: Option<golem_rust::golem_agentic::golem::tool::streams::ToolOutputWriter>,
        _context: InvocationContext,
    ) -> golem_rust::agentic::ToolInvokeFuture {
        Box::pin(async move {
            if command_path == ["pending-http"] {
                let input = golem_rust::decode_typed_schema_value_owned(input).unwrap();
                let SchemaValue::Record { fields } = input.value() else {
                    panic!("expected probe input record");
                };
                let SchemaValue::String(authority) = &fields[0] else {
                    panic!("expected HTTP authority");
                };
                let authority = authority.clone();
                start_pending_return_tail(async move {
                    fetch_checkpoint(&authority).await;
                    let _ = golem_rust::create_promise().await;
                })
                .await;
            } else {
                start_pending_return_tail(async {
                    sleep_ms(1_000).await;
                    let _ = golem_rust::create_promise().await;
                })
                .await;
            }
            let mut result = golem_rust::encode_typed_schema_value(
                &"raw-return-control"
                    .to_string()
                    .into_typed_schema_value()
                    .unwrap(),
            )
            .unwrap();
            if command_path == ["malformed"] {
                result.graph.root = i32::MAX;
            }
            Ok(
                golem_rust::golem_agentic::exports::golem::tool::guest::InvocationResult {
                    result: Some(result),
                    stdout: None,
                    stderr: None,
                },
            )
        })
    }
}

async fn fetch_checkpoint(authority: &str) -> String {
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_bindgen::StreamResult;
    use golem_rust::wasip3::wit_future;

    let headers = types::Fields::from_list(&[]).expect("valid checkpoint fields");
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
    request
        .set_method(&types::Method::Get)
        .expect("set checkpoint method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set checkpoint scheme");
    request
        .set_authority(Some(authority))
        .expect("set checkpoint authority");
    request
        .set_path_with_query(Some("/checkpoint"))
        .expect("set checkpoint path");
    let send = async move {
        client::send(request)
            .await
            .expect("send checkpoint request")
    };
    let finish = async move {
        trailers_tx
            .write(Ok(None))
            .await
            .expect("finish checkpoint request");
        transmit.await.expect("transmit checkpoint request");
    };
    let (response, ()) = (send, finish).join().await;
    let status = response.get_status_code();
    let (response_done_tx, response_done_rx) = wit_future::new(|| Ok(()));
    let (mut body, trailers) = types::Response::consume_body(response, response_done_rx);
    let mut body_bytes = Vec::new();
    let mut buffer = Vec::with_capacity(1024);
    loop {
        let (result, next_buffer) = body.read(buffer).await;
        buffer = next_buffer;
        match result {
            StreamResult::Complete(len) => {
                body_bytes.extend_from_slice(&buffer[..len]);
                buffer.clear();
            }
            StreamResult::Dropped => break,
            StreamResult::Cancelled => panic!("checkpoint response body read was cancelled"),
        }
    }
    drop(body);
    trailers.await.expect("checkpoint response trailers");
    response_done_tx
        .write(Ok(()))
        .await
        .expect("finish checkpoint response");
    format!("{status} {}", String::from_utf8_lossy(&body_bytes))
}

/// Waits `nap_ms`, then GETs `http://{authority}/checkpoint`, both raced against a watchdog wait
/// of `watchdog_ms`. A zero `watchdog_ms` runs without the watchdog.
async fn nap_then_fetch(nap_ms: u32, authority: &str, watchdog_ms: u32) -> String {
    let work = async {
        if nap_ms > 0 {
            sleep_ms(nap_ms).await;
        }
        fetch_checkpoint(authority).await
    };
    if watchdog_ms == 0 {
        return work.await;
    }
    let watchdog = async {
        sleep_ms(watchdog_ms).await;
        "watchdog fired".to_string()
    };
    (work, watchdog).race().await
}

#[agent_definition(serial = true)]
pub trait NapFetchOwner {
    fn new(name: String) -> Self;

    async fn nap_then_fetch(&self, nap_ms: u32, authority: String, watchdog_ms: u32) -> String;

    async fn follow_up(&self) -> String;
}

struct NapFetchOwnerImpl;

#[agent_implementation]
impl NapFetchOwner for NapFetchOwnerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn nap_then_fetch(&self, nap_ms: u32, authority: String, watchdog_ms: u32) -> String {
        nap_then_fetch(nap_ms, &authority, watchdog_ms).await
    }

    async fn follow_up(&self) -> String {
        "settled".to_string()
    }
}

/// The same methods as [`NapFetchOwner`] on an agent that is not serial, so that its
/// invocations, and the tool invocations it hosts, overlap.
#[agent_definition(serial = false)]
pub trait ConcurrentNapFetchOwner {
    fn new(name: String) -> Self;

    async fn nap_then_fetch(&self, nap_ms: u32, authority: String, watchdog_ms: u32) -> String;

    async fn follow_up(&self) -> String;
}

struct ConcurrentNapFetchOwnerImpl;

#[agent_implementation]
impl ConcurrentNapFetchOwner for ConcurrentNapFetchOwnerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn nap_then_fetch(&self, nap_ms: u32, authority: String, watchdog_ms: u32) -> String {
        nap_then_fetch(nap_ms, &authority, watchdog_ms).await
    }

    async fn follow_up(&self) -> String {
        "settled".to_string()
    }
}

/// The caller that this component's start-up code read, in a Store that runs under Golem.
static START_UP_CALLER: OnceLock<String> = OnceLock::new();

/// Start-up code that reads the caller while the component starts. Rust 1.100 runs every
/// constructor in the reactor `_initialize`, which the component's start function calls. It reads
/// the caller only under Golem: metadata discovery starts the component without
/// `GOLEM_AGENT_ID`, and every Golem host function traps there.
#[ctor::ctor]
fn read_the_caller_at_start_up() {
    if std::env::var_os("GOLEM_AGENT_ID").is_some() {
        let caller: Caller =
            golem_rust::golem_agentic::golem::agent::invocation_context::caller().into();
        let _ = START_UP_CALLER.set(caller_text(&caller));
    }
}

/// Both roles of a caller: `<original>|<immediate>`, each as `<kind> <pair text>` or `anonymous`.
fn caller_text(caller: &golem_rust::agentic::Caller) -> String {
    format!("{}|{}", caller.original(), caller.immediate())
}

/// An agent that reports the caller of each of its invocations and counts its bumps.
#[agent_definition(serial = true)]
pub trait CallerReport {
    fn new(name: String) -> Self;

    async fn report(&self, context: InvocationContext) -> String;

    fn bump(&mut self);

    fn count(&self) -> u32;

    /// Counts the call as a bump and reports its caller.
    async fn report_and_bump(&mut self, context: InvocationContext) -> String;
}

struct CallerReportImpl {
    count: u32,
}

#[agent_implementation]
impl CallerReport for CallerReportImpl {
    fn new(_name: String) -> Self {
        Self { count: 0 }
    }

    async fn report(&self, context: InvocationContext) -> String {
        caller_text(context.caller())
    }

    fn bump(&mut self) {
        self.count += 1;
    }

    fn count(&self) -> u32 {
        self.count
    }

    async fn report_and_bump(&mut self, context: InvocationContext) -> String {
        self.count += 1;
        caller_text(context.caller())
    }
}

/// Two seconds from now, for a scheduled call.
fn two_seconds_from_now() -> golem_rust::bindings::golem::agent::host::Datetime {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        + std::time::Duration::from_secs(2);
    golem_rust::bindings::golem::agent::host::Datetime {
        seconds: at.as_secs() as i64,
        nanoseconds: at.subsec_nanos(),
    }
}

#[derive(Debug, Clone, ToolError)]
pub enum ClockRaceError {
    #[tool_error(kind = "runtime-error", exit_code = 1)]
    Failed { message: String },
}

#[tool_definition(version = "1.0.0")]
pub trait ClockRace {
    async fn race_p3_sleeps(&self, secs: Vec<u64>) -> Result<u64, ClockRaceError>;
    async fn drop_p3_sleep_early(&self, secs: u64, turns: u64) -> Result<u64, ClockRaceError>;
    async fn drop_p3_sleep_until_early(&self, secs: u64, turns: u64)
    -> Result<u64, ClockRaceError>;
    async fn race_promise_and_p3_sleep(&self, secs: u64) -> Result<String, ClockRaceError>;
    async fn polling_loop_vs_watchdog(&self) -> Result<String, ClockRaceError>;
    async fn nap_then_fetch(
        &self,
        nap_ms: u32,
        authority: String,
        watchdog_ms: u32,
    ) -> Result<String, ClockRaceError>;
    async fn follow_up(&self) -> Result<String, ClockRaceError>;
    async fn fail(&self, message: String) -> Result<String, ClockRaceError>;
    async fn write_fetch_read(
        &self,
        path: String,
        contents: String,
        authority: String,
    ) -> Result<String, ClockRaceError>;
    async fn read_clocks(&self) -> Result<u64, ClockRaceError>;
    async fn write_blob(
        &self,
        container: String,
        object: String,
        contents: String,
    ) -> Result<String, ClockRaceError>;
}

struct ClockRaceImpl;

#[tool_implementation]
impl ClockRace for ClockRaceImpl {
    async fn race_p3_sleeps(&self, secs: Vec<u64>) -> Result<u64, ClockRaceError> {
        Ok(race_p3_sleeps(secs).await)
    }

    // Starts a wait, lets the host run for `turns` turns, drops the wait while it is pending, and
    // waits until now.
    async fn drop_p3_sleep_early(&self, secs: u64, turns: u64) -> Result<u64, ClockRaceError> {
        let wait = golem_rust::wasip3::clocks::monotonic_clock::wait_for(
            secs.saturating_mul(1_000_000_000),
        );
        let checkpoint = async || {
            golem_rust::wasip3::clocks::monotonic_clock::wait_until(
                golem_rust::wasip3::clocks::monotonic_clock::now(),
            )
            .await
        };
        Ok(drop_pending_early(wait, turns, checkpoint).await)
    }

    // Starts a wait until `secs` from now, lets the host run for `turns` turns, drops the wait
    // while it is pending, and waits for no time.
    async fn drop_p3_sleep_until_early(
        &self,
        secs: u64,
        turns: u64,
    ) -> Result<u64, ClockRaceError> {
        let deadline = golem_rust::wasip3::clocks::monotonic_clock::now()
            .saturating_add(secs.saturating_mul(1_000_000_000));
        let wait = golem_rust::wasip3::clocks::monotonic_clock::wait_until(deadline);
        let checkpoint = async || golem_rust::wasip3::clocks::monotonic_clock::wait_for(0).await;
        Ok(drop_pending_early(wait, turns, checkpoint).await)
    }

    async fn race_promise_and_p3_sleep(&self, secs: u64) -> Result<String, ClockRaceError> {
        let promise_id = golem_rust::create_promise().await;
        let promise = async {
            golem_rust::await_promise(&promise_id).await;
            "promise".to_string()
        };
        let timer = async {
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                secs.saturating_mul(1_000_000_000),
            )
            .await;
            "timer".to_string()
        };
        Ok((promise, timer).race().await)
    }

    async fn polling_loop_vs_watchdog(&self) -> Result<String, ClockRaceError> {
        let flag = Rc::new(Cell::new(false));
        let set_flag = {
            let flag = flag.clone();
            async move {
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(3_000_000_000).await;
                flag.set(true);
            }
        };
        let poll = {
            let flag = flag.clone();
            async move {
                loop {
                    if flag.get() {
                        break "flag".to_string();
                    }
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(100_000_000).await;
                }
            }
        };
        let watchdog = async {
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(600_000_000_000).await;
            "watchdog".to_string()
        };
        let (_, result) = (set_flag, (poll, watchdog).race()).join().await;
        Ok(result)
    }

    async fn nap_then_fetch(
        &self,
        nap_ms: u32,
        authority: String,
        watchdog_ms: u32,
    ) -> Result<String, ClockRaceError> {
        Ok(nap_then_fetch(nap_ms, &authority, watchdog_ms).await)
    }

    async fn follow_up(&self) -> Result<String, ClockRaceError> {
        Ok("settled".to_string())
    }

    async fn fail(&self, message: String) -> Result<String, ClockRaceError> {
        Err(ClockRaceError::Failed { message })
    }

    // Writes `contents` to the agent's file at `path`, waits for `GET /checkpoint`, then reads
    // the file back, so a body that runs meanwhile can write it too.
    async fn write_fetch_read(
        &self,
        path: String,
        contents: String,
        authority: String,
    ) -> Result<String, ClockRaceError> {
        let failed = |message: String| ClockRaceError::Failed { message };
        write_owner_file(&path, contents.as_bytes()).map_err(failed)?;
        fetch_checkpoint(&authority).await;
        read_owner_file(&path).map_err(failed)
    }

    async fn read_clocks(&self) -> Result<u64, ClockRaceError> {
        let wall = wasi::clocks::wall_clock::now();
        let system = golem_rust::wasip3::clocks::system_clock::now();
        Ok(wall.seconds.max(system.seconds.max(0) as u64))
    }

    async fn write_blob(
        &self,
        container: String,
        object: String,
        contents: String,
    ) -> Result<String, ClockRaceError> {
        use golem_rust::bindings::wasi::blobstore::{blobstore, types::OutgoingValue};

        let failed = |error| ClockRaceError::Failed {
            message: format!("{error:?}"),
        };
        let target = blobstore::get_container(container.clone())
            .await
            .map_err(failed)?;
        let value = OutgoingValue::new_outgoing_value();
        let (mut writer, reader) = golem_rust::wit_stream::new::<u8>();
        value
            .outgoing_value_write_body(reader)
            .map_err(|()| ClockRaceError::Failed {
                message: "host could not attach the blob body stream".into(),
            })?;
        let remaining = writer.write_all(contents.as_bytes().to_vec()).await;
        if !remaining.is_empty() {
            return Err(ClockRaceError::Failed {
                message: "host did not consume the complete blob body".into(),
            });
        }
        drop(writer);
        target
            .write_data(object.clone(), &value)
            .await
            .map_err(failed)?;
        Ok(format!("blob:{container}/{object}:{contents}"))
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct MatrixDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct MatrixRequest {
    pub source: String,
    pub dimensions: MatrixDimensions,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct MatrixResult {
    pub provider: String,
    pub command: String,
    pub normalized_source: String,
    pub weighted_size: i64,
    pub label_summary: String,
    pub principal: String,
    pub owner_agent_id: String,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct MatrixRejection {
    pub field: String,
    pub reason: String,
    pub retryable: bool,
}

#[derive(Debug, Clone, ToolError)]
pub enum MatrixError {
    #[tool_error(kind = "usage-error", exit_code = 2)]
    Rejected(MatrixRejection),
}

pub struct MatrixArtifactSubtree;

#[tool_definition(version = "1.0.0")]
pub trait MatrixCore {
    #[command(subtree = Artifact)]
    fn artifact(&self) -> MatrixArtifactSubtree;
}

struct MatrixCoreImpl;

#[tool_implementation]
impl MatrixCore for MatrixCoreImpl {
    fn artifact(&self) -> MatrixArtifactSubtree {
        MatrixArtifactSubtree
    }
}

#[tool_definition]
pub trait Artifact {
    async fn inspect(
        &self,
        request: MatrixRequest,
        multiplier: i64,
        context: golem_rust::agentic::InvocationContext,
    ) -> Result<MatrixResult, MatrixError>;
}

struct MatrixArtifactImpl;

/// Both roles of the caller: `"<original>|<immediate>"`, each `"<kind> <pair text>"` or
/// `"anonymous"`.
fn matrix_principal(caller: &golem_rust::agentic::Caller) -> String {
    caller_text(caller)
}

#[tool_implementation]
impl Artifact for MatrixArtifactImpl {
    async fn inspect(
        &self,
        request: MatrixRequest,
        multiplier: i64,
        context: golem_rust::agentic::InvocationContext,
    ) -> Result<MatrixResult, MatrixError> {
        if request.source == "reject.me" {
            return Err(MatrixError::Rejected(MatrixRejection {
                field: "request.source".to_string(),
                reason: "unsupported source".to_string(),
                retryable: false,
            }));
        }
        let metadata = golem_rust::get_self_metadata()
            .await
            .expect("matrix owner metadata");
        Ok(MatrixResult {
            provider: "rust".to_string(),
            command: "artifact/inspect".to_string(),
            normalized_source: request.source.to_uppercase(),
            weighted_size: i64::from(request.dimensions.width)
                * i64::from(request.dimensions.height)
                * multiplier
                + request.labels.len() as i64,
            label_summary: request
                .labels
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("|"),
            principal: matrix_principal(context.caller()),
            owner_agent_id: metadata.agent_id.uuid.to_string(),
        })
    }
}

pub struct MatrixCapacityToken(QuotaToken);

impl WireSchema for MatrixCapacityToken {
    fn wire_type_id() -> String {
        QuotaToken::wire_type_id()
    }

    fn append_schema(builder: &mut WireSchemaBuilder) -> i32 {
        builder.push(wire::SchemaTypeBody::QuotaTokenType(wire::QuotaTokenSpec {
            resource_name: Some("matrix-capacity".to_string()),
        }))
    }
}

impl FromWire for MatrixCapacityToken {
    fn read_wire(reader: &mut WireReader, index: i32) -> Result<Self, WireError> {
        QuotaToken::read_wire(reader, index).map(Self)
    }
}

impl IntoWire for MatrixCapacityToken {
    fn preflight(&self, resources: &mut WirePreflight) -> Result<(), WireError> {
        self.0.preflight(resources)
    }

    fn write_wire(&self, writer: &mut WireWriter) -> Result<i32, WireError> {
        self.0.write_wire(writer)
    }
}

impl IntoSchema for MatrixCapacityToken {
    fn type_id() -> TypeId {
        QuotaToken::type_id()
    }

    fn register_in(_builder: &mut SchemaBuilder) -> SchemaType {
        SchemaType::quota_token(QuotaTokenSpec {
            resource_name: Some("matrix-capacity".to_string()),
        })
    }

    fn to_value(&self) -> SchemaValue {
        self.0.to_value()
    }
}

impl FromSchema for MatrixCapacityToken {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        QuotaToken::from_value(value).map(Self)
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct SecretExchange {
    pub provider: String,
    pub principal: String,
    pub owner_agent_id: String,
    pub revealed: bool,
    pub secret: GuestSecretHandle,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct QuotaExchange {
    pub provider: String,
    pub principal: String,
    pub owner_agent_id: String,
    pub reserved: bool,
    pub token: MatrixCapacityToken,
}

#[derive(Debug, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct PermissionExchange {
    pub provider: String,
    pub principal: String,
    pub owner_agent_id: String,
    pub card: PermissionCard,
}

#[derive(Debug, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct PermissionIssue {
    pub card: PermissionCard,
    pub issuer: String,
    pub principal: String,
    pub owner_agent_id: String,
}

#[tool_definition(version = "1.0.0")]
pub trait MatrixPermissionIssuer {
    async fn issue(&self, context: golem_rust::agentic::InvocationContext) -> PermissionIssue;
}

struct MatrixPermissionIssuerImpl;

#[tool_implementation]
impl MatrixPermissionIssuer for MatrixPermissionIssuerImpl {
    async fn issue(&self, context: InvocationContext) -> PermissionIssue {
        let card = permissions::derive_from_wallet(&Default::default(), None)
            .await
            .expect("matrix permission issuer derives a card from the owner wallet");
        let permissions::PersistentCard::Concrete(card) = card else {
            panic!("matrix permission issuer expects a concrete card");
        };
        let owner_agent_id = golem_rust::get_self_metadata()
            .await
            .expect("matrix permission issuer owner metadata")
            .agent_id
            .uuid
            .to_string();
        PermissionIssue {
            card,
            issuer: "rust".to_string(),
            principal: matrix_principal(context.caller()),
            owner_agent_id,
        }
    }
}

pub struct MatrixSecretSubtree;
pub struct MatrixQuotaSubtree;
pub struct MatrixPermissionsSubtree;
pub struct MatrixTypedSubtree;

#[tool_definition(version = "1.0.0")]
pub trait MatrixResource {
    #[command(subtree = Secret)]
    fn secret(&self) -> MatrixSecretSubtree;

    #[command(subtree = Quota)]
    fn quota(&self) -> MatrixQuotaSubtree;

    #[command(subtree = Permissions)]
    fn permissions(&self) -> MatrixPermissionsSubtree;

    #[command(subtree = Typed)]
    fn typed(&self) -> MatrixTypedSubtree;
}

struct MatrixResourceImpl;

#[tool_implementation]
impl MatrixResource for MatrixResourceImpl {
    fn secret(&self) -> MatrixSecretSubtree {
        MatrixSecretSubtree
    }

    fn quota(&self) -> MatrixQuotaSubtree {
        MatrixQuotaSubtree
    }

    fn permissions(&self) -> MatrixPermissionsSubtree {
        MatrixPermissionsSubtree
    }

    fn typed(&self) -> MatrixTypedSubtree {
        MatrixTypedSubtree
    }
}

async fn matrix_resource_evidence(
    caller: &golem_rust::agentic::Caller,
) -> (String, String, String) {
    let owner_agent_id = golem_rust::get_self_metadata()
        .await
        .expect("matrix resource owner metadata")
        .agent_id
        .uuid
        .to_string();
    ("rust".to_string(), matrix_principal(caller), owner_agent_id)
}

#[tool_definition]
pub trait Secret {
    async fn exchange(
        &self,
        secret: GuestSecretHandle,
        context: golem_rust::agentic::InvocationContext,
    ) -> SecretExchange;
}

struct SecretImpl;

#[tool_implementation]
impl Secret for SecretImpl {
    async fn exchange(
        &self,
        secret: GuestSecretHandle,
        context: InvocationContext,
    ) -> SecretExchange {
        let (provider, principal, owner_agent_id) =
            matrix_resource_evidence(context.caller()).await;
        let revealed = reveal_string(&secret)
            .await
            .map(|value| value == "matrix-secret-value")
            .unwrap_or(false);
        SecretExchange {
            provider,
            principal,
            owner_agent_id,
            revealed,
            secret,
        }
    }
}

/// Fails with a declared error that returns the caller's quota token.
#[tool_definition]
pub trait QuotaRefusal {
    async fn refuse(&self, token: MatrixCapacityToken) -> Result<(), QuotaRefusalError>;
}

struct QuotaRefusalImpl;

#[tool_implementation]
impl QuotaRefusal for QuotaRefusalImpl {
    async fn refuse(&self, token: MatrixCapacityToken) -> Result<(), QuotaRefusalError> {
        Err(QuotaRefusalError::Returned { token })
    }
}

#[tool_definition]
pub trait Quota {
    async fn exchange(
        &self,
        token: MatrixCapacityToken,
        context: golem_rust::agentic::InvocationContext,
    ) -> QuotaExchange;
}

struct QuotaImpl;

#[tool_implementation]
impl Quota for QuotaImpl {
    async fn exchange(
        &self,
        token: MatrixCapacityToken,
        context: InvocationContext,
    ) -> QuotaExchange {
        let (provider, principal, owner_agent_id) =
            matrix_resource_evidence(context.caller()).await;
        let reserved = match token.0.reserve(1).await {
            Ok(reservation) => {
                reservation.commit(1).await;
                true
            }
            Err(_) => false,
        };
        QuotaExchange {
            provider,
            principal,
            owner_agent_id,
            reserved,
            token,
        }
    }
}

#[tool_definition]
pub trait Permissions {
    async fn exchange(
        &self,
        card: PermissionCard,
        context: golem_rust::agentic::InvocationContext,
    ) -> PermissionExchange;
}

struct PermissionsImpl;

#[tool_implementation]
impl Permissions for PermissionsImpl {
    async fn exchange(
        &self,
        card: PermissionCard,
        context: InvocationContext,
    ) -> PermissionExchange {
        // Panics unless the received card is present and known to the host.
        let _ = card.id().await;
        let (provider, principal, owner_agent_id) =
            matrix_resource_evidence(context.caller()).await;
        PermissionExchange {
            provider,
            principal,
            owner_agent_id,
            card,
        }
    }
}

#[tool_definition]
pub trait Typed {
    fn transform(&self, input: AgentStream<u32>) -> AgentStream<u32>;
}

struct TypedImpl;

#[tool_implementation]
impl Typed for TypedImpl {
    fn transform(&self, mut input: AgentStream<u32>) -> AgentStream<u32> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            while let Some(value) = input.next().await {
                let value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = writer.finish(Err(error)).await;
                        return;
                    }
                };
                if writer.write_one(value * 3 + 1).await.is_err() {
                    return;
                }
            }
            let _ = writer.close().await;
        });
        output
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct EnvironmentProbeEvidence {
    pub marker: String,
    pub secret: String,
    pub reserved: bool,
}

#[tool_definition(version = "1.0.0")]
pub trait EnvironmentProbe {
    async fn observe(
        &self,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> EnvironmentProbeEvidence;
}

struct EnvironmentProbeImpl;

fn owner_config_string(key: &str) -> Result<String, String> {
    let graph =
        golem_rust::schema::try_into_schema_graph::<String>().map_err(|error| error.to_string())?;
    let expected = encode_schema_graph(&graph).map_err(|error| error.to_string())?;
    let value = agent_host::get_config_value(&[key.to_string()], &expected)
        .map_err(|error| format!("{error:?}"))?;
    let value = decode_schema_value(value).map_err(|error| error.to_string())?;
    String::from_value(&value).map_err(|error| error.to_string())
}

#[tool_implementation]
impl EnvironmentProbe for EnvironmentProbeImpl {
    async fn observe(
        &self,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> EnvironmentProbeEvidence {
        let marker = owner_config_string("marker").expect("caller owner marker is configured");
        let secret = ConfigSecret::<String>::new(vec!["secret".to_string()])
            .get()
            .await
            .expect("caller environment secret is readable and revealable");
        let token = QuotaToken::new("owner-capacity", expected_use);
        let reserved = match token.reserve(amount).await {
            Ok(reservation) => {
                reservation.commit(commit_amount).await;
                true
            }
            Err(_) => false,
        };

        EnvironmentProbeEvidence {
            marker,
            secret,
            reserved,
        }
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct EnvOverlayObservation {
    pub term: Option<String>,
    pub columns: Option<String>,
    pub lines: Option<String>,
    pub golem_agent_id: Option<String>,
}

/// Reports the environment variables that an env overlay sets or must not replace.
#[tool_definition(version = "1.0.0")]
pub trait EnvOverlayProbe {
    async fn observe(&self) -> EnvOverlayObservation;
}

struct EnvOverlayProbeImpl;

#[tool_implementation]
impl EnvOverlayProbe for EnvOverlayProbeImpl {
    async fn observe(&self) -> EnvOverlayObservation {
        EnvOverlayObservation {
            term: std::env::var("TERM").ok(),
            columns: std::env::var("COLUMNS").ok(),
            lines: std::env::var("LINES").ok(),
            golem_agent_id: std::env::var("GOLEM_AGENT_ID").ok(),
        }
    }
}

#[tool_definition(version = "1.0.0")]
pub trait MiddlewareProbe {
    async fn apply(&self, context: golem_rust::tool::InvocationContext, value: String) -> String;
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct SecretPolicyObservation {
    pub label: String,
    pub config_resolved: bool,
    pub configured_secret_revealed: bool,
    pub input_secret_revealed: bool,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct SecretPolicyEvidence {
    pub middleware: Vec<SecretPolicyObservation>,
    pub leaf_revealed: bool,
}

#[tool_definition(version = "1.0.0")]
pub trait SecretPolicyProbe {
    async fn inspect(&self, value: GuestSecretHandle) -> SecretPolicyEvidence;
}

async fn reveal_string(value: &GuestSecretHandle) -> Result<String, String> {
    let graph =
        golem_rust::schema::try_into_schema_graph::<String>().map_err(|error| error.to_string())?;
    let expected = encode_schema_graph(&graph).map_err(|error| error.to_string())?;
    let borrowed = value
        .borrow_handle()
        .ok_or_else(|| "secret handle was transferred".to_string())?;
    let value = golem_rust::bindings::golem::secrets::reveal::reveal(&borrowed, expected)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let value = decode_schema_value(value).map_err(|error| error.to_string())?;
    String::from_value(&value).map_err(|error| error.to_string())
}

struct SecretPolicyProbeImpl;

#[tool_implementation]
impl SecretPolicyProbe for SecretPolicyProbeImpl {
    async fn inspect(&self, value: GuestSecretHandle) -> SecretPolicyEvidence {
        SecretPolicyEvidence {
            middleware: Vec::new(),
            leaf_revealed: reveal_string(&value).await.is_ok(),
        }
    }
}

struct MiddlewareProbeImpl;

struct TrapIsolationMiddleware;

impl TrapIsolationMiddleware {
    fn new() -> Self {
        Self
    }
}

#[golem_rust::tool_middleware(name = "nested-trap-isolation", constructor = TrapIsolationMiddleware::new)]
impl MiddlewareProbeMiddleware for TrapIsolationMiddleware {
    async fn apply(
        &self,
        underlying: &MiddlewareProbeUnderlying,
        _context: InvocationContext,
        value: String,
    ) -> Result<String, golem_rust::tool::ToolInvokeError<std::convert::Infallible>> {
        if value == "parent-trap" {
            let first = underlying
                .start_apply("cascade-blocked(first)".to_string())
                .await?;
            let second = underlying
                .start_apply("cascade-blocked(second)".to_string())
                .await?;
            wait_at_promise_checkpoint("parent-descendants-admitted").await;
            drop((first, second));
            panic!("deterministic middleware parent trap");
        }
        let failure = underlying
            .apply("nested-permanent-trap".to_string())
            .await
            .expect_err("child must trap without destroying its middleware Store");
        assert!(matches!(
            failure,
            golem_rust::tool::ToolInvokeError::InternalError(ref message)
                if message.contains("unreachable")
        ));
        let first = underlying.apply("healthy-first".to_string()).await?;
        let second = underlying.apply("healthy-second".to_string()).await?;
        Ok(format!("handled[{first}|{second}]"))
    }
}

#[tool_implementation]
impl MiddlewareProbe for MiddlewareProbeImpl {
    async fn apply(&self, context: InvocationContext, value: String) -> String {
        if value == "nested-permanent-trap" {
            panic!("deterministic nested child trap");
        }
        if value.starts_with("race-cancelled(") {
            let _ = golem_rust::generate_idempotency_key();
            let cancelled = async {
                context.signal().cancelled().await;
            };
            (
                wait_at_promise_checkpoint("middleware-race-cancelled"),
                cancelled,
            )
                .race()
                .await;
            assert!(context.signal().is_requested());
            return format!("leaf({value})");
        }
        if value.starts_with("early-child(") || value.starts_with("race-detached(") {
            let _ = golem_rust::generate_idempotency_key();
            if value.starts_with("early-child(")
                && std::env::var("PROVIDER_PROMISE_CHECKPOINT_PORT").is_ok()
            {
                wait_at_promise_checkpoint("middleware-early-child").await;
                return format!("leaf({value})");
            }
            let checkpoint = if value.starts_with("early-child(") {
                "middleware-early-child"
            } else {
                "middleware-race-detached"
            };
            wait_at_crash_checkpoint(&value, checkpoint).await;
            if value == "early-child(fail-after-parent)" {
                panic!("nested middleware child trap after parent return");
            }
        }
        if value.starts_with("partial-completed(")
            || value.starts_with("partial-pending(")
            || value.starts_with("approval-")
        {
            announce_middleware_probe_effect(&value).await;
            if value.starts_with("partial-pending(") {
                wait_at_crash_checkpoint(&value, "middleware-partial-pending").await;
            }
        }
        if value.starts_with("lifecycle-effect(") {
            announce_middleware_probe_effect(&value).await;
        }
        if value.starts_with("cascade-blocked(") {
            wait_at_crash_checkpoint(&value, "cascade-blocked-leaf").await;
        }
        if value.starts_with("cascade-trap(") {
            panic!("mixed lifecycle cascade trap");
        }
        if value.starts_with("rate-limit-crash(") {
            announce_middleware_probe_effect(&value).await;
            wait_at_crash_checkpoint(&value, "rate-limit-leaf-after-effect").await;
        }
        format!("leaf({value})")
    }
}

async fn announce_middleware_probe_effect(value: &str) {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_future;

    let port = std::env::var("MIDDLEWARE_PROBE_EFFECT_PORT")
        .expect("middleware probe effect port is configured");
    let headers = types::Fields::from_list(&[]).expect("valid effect fields");
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set effect method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set effect scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set effect authority");
    request
        .set_path_with_query(Some(&format!("/{value}")))
        .expect("set effect path");
    let send = async move { client::send(request).await.expect("send probe effect") };
    let finish = async move {
        trailers_tx
            .write(Ok(None))
            .await
            .expect("finish effect trailers");
        transmit.await.expect("transmit probe effect");
    };
    let (response, ()) = (send, finish).join().await;
    assert_eq!(response.get_status_code(), 204);
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
pub struct TypedOutputItem {
    pub ordinal: u32,
    pub label: String,
    pub asymmetric_extra: u64,
}

#[tool_definition(version = "1.0.0")]
pub trait TypedOutputStream {
    async fn produce(&self, tag: String) -> AgentStream<TypedOutputItem>;
}

struct TypedOutputStreamImpl;

#[tool_implementation]
impl TypedOutputStream for TypedOutputStreamImpl {
    async fn produce(&self, tag: String) -> AgentStream<TypedOutputItem> {
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(TypedOutputItem {
                    ordinal: 11,
                    label: format!("{tag}-first"),
                    asymmetric_extra: 1_001,
                })
                .await
                .expect("write first typed tool output item");
            if std::env::var("PROVIDER_PROMISE_CHECKPOINT_PORT").is_ok() {
                wait_at_promise_checkpoint("typed-output-after-first").await;
            } else {
                wait_at_crash_checkpoint(&tag, "typed-output-after-first").await;
            }
            writer
                .write_all([
                    TypedOutputItem {
                        ordinal: 29,
                        label: format!("{tag}-second"),
                        asymmetric_extra: 2_003,
                    },
                    TypedOutputItem {
                        ordinal: 47,
                        label: format!("{tag}-third"),
                        asymmetric_extra: 4_009,
                    },
                ])
                .await
                .expect("write remaining typed tool output items");
            writer.close().await.expect("close typed tool output");
        });
        output
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
pub struct TypedInputItem {
    pub label: String,
    pub ordinal: u32,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
pub struct TypedInputEvidence {
    pub label: String,
    pub ordinal: u32,
}

#[tool_definition(version = "1.0.0")]
pub trait TypedInputStream {
    async fn consume(
        &self,
        context: golem_rust::tool::InvocationContext,
        input: AgentStream<TypedInputItem>,
    ) -> Result<Vec<TypedInputEvidence>, StreamingError>;
}

struct TypedInputStreamImpl;

#[tool_implementation]
impl TypedInputStream for TypedInputStreamImpl {
    async fn consume(
        &self,
        context: InvocationContext,
        mut input: AgentStream<TypedInputItem>,
    ) -> Result<Vec<TypedInputEvidence>, StreamingError> {
        let read = async {
            let first = input
                .next()
                .await
                .expect("typed tool input has a first item")
                .expect("read first typed tool input item");
            wait_at_promise_checkpoint("typed-input-provider-consumed-first").await;
            let mut evidence = vec![TypedInputEvidence {
                label: first.label,
                ordinal: first.ordinal,
            }];
            while let Some(item) = input.next().await {
                let item = item.expect("read remaining typed tool input item");
                evidence.push(TypedInputEvidence {
                    label: item.label,
                    ordinal: item.ordinal,
                });
            }
            Ok(evidence)
        };
        let cancelled = async {
            context.signal().cancelled().await;
            Err(StreamingError::Cancelled)
        };
        (read, cancelled).race().await
    }
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
pub struct StreamSummary {
    pub chunks_read: u32,
    pub bytes_read: u64,
    pub output_closed: bool,
}

#[derive(Debug, Clone, ToolError)]
pub enum StreamingError {
    #[tool_error(kind = "runtime-error", exit_code = 7)]
    Declared { bytes_read: u64 },
    #[tool_error(kind = "runtime-error", exit_code = 130)]
    Cancelled,
}

impl golem_rust::agentic::IsCancelled for StreamingError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

#[derive(ToolError)]
pub enum QuotaRefusalError {
    #[tool_error(kind = "runtime-error", exit_code = 9)]
    Returned { token: MatrixCapacityToken },
}

#[derive(Debug, Clone, ToolError)]
pub enum SecretEchoError {
    #[tool_error(kind = "runtime-error", exit_code = 8)]
    Returned { value: GuestSecretHandle },
}

#[derive(IntoSchema)]
struct RawRunInput {
    mode: String,
}

#[derive(IntoSchema)]
struct RawCapableInput {
    path: String,
}

/// The canonical input of `bash run`: the positional script, then the options.
#[derive(IntoSchema)]
struct RawBashInput {
    script: String,
    cwd: String,
    timeout: u32,
}

/// The result of `bash run`; the script's output is streamed, not part of it.
#[derive(FromSchema)]
struct BashOutput {
    exit_code: u8,
    #[allow(dead_code)]
    cwd: String,
}

/// Runs `script` with the built-in `bash` tool and returns what the script wrote to stdout.
/// Bash streams the script's stdout and stderr, so both are read while the call runs.
async fn run_bash(script: &str) -> String {
    use futures_concurrency::prelude::*;

    let input = RawBashInput {
        script: script.to_string(),
        cwd: String::new(),
        timeout: 60,
    }
    .into_typed_schema_value()
    .expect("encode bash input");
    let (stdout_target, mut stdout) = tool_host::create_output().await;
    let (stderr_target, mut stderr) = tool_host::create_output().await;
    let rpc = ToolRpc::create("bash").expect("bash tool RPC creation failed");
    let run = rpc.invoke_and_await(
        vec!["run".to_string()],
        golem_rust::encode_typed_schema_value(&input).expect("encode bash wire input"),
        None,
        Some(stdout_target),
        Some(stderr_target),
    );
    let read_stdout = async move {
        let mut bytes = Vec::new();
        while let Some(item) = stdout.next().await {
            bytes.extend(item.expect("bash stdout failed"));
        }
        String::from_utf8(bytes).expect("bash stdout is UTF-8")
    };
    let read_stderr = async move {
        let mut bytes = Vec::new();
        while let Some(item) = stderr.next().await {
            bytes.extend(item.expect("bash stderr failed"));
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (result, stdout, stderr) = (run, read_stdout, read_stderr).join().await;
    let result = result.expect("bash result");
    let value = golem_rust::decode_typed_schema_value_owned(
        result.result.expect("bash returns its result"),
    )
    .expect("decode bash result");
    let output = BashOutput::from_value(value.value()).expect("bash result record");
    assert_eq!(output.exit_code, 0, "bash failed: {stderr}");
    stdout
}

/// Writes `text` to stdout and finishes it.
async fn write_text(
    mut stdout: OutputStream,
    text: String,
) -> Result<StreamSummary, StreamingError> {
    let output_closed = !write_chunk(&mut stdout, text.into_bytes()).await;
    let _ = stdout.finish().await;
    Ok(StreamSummary {
        chunks_read: 0,
        bytes_read: 0,
        output_closed,
    })
}

#[tool_definition(version = "1.0.0")]
pub trait Streaming {
    async fn run(
        &self,
        mode: String,
        stdin: InputStream,
        stdout: OutputStream,
        context: golem_rust::agentic::InvocationContext,
    ) -> Result<StreamSummary, StreamingError>;

    async fn no_stream(&self, value: String) -> Result<String, StreamingError>;

    async fn unit(&self);

    async fn terminal_owner(
        &self,
        value: String,
        stdout: OutputStream,
    ) -> Result<String, StreamingError>;

    async fn read_input(&self, value: String, stdin: InputStream)
    -> Result<String, StreamingError>;

    #[command(annotations(read_only = true))]
    async fn cacheable(&self, value: String) -> String;

    async fn invocation_id(&self, rpc_name: Option<String>) -> String;

    async fn echo_secret(
        &self,
        value: GuestSecretHandle,
        fail: bool,
    ) -> Result<GuestSecretHandle, SecretEchoError>;

    async fn optional_streams(
        &self,
        stdin: Option<InputStream>,
        stdout: Option<OutputStream>,
    ) -> Result<StreamSummary, StreamingError>;

    async fn produce(
        &self,
        chunk_count: u32,
        chunk_size: u32,
        stdout: OutputStream,
    ) -> Result<StreamSummary, StreamingError>;

    #[arg(diagnostics, channel = "stderr")]
    async fn dual_reconstruct(
        &self,
        mode: String,
        stdout: OutputStream,
        diagnostics: OutputStream,
    ) -> Result<StreamSummary, StreamingError>;
}

#[tool_definition(version = "1.0.0")]
pub trait CapableStreaming {
    async fn run_capable(
        &self,
        context: golem_rust::tool::InvocationContext,
        path: String,
        stdin: InputStream,
        stdout: OutputStream,
    ) -> Result<StreamSummary, StreamingError>;

    #[arg(diagnostics, channel = "stderr")]
    async fn dual_pressure(
        &self,
        path: String,
        output_size: u64,
        checkpoint_before_terminal: bool,
        stdout: OutputStream,
        diagnostics: OutputStream,
    ) -> Result<StreamSummary, StreamingError>;

    async fn sqlite(&self, path: String, mode: String) -> Result<String, StreamingError>;
}

struct StreamingImpl;

async fn write_chunk(stdout: &mut OutputStream, chunk: Vec<u8>) -> bool {
    stdout.write(chunk).await.is_ok()
}

async fn stream_through_http(
    mode: String,
    mut stdin: InputStream,
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_bindgen::StreamResult;
    use golem_rust::wasip3::{wit_future, wit_stream};

    let port = std::env::var("HTTP_GATE_PORT").expect("HTTP_GATE_PORT is configured");
    let tag = mode
        .strip_prefix("http-")
        .expect("HTTP streaming mode has a tag");
    let headers =
        types::Fields::from_list(&[("x-stream-tag".to_string(), tag.as_bytes().to_vec())])
            .expect("valid HTTP fields");
    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set HTTP method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set HTTP scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set HTTP authority");
    request
        .set_path_with_query(Some(&format!("/{tag}")))
        .expect("set HTTP path");

    let upload = async move {
        let mut chunks_read = 0;
        let mut bytes_read = 0;
        while let Some(item) = stdin.next().await {
            let chunk = item.expect("tool stdin failed during HTTP upload");
            chunks_read += 1;
            bytes_read += chunk.len() as u64;
            assert!(
                body_tx.write_all(chunk).await.is_empty(),
                "HTTP request body closed before tool stdin"
            );
        }
        drop(body_tx);
        trailers_tx
            .write(Ok(None))
            .await
            .expect("finish HTTP request trailers");
        (chunks_read, bytes_read)
    };
    let download = async move {
        let response = client::send(request).await.expect("send HTTP request");
        assert_eq!(response.get_status_code(), 200);
        let (response_done_tx, response_done_rx) = wit_future::new(|| Ok(()));
        let (mut body, trailers) = types::Response::consume_body(response, response_done_rx);
        let mut buffer = Vec::with_capacity(4096);
        let mut output_closed = false;
        loop {
            let (result, next_buffer) = body.read(buffer).await;
            buffer = next_buffer;
            match result {
                StreamResult::Complete(len) => {
                    if stdout.write(buffer[..len].to_vec()).await.is_err() {
                        output_closed = true;
                        break;
                    }
                    buffer.clear();
                }
                StreamResult::Dropped => break,
                StreamResult::Cancelled => panic!("HTTP response body read was cancelled"),
            }
        }
        drop(body);
        trailers.await.expect("read HTTP response trailers");
        response_done_tx
            .write(Ok(()))
            .await
            .expect("acknowledge HTTP response body");
        let _ = stdout.finish().await;
        output_closed
    };
    let finish_transmit = async move {
        transmit.await.expect("transmit HTTP request body");
    };

    let ((chunks_read, bytes_read), output_closed, ()) =
        (upload, download, finish_transmit).join().await;
    Ok(StreamSummary {
        chunks_read,
        bytes_read,
        output_closed,
    })
}

async fn record_native_order_external_effect() {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_future;

    let port =
        std::env::var("NATIVE_ORDER_HTTP_PORT").expect("NATIVE_ORDER_HTTP_PORT is configured");
    let headers = types::Fields::from_list(&[]).expect("valid native-order HTTP fields");
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set native-order HTTP method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set native-order HTTP scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set native-order HTTP authority");
    request
        .set_path_with_query(Some("/"))
        .expect("set native-order HTTP path");
    let receive_response = async move {
        client::send(request)
            .await
            .expect("send native-order HTTP request")
    };
    let finish_request = async move {
        trailers_tx
            .write(Ok(None))
            .await
            .expect("finish native-order HTTP request");
        transmit.await.expect("transmit native-order HTTP request");
    };
    let (response, ()) = (receive_response, finish_request).join().await;
    assert_eq!(response.get_status_code(), 204);
    let (response_done_tx, response_done_rx) = wit_future::new(|| Ok(()));
    let (body, trailers) = types::Response::consume_body(response, response_done_rx);
    response_done_tx
        .write(Ok(()))
        .await
        .expect("finish native-order HTTP response");
    drop(body);
    drop(trailers);
}

fn raw_run_input(mode: &str) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawRunInput {
        mode: mode.to_string(),
    }
    .into_typed_schema_value()
    .expect("encode nested tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode nested tool wire input")
}

fn raw_capable_input(path: &str) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawCapableInput {
        path: path.to_string(),
    }
    .into_typed_schema_value()
    .expect("encode nested capable tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode nested capable tool wire input")
}

fn nested_input(bytes: Vec<u8>) -> InputStream {
    let (mut writer, reader) =
        golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
    spawn_local(async move {
        if !bytes.is_empty() {
            let _ = writer.write_all(vec![Ok(bytes)]).await;
        }
    });
    reader
}

async fn launch_ready_child(mode: &str) {
    let (target, mut stdout) = tool_host::create_output().await;
    let call = ToolRpc::create("streaming")
        .expect("tool RPC creation failed")
        .start_nested(
            &["run".to_string()],
            raw_run_input(mode),
            Some(pump_tool_stdin(nested_input(Vec::new()))),
            Some(target),
            None,
        );
    let mut ready = Vec::new();
    while let Some(chunk) = stdout.next().await {
        ready.extend(chunk.expect("nested child readiness output"));
    }
    assert_eq!(ready, b"nested-child-ready");
    spawn_local(async move {
        call.observe().await.expect("nested child succeeds");
    });
}

async fn send_idempotent_effect() {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_future;

    let port =
        std::env::var("IDEMPOTENCY_EFFECT_PORT").expect("IDEMPOTENCY_EFFECT_PORT is configured");
    let headers = types::Fields::from_list(&[]).expect("valid effect fields");
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set effect method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set effect scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set effect authority");
    request
        .set_path_with_query(Some("/effect"))
        .expect("set effect path");
    let receive_response =
        async move { client::send(request).await.expect("send idempotent effect") };
    let finish_request = async move {
        trailers_tx
            .write(Ok(None))
            .await
            .expect("finish effect request");
        transmit.await.expect("transmit effect request");
    };
    let (response, ()) = (receive_response, finish_request).join().await;
    assert_eq!(response.get_status_code(), 200);
}

fn principal_class(principal: &Principal) -> &'static str {
    principal.kind().as_str()
}

async fn run_nested_observer_trap() -> ! {
    wait_at_promise_checkpoint("observer-trap-before-child").await;
    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (target, mut stdout) = tool_host::create_output().await;
    let nested = rpc.start_nested(
        &["run".to_string()],
        raw_run_input("principal"),
        Some(pump_tool_stdin(nested_input(Vec::new()))),
        Some(target),
        None,
    );
    spawn_local(async move {
        while let Some(chunk) = stdout.next().await {
            chunk.expect("nested principal stdout succeeds");
        }
    });
    nested.started().await;
    wait_at_promise_checkpoint("observer-trap-before-panic").await;
    panic!("tool body trapped with a pending nested result observer");
}

async fn run_nested_principal(
    principal: &Principal,
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;

    let outer_class = principal_class(principal);
    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (nested_target, nested_stdout) = tool_host::create_output().await;
    let nested = rpc.invoke_and_await(
        vec!["run".to_string()],
        raw_run_input("principal"),
        Some(pump_tool_stdin(nested_input(Vec::new()))),
        Some(nested_target),
        None,
    );
    let (nested_result, nested_output) = (nested, async move {
        let mut output = Vec::new();
        let mut nested_stdout = nested_stdout;
        while let Some(item) = nested_stdout.next().await {
            output.extend(item.expect("nested principal stdout failed"));
        }
        output
    })
        .join()
        .await;
    nested_result.expect("nested principal tool result");
    let nested_class = String::from_utf8(nested_output).expect("principal class is UTF-8");
    assert_eq!(nested_class, outer_class);
    let output_closed = !write_chunk(
        &mut stdout,
        format!("{outer_class}:{nested_class}").into_bytes(),
    )
    .await;
    let _ = stdout.finish().await;
    Ok(StreamSummary {
        chunks_read: 0,
        bytes_read: 0,
        output_closed,
    })
}

/// Runs the `caller` mode of this tool as a nested tool call and returns what it wrote.
async fn run_nested_caller() -> String {
    use futures_concurrency::prelude::*;

    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (nested_target, nested_stdout) = tool_host::create_output().await;
    let nested = rpc.invoke_and_await(
        vec!["run".to_string()],
        raw_run_input("caller"),
        Some(pump_tool_stdin(nested_input(Vec::new()))),
        Some(nested_target),
        None,
    );
    let (nested_result, nested_output) = (nested, async move {
        let mut output = Vec::new();
        let mut nested_stdout = nested_stdout;
        while let Some(item) = nested_stdout.next().await {
            output.extend(item.expect("nested caller stdout failed"));
        }
        output
    })
        .join()
        .await;
    nested_result.expect("nested caller tool result");
    String::from_utf8(nested_output).expect("caller text is UTF-8")
}

async fn run_nested_capable(bytes: Vec<u8>) -> Vec<u8> {
    use futures_concurrency::prelude::*;

    let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
    let (stdout_target, nested_stdout) = tool_host::create_output().await;
    let nested = rpc.invoke_and_await(
        vec!["run-capable".to_string()],
        raw_capable_input("order:N:/capable-nested-inner.bin"),
        Some(pump_tool_stdin(nested_input(bytes))),
        Some(stdout_target),
        None,
    );
    let (result, output) = (nested, async move {
        let mut stdout = nested_stdout;
        let mut output = Vec::new();
        while let Some(item) = stdout.next().await {
            output.extend(item.expect("nested capable stdout failed"));
        }
        output
    })
        .join()
        .await;
    result.expect("nested capable result");
    output
}

async fn run_nested_cancellation(
    context: InvocationContext,
    mode: &str,
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    let (setup, writer_mode) = mode.split_once(':').expect("setup and writer mode");
    if matches!(setup, "before-setup" | "after-handle") {
        wait_at_promise_checkpoint("nested-parent-before-setup").await;
    }
    let rpc = ToolRpc::create("capable-streaming").expect("nested capable tool");
    let (writer, stdin, closed) = tool_host::create_stdin().await;
    let (target, mut output) = tool_host::create_output().await;
    let child = rpc.start_nested(
        &["run-capable".to_string()],
        raw_capable_input(&format!("cancel-child:{writer_mode}")),
        Some(stdin),
        Some(target),
        None,
    );
    if setup == "after-handle" {
        wait_at_promise_checkpoint("nested-parent-after-handle").await;
    }
    writer
        .write(b"first:alpha".to_vec())
        .await
        .expect("first input");
    writer
        .write(b"second:beta-17".to_vec())
        .await
        .expect("second input");
    if writer_mode != "normal" {
        context.signal().cancelled().await;
        // Dropping the call requests the child's cancellation and ends its observation. The
        // child releases its stdin only when it selected its result.
        child.cancel();
        closed.wait().await;
    }
    // The writer stays open until the child selected its result. In particular, neither
    // dropping a losing race future nor draining stdout can release the child's blocked work.
    let result = child.observe().await;
    drop(writer);
    if writer_mode == "normal" {
        result.expect("normal child result");
    } else {
        assert!(matches!(
            result.as_ref().map_err(|error| error.as_ref()),
            Err(wire::RpcError::Cancelled(_))
        ));
    }
    while let Some(item) = output.next().await {
        stdout
            .write(item.expect("child stdout"))
            .await
            .expect("forward child output");
    }
    stdout.finish().await.expect("finish nested output");
    if matches!(writer_mode, "ignore" | "normal") {
        Ok(StreamSummary {
            chunks_read: 2,
            bytes_read: 25,
            output_closed: false,
        })
    } else {
        Err(StreamingError::Cancelled)
    }
}

async fn run_cancellable_prefix(
    context: InvocationContext,
    mode: &str,
    mut stdin: InputStream,
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    let mut prefix = Vec::new();
    for expected in [b"first:alpha".as_slice(), b"second:beta-17".as_slice()] {
        let item = stdin
            .next()
            .await
            .expect("input stays open")
            .expect("input item");
        assert_eq!(item, expected);
        prefix.extend(item);
    }
    write_owner_file("/cooperative-prefix.bin", &prefix).expect("record local prefix");
    announce_middleware_probe_effect("cooperative-prefix").await;
    stdout.write(prefix).await.expect("completed prefix write");
    wait_at_promise_checkpoint("nested-child-prefix").await;
    if matches!(mode, "ignore" | "normal") {
        stdout
            .write(b":normal".to_vec())
            .await
            .expect("normal suffix");
        stdout.finish().await.expect("normal output");
        return Ok(StreamSummary {
            chunks_read: 2,
            bytes_read: 25,
            output_closed: false,
        });
    }
    let mut concurrent_stdout = stdout.clone();
    let work = async {
        if matches!(mode, "pending" | "before-write") {
            let mut write = std::pin::pin!(stdout.write(vec![0x93; 64]));
            std::future::poll_fn(|cx| {
                assert!(write.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert!(matches!(
                concurrent_stdout.write(b"overlapping".to_vec()).await,
                Err(tool_host::StreamWriteError::ConcurrentOperation)
            ));
            write.await.expect("pending writer");
            panic!("the unread output must keep the writer pending");
        }
        let item = stdin.next().await;
        panic!("stdin must stay open without an extra item: {item:?}");
    };
    let cancel = async {
        context.signal().cancelled().await;
    };
    (work, cancel).race().await;
    assert!(context.signal().is_requested());
    stdout
        .write(b":cancelled".to_vec())
        .await
        .expect("cancel suffix");
    stdout.finish().await.expect("cancel output");
    Err(StreamingError::Cancelled)
}

async fn run_nested(
    stdin: InputStream,
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;

    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (nested_target, mut nested_stdout) = tool_host::create_output().await;
    let nested = rpc.invoke_and_await(
        vec!["run".to_string()],
        raw_run_input("marker-echo"),
        Some(golem_rust::agentic::pump_tool_stdin(stdin)),
        Some(nested_target),
        None,
    );
    let forward = async move {
        let mut chunks_read = 0;
        let mut bytes_read = 0;
        let mut output_closed = false;
        while let Some(item) = nested_stdout.next().await {
            let chunk = item.expect("nested tool stdout failed");
            chunks_read += 1;
            bytes_read += chunk.len() as u64;
            if stdout.write(chunk).await.is_err() {
                output_closed = true;
                break;
            }
        }
        let _ = stdout.finish().await;
        (chunks_read, bytes_read, output_closed)
    };
    let (nested_result, (chunks_read, bytes_read, output_closed)) = (nested, forward).join().await;
    nested_result.expect("nested streaming tool result");
    Ok(StreamSummary {
        chunks_read,
        bytes_read,
        output_closed,
    })
}

// Inside this tool entity, holds a nested `marker-echo` call whose stdin is still open while the
// entity waits for that stdin to close, and pauses at a crash checkpoint. The recovered entity
// writes the rest of the input; the wait reports how the stdin really closed, and the output
// carries that cause followed by the nested echo.
async fn run_nested_open_stdin_wait(
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;

    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (writer, nested_stdin, closed) = tool_host::create_stdin().await;
    let (nested_target, mut nested_stdout) = tool_host::create_output().await;
    let nested = rpc.start_nested(
        &["run".to_string()],
        raw_run_input("marker-echo"),
        Some(nested_stdin),
        Some(nested_target),
        None,
    );
    writer
        .write(b"open".to_vec())
        .await
        .expect("write nested stdin before the checkpoint");
    let writes = async {
        wait_at_crash_checkpoint(&(), "nested-stdin-closed-wait-pending").await;
        writer
            .write(b"-recovered".to_vec())
            .await
            .expect("write nested stdin after recovery");
        writer.finish().await.expect("finish nested stdin");
    };
    let echoed = async move {
        let mut output = Vec::new();
        while let Some(item) = nested_stdout.next().await {
            output.extend(item.expect("nested marker-echo stdout failed"));
        }
        output
    };
    let ((cause, ()), echoed, nested_result) =
        ((closed.wait(), writes).join(), echoed, nested.observe())
            .join()
            .await;
    nested_result.expect("nested marker-echo result");
    let mut output = format!("{cause:?}:").into_bytes();
    output.extend(echoed);
    let output_closed = !write_chunk(&mut stdout, output).await;
    let _ = stdout.finish().await;
    Ok(StreamSummary {
        chunks_read: 0,
        bytes_read: 0,
        output_closed,
    })
}

async fn run_nested_capable_parent_end(
    stdin: InputStream,
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
    let (nested_target, nested_stdout) = tool_host::create_output().await;
    let nested = rpc.start_nested(
        &["run-capable".to_string()],
        raw_capable_input("/nested-capable-parent-end.bin"),
        Some(golem_rust::agentic::pump_tool_stdin(stdin)),
        Some(nested_target),
        None,
    );
    nested.started().await;
    drop(nested);
    drop(nested_stdout);
    let output_closed = !write_chunk(&mut stdout, b"nested-capable-started".to_vec()).await;
    Ok(StreamSummary {
        chunks_read: 0,
        bytes_read: 0,
        output_closed,
    })
}

// Connects a WebSocket to `WEBSOCKET_HOLD_PORT`, whose peer never sends, and keeps a `receive` in
// flight. Pauses at a promise checkpoint, then writes one stdout chunk and waits without further
// host calls until the caller cancels the tool invocation.
async fn run_open_websocket_receive_wait(
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;

    let port = std::env::var("WEBSOCKET_HOLD_PORT").expect("WEBSOCKET_HOLD_PORT is configured");
    let connection = golem_rust::websocket::WebsocketConnection::connect(
        &format!("ws://127.0.0.1:{port}/hold"),
        None,
        None,
    )
    .await
    .expect("connect the held WebSocket");
    let receive = async {
        let message = connection.receive().await;
        panic!("the held WebSocket received {message:?}");
    };
    let checkpoint = async {
        wait_at_promise_checkpoint("open-call-held").await;
        assert!(write_chunk(&mut stdout, b"open-call-held".to_vec()).await);
        std::future::pending::<()>().await;
    };
    (receive, checkpoint).join().await;
    unreachable!("the open receive wait returns only through cancellation")
}

// Sends a POST to `HTTP_HOLD_PORT`, whose peer answers with response headers at once and then
// holds the connection. The body writes one request-body chunk and keeps the request body open,
// so the request-body transmission stays in flight after `send` returns. Once `send` returned,
// pauses at a promise checkpoint, then writes one stdout chunk and waits until the caller cancels.
async fn run_open_request_body_transmit_wait(
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::{wit_future, wit_stream};

    let port = std::env::var("HTTP_HOLD_PORT").expect("HTTP_HOLD_PORT is configured");
    let headers = types::Fields::from_list(&[]).expect("valid HTTP fields");
    let (mut body_tx, body_rx) = wit_stream::new();
    let (_trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set HTTP method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set HTTP scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set HTTP authority");
    request
        .set_path_with_query(Some("/hold"))
        .expect("set HTTP path");
    let send_then_checkpoint = async {
        let _response = client::send(request)
            .await
            .expect("send the held HTTP request");
        wait_at_promise_checkpoint("open-call-held").await;
        assert!(write_chunk(&mut stdout, b"open-call-held".to_vec()).await);
        std::future::pending::<()>().await;
    };
    let upload = async {
        assert!(body_tx.write_all(b"open".to_vec()).await.is_empty());
        std::future::pending::<()>().await;
    };
    let transmit = async {
        let outcome = transmit.await;
        panic!("the held request body finished transmitting: {outcome:?}");
    };
    (send_then_checkpoint, upload, transmit).join().await;
    unreachable!("the open transmission wait returns only through cancellation")
}

// Holds a nested `marker-echo-held` tool call whose stdin stays open. Pauses at a promise
// checkpoint, then writes one stdout chunk and waits until the caller cancels. The body owns the
// call's native import, so its return on cancellation drops the import, which requests the
// child's cancellation. The child ignores the request; the dropped writer closes its stdin.
async fn run_open_nested_invoke_wait(
    mut stdout: OutputStream,
) -> Result<StreamSummary, StreamingError> {
    use futures_concurrency::prelude::*;

    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (writer, nested_stdin, _closed) = tool_host::create_stdin().await;
    let (nested_target, mut nested_stdout) = tool_host::create_output().await;
    let call = rpc.invoke_and_await(
        vec!["run".to_string()],
        raw_run_input("marker-echo-held"),
        Some(nested_stdin),
        Some(nested_target),
        None,
    );
    let result = async {
        let result = call.await;
        panic!("the nested call with open stdin returned {result:?}");
    };
    let input = async {
        writer
            .write(b"open".to_vec())
            .await
            .expect("write nested stdin");
        std::future::pending::<()>().await;
    };
    let drain = async {
        while let Some(item) = nested_stdout.next().await {
            item.expect("nested marker-echo stdout failed");
        }
        std::future::pending::<()>().await;
    };
    let checkpoint = async {
        wait_at_promise_checkpoint("open-call-held").await;
        assert!(write_chunk(&mut stdout, b"open-call-held".to_vec()).await);
        std::future::pending::<()>().await;
    };
    (result, input, drain, checkpoint).join().await;
    unreachable!("the open nested invoke wait returns only through cancellation")
}

fn write_owner_file(path: &str, bytes: &[u8]) -> Result<(), String> {
    let (root, _) = wasi::filesystem::preopens::get_directories()
        .into_iter()
        .next()
        .ok_or_else(|| "capable tool has no preopened owner filesystem".to_string())?;
    let file = root
        .open_at(
            PathFlags::empty(),
            path.trim_start_matches('/'),
            OpenFlags::CREATE | OpenFlags::TRUNCATE,
            DescriptorFlags::WRITE,
        )
        .map_err(|error| format!("failed to open owner file: {error:?}"))?;
    let stream = file
        .write_via_stream(0)
        .map_err(|error| format!("failed to open owner file stream: {error:?}"))?;
    stream
        .blocking_write_and_flush(bytes)
        .map_err(|error| format!("failed to write owner file: {error:?}"))
}

async fn is_first_trap_attempt() -> bool {
    use golem_rust::wasip3::sockets::types::{
        IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
    };
    use golem_rust::wasip3::wit_bindgen::StreamResult;

    let port = std::env::var("TRAP_ONCE_PORT")
        .expect("TRAP_ONCE_PORT is configured")
        .parse()
        .expect("TRAP_ONCE_PORT is a valid port");
    let socket = TcpSocket::create(IpAddressFamily::Ipv4).expect("create trap-attempt socket");
    socket
        .connect(IpSocketAddress::Ipv4(Ipv4SocketAddress {
            address: (127, 0, 0, 1),
            port,
        }))
        .await
        .expect("connect to trap-attempt server");
    let (mut stream, received) = socket.receive();
    let mut bytes = Vec::new();
    let mut buffer = Vec::with_capacity(1);
    loop {
        let (result, next_buffer) = stream.read(buffer).await;
        buffer = next_buffer;
        match result {
            StreamResult::Complete(len) => {
                bytes.extend_from_slice(&buffer[..len]);
                buffer.clear();
            }
            StreamResult::Dropped => break,
            StreamResult::Cancelled => panic!("trap-attempt read was cancelled"),
        }
    }
    drop(stream);
    received.await.expect("finish trap-attempt receive");
    assert_eq!(bytes.len(), 1, "trap-attempt server returns one byte");
    bytes[0] == 0
}

async fn wait_at_crash_checkpoint<T>(_retained: &T, name: &str) {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::sockets::types::{
        IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
    };
    use golem_rust::wasip3::wit_bindgen::StreamResult;
    use golem_rust::wasip3::wit_future;

    let port = std::env::var("PROVIDER_CRASH_CHECKPOINT_PORT")
        .or_else(|_| std::env::var("CRASH_CHECKPOINT_PORT"))
        .expect("provider crash checkpoint port is configured");
    let gate_port = std::env::var("PROVIDER_CRASH_CHECKPOINT_GATE_PORT")
        .or_else(|_| std::env::var("CRASH_CHECKPOINT_GATE_PORT"))
        .expect("provider crash checkpoint gate port is configured")
        .parse()
        .expect("provider crash checkpoint gate port is a valid port");
    loop {
        let headers = types::Fields::from_list(&[]).expect("valid checkpoint fields");
        let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
        let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
        request
            .set_method(&types::Method::Post)
            .expect("set checkpoint method");
        request
            .set_scheme(Some(&types::Scheme::Http))
            .expect("set checkpoint scheme");
        request
            .set_authority(Some(&format!("127.0.0.1:{port}")))
            .expect("set checkpoint authority");
        request
            .set_path_with_query(Some(&format!("/{name}")))
            .expect("set checkpoint path");
        let receive_response = async move {
            client::send(request)
                .await
                .expect("send checkpoint request")
        };
        let finish_request = async move {
            trailers_tx
                .write(Ok(None))
                .await
                .expect("finish checkpoint request");
            transmit.await.expect("transmit checkpoint request");
        };
        let (response, ()) = (receive_response, finish_request).join().await;
        assert_eq!(response.get_status_code(), 204);
        let (response_done_tx, response_done_rx) = wit_future::new(|| Ok(()));
        let (body, trailers) = types::Response::consume_body(response, response_done_rx);
        response_done_tx
            .write(Ok(()))
            .await
            .expect("finish checkpoint response");
        drop(body);
        drop(trailers);

        let socket =
            TcpSocket::create(IpAddressFamily::Ipv4).expect("create checkpoint gate socket");
        socket
            .connect(IpSocketAddress::Ipv4(Ipv4SocketAddress {
                address: (127, 0, 0, 1),
                port: gate_port,
            }))
            .await
            .expect("connect to checkpoint gate");
        let (mut stream, received) = socket.receive();
        let mut bytes = Vec::new();
        let mut buffer = Vec::with_capacity(1);
        loop {
            let (result, next_buffer) = stream.read(buffer).await;
            buffer = next_buffer;
            match result {
                StreamResult::Complete(len) => {
                    bytes.extend_from_slice(&buffer[..len]);
                    buffer.clear();
                }
                StreamResult::Dropped => break,
                StreamResult::Cancelled => panic!("checkpoint gate read was cancelled"),
            }
        }
        drop(stream);
        match received.await {
            Ok(()) => {}
            Err(
                golem_rust::wasip3::sockets::types::ErrorCode::InvalidState
                | golem_rust::wasip3::sockets::types::ErrorCode::ConnectionBroken,
            ) => continue,
            Err(error) => panic!("finish checkpoint gate receive: {error:?}"),
        }
        assert_eq!(bytes, [1], "checkpoint gate returns one release byte");
        break;
    }
}

async fn wait_at_promise_checkpoint(name: &str) {
    use futures_concurrency::prelude::*;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::{wit_future, wit_stream};

    let promise = golem_rust::create_promise().await;
    let port = std::env::var("PROVIDER_PROMISE_CHECKPOINT_PORT")
        .expect("provider promise checkpoint port is configured");
    let headers = types::Fields::from_list(&[]).expect("valid checkpoint fields");
    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set checkpoint method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set checkpoint scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set checkpoint authority");
    request
        .set_path_with_query(Some(&format!("/{name}")))
        .expect("set checkpoint path");
    let payload = promise.oplog_idx.to_string().into_bytes();
    let send = async move {
        client::send(request)
            .await
            .expect("send checkpoint request")
    };
    let finish = async move {
        assert!(body_tx.write_all(payload).await.is_empty());
        drop(body_tx);
        trailers_tx
            .write(Ok(None))
            .await
            .expect("finish checkpoint trailers");
        transmit.await.expect("transmit checkpoint request");
    };
    let (response, ()) = (send, finish).join().await;
    assert_eq!(response.get_status_code(), 204);
    golem_rust::await_promise(&promise).await;
}

fn read_owner_file(path: &str) -> Result<String, String> {
    let (root, _) = wasi::filesystem::preopens::get_directories()
        .into_iter()
        .next()
        .ok_or_else(|| "capable tool has no preopened owner filesystem".to_string())?;
    let file = root
        .open_at(
            PathFlags::empty(),
            path.trim_start_matches('/'),
            OpenFlags::empty(),
            DescriptorFlags::READ,
        )
        .map_err(|error| format!("failed to open owner file: {error:?}"))?;
    let size = file
        .stat()
        .map_err(|error| format!("failed to stat owner file: {error:?}"))?
        .size;
    let (bytes, _) = file
        .read(size, 0)
        .map_err(|error| format!("failed to read owner file: {error:?}"))?;
    String::from_utf8(bytes).map_err(|error| format!("owner file is not UTF-8: {error}"))
}

fn append_owner_file(path: &str, bytes: &[u8]) -> Result<(), String> {
    let (root, _) = wasi::filesystem::preopens::get_directories()
        .into_iter()
        .next()
        .ok_or_else(|| "capable tool has no preopened owner filesystem".to_string())?;
    let file = root
        .open_at(
            PathFlags::empty(),
            path.trim_start_matches('/'),
            OpenFlags::CREATE,
            DescriptorFlags::READ | DescriptorFlags::WRITE,
        )
        .map_err(|error| format!("failed to open owner append file: {error:?}"))?;
    let offset = file
        .stat()
        .map_err(|error| format!("failed to stat owner append file: {error:?}"))?
        .size;
    let stream = file
        .write_via_stream(offset)
        .map_err(|error| format!("failed to open owner append stream: {error:?}"))?;
    stream
        .blocking_write_and_flush(bytes)
        .map_err(|error| format!("failed to append owner file: {error:?}"))
}

#[tool_implementation]
impl Streaming for StreamingImpl {
    async fn run(
        &self,
        mode: String,
        mut stdin: InputStream,
        mut stdout: OutputStream,
        context: golem_rust::agentic::InvocationContext,
    ) -> Result<StreamSummary, StreamingError> {
        if let Some(tail) = mode.strip_prefix("return-cutoff-") {
            stdout
                .write(MARKER.to_vec())
                .await
                .expect("accepted prefix");
            match tail {
                "finished" => stdout.clone().finish().await.expect("explicit finish"),
                "failed" => stdout
                    .clone()
                    .fail(ByteStreamFailure::Failed("explicit failure".into()))
                    .await
                    .expect("explicit failure"),
                "unused-live" => {
                    let (writer, output) = AgentStream::<Vec<String>>::new();
                    let wrapped = output
                        .into_schema_stream()
                        .take_wrapped_async()
                        .await
                        .unwrap();
                    let (raw, outcome) = wire::SchemaValueStream::unwrap(wrapped).await;
                    let rewrapped =
                        golem_rust::schema::SchemaValueStream::from_reader(raw, outcome)
                            .take_wrapped_async()
                            .await
                            .unwrap();
                    // Keep the unused bridge and guest writer pending until Store teardown.
                    std::mem::forget((writer, rewrapped));
                }
                "late" | "infinite" => {}
                _ => panic!("unknown return cutoff mode"),
            }
            let late = tail == "late";
            start_pending_return_tail(async move {
                if late {
                    sleep_ms(1_000).await;
                    stdout.write(b"late".to_vec()).await.expect("late write");
                    stdout.finish().await.expect("late finish");
                } else {
                    let _stdout = stdout;
                    std::future::pending::<()>().await;
                }
            })
            .await;
            return Ok(StreamSummary {
                chunks_read: 0,
                bytes_read: 0,
                output_closed: false,
            });
        }
        if let Some(arguments) = mode.strip_prefix("rdbms-drop-trap:") {
            use golem_rust::bindings::golem::rdbms::postgres::DbConnection;
            let (behavior, arguments) = arguments.split_once('|').expect("behavior and database");
            let (address, table) = arguments.split_once('|').expect("database and table");
            let connection = DbConnection::open(address.to_string())
                .await
                .expect("open postgres");
            let transaction = connection
                .begin_transaction()
                .await
                .expect("begin transaction");
            transaction
                .execute(
                    format!("INSERT INTO {table} VALUES (nextval('{table}_effects'))"),
                    vec![],
                )
                .await
                .expect("insert uncommitted row");
            let schedule = unsafe { std::ptr::read_volatile(&DISPOSAL_SCHEDULE[24]) };
            let cursor = if behavior.starts_with("cursor-") {
                let cursor = transaction
                    .query_stream("SELECT generate_series(1, 101)".to_string(), vec![])
                    .await
                    .expect("open transaction cursor larger than one batch");
                let first = cursor
                    .get_next()
                    .await
                    .expect("read first cursor batch")
                    .expect("nonempty cursor");
                assert_eq!(first.len(), 2, "configured cursor batch size");
                Some(cursor)
            } else {
                assert_eq!(behavior, "drop");
                None
            };
            if behavior == "cursor-commit" {
                let mut commit = Box::pin(transaction.commit());
                std::future::poll_fn(|cx| {
                    assert!(commit.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                if schedule == b'1' {
                    drop(commit);
                } else {
                    std::mem::forget(commit);
                }
                connection
                    .query("SELECT 1".to_string(), vec![])
                    .await
                    .expect("recorded query after selecting commit");
                // Keep the SQLx cursor's transaction mutex held until trapped Store cleanup.
                std::mem::forget(cursor);
                stdout
                    .write(b"transaction-ready".to_vec())
                    .await
                    .expect("ready marker");
                stdout.finish().await.expect("finish ready marker");
                panic!("selected commit blocked on cursor followed by isolated tool trap");
            }
            let mut transaction = Some(transaction);
            if schedule == b'1' {
                drop(transaction.take());
            }
            connection
                .query("SELECT 1".to_string(), vec![])
                .await
                .expect("intervening recorded query");
            // The live trapped Store owns the handle until disposal. Replay can collect it
            // earlier, but must retain the same rollback terminal through Store destruction.
            std::mem::forget((transaction, cursor));
            stdout
                .write(b"transaction-ready".to_vec())
                .await
                .expect("ready marker");
            stdout.finish().await.expect("finish ready marker");
            panic!("transaction drop followed by isolated tool trap");
        }
        if mode.starts_with("http-") {
            return stream_through_http(mode, stdin, stdout).await;
        }
        if matches!(
            mode.as_str(),
            "open-receive-wait" | "open-transmit-wait" | "open-nested-invoke-wait"
        ) {
            let work = async {
                match mode.as_str() {
                    "open-receive-wait" => run_open_websocket_receive_wait(stdout).await,
                    "open-transmit-wait" => run_open_request_body_transmit_wait(stdout).await,
                    _ => run_open_nested_invoke_wait(stdout).await,
                }
            };
            let cancelled = async {
                context.signal().cancelled().await;
                Err(StreamingError::Cancelled)
            };
            return (work, cancelled).race().await;
        }
        if mode == "unrequested-cancel" {
            return Err(StreamingError::Cancelled);
        }
        if matches!(mode.as_str(), "accepted-unread" | "cancelled-echo") {
            let work = async {
                stdout
                    .write(MARKER.to_vec())
                    .await
                    .expect("accept unread marker");
                if mode == "accepted-unread" {
                    println!("accepted-unread-marker");
                }
                while stdin.next().await.is_some() {}
                Ok(StreamSummary {
                    chunks_read: 0,
                    bytes_read: 0,
                    output_closed: false,
                })
            };
            let cancelled = async {
                context.signal().cancelled().await;
                Err(StreamingError::Cancelled)
            };
            let result = (work, cancelled).race().await;
            if matches!(result, Err(StreamingError::Cancelled)) {
                stdout
                    .fail(ByteStreamFailure::Cancelled)
                    .await
                    .expect("cancel stdout");
            }
            return result;
        }
        if matches!(mode.as_str(), "cooperative-cancel" | "cooperative-success") {
            assert!(!context.signal().is_requested());
            stdout.write(MARKER.to_vec()).await.expect("ready marker");
            let read = async {
                stdin.next().await.expect("stdin item").expect("stdin read");
                panic!("stdin must remain open while cancellation is requested");
            };
            let cancelled = async {
                context.signal().cancelled().await;
            };
            (read, cancelled).race().await;
            assert!(context.signal().is_requested());
            stdout
                .write(b"cancel-observed".to_vec())
                .await
                .expect("cancellation marker");
            stdout.finish().await.expect("finish after cancellation");
            return if mode == "cooperative-cancel" {
                Err(StreamingError::Cancelled)
            } else {
                Ok(StreamSummary {
                    chunks_read: 0,
                    bytes_read: 0,
                    output_closed: false,
                })
            };
        }
        if let Some(size) = mode.strip_prefix("piped-unread-source:") {
            let size: usize = size.parse().expect("source chunk size");
            for byte in [0x13, 0xa7, 0x42] {
                stdout.write(vec![byte; size]).await.expect("source write");
            }
            wait_at_promise_checkpoint("piped-source-three-accepted").await;
            stdout.finish().await.expect("source finish");
            return Ok(StreamSummary {
                chunks_read: 0,
                bytes_read: 0,
                output_closed: false,
            });
        }
        if mode == "piped-unread-sink" {
            wait_at_promise_checkpoint("piped-sink-before-read").await;
        }
        if mode == "principal" {
            let output_closed = !write_chunk(
                &mut stdout,
                principal_class(context.caller().immediate())
                    .as_bytes()
                    .to_vec(),
            )
            .await;
            let _ = stdout.finish().await;
            return Ok(StreamSummary {
                chunks_read: 0,
                bytes_read: 0,
                output_closed,
            });
        }
        if mode == "caller" {
            return write_text(stdout, caller_text(context.caller())).await;
        }
        if mode == "start-up-caller" {
            let start_up = START_UP_CALLER.get().map_or("not set", String::as_str);
            return write_text(
                stdout,
                format!("{start_up}\n{}", caller_text(context.caller())),
            )
            .await;
        }
        if mode == "nested-caller" {
            let nested = run_nested_caller().await;
            return write_text(
                stdout,
                format!("{}\n{nested}", caller_text(context.caller())),
            )
            .await;
        }
        if let Some(name) = mode.strip_prefix("call-agent:") {
            let report = CallerReportClient::upsert(name.to_string())
                .await
                .report()
                .await;
            return write_text(stdout, report).await;
        }
        let after_denied_fork = mode.strip_prefix("call-agent-bump-after-denied-fork:");
        if let Some(name) = after_denied_fork.or_else(|| mode.strip_prefix("call-agent-bump:")) {
            if after_denied_fork.is_some() {
                assert!(matches!(
                    golem_rust::fork().await,
                    Err(golem_rust::AgentOperationError::PermissionDenied)
                ));
            }
            let report = CallerReportClient::upsert(name.to_string())
                .await
                .report_and_bump()
                .await;
            return write_text(
                stdout,
                format!("{}\n{report}", caller_text(context.caller())),
            )
            .await;
        }
        if let Some(name) = mode.strip_prefix("schedule-bump:") {
            CallerReportClient::upsert(name.to_string())
                .await
                .schedule_bump(two_seconds_from_now())
                .await
                .expect("schedule bump");
            return write_text(stdout, "scheduled".to_string()).await;
        }
        if let Some(name) = mode.strip_prefix("schedule-and-cancel-bump:") {
            let invocation = CallerReportClient::upsert(name.to_string())
                .await
                .schedule_bump(two_seconds_from_now())
                .await
                .expect("schedule bump");
            assert!(
                invocation.cancel().await.expect("cancel scheduled bump"),
                "a scheduled bump that has not started must be cancellable"
            );
            return write_text(stdout, "cancelled".to_string()).await;
        }
        if let Some(script) = mode.strip_prefix("bash:") {
            return write_text(stdout, run_bash(script).await).await;
        }
        if mode == "nested-principal" {
            return run_nested_principal(context.caller().immediate(), stdout).await;
        }
        if mode == "nested-observer-trap" {
            run_nested_observer_trap().await;
        }
        if mode == "nested" {
            return run_nested(stdin, stdout).await;
        }
        if mode == "nested-open-stdin-wait" {
            return run_nested_open_stdin_wait(stdout).await;
        }
        if mode == "nested-capable-parent-end" {
            return run_nested_capable_parent_end(stdin, stdout).await;
        }

        let mut summary = StreamSummary {
            chunks_read: 0,
            bytes_read: 0,
            output_closed: false,
        };

        if mode == "native-trap-after-clean-eof" {
            wait_at_crash_checkpoint(&(), "native-started-before-observation").await;
        }

        if matches!(
            mode.as_str(),
            "marker-echo"
                | "marker-echo-held"
                | "trap"
                | "trap-after-clean-eof"
                | "native-trap-after-clean-eof"
                | "declared-error"
                | "explicit-stdout-failure"
                | "explicit-stdout-cancelled"
                | "explicit-stdout-abandoned"
                | "explicit-stdout-resource-exhausted"
                | "finish-failure"
                | "writer-abandonment"
                | "finish-after-reader-drop"
                | "stream-failure-success"
                | "stdin-or-clock"
                | "stdin-or-two-clocks"
                | "stdin-or-spin"
        ) {
            if matches!(mode.as_str(), "declared-error" | "stream-failure-success") {
                for byte in MARKER {
                    if !write_chunk(&mut stdout, vec![*byte]).await {
                        summary.output_closed = true;
                        break;
                    }
                }
            } else {
                summary.output_closed = !write_chunk(&mut stdout, MARKER.to_vec()).await;
            }
        }

        match mode.as_str() {
            "cancel-pending-write" => {
                use std::future::{Future, poll_fn};
                use std::task::Poll;

                let mut write = Box::pin(stdout.write(MARKER.to_vec()));
                poll_fn(|cx| {
                    assert!(write.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert_eq!(stdin.next().await.unwrap().unwrap(), b"cancel");
                drop(write);
                println!("pending-output-write-dropped");
                while stdin.next().await.is_some() {}
            }
            "empty" => {}
            // The read of stdin and the work run side by side. The first to end is written to
            // stdout: how stdin ended, or that the work ended first.
            "stdin-or-clock" | "stdin-or-two-clocks" | "stdin-or-spin" => {
                let read = async {
                    match stdin.next().await {
                        None => "stdin-eof".to_string(),
                        Some(Ok(_)) => "stdin-data".to_string(),
                        Some(Err(ByteStreamFailure::Cancelled)) => "stdin-cancelled".to_string(),
                        Some(Err(other)) => format!("stdin-failed:{other:?}"),
                    }
                };
                let work = async {
                    match mode.as_str() {
                        "stdin-or-clock" => {
                            golem_rust::wasip3::clocks::monotonic_clock::wait_for(600_000_000_000)
                                .await;
                            "clock".to_string()
                        }
                        // A wait that ends, a write, and a wait that does not end: the host
                        // calls of a script such as `sleep 0.5; echo first; sleep 300`. A stdin
                        // that ends during the second wait ends it after the first wait and the
                        // write in the body's call order, and its replay must put it there too.
                        "stdin-or-two-clocks" => {
                            golem_rust::wasip3::clocks::monotonic_clock::wait_for(500_000_000)
                                .await;
                            write_chunk(&mut stdout, b"first;".to_vec()).await;
                            golem_rust::wasip3::clocks::monotonic_clock::wait_for(600_000_000_000)
                                .await;
                            "clock".to_string()
                        }
                        _ => {
                            // A computing tool must periodically block to receive stdin events.
                            // Keep ordinary interpreter yields between recorded blocking waits.
                            let mut counter: u64 = 0;
                            let mut yields = 0_u8;
                            loop {
                                for _ in 0..1_000_000 {
                                    counter = core::hint::black_box(counter.wrapping_add(1));
                                }
                                yields += 1;
                                if yields == 16 {
                                    yields = 0;
                                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(0).await;
                                } else {
                                    golem_rust::wasip3::wit_bindgen::yield_async().await;
                                }
                            }
                        }
                    }
                };
                let outcome = (read, work).race().await;
                summary.output_closed = !write_chunk(&mut stdout, outcome.into_bytes()).await;
            }
            "binary" => {
                summary.output_closed =
                    !write_chunk(&mut stdout, vec![0, 255, 1, 128, 0, 13, 10, 254]).await;
            }
            "fragmented" => {
                for byte in [b'f', b'r', b'a', b'g', 0, 255] {
                    if !write_chunk(&mut stdout, vec![byte]).await {
                        summary.output_closed = true;
                        break;
                    }
                }
            }
            "large" => {
                for index in 0..512_u32 {
                    let chunk = vec![(index % 251) as u8; 4096];
                    if !write_chunk(&mut stdout, chunk).await {
                        summary.output_closed = true;
                        break;
                    }
                }
            }
            "backpressure" => {
                for index in 0..8192_u32 {
                    let chunk = vec![(index % 251) as u8; 4096];
                    if !write_chunk(&mut stdout, chunk).await {
                        summary.output_closed = true;
                        break;
                    }
                }
            }
            "early-stdin-close" => {
                summary.output_closed = !write_chunk(&mut stdout, b"stdin-ignored".to_vec()).await;
            }
            "early-stdout-close" => {
                let _ = stdout.finish().await;
                while let Some(item) = stdin.next().await {
                    if let Ok(chunk) = item {
                        summary.chunks_read += 1;
                        summary.bytes_read += chunk.len() as u64;
                    }
                }
                return Ok(summary);
            }
            "explicit-stdout-failure"
            | "explicit-stdout-cancelled"
            | "explicit-stdout-abandoned"
            | "explicit-stdout-resource-exhausted" => {
                let failure = match mode.as_str() {
                    "explicit-stdout-cancelled" => ByteStreamFailure::Cancelled,
                    "explicit-stdout-abandoned" => ByteStreamFailure::Abandoned,
                    "explicit-stdout-resource-exhausted" => ByteStreamFailure::ResourceExhausted,
                    _ => ByteStreamFailure::Failed(
                        "rust provider explicit stdout failure".to_string(),
                    ),
                };
                stdout.fail(failure).await.expect("fail stdout explicitly");
                return Ok(summary);
            }
            "writer-abandonment" => {
                // Exercise resource disposal as well as closing the ordinary stdout stream.
                let (unconfigured, unread) = tool_host::create_output().await;
                let schedule = unsafe { std::ptr::read_volatile(&DISPOSAL_SCHEDULE[24]) };
                let mut unconfigured = Some(unconfigured);
                if schedule == b'0' {
                    drop(unconfigured.take());
                }
                let _ = wasi::random::random::get_random_u64();
                if schedule == b'1' {
                    drop(unconfigured.take());
                }
                // A resource that is never collected survives until Store teardown.
                std::mem::forget(unconfigured);
                std::mem::forget(unread);
                return Ok(summary);
            }
            "finish-after-reader-drop" => {
                while stdin.next().await.is_some() {}
                summary.output_closed = stdout.finish().await.is_err();
                return Ok(summary);
            }
            "hold-after-eof" => {
                while let Some(item) = stdin.next().await {
                    if let Ok(chunk) = item {
                        summary.chunks_read += 1;
                        summary.bytes_read += chunk.len() as u64;
                    }
                }
                let _ = stdout.write(b"eof-observed".to_vec()).await;
                wait_at_crash_checkpoint(&stdout, "after-eof-before-terminal").await;
            }
            "hold-large-after-eof" => {
                while stdin.next().await.is_some() {}
                stdout
                    .write(vec![b'h'; 8 * 1024 * 1024])
                    .await
                    .expect("buffer incomplete replay attachment");
                wait_at_crash_checkpoint(&stdout, "after-large-eof-before-terminal").await;
            }
            "hold-after-stdout-terminal" => {
                let _ = stdout.write(b"ready".to_vec()).await;
                if let Some(Ok(chunk)) = stdin.next().await {
                    summary.chunks_read += 1;
                    summary.bytes_read += chunk.len() as u64;
                    if !write_chunk(&mut stdout, chunk).await {
                        summary.output_closed = true;
                    }
                }
                let _ = stdout.finish().await;
                while stdin.next().await.is_some() {}
                return Ok(summary);
            }
            "hold-capable-terminal-child" => {
                let _ = golem_rust::generate_idempotency_key();
                stdout
                    .write(b"nested-child-ready".to_vec())
                    .await
                    .expect("publish retained child readiness");
                stdout
                    .clone()
                    .finish()
                    .await
                    .expect("finish retained child readiness");
                wait_at_crash_checkpoint(&stdout, "capable-terminal-retained-child").await;
                return Ok(summary);
            }
            "atomic-idempotency-child" => {
                stdout
                    .write(b"nested-child-ready".to_vec())
                    .await
                    .expect("publish atomic child readiness");
                stdout
                    .clone()
                    .finish()
                    .await
                    .expect("finish atomic child readiness");
                let error_mode = std::env::var("HTTP_ERROR_MODE").ok();
                let error = async {
                    if error_mode.is_some() {
                        use golem_rust::wasip3::http::{client, types};
                        use golem_rust::wasip3::wit_future;

                        let fields = types::Fields::from_list(&[]).unwrap();
                        let (_, trailers) = wit_future::new(|| Ok(None));
                        let (request, _transmit) =
                            types::Request::new(fields, None, trailers, None);
                        request.set_scheme(Some(&types::Scheme::Https)).unwrap();
                        let port = std::env::var("IDEMPOTENCY_EFFECT_PORT").unwrap();
                        request
                            .set_authority(Some(&format!("127.0.0.1:{port}")))
                            .unwrap();
                        request.set_path_with_query(Some("/unsupported")).unwrap();
                        assert!(matches!(
                            client::send(request).await,
                            Err(types::ErrorCode::TlsProtocolError)
                        ));
                    }
                };
                if error_mode.as_deref() == Some("overlap") {
                    let _ = golem_rust::generate_idempotency_key();
                    (send_idempotent_effect(), error).join().await;
                } else {
                    error.await;
                    let _ = golem_rust::generate_idempotency_key();
                    send_idempotent_effect().await;
                }
                return Ok(summary);
            }
            "historical-reconstruction-gate" => {
                while let Some(item) = stdin.next().await {
                    if let Ok(chunk) = item {
                        summary.chunks_read += 1;
                        summary.bytes_read += chunk.len() as u64;
                    }
                }
                let _ = stdout.finish().await;
                wait_at_crash_checkpoint(&summary, "historical-reconstruction-body").await;
                return Ok(summary);
            }
            "historical-reconstruction-exclusive" => {
                while let Some(item) = stdin.next().await {
                    if let Ok(chunk) = item {
                        summary.chunks_read += 1;
                        summary.bytes_read += chunk.len() as u64;
                    }
                }
                let _ = stdout.finish().await;
                return Ok(summary);
            }
            "entity-custom-root" => {
                // Record a custom invocation under the entity invocation after draining stdin.
                while let Some(item) = stdin.next().await {
                    if let Ok(chunk) = item {
                        summary.chunks_read += 1;
                        summary.bytes_read += chunk.len() as u64;
                    }
                }
                let _ = stdout.finish().await;
                golem_rust::durability::Durability::<(), String>::new(
                    "golem-it",
                    "entity-custom-root",
                    golem_rust::durability::DurableFunctionType::WriteLocal,
                    &(),
                )
                .run_infallible_async(|| async {})
                .await;
                return Ok(summary);
            }
            "stream-failure-success" => {
                let _ = stdout
                    .fail(ByteStreamFailure::Failed(
                        "provider-selected-failure".to_string(),
                    ))
                    .await;
                return Ok(summary);
            }
            _ => {
                while let Some(item) = stdin.next().await {
                    let Ok(chunk) = item else {
                        break;
                    };
                    summary.chunks_read += 1;
                    summary.bytes_read += chunk.len() as u64;
                    if !write_chunk(&mut stdout, chunk).await {
                        summary.output_closed = true;
                        break;
                    }
                }
            }
        }

        if mode == "declared-error" {
            return Err(StreamingError::Declared {
                bytes_read: summary.bytes_read,
            });
        }
        if mode == "trap" {
            panic!("deterministic streaming tool trap");
        }
        if matches!(
            mode.as_str(),
            "trap-after-clean-eof" | "native-trap-after-clean-eof"
        ) {
            let _ = stdout.finish().await;
            wait_at_crash_checkpoint(&(), "provider-clean-stdout-before-trap").await;
            panic!("deterministic streaming tool trap after clean stdout");
        }
        if mode == "marker-echo-held" {
            // Stays running after its stdin closed, until the test saw the cancellation request
            // that its caller's drop sent.
            wait_at_promise_checkpoint("open-call-child-held").await;
        }
        summary.output_closed |= stdout.finish().await.is_err();
        Ok(summary)
    }

    async fn invocation_id(&self, rpc_name: Option<String>) -> String {
        let id = golem_rust::golem_agentic::golem::agent::invocation_context::invocation_id()
            .expect("tool runs inside an invocation");
        if let Some(name) = rpc_name {
            let _report = CallerReportClient::upsert(name).await.report().await;
        }
        let owner = match id.owner {
            wire::InvocationOwner::Agent(agent) => {
                golem_rust::Uuid::from_u64_pair(agent.uuid.high_bits, agent.uuid.low_bits)
                    .to_string()
            }
            wire::InvocationOwner::Tool(name) => format!("tool:{name}"),
        };
        format!(
            "{owner}.{}",
            golem_rust::Uuid::from_u64_pair(id.id.high_bits, id.id.low_bits)
        )
    }

    async fn cacheable(&self, value: String) -> String {
        format!("cacheable:{value}")
    }

    async fn read_input(
        &self,
        value: String,
        mut stdin: InputStream,
    ) -> Result<String, StreamingError> {
        if value == "unread" {
            return Ok(value);
        }
        let mut bytes = Vec::new();
        if value != "ignore" {
            while let Some(chunk) = stdin.next().await {
                match chunk {
                    Ok(chunk) => {
                        bytes.extend(chunk);
                        if value == "prefix" && bytes.len() >= 7 {
                            bytes.truncate(7);
                            break;
                        }
                    }
                    Err(_) => {
                        return Err(StreamingError::Declared {
                            bytes_read: bytes.len() as u64,
                        });
                    }
                }
            }
        }
        record_native_order_external_effect().await;
        let checksum: u64 = bytes
            .iter()
            .enumerate()
            .map(|(i, byte)| (i as u64 + 1) * u64::from(*byte))
            .sum();
        Ok(format!("{}:{checksum}", bytes.len()))
    }

    async fn terminal_owner(
        &self,
        value: String,
        _stdout: OutputStream,
    ) -> Result<String, StreamingError> {
        self.no_stream(value).await
    }

    async fn unit(&self) {}

    async fn no_stream(&self, value: String) -> Result<String, StreamingError> {
        if value == "trigger-input-native-order"
            || value == "trigger-input-ignore"
            || value == "trigger-input-prefix"
        {
            #[derive(IntoSchema)]
            struct Input {
                value: String,
            }
            let ignore = value == "trigger-input-ignore";
            let prefix = value == "trigger-input-prefix";
            let input = Input {
                value: if ignore {
                    "ignore"
                } else if prefix {
                    "prefix"
                } else {
                    "read"
                }
                .into(),
            }
            .into_typed_schema_value()
            .unwrap();
            let stdin = if ignore || prefix {
                let (mut writer, reader) = golem_rust::golem_agentic::wit_stream::new::<
                    Result<Vec<u8>, ByteStreamFailure>,
                >();
                spawn_local(async move {
                    if prefix {
                        assert!(writer.write_all(vec![Ok(vec![47; 1024])]).await.is_empty());
                        wait_at_promise_checkpoint("standalone-trigger-input-producer").await;
                    }
                    while writer.write_all(vec![Ok(vec![47; 1024])]).await.is_empty() {}
                });
                reader
            } else {
                nested_input(vec![19, 3, 255, 71, 0, 33])
            };
            let handle = ToolRpc::create("streaming")
                .unwrap()
                .trigger(
                    vec!["read-input".into()],
                    golem_rust::encode_typed_schema_value(&input).unwrap(),
                    Some(pump_tool_stdin(stdin)),
                )
                .await
                .expect("accept standalone stdin trigger");
            if prefix {
                wait_at_promise_checkpoint("standalone-trigger-input-cutoff").await;
            }
            let id = handle.id();
            let wire::InvocationOwner::Tool(owner) = id.owner else {
                panic!("standalone stdin owner")
            };
            return Ok(format!(
                "tool:{owner}.{}",
                golem_rust::Uuid::from_u64_pair(id.id.high_bits, id.id.low_bits)
            ));
        }
        if let Some(deadline) = value.strip_prefix("schedule-native-order:") {
            let (seconds, nanoseconds) = deadline.split_once(':').expect("schedule deadline");
            let handle = StreamingClient::default()
                .no_stream_schedule(
                    golem_rust::ScheduledTime {
                        seconds: seconds.parse().unwrap(),
                        nanoseconds: nanoseconds.parse().unwrap(),
                    },
                    "native-order".into(),
                )
                .await
                .expect("accept descendant schedule");
            let golem_rust::InvocationOwner::Tool(_) = handle.id().owner() else {
                panic!("standalone schedule owner")
            };
            return Ok(handle.id().to_string());
        }
        if value == "trigger-native-order" || value == "nested-trigger-native-order" {
            let nested = value == "nested-trigger-native-order";
            let rpc = StreamingClient::default();
            let child = if nested {
                rpc.no_stream("trigger-native-order".into())
                    .await
                    .expect("nested descendant trigger")
            } else {
                let handle = rpc
                    .no_stream_trigger("native-order".into())
                    .await
                    .expect("accept descendant trigger");
                handle.id().to_string()
            };
            return Ok(format!("{}\n{child}", self.invocation_id(None).await));
        }
        if value == "first" || value == "second" {
            golem_rust::oplog_commit(0).await;
        }
        if value == "hold-attempt-identity" {
            wait_at_crash_checkpoint(&value, "attempt-identity-accepted").await;
        }
        if value == "native-error" {
            append_owner_file("/native-tool-order.log", b"E")
                .expect("append native declared-error invocation order");
            return Err(StreamingError::Declared { bytes_read: 0 });
        }
        if value == "standalone-before-effect" {
            wait_at_crash_checkpoint(&value, "standalone-before-effect").await;
        }
        if value == "standalone-promise" {
            wait_at_promise_checkpoint("standalone-promise").await;
        }
        if value == "native-order"
            || value == "standalone-before-effect"
            || value == "standalone-after-effect"
            || value == "standalone-promise"
            || value == "standalone-held-effect"
            || value == "owner-exit"
        {
            record_native_order_external_effect().await;
            append_owner_file("/native-tool-order.log", b"T")
                .expect("append native external tool invocation order");
        }
        if value == "owner-exit" {
            std::process::exit(13);
        }
        if value == "standalone-after-effect" {
            wait_at_crash_checkpoint(&value, "standalone-after-effect").await;
        }
        Ok(format!("no-stream:{value}"))
    }

    async fn dual_reconstruct(
        &self,
        mode: String,
        mut stdout: OutputStream,
        mut diagnostics: OutputStream,
    ) -> Result<StreamSummary, StreamingError> {
        if mode == "redaction-terminals" || mode == "utf8-terminals" {
            let (output, error): (&[u8], &[u8]) = if mode == "utf8-terminals" {
                // Distinct 2/3/4-byte code points and incomplete EOF tails.
                (
                    b"stdout:\xc2\xa2\xe2\x82\xac\xf0\x9f\x98\x80\xe2",
                    b"stderr:\xc3\xa9\xf0\x9f\xa6\x80\xf0\x9f",
                )
            } else {
                (MARKER, b"stderr-visible")
            };
            for byte in output {
                stdout.write(vec![*byte]).await.unwrap();
            }
            for byte in error {
                diagnostics.write(vec![*byte]).await.unwrap();
            }
            stdout.finish().await.unwrap();
            diagnostics.finish().await.unwrap();
            return Ok(StreamSummary {
                chunks_read: 0,
                bytes_read: 0,
                output_closed: false,
            });
        }
        if mode == "live-gate" {
            // A first piece on each stream, with no newline: one ends inside a colour escape, the
            // other in a byte that is not UTF-8. The rest follows once the gate opens.
            stdout.write(b"\x1b[3".to_vec()).await.unwrap();
            diagnostics.write(b"warn \xff".to_vec()).await.unwrap();
            wait_at_promise_checkpoint("bash-live-first").await;
            stdout.write(b"1mred\x1b[0m \xfe\n".to_vec()).await.unwrap();
            diagnostics.write(b"\n".to_vec()).await.unwrap();
            stdout.finish().await.unwrap();
            diagnostics.finish().await.unwrap();
            return Err(StreamingError::Declared { bytes_read: 0 });
        }
        announce_middleware_probe_effect(&format!("dual-reconstruct-{mode}")).await;
        match mode.as_str() {
            "before-either-output" => {}
            "after-stdout-only" => {
                stdout.write(b"stdout-first".to_vec()).await.unwrap();
            }
            "after-stderr-only" => {
                diagnostics.write(b"stderr-first".to_vec()).await.unwrap();
            }
            "after-both-partial" => {
                stdout.write(b"stdout-first".to_vec()).await.unwrap();
                diagnostics.write(b"stderr-first".to_vec()).await.unwrap();
            }
            "after-stdout-terminal" => {
                stdout.write(b"stdout-first".to_vec()).await.unwrap();
                stdout.clone().finish().await.unwrap();
            }
            other => panic!("unknown dual-output reconstruction mode: {other}"),
        }
        wait_at_crash_checkpoint(&mode, &mode).await;
        if mode != "after-stdout-terminal" {
            stdout.write(b"stdout-last".to_vec()).await.unwrap();
            stdout.finish().await.unwrap();
        }
        diagnostics.write(b"stderr-last".to_vec()).await.unwrap();
        diagnostics.finish().await.unwrap();
        Ok(StreamSummary {
            chunks_read: 0,
            bytes_read: 0,
            output_closed: false,
        })
    }

    async fn echo_secret(
        &self,
        value: GuestSecretHandle,
        fail: bool,
    ) -> Result<GuestSecretHandle, SecretEchoError> {
        if fail {
            Err(SecretEchoError::Returned { value })
        } else {
            Ok(value)
        }
    }

    async fn optional_streams(
        &self,
        mut stdin: Option<InputStream>,
        mut stdout: Option<OutputStream>,
    ) -> Result<StreamSummary, StreamingError> {
        let mut summary = StreamSummary {
            chunks_read: 0,
            bytes_read: 0,
            output_closed: false,
        };
        if let Some(stdin) = stdin.as_mut() {
            while let Some(item) = stdin.next().await {
                let Ok(chunk) = item else {
                    break;
                };
                summary.chunks_read += 1;
                summary.bytes_read += chunk.len() as u64;
                if let Some(stdout) = stdout.as_mut()
                    && stdout.write(chunk).await.is_err()
                {
                    summary.output_closed = true;
                    break;
                }
            }
        }
        if let Some(stdout) = stdout {
            let _ = stdout.finish().await;
        }
        Ok(summary)
    }

    async fn produce(
        &self,
        chunk_count: u32,
        chunk_size: u32,
        mut stdout: OutputStream,
    ) -> Result<StreamSummary, StreamingError> {
        let mut output_closed = false;
        for index in 0..chunk_count {
            let chunk = vec![(index % 251) as u8; chunk_size as usize];
            if !write_chunk(&mut stdout, chunk).await {
                output_closed = true;
                break;
            }
        }
        let _ = stdout.finish().await;
        Ok(StreamSummary {
            chunks_read: chunk_count,
            bytes_read: u64::from(chunk_count) * u64::from(chunk_size),
            output_closed,
        })
    }
}

struct CapableStreamingImpl;

#[tool_implementation]
impl CapableStreaming for CapableStreamingImpl {
    async fn run_capable(
        &self,
        context: InvocationContext,
        path: String,
        mut stdin: InputStream,
        mut stdout: OutputStream,
    ) -> Result<StreamSummary, StreamingError> {
        if let Some(mode) = path.strip_prefix("cancel-parent:") {
            return run_nested_cancellation(context, mode, stdout).await;
        }
        if let Some(mode) = path.strip_prefix("cancel-child:") {
            return run_cancellable_prefix(context, mode, stdin, stdout).await;
        }
        let read = async {
            let mut bytes = Vec::new();
            let mut chunks_read = 0;
            while let Some(item) = stdin.next().await {
                let Ok(chunk) = item else {
                    break;
                };
                chunks_read += 1;
                bytes.extend(chunk);
            }
            Ok((bytes, chunks_read))
        };
        let cancelled = async {
            context.signal().cancelled().await;
            Err(StreamingError::Cancelled)
        };
        let (bytes, chunks_read) = (read, cancelled).race().await?;

        if let Some(path) = path.strip_prefix("return-cutoff-file:") {
            write_owner_file(path, b"before").expect("write before return");
            stdout.write(bytes.clone()).await.expect("accepted stdout");
            stdout
                .finish()
                .await
                .expect("explicit finish before return");
            let path = path.to_string();
            start_pending_return_tail(async move {
                sleep_ms(1_000).await;
                write_owner_file(&format!("{path}-late"), b"late").expect("delayed file creation");
                append_owner_file(&path, b":late").expect("delayed filesystem effect");
            })
            .await;
            return Ok(StreamSummary {
                chunks_read,
                bytes_read: bytes.len() as u64,
                output_closed: false,
            });
        }

        if path == "cancel-stdout-over" {
            use std::future::{Future, poll_fn};
            use std::task::Poll;

            let mut write = Box::pin(stdout.write(vec![b'x'; 65]));
            poll_fn(|cx| {
                assert!(write.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            wait_at_promise_checkpoint("exhaustion-before-write-drop").await;
            drop(write);
            println!("exhaustion-write-dropped");
            return Ok(StreamSummary {
                chunks_read,
                bytes_read: bytes.len() as u64,
                output_closed: false,
            });
        }

        let output = if let Some(rest) = path.strip_prefix("order:") {
            let (tag, path) = rest
                .split_once(':')
                .expect("ordered capable path contains a tag and file path");
            write_owner_file(path, &bytes).expect("capable tool must share the owner filesystem");
            append_owner_file("/capable-order.log", tag.as_bytes())
                .expect("append capable execution order");
            bytes.clone()
        } else if let Some(path) = path.strip_prefix("nested-capable:") {
            let nested_output = run_nested_capable(bytes.clone()).await;
            assert_eq!(nested_output, bytes);
            write_owner_file(path, &nested_output)
                .expect("outer nested capable tool must share the owner filesystem");
            append_owner_file("/capable-order.log", b"O")
                .expect("append outer nested capable execution order");
            nested_output
        } else if let Some(path) = path.strip_prefix("stdout-exact:") {
            write_owner_file(path, &bytes).expect("capable tool must share the owner filesystem");
            vec![b'x'; 64]
        } else if let Some(path) = path.strip_prefix("stdout-over:") {
            write_owner_file(path, &bytes).expect("capable tool must share the owner filesystem");
            vec![b'x'; 65]
        } else if let Some(path) = path
            .strip_prefix("permanent-trap:")
            .or_else(|| path.strip_prefix("allocation-permanent-trap:"))
        {
            let allocation = if path == "/allocation-permanent-trap-state" {
                Some(vec![0x5au8; 40 * 1024 * 1024])
            } else {
                None
            };
            std::hint::black_box(&allocation);
            write_owner_file(path, &bytes).expect("persist state before permanent tool trap");
            stdout
                .write(bytes.clone())
                .await
                .expect("publish partial output before permanent tool trap");
            announce_middleware_probe_effect("permanent-tool-trap").await;
            panic!("deterministic capable streaming tool trap");
        } else if let Some(path) = path.strip_prefix("trap-once:") {
            write_owner_file(path, &bytes)
                .expect("capable trap marker must share the owner filesystem");
            let _effect = golem_rust::generate_idempotency_key();
            while is_first_trap_attempt().await {}
            bytes.clone()
        } else if let Some(path) = path.strip_prefix("hold-body:") {
            write_owner_file(path, &bytes)
                .expect("capable body checkpoint must share the owner filesystem");
            golem_rust::oplog_commit(0).await;
            stdout
                .write(b"body-checkpoint".to_vec())
                .await
                .expect("publish capable body checkpoint");
            wait_at_crash_checkpoint(&stdout, "capable-body").await;
            bytes.clone()
        } else if let Some(path) = path.strip_prefix("hold-completion:") {
            write_owner_file(path, &bytes)
                .expect("capable completion checkpoint must share the owner filesystem");
            stdout
                .write(bytes.clone())
                .await
                .expect("buffer capable output before the checkpoint");
            append_owner_file(path, b":buffered")
                .expect("record buffered capable completion checkpoint");
            golem_rust::oplog_commit(0).await;
            stdout
                .write(b"completion-checkpoint".to_vec())
                .await
                .expect("publish capable completion checkpoint");
            wait_at_crash_checkpoint(&stdout, "capable-completion").await;
            bytes.clone()
        } else if let Some(path) = path.strip_prefix("hold-publication:") {
            write_owner_file(path, &bytes)
                .expect("capable publication checkpoint must share the owner filesystem");
            stdout
                .write(bytes.clone())
                .await
                .expect("write capable output while the body runs");
            wait_at_crash_checkpoint(&stdout, "provider-capable-before-publication").await;
            Vec::new()
        } else if let Some(rest) = path.strip_prefix("file-view:") {
            let (own, other) = rest
                .split_once(':')
                .expect("a file view path names its own file and the other file");
            write_owner_file(&format!("/{own}.view"), own.as_bytes())
                .expect("file view body must share the owner filesystem");
            golem_rust::oplog_commit(0).await;
            wait_at_crash_checkpoint(&stdout, &format!("file-view-{own}")).await;
            std::fs::read(format!("/{other}.view")).unwrap_or_else(|_| b"missing".to_vec())
        } else if let Some(path) = path.strip_prefix("file-write-hold:") {
            write_owner_file(path, &bytes)
                .expect("file write body must share the owner filesystem");
            golem_rust::oplog_commit(0).await;
            wait_at_crash_checkpoint(&stdout, "file-write-hold").await;
            bytes.clone()
        } else if let Some(path) = path.strip_prefix("hold-terminal:") {
            write_owner_file(path, &bytes)
                .expect("capable terminal checkpoint must share the owner filesystem");
            launch_ready_child("hold-capable-terminal-child").await;
            bytes.clone()
        } else if path == "atomic-idempotency-parent" {
            launch_ready_child("atomic-idempotency-child").await;
            bytes.clone()
        } else {
            write_owner_file(&path, &bytes).expect("capable tool must share the owner filesystem");
            bytes.clone()
        };
        let output_closed = stdout.write(output).await.is_err();
        if path.starts_with("stdout-over:") {
            assert!(output_closed);
            assert!(matches!(
                stdout.write(vec![b'y']).await,
                Err(
                    golem_rust::golem_agentic::golem::tool::host::StreamWriteError::Closed(
                        golem_rust::golem_agentic::golem::tool::host::ByteStreamCloseCause::Failed(
                            ByteStreamFailure::ResourceExhausted
                        )
                    )
                )
            ));
        }
        let _ = stdout.finish().await;
        Ok(StreamSummary {
            chunks_read,
            bytes_read: bytes.len() as u64,
            output_closed,
        })
    }

    async fn dual_pressure(
        &self,
        path: String,
        output_size: u64,
        checkpoint_before_terminal: bool,
        mut stdout: OutputStream,
        mut diagnostics: OutputStream,
    ) -> Result<StreamSummary, StreamingError> {
        let file_bytes = vec![b'i'; output_size as usize];
        write_owner_file(&path, &file_bytes)
            .expect("dual-pressure tool must share the owner filesystem");
        stdout
            .write(vec![b'o'; output_size as usize])
            .await
            .expect("buffer dual-pressure stdout");
        diagnostics
            .write(vec![b'e'; output_size as usize])
            .await
            .expect("buffer dual-pressure stderr");
        if checkpoint_before_terminal {
            wait_at_crash_checkpoint(&stdout, "after-dual-output-before-terminal").await;
        }
        stdout.finish().await.expect("finish dual-pressure stdout");
        diagnostics
            .finish()
            .await
            .expect("finish dual-pressure stderr");
        Ok(StreamSummary {
            chunks_read: 0,
            bytes_read: output_size,
            output_closed: false,
        })
    }

    async fn sqlite(&self, path: String, mode: String) -> Result<String, StreamingError> {
        Ok(sqlite_step(&path, &mode).await)
    }
}

/// The outcome of a SQLite statement: `ok`, or `busy` when the database was locked.
fn sqlite_outcome(result: rusqlite::Result<usize>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            "busy".to_string()
        }
        Err(error) => panic!("SQLite statement failed: {error}"),
    }
}

/// Runs `mode` on the SQLite database at `path`, whose table `t (v TEXT)` exists:
/// `insert:<v>` inserts a row; `hold:<ms>:<v>` inserts in a transaction that stays open for
/// `ms`; `cross:<ms>:<other>:<v>` inserts in a transaction, waits `ms`, inserts into the database
/// at `other` and then commits, returning the outcome of the second insert; `trap:<v>` inserts in
/// a transaction and traps.
async fn sqlite_step(path: &str, mode: &str) -> String {
    let connection = rusqlite::Connection::open(path).expect("open the SQLite database");
    let (kind, argument) = mode.split_once(':').expect("SQLite mode has an argument");
    let begin = || sqlite_outcome(connection.execute("BEGIN IMMEDIATE", ()));
    let insert =
        |value: &str| sqlite_outcome(connection.execute("INSERT INTO t VALUES (?1)", [value]));
    let commit = || sqlite_outcome(connection.execute("COMMIT", ()));
    match kind {
        "insert" => insert(argument),
        "hold" => {
            let (millis, value) = argument.split_once(':').expect("hold has a value");
            let outcome = begin();
            if outcome != "ok" {
                return outcome;
            }
            assert_eq!(insert(value), "ok");
            sleep_ms(millis.parse().expect("hold time")).await;
            commit()
        }
        "cross" => {
            let mut parts = argument.splitn(3, ':');
            let millis = parts
                .next()
                .expect("cross wait")
                .parse()
                .expect("cross wait");
            let other = parts.next().expect("cross path");
            let value = parts.next().expect("cross value");
            assert_eq!(begin(), "ok");
            assert_eq!(insert(value), "ok");
            sleep_ms(millis).await;
            let other = rusqlite::Connection::open(other).expect("open the other database");
            let outcome = sqlite_outcome(other.execute("INSERT INTO t VALUES (?1)", [value]));
            assert_eq!(commit(), "ok");
            outcome
        }
        "trap" => {
            assert_eq!(begin(), "ok");
            assert_eq!(insert(argument), "ok");
            panic!("the tool traps with a transaction open");
        }
        _ => panic!("unknown SQLite mode {mode}"),
    }
}
