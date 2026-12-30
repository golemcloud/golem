use capable_streaming_tool_guest_client::CapableStreamingClient;
use clock_race_tool_guest_client::ClockRaceClient;
use env_overlay_probe_tool_guest_client::{
    EnvOverlayObservation as ToolEnvOverlayObservation, EnvOverlayProbeClient,
};
use environment_probe_tool_guest_client::{
    EnvironmentProbeClient, EnvironmentProbeEvidence as ToolEnvironmentProbeEvidence,
};
use futures_concurrency::prelude::*;
use golem_rust::agentic::{
    AgentStream, Config, InputStream, InvocationContext, Secret, ToolError, ToolInvocation,
    ToolInvocationOutput, pump_tool_stdin, spawn_local, tool_protocol_error,
};
use golem_rust::durability::{Durability, DurableFunctionType};
use golem_rust::golem_agentic::golem::tool::host::{self as tool_host, ByteStreamFailure};
use golem_rust::quota::QuotaToken;
use golem_rust::schema::wit::GuestPermissionCardHandle;
use golem_rust::schema::wit::wire::{RpcError, ToolError as WireToolError};
use golem_rust::{
    ConfigSchema, FromSchema, FromWire, IntoSchema, IntoTypedSchemaValue, IntoWire, PromiseId,
    SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue, WireSchema, agent_definition,
    agent_implementation, await_promise, create_promise, decode_typed_schema_value_owned,
    encode_schema_value, read_only,
};
use matrix_core_tool_guest_client::{
    MatrixCoreArtifactInspectError, MatrixCoreClient, MatrixDimensions, MatrixRequest,
};
use matrix_permission_issuer_tool_guest_client::MatrixPermissionIssuerClient;
use matrix_resource_tool_guest_client::MatrixResourceClient;
use secret_policy_probe_tool_guest_client::SecretPolicyProbeClient;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use streaming_tool_guest_client::{StreamSummary, StreamingClient, StreamingRunError};
use typed_output_stream_tool_guest_client::TypedOutputStreamClient;

mod call_tree;
mod nested_call;
mod result_cache;
mod wallet_recovery;
use nested_call::{NestedCall, NestedRpc, Rpc as ToolRpc};

#[allow(dead_code)]
mod definition_owned_proxy {
    use golem_rust::agentic::{InputStream, OutputStream};
    use golem_rust::{FromSchema, FromWire, IntoSchema, IntoWire, WireSchema, tool_definition};

    #[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
    pub struct StreamSummary {
        pub chunks_read: u32,
        pub bytes_read: u64,
        pub output_closed: bool,
    }

    #[derive(Debug, Clone, golem_rust::ToolError)]
    pub enum StreamingError {
        #[tool_error(kind = "runtime-error", exit_code = 7)]
        Declared { bytes_read: u64 },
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

        async fn read_input(
            &self,
            value: String,
            stdin: InputStream,
        ) -> Result<String, StreamingError>;
    }
}

#[allow(dead_code)]
mod definition_owned_matrix_proxy {
    use golem_rust::{FromSchema, FromWire, IntoSchema, IntoWire, WireSchema, tool_definition};

    #[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
    pub struct MatrixDimensions {
        pub width: u32,
        pub height: u32,
    }

    #[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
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

    #[derive(Debug, Clone, golem_rust::ToolError)]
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

    #[tool_definition]
    pub trait Artifact {
        async fn inspect(
            &self,
            request: MatrixRequest,
            multiplier: i64,
            context: golem_rust::agentic::InvocationContext,
        ) -> Result<MatrixResult, MatrixError>;
    }
}

mod bounded_stream;

#[ctor::ctor]
fn initialize_component_baseline_clock() {
    if std::env::var_os("FORBID_AGENT_CONSTRUCTION").is_some() {
        // Observe the reactor `_initialize`, which runs the constructors, independently of any
        // agent constructor.
        std::hint::black_box(std::time::Instant::now());
    }
}

/// What one `bash run` call wrote to each stream, and its exit code.
#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct BashOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: u8,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct StreamEvidence {
    pub output: Vec<u8>,
    pub chunks_read: u32,
    pub bytes_read: u64,
    pub output_closed: bool,
    pub completion: String,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct RedactionEvidence {
    pub output: Vec<u8>,
    pub stdout_terminal: String,
    pub stderr: Vec<u8>,
    pub stderr_terminal: String,
    pub outcome: String,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct StreamingBenchmarkResult {
    pub first_chunk_nanos: u64,
    pub total_nanos: u64,
    pub chunks_read: u32,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct ClockedStreamEvidence {
    pub before_tool_nanos: u64,
    pub after_tool_nanos: u64,
    pub stream: StreamEvidence,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct MatrixObservation {
    pub provider: String,
    pub command: String,
    pub normalized_source: String,
    pub weighted_size: i64,
    pub label_summary: String,
    pub principal: String,
    pub owner_agent_id: String,
    pub error_field: String,
    pub error_reason: String,
    pub error_retryable: bool,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct MatrixResourceObservation {
    pub secret_first_provider: String,
    pub secret_second_provider: String,
    pub secret_first_revealed: bool,
    pub secret_second_revealed: bool,
    pub secret_principal: String,
    pub secret_owner_agent_id: String,
    pub quota_provider: String,
    pub quota_reserved: bool,
    pub quota_returned_usable: bool,
    pub quota_original_consumed: bool,
    pub quota_principal: String,
    pub quota_owner_agent_id: String,
    pub permission_supported: bool,
    pub permission_provider: String,
    pub permission_same_identity: bool,
    pub permission_original_consumed: bool,
    pub permission_principal: String,
    pub permission_owner_agent_id: String,
    pub typed_values: Vec<u32>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
#[schema(rename_all = "camelCase")]
pub struct RustSdkTerminalObservation {
    pub success_bytes: Vec<u8>,
    pub success_result: bool,
    pub declared_bytes: Vec<u8>,
    pub declared_error: bool,
    pub failed_bytes: Vec<u8>,
    pub failed_terminal: String,
    pub failed_result: bool,
    pub cancellation_result: String,
    pub abandoned_writer_bytes: Vec<u8>,
    pub abandoned_writer_result: bool,
    pub finish_failure_bytes: Vec<u8>,
    pub finish_failure_observed: bool,
    pub cancelled_reader_resumed_bytes: Vec<u8>,
    pub cancelled_reader_result: bool,
    pub dropped_observer_bytes: Vec<u8>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct CliToolEvidence {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(IntoSchema)]
struct RawRunInput {
    mode: String,
}

#[derive(IntoSchema)]
struct RawQuotaRefusalInput {
    token: CapacityToken,
}

#[derive(IntoSchema)]
struct RawNoStreamInput {
    value: String,
}

#[derive(IntoSchema)]
struct RawOptionalStreamsInput {}

#[derive(IntoSchema)]
struct RawCapableInput {
    path: String,
}

#[derive(IntoSchema)]
struct RawMiddlewareProbeInput {
    value: String,
}

#[derive(IntoSchema)]
struct RawTypedOutputInput {
    tag: String,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.ReadFileCursor")]
struct RawReadFileCursor {
    byte_offset: u64,
    line: u64,
}

#[derive(IntoSchema)]
#[schema(rename_all = "kebab-case")]
struct RawReadFileInput {
    path: String,
    start_line: Option<u64>,
    end_line: Option<u64>,
    cursor: Option<RawReadFileCursor>,
}

#[derive(FromSchema)]
struct RawReadFileResult {
    content: String,
    start_line: Option<u64>,
    end_line: Option<u64>,
    next_cursor: Option<RawReadFileCursor>,
}

#[derive(FromSchema)]
#[schema(rename_all = "snake_case")]
enum RawPathPolicyOperation {
    Read,
    Write,
    Delete,
}

#[derive(FromSchema)]
struct RawPathPolicyDenied {
    operation: RawPathPolicyOperation,
    argument: String,
    supplied_path: String,
    resolved_path: Option<String>,
    allowed_roots: Vec<String>,
    reason: String,
}

#[derive(FromSchema)]
enum RawWriteDisposition {
    Created,
    Replaced,
}

#[derive(FromSchema)]
struct RawWriteFileResult {
    disposition: RawWriteDisposition,
    bytes_written: u64,
}

#[derive(FromSchema)]
struct RawEditFileResult {
    replacements: u64,
    bytes_before: u64,
    bytes_after: u64,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.DirectoryFrame")]
struct RawDirectoryFrame {
    after: Option<String>,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.TreeCursor")]
struct RawTreeCursor {
    frames: Vec<RawDirectoryFrame>,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.LsQuery")]
struct RawLsQuery {
    path: String,
    max_depth: u32,
    glob: Option<String>,
    limit: u32,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.LsCursor")]
struct RawLsCursor {
    query: RawLsQuery,
    tree: RawTreeCursor,
}

#[derive(IntoSchema)]
#[schema(rename_all = "kebab-case")]
struct RawLsInput {
    path: String,
    max_depth: Option<u32>,
    glob: Option<String>,
    limit: Option<u32>,
    cursor: Option<RawLsCursor>,
}

#[derive(FromSchema)]
#[schema(named = "golem_filesystem_tools.EntryKind")]
enum RawEntryKind {
    File(u64),
    Directory,
    Symlink,
    Other,
}

#[derive(FromSchema)]
#[schema(named = "golem_filesystem_tools.LsEntry")]
struct RawLsEntry {
    path: String,
    kind: RawEntryKind,
}

#[derive(FromSchema)]
#[schema(named = "golem_filesystem_tools.DiagnosticKind")]
enum RawDiagnosticKind {
    Io,
    Binary,
    Unsupported,
    SymlinkSkipped,
    DirectoryTooLarge,
    FileTooLarge,
    LineTooLong,
    PathTooLong,
}

#[derive(FromSchema)]
#[schema(named = "golem_filesystem_tools.DiscoveryDiagnostic")]
struct RawDiscoveryDiagnostic {
    path: String,
    kind: RawDiagnosticKind,
    message: String,
}

#[derive(FromSchema)]
struct RawLsResult {
    entries: Vec<RawLsEntry>,
    diagnostics: Vec<RawDiscoveryDiagnostic>,
    next_cursor: Option<RawLsCursor>,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.SearchMode")]
enum RawSearchMode {
    Literal,
    Regex,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.GrepQuery")]
struct RawGrepQuery {
    path: String,
    pattern: String,
    mode: RawSearchMode,
    case_sensitive: bool,
    max_depth: u32,
    include_globs: Vec<String>,
    exclude_globs: Vec<String>,
    limit: u32,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.GrepFileCursor")]
struct RawGrepFileCursor {
    tree: Option<RawTreeCursor>,
    next_byte: u64,
    next_line: u64,
    content_sha256: String,
}

#[derive(IntoSchema, FromSchema)]
#[schema(named = "golem_filesystem_tools.GrepCursor")]
struct RawGrepCursor {
    query: RawGrepQuery,
    tree: Option<RawTreeCursor>,
    file: Option<RawGrepFileCursor>,
}

#[derive(IntoSchema)]
#[schema(rename_all = "kebab-case")]
struct RawGrepInput {
    path: String,
    pattern: String,
    mode: Option<RawSearchMode>,
    max_depth: Option<u32>,
    limit: Option<u32>,
    cursor: Option<RawGrepCursor>,
    include_globs: Vec<String>,
    exclude_globs: Vec<String>,
    case_insensitive: bool,
}

#[derive(FromSchema)]
#[schema(named = "golem_filesystem_tools.GrepMatch")]
struct RawGrepMatch {
    path: String,
    line: u64,
    text: String,
    text_truncated: bool,
}

#[derive(FromSchema)]
struct RawGrepResult {
    matches: Vec<RawGrepMatch>,
    diagnostics: Vec<RawDiscoveryDiagnostic>,
    next_cursor: Option<RawGrepCursor>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
struct TypedInputItem {
    ordinal: u32,
    caller_extra: u64,
    label: String,
}

#[derive(ConfigSchema)]
pub struct ToolStreamingCallerConfig {
    pub allowed: Option<String>,
    pub denied: Option<String>,
}

#[derive(ConfigSchema)]
pub struct RustResourceToolStreamingCallerConfig {
    #[config_schema(secret)]
    pub secret: Secret<String>,
}

#[derive(IntoSchema)]
struct RawTypedInput {
    input: AgentStream<TypedInputItem>,
}

#[derive(ConfigSchema)]
pub struct ToolSecretCallerConfig {
    #[config_schema(secret)]
    pub tool_secret: Secret<String>,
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

#[derive(ConfigSchema)]
pub struct EnvironmentProbeCallerConfig {
    pub marker: String,
    #[config_schema(secret)]
    pub secret: Secret<String>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct EnvironmentProbeEvidence {
    pub marker: String,
    pub secret: String,
    pub reserved: bool,
}

/// A caller whose invocations run in one busy period, for the tool-call cancellations of
/// `ToolStreamingCaller` on an agent that is not serial.
#[agent_definition(serial = false)]
pub trait ConcurrentStreamingCaller {
    fn new(name: String) -> Self;

    fn replay_probe(&self) -> String;
    async fn cancel_run_then_receive(&self, mode: String, websocket_url: String) -> String;
    async fn native_filesystem_roundtrip(&self, uri: String) -> String;
    async fn edit_native_file(&self) -> String;
    fn read_native_file(&self) -> String;

    async fn create_release(&self) -> PromiseId;

    /// Echoes `early` through the streaming tool and leaves background work, which waits on
    /// in-guest state until `wake_echo` wakes it, then waits for `release` and echoes `late`.
    /// Returns the first echo.
    async fn echo_and_leave_echo(&self, release: Option<PromiseId>) -> String;

    /// Wakes the work that `echo_and_leave_echo` left. With `wait`, returns only after it echoed.
    async fn wake_echo(&self, wait: bool);

    /// The echoes of the background work.
    fn late_echoes(&self) -> Vec<String>;
}

#[derive(Default)]
struct ConcurrentStreamingCallerImpl {
    sleeping: RefCell<Option<futures::channel::oneshot::Sender<()>>>,
    echoed: RefCell<Option<futures::channel::oneshot::Receiver<()>>>,
    late_echoes: Rc<RefCell<Vec<String>>>,
}

#[agent_implementation]
impl ConcurrentStreamingCaller for ConcurrentStreamingCallerImpl {
    fn new(_name: String) -> Self {
        Self::default()
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn echo_and_leave_echo(&self, release: Option<PromiseId>) -> String {
        let early = echo_through_tool("early").await;
        let (wake, woken) = futures::channel::oneshot::channel();
        let (done, echoed) = futures::channel::oneshot::channel();
        self.sleeping.replace(Some(wake));
        self.echoed.replace(Some(echoed));
        let late_echoes = self.late_echoes.clone();
        spawn_local(async move {
            let _ = woken.await;
            if let Some(release) = release {
                await_promise(&release).await;
            }
            let late = echo_through_tool("late").await;
            late_echoes.borrow_mut().push(late);
            let _ = done.send(());
        });
        early
    }

    async fn wake_echo(&self, wait: bool) {
        let wake = self.sleeping.take().expect("work is asleep");
        let echoed = self.echoed.take().expect("work is asleep");
        let _ = wake.send(());
        if wait {
            let _ = echoed.await;
        }
    }

    fn late_echoes(&self) -> Vec<String> {
        self.late_echoes.borrow().clone()
    }

    fn replay_probe(&self) -> String {
        "replayed".to_string()
    }

    async fn cancel_run_then_receive(&self, mode: String, websocket_url: String) -> String {
        cancel_run_then_receive(mode, websocket_url).await
    }

    async fn native_filesystem_roundtrip(&self, uri: String) -> String {
        let rpc = ToolRpc::create("native-streaming").unwrap();
        let (target, stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input(&format!("filesystem-overlap:{uri}")),
            Some(closed_raw_stdin()),
            Some(target),
            None,
        );
        raw_result(&invocation).await.unwrap();
        assert_eq!(read_all(stdout).await, b"native-prefix/guest-29/");
        self.read_native_file()
    }

    async fn edit_native_file(&self) -> String {
        let before = self.read_native_file();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open("/native-overlap.txt")
            .unwrap();
        file.write_all(b"guest-29/").unwrap();
        drop(file);
        before
    }

    fn read_native_file(&self) -> String {
        std::fs::read_to_string("/native-overlap.txt").unwrap()
    }
}

/// Sends `text` to the stdin of the streaming tool and returns what it wrote to stdout.
async fn echo_through_tool(text: &str) -> String {
    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (target, stdout) = tool_host::create_output().await;
    let invocation = rpc.start_nested(
        &["run".to_string()],
        raw_input("echo"),
        Some(raw_stdin(vec![text.as_bytes().to_vec()])),
        Some(target),
        None,
    );
    let echoed = read_all(stdout).await;
    raw_result(&invocation).await.expect("the echo succeeds");
    String::from_utf8(echoed).expect("the echo is text")
}

// Runs the streaming tool in `mode` and cancels it once its first stdout chunk arrives. After the
// cancelled result, connects a WebSocket to `websocket_url` and makes one receive that times out
// at once.
async fn cancel_run_then_receive(mode: String, websocket_url: String) -> String {
    let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
    let (stdout_target, mut stdout) = tool_host::create_output().await;
    let invocation = rpc.start_nested(
        &["run".to_string()],
        raw_input(&mode),
        Some(closed_raw_stdin()),
        Some(stdout_target),
        None,
    );
    let first = raw_chunk(&mut stdout).await;
    invocation.cancel();
    let result = raw_result(&invocation).await;
    let connection =
        golem_rust::websocket::WebsocketConnection::connect(&websocket_url, None, None)
            .await
            .expect("connect the WebSocket after the cancelled result");
    let received = connection
        .receive_with_timeout(0)
        .await
        .expect("receive with timeout after the cancelled result");
    format!(
        "{}:{result:?}:{received:?}",
        String::from_utf8_lossy(&first)
    )
}

#[agent_definition(serial = true)]
pub trait EnvironmentProbeCaller {
    fn new(name: String, #[agent_config] config: Config<EnvironmentProbeCallerConfig>) -> Self;

    async fn observe_owner_environment(
        &self,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> EnvironmentProbeEvidence;
}

struct EnvironmentProbeCallerImpl;

#[agent_implementation]
impl EnvironmentProbeCaller for EnvironmentProbeCallerImpl {
    fn new(_name: String, #[agent_config] _config: Config<EnvironmentProbeCallerConfig>) -> Self {
        Self
    }

    async fn observe_owner_environment(
        &self,
        expected_use: u64,
        amount: u64,
        commit_amount: u64,
    ) -> EnvironmentProbeEvidence {
        let ToolEnvironmentProbeEvidence {
            marker,
            secret,
            reserved,
        } = EnvironmentProbeClient::new()
            .observe(expected_use, amount, commit_amount)
            .await
            .expect("environment probe tool invocation succeeds");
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

/// Calls `env-overlay-probe` from the agent's primary instance.
#[agent_definition(serial = true)]
pub trait EnvOverlayCaller {
    fn new(name: String) -> Self;

    async fn observe_env_overlay(&self) -> EnvOverlayObservation;
}

struct EnvOverlayCallerImpl;

#[agent_implementation]
impl EnvOverlayCaller for EnvOverlayCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn observe_env_overlay(&self) -> EnvOverlayObservation {
        let ToolEnvOverlayObservation {
            term,
            columns,
            lines,
            golem_agent_id,
        } = EnvOverlayProbeClient::new()
            .observe()
            .await
            .expect("env overlay probe tool invocation succeeds");
        EnvOverlayObservation {
            term,
            columns,
            lines,
            golem_agent_id,
        }
    }
}

/// `EnvOverlayCaller` with `serial = false`: its primary calls and the tool invocations it hosts
/// overlap.
#[agent_definition(serial = false)]
pub trait OverlappingEnvOverlayCaller {
    fn new(name: String) -> Self;

    async fn observe_env_overlay(&self) -> EnvOverlayObservation;
}

struct OverlappingEnvOverlayCallerImpl;

#[agent_implementation]
impl OverlappingEnvOverlayCaller for OverlappingEnvOverlayCallerImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn observe_env_overlay(&self) -> EnvOverlayObservation {
        EnvOverlayCallerImpl.observe_env_overlay().await
    }
}

#[agent_definition(serial = true)]
pub trait ToolSecretCaller {
    fn new(name: String, #[agent_config] config: Config<ToolSecretCallerConfig>) -> Self;

    async fn inspect_secret_policy(&self) -> SecretPolicyEvidence;
}

struct ToolSecretCallerImpl {
    config: Config<ToolSecretCallerConfig>,
}

#[agent_implementation]
impl ToolSecretCaller for ToolSecretCallerImpl {
    fn new(_name: String, #[agent_config] config: Config<ToolSecretCallerConfig>) -> Self {
        Self { config }
    }

    async fn inspect_secret_policy(&self) -> SecretPolicyEvidence {
        let value = self
            .config
            .get()
            .expect("secret handle resolution must be allowed for the calling agent")
            .tool_secret
            .handle()
            .expect("secret handle resolution must be allowed for the calling agent");
        let evidence = SecretPolicyProbeClient::new()
            .inspect(value)
            .await
            .expect("invoke secret policy probe");
        SecretPolicyEvidence {
            middleware: evidence
                .middleware
                .into_iter()
                .map(|observation| SecretPolicyObservation {
                    label: observation.label,
                    config_resolved: observation.config_resolved,
                    configured_secret_revealed: observation.configured_secret_revealed,
                    input_secret_revealed: observation.input_secret_revealed,
                })
                .collect(),
            leaf_revealed: evidence.leaf_revealed,
        }
    }
}

#[derive(IntoSchema)]
struct RawDirectTypedInput {
    input: AgentStream<TypedInputEvidence>,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct TypedOutputEvidence {
    pub label: String,
    pub ordinal: u32,
}

#[derive(Debug, Clone, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
pub struct TypedInputEvidence {
    pub label: String,
    pub ordinal: u32,
}

/// The text form of an owned invocation ID that [`invocation_handle`] reads back.
fn owned_invocation_id(id: &golem_rust::schema::wit::wire::InvocationId) -> String {
    let owner = match &id.owner {
        golem_rust::schema::wit::wire::InvocationOwner::Agent(agent) => {
            golem_rust::Uuid::from_u64_pair(agent.uuid.high_bits, agent.uuid.low_bits).to_string()
        }
        golem_rust::schema::wit::wire::InvocationOwner::Tool(name) => format!("tool:{name}"),
    };
    format!(
        "{owner}.{}",
        golem_rust::Uuid::from_u64_pair(id.id.high_bits, id.id.low_bits)
    )
}

/// The invocation that `await_built_value` awaits and the result that it expects, as
/// `built-await:<invocation>,<result>;`. The result `any` awaits without a decoder. A test
/// replaces this text in the built component, and gets a revision that runs differently on the
/// same recorded history.
static BUILT_AWAIT: [u8; 48] = *b"built-await:first,string;.......................";

/// A decoder that expects the result that `expected` names.
fn result_decoder(
    expected: &str,
) -> golem_rust::golem_agentic::golem::agent::host::ToolResultDecoder {
    let documented_string = || {
        let mut schema = SchemaType::string();
        schema.metadata_mut().doc = Some("A text that this client documents".to_string());
        schema
    };
    let schema = match expected {
        "no-result" => None,
        "string" => Some(SchemaType::string()),
        "documented-string" => Some(documented_string()),
        "unit" => Some(SchemaType::tuple(vec![])),
        "u64" => Some(SchemaType::u64()),
        "secret" => Some(SchemaType::secret(Default::default())),
        other => panic!("unknown expected result {other}"),
    };
    let schema = schema.map(|schema| {
        golem_rust::schema::wit::encode_graph(&SchemaGraph::anonymous(schema)).unwrap()
    });
    golem_rust::golem_agentic::golem::agent::host::ToolResultDecoder::new(schema.as_ref())
}

async fn await_any_value(id: &str) -> String {
    use golem_rust::schema::wit::wire::InvocationOutput;
    match invocation_handle(id).await_().await.expect("a result") {
        InvocationOutput::Tool(Some(result)) => {
            let value = decode_typed_schema_value_owned(result).unwrap();
            format!("value: {}", String::from_value(value.value()).unwrap())
        }
        InvocationOutput::Agent(Some(value)) => {
            let value = golem_rust::decode_schema_value(value).unwrap();
            format!("agent value: {}", String::from_value(&value).unwrap())
        }
        output => panic!("unexpected output {output:?}"),
    }
}

async fn await_tool_value(
    id: &str,
    decoder: &golem_rust::golem_agentic::golem::agent::host::ToolResultDecoder,
) -> String {
    match invocation_handle(id).await_tool(decoder).await {
        Ok(None) => "no result".to_string(),
        Ok(Some(value)) => match golem_rust::decode_schema_value(value).unwrap() {
            SchemaValue::String(value) => format!("value: {value}"),
            SchemaValue::Secret(_) => "a secret".to_string(),
            other => panic!("unexpected tool value {other:?}"),
        },
        Err(RpcError::ProtocolError(_)) => "protocol error".to_string(),
        Err(RpcError::Denied(_)) => "denied".to_string(),
        Err(RpcError::RemoteToolError(WireToolError::CustomError(error))) => {
            format!("tool error: {}", error.name)
        }
        Err(error) => panic!("unexpected await failure: {error:?}"),
    }
}

fn invocation_handle(id: &str) -> golem_rust::golem_agentic::golem::agent::host::Invocation {
    use golem_rust::golem_agentic::golem::agent::host;
    use golem_rust::schema::wit::wire;
    let (owner, id) = id.rsplit_once('.').expect("owned invocation ID");
    let id = golem_rust::Uuid::parse_str(id).unwrap().as_u64_pair();
    let owner = match golem_rust::Uuid::parse_str(owner) {
        Ok(uuid) => {
            let (high_bits, low_bits) = uuid.as_u64_pair();
            wire::InvocationOwner::Agent(wire::AgentId {
                uuid: wire::Uuid {
                    high_bits,
                    low_bits,
                },
            })
        }
        Err(_) => wire::InvocationOwner::Tool(owner.to_string()),
    };
    host::Invocation::get(&wire::InvocationId {
        owner,
        id: wire::Uuid {
            high_bits: id.0,
            low_bits: id.1,
        },
    })
}

#[agent_definition(snapshotting = "enabled", serial = true)]
pub trait ToolStreamingCaller {
    fn new(name: String, #[agent_config] config: Config<ToolStreamingCallerConfig>) -> Self;

    fn record_native_order(&self, marker: String) -> String;
    fn replay_probe(&self) -> String;
    async fn trigger_scalar(&self, value: String) -> String;
    async fn trigger_command(&self, command: String, value: String) -> Result<String, String>;
    async fn trigger_input(&self, bytes: Vec<u8>, pause: bool, fail: bool, mode: String) -> String;
    async fn schedule_command(
        &self,
        seconds: i64,
        nanoseconds: u32,
        command: String,
        value: String,
    ) -> Result<String, String>;
    async fn cancel_trigger(&self, id: String) -> Result<bool, String>;
    async fn trigger_outcome(&self, id: String) -> String;
    async fn await_trigger(&self, id: String) -> String;
    async fn await_input_failure(&self, id: String) -> u64;
    /// Awaits the tool invocation `id` `times` times with one result decoder, which expects the
    /// result that `expected` names. Returns the outcome of each await.
    async fn await_tool_values(&self, id: String, expected: String, times: u32) -> Vec<String>;
    /// Awaits one of two tool invocations or an agent invocation. [`BUILT_AWAIT`] chooses the
    /// invocation and the expected result.
    async fn await_built_value(&self, first: String, second: String, agent: String) -> String;
    async fn nested_trigger_probe(&self) -> String;
    #[read_only]
    fn read_owner_file(&self, path: String) -> String;
    fn prepare_filesystem_limit_fixtures(&self);
    async fn probe_bounded_wasi_stream(&self) -> Vec<u64>;
    async fn filesystem_limit_roundtrip(&self) -> Vec<u64>;
    async fn concurrent_attempt_identity_replay(&self) -> Vec<String>;
    async fn yielding_tool_result_observation(&self, yields: u32) -> bool;
    fn produce_tool_results(
        &self,
        capable: bool,
        gate: Option<golem_rust::PromiseId>,
    ) -> AgentStream<String>;
    async fn collect_tool_results(
        &self,
        target: String,
        capable: bool,
        gate: Option<golem_rust::PromiseId>,
    ) -> Vec<String>;
    fn produce_terminal(&self, mode: String, gate: golem_rust::PromiseId) -> AgentStream<String>;
    async fn marker_before_eof(&self, first: Vec<u8>, rest: Vec<u8>) -> StreamEvidence;
    async fn alternating_echo(&self, chunk_count: u32, chunk_size: u32) -> StreamEvidence;
    async fn benchmark_producer(
        &self,
        chunk_count: u32,
        chunk_size: u32,
    ) -> StreamingBenchmarkResult;
    async fn collect(&self, mode: String, input: Vec<u8>, fragment_size: u32) -> StreamEvidence;
    /// Triggers the `quota-refusal` tool, whose declared error returns the caller's quota
    /// token, and returns the owned ID of the invocation.
    async fn trigger_quota_refusal(&self) -> String;

    /// Awaits the invocation `id` twice. Returns the error name of each observation.
    async fn observe_quota_refusal_twice(&self, id: String) -> Vec<String>;

    async fn start_unit_trigger(&self) -> String;
    async fn observe_unit_trigger(&self, id: String);
    async fn rust_proxy_generated_parity(&self) -> Vec<String>;
    async fn rust_reflected_generated_parity(&self, capable_path: String) -> Vec<String>;
    async fn rust_provider_terminal_rows(&self) -> Vec<String>;
    async fn gol40_rust_sdk_terminal_observation(&self) -> RustSdkTerminalObservation;
    async fn gol40_rust_sdk_exception(&self);
    async fn result_before_stdout(&self, mode: String) -> StreamEvidence;
    async fn redaction_stream_case(&self, mode: String) -> RedactionEvidence;
    async fn redaction_dual_case(&self) -> RedactionEvidence;
    async fn started_invocation_contracts(
        &self,
        capable_path: String,
        capable_input: Vec<u8>,
    ) -> Vec<Vec<u8>>;
    async fn two_live_calls(&self, left: Vec<u8>, right: Vec<u8>) -> Vec<Vec<u8>>;
    async fn two_http_calls(
        &self,
        left_first: Vec<u8>,
        left_rest: Vec<u8>,
        right_first: Vec<u8>,
        right_rest: Vec<u8>,
    ) -> Vec<StreamEvidence>;
    async fn edge_lifecycles(&self) -> Vec<String>;
    async fn raw_modes_and_handles(&self) -> Vec<String>;
    async fn middleware_probe_modes(&self, value: String) -> Vec<String>;
    async fn middleware_probe_once(&self, value: String) -> String;
    async fn nested_trap_probe(&self, value: String) -> String;
    async fn dynamic_mcp_probe(&self, value: String) -> String;
    async fn dynamic_mcp_chain_probe(&self, value: String) -> Vec<String>;
    async fn dynamic_mcp_stdout_probe(&self, value: String) -> String;
    async fn clock_races_through_tool_entity(&self) -> Vec<String>;
    async fn long_clock_through_tool_entity(&self) -> Vec<String>;
    /// Starts three calls that do not end: an RPC call to `wait_long` of the caller agent
    /// `peer`, a direct call; a P3 HTTP request to `127.0.0.1:http_port`, an accessor call; and a
    /// tool entity body that sleeps for ten minutes. Never returns while the peers stay silent.
    async fn overlapping_incomplete_calls(&self, http_port: u16, peer: String);
    /// Waits ten minutes on a P3 clock.
    async fn wait_long(&self);
    /// Panics right after it drops a P3 HTTP request to `127.0.0.1:http_port`, while it still
    /// reads the transmission result of the request and a tool call runs for three seconds.
    async fn trap_after_dropped_http_send(&self, http_port: u16);
    async fn aggregate_clocks_through_tool_entities(&self) -> Vec<String>;
    async fn local_clocks_then_tool_clocks(&self, local_reads: u32, tool_calls: u32) -> u32;
    async fn filesystem_tool_roundtrip(&self) -> Vec<String>;
    async fn builtin_cli(&self, tool: String, cwd: String, args: Vec<String>) -> CliToolEvidence;
    async fn cancel_git_clone(
        &self,
        cwd: String,
        repository: String,
        directory: String,
        gate: golem_rust::PromiseId,
    ) -> bool;
    async fn cancel_run_then_receive(&self, mode: String, websocket_url: String) -> String;
    async fn cancel_principal_after_checkpoint(&self) -> bool;
    async fn filesystem_policy_write_read(
        &self,
        path: String,
        content: String,
    ) -> Result<Vec<String>, String>;
    async fn filesystem_policy_read(&self, path: String) -> Result<String, String>;
    async fn consume_typed_output(&self, decorated: bool, tag: String) -> Vec<TypedOutputEvidence>;
    async fn produce_typed_input(&self, decorated: bool) -> Vec<TypedInputEvidence>;
    async fn reject_typed_input(&self, missing_tool: bool) -> bool;
    async fn cancel_typed_input(&self) -> bool;
    async fn native_modes_stream_cancel_overlap(&self) -> Vec<String>;
    async fn native_veto_gate(&self) -> golem_rust::PromiseId;
    async fn native_veto_with_long_clock(&self, gate: golem_rust::PromiseId) -> Vec<String>;
    async fn sqlite_scenario(&self, scenario: String) -> Vec<String>;
    async fn native_effect_count(&self) -> String;
    async fn native_config(&self, key: String) -> String;
    async fn native_replay_upgrade_rejection(&self) -> Vec<String>;
    async fn raw_handle_lifecycles(&self) -> Vec<String>;
    async fn recover_accepted_unread_output(&self, cancel_write: bool) -> Vec<u8>;
    async fn recover_piped_unread_output(&self, chunk_size: u32, cancel_read: bool) -> Vec<u8>;
    async fn recover_direct_stdin(&self) -> Vec<u8>;
    async fn drop_cancelled_fire_and_forget_stdin(&self);
    async fn abandon_stdin_and_wait_closed(&self) -> String;
    async fn retain_stdin_closed(&self);
    async fn wait_retained_stdin_closed(&self) -> String;
    fn drop_retained_stdin_closed(&self);
    async fn drop_direct_stdin_write_and_spin(&self);
    async fn fail_direct_stdin_without_tool(&self);
    async fn direct_stdin_wait_order(&self) -> Vec<String>;
    async fn direct_stdin_write_order(&self) -> Vec<String>;
    async fn identical_stdin_write_order(&self) -> Vec<String>;
    async fn identical_stdin_wait_order(&self) -> Vec<String>;
    async fn retain_tool_output(
        &self,
        cancel_read: bool,
        cancel_ready: bool,
        cancel_positive: bool,
    ) -> Vec<u8>;
    async fn retain_failed_tool_output(&self);
    async fn consume_retained_tool_output(&self) -> Vec<u8>;
    async fn pipe_retained_tool_output(&self, cancel_read: bool) -> Vec<u8>;
    async fn raw_observer_detach_and_fire_open(&self) -> Vec<String>;
    async fn stdout_drop_preserves_sibling(&self) -> Vec<String>;
    async fn hold_open_stdin(&self, calls: u32);
    async fn hold_unread_stdout(&self, calls: u32);
    async fn capable_stdout_before_result(&self, path: String, input: Vec<u8>) -> Vec<u8>;
    async fn hold_synchronous_capable_input(&self, input: Vec<u8>);
    async fn hold_fire_and_forget_capable_input(&self, input: Vec<u8>);
    async fn cooperative_nested_cancellation(
        &self,
        context: golem_rust::agentic::InvocationContext,
        mode: String,
    ) -> (bool, Vec<u8>);
    async fn hold_capable_child_after_return(&self, input: Vec<u8>);
    async fn hold_capable_live_output_checkpoint(&self, path: String, input: Vec<u8>);
    async fn capable_modes(&self) -> Vec<String>;
    async fn capable_file_views(&self) -> Vec<String>;
    async fn capable_body_overlaps_its_caller(&self, input: Vec<u8>) -> Vec<u8>;
    async fn collect_capable(&self, path: String, input: Vec<u8>) -> StreamEvidence;
    async fn collect_capable_dual(&self, path: String, output_size: u64) -> Vec<Vec<u8>>;
    async fn completed_capable_tool_then_promise(&self, path: String, input: Vec<u8>) -> Vec<u8>;
    async fn tool_calls_after_return(&self, value: String) -> String;
    async fn permanent_tool_trap_isolation(&self) -> Vec<String>;
    async fn clean_stdout_then_trap(&self);
    async fn trap_with_blocked_sibling(&self);
    async fn trap_with_sibling_lifecycle(&self, lifecycle: String);
    async fn drop_trapping_result(&self);
    async fn fire_and_forget_trap(&self);
    async fn hold_incapable_checkpoint(&self, checkpoint: String);
    async fn hold_dual_reconstruction(&self, checkpoint: String) -> Vec<Vec<u8>>;
    async fn hold_capable_open_input_checkpoint(&self, input: Vec<u8>);
    async fn hold_capable_checkpoint(&self, path: String, input: Vec<u8>);
    async fn hold_capable_terminal_checkpoint(&self, path: String, input: Vec<u8>);
    async fn hold_capable_published_checkpoint(&self, path: String, input: Vec<u8>);
    async fn hold_completed_reconstruction_barrier(&self);
    async fn hold_completed_attachment_reconstruction_under_pressure(
        &self,
        path: String,
        input_size: u64,
    );
    async fn reject_incomplete_attachment_upgrade_under_pressure(&self) -> Vec<String>;
    async fn hold_completed_reconstruction_before_exclusive_clock(&self);
    async fn hold_entity_custom_root_reconstruction_before_exclusive_clock(&self);
    async fn clocked_capable_checkpoint(
        &self,
        path: String,
        first: Vec<u8>,
        second: Vec<u8>,
    ) -> ClockedStreamEvidence;
    async fn hold_completed_reconstruction_before_incomplete_custom(&self);
    async fn hold_completed_reconstruction_overlapping_custom(&self);
    async fn single_store_http_atomic_probe(&self);
    async fn principal_context(&self, context: InvocationContext) -> Vec<String>;
    async fn run_bash(&self, script: String) -> String;
    async fn run_bash_live(&self, script: String) -> BashOutput;
    async fn matrix_core_observation(&self) -> MatrixObservation;
}

struct ToolStreamingCallerImpl {
    retained_output: std::cell::RefCell<Option<InputStream>>,
    retained_stdin_closed: std::cell::RefCell<Option<tool_host::ToolStdinClosed>>,
}

#[agent_definition(serial = true)]
pub trait RustResourceToolStreamingCaller {
    fn new(
        name: String,
        #[agent_config] config: Config<RustResourceToolStreamingCallerConfig>,
    ) -> Self;

    async fn matrix_secret_observation(&self) -> MatrixResourceObservation;
    async fn matrix_quota_observation(&self) -> MatrixResourceObservation;
    async fn matrix_permission_observation(&self) -> MatrixResourceObservation;
    async fn matrix_parallel_permission_issuance(&self) -> bool;
    async fn matrix_typed_stream_observation(&self) -> MatrixResourceObservation;
    async fn matrix_resource_observation(&self) -> MatrixResourceObservation;
}

struct RustResourceToolStreamingCallerImpl {
    config: Config<RustResourceToolStreamingCallerConfig>,
}

fn matrix_typed_input(values: [u32; 3]) -> AgentStream<u32> {
    let (mut writer, input) = AgentStream::new();
    spawn_local(async move {
        writer
            .write_all(values)
            .await
            .expect("write matrix typed input values");
        writer.close().await.unwrap();
    });
    input
}

fn empty_matrix_resource_observation() -> MatrixResourceObservation {
    MatrixResourceObservation {
        secret_first_provider: String::new(),
        secret_second_provider: String::new(),
        secret_first_revealed: false,
        secret_second_revealed: false,
        secret_principal: String::new(),
        secret_owner_agent_id: String::new(),
        quota_provider: String::new(),
        quota_reserved: false,
        quota_returned_usable: false,
        quota_original_consumed: false,
        quota_principal: String::new(),
        quota_owner_agent_id: String::new(),
        permission_supported: false,
        permission_provider: String::new(),
        permission_same_identity: false,
        permission_original_consumed: false,
        permission_principal: String::new(),
        permission_owner_agent_id: String::new(),
        typed_values: Vec::new(),
    }
}

fn input_stream(chunks: Vec<Vec<u8>>) -> InputStream {
    let (mut writer, reader) =
        golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
    spawn_local(async move {
        for chunk in chunks {
            if !writer.write_all(vec![Ok(chunk)]).await.is_empty() {
                break;
            }
        }
    });
    reader
}

fn chunks(input: Vec<u8>, fragment_size: u32) -> Vec<Vec<u8>> {
    let fragment_size = usize::try_from(fragment_size.max(1)).unwrap();
    input
        .chunks(fragment_size)
        .map(|chunk| chunk.to_vec())
        .collect()
}

fn evidence(
    result: Result<StreamSummary, golem_rust::agentic::ToolError<StreamingRunError>>,
    output: Vec<u8>,
) -> StreamEvidence {
    match result {
        Ok(summary) => StreamEvidence {
            output,
            chunks_read: summary.chunks_read,
            bytes_read: summary.bytes_read,
            output_closed: summary.output_closed,
            completion: "ok".to_string(),
        },
        Err(error) => StreamEvidence {
            output,
            chunks_read: 0,
            bytes_read: 0,
            output_closed: false,
            completion: format!("{error:?}"),
        },
    }
}

fn stream_failure_evidence(error: ByteStreamFailure) -> StreamEvidence {
    StreamEvidence {
        output: Vec::new(),
        chunks_read: 0,
        bytes_read: 0,
        output_closed: false,
        completion: format!("{error:?}"),
    }
}

async fn read_all(mut stdout: InputStream) -> Vec<u8> {
    let mut output = Vec::new();
    while let Some(item) = stdout.next().await {
        match item {
            Ok(chunk) => output.extend(chunk),
            Err(failure) => panic!("tool stdout failed: {failure:?}"),
        }
    }
    output
}

async fn read_output(mut output: InputStream) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(item) = output.next().await {
        match item {
            Ok(chunk) => bytes.extend(chunk),
            Err(failure) => return Err(format!("{failure:?}")),
        }
    }
    Ok(bytes)
}

async fn read_tool_stdout(mut stdout: ToolInvocationOutput) -> Vec<u8> {
    let mut output = Vec::new();
    while let Some(item) = stdout.next().await {
        match item {
            Ok(chunk) => output.extend(chunk),
            Err(failure) => panic!("tool stdout failed: {failure:?}"),
        }
    }
    output
}

async fn first_chunk<T, E>(invocation: &mut ToolInvocation<T, E>) -> Vec<u8> {
    match invocation
        .stdout
        .as_mut()
        .expect("tool invocation has stdout")
        .next()
        .await
    {
        Some(Ok(chunk)) => chunk,
        other => panic!("expected a live stdout chunk, got {other:?}"),
    }
}

fn raw_input(mode: &str) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawRunInput {
        mode: mode.to_string(),
    }
    .into_typed_schema_value()
    .expect("encode raw streaming tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw streaming tool wire input")
}

fn raw_no_stream_input(value: &str) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawNoStreamInput {
        value: value.to_string(),
    }
    .into_typed_schema_value()
    .expect("encode raw no-stream tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw no-stream wire input")
}

fn raw_quota_refusal_input() -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawQuotaRefusalInput {
        token: CapacityToken(QuotaToken::new("matrix-capacity", 2)),
    }
    .into_typed_schema_value()
    .expect("encode raw quota refusal tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw quota refusal wire input")
}

/// A quota token of the provider's `matrix-capacity` resource, as its tool input declares it.
struct CapacityToken(QuotaToken);

impl IntoSchema for CapacityToken {
    fn type_id() -> golem_rust::schema::TypeId {
        QuotaToken::type_id()
    }

    fn register_in(
        _builder: &mut golem_rust::schema::SchemaBuilder,
    ) -> golem_rust::schema::SchemaType {
        golem_rust::schema::SchemaType::quota_token(golem_rust::schema::QuotaTokenSpec {
            resource_name: Some("matrix-capacity".to_string()),
        })
    }

    fn to_value(&self) -> golem_rust::schema::SchemaValue {
        self.0.to_value()
    }
}

fn raw_optional_streams_input() -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawOptionalStreamsInput {}
        .into_typed_schema_value()
        .expect("encode raw optional-streams tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw optional-streams wire input")
}

fn raw_capable_input(path: &str) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawCapableInput {
        path: path.to_string(),
    }
    .into_typed_schema_value()
    .expect("encode raw capable tool input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw capable wire input")
}

fn raw_middleware_probe_input(value: &str) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawMiddlewareProbeInput {
        value: value.to_string(),
    }
    .into_typed_schema_value()
    .expect("encode raw middleware probe input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw middleware probe wire input")
}

fn decode_middleware_probe_result(result: tool_host::InvocationResult) -> String {
    let value =
        decode_typed_schema_value_owned(result.result.expect("middleware probe returns a result"))
            .expect("decode middleware probe result");
    String::from_value(value.value()).expect("middleware probe result is a string")
}

fn decode_no_stream_result(result: tool_host::InvocationResult) -> String {
    let value = decode_typed_schema_value_owned(result.result.expect("no-stream returns a result"))
        .expect("decode no-stream result");
    String::from_value(value.value()).expect("no-stream result is a string")
}

fn decode_dynamic_mcp_result(result: tool_host::InvocationResult) -> String {
    let value = decode_typed_schema_value_owned(result.result.expect("MCP tool returns a result"))
        .expect("decode MCP tool result");
    let SchemaValue::Record { fields } = value.value() else {
        panic!("MCP result is a record");
    };
    let SchemaValue::Record { fields } = &fields[0] else {
        panic!("MCP structured result is a record");
    };
    let SchemaValue::String(evidence) = &fields[0] else {
        panic!("MCP evidence is a string");
    };
    evidence.clone()
}

fn raw_typed_output_input(tag: String) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = RawTypedOutputInput { tag }
        .into_typed_schema_value()
        .expect("encode raw typed output input");
    golem_rust::encode_typed_schema_value(&value).expect("encode raw typed output wire input")
}

fn raw_filesystem_input(
    fields: Vec<(&str, SchemaType, SchemaValue)>,
) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let value = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(
            fields
                .iter()
                .map(|(name, body, _)| golem_rust::schema::NamedFieldType {
                    name: (*name).to_string(),
                    body: body.clone(),
                    metadata: Default::default(),
                })
                .collect(),
        )),
        SchemaValue::Record {
            fields: fields.into_iter().map(|(_, _, value)| value).collect(),
        },
    );
    golem_rust::encode_typed_schema_value(&value).expect("encode filesystem tool wire input")
}

fn raw_cli_input(
    tool: &str,
    cwd: String,
    args: Vec<String>,
) -> golem_rust::schema::wit::wire::TypedSchemaValue {
    let mut fields = vec![
        (
            "args",
            SchemaType::list(SchemaType::string()),
            SchemaValue::List {
                elements: args.into_iter().map(SchemaValue::String).collect(),
            },
        ),
        ("cwd", SchemaType::string(), SchemaValue::String(cwd)),
    ];
    if matches!(tool, "npm" | "npx") {
        fields.push((
            "registry",
            SchemaType::string(),
            SchemaValue::String("https://registry.npmjs.org/".to_string()),
        ));
    }
    raw_filesystem_input(fields)
}

async fn invoke_filesystem_tool<T: FromSchema>(
    name: String,
    input: golem_rust::schema::wit::wire::TypedSchemaValue,
) -> T {
    try_invoke_filesystem_tool(name.clone(), input)
        .await
        .unwrap_or_else(|error| panic!("invoke guest-side filesystem tool '{name}': {error}"))
}

async fn try_invoke_filesystem_tool<T: FromSchema>(
    name: String,
    input: golem_rust::schema::wit::wire::TypedSchemaValue,
) -> Result<T, String> {
    let result = ToolRpc::create(&name)
        .map_err(|error| format!("{error:?}"))?
        .invoke_and_await(Vec::new(), input, None, None, None)
        .await
        .map_err(describe_filesystem_error)?;
    let value = decode_typed_schema_value_owned(
        result
            .result
            .ok_or_else(|| format!("filesystem tool '{name}' returned no result"))?,
    )
    .map_err(|error| format!("decode filesystem tool '{name}' result: {error}"))?;
    T::from_value(value.value())
        .map_err(|error| format!("convert filesystem tool '{name}' result: {error}"))
}

fn describe_filesystem_error(error: RpcError) -> String {
    match error {
        RpcError::RemoteToolError(WireToolError::CustomError(error))
            if error.name == "path-policy-denied" =>
        {
            let value =
                decode_typed_schema_value_owned(error.payload).unwrap_or_else(|decode_error| {
                    panic!("decode path-policy payload: {decode_error}")
                });
            let payload =
                RawPathPolicyDenied::from_value(value.value()).unwrap_or_else(|decode_error| {
                    panic!("convert path-policy payload: {decode_error}")
                });
            let operation = match payload.operation {
                RawPathPolicyOperation::Read => "read",
                RawPathPolicyOperation::Write => "write",
                RawPathPolicyOperation::Delete => "delete",
            };
            format!(
                "{}|{operation}|{}|{}|{}|{}|{}",
                error.name,
                payload.argument,
                payload.supplied_path,
                payload.resolved_path.as_deref().unwrap_or("none"),
                payload.allowed_roots.join(","),
                payload.reason,
            )
        }
        RpcError::RemoteToolError(WireToolError::CustomError(error)) => {
            format!("custom-tool-error:{}", error.name)
        }
        other => format!("unexpected-tool-rpc-error:{other:?}"),
    }
}

async fn write_filesystem_file(path: String, content: String) -> RawWriteFileResult {
    invoke_filesystem_tool(
        "write-file".to_string(),
        raw_filesystem_input(vec![
            ("path", SchemaType::string(), SchemaValue::String(path)),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String(content),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(true),
            ),
        ]),
    )
    .await
}

fn format_diagnostics(diagnostics: &[RawDiscoveryDiagnostic]) -> String {
    diagnostics
        .iter()
        .map(|diagnostic| {
            let kind = match diagnostic.kind {
                RawDiagnosticKind::Io => "io",
                RawDiagnosticKind::Binary => "binary",
                RawDiagnosticKind::Unsupported => "unsupported",
                RawDiagnosticKind::SymlinkSkipped => "symlink-skipped",
                RawDiagnosticKind::DirectoryTooLarge => "directory-too-large",
                RawDiagnosticKind::FileTooLarge => "file-too-large",
                RawDiagnosticKind::LineTooLong => "line-too-long",
                RawDiagnosticKind::PathTooLong => "path-too-long",
            };
            format!("{}:{kind}:{}", diagnostic.path, diagnostic.message)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn gated_typed_input<T: IntoWire + FromWire + 'static>(items: [T; 3]) -> AgentStream<T> {
    let (mut writer, input) = AgentStream::new();
    spawn_local(async move {
        let [first, second, third] = items;
        writer
            .write_one(first)
            .await
            .expect("write first typed tool input item");
        wait_at_promise_checkpoint("typed-input-caller-produced-first").await;
        writer
            .write_all([second, third])
            .await
            .expect("write remaining typed tool input items");
        writer.close().await.unwrap();
    });
    input
}

fn raw_stdin(chunks: Vec<Vec<u8>>) -> tool_host::ToolStdin {
    pump_tool_stdin(input_stream(chunks))
}

/// Writes to the stdin of a cancelled call until it closes. Stdin stays open until the cancelled
/// body drops it, at the latest when the body ends, so a write can still be accepted after stdout
/// has ended as cancelled. The count of accepted writes is not recorded and must not reach the
/// result.
async fn write_until_closed(
    source: &mut wit_bindgen::StreamWriter<Result<Vec<u8>, ByteStreamFailure>>,
) {
    while source
        .write_one(Ok(b"after-cancel".to_vec()))
        .await
        .is_none()
    {}
}

fn closed_raw_stdin() -> tool_host::ToolStdin {
    let (writer, reader) =
        golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
    drop(writer);
    pump_tool_stdin(reader)
}

async fn raw_result(
    future: &NestedCall,
) -> Result<std::rc::Rc<tool_host::InvocationResult>, std::rc::Rc<RpcError>> {
    future.observe().await
}

async fn raw_chunk(stdout: &mut InputStream) -> Vec<u8> {
    match stdout.next().await {
        Some(Ok(bytes)) => bytes,
        other => panic!("expected raw stdout chunk, got {other:?}"),
    }
}

/// Sends a P3 HTTP GET to `127.0.0.1:port` and waits for its response.
async fn silent_http_get(port: u16) {
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_future;

    let headers = types::Fields::from_list(&[]).expect("valid request fields");
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, None, trailers_rx, None);
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set the scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set the authority");
    request
        .set_method(&types::Method::Get)
        .expect("set the method");
    request
        .set_path_with_query(Some("/"))
        .expect("set the path");
    let send = async move {
        let _ = client::send(request).await;
    };
    let finish = async move {
        let _ = trailers_tx.write(Ok(None)).await;
        let _ = transmit.await;
    };
    let ((), ()) = (send, finish).join().await;
}

async fn wait_at_crash_checkpoint(name: &str) {
    wait_at_unscoped_crash_checkpoint(name).await;
}

async fn wait_at_unscoped_crash_checkpoint(name: &str) {
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::sockets::types::{
        IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, TcpSocket,
    };
    use golem_rust::wasip3::wit_bindgen::StreamResult;
    use golem_rust::wasip3::wit_future;

    let port = std::env::var("CALLER_CRASH_CHECKPOINT_PORT")
        .or_else(|_| std::env::var("CRASH_CHECKPOINT_PORT"))
        .expect("caller crash checkpoint port is configured");
    let gate_port = std::env::var("CALLER_CRASH_CHECKPOINT_GATE_PORT")
        .or_else(|_| std::env::var("CRASH_CHECKPOINT_GATE_PORT"))
        .expect("caller crash checkpoint gate port is configured")
        .parse()
        .expect("caller crash checkpoint gate port is a valid port");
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

        if name == "single-store-http-atomic" {
            // Give the response body scope time to record, then issue durable calls from this Store.
            let yields: u32 = std::env::var("GOL581_YIELDS")
                .unwrap_or_else(|_| "1000".to_string())
                .parse()
                .expect("GOL581_YIELDS is a number");
            for _ in 0..yields {
                golem_rust::wasip3::wit_bindgen::yield_async().await;
            }
            let first = golem_rust::generate_idempotency_key();
            let second = golem_rust::generate_idempotency_key();
            assert_ne!(first, second);
        }

        let wait_for_release = || async {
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
            received.await?;
            assert_eq!(bytes, [1], "checkpoint gate returns one release byte");
            Ok::<(), golem_rust::wasip3::sockets::types::ErrorCode>(())
        };
        match wait_for_release().await {
            Ok(()) => break,
            Err(
                golem_rust::wasip3::sockets::types::ErrorCode::InvalidState
                | golem_rust::wasip3::sockets::types::ErrorCode::ConnectionBroken,
            ) => continue,
            Err(error) => panic!("finish checkpoint gate receive: {error:?}"),
        }
    }
}

async fn wait_at_promise_checkpoint(name: &str) {
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::{wit_future, wit_stream};

    let promise = golem_rust::create_promise().await;
    let port = std::env::var("CALLER_PROMISE_CHECKPOINT_PORT")
        .expect("caller promise checkpoint port is configured");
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

#[agent_implementation]
impl ToolStreamingCaller for ToolStreamingCallerImpl {
    fn produce_tool_results(
        &self,
        capable: bool,
        gate: Option<golem_rust::PromiseId>,
    ) -> AgentStream<String> {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            // The first write cannot finish until the returned stream is being drained.
            writer.write_one("before-tool".to_string()).await.unwrap();
            for input in [b"first".to_vec(), b"second".to_vec()] {
                let output = if capable {
                    let collected = CapableStreamingClient::default()
                        .run_capable(
                            format!(
                                "order:{}:/stream-tool-results",
                                String::from_utf8(input.clone()).unwrap()
                            ),
                            input_stream(vec![input]),
                        )
                        .await
                        .expect("start capable tool from output producer")
                        .collect()
                        .await;
                    collected
                        .result
                        .expect("capable tool result from output producer");
                    collected.stdout.unwrap().unwrap()
                } else {
                    let collected = StreamingClient::default()
                        .run("echo".to_string(), input_stream(vec![input]))
                        .await
                        .expect("start tool from output producer")
                        .collect()
                        .await;
                    collected.result.expect("tool result from output producer");
                    collected.stdout.unwrap().unwrap()
                };
                writer
                    .write_one(String::from_utf8(output).unwrap())
                    .await
                    .unwrap();
                if let Some(gate) = &gate {
                    golem_rust::await_promise(gate).await;
                }
            }
            writer.close().await.unwrap();
        });
        stream
    }

    async fn collect_tool_results(
        &self,
        target: String,
        capable: bool,
        gate: Option<golem_rust::PromiseId>,
    ) -> Vec<String> {
        ToolStreamingCallerClient::upsert(target)
            .await
            .produce_tool_results(capable, gate)
            .await
            .collect()
            .await
            .expect("collect tool results from output producer")
    }

    fn produce_terminal(&self, mode: String, gate: golem_rust::PromiseId) -> AgentStream<String> {
        let (mut writer, stream) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one("before-terminal".to_string())
                .await
                .unwrap();
            golem_rust::await_promise(&gate).await;
            match mode.as_str() {
                "trap" => panic!("producer failed after returning its stream"),
                "deadline" => {
                    golem_rust::wasip3::clocks::monotonic_clock::wait_for(60_000_000_000).await;
                }
                "complete" => {}
                _ => panic!("unknown producer mode"),
            }
            writer.write_one("completed".to_string()).await.unwrap();
            writer.close().await.unwrap();
        });
        stream
    }

    fn new(_name: String, #[agent_config] _config: Config<ToolStreamingCallerConfig>) -> Self {
        assert!(
            std::env::var_os("FORBID_AGENT_CONSTRUCTION").is_none(),
            "component-baseline owners must not construct an agent"
        );
        Self {
            retained_output: std::cell::RefCell::new(None),
            retained_stdin_closed: std::cell::RefCell::new(None),
        }
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        match std::env::var("SNAPSHOT_ATTACHMENTS").as_deref() {
            Ok("stdin") => drop(tool_host::create_stdin().await),
            Ok("output") => drop(tool_host::create_output().await),
            Ok("stream") => drop(closed_raw_stdin()),
            _ => {}
        }
        Ok(Vec::new())
    }

    async fn load_snapshot(
        _bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        match std::env::var("SNAPSHOT_ATTACHMENTS").as_deref() {
            Ok("load-stdin") => drop(tool_host::create_stdin().await),
            Ok("load-output") => drop(tool_host::create_output().await),
            Ok("load-stream") => drop(closed_raw_stdin()),
            _ => {}
        }
        Ok(Self {
            retained_output: std::cell::RefCell::new(None),
            retained_stdin_closed: std::cell::RefCell::new(None),
        })
    }

    fn record_native_order(&self, marker: String) -> String {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/native-tool-order.log")
            .and_then(|mut file| file.write_all(marker.as_bytes()))
            .expect("append native tool invocation order");
        marker
    }

    fn replay_probe(&self) -> String {
        "replayed".to_string()
    }

    async fn trigger_scalar(&self, value: String) -> String {
        definition_owned_proxy::StreamingClient::default()
            .no_stream_trigger(value)
            .await
            .expect("accept scalar tool trigger")
            .id()
            .to_string()
    }

    async fn trigger_command(&self, command: String, value: String) -> Result<String, String> {
        let invocation = match ToolRpc::create("streaming")
            .unwrap()
            .trigger(vec![command], raw_no_stream_input(&value), None)
            .await
        {
            Ok(invocation) => invocation,
            Err(RpcError::Denied(_)) => return Err("denied".into()),
            Err(RpcError::NotFound(_)) => return Err("not-found".into()),
            Err(RpcError::RemoteToolError(WireToolError::InvalidCommandPath(_))) => {
                return Err("invalid-command-path".into());
            }
            Err(error) => panic!("unexpected trigger failure: {error:?}"),
        };
        Ok(owned_invocation_id(&invocation.id()))
    }

    async fn trigger_input(&self, bytes: Vec<u8>, pause: bool, fail: bool, mode: String) -> String {
        let (mut writer, reader) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        spawn_local(async move {
            let split = bytes.len().min(7);
            if !writer
                .write_all(vec![Ok(bytes[..split].to_vec())])
                .await
                .is_empty()
            {
                return;
            }
            if pause {
                wait_at_promise_checkpoint("trigger-input-produced-first").await;
            }
            if fail {
                let _ = writer
                    .write_all(vec![Err(ByteStreamFailure::Cancelled)])
                    .await;
            } else {
                for chunk in bytes[split..].chunks(4096) {
                    if !writer.write_all(vec![Ok(chunk.to_vec())]).await.is_empty() {
                        return;
                    }
                }
            }
        });
        let handle = definition_owned_proxy::StreamingClient::default()
            .read_input_trigger(mode, reader)
            .await
            .expect("accept stdin trigger");
        handle.id().to_string()
    }

    async fn schedule_command(
        &self,
        seconds: i64,
        nanoseconds: u32,
        command: String,
        value: String,
    ) -> Result<String, String> {
        let invocation = match ToolRpc::create("streaming")
            .unwrap()
            .schedule(
                tool_host::Datetime {
                    seconds,
                    nanoseconds,
                },
                vec![command],
                raw_no_stream_input(&value),
            )
            .await
        {
            Ok(invocation) => invocation,
            Err(RpcError::Denied(_)) => return Err("denied".into()),
            Err(RpcError::NotFound(_)) => return Err("not-found".into()),
            Err(RpcError::RemoteToolError(WireToolError::InvalidCommandPath(_))) => {
                return Err("invalid-command-path".into());
            }
            Err(RpcError::ProtocolError(_)) => return Err("protocol-error".into()),
            Err(error) => panic!("unexpected schedule failure: {error:?}"),
        };
        let id = invocation.id();
        let owner = match id.owner {
            golem_rust::schema::wit::wire::InvocationOwner::Agent(agent) => {
                golem_rust::Uuid::from_u64_pair(agent.uuid.high_bits, agent.uuid.low_bits)
                    .to_string()
            }
            golem_rust::schema::wit::wire::InvocationOwner::Tool(name) => format!("tool:{name}"),
        };
        Ok(format!(
            "{owner}.{}",
            golem_rust::Uuid::from_u64_pair(id.id.high_bits, id.id.low_bits)
        ))
    }

    async fn cancel_trigger(&self, id: String) -> Result<bool, String> {
        invocation_handle(&id)
            .cancel()
            .await
            .map_err(|error| format!("{error:?}"))
    }

    async fn trigger_outcome(&self, id: String) -> String {
        use golem_rust::golem_agentic::golem::agent::host;
        match invocation_handle(&id).await_().await {
            Err(host::RpcError::Cancelled(_)) => "cancelled".into(),
            result => panic!("expected typed cancellation, got {result:?}"),
        }
    }

    async fn await_trigger(&self, id: String) -> String {
        let id = id.parse().expect("host-issued tool invocation ID");
        let direct = definition_owned_proxy::StreamingClient::default()
            .no_stream_invocation(&id)
            .await_result()
            .await
            .expect("observe trigger")
            .expect("successful tool");
        let reflected = golem_rust::agentic::reflection::DynamicToolClient::new("streaming")
            .invocation(&id)
            .await_result()
            .await
            .expect("observe reflected trigger")
            .expect("successful reflected tool");
        assert_eq!(
            String::from_value(reflected.result.unwrap().value()).unwrap(),
            direct,
        );
        direct
    }

    async fn await_tool_values(&self, id: String, expected: String, times: u32) -> Vec<String> {
        let decoder = result_decoder(&expected);
        let mut outcomes = Vec::new();
        for _ in 0..times {
            outcomes.push(await_tool_value(&id, &decoder).await);
        }
        outcomes
    }

    async fn await_built_value(&self, first: String, second: String, agent: String) -> String {
        // The volatile read keeps the compiler from folding the text into the code.
        let built = unsafe { std::ptr::read_volatile(&BUILT_AWAIT) };
        let built = std::str::from_utf8(&built).unwrap();
        let choice = built.strip_prefix("built-await:").unwrap();
        let (choice, _) = choice.split_once(';').unwrap();
        let (invocation, expected) = choice.split_once(',').unwrap();
        let id = match invocation {
            "first" => first,
            "second" => second,
            "agent" => agent,
            other => panic!("unknown invocation {other}"),
        };
        match expected {
            "any" => await_any_value(&id).await,
            expected => await_tool_value(&id, &result_decoder(expected)).await,
        }
    }

    async fn await_input_failure(&self, id: String) -> u64 {
        let id = id.parse().expect("host-issued tool invocation ID");
        let Err(ToolError::Tool(definition_owned_proxy::StreamingError::Declared { bytes_read })) =
            definition_owned_proxy::StreamingClient::default()
                .read_input_invocation(&id)
                .await_result()
                .await
                .expect("observe declared failure")
        else {
            panic!("expected declared input failure");
        };
        let Err(ToolError::Tool(error)) =
            golem_rust::agentic::reflection::DynamicToolClient::new("streaming")
                .invocation(&id)
                .await_result()
                .await
                .expect("observe reflected declared failure")
        else {
            panic!("expected reflected declared input failure");
        };
        assert_eq!(error.name, "declared");
        assert_eq!(u64::from_value(error.payload.value()).unwrap(), bytes_read);
        bytes_read
    }

    async fn nested_trigger_probe(&self) -> String {
        let result = ToolRpc::create("streaming")
            .unwrap()
            .invoke_and_await(
                vec!["no-stream".into()],
                raw_no_stream_input("nested-trigger-native-order"),
                None,
                None,
                None,
            )
            .await
            .expect("nested trigger probe");
        decode_no_stream_result(result)
    }

    fn read_owner_file(&self, path: String) -> String {
        let mut contents = String::new();
        std::fs::File::open(path)
            .and_then(|mut file| file.read_to_string(&mut contents))
            .expect("read owner file");
        contents
    }

    fn prepare_filesystem_limit_fixtures(&self) {
        let directory = "workspace/filesystem-tools/oversized-directory";
        std::fs::create_dir_all(directory).expect("create oversized directory fixture");
        for index in 0..=4096 {
            std::fs::write(format!("{directory}/{index:04}.txt"), b"")
                .expect("create oversized directory entry");
        }

        let mut content = String::with_capacity(1024 * 1024);
        for index in 0..16384 {
            content.push_str(&format!("{index:05}:{}\n", "x".repeat(57)));
        }
        assert_eq!(content.len(), 1024 * 1024);
        std::fs::write("workspace/filesystem-tools/bounded-read.txt", content)
            .expect("create bounded read fixture");
    }

    async fn probe_bounded_wasi_stream(&self) -> Vec<u64> {
        let (mut writer, reader) = golem_rust::wasip3::wit_stream::new::<u8>();
        let read = bounded_stream::read_bounded(reader, 4, |mut reader, bytes| async move {
            let (_, returned) = reader.read(bytes).await;
            (reader, returned)
        });
        let write = async move {
            let unwritten = writer.write_all(vec![1, 2, 3, 4, 5, 6, 7, 8]).await;
            drop(writer);
            unwritten.len() as u64
        };
        let ((bytes, at_eof), unwritten) = (read, write).join().await;
        vec![bytes.len() as u64, u64::from(at_eof), unwritten]
    }

    async fn filesystem_limit_roundtrip(&self) -> Vec<u64> {
        let path = "workspace/filesystem-tools/bounded-read.txt".to_string();
        let mut cursor = None;
        let mut first_next_byte = 0;
        let mut first_next_line = 0;
        let mut pages = 0;
        let mut diagnostics = 0;
        loop {
            let result: RawGrepResult = invoke_filesystem_tool(
                "grep".to_string(),
                golem_rust::encode_typed_schema_value(
                    &RawGrepInput {
                        path: path.clone(),
                        pattern: "not-present".to_string(),
                        mode: None,
                        case_insensitive: false,
                        max_depth: None,
                        include_globs: Vec::new(),
                        exclude_globs: Vec::new(),
                        limit: None,
                        cursor,
                    }
                    .into_typed_schema_value()
                    .expect("encode bounded grep input"),
                )
                .expect("encode bounded grep wire input"),
            )
            .await;
            pages += 1;
            diagnostics += result.diagnostics.len() as u64;
            assert!(result.matches.is_empty());
            cursor = result.next_cursor;
            if pages == 1 {
                let file = cursor
                    .as_ref()
                    .and_then(|cursor| cursor.file.as_ref())
                    .expect("first bounded grep page has a file cursor");
                first_next_byte = file.next_byte;
                first_next_line = file.next_line;
            }
            if cursor.is_none() {
                break;
            }
            assert!(pages < 10, "bounded grep pagination did not converge");
        }
        vec![first_next_byte, first_next_line, pages, diagnostics]
    }

    /// Starts a short tool call and then only yields, without any host call. Returns whether the
    /// tool result reached the guest before it blocked again.
    async fn yielding_tool_result_observation(&self, yields: u32) -> bool {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        // A delivery consumes every guest block before it. This wait blocks the guest before its
        // timer completes, so no earlier block is left for the tool result. The call starts after
        // the wait, because its pending import could deliver the result at that block.
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(10_000_000).await;
        let invocation = rpc.start_nested(
            &["no-stream".to_string()],
            raw_no_stream_input("ok"),
            None,
            None,
            None,
        );
        let mut result = Box::pin(raw_result(&invocation));
        let mut observed_while_yielding = false;
        for _ in 0..yields {
            let ready = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(result.as_mut().poll(cx).is_ready())
            })
            .await;
            if ready {
                observed_while_yielding = true;
                break;
            }
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        if !observed_while_yielding {
            result.await.expect("no-stream command");
        }
        observed_while_yielding
    }

    async fn concurrent_attempt_identity_replay(&self) -> Vec<String> {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let first = rpc.invoke_and_await(
            vec!["no-stream".to_string()],
            raw_no_stream_input("hold-attempt-identity"),
            None,
            None,
            None,
        );
        let second = rpc.invoke_and_await(
            vec!["no-stream".to_string()],
            raw_no_stream_input("hold-attempt-identity"),
            None,
            None,
            None,
        );
        let (first, second) = (first, second).join().await;
        let outcomes = vec![
            if first.is_ok() {
                "accepted"
            } else {
                "rejected"
            }
            .to_string(),
            if second.is_ok() {
                "accepted"
            } else {
                "rejected"
            }
            .to_string(),
        ];
        wait_at_crash_checkpoint("concurrent-attempt-identities").await;
        outcomes
    }

    async fn marker_before_eof(&self, first: Vec<u8>, rest: Vec<u8>) -> StreamEvidence {
        let (mut writer, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut invocation = StreamingClient::default()
            .run("marker-echo".to_string(), stdin)
            .await
            .expect("start streaming tool");
        let mut output = first_chunk(&mut invocation).await;
        assert_eq!(output, b"marker:");
        assert!(
            writer.write_all(vec![Ok(first), Ok(rest)]).await.is_empty(),
            "write input chunks"
        );
        drop(writer);

        let result = invocation.result().await;
        output
            .extend(read_tool_stdout(invocation.stdout.expect("streaming tool has stdout")).await);
        evidence(result, output)
    }

    async fn alternating_echo(&self, chunk_count: u32, chunk_size: u32) -> StreamEvidence {
        let (mut writer, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut invocation = StreamingClient::default()
            .run("echo".to_string(), stdin)
            .await
            .expect("start alternating echo tool");
        let mut output = Vec::new();
        for index in 0..chunk_count {
            let chunk = vec![(index % 251) as u8; chunk_size as usize];
            assert!(
                writer.write_all(vec![Ok(chunk.clone())]).await.is_empty(),
                "write alternating echo input"
            );
            let echoed = first_chunk(&mut invocation).await;
            assert_eq!(echoed, chunk);
            output.extend(echoed);
        }
        drop(writer);
        let result = invocation.result().await;
        output
            .extend(read_tool_stdout(invocation.stdout.expect("streaming tool has stdout")).await);
        evidence(result, output)
    }

    async fn trigger_quota_refusal(&self) -> String {
        let invocation = ToolRpc::create("quota-refusal")
            .unwrap()
            .trigger(vec!["refuse".to_string()], raw_quota_refusal_input(), None)
            .await
            .expect("accept the quota refusal tool");
        owned_invocation_id(&invocation.id())
    }

    async fn observe_quota_refusal_twice(&self, id: String) -> Vec<String> {
        let invocation = invocation_handle(&id);
        // Both errors, with the quota tokens they carry, stay alive until both observations end.
        let mut errors = Vec::new();
        for _ in 0..2 {
            match invocation.await_().await {
                Err(RpcError::RemoteToolError(WireToolError::CustomError(error))) => {
                    errors.push(error)
                }
                result => panic!("expected the declared quota refusal, got {result:?}"),
            }
        }
        errors.into_iter().map(|error| error.name).collect()
    }

    async fn start_unit_trigger(&self) -> String {
        use golem_rust::agentic::reflection::{InvocationOwner, OwnedInvocationId};

        let client = definition_owned_proxy::StreamingClient::default();
        let unit = client.unit_trigger().await.expect("accept unit tool");
        let id = unit.id().to_string();
        let parsed: OwnedInvocationId = id.parse().expect("parse unit invocation ID");
        assert_eq!(&parsed, unit.id());
        assert!(matches!(parsed.owner(), InvocationOwner::Agent(_)));
        drop(unit);
        drop(client);
        id
    }

    async fn observe_unit_trigger(&self, id: String) {
        let unit_id = id.parse().expect("parse unit invocation ID");
        let unit = StreamingClient::default().unit_invocation(&unit_id);
        assert_eq!(unit.id(), &unit_id);
        unit.await_result()
            .await
            .expect("observe unit tool")
            .expect("unit result");
        assert!(!unit.cancel().await.expect("completed unit cancellation"));
        unit.await_result()
            .await
            .expect("observe immutable unit tool")
            .expect("cached unit result");
        let reflected_unit = golem_rust::agentic::reflection::DynamicToolClient::new("streaming")
            .invocation(&unit_id);
        assert_eq!(reflected_unit.id(), &unit_id);
        for _ in 0..2 {
            let result = reflected_unit
                .await_result()
                .await
                .expect("observe reflected unit tool")
                .expect("reflected unit result");
            assert!(result.result.is_none());
        }
        assert!(
            !reflected_unit
                .cancel()
                .await
                .expect("completed reflected unit cancellation")
        );
    }

    async fn rust_proxy_generated_parity(&self) -> Vec<String> {
        let generated_success = MatrixCoreClient::default()
            .artifact()
            .inspect(
                MatrixRequest {
                    source: "matrix.sample".to_string(),
                    dimensions: MatrixDimensions {
                        width: 3,
                        height: 5,
                    },
                    labels: vec!["north".to_string(), "east".to_string(), "south".to_string()],
                },
                7,
            )
            .await
            .expect("invoke generated client success");
        let proxy_success = definition_owned_matrix_proxy::MatrixCoreClient::default()
            .artifact()
            .inspect(
                definition_owned_matrix_proxy::MatrixRequest {
                    source: "matrix.sample".to_string(),
                    dimensions: definition_owned_matrix_proxy::MatrixDimensions {
                        width: 3,
                        height: 5,
                    },
                    labels: vec!["north".to_string(), "east".to_string(), "south".to_string()],
                },
                7,
            )
            .await
            .expect("invoke definition-owned proxy success");

        let generated_error = MatrixCoreClient::default()
            .artifact()
            .inspect(
                MatrixRequest {
                    source: "reject.me".to_string(),
                    dimensions: MatrixDimensions {
                        width: 1,
                        height: 1,
                    },
                    labels: vec!["generated-secret".to_string()],
                },
                99,
            )
            .await
            .expect_err("generated client observes declared error");
        let proxy_error = definition_owned_matrix_proxy::MatrixCoreClient::default()
            .artifact()
            .inspect(
                definition_owned_matrix_proxy::MatrixRequest {
                    source: "reject.me".to_string(),
                    dimensions: definition_owned_matrix_proxy::MatrixDimensions {
                        width: 1,
                        height: 1,
                    },
                    labels: vec!["proxy-secret".to_string()],
                },
                101,
            )
            .await
            .expect_err("definition-owned proxy observes declared error");

        let ToolError::Tool(MatrixCoreArtifactInspectError::Rejected(generated_rejection)) =
            generated_error
        else {
            panic!("generated client returned the wrong error: {generated_error:?}")
        };
        let ToolError::Tool(definition_owned_matrix_proxy::MatrixError::Rejected(proxy_rejection)) =
            proxy_error
        else {
            panic!("definition-owned proxy returned the wrong error: {proxy_error:?}")
        };

        assert_eq!(proxy_success.provider, generated_success.provider);
        assert_eq!(proxy_success.command, generated_success.command);
        assert_eq!(
            proxy_success.normalized_source,
            generated_success.normalized_source
        );
        assert_eq!(proxy_success.weighted_size, generated_success.weighted_size);
        assert_eq!(proxy_success.label_summary, generated_success.label_summary);
        assert_eq!(proxy_success.principal, generated_success.principal);
        assert_eq!(
            proxy_success.owner_agent_id,
            generated_success.owner_agent_id
        );
        assert_eq!(proxy_rejection.field, generated_rejection.field);
        assert_eq!(proxy_rejection.reason, generated_rejection.reason);
        assert_eq!(proxy_rejection.retryable, generated_rejection.retryable);

        vec![
            generated_success.provider,
            generated_success.command,
            generated_success.normalized_source,
            generated_success.weighted_size.to_string(),
            generated_success.label_summary,
            generated_success.principal,
            generated_rejection.field,
            generated_rejection.reason,
            generated_rejection.retryable.to_string(),
        ]
    }

    async fn rust_reflected_generated_parity(&self, capable_path: String) -> Vec<String> {
        let generated = StreamingClient::default()
            .no_stream("reflection-parity".to_string())
            .await
            .expect("invoke generated client");
        let command = golem_rust::agentic::get_tool_type("streaming")
            .await
            .expect("discover streaming tool")
            .client()
            .command(&["no-stream"])
            .expect("resolve reflected no-stream command");
        let reflected = command
            .invoke_value(SchemaValue::Record {
                fields: vec![SchemaValue::String("reflection-parity".to_string())],
            })
            .await
            .expect("invoke reflected client")
            .expect("no-stream returns a value");
        let SchemaValue::String(reflected) = reflected else {
            panic!("no-stream returns text")
        };

        let generated_stream = StreamingClient::default()
            .run("principal".to_string(), input_stream(Vec::new()))
            .await
            .expect("start generated principal stream")
            .collect()
            .await;
        generated_stream
            .result
            .as_ref()
            .expect("generated principal stream succeeds");
        assert!(matches!(generated_stream.stderr, Ok(None)));
        let stream_command = golem_rust::agentic::get_tool_type("streaming")
            .await
            .expect("discover streaming tool")
            .client()
            .command(&["run"])
            .expect("resolve reflected run command");
        let mut generated_error_invocation = StreamingClient::default()
            .run("declared-error".to_string(), input_stream(Vec::new()))
            .await
            .expect("start generated declared-error stream");
        let generated_error_output = read_tool_stdout(
            generated_error_invocation
                .stdout
                .take()
                .expect("generated declared-error stream has stdout"),
        )
        .await;
        let generated_error = generated_error_invocation
            .result()
            .await
            .expect_err("generated client observes declared error");
        let mut reflected_error_invocation = stream_command
            .start_value(
                SchemaValue::Record {
                    fields: vec![SchemaValue::String("declared-error".to_string())],
                },
                Some(input_stream(Vec::new())),
            )
            .await
            .expect("start reflected declared-error stream");
        let reflected_error_output = read_tool_stdout(
            reflected_error_invocation
                .stdout
                .take()
                .expect("reflected declared-error stream has stdout"),
        )
        .await;
        let reflected_error = reflected_error_invocation
            .result()
            .await
            .expect_err("reflected client observes declared error");
        assert_eq!(reflected_error_output, generated_error_output);
        assert_eq!(generated_error_output, b"marker:");
        let mut reflected_stream = stream_command
            .start_value(
                SchemaValue::Record {
                    fields: vec![SchemaValue::String("principal".to_string())],
                },
                Some(input_stream(Vec::new())),
            )
            .await
            .expect("start reflected principal stream");
        let reflected_output = read_tool_stdout(
            reflected_stream
                .stdout
                .take()
                .expect("reflected run has stdout"),
        )
        .await;
        let reflected_result = reflected_stream
            .result()
            .await
            .expect("reflected principal stream succeeds")
            .expect("reflected run returns a structured result");

        let generated_principal = String::from_utf8(
            generated_stream
                .stdout
                .expect("generated principal stdout finishes")
                .expect("generated principal stream has stdout"),
        )
        .expect("generated principal is UTF-8");
        let reflected_principal =
            String::from_utf8(reflected_output.clone()).expect("reflected principal is UTF-8");

        assert_eq!(reflected, generated);
        assert!(format!("{reflected_error:?}").contains("declared"));
        assert!(format!("{generated_error:?}").contains("Declared"));
        assert_eq!(reflected_principal, generated_principal);
        assert!(matches!(reflected_result, SchemaValue::Record { .. }));

        let generated_capable = CapableStreamingClient::default()
            .run_capable(capable_path.clone(), input_stream(Vec::new()))
            .await
            .expect("start generated capable stream")
            .collect()
            .await;
        generated_capable
            .result
            .as_ref()
            .expect("generated capable stream succeeds");
        assert!(matches!(generated_capable.stderr, Ok(None)));
        let capable_command = golem_rust::agentic::get_tool_type("capable-streaming")
            .await
            .expect("discover capable streaming tool")
            .client()
            .command(&["run-capable"])
            .expect("resolve reflected capable command");
        let mut reflected_capable = capable_command
            .start_value(
                SchemaValue::Record {
                    fields: vec![SchemaValue::String(capable_path)],
                },
                Some(input_stream(Vec::new())),
            )
            .await
            .expect("start reflected capable stream");
        let reflected_capable_output = read_tool_stdout(
            reflected_capable
                .stdout
                .take()
                .expect("reflected capable call has stdout"),
        )
        .await;
        let reflected_capable_result = reflected_capable
            .result()
            .await
            .expect("reflected capable stream succeeds")
            .expect("reflected capable call returns a structured result");
        let generated_capable_output = generated_capable
            .stdout
            .expect("generated capable stdout finishes")
            .expect("generated capable stream has stdout");
        assert_eq!(reflected_capable_output, generated_capable_output);
        assert!(matches!(
            reflected_capable_result,
            SchemaValue::Record { .. }
        ));
        vec![
            generated,
            reflected,
            format!("{generated_error:?}"),
            format!("{reflected_error:?}"),
            generated_principal,
            reflected_principal,
            generated_capable_output.len().to_string(),
            reflected_capable_output.len().to_string(),
        ]
    }

    async fn rust_provider_terminal_rows(&self) -> Vec<String> {
        let mut declared = StreamingClient::default()
            .run("declared-error".to_string(), input_stream(Vec::new()))
            .await
            .expect("start declared error case");
        let mut declared_output = Vec::new();
        let declared_stdout = declared.stdout.as_mut().expect("streaming tool has stdout");
        while let Some(item) = declared_stdout.next().await {
            declared_output.extend(item.expect("declared error must finish stdout normally"));
        }
        let declared_result = declared
            .result()
            .await
            .expect_err("declared error must retain its structured failure");

        let mut failed = StreamingClient::default()
            .run(
                "explicit-stdout-failure".to_string(),
                input_stream(Vec::new()),
            )
            .await
            .expect("start explicit stdout failure case");
        let failed_prefix = first_chunk(&mut failed).await;
        let failed_terminal = match failed
            .stdout
            .as_mut()
            .expect("streaming tool has stdout")
            .next()
            .await
        {
            Some(Err(ByteStreamFailure::Failed(reason))) => reason,
            other => panic!("expected explicit failed stdout terminal, got {other:?}"),
        };
        let failed_result = failed
            .result()
            .await
            .expect("explicit stdout failure preserves structured success");

        let mut abandoned = StreamingClient::default()
            .run("finish-failure".to_string(), input_stream(Vec::new()))
            .await
            .expect("start finish failure case");
        let abandoned_prefix = first_chunk(&mut abandoned).await;
        drop(abandoned.stdout.take().expect("streaming tool has stdout"));
        let abandoned_result = abandoned
            .result()
            .await
            .expect("finish failure preserves structured success");

        vec![
            String::from_utf8(declared_output).expect("marker is UTF-8"),
            "finished".to_string(),
            format!("{declared_result:?}"),
            String::from_utf8(failed_prefix).expect("marker is UTF-8"),
            failed_terminal,
            failed_result.output_closed.to_string(),
            String::from_utf8(abandoned_prefix).expect("marker is UTF-8"),
            abandoned_result.output_closed.to_string(),
        ]
    }

    async fn gol40_rust_sdk_terminal_observation(&self) -> RustSdkTerminalObservation {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let success = StreamingClient::default()
            .run("marker-echo".to_string(), input_stream(Vec::new()))
            .await
            .expect("start partial-success case")
            .collect()
            .await;
        assert!(matches!(success.stderr, Ok(None)));

        let mut declared = StreamingClient::default()
            .run("declared-error".to_string(), input_stream(Vec::new()))
            .await
            .expect("start declared-error case");
        let declared_bytes = read_tool_stdout(
            declared
                .stdout
                .take()
                .expect("declared-error case has stdout"),
        )
        .await;
        let declared_error = matches!(
            declared.result().await,
            Err(ToolError::Tool(StreamingRunError::Declared { .. }))
        );

        let mut failed = StreamingClient::default()
            .run(
                "explicit-stdout-failure".to_string(),
                input_stream(Vec::new()),
            )
            .await
            .expect("start explicit stdout failure case");
        let failed_bytes = first_chunk(&mut failed).await;
        let failed_terminal = match failed
            .stdout
            .as_mut()
            .expect("explicit failure case has stdout")
            .next()
            .await
        {
            Some(Err(ByteStreamFailure::Failed(reason))) => reason,
            other => panic!("expected explicit stdout failure, got {other:?}"),
        };
        let failed_result = failed.result().await.is_ok();

        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let command = ["run".to_string()];
        let (mut cancel_source, cancel_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut cancelled = StreamingClient::default()
            .run("cancelled-echo".to_string(), cancel_stdin)
            .await
            .expect("start native cancellation case");
        assert_eq!(first_chunk(&mut cancelled).await, b"marker:");
        cancelled.cancel();
        let cancellation = cancelled.result().await;
        assert!(matches!(
            cancellation,
            Err(ToolError::Rpc(golem_rust::agentic::RpcError::Cancelled))
        ));
        let cancellation_result = format!("{cancellation:?}");
        // The SDK result resolves locally; the output terminal observes host cleanup.
        let cancellation_terminal = cancelled
            .stdout
            .as_mut()
            .expect("native cancellation case has stdout")
            .next()
            .await;
        assert!(
            matches!(
                cancellation_terminal,
                Some(Err(ByteStreamFailure::Cancelled))
            ),
            "expected cancelled stdout terminal, got {cancellation_terminal:?}"
        );
        write_until_closed(&mut cancel_source).await;

        let abandoned_writer = StreamingClient::default()
            .run("writer-abandonment".to_string(), input_stream(Vec::new()))
            .await
            .expect("start writer-abandonment case")
            .collect()
            .await;
        assert!(matches!(abandoned_writer.stderr, Ok(None)));

        let (mut finish_source, finish_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut finish_failure = StreamingClient::default()
            .run("finish-after-reader-drop".to_string(), finish_stdin)
            .await
            .expect("start finish-failure case");
        let finish_failure_bytes = first_chunk(&mut finish_failure).await;
        drop(
            finish_failure
                .stdout
                .take()
                .expect("finish-failure case has stdout"),
        );
        assert!(finish_source.write_all(vec![Ok(vec![1])]).await.is_empty());
        drop(finish_source);
        let finish_failure_observed = finish_failure
            .result()
            .await
            .expect("finish failure preserves structured success")
            .output_closed;

        let (mut resumed_source, resumed_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (resumed_target, mut resumed_stdout) = tool_host::create_output().await;
        let resumed_result = rpc.start_nested(
            &command,
            raw_input("marker-echo"),
            Some(pump_tool_stdin(resumed_stdin)),
            Some(resumed_target),
            None,
        );
        assert_eq!(raw_chunk(&mut resumed_stdout).await, b"marker:");
        for _ in 0..2 {
            let mut pending_read = Box::pin(resumed_stdout.read(Vec::with_capacity(1)));
            poll_fn(|cx| match pending_read.as_mut().poll(cx) {
                Poll::Pending => Poll::Ready(()),
                Poll::Ready(result) => {
                    panic!("stdout read completed before cancellation: {result:?}")
                }
            })
            .await;
            let (reader_cancelled, buffer) = pending_read.as_mut().cancel();
            assert_eq!(format!("{reader_cancelled:?}"), "Cancelled");
            assert!(buffer.is_empty());
            drop(pending_read);
        }
        assert!(
            resumed_source
                .write_all(vec![Ok(b"res".to_vec()), Ok(b"umed".to_vec())])
                .await
                .is_empty()
        );
        drop(resumed_source);
        let mut cancelled_reader_resumed_bytes = raw_chunk(&mut resumed_stdout).await;
        assert_eq!(cancelled_reader_resumed_bytes, b"res");
        let second_chunk = raw_chunk(&mut resumed_stdout).await;
        assert_eq!(second_chunk, b"umed");
        cancelled_reader_resumed_bytes.extend(second_chunk);
        assert!(read_all(resumed_stdout).await.is_empty());
        let cancelled_reader_result = raw_result(&resumed_result).await.is_ok();

        let mut detached = StreamingClient::default()
            .run(
                "marker-echo".to_string(),
                input_stream(vec![b"detached".to_vec()]),
            )
            .await
            .expect("start detached native case");
        detached.detach_result();
        let detached_stdout = detached.stdout.take().expect("detached stdout");
        drop(detached);
        let dropped_observer_bytes = read_tool_stdout(detached_stdout).await;

        RustSdkTerminalObservation {
            success_bytes: success
                .stdout
                .expect("partial-success stdout finishes")
                .expect("partial-success case has stdout"),
            success_result: !success
                .result
                .expect("partial-success case retains structured success")
                .output_closed,
            declared_bytes,
            declared_error,
            failed_bytes,
            failed_terminal,
            failed_result,
            cancellation_result,
            abandoned_writer_bytes: abandoned_writer
                .stdout
                .expect("writer-abandonment stdout finishes")
                .expect("writer-abandonment case has stdout"),
            abandoned_writer_result: !abandoned_writer
                .result
                .expect("writer abandonment preserves structured success")
                .output_closed,
            finish_failure_bytes,
            finish_failure_observed,
            cancelled_reader_resumed_bytes,
            cancelled_reader_result,
            dropped_observer_bytes,
        }
    }

    async fn gol40_rust_sdk_exception(&self) {
        let mut invocation = StreamingClient::default()
            .run(
                "native-trap-after-clean-eof".to_string(),
                input_stream(Vec::new()),
            )
            .await
            .expect("start native exception case");
        wait_at_crash_checkpoint("native-unobserved-caller").await;
        let bytes = read_tool_stdout(invocation.stdout.take().expect("exception stdout")).await;
        assert_eq!(bytes, b"marker:");
        wait_at_crash_checkpoint("gol40-rust-sdk-exception-bytes-observed").await;
        invocation
            .result()
            .await
            .expect("provider exception must fail the caller invocation");
    }

    async fn benchmark_producer(
        &self,
        chunk_count: u32,
        chunk_size: u32,
    ) -> StreamingBenchmarkResult {
        let started = std::time::Instant::now();
        let mut invocation = StreamingClient::default()
            .produce(chunk_count, chunk_size)
            .await
            .expect("start benchmark producer");
        let first = first_chunk(&mut invocation).await;
        let first_chunk_nanos = started.elapsed().as_nanos() as u64;
        assert_eq!(first.len(), chunk_size as usize);

        let mut chunks_read = 1_u32;
        while let Some(item) = invocation
            .stdout
            .as_mut()
            .expect("benchmark tool has stdout")
            .next()
            .await
        {
            let chunk = item.expect("benchmark producer stdout failed");
            assert_eq!(chunk.len(), chunk_size as usize);
            chunks_read += 1;
        }
        let summary = invocation
            .result()
            .await
            .expect("benchmark producer failed");
        assert_eq!(chunks_read, chunk_count);
        assert_eq!(summary.chunks_read, chunk_count);
        assert_eq!(
            summary.bytes_read,
            u64::from(chunk_count) * u64::from(chunk_size)
        );

        StreamingBenchmarkResult {
            first_chunk_nanos,
            total_nanos: started.elapsed().as_nanos() as u64,
            chunks_read,
        }
    }

    async fn collect(&self, mode: String, input: Vec<u8>, fragment_size: u32) -> StreamEvidence {
        let checkpointed =
            mode == "large" && std::env::var("CALLER_PROMISE_CHECKPOINT_PORT").is_ok();
        let invocation = StreamingClient::default()
            .run(mode, input_stream(chunks(input, fragment_size)))
            .await
            .expect("start streaming tool");
        if checkpointed {
            let result = invocation.result();
            let mut stdout = invocation.stdout.expect("streaming tool has stdout");
            let read = async move {
                let mut output = Vec::new();
                let mut chunks = 0;
                while let Some(chunk) = stdout.next().await {
                    output.extend(chunk.expect("large output chunk"));
                    chunks += 1;
                    if [16, 128, 320].contains(&chunks) {
                        wait_at_promise_checkpoint(&format!("large-output-consumed-{chunks}"))
                            .await;
                    }
                }
                output
            };
            let (result, output) = (result, read).join().await;
            return evidence(result, output);
        }
        let collected = invocation.collect().await;
        match collected.stderr {
            Ok(None) => {}
            Ok(Some(_)) => panic!("streaming tool unexpectedly has stderr"),
            Err(error) => return stream_failure_evidence(error),
        }
        let output = match collected.stdout {
            Ok(Some(output)) => output,
            Ok(None) => panic!("streaming tool has no stdout"),
            Err(error) => return stream_failure_evidence(error),
        };
        evidence(collected.result, output)
    }

    async fn result_before_stdout(&self, mode: String) -> StreamEvidence {
        let invocation = StreamingClient::default()
            .run(mode, input_stream(Vec::new()))
            .await
            .expect("start streaming tool");
        let result = invocation.result().await;
        let output = read_tool_stdout(invocation.stdout.expect("streaming tool has stdout")).await;
        evidence(result, output)
    }

    async fn redaction_stream_case(&self, mode: String) -> RedactionEvidence {
        let invocation = StreamingClient::default()
            .run(mode, input_stream(Vec::new()))
            .await
            .expect("start redaction stream case");
        let outcome = match invocation.result().await {
            Ok(_) => "ok".to_string(),
            Err(error) => format!("{error:?}"),
        };
        let mut stdout = invocation.stdout.expect("streaming tool has stdout");
        let mut output = Vec::new();
        let stdout_terminal = loop {
            match stdout.next().await {
                Some(Ok(chunk)) => output.extend(chunk),
                Some(Err(failure)) => break format!("failed:{failure:?}"),
                None => break "finished".to_string(),
            }
        };
        std::fs::write("/redaction-replay-output", &output)
            .expect("persist redacted output for reconstruction assertion");
        RedactionEvidence {
            output,
            stdout_terminal,
            stderr: Vec::new(),
            stderr_terminal: "absent".to_string(),
            outcome,
        }
    }

    async fn redaction_dual_case(&self) -> RedactionEvidence {
        let invocation = StreamingClient::default()
            .dual_reconstruct("redaction-terminals".to_string())
            .await
            .expect("start dual-output redaction case");
        let collected = invocation.collect().await;
        collected
            .result
            .expect("dual-output redaction case succeeds");
        RedactionEvidence {
            output: collected
                .stdout
                .expect("dual-output stdout finishes")
                .expect("dual-output stdout is attached"),
            stdout_terminal: "finished".to_string(),
            stderr: collected
                .stderr
                .expect("dual-output stderr finishes")
                .expect("dual-output stderr is attached"),
            stderr_terminal: "finished".to_string(),
            outcome: "ok".to_string(),
        }
    }

    async fn started_invocation_contracts(
        &self,
        capable_path: String,
        capable_input: Vec<u8>,
    ) -> Vec<Vec<u8>> {
        let concurrent = StreamingClient::default()
            .run("empty".to_string(), input_stream(Vec::new()))
            .await
            .expect("start concurrent-result tool");
        let first_result = concurrent.result();
        let second_result = concurrent.result();
        let (first_result, second_result) = (first_result, second_result).join().await;
        let first_result = first_result.expect("first shared result observer");
        let second_result = second_result.expect("second shared result observer");
        assert_eq!(first_result.chunks_read, second_result.chunks_read);
        assert_eq!(first_result.bytes_read, second_result.bytes_read);
        assert_eq!(first_result.output_closed, second_result.output_closed);
        let concurrent_output =
            read_tool_stdout(concurrent.stdout.expect("streaming tool has stdout")).await;

        let incapable = StreamingClient::default()
            .run("fragmented".to_string(), input_stream(Vec::new()))
            .await
            .expect("start stdout-only incapable tool");
        let incapable_output =
            read_tool_stdout(incapable.stdout.expect("streaming tool has stdout")).await;

        let cached = StreamingClient::default()
            .run(
                "echo".to_string(),
                input_stream(vec![b"cached-result".to_vec()]),
            )
            .await
            .expect("start cached-result tool");
        let cached_result = cached.result();
        let cached_output =
            read_tool_stdout(cached.stdout.expect("streaming tool has stdout")).await;
        let cached_result = cached_result
            .await
            .expect("stdout must leave a cached structured result");
        assert_eq!(cached_result.chunks_read, 1);
        assert_eq!(cached_result.bytes_read, 13);

        let capable = CapableStreamingClient::default()
            .run_capable(capable_path, input_stream(vec![capable_input.clone()]))
            .await
            .expect("start stdout-only capable tool");
        let capable_output =
            read_tool_stdout(capable.stdout.expect("capable tool has stdout")).await;

        vec![
            concurrent_output,
            incapable_output,
            cached_output,
            capable_output,
        ]
    }

    async fn two_live_calls(&self, left: Vec<u8>, right: Vec<u8>) -> Vec<Vec<u8>> {
        let (mut left_writer, left_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (mut right_writer, right_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut left_call = StreamingClient::default()
            .run("marker-echo".to_string(), left_stdin)
            .await
            .expect("start left streaming tool");
        let mut right_call = StreamingClient::default()
            .run("marker-echo".to_string(), right_stdin)
            .await
            .expect("start right streaming tool");

        let mut left_output = first_chunk(&mut left_call).await;
        let mut right_output = first_chunk(&mut right_call).await;
        assert_eq!(left_output, b"marker:");
        assert_eq!(right_output, b"marker:");
        assert!(
            left_writer
                .write_all(vec![Ok(left.clone())])
                .await
                .is_empty(),
            "write left input"
        );
        assert!(
            right_writer
                .write_all(vec![Ok(right.clone())])
                .await
                .is_empty(),
            "write right input"
        );
        drop(left_writer);
        drop(right_writer);

        let left_result = left_call.result();
        let right_result = right_call.result();
        left_output.extend(read_tool_stdout(left_call.stdout.expect("left tool has stdout")).await);
        right_output
            .extend(read_tool_stdout(right_call.stdout.expect("right tool has stdout")).await);
        let _ = left_result.await.expect("left result");
        let _ = right_result.await.expect("right result");
        vec![left_output, right_output]
    }

    async fn two_http_calls(
        &self,
        left_first: Vec<u8>,
        left_rest: Vec<u8>,
        right_first: Vec<u8>,
        right_rest: Vec<u8>,
    ) -> Vec<StreamEvidence> {
        let (mut left_writer, left_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (mut right_writer, right_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut left_call = StreamingClient::default()
            .run("http-left".to_string(), left_stdin)
            .await
            .expect("start left HTTP streaming tool");
        let mut right_call = StreamingClient::default()
            .run("http-right".to_string(), right_stdin)
            .await
            .expect("start right HTTP streaming tool");

        assert!(
            left_writer
                .write_all(vec![Ok(left_first.clone())])
                .await
                .is_empty(),
            "write left initial HTTP input"
        );
        assert!(
            right_writer
                .write_all(vec![Ok(right_first.clone())])
                .await
                .is_empty(),
            "write right initial HTTP input"
        );

        let mut left_output = first_chunk(&mut left_call).await;
        let mut right_output = first_chunk(&mut right_call).await;
        assert!(left_output.starts_with(b"http-left:"));
        assert!(right_output.starts_with(b"http-right:"));

        assert!(
            left_writer
                .write_all(vec![Ok(left_rest.clone())])
                .await
                .is_empty(),
            "write left remaining HTTP input"
        );
        assert!(
            right_writer
                .write_all(vec![Ok(right_rest.clone())])
                .await
                .is_empty(),
            "write right remaining HTTP input"
        );
        drop(left_writer);
        drop(right_writer);

        let left_result = left_call.result();
        let right_result = right_call.result();
        left_output
            .extend(read_tool_stdout(left_call.stdout.expect("left HTTP tool has stdout")).await);
        right_output
            .extend(read_tool_stdout(right_call.stdout.expect("right HTTP tool has stdout")).await);
        let left_result = left_result.await;
        let right_result = right_result.await;
        vec![
            evidence(left_result, left_output),
            evidence(right_result, right_output),
        ]
    }

    async fn edge_lifecycles(&self) -> Vec<String> {
        let large = StreamingClient::default()
            .run("large".to_string(), input_stream(Vec::new()))
            .await
            .expect("start large streaming tool")
            .collect()
            .await;
        large.result.expect("collect large result");
        assert!(
            large.stderr.expect("collect large stderr").is_none(),
            "large tool has no stderr"
        );
        assert_eq!(
            large
                .stdout
                .expect("collect large stdout")
                .expect("large tool has stdout")
                .len(),
            512 * 4096
        );

        let (mut ignored_source, ignored_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let ignored = StreamingClient::default()
            .run("early-stdin-close".to_string(), ignored_stdin)
            .await
            .expect("start early-stdin-close tool")
            .collect()
            .await;
        ignored.result.expect("collect early-stdin-close result");
        assert!(
            ignored
                .stderr
                .expect("collect early-stdin-close stderr")
                .is_none(),
            "early-stdin-close tool has no stderr"
        );
        assert_eq!(
            ignored
                .stdout
                .expect("collect early-stdin-close stdout")
                .expect("early-stdin-close tool has stdout"),
            b"stdin-ignored"
        );
        assert!(
            !ignored_source
                .write_all(vec![Ok(b"ignored".to_vec())])
                .await
                .is_empty(),
            "sidecar stdin drop must close the native source pump"
        );

        let early_stdout = StreamingClient::default()
            .run(
                "early-stdout-close".to_string(),
                input_stream(vec![b"left".to_vec(), b"right".to_vec()]),
            )
            .await
            .expect("start early-stdout-close tool")
            .collect()
            .await;
        let early_stdout_result = early_stdout
            .result
            .expect("collect early-stdout-close result");
        assert!(
            early_stdout
                .stderr
                .expect("collect early-stdout-close stderr")
                .is_none(),
            "early-stdout-close tool has no stderr"
        );
        assert!(
            early_stdout
                .stdout
                .expect("collect early-stdout-close stdout")
                .expect("early-stdout-close tool has stdout")
                .is_empty()
        );
        assert_eq!(early_stdout_result.chunks_read, 2);

        let (mut failed_source, failed_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let failed_input = StreamingClient::default()
            .run("marker-echo".to_string(), failed_stdin)
            .await
            .expect("start failed-input tool");
        assert!(
            failed_source
                .write_all(vec![Err(ByteStreamFailure::Failed(
                    "deterministic source failure".to_string(),
                ))])
                .await
                .is_empty()
        );
        drop(failed_source);
        let failed_input = failed_input.collect().await;
        failed_input.result.expect("observe source failure");
        assert!(
            failed_input
                .stderr
                .expect("collect failed-input stderr")
                .is_none(),
            "failed-input tool has no stderr"
        );
        assert_eq!(
            failed_input
                .stdout
                .expect("collect failed-input stdout")
                .expect("failed-input tool has stdout"),
            b"marker:"
        );

        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        rpc.invoke_and_await(
            vec!["no-stream".to_string()],
            raw_no_stream_input("ok"),
            None,
            None,
            None,
        )
        .await
        .expect("no-stream command");

        rpc.invoke_and_await(
            vec!["optional-streams".to_string()],
            raw_optional_streams_input(),
            None,
            None,
            None,
        )
        .await
        .expect("optional command without streams");
        rpc.invoke_and_await(
            vec!["optional-streams".to_string()],
            raw_optional_streams_input(),
            Some(raw_stdin(vec![b"stdin-only".to_vec()])),
            None,
            None,
        )
        .await
        .expect("optional command with stdin only");
        let (optional_target, optional_stdout) = tool_host::create_output().await;
        let optional = rpc.invoke_and_await(
            vec!["optional-streams".to_string()],
            raw_optional_streams_input(),
            Some(raw_stdin(vec![b"both".to_vec()])),
            Some(optional_target),
            None,
        );
        let (optional, optional_output) = (optional, read_all(optional_stdout)).join().await;
        optional.expect("optional command with both streams");
        assert_eq!(optional_output, b"both");

        let (rejected_target, mut rejected_stdout) = tool_host::create_output().await;
        let rejected = rpc
            .invoke_and_await(
                vec!["run".to_string()],
                raw_input("echo"),
                None,
                Some(rejected_target),
                None,
            )
            .await;
        assert!(matches!(rejected, Err(RpcError::ProtocolError(_))));
        assert!(matches!(
            rejected_stdout.next().await,
            Some(Err(ByteStreamFailure::Failed(_)))
        ));

        let (unused_target, mut unused_stdout) = tool_host::create_output().await;
        drop(unused_target);
        assert!(matches!(
            unused_stdout.next().await,
            Some(Err(ByteStreamFailure::Abandoned))
        ));

        vec![
            "large-collect".to_string(),
            "early-stdin-close".to_string(),
            "early-stdout-close".to_string(),
            "source-failure".to_string(),
            "no-stream".to_string(),
            "optional-streams".to_string(),
            "pre-dispatch-rejection".to_string(),
            "unused-stdout".to_string(),
        ]
    }

    async fn raw_modes_and_handles(&self) -> Vec<String> {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let path = ["run".to_string()];

        let (sync_stdout_target, sync_stdout) = tool_host::create_output().await;
        let sync_call = rpc.invoke_and_await(
            path.to_vec(),
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"sync".to_vec()])),
            Some(sync_stdout_target),
            None,
        );
        let (sync_result, sync_output) = (sync_call, read_all(sync_stdout)).join().await;
        sync_result.expect("raw invoke-and-await result");
        assert_eq!(sync_output, b"marker:sync");

        drop(
            rpc.start_stdout_drained(&path, raw_input("large"), Some(raw_stdin(Vec::new())))
                .await,
        );

        let (async_stdout_target, mut async_stdout) = tool_host::create_output().await;
        let async_result = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"async".to_vec()])),
            Some(async_stdout_target),
            None,
        );
        assert_eq!(raw_chunk(&mut async_stdout).await, b"marker:");
        raw_result(&async_result).await.expect("raw async result");
        assert_eq!(read_all(async_stdout).await, b"async");

        vec![
            "invoke-and-await".to_string(),
            "detached-native-call".to_string(),
            "spawned-native-call".to_string(),
        ]
    }

    async fn middleware_probe_modes(&self, value: String) -> Vec<String> {
        let rpc = ToolRpc::create("middleware-probe").expect("tool RPC creation failed");
        let path = ["apply".to_string()];
        let synchronous = rpc
            .invoke_and_await(
                path.to_vec(),
                raw_middleware_probe_input(&format!("sync-{value}")),
                None,
                None,
                None,
            )
            .await
            .expect("synchronous middleware probe");
        let detached = rpc.start_nested(
            &path,
            raw_middleware_probe_input(&format!("fire-{value}")),
            None,
            None,
            None,
        );
        detached.started().await;
        spawn_local(async move {
            detached.observe().await.expect("detached middleware probe");
        });
        let asynchronous = rpc.start_nested(
            &path,
            raw_middleware_probe_input(&format!("async-{value}")),
            None,
            None,
            None,
        );
        let asynchronous = raw_result(&asynchronous)
            .await
            .expect("asynchronous middleware probe");

        vec![
            decode_middleware_probe_result(synchronous),
            "detached-native-call-started".to_string(),
            String::from_value(
                golem_rust::decode_typed_schema_value(
                    asynchronous
                        .result
                        .as_ref()
                        .expect("middleware probe result"),
                )
                .expect("decode middleware probe result")
                .value(),
            )
            .expect("middleware probe result is a string"),
        ]
    }

    async fn nested_trap_probe(&self, value: String) -> String {
        let result = ToolRpc::create("middleware-probe")
            .expect("tool RPC creation failed")
            .invoke_and_await(
                vec!["apply".to_string()],
                raw_middleware_probe_input(&value),
                None,
                None,
                None,
            )
            .await;
        if value == "parent-trap" {
            let failure = result.expect_err("middleware must trap");
            let RpcError::RemoteInternalError(_) = failure else {
                panic!("expected remote internal error, got {failure:?}");
            };
            "parent-trap-handled".to_string()
        } else if value.starts_with("cascade(") {
            let failure = result.expect_err("middleware forwards the child failure");
            let RpcError::RemoteToolError(WireToolError::InvalidResult(details)) = failure else {
                panic!("expected forwarded middleware error, got {failure:?}");
            };
            details
        } else {
            decode_middleware_probe_result(result.expect("middleware handles child trap"))
        }
    }

    async fn middleware_probe_once(&self, value: String) -> String {
        let result = ToolRpc::create("middleware-probe")
            .expect("tool RPC creation failed")
            .invoke_and_await(
                vec!["apply".to_string()],
                raw_middleware_probe_input(&value),
                None,
                None,
                None,
            )
            .await
            .expect("single synchronous middleware probe");
        decode_middleware_probe_result(result)
    }

    async fn dynamic_mcp_probe(&self, value: String) -> String {
        let result = ToolRpc::create("middleware-probe")
            .expect("tool RPC creation failed")
            .invoke_and_await(
                Vec::new(),
                raw_middleware_probe_input(&value),
                None,
                None,
                None,
            )
            .await
            .expect("invoke dynamic MCP tool through universal middleware");
        decode_dynamic_mcp_result(result)
    }

    async fn dynamic_mcp_chain_probe(&self, value: String) -> Vec<String> {
        let (stdout_target, stdout) = tool_host::create_output().await;
        let rpc = ToolRpc::create("middleware-probe").expect("tool RPC creation failed");
        let result = rpc.invoke_and_await(
            Vec::new(),
            raw_middleware_probe_input(&value),
            None,
            Some(stdout_target),
            None,
        );
        let (result, stdout) = (result, read_all(stdout)).join().await;
        vec![
            decode_dynamic_mcp_result(result.expect("invoke dynamic MCP middleware chain")),
            String::from_utf8(stdout).expect("MCP stdout is UTF-8"),
        ]
    }

    async fn dynamic_mcp_stdout_probe(&self, value: String) -> String {
        let (stdout_target, stdout) = tool_host::create_output().await;
        let rpc = ToolRpc::create("middleware-probe").expect("tool RPC creation failed");
        let result = rpc.invoke_and_await(
            Vec::new(),
            raw_middleware_probe_input(&value),
            None,
            Some(stdout_target),
            None,
        );
        let (result, stdout) = (result, read_all(stdout)).join().await;
        result.expect("invoke dynamic MCP middleware stdout probe");
        String::from_utf8(stdout).expect("MCP stdout is UTF-8")
    }

    async fn clock_races_through_tool_entity(&self) -> Vec<String> {
        let client = ClockRaceClient::new();
        let first = client
            .race_p3_sleeps(vec![2, 60])
            .await
            .expect("race two P3 clocks");
        let second = client
            .race_p3_sleeps(vec![2, 60, 600])
            .await
            .expect("race three P3 clocks");
        let promise = client
            .race_promise_and_p3_sleep(2)
            .await
            .expect("race pending promise and P3 clock");
        let polling = client
            .polling_loop_vs_watchdog()
            .await
            .expect("polling loop beats long watchdog");
        let follow_up = client.follow_up().await.expect("clock race follow-up");
        vec![
            first.to_string(),
            second.to_string(),
            promise,
            polling,
            follow_up,
        ]
    }

    async fn long_clock_through_tool_entity(&self) -> Vec<String> {
        let client = ClockRaceClient::new();
        let timer = client
            .race_p3_sleeps(vec![20])
            .await
            .expect("await long P3 clock");
        let follow_up = client.follow_up().await.expect("clock follow-up");
        vec![timer.to_string(), follow_up]
    }

    async fn overlapping_incomplete_calls(&self, http_port: u16, peer: String) {
        let rpc = async move {
            ToolStreamingCallerClient::upsert(peer)
                .await
                .wait_long()
                .await;
        };
        let http = silent_http_get(http_port);
        let body = async {
            ClockRaceClient::new()
                .race_p3_sleeps(vec![600])
                .await
                .expect("await the long tool clock");
        };
        // The body starts first, so its entity call starts before the HTTP send waits.
        let ((), (), ()) = (body, rpc, http).join().await;
    }

    async fn wait_long(&self) {
        golem_rust::wasip3::clocks::monotonic_clock::wait_for(600 * 1_000_000_000).await;
    }

    async fn trap_after_dropped_http_send(&self, http_port: u16) {
        use golem_rust::wasip3::http::{client, types};
        use golem_rust::wasip3::{clocks::monotonic_clock, wit_future};

        let tool = ClockRaceClient::new();
        let mut tool_call = std::pin::pin!(tool.race_p3_sleeps(vec![3]));
        let (trailers, trailers_reader) = wit_future::new(|| Ok(None));
        let (request, transmission) =
            types::Request::new(types::Fields::new(), None, trailers_reader, None);
        drop(trailers);
        request
            .set_scheme(Some(&types::Scheme::Http))
            .expect("set the scheme");
        request
            .set_authority(Some(&format!("127.0.0.1:{http_port}")))
            .expect("set the authority");
        request
            .set_path_with_query(Some("/"))
            .expect("set the path");
        let mut transmission = std::pin::pin!(async move { transmission.await });
        let send = async {
            let _ = client::send(request).await;
            panic!("the send returned before its drop");
        };
        let transmitted = async {
            let _ = transmission.as_mut().await;
            panic!("the transmission resolved before the drop of the send");
        };
        let tool_result = async {
            let _ = tool_call.as_mut().await;
            panic!("the tool returned before the drop of the send");
        };
        let cancel = monotonic_clock::wait_for(500_000_000);
        (tool_result, send, transmitted, cancel).race().await;
        panic!("trap after the dropped send");
    }

    async fn local_clocks_then_tool_clocks(&self, local_reads: u32, tool_calls: u32) -> u32 {
        for _ in 0..local_reads {
            let _ = golem_rust::wasip3::clocks::system_clock::now();
        }
        let client = ClockRaceClient::new();
        let mut completed = 0;
        for _ in 0..tool_calls {
            client
                .read_clocks()
                .await
                .expect("read clocks in tool body");
            completed += 1;
        }
        completed
    }

    async fn aggregate_clocks_through_tool_entities(&self) -> Vec<String> {
        #[derive(IntoSchema)]
        struct Input {
            secs: Vec<u64>,
        }
        let rpc = ToolRpc::create("clock-race").expect("clock tool RPC creation");
        let start = |secs| {
            let input = Input { secs: vec![secs] }
                .into_typed_schema_value()
                .expect("encode clock input");
            rpc.start_nested(
                &vec!["race-p3-sleeps".to_string()],
                golem_rust::encode_typed_schema_value(&input).expect("encode clock wire input"),
                None,
                None,
                None,
            )
        };
        let long = start(20);
        let short = start(2);
        let (long, short) = (raw_result(&long), raw_result(&short)).join().await;
        let results = [long, short];
        let mut evidence: Vec<String> = results
            .into_iter()
            .map(|result| {
                let result = result.expect("aggregate clock result");
                let value = golem_rust::decode_typed_schema_value(
                    result.result.as_ref().expect("clock result"),
                )
                .expect("decode clock result");
                u64::from_value(value.value())
                    .expect("clock result is u64")
                    .to_string()
            })
            .collect();
        evidence.push(
            ClockRaceClient::new()
                .follow_up()
                .await
                .expect("clock follow-up"),
        );
        evidence
    }

    async fn filesystem_tool_roundtrip(&self) -> Vec<String> {
        let root = "workspace/guest-filesystem-tools".to_string();
        let path = format!("{root}/notes.txt");
        let write: RawWriteFileResult = invoke_filesystem_tool(
            "write-file".to_string(),
            raw_filesystem_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String(path.clone()),
                ),
                (
                    "content",
                    SchemaType::string(),
                    SchemaValue::String("one\r\ntwo\nthree".to_string()),
                ),
                (
                    "create-parent-directories",
                    SchemaType::bool(),
                    SchemaValue::Bool(true),
                ),
            ]),
        )
        .await;
        let read: RawReadFileResult = invoke_filesystem_tool(
            "read-file".to_string(),
            golem_rust::encode_typed_schema_value(
                &RawReadFileInput {
                    path: path.clone(),
                    start_line: Some(2),
                    end_line: None,
                    cursor: None,
                }
                .into_typed_schema_value()
                .expect("encode read-file input"),
            )
            .expect("encode read-file wire input"),
        )
        .await;
        let edit: RawEditFileResult = invoke_filesystem_tool(
            "edit-file".to_string(),
            raw_filesystem_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String(path.clone()),
                ),
                (
                    "old-text",
                    SchemaType::string(),
                    SchemaValue::String("two\n".to_string()),
                ),
                (
                    "new-text",
                    SchemaType::string(),
                    SchemaValue::String("TWO\r\n".to_string()),
                ),
            ]),
        )
        .await;
        write_filesystem_file(format!("{root}/second.txt"), "TWO second".to_string()).await;
        write_filesystem_file(
            format!("{root}/nested/hidden.txt"),
            "TWO hidden".to_string(),
        )
        .await;
        write_filesystem_file(format!("{root}/ignored.log"), "TWO ignored".to_string()).await;
        write_filesystem_file(format!("{root}/long.txt"), "x".repeat(64 * 1024 + 1)).await;

        let mut ls_cursor = None;
        let mut ls_entries = Vec::new();
        let mut ls_pages = 0;
        loop {
            let ls: RawLsResult = invoke_filesystem_tool(
                "ls".to_string(),
                golem_rust::encode_typed_schema_value(
                    &RawLsInput {
                        path: root.clone(),
                        max_depth: Some(2),
                        glob: Some("**/*.txt".to_string()),
                        limit: Some(1),
                        cursor: ls_cursor,
                    }
                    .into_typed_schema_value()
                    .expect("encode ls input"),
                )
                .expect("encode ls wire input"),
            )
            .await;
            ls_pages += 1;
            assert!(
                ls.diagnostics.is_empty(),
                "ls diagnostics: {}",
                format_diagnostics(&ls.diagnostics)
            );
            ls_entries.extend(ls.entries);
            ls_cursor = ls.next_cursor;
            if ls_cursor.is_none() {
                break;
            }
            assert!(ls_pages < 10, "ls pagination did not converge");
        }
        assert!(ls_pages > 1, "ls did not return a continuation cursor");
        let listed_paths = ls_entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            listed_paths,
            [
                format!("{root}/long.txt"),
                format!("{root}/nested/hidden.txt"),
                path.clone(),
                format!("{root}/second.txt"),
            ]
        );
        let notes_size = ls_entries
            .iter()
            .find_map(|entry| {
                if entry.path == path {
                    match entry.kind {
                        RawEntryKind::File(size) => Some(size),
                        RawEntryKind::Directory => panic!("ls returned notes.txt as a directory"),
                        RawEntryKind::Symlink => panic!("ls returned notes.txt as a symlink"),
                        RawEntryKind::Other => {
                            panic!("ls returned notes.txt as an unsupported entry")
                        }
                    }
                } else {
                    None
                }
            })
            .expect("ls returned notes.txt");

        let mut grep_cursor = None;
        let mut grep_matches = Vec::new();
        let mut grep_diagnostics = Vec::new();
        let mut grep_pages = 0;
        loop {
            let grep: RawGrepResult = invoke_filesystem_tool(
                "grep".to_string(),
                golem_rust::encode_typed_schema_value(
                    &RawGrepInput {
                        path: root.clone(),
                        pattern: "T.O".to_string(),
                        mode: Some(RawSearchMode::Regex),
                        case_insensitive: false,
                        max_depth: Some(2),
                        include_globs: vec!["**/*.txt".to_string()],
                        exclude_globs: vec!["nested".to_string()],
                        limit: Some(1),
                        cursor: grep_cursor,
                    }
                    .into_typed_schema_value()
                    .expect("encode grep input"),
                )
                .expect("encode grep wire input"),
            )
            .await;
            grep_pages += 1;
            grep_matches.extend(grep.matches);
            grep_diagnostics.extend(grep.diagnostics);
            grep_cursor = grep.next_cursor;
            if grep_cursor.is_none() {
                break;
            }
            assert!(grep_pages < 10, "grep pagination did not converge");
        }
        assert!(grep_pages > 1, "grep did not return a continuation cursor");
        assert_eq!(grep_matches.len(), 2);
        assert_eq!(grep_matches[0].path, path);
        assert_eq!(grep_matches[0].line, 2);
        assert_eq!(grep_matches[0].text, "TWO");
        assert!(!grep_matches[0].text_truncated);
        assert_eq!(grep_matches[1].path, format!("{root}/second.txt"));
        assert_eq!(grep_matches[1].line, 1);
        assert_eq!(grep_matches[1].text, "TWO second");
        assert!(!grep_matches[1].text_truncated);
        assert_eq!(grep_diagnostics.len(), 1);
        assert!(matches!(
            grep_diagnostics[0].kind,
            RawDiagnosticKind::LineTooLong
        ));
        assert_eq!(grep_diagnostics[0].path, format!("{root}/long.txt"));

        vec![
            match write.disposition {
                RawWriteDisposition::Created => "created",
                RawWriteDisposition::Replaced => "replaced",
            }
            .to_string(),
            write.bytes_written.to_string(),
            read.content,
            read.start_line.unwrap_or_default().to_string(),
            read.end_line.unwrap_or_default().to_string(),
            read.next_cursor
                .map(|cursor| format!("{}:{}", cursor.byte_offset, cursor.line))
                .unwrap_or_else(|| "none".to_string()),
            edit.replacements.to_string(),
            edit.bytes_before.to_string(),
            edit.bytes_after.to_string(),
            format!("{}:file:{notes_size}:pages={ls_pages}", path),
            format!(
                "{}:{}:{}:matches={}:diagnostics={}:pages={grep_pages}",
                grep_matches[0].path,
                grep_matches[0].line,
                grep_matches[0].text,
                grep_matches.len(),
                grep_diagnostics.len(),
            ),
        ]
    }

    async fn builtin_cli(&self, tool: String, cwd: String, args: Vec<String>) -> CliToolEvidence {
        let rpc = ToolRpc::create(&tool).expect("built-in CLI tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let (stderr_target, stderr) = tool_host::create_output().await;
        let invoke = rpc.invoke_and_await(
            Vec::new(),
            raw_cli_input(&tool, cwd, args),
            None,
            Some(stdout_target),
            Some(stderr_target),
        );
        let (result, stdout, stderr) = (invoke, read_output(stdout), read_output(stderr))
            .join()
            .await;
        let result = result.unwrap_or_else(|error| {
            panic!(
                "invoke built-in CLI tool '{tool}': {error:?}; stdout={stdout:?}; stderr={stderr:?}"
            )
        });
        let stdout = stdout.unwrap_or_else(|error| panic!("read '{tool}' stdout: {error}"));
        let stderr = stderr.unwrap_or_else(|error| panic!("read '{tool}' stderr: {error}"));
        let value = decode_typed_schema_value_owned(
            result
                .result
                .unwrap_or_else(|| panic!("built-in CLI tool '{tool}' returned no result")),
        )
        .unwrap_or_else(|error| panic!("decode built-in CLI tool '{tool}' result: {error}"));
        let exit_code = golem_rust::tool::ProcessExitStatus::from_value(value.value())
            .unwrap_or_else(|error| panic!("convert built-in CLI tool '{tool}' result: {error}"))
            .exit_code
            .into();
        CliToolEvidence {
            exit_code,
            stdout,
            stderr,
        }
    }

    async fn cancel_git_clone(
        &self,
        cwd: String,
        repository: String,
        directory: String,
        gate: golem_rust::PromiseId,
    ) -> bool {
        let tool = golem_rust::agentic::get_tool_type("git")
            .await
            .expect("discover Git tool");
        let definition = tool.definition();
        let command_path = vec!["clone".to_string()];
        let index = definition
            .command_index_by_path(&command_path)
            .expect("Git clone command");
        let model = definition
            .canonical_input_model(index)
            .expect("Git clone input model");
        let fields = model
            .fields
            .iter()
            .map(|field| match field.name.as_str() {
                "cwd" => SchemaValue::String("/".to_string()),
                "working-directory" => SchemaValue::List {
                    elements: vec![SchemaValue::String(cwd.clone())],
                },
                "repository" => SchemaValue::String(repository.clone()),
                "directory" => SchemaValue::Option {
                    inner: Some(Box::new(SchemaValue::String(directory.clone()))),
                },
                "origin" | "branch" | "depth" | "authentication" => {
                    SchemaValue::Option { inner: None }
                }
                "single-branch" | "no-single-branch" | "no-checkout" | "tags" | "no-tags" => {
                    SchemaValue::Bool(false)
                }
                name => panic!("unexpected Git clone field {name}"),
            })
            .collect();
        let input = golem_rust::encode_typed_schema_value(&TypedSchemaValue::new(
            model.record_schema,
            SchemaValue::Record { fields },
        ))
        .expect("encode Git clone input");
        let rpc = ToolRpc::create("git").expect("Git tool RPC creation");
        let invocation = rpc.start_nested(&command_path, input, None, None, None);
        let cancel = async {
            golem_rust::await_promise(&gate).await;
            invocation.cancel();
        };
        let (result, ()) = (raw_result(&invocation), cancel).join().await;
        matches!(
            result.as_ref().map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        )
    }

    async fn cancel_run_then_receive(&self, mode: String, websocket_url: String) -> String {
        cancel_run_then_receive(mode, websocket_url).await
    }

    async fn cancel_principal_after_checkpoint(&self) -> bool {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (target, stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input("principal"),
            Some(closed_raw_stdin()),
            Some(target),
            None,
        );
        spawn_local(async move {
            let _ = read_all(stdout).await;
        });
        invocation.started().await;
        wait_at_promise_checkpoint("observer-before-cancel").await;
        invocation.cancel();
        let result = raw_result(&invocation).await;
        let cancelled = matches!(
            result.as_ref().map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        );
        assert!(
            cancelled || result.is_ok(),
            "unexpected tool result: {result:?}"
        );
        wait_at_promise_checkpoint("observer-after-cancel").await;
        cancelled
    }

    async fn filesystem_policy_write_read(
        &self,
        path: String,
        content: String,
    ) -> Result<Vec<String>, String> {
        let write: RawWriteFileResult = try_invoke_filesystem_tool(
            "write-file".to_string(),
            raw_filesystem_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String(path.clone()),
                ),
                (
                    "content",
                    SchemaType::string(),
                    SchemaValue::String(content.clone()),
                ),
                (
                    "create-parent-directories",
                    SchemaType::bool(),
                    SchemaValue::Bool(true),
                ),
            ]),
        )
        .await?;
        let read: RawReadFileResult = try_invoke_filesystem_tool(
            "read-file".to_string(),
            golem_rust::encode_typed_schema_value(
                &RawReadFileInput {
                    path,
                    start_line: None,
                    end_line: None,
                    cursor: None,
                }
                .into_typed_schema_value()
                .map_err(|error| format!("{error:?}"))?,
            )
            .map_err(|error| format!("{error:?}"))?,
        )
        .await?;

        Ok(vec![
            match write.disposition {
                RawWriteDisposition::Created => "created",
                RawWriteDisposition::Replaced => "replaced",
            }
            .to_string(),
            write.bytes_written.to_string(),
            read.content,
            read.start_line
                .map_or_else(|| "none".to_string(), |line| line.to_string()),
            read.end_line
                .map_or_else(|| "none".to_string(), |line| line.to_string()),
            read.next_cursor.map_or_else(
                || "none".to_string(),
                |cursor| format!("{}:{}", cursor.byte_offset, cursor.line),
            ),
        ])
    }

    async fn filesystem_policy_read(&self, path: String) -> Result<String, String> {
        let read: RawReadFileResult = try_invoke_filesystem_tool(
            "read-file".to_string(),
            golem_rust::encode_typed_schema_value(
                &RawReadFileInput {
                    path,
                    start_line: None,
                    end_line: None,
                    cursor: None,
                }
                .into_typed_schema_value()
                .map_err(|error| format!("{error:?}"))?,
            )
            .map_err(|error| format!("{error:?}"))?,
        )
        .await?;
        Ok(read.content)
    }

    async fn consume_typed_output(&self, decorated: bool, tag: String) -> Vec<TypedOutputEvidence> {
        if !decorated {
            let mut source = TypedOutputStreamClient::new()
                .produce(tag)
                .await
                .expect("invoke direct typed output tool");
            let first = source
                .next()
                .await
                .expect("read direct typed output")
                .expect("typed output has a first item");
            if std::env::var("CALLER_PROMISE_CHECKPOINT_PORT").is_ok() {
                wait_at_promise_checkpoint("caller-consumed-first-typed-output").await;
            } else {
                wait_at_crash_checkpoint("caller-consumed-first-typed-output").await;
            }
            let mut items = vec![TypedOutputEvidence {
                label: first.label,
                ordinal: first.ordinal,
            }];
            while let Some(item) = source.next().await {
                let item = item.expect("read direct typed output");
                items.push(TypedOutputEvidence {
                    label: item.label,
                    ordinal: item.ordinal,
                });
            }
            return items;
        }
        let mut output = {
            let result = ToolRpc::create("typed-output-stream")
                .expect("tool RPC creation failed")
                .invoke_and_await(
                    vec!["produce".to_string()],
                    raw_typed_output_input(tag),
                    None,
                    None,
                    None,
                )
                .await
                .expect("invoke decorated typed output tool");
            let value = decode_typed_schema_value_owned(
                result.result.expect("decorated typed output has a result"),
            )
            .expect("decode decorated typed output result");
            AgentStream::<TypedOutputEvidence>::from_value(value.value())
                .expect("decorated result is a projected typed stream")
        };
        let first = output
            .next()
            .await
            .expect("read first typed output")
            .expect("typed output has a first item");
        if std::env::var("CALLER_PROMISE_CHECKPOINT_PORT").is_ok() {
            wait_at_promise_checkpoint("caller-consumed-first-typed-output").await;
        } else {
            wait_at_crash_checkpoint("caller-consumed-first-typed-output").await;
        }
        let mut items = vec![first];
        items.extend(
            output
                .collect()
                .await
                .expect("collect remaining typed output"),
        );
        items
    }

    async fn produce_typed_input(&self, decorated: bool) -> Vec<TypedInputEvidence> {
        let input = if decorated {
            RawTypedInput {
                input: gated_typed_input([
                    TypedInputItem {
                        label: "jade-first".to_string(),
                        ordinal: 83,
                        caller_extra: 8_191,
                    },
                    TypedInputItem {
                        label: "jade-second".to_string(),
                        ordinal: 131,
                        caller_extra: 13_123,
                    },
                    TypedInputItem {
                        label: "jade-third".to_string(),
                        ordinal: 197,
                        caller_extra: 19_739,
                    },
                ]),
            }
            .into_typed_schema_value()
        } else {
            RawDirectTypedInput {
                input: gated_typed_input([
                    TypedInputEvidence {
                        label: "amber-first".to_string(),
                        ordinal: 17,
                    },
                    TypedInputEvidence {
                        label: "amber-second".to_string(),
                        ordinal: 43,
                    },
                    TypedInputEvidence {
                        label: "amber-third".to_string(),
                        ordinal: 71,
                    },
                ]),
            }
            .into_typed_schema_value()
        }
        .expect("encode raw typed input");
        let input = golem_rust::encode_typed_schema_value_async(&input)
            .await
            .expect("encode raw typed input wire value");
        let result = ToolRpc::create("typed-input-stream")
            .expect("tool RPC creation failed")
            .invoke_and_await(vec!["consume".to_string()], input, None, None, None)
            .await
            .expect("invoke typed input tool");
        let value = decode_typed_schema_value_owned(
            result.result.expect("typed input tool returns evidence"),
        )
        .expect("decode typed input evidence");
        Vec::<TypedInputEvidence>::from_value(value.value()).expect("typed input evidence shape")
    }

    async fn reject_typed_input(&self, missing_tool: bool) -> bool {
        let (mut writer, input) = AgentStream::new();
        let input = RawDirectTypedInput { input }
            .into_typed_schema_value()
            .expect("encode rejected typed input");
        let input = golem_rust::encode_typed_schema_value_async(&input)
            .await
            .expect("encode rejected typed input wire value");
        let (tool, command) = if missing_tool {
            ("missing-typed-input", "consume")
        } else {
            ("typed-input-stream", "missing-command")
        };
        let result = ToolRpc::create(tool)
            .expect("create rejected tool RPC")
            .invoke_and_await(vec![command.to_string()], input, None, None, None)
            .await;
        assert!(result.is_err(), "invalid tool call must be rejected");
        writer
            .write_one(TypedInputEvidence {
                label: "rejected-input".to_string(),
                ordinal: 89,
            })
            .await
            .is_err()
    }

    async fn cancel_typed_input(&self) -> bool {
        let (mut writer, input) = AgentStream::new();
        spawn_local(async move {
            writer
                .write_one(TypedInputEvidence {
                    label: "cancelled-input".to_string(),
                    ordinal: 37,
                })
                .await
                .unwrap();
            writer.close().await.unwrap();
        });
        let input = RawDirectTypedInput { input }
            .into_typed_schema_value()
            .unwrap();
        let input = golem_rust::encode_typed_schema_value_async(&input)
            .await
            .unwrap();
        let rpc = ToolRpc::create("typed-input-stream").unwrap();
        let result = rpc.start_nested(&["consume".to_string()], input, None, None, None);
        wait_at_promise_checkpoint("typed-input-before-cancel").await;
        result.cancel();
        matches!(
            raw_result(&result)
                .await
                .as_ref()
                .map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        )
    }

    async fn native_veto_gate(&self) -> golem_rust::PromiseId {
        golem_rust::create_promise().await
    }

    async fn sqlite_scenario(&self, scenario: String) -> Vec<String> {
        sqlite_scenario(&scenario).await
    }

    async fn native_veto_with_long_clock(&self, gate: golem_rust::PromiseId) -> Vec<String> {
        let rpc = ToolRpc::create("native-streaming").expect("native tool RPC creation");
        let native = rpc.start_nested(
            &["run".to_string()],
            raw_input("wait-cancel"),
            None,
            None,
            None,
        );
        let cancel = async {
            golem_rust::await_promise(&gate).await;
            native.cancel();
        };
        let timer = async {
            ClockRaceClient::new()
                .race_p3_sleeps(vec![20])
                .await
                .expect("long sibling clock")
        };
        // Poll the result throughout the gate wait, not only after cancellation.
        let (result, (), timer) = (raw_result(&native), cancel, timer).join().await;
        assert!(
            matches!(
                result.as_ref().map_err(|error| error.as_ref()),
                Err(RpcError::Cancelled(_))
            ),
            "the caller that cancels its call gets the cancellation, not the handler's result"
        );
        vec![
            "cancelled".to_string(),
            timer.to_string(),
            ClockRaceClient::new()
                .follow_up()
                .await
                .expect("clock follow-up"),
        ]
    }

    async fn native_modes_stream_cancel_overlap(&self) -> Vec<String> {
        let rpc = ToolRpc::create("native-streaming").expect("tool RPC creation failed");
        let path = ["run".to_string()];

        let (sync_target, sync_stdout) = tool_host::create_output().await;
        let (sync_stderr_target, sync_stderr) = tool_host::create_output().await;
        let sync = rpc.invoke_and_await(
            path.to_vec(),
            raw_input("echo"),
            Some(raw_stdin(vec![b"sync".to_vec()])),
            Some(sync_target),
            Some(sync_stderr_target),
        );
        let (sync, sync_output, sync_error) = (sync, read_all(sync_stdout), read_all(sync_stderr))
            .join()
            .await;
        sync.expect("native synchronous invocation");
        assert_eq!(sync_output, b"native:sync");
        assert_eq!(sync_error, b"diagnostic:echo");

        let (fire_target, fire_stdout) = tool_host::create_output().await;
        let (fire_stderr_target, fire_stderr) = tool_host::create_output().await;
        let fire = rpc.start_nested(
            &path,
            raw_input("fire"),
            Some(closed_raw_stdin()),
            Some(fire_target),
            Some(fire_stderr_target),
        );
        fire.started().await;
        spawn_local(async move {
            let (result, stdout, stderr) =
                (fire.observe(), read_all(fire_stdout), read_all(fire_stderr))
                    .join()
                    .await;
            result.expect("detached native invocation");
            assert_eq!(stdout, b"native:");
            assert_eq!(stderr, b"diagnostic:fire");
        });

        let (left_target, left_stdout) = tool_host::create_output().await;
        let (left_stderr_target, left_stderr) = tool_host::create_output().await;
        let (right_target, right_stdout) = tool_host::create_output().await;
        let (right_stderr_target, right_stderr) = tool_host::create_output().await;
        let left = rpc.start_nested(
            &path,
            raw_input("left"),
            Some(raw_stdin(vec![b"left".to_vec()])),
            Some(left_target),
            Some(left_stderr_target),
        );
        let right = rpc.start_nested(
            &path,
            raw_input("right"),
            Some(raw_stdin(vec![b"right".to_vec()])),
            Some(right_target),
            Some(right_stderr_target),
        );
        let (left_result, right_result, left_output, left_error, right_output, right_error) = (
            raw_result(&left),
            raw_result(&right),
            read_all(left_stdout),
            read_all(left_stderr),
            read_all(right_stdout),
            read_all(right_stderr),
        )
            .join()
            .await;
        left_result.expect("left overlapping native invocation");
        right_result.expect("right overlapping native invocation");
        assert_eq!(left_output, b"native:left");
        assert_eq!(right_output, b"native:right");
        assert_eq!(left_error, b"diagnostic:left");
        assert_eq!(right_error, b"diagnostic:right");

        let (cancel_target, mut cancel_stdout) = tool_host::create_output().await;
        let (cancel_stderr_target, mut cancel_stderr) = tool_host::create_output().await;
        let cancelled = rpc.start_nested(
            &path,
            raw_input("wait-cancel"),
            Some(closed_raw_stdin()),
            Some(cancel_target),
            Some(cancel_stderr_target),
        );
        assert_eq!(raw_chunk(&mut cancel_stdout).await, b"native:started");
        assert_eq!(raw_chunk(&mut cancel_stderr).await, b"diagnostic:started");
        cancelled.cancel();
        assert!(matches!(
            raw_result(&cancelled)
                .await
                .as_ref()
                .map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        ));

        let (counter_target, counter_stdout) = tool_host::create_output().await;
        rpc.invoke_and_await(
            path.to_vec(),
            raw_input("wait-counter:5"),
            Some(closed_raw_stdin()),
            Some(counter_target),
            None,
        )
        .await
        .expect("read native effect counter");
        let count = String::from_utf8(read_all(counter_stdout).await).unwrap();

        ToolRpc::create("native-durable-helper")
            .expect("tool RPC creation failed")
            .invoke_and_await(
                vec!["touch".to_string()],
                raw_optional_streams_input(),
                None,
                None,
                None,
            )
            .await
            .expect("macro-generated native helper invocation");

        vec![
            "sync".to_string(),
            "fire-and-forget".to_string(),
            "async".to_string(),
            "stream".to_string(),
            "cancel".to_string(),
            "overlap".to_string(),
            count,
        ]
    }

    async fn native_effect_count(&self) -> String {
        let rpc = ToolRpc::create("native-streaming").expect("tool RPC creation failed");
        let (target, stdout) = tool_host::create_output().await;
        rpc.invoke_and_await(
            vec!["run".to_string()],
            raw_input("read-counter"),
            Some(closed_raw_stdin()),
            Some(target),
            None,
        )
        .await
        .expect("read native effect counter");
        String::from_utf8(read_all(stdout).await).unwrap()
    }

    async fn native_config(&self, key: String) -> String {
        let rpc = ToolRpc::create("native-streaming").expect("tool RPC creation failed");
        let (target, stdout) = tool_host::create_output().await;
        rpc.invoke_and_await(
            vec!["run".to_string()],
            raw_input(&format!("config:{key}")),
            Some(closed_raw_stdin()),
            Some(target),
            None,
        )
        .await
        .expect("invoke native config probe");
        String::from_utf8(read_all(stdout).await).unwrap()
    }

    async fn native_replay_upgrade_rejection(&self) -> Vec<String> {
        let rpc = ToolRpc::create("native-streaming").expect("native tool RPC");
        let (stdout_target, mut stdout) = tool_host::create_output().await;
        let (stderr_target, mut stderr) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("upgrade-pressure"),
            None,
            Some(stdout_target),
            Some(stderr_target),
        );
        assert!(matches!(
            raw_result(&result)
                .await
                .as_ref()
                .map_err(|error| error.as_ref()),
            Err(RpcError::ResourceExhausted(_))
        ));
        for output in [&mut stdout, &mut stderr] {
            assert!(matches!(
                output.next().await,
                Some(Err(ByteStreamFailure::ResourceExhausted))
            ));
            assert!(output.next().await.is_none());
        }
        vec![
            "resource-exhausted".to_string(),
            "stdout-resource-exhausted".to_string(),
            "stderr-resource-exhausted".to_string(),
        ]
    }

    async fn identical_stdin_wait_order(&self) -> Vec<String> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let (writer, _stdin, closed) = tool_host::create_stdin().await;
        let mut first = Box::pin(closed.wait());
        poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let mut second = Box::pin(closed.wait());
        poll_fn(|cx| {
            assert!(second.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        wait_at_promise_checkpoint("same-watcher-started").await;
        drop(first);
        writer.finish().await.unwrap();
        let second = second.await;
        assert!(matches!(second, tool_host::ByteStreamCloseCause::Finished));
        wait_at_promise_checkpoint("direct-stdin-waits-done").await;
        vec![format!("{second:?}")]
    }

    async fn identical_stdin_write_order(&self) -> Vec<String> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let (writer, _stdin, closed) = tool_host::create_stdin().await;
        let mut first = Box::pin(writer.write(vec![0xa7; 7]));
        poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        wait_at_promise_checkpoint("first-stdin-write-accepted").await;
        writer.write(vec![0xa7; 7]).await.unwrap();
        drop(first);
        wait_at_promise_checkpoint("direct-stdin-waits-done").await;
        writer.finish().await.unwrap();
        vec![format!("{:?}", closed.wait().await)]
    }

    async fn direct_stdin_write_order(&self) -> Vec<String> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let (first_writer, _first_stdin, first_closed) = tool_host::create_stdin().await;
        let (second_writer, _second_stdin, second_closed) = tool_host::create_stdin().await;
        let mut first_write = Box::pin(first_writer.write(vec![0x13; 11]));
        poll_fn(|cx| {
            assert!(first_write.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        wait_at_promise_checkpoint("first-stdin-write-accepted").await;
        second_writer.write(vec![0xa7; 19]).await.unwrap();
        second_writer
            .fail(ByteStreamFailure::Failed("second".to_string()))
            .await
            .unwrap();
        wait_at_promise_checkpoint("second-stdin-write-done").await;
        first_write.await.unwrap();
        first_writer.finish().await.unwrap();
        let first = first_closed.wait().await;
        let second = second_closed.wait().await;
        wait_at_promise_checkpoint("direct-stdin-waits-done").await;
        vec![format!("{first:?}"), format!("{second:?}")]
    }

    async fn direct_stdin_wait_order(&self) -> Vec<String> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let (first_writer, _first_stdin, first_closed) = tool_host::create_stdin().await;
        let (second_writer, _second_stdin, second_closed) = tool_host::create_stdin().await;
        second_writer
            .fail(ByteStreamFailure::Failed("second".to_string()))
            .await
            .unwrap();
        let mut first = Box::pin(first_closed.wait());
        poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let second = second_closed.wait().await;
        assert!(
            matches!(&second, tool_host::ByteStreamCloseCause::Failed(ByteStreamFailure::Failed(message)) if message == "stream producer failed")
        );
        first_writer.finish().await.unwrap();
        let first = first.await;
        assert!(matches!(first, tool_host::ByteStreamCloseCause::Finished));
        wait_at_promise_checkpoint("direct-stdin-waits-done").await;
        vec![format!("{first:?}"), format!("{second:?}")]
    }

    async fn fail_direct_stdin_without_tool(&self) {
        let (writer, _stdin, _closed) = tool_host::create_stdin().await;
        writer.write(vec![0x13, 0xa7, 0x42]).await.unwrap();
    }

    async fn drop_direct_stdin_write_and_spin(&self) {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (writer, stdin, _closed) = tool_host::create_stdin().await;
        let (target, _stdout) = tool_host::create_output().await;
        let _invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input("piped-unread-sink"),
            Some(stdin),
            Some(target),
            None,
        );
        let mut write = Box::pin(writer.write(vec![0x13, 0xa7, 0x42]));
        poll_fn(|cx| {
            assert!(write.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        wait_at_promise_checkpoint("direct-stdin-before-drop").await;
        drop(write);
        golem_rust::bindings::wasi::logging::logging::log(
            golem_rust::bindings::wasi::logging::logging::Level::Info,
            "stdin-receipt",
            "direct-stdin-write-dropped",
        );
        loop {
            std::hint::spin_loop();
        }
    }

    async fn recover_direct_stdin(&self) -> Vec<u8> {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (writer, stdin, closed) = tool_host::create_stdin().await;
        let (target, stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input("piped-unread-sink"),
            Some(stdin),
            Some(target),
            None,
        );
        for (byte, length) in [(0x13, 11), (0xa7, 19), (0x42, 34)] {
            writer.write(vec![byte; length]).await.expect("write stdin");
        }
        writer.finish().await.expect("finish stdin");
        writer.finish().await.expect("repeated finish stdin");
        assert!(matches!(
            writer.fail(ByteStreamFailure::Cancelled).await,
            Err(tool_host::StreamWriteError::Closed(
                tool_host::ByteStreamCloseCause::Finished
            ))
        ));
        assert!(matches!(
            closed.wait().await,
            tool_host::ByteStreamCloseCause::Finished
        ));
        wait_at_promise_checkpoint("direct-stdin-accepted").await;
        let output = read_all(stdout).await;
        raw_result(&invocation).await.expect("sink result");
        output
    }

    async fn drop_cancelled_fire_and_forget_stdin(&self) {
        let (writer, stdin, closed) = tool_host::create_stdin().await;
        // The tool body makes no asynchronous host call, so replay reaches the closed stdin and
        // the end of this method without running the body.
        let call = ToolRpc::create("streaming")
            .expect("tool RPC creation failed")
            .start_nested(
                &["read-input".to_string()],
                raw_no_stream_input("unread"),
                Some(stdin),
                None,
                None,
            );
        call.started().await;
        assert!(matches!(
            closed.wait().await,
            tool_host::ByteStreamCloseCause::ConsumerCancelled
        ));
        drop(writer);
        spawn_local(async move {
            call.observe().await.expect("unread stdin call succeeds");
        });
    }

    async fn abandon_stdin_and_wait_closed(&self) -> String {
        let (writer, stdin, closed) = tool_host::create_stdin().await;
        drop(writer);
        drop(stdin);
        format!("{:?}", closed.wait().await)
    }

    async fn retain_stdin_closed(&self) {
        let (writer, stdin, closed) = tool_host::create_stdin().await;
        drop(writer);
        drop(stdin);
        *self.retained_stdin_closed.borrow_mut() = Some(closed);
    }

    async fn wait_retained_stdin_closed(&self) -> String {
        let closed = self
            .retained_stdin_closed
            .borrow_mut()
            .take()
            .expect("retained closure watcher");
        let cause = closed.wait().await;
        *self.retained_stdin_closed.borrow_mut() = Some(closed);
        format!("{cause:?}")
    }

    fn drop_retained_stdin_closed(&self) {
        self.retained_stdin_closed.borrow_mut().take();
    }

    async fn recover_piped_unread_output(&self, chunk_size: u32, cancel_read: bool) -> Vec<u8> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (source_target, mut source_stdout) = tool_host::create_output().await;
        let source = rpc.start_nested(
            &["run".to_string()],
            raw_input(&format!("piped-unread-source:{chunk_size}")),
            Some(closed_raw_stdin()),
            Some(source_target),
            None,
        );
        if cancel_read {
            wait_at_promise_checkpoint("piped-before-cancel").await;
            let mut pending = Box::pin(source_stdout.read(Vec::with_capacity(1)));
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let (status, bytes) = pending.as_mut().cancel();
            assert_eq!(format!("{status:?}"), "Cancelled");
            assert!(bytes.is_empty());
        }
        let (sink_target, sink_stdout) = tool_host::create_output().await;
        let sink = rpc.start_nested(
            &["run".to_string()],
            raw_input("piped-unread-sink"),
            Some(pump_tool_stdin(source_stdout)),
            Some(sink_target),
            None,
        );
        let output = read_all(sink_stdout).await;
        raw_result(&source).await.expect("source result");
        raw_result(&sink).await.expect("sink result");
        output
    }

    async fn recover_accepted_unread_output(&self, cancel_write: bool) -> Vec<u8> {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (mut source, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (target, mut stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input(if cancel_write {
                "cancel-pending-write"
            } else {
                "accepted-unread"
            }),
            Some(pump_tool_stdin(stdin)),
            Some(target),
            None,
        );
        wait_at_promise_checkpoint("unread-before-cancel").await;
        if cancel_write {
            assert!(
                source
                    .write_all(vec![Ok(b"cancel".to_vec())])
                    .await
                    .is_empty()
            );
            wait_at_promise_checkpoint("unread-after-write-drop").await;
            panic!("failed output persistence must fail the owner");
        }
        invocation.cancel();
        assert!(matches!(
            raw_result(&invocation)
                .await
                .as_ref()
                .map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        ));
        wait_at_promise_checkpoint("unread-after-cancel").await;
        let mut output = Vec::new();
        loop {
            match stdout.next().await {
                Some(Ok(bytes)) => output.extend(bytes),
                Some(Err(ByteStreamFailure::Cancelled)) => break,
                other => panic!("expected accepted bytes followed by cancellation, got {other:?}"),
            }
        }
        assert_eq!(output, b"marker:");
        assert!(
            stdout.next().await.is_none(),
            "cancellation terminal must occur once"
        );
        drop(source);
        output
    }

    async fn retain_tool_output(
        &self,
        cancel_read: bool,
        cancel_ready: bool,
        cancel_positive: bool,
    ) -> Vec<u8> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        assert!(self.retained_output.borrow().is_none());
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (mut source, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (target, mut stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input("marker-echo"),
            Some(pump_tool_stdin(stdin)),
            Some(target),
            None,
        );
        assert_eq!(raw_chunk(&mut stdout).await, b"marker:");
        if cancel_read {
            for _ in 0..2 {
                let mut pending = Box::pin(stdout.read(Vec::with_capacity(1)));
                poll_fn(|cx| {
                    assert!(pending.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                let (status, bytes) = pending.as_mut().cancel();
                assert_eq!(format!("{status:?}"), "Cancelled");
                assert!(bytes.is_empty());
            }
        }
        assert!(
            source
                .write_all(vec![Ok(vec![0, 255, 19]), Ok(b"retained-tail".to_vec())])
                .await
                .is_empty()
        );
        drop(source);
        raw_result(&invocation)
            .await
            .expect("complete producer before retaining its output");
        let mut consumed = Vec::new();
        if cancel_ready || cancel_positive {
            let mut pending = Box::pin(stdout.read(Vec::with_capacity(1)));
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            if cancel_positive {
                wait_at_promise_checkpoint("retained-output-before-positive-cancel").await;
            }
            let (status, bytes) = pending.as_mut().cancel();
            if cancel_positive {
                assert_eq!(format!("{status:?}"), "Complete(1)");
                assert_eq!(bytes.len(), 1);
                consumed = bytes.into_iter().next().unwrap().expect("data chunk");
                assert_eq!(consumed, [0, 255, 19]);
            } else {
                assert_eq!(format!("{status:?}"), "Cancelled");
                assert!(bytes.is_empty());
            }
            drop(pending);
        }
        *self.retained_output.borrow_mut() = Some(stdout);
        consumed
    }

    async fn retain_failed_tool_output(&self) {
        assert!(self.retained_output.borrow().is_none());
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (target, mut stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input("stream-failure-success"),
            Some(raw_stdin(Vec::new())),
            Some(target),
            None,
        );
        let mut bytes = Vec::new();
        loop {
            match stdout.next().await {
                Some(Ok(chunk)) => bytes.extend(chunk),
                Some(Err(ByteStreamFailure::Failed(message))) => {
                    assert_eq!(message, "stream producer failed");
                    break;
                }
                other => panic!("expected provider failure, got {other:?}"),
            }
        }
        assert_eq!(bytes, b"marker:");
        raw_result(&invocation).await.expect("tool result succeeds");
        *self.retained_output.borrow_mut() = Some(stdout);
    }

    async fn consume_retained_tool_output(&self) -> Vec<u8> {
        let stdout = self
            .retained_output
            .borrow_mut()
            .take()
            .expect("output retained by an earlier invocation");
        read_all(stdout).await
    }

    async fn pipe_retained_tool_output(&self, cancel_read: bool) -> Vec<u8> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let mut source = self
            .retained_output
            .borrow_mut()
            .take()
            .expect("output retained by an earlier invocation");
        if cancel_read {
            let mut pending = Box::pin(source.read(Vec::with_capacity(1)));
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let (status, bytes) = pending.as_mut().cancel();
            assert_eq!(format!("{status:?}"), "Cancelled");
            assert!(bytes.is_empty());
        }
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (target, stdout) = tool_host::create_output().await;
        let invocation = rpc.start_nested(
            &["run".to_string()],
            raw_input("echo"),
            Some(pump_tool_stdin(source)),
            Some(target),
            None,
        );
        let bytes = read_all(stdout).await;
        raw_result(&invocation).await.expect("piped tool succeeds");
        bytes
    }

    async fn raw_handle_lifecycles(&self) -> Vec<String> {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let path = ["run".to_string()];

        let (left_target, mut left_stdout) = tool_host::create_output().await;
        let (right_target, mut right_stdout) = tool_host::create_output().await;
        let left = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"left".to_vec()])),
            Some(left_target),
            None,
        );
        let right = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"right".to_vec()])),
            Some(right_target),
            None,
        );
        assert_eq!(raw_chunk(&mut left_stdout).await, b"marker:");
        assert_eq!(raw_chunk(&mut right_stdout).await, b"marker:");
        let (first_observation, second_observation) =
            (raw_result(&right), raw_result(&right)).join().await;
        let first_observation = first_observation.expect("first right result observation");
        let second_observation = second_observation.expect("second right result observation");
        assert!(std::rc::Rc::ptr_eq(&first_observation, &second_observation));
        right.cancel();
        assert!(std::rc::Rc::ptr_eq(
            &first_observation,
            &raw_result(&right)
                .await
                .expect("completed terminal stays immutable"),
        ));
        raw_result(&left)
            .await
            .expect("left raw async result second");
        assert_eq!(read_all(left_stdout).await, b"left");
        assert_eq!(read_all(right_stdout).await, b"right");

        let (mut cancel_source, cancel_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (cancel_target, mut cancel_stdout) = tool_host::create_output().await;
        let cancelled = rpc.start_nested(
            &path,
            raw_input("cancelled-echo"),
            Some(pump_tool_stdin(cancel_stdin)),
            Some(cancel_target),
            None,
        );
        assert_eq!(raw_chunk(&mut cancel_stdout).await, b"marker:");
        cancelled.cancel();
        assert!(
            matches!(
                raw_result(&cancelled)
                    .await
                    .as_ref()
                    .map_err(|error| error.as_ref()),
                Err(RpcError::Cancelled(_))
            ),
            "explicit future cancellation must select cancelled"
        );
        assert!(matches!(
            cancel_stdout.next().await,
            Some(Err(ByteStreamFailure::Cancelled))
        ));
        write_until_closed(&mut cancel_source).await;

        let (detached_target, detached_stdout) = tool_host::create_output().await;
        let detached = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"detached".to_vec()])),
            Some(detached_target),
            None,
        );
        drop(detached);
        assert_eq!(read_all(detached_stdout).await, b"marker:detached");

        let (dropped_output_target, mut dropped_output) = tool_host::create_output().await;
        let dropped_output_result = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"ignored".to_vec()])),
            Some(dropped_output_target),
            None,
        );
        assert_eq!(raw_chunk(&mut dropped_output).await, b"marker:");
        drop(dropped_output);
        raw_result(&dropped_output_result)
            .await
            .map_err(|error| tool_protocol_error::<StreamingRunError>(format!("{error:?}")))
            .expect("dropping stdout reader must not cancel the result observer");

        let (mut resumed_source, resumed_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (resumed_target, mut resumed_stdout) = tool_host::create_output().await;
        let resumed_result = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(pump_tool_stdin(resumed_stdin)),
            Some(resumed_target),
            None,
        );
        assert_eq!(raw_chunk(&mut resumed_stdout).await, b"marker:");
        let mut pending_read = Box::pin(resumed_stdout.read(Vec::with_capacity(1)));
        poll_fn(|cx| match pending_read.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(result) => panic!("stdout read completed before cancellation: {result:?}"),
        })
        .await;
        let (cancelled, buffer) = pending_read.as_mut().cancel();
        assert_eq!(format!("{cancelled:?}"), "Cancelled");
        assert!(buffer.is_empty());
        drop(pending_read);
        assert!(
            resumed_source
                .write_all(vec![Ok(b"resumed".to_vec())])
                .await
                .is_empty()
        );
        drop(resumed_source);
        assert_eq!(read_all(resumed_stdout).await, b"resumed");
        raw_result(&resumed_result)
            .await
            .expect("result after resuming a cancelled stdout read");

        vec![
            "out-of-order-get".to_string(),
            "explicit-cancel".to_string(),
            "result-detach".to_string(),
            "stdout-detach".to_string(),
            "stdout-operation-resume".to_string(),
        ]
    }

    async fn raw_observer_detach_and_fire_open(&self) -> Vec<String> {
        enum SynchronousObserverRace {
            Result,
            Stdout(InputStream),
        }

        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let path = ["run".to_string()];
        let (mut fire_source, fire_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        drop(
            rpc.start_stdout_drained(
                &path,
                raw_input("marker-echo"),
                Some(pump_tool_stdin(fire_stdin)),
            )
            .await,
        );
        assert!(
            fire_source
                .write_all(vec![Ok(b"fire".to_vec())])
                .await
                .is_empty()
        );

        let (observer_target, mut observer_stdout) = tool_host::create_output().await;
        let synchronous_call = rpc.start_nested(
            &path,
            raw_input("marker-echo"),
            Some(raw_stdin(vec![b"observer-detached".to_vec()])),
            Some(observer_target),
            None,
        );
        let observer_outcome = (
            async {
                raw_result(&synchronous_call)
                    .await
                    .expect("synchronous observer result");
                SynchronousObserverRace::Result
            },
            async move {
                assert_eq!(raw_chunk(&mut observer_stdout).await, b"marker:");
                SynchronousObserverRace::Stdout(observer_stdout)
            },
        )
            .race()
            .await;
        let observer_stdout = match observer_outcome {
            SynchronousObserverRace::Result => {
                panic!("synchronous result completed before live stdout")
            }
            SynchronousObserverRace::Stdout(stdout) => stdout,
        };
        assert_eq!(read_all(observer_stdout).await, b"observer-detached");
        drop(fire_source);

        vec![
            "invoke-open-stdin".to_string(),
            "invoke-and-await-observer-detach".to_string(),
        ]
    }

    async fn stdout_drop_preserves_sibling(&self) -> Vec<String> {
        let mut blocked = StreamingClient::default()
            .run("backpressure".to_string(), input_stream(Vec::new()))
            .await
            .expect("start output-blocked tool");
        assert_eq!(
            first_chunk(&mut blocked).await.len(),
            4096,
            "backpressured output starts before its reader is dropped"
        );
        blocked
            .stdout
            .take()
            .expect("blocked tool has stdout")
            .close();

        let sibling = StreamingClient::default()
            .run(
                "marker-echo".to_string(),
                input_stream(vec![b"sibling".to_vec()]),
            )
            .await
            .expect("start sibling streaming tool")
            .collect()
            .await;
        sibling
            .result
            .expect("sibling result must remain independent");
        assert!(
            sibling.stderr.expect("collect sibling stderr").is_none(),
            "sibling tool has no stderr"
        );
        assert_eq!(
            sibling
                .stdout
                .expect("collect sibling stdout")
                .expect("sibling tool has stdout"),
            b"marker:sibling"
        );

        let blocked_result = blocked
            .result()
            .await
            .expect("dropping stdout must wake the blocked writer");
        assert!(blocked_result.output_closed);

        vec![
            "blocked-writer-woke".to_string(),
            "sibling-completed".to_string(),
        ]
    }

    async fn hold_open_stdin(&self, calls: u32) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let path = ["run".to_string()];
        let mut sources = Vec::new();
        let mut outputs = Vec::new();
        let mut results = Vec::new();
        for _ in 0..calls {
            let (source, stdin) =
                golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
            let (stdout_target, mut stdout) = tool_host::create_output().await;
            let result = rpc.start_nested(
                &path,
                raw_input("marker-echo"),
                Some(pump_tool_stdin(stdin)),
                Some(stdout_target),
                None,
            );
            assert_eq!(raw_chunk(&mut stdout).await, b"marker:");
            sources.push(source);
            outputs.push(stdout);
            results.push(result);
        }
        let _keep_sources_open = sources;
        let _keep_outputs_open = outputs;
        raw_result(&results[0])
            .await
            .expect("held streaming tool only completes after interruption");
    }

    async fn hold_unread_stdout(&self, calls: u32) {
        let mut invocations = Vec::new();
        for _ in 0..calls {
            invocations.push(
                StreamingClient::default()
                    .run("backpressure".to_string(), input_stream(Vec::new()))
                    .await
                    .expect("start backpressured streaming tool"),
            );
        }
        invocations[0]
            .result()
            .await
            .expect("backpressured streaming tool only completes after interruption");
    }

    async fn capable_stdout_before_result(&self, path: String, input: Vec<u8>) -> Vec<u8> {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let (stdout_target, mut stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run-capable".to_string()],
            raw_capable_input(&path),
            Some(raw_stdin(vec![input])),
            Some(stdout_target),
            None,
        );
        let item = stdout
            .next()
            .await
            .expect("capable stdout is live before the result is awaited")
            .expect("capable stdout chunk must succeed");
        raw_result(&result)
            .await
            .expect("capable result after its live stdout");
        item
    }

    async fn hold_synchronous_capable_input(&self, input: Vec<u8>) {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let mut expected_output = b"body-checkpoint".to_vec();
        expected_output.extend_from_slice(&input);
        let (mut source, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.invoke_and_await(
            vec!["run-capable".to_string()],
            raw_capable_input("hold-body:/sync-capable-input.bin"),
            Some(pump_tool_stdin(stdin)),
            Some(stdout_target),
            None,
        );
        let control = async move {
            assert!(source.write_all(vec![Ok(input)]).await.is_empty());
            wait_at_crash_checkpoint("sync-capable-input").await;
            drop(source);
            read_all(stdout).await
        };
        let (result, output) = (result, control).join().await;
        result.expect("synchronous capable result");
        assert_eq!(output, expected_output);
    }

    async fn hold_fire_and_forget_capable_input(&self, input: Vec<u8>) {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let (mut source, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        drop(
            rpc.start_stdout_drained(
                &["run-capable".to_string()],
                raw_capable_input("hold-body:/fire-capable-input.bin"),
                Some(pump_tool_stdin(stdin)),
            )
            .await,
        );
        assert!(source.write_all(vec![Ok(input)]).await.is_empty());
        wait_at_crash_checkpoint("fire-capable-input").await;
        drop(source);
        wait_at_crash_checkpoint("fire-capable-parent-open").await;
    }

    async fn cooperative_nested_cancellation(
        &self,
        context: InvocationContext,
        mode: String,
    ) -> (bool, Vec<u8>) {
        let rpc = ToolRpc::create("capable-streaming").expect("capable tool");
        let (writer, stdin, _closed) = tool_host::create_stdin().await;
        let (target, stdout) = tool_host::create_output().await;
        let parent = rpc.start_nested(
            &["run-capable".to_string()],
            raw_capable_input(&format!("cancel-parent:{mode}")),
            Some(stdin),
            Some(target),
            None,
        );
        if !mode.ends_with(":normal") {
            context.signal().cancelled().await;
            parent.cancel();
        }
        let result = parent.observe().await;
        let cancelled = matches!(
            result.as_ref().map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        );
        if !cancelled {
            result.expect("nested parent result");
        }
        drop(writer);
        (cancelled, read_all(stdout).await)
    }

    async fn hold_capable_child_after_return(&self, input: Vec<u8>) {
        spawn_local(async move {
            wait_at_crash_checkpoint("capable-child-after-return").await;
            let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
            let (mut source, stdin) =
                golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
            let call = rpc
                .start_stdout_drained(
                    &["run-capable".to_string()],
                    raw_capable_input("hold-body:/after-return-hold.bin"),
                    Some(pump_tool_stdin(stdin)),
                )
                .await;
            assert!(source.write_all(vec![Ok(input)]).await.is_empty());
            drop(source);
            call.observe().await.expect("capable child succeeds");
        });
    }

    async fn hold_capable_live_output_checkpoint(&self, path: String, input: Vec<u8>) {
        let invocation = CapableStreamingClient::default()
            .run_capable(
                format!("hold-publication:{path}"),
                input_stream(vec![input.clone()]),
            )
            .await
            .expect("start capable publication checkpoint tool");
        let result = invocation.result();
        let mut stdout = invocation.stdout.expect("capable tool has stdout");
        let output = async move {
            assert_eq!(
                stdout
                    .next()
                    .await
                    .expect("capable output is live while the body runs")
                    .expect("capable output chunk must succeed"),
                input
            );
            std::fs::write("/capable-publication-observed.bin", b"observed")
                .expect("record the observed capable output");
            golem_rust::oplog_commit(0).await;
            wait_at_crash_checkpoint("caller-observed-capable-publication").await;
            read_tool_stdout(stdout).await
        };
        let (result, remaining_output) = (result, output).join().await;
        result.expect("capable live output checkpoint result");
        assert!(remaining_output.is_empty());
    }

    async fn capable_modes(&self) -> Vec<String> {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let path = ["run-capable".to_string()];

        let (sync_target, sync_stdout) = tool_host::create_output().await;
        let sync = rpc.invoke_and_await(
            path.to_vec(),
            raw_capable_input("/capable-sync.bin"),
            Some(raw_stdin(vec![b"sync".to_vec()])),
            Some(sync_target),
            None,
        );
        let (sync, sync_output) = (sync, read_all(sync_stdout)).join().await;
        sync.expect("synchronous capable result");
        assert_eq!(sync_output, b"sync");

        let (mut reverse_first_source, reverse_first_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (mut reverse_second_source, reverse_second_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (reverse_first_target, reverse_first_stdout) = tool_host::create_output().await;
        let (reverse_second_target, reverse_second_stdout) = tool_host::create_output().await;
        let reverse_first = rpc.invoke_and_await(
            path.to_vec(),
            raw_capable_input("order:R1:/capable-r1.bin"),
            Some(pump_tool_stdin(reverse_first_stdin)),
            Some(reverse_first_target),
            None,
        );
        let reverse_second = rpc.invoke_and_await(
            path.to_vec(),
            raw_capable_input("order:R2:/capable-r2.bin"),
            Some(pump_tool_stdin(reverse_second_stdin)),
            Some(reverse_second_target),
            None,
        );
        assert!(
            reverse_first_source
                .write_all(vec![Ok(b"reverse-first".to_vec())])
                .await
                .is_empty()
        );
        drop(reverse_first_source);
        let reverse_first = (reverse_first, read_all(reverse_first_stdout)).join().await;
        reverse_first
            .0
            .expect("first reverse-ordered synchronous call");
        assert_eq!(reverse_first.1, b"reverse-first");
        assert!(
            reverse_second_source
                .write_all(vec![Ok(b"reverse-second".to_vec())])
                .await
                .is_empty()
        );
        drop(reverse_second_source);
        let reverse_second = (reverse_second, read_all(reverse_second_stdout))
            .join()
            .await;
        reverse_second
            .0
            .expect("second reverse-ordered synchronous call");
        assert_eq!(reverse_second.1, b"reverse-second");

        // The second call starts after the first and ends before it: concurrent capable bodies
        // do not run in their start order.
        let (mut first_source, first_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (mut second_source, second_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (first_target, first_stdout) = tool_host::create_output().await;
        let (second_target, second_stdout) = tool_host::create_output().await;
        let first = rpc.start_nested(
            &path,
            raw_capable_input("order:S1:/capable-s1.bin"),
            Some(pump_tool_stdin(first_stdin)),
            Some(first_target),
            None,
        );
        let second = rpc.start_nested(
            &path,
            raw_capable_input("order:S2:/capable-s2.bin"),
            Some(pump_tool_stdin(second_stdin)),
            Some(second_target),
            None,
        );
        assert!(
            second_source
                .write_all(vec![Ok(b"second".to_vec())])
                .await
                .is_empty()
        );
        drop(second_source);
        raw_result(&second)
            .await
            .expect("second concurrent capable result");
        assert_eq!(read_all(second_stdout).await, b"second");
        assert!(
            first_source
                .write_all(vec![Ok(b"first".to_vec())])
                .await
                .is_empty()
        );
        drop(first_source);
        raw_result(&first)
            .await
            .expect("first concurrent capable result");
        assert_eq!(read_all(first_stdout).await, b"first");

        let (dropped_target, mut dropped_stdout) = tool_host::create_output().await;
        let dropped = rpc.start_nested(
            &path,
            raw_capable_input("order:P1:/capable-dropped-async.bin"),
            Some(raw_stdin(vec![b"dropped-async".to_vec()])),
            Some(dropped_target),
            None,
        );
        assert_eq!(raw_chunk(&mut dropped_stdout).await, b"dropped-async");
        drop(dropped);
        drop(dropped_stdout);
        let (mut cancelled_source, cancelled_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (cancelled_target, cancelled_stdout) = tool_host::create_output().await;
        let cancelled = rpc.start_nested(
            &path,
            raw_capable_input("order:PN:/capable-cancelled.bin"),
            Some(pump_tool_stdin(cancelled_stdin)),
            Some(cancelled_target),
            None,
        );
        assert!(
            cancelled_source
                .write_all(vec![Ok(b"must-not-finish".to_vec())])
                .await
                .is_empty()
        );
        cancelled.cancel();
        assert!(matches!(
            raw_result(&cancelled)
                .await
                .as_ref()
                .map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        ));
        drop(cancelled_source);
        drop(cancelled);
        drop(cancelled_stdout);
        drop(
            rpc.start_stdout_drained(
                &path,
                raw_capable_input("order:P2:/capable-fire.bin"),
                Some(raw_stdin(vec![b"fire".to_vec()])),
            )
            .await,
        );

        vec![
            "synchronous".to_string(),
            "reverse-synchronous".to_string(),
            "out-of-start-order".to_string(),
            "dropped-async".to_string(),
            "cancelled-before-input-end".to_string(),
            "fire-and-forget".to_string(),
        ]
    }

    async fn capable_file_views(&self) -> Vec<String> {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let path = ["run-capable".to_string()];
        let (a_target, a_stdout) = tool_host::create_output().await;
        let (b_target, b_stdout) = tool_host::create_output().await;
        let a = rpc.start_nested(
            &path,
            raw_capable_input("file-view:a:b"),
            Some(raw_stdin(vec![b"a".to_vec()])),
            Some(a_target),
            None,
        );
        let b = rpc.start_nested(
            &path,
            raw_capable_input("file-view:b:a"),
            Some(raw_stdin(vec![b"b".to_vec()])),
            Some(b_target),
            None,
        );
        let (a, b) = (raw_result(&a), raw_result(&b)).join().await;
        a.expect("first concurrent file view result");
        b.expect("second concurrent file view result");
        let (a_view, b_view) = (read_all(a_stdout), read_all(b_stdout)).join().await;
        vec![
            String::from_utf8(a_view).expect("file view is UTF-8"),
            String::from_utf8(b_view).expect("file view is UTF-8"),
        ]
    }

    async fn capable_body_overlaps_its_caller(&self, input: Vec<u8>) -> Vec<u8> {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let (target, stdout) = tool_host::create_output().await;
        let body = rpc.start_nested(
            &["run-capable".to_string()],
            raw_capable_input("file-write-hold:/capable-overlap.bin"),
            Some(raw_stdin(vec![input])),
            Some(target),
            None,
        );
        wait_at_crash_checkpoint("caller-read-window").await;
        let seen = std::fs::read("/capable-overlap.bin").unwrap_or_else(|_| b"missing".to_vec());
        raw_result(&body)
            .await
            .expect("overlapping capable body result");
        drop(stdout);
        seen
    }

    async fn permanent_tool_trap_isolation(&self) -> Vec<String> {
        let path = if std::env::var("TOOL_TRAP_ALLOCATION").is_ok() {
            "allocation-permanent-trap:/allocation-permanent-trap-state"
        } else {
            "permanent-trap:/permanent-trap-state"
        };
        let mut trapped = CapableStreamingClient::default()
            .run_capable(
                path.to_string(),
                input_stream(vec![b"partial-state".to_vec()]),
            )
            .await
            .expect("start permanently trapping tool");
        let mut output = Vec::new();
        let stdout = trapped.stdout.as_mut().expect("trapping tool stdout");
        let stream_error = loop {
            match stdout.next().await {
                Some(Ok(chunk)) => output.extend(chunk),
                Some(Err(error)) => break format!("{error:?}"),
                None => panic!("trapped stdout must not report successful EOF"),
            }
        };
        let failure = trapped.result().await.expect_err("tool must trap");
        let healthy = self
            .collect_capable("/healthy-after-trap".to_string(), b"healthy".to_vec())
            .await;
        assert_eq!(healthy.completion, "ok");
        vec![
            String::from_utf8(output).unwrap(),
            stream_error,
            format!("{failure:?}"),
            std::fs::read_to_string(path.split_once(':').unwrap().1)
                .expect("failed body state remains"),
            String::from_utf8(healthy.output).unwrap(),
        ]
    }

    async fn collect_capable(&self, path: String, input: Vec<u8>) -> StreamEvidence {
        let invocation = CapableStreamingClient::default()
            .run_capable(path.clone(), input_stream(vec![input.clone()]))
            .await
            .expect("start capable streaming tool");
        let collected = invocation.collect().await;
        match collected.stderr {
            Ok(None) => {}
            Ok(Some(_)) => panic!("capable tool unexpectedly has stderr"),
            Err(error) => return stream_failure_evidence(error),
        }
        let output = match collected.stdout {
            Ok(Some(output)) => output,
            Ok(None) => panic!("capable tool has no stdout"),
            Err(error) => return stream_failure_evidence(error),
        };
        match collected.result {
            Ok(result) => StreamEvidence {
                output,
                chunks_read: result.chunks_read,
                bytes_read: result.bytes_read,
                output_closed: result.output_closed,
                completion: "ok".to_string(),
            },
            Err(error) => StreamEvidence {
                output,
                chunks_read: 0,
                bytes_read: 0,
                output_closed: false,
                completion: format!("{error:?}"),
            },
        }
    }

    async fn collect_capable_dual(&self, path: String, output_size: u64) -> Vec<Vec<u8>> {
        let collected = CapableStreamingClient::default()
            .dual_pressure(path, output_size, false)
            .await
            .expect("start capable dual-output tool")
            .collect()
            .await;
        collected
            .result
            .expect("collect capable dual-output result");
        vec![
            collected
                .stdout
                .expect("collect capable dual-output stdout")
                .expect("capable dual tool has stdout"),
            collected
                .stderr
                .expect("collect capable dual-output stderr")
                .expect("capable dual tool has stderr"),
        ]
    }

    async fn completed_capable_tool_then_promise(&self, path: String, input: Vec<u8>) -> Vec<u8> {
        let invocation = CapableStreamingClient::default()
            .run_capable(path, input_stream(vec![input.clone()]))
            .await
            .expect("start capable tool before durable promise");
        let collected = invocation.collect().await;
        let result = collected
            .result
            .expect("complete capable tool before durable promise");
        assert_eq!(result.bytes_read, input.len() as u64);
        let output = collected
            .stdout
            .expect("collect capable stdout before durable promise")
            .expect("capable tool has stdout");
        wait_at_promise_checkpoint("completed-capable-tool").await;
        output
    }

    async fn tool_calls_after_return(&self, value: String) -> String {
        let background = value.clone();
        spawn_local(async move {
            wait_at_promise_checkpoint("tool-calls-after-return").await;
            let incapable = StreamingClient::default()
                .no_stream(background.clone())
                .await
                .expect("incapable tool call after the return");
            let capable = CapableStreamingClient::default()
                .run_capable(
                    "/after-return-capable.bin".to_string(),
                    input_stream(vec![background.into_bytes()]),
                )
                .await
                .expect("start capable tool call after the return")
                .collect()
                .await;
            capable.result.expect("capable tool call after the return");
            std::fs::write("/after-return-incapable.txt", incapable)
                .expect("record the incapable tool result after the return");
        });
        format!("returned({value})")
    }

    async fn clean_stdout_then_trap(&self) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("trap-after-clean-eof"),
            Some(raw_stdin(Vec::new())),
            Some(stdout_target),
            None,
        );
        assert_eq!(read_all(stdout).await, b"marker:");
        wait_at_crash_checkpoint("caller-observed-clean-stdout").await;
        raw_result(&result)
            .await
            .expect_err("clean stdout does not turn a trapped result into success");
    }

    async fn trap_with_blocked_sibling(&self) {
        let (blocked_source, blocked_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut blocked = StreamingClient::default()
            .run("marker-echo".to_string(), blocked_stdin)
            .await
            .expect("start blocked sibling tool");
        assert_eq!(first_chunk(&mut blocked).await, b"marker:");

        let mut trapped = StreamingClient::default()
            .run("trap".to_string(), input_stream(Vec::new()))
            .await
            .expect("start trapping tool");
        assert_eq!(first_chunk(&mut trapped).await, b"marker:");
        assert!(matches!(
            trapped
                .stdout
                .as_mut()
                .expect("trapping tool has stdout")
                .next()
                .await,
            Some(Err(ByteStreamFailure::Failed(_)))
        ));
        trapped
            .result()
            .await
            .expect_err("trapping tool returns an isolated failure");
        drop(blocked_source);
        blocked
            .result()
            .await
            .expect("same-tool sibling survives the trap");
    }

    async fn trap_with_sibling_lifecycle(&self, lifecycle: String) {
        let (blocked_source, blocked_stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let mut blocked = StreamingClient::default()
            .run("marker-echo".to_string(), blocked_stdin)
            .await
            .expect("start sibling tool");
        assert_eq!(first_chunk(&mut blocked).await, b"marker:");

        match lifecycle.as_str() {
            "blocked-attachment" => {
                let mut trapped = StreamingClient::default()
                    .run("trap".to_string(), input_stream(Vec::new()))
                    .await
                    .expect("start trapping tool");
                assert_eq!(first_chunk(&mut trapped).await, b"marker:");
                trapped
                    .result()
                    .await
                    .expect_err("trapping tool returns an isolated failure");
                drop(blocked_source);
                blocked.result().await.expect("blocked sibling survives");
            }
            "detached-child" => {
                drop(blocked);
                StreamingClient::default()
                    .run("trap".to_string(), input_stream(Vec::new()))
                    .await
                    .expect("start trapping tool")
                    .result()
                    .await
                    .expect_err("trapping tool returns an isolated failure");
                drop(blocked_source);
            }
            "observed-future" => {
                let observed = blocked.result();
                let trapped = StreamingClient::default()
                    .run("trap".to_string(), input_stream(Vec::new()))
                    .await
                    .expect("start trapping tool");
                let release = async move {
                    trapped.result().await.expect_err("isolated trap");
                    drop(blocked_source);
                };
                let (blocked, ()) = (observed, release).join().await;
                blocked.expect("observed same-tool sibling survives");
            }
            other => panic!("unknown sibling lifecycle {other}"),
        }
    }

    async fn drop_trapping_result(&self) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("trap"),
            Some(raw_stdin(Vec::new())),
            Some(stdout_target),
            None,
        );
        result.started().await;
        drop(result);
        drop(stdout);
    }

    async fn fire_and_forget_trap(&self) {
        let (stdout_target, mut stdout) = tool_host::create_output().await;
        let trapped = ToolRpc::create("streaming")
            .expect("tool RPC creation failed")
            .start_nested(
                &["run".to_string()],
                raw_input("trap"),
                Some(raw_stdin(Vec::new())),
                Some(stdout_target),
                None,
            );
        trapped.started().await;
        spawn_local(async move {
            let (result, ()) = (trapped.observe(), async move {
                assert_eq!(raw_chunk(&mut stdout).await, b"marker:");
                assert!(matches!(
                    stdout.next().await,
                    Some(Err(ByteStreamFailure::Failed(_)))
                ));
                assert!(stdout.next().await.is_none());
            })
                .join()
                .await;
            assert!(matches!(
                result.as_ref().map_err(|error| error.as_ref()),
                Err(RpcError::RemoteInternalError(_))
            ));
        });
    }

    async fn hold_incapable_checkpoint(&self, checkpoint: String) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let path = ["run".to_string()];
        match checkpoint.as_str() {
            "before-input" => {
                let (source, stdin) = golem_rust::golem_agentic::wit_stream::new::<
                    Result<Vec<u8>, ByteStreamFailure>,
                >();
                let (stdout_target, stdout) = tool_host::create_output().await;
                let result = rpc.start_nested(
                    &path,
                    raw_input("echo"),
                    Some(pump_tool_stdin(stdin)),
                    Some(stdout_target),
                    None,
                );
                wait_at_crash_checkpoint("before-input").await;
                drop(source);
                drop(stdout);
                let _ = raw_result(&result).await;
            }
            "after-input-and-stdout" => {
                let (mut source, stdin) = golem_rust::golem_agentic::wit_stream::new::<
                    Result<Vec<u8>, ByteStreamFailure>,
                >();
                let mut invocation = StreamingClient::default()
                    .run("marker-echo".to_string(), stdin)
                    .await
                    .expect("start input/output checkpoint tool");
                assert_eq!(first_chunk(&mut invocation).await, b"marker:");
                assert!(
                    source
                        .write_all(vec![Ok(b"checkpoint".to_vec())])
                        .await
                        .is_empty()
                );
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("/after-input-and-stdout.checkpoint")
                    .and_then(|mut file| file.write_all(b"reached"))
                    .expect("append caller input/output checkpoint once");
                golem_rust::oplog_commit(0).await;
                assert_eq!(first_chunk(&mut invocation).await, b"checkpoint");
                wait_at_crash_checkpoint("after-input-and-stdout").await;
                drop(source);
                let _ = invocation.result().await;
            }
            "after-eof-before-terminal" => {
                let (stdout_target, mut stdout) = tool_host::create_output().await;
                let result = rpc.start_nested(
                    &path,
                    raw_input("hold-after-eof"),
                    Some(raw_stdin(vec![b"checkpoint".to_vec()])),
                    Some(stdout_target),
                    None,
                );
                std::fs::write("/after-eof-before-terminal.checkpoint", b"reached")
                    .expect("write caller EOF checkpoint");
                golem_rust::oplog_commit(0).await;
                assert_eq!(raw_chunk(&mut stdout).await, b"eof-observed");
                let _ = raw_result(&result).await;
                drop(stdout);
            }
            "after-stdout-terminal" => {
                let (mut source, stdin) = golem_rust::golem_agentic::wit_stream::new::<
                    Result<Vec<u8>, ByteStreamFailure>,
                >();
                let (stdout_target, mut stdout) = tool_host::create_output().await;
                let result = rpc.start_nested(
                    &path,
                    raw_input("hold-after-stdout-terminal"),
                    Some(pump_tool_stdin(stdin)),
                    Some(stdout_target),
                    None,
                );
                assert_eq!(raw_chunk(&mut stdout).await, b"ready");
                assert!(
                    source
                        .write_all(vec![Ok(b"checkpoint".to_vec())])
                        .await
                        .is_empty()
                );
                std::fs::write("/after-stdout-terminal.checkpoint", b"reached")
                    .expect("write caller stdout-terminal checkpoint");
                golem_rust::oplog_commit(0).await;
                assert_eq!(read_all(stdout).await, b"checkpoint");
                wait_at_crash_checkpoint("after-stdout-terminal").await;
                drop(source);
                let _ = raw_result(&result).await;
            }
            "after-terminal-before-result" => {
                let (mut source, stdin) = golem_rust::golem_agentic::wit_stream::new::<
                    Result<Vec<u8>, ByteStreamFailure>,
                >();
                let (stdout_target, stdout) = tool_host::create_output().await;
                let result = rpc.start_nested(
                    &path,
                    raw_input("echo"),
                    Some(pump_tool_stdin(stdin)),
                    Some(stdout_target),
                    None,
                );
                assert!(
                    source
                        .write_all(vec![Ok(b"checkpoint".to_vec())])
                        .await
                        .is_empty()
                );
                std::fs::write("/after-terminal-before-result.checkpoint", b"reached")
                    .expect("write caller terminal checkpoint");
                drop(source);
                assert_eq!(read_all(stdout).await, b"checkpoint");
                golem_rust::oplog_commit(0).await;
                wait_at_crash_checkpoint("after-entity-terminal").await;
                let _ = raw_result(&result).await;
            }
            other => panic!("unknown incapable crash checkpoint: {other}"),
        }
    }

    async fn hold_dual_reconstruction(&self, checkpoint: String) -> Vec<Vec<u8>> {
        let invocation = StreamingClient::default()
            .dual_reconstruct(checkpoint)
            .await
            .expect("start dual-output reconstruction tool");
        let collected = invocation.collect().await;
        collected
            .result
            .expect("collect dual-output reconstruction result");
        vec![
            collected
                .stdout
                .expect("collect dual-output reconstruction stdout")
                .expect("dual-output stdout is attached"),
            collected
                .stderr
                .expect("collect dual-output reconstruction stderr")
                .expect("dual-output stderr is attached"),
        ]
    }

    async fn hold_capable_open_input_checkpoint(&self, input: Vec<u8>) {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let command = ["run-capable".to_string()];
        let (mut source, stdin) =
            golem_rust::golem_agentic::wit_stream::new::<Result<Vec<u8>, ByteStreamFailure>>();
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &command,
            raw_capable_input("/must-not-finish.bin"),
            Some(pump_tool_stdin(stdin)),
            Some(stdout_target),
            None,
        );
        assert!(source.write_all(vec![Ok(input)]).await.is_empty());
        wait_at_crash_checkpoint("capable-open-input").await;
        result.cancel();
        assert!(matches!(
            raw_result(&result)
                .await
                .as_ref()
                .map_err(|error| error.as_ref()),
            Err(RpcError::Cancelled(_))
        ));
        drop(source);
        drop(stdout);
    }

    async fn hold_capable_checkpoint(&self, path: String, input: Vec<u8>) {
        let rpc = ToolRpc::create("capable-streaming").expect("tool RPC creation failed");
        let command = ["run-capable".to_string()];
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &command,
            raw_capable_input(&path),
            Some(raw_stdin(vec![input])),
            Some(stdout_target),
            None,
        );
        let _ = raw_result(&result).await;
        drop(stdout);
    }

    async fn hold_capable_terminal_checkpoint(&self, path: String, input: Vec<u8>) {
        let invocation = CapableStreamingClient::default()
            .run_capable(
                format!("hold-terminal:{path}"),
                input_stream(vec![input.clone()]),
            )
            .await
            .expect("start capable terminal checkpoint tool");
        let (result, output) = (
            invocation.result(),
            read_tool_stdout(invocation.stdout.expect("capable tool has stdout")),
        )
            .join()
            .await;
        result.expect("capable terminal checkpoint result");
        assert_eq!(output, input);
        std::fs::write("/capable-terminal-published.checkpoint", b"reached")
            .expect("record capable terminal publication");
        golem_rust::oplog_commit(0).await;
        wait_at_crash_checkpoint("capable-terminal-published").await;
    }

    async fn hold_capable_published_checkpoint(&self, path: String, input: Vec<u8>) {
        let invocation = CapableStreamingClient::default()
            .run_capable(path, input_stream(vec![input.clone()]))
            .await
            .expect("start post-publication capable checkpoint tool");
        let result = invocation.result();
        let output = read_tool_stdout(invocation.stdout.expect("capable tool has stdout"));
        let (result, output) = (result, output).join().await;
        result.expect("post-publication capable checkpoint result");
        assert_eq!(output, input);
        std::fs::write("/capable-published-observed.checkpoint", b"reached")
            .expect("record post-publication capable checkpoint");
        golem_rust::oplog_commit(0).await;
        wait_at_crash_checkpoint("capable-published").await;
    }

    async fn hold_completed_reconstruction_barrier(&self) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("historical-reconstruction-gate"),
            Some(raw_stdin(Vec::new())),
            Some(stdout_target),
            None,
        );
        assert!(read_all(stdout).await.is_empty());
        raw_result(&result)
            .await
            .expect("completed reconstruction result");
        wait_at_crash_checkpoint("reconstruction-live-effect").await;
    }

    async fn hold_completed_attachment_reconstruction_under_pressure(
        &self,
        path: String,
        input_size: u64,
    ) {
        let invocation = CapableStreamingClient::default()
            .dual_pressure(path, input_size, false)
            .await
            .expect("start completed attachment reconstruction operation");
        let collected = invocation.collect().await;
        let result = collected
            .result
            .expect("complete attachment reconstruction result");
        assert_eq!(result.bytes_read, input_size);
        assert_eq!(
            collected
                .stdout
                .expect("collect capable tool stdout")
                .expect("capable tool has stdout"),
            vec![b'o'; input_size as usize]
        );
        assert_eq!(
            collected
                .stderr
                .expect("collect capable tool stderr")
                .expect("capable tool has stderr"),
            vec![b'e'; input_size as usize]
        );
        wait_at_crash_checkpoint("completed-attachment-pressure").await;
    }

    async fn reject_incomplete_attachment_upgrade_under_pressure(&self) -> Vec<String> {
        const OUTPUT_BYTES: u64 = 8 * 1024 * 1024;
        let invocation = CapableStreamingClient::default()
            .dual_pressure(
                "/incomplete-attachment-upgrade-rejected".to_string(),
                OUTPUT_BYTES,
                true,
            )
            .await
            .expect("start incomplete dual-output pressure operation");
        let result = invocation.result();
        let mut stdout = invocation.stdout.expect("dual-pressure tool has stdout");
        let mut stderr = invocation.stderr.expect("dual-pressure tool has stderr");
        assert!(matches!(
            result.await,
            Err(ToolError::Rpc(
                golem_rust::agentic::RpcError::ResourceExhausted(_)
            ))
        ));
        assert!(matches!(
            stdout.next().await,
            Some(Err(ByteStreamFailure::ResourceExhausted))
        ));
        assert!(stdout.next().await.is_none());
        assert!(matches!(
            stderr.next().await,
            Some(Err(ByteStreamFailure::ResourceExhausted))
        ));
        assert!(stderr.next().await.is_none());
        vec![
            "resource-exhausted".to_string(),
            "stdout-resource-exhausted".to_string(),
            "stderr-resource-exhausted".to_string(),
        ]
    }

    async fn hold_completed_reconstruction_before_exclusive_clock(&self) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("historical-reconstruction-exclusive"),
            Some(closed_raw_stdin()),
            Some(stdout_target),
            None,
        );
        let tool = async {
            assert!(read_all(stdout).await.is_empty());
            raw_result(&result)
                .await
                .expect("completed reconstruction result before exclusive clock call");
        };
        let exclusive_clock = async {
            let _ = std::time::SystemTime::now();
        };
        (tool, exclusive_clock).join().await;
    }

    async fn hold_entity_custom_root_reconstruction_before_exclusive_clock(&self) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("entity-custom-root"),
            Some(closed_raw_stdin()),
            Some(stdout_target),
            None,
        );
        let tool = async {
            assert!(read_all(stdout).await.is_empty());
            raw_result(&result)
                .await
                .expect("completed entity custom root before exclusive clock call");
        };
        let exclusive_clock = async {
            let _ = std::time::SystemTime::now();
        };
        (tool, exclusive_clock).join().await;
    }

    async fn clocked_capable_checkpoint(
        &self,
        path: String,
        first: Vec<u8>,
        second: Vec<u8>,
    ) -> ClockedStreamEvidence {
        let started = std::time::Instant::now();
        let before_tool_nanos = started.elapsed().as_nanos() as u64;
        let invocation = CapableStreamingClient::default()
            .run_capable(path, input_stream(vec![first, second]))
            .await
            .expect("start clocked capable streaming tool");
        let collected = invocation.collect().await;
        let after_tool_nanos = started.elapsed().as_nanos() as u64;
        let result = collected
            .result
            .expect("complete clocked capable streaming result");
        assert!(
            collected
                .stderr
                .expect("collect clocked capable stderr")
                .is_none(),
            "clocked capable tool has no stderr"
        );
        ClockedStreamEvidence {
            before_tool_nanos,
            after_tool_nanos,
            stream: StreamEvidence {
                output: collected
                    .stdout
                    .expect("collect clocked capable stdout")
                    .expect("capable tool has stdout"),
                chunks_read: result.chunks_read,
                bytes_read: result.bytes_read,
                output_closed: result.output_closed,
                completion: "ok".to_string(),
            },
        }
    }

    async fn hold_completed_reconstruction_before_incomplete_custom(&self) {
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("historical-reconstruction-exclusive"),
            Some(raw_stdin(vec![
                b"reconstruction-left".to_vec(),
                b"reconstruction-right".to_vec(),
            ])),
            Some(stdout_target),
            None,
        );
        assert!(read_all(stdout).await.is_empty());
        let tool = async {
            raw_result(&result)
                .await
                .expect("completed reconstruction result after custom effect");
        };
        let incomplete_custom = async {
            wait_at_unscoped_crash_checkpoint("before-reconstruction-custom-effect").await;
            Durability::<(), String>::new(
                "golem-it",
                "reconstruction-barrier-custom-effect",
                DurableFunctionType::WriteRemote,
                &(),
            )
            .run_infallible_async(|| async {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("/reconstruction-custom-order.log")
                    .and_then(|mut file| file.write_all(b"C"))
                    .expect("append the first live custom effect after the reconstruction barrier");
                wait_at_unscoped_crash_checkpoint("reconstruction-custom-effect").await;
            })
            .await;
        };
        // The guest receives the tool result only after the custom effect, so history records the
        // completed entity terminal before an incomplete custom call the guest has not passed.
        incomplete_custom.await;
        tool.await;
    }

    async fn hold_completed_reconstruction_overlapping_custom(&self) {
        // The provider body waits at a crash checkpoint in its own entity Store while this
        // caller Store performs its own checkpoint HTTP request and TCP gate, so the two
        // Stores record interleaved positional entries against the same oplog.
        let rpc = ToolRpc::create("streaming").expect("tool RPC creation failed");
        let (stdout_target, stdout) = tool_host::create_output().await;
        let result = rpc.start_nested(
            &["run".to_string()],
            raw_input("historical-reconstruction-gate"),
            Some(raw_stdin(vec![
                b"reconstruction-left".to_vec(),
                b"reconstruction-right".to_vec(),
            ])),
            Some(stdout_target),
            None,
        );
        assert!(read_all(stdout).await.is_empty());
        let tool = async {
            raw_result(&result)
                .await
                .expect("completed reconstruction result after custom effect");
        };
        let incomplete_custom = async {
            wait_at_crash_checkpoint("before-reconstruction-custom-effect").await;
            Durability::<(), String>::new(
                "golem-it",
                "reconstruction-barrier-custom-effect",
                DurableFunctionType::WriteRemote,
                &(),
            )
            .run_infallible_async(|| async {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("/reconstruction-custom-order.log")
                    .and_then(|mut file| file.write_all(b"C"))
                    .expect("append the first live custom effect after the reconstruction barrier");
                wait_at_unscoped_crash_checkpoint("reconstruction-custom-effect").await;
            })
            .await;
        };
        // The guest receives the tool result only after the custom effect, so history records the
        // completed entity terminal before an incomplete custom call the guest has not passed.
        incomplete_custom.await;
        tool.await;
    }

    async fn single_store_http_atomic_probe(&self) {
        for _ in 0..8 {
            wait_at_crash_checkpoint("single-store-http-atomic").await;
        }
    }

    async fn principal_context(&self, context: InvocationContext) -> Vec<String> {
        let caller_text = format!(
            "{}|{}",
            context.caller().original(),
            context.caller().immediate()
        );
        let invocation = StreamingClient::default()
            .run("nested-caller".to_string(), input_stream(Vec::new()))
            .await
            .expect("start nested caller tool");
        let collected = invocation.collect().await;
        let result = collected.result.expect("collect nested caller result");
        assert_eq!(result.bytes_read, 0);
        assert!(!result.output_closed);
        assert!(
            collected
                .stderr
                .expect("collect nested caller stderr")
                .is_none(),
            "nested caller tool has no stderr"
        );
        let provider_callers = String::from_utf8(
            collected
                .stdout
                .expect("collect nested caller stdout")
                .expect("nested caller tool has stdout"),
        )
        .expect("caller texts are UTF-8");
        let (outer, nested) = provider_callers
            .split_once('\n')
            .expect("provider returns its caller and the nested tool's caller");
        vec![caller_text, outer.to_string(), nested.to_string()]
    }

    async fn run_bash(&self, script: String) -> String {
        let output = run_bash_script(script, |_, _| {}).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.exit_code, 0, "bash failed: {stderr}");
        assert!(stderr.is_empty(), "bash wrote to stderr: {stderr}");
        String::from_utf8(output.stdout).expect("bash stdout is UTF-8")
    }

    async fn run_bash_live(&self, script: String) -> BashOutput {
        // Each chunk that arrives shows what both streams have given so far, so that a test sees
        // the output arrive while the script runs.
        run_bash_script(script, |stdout, stderr| {
            if !stdout.is_empty() && !stderr.is_empty() {
                println!("bash so far: stdout={stdout:?} stderr={stderr:?}");
            }
        })
        .await
    }

    async fn matrix_core_observation(&self) -> MatrixObservation {
        let client = MatrixCoreClient::default().artifact();
        let success = client
            .inspect(
                MatrixRequest {
                    source: "matrix.sample".to_string(),
                    dimensions: MatrixDimensions {
                        width: 3,
                        height: 5,
                    },
                    labels: vec!["north".to_string(), "east".to_string(), "south".to_string()],
                },
                7,
            )
            .await
            .expect("matrix success invocation");
        let error = client
            .inspect(
                MatrixRequest {
                    source: "reject.me".to_string(),
                    dimensions: MatrixDimensions {
                        width: 1,
                        height: 1,
                    },
                    labels: vec!["must-not-echo".to_string()],
                },
                99,
            )
            .await
            .expect_err("matrix rejection invocation");
        let ToolError::Tool(MatrixCoreArtifactInspectError::Rejected(rejection)) = error else {
            panic!("matrix invocation returned the wrong error variant: {error:?}")
        };
        MatrixObservation {
            provider: success.provider,
            command: success.command,
            normalized_source: success.normalized_source,
            weighted_size: success.weighted_size,
            label_summary: success.label_summary,
            principal: success.principal,
            owner_agent_id: success.owner_agent_id,
            error_field: rejection.field,
            error_reason: rejection.reason,
            error_retryable: rejection.retryable,
        }
    }
}

/// Runs `script` with `bash run`, reading its stdout and stderr while it runs. After each chunk,
/// `arrived` gets what stdout and stderr have given so far.
async fn run_bash_script(script: String, arrived: impl Fn(&[u8], &[u8])) -> BashOutput {
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(
            // The canonical input of `bash run`: the positional script, then the options.
            [
                ("script", SchemaType::string()),
                ("cwd", SchemaType::string()),
                ("timeout", SchemaType::u32()),
            ]
            .into_iter()
            .map(|(name, body)| golem_rust::schema::NamedFieldType {
                name: name.to_string(),
                body,
                metadata: Default::default(),
            })
            .collect(),
        )),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String(script),
                SchemaValue::String(String::new()),
                SchemaValue::U32(60),
            ],
        },
    );
    // Bash streams the script's stdout and stderr, so both are read while the call runs.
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
    let streams = [
        std::cell::RefCell::new(Vec::new()),
        std::cell::RefCell::new(Vec::new()),
    ];
    let read_stdout = async {
        while let Some(item) = stdout.next().await {
            streams[0]
                .borrow_mut()
                .extend(item.expect("bash stdout failed"));
            arrived(&streams[0].borrow(), &streams[1].borrow());
        }
    };
    let read_stderr = async {
        while let Some(item) = stderr.next().await {
            streams[1]
                .borrow_mut()
                .extend(item.expect("bash stderr failed"));
            arrived(&streams[0].borrow(), &streams[1].borrow());
        }
    };
    let (result, (), ()) = (run, read_stdout, read_stderr).join().await;
    let result = result.expect("bash result");
    let value = decode_typed_schema_value_owned(result.result.expect("bash returns its result"))
        .expect("decode bash result");
    let SchemaValue::Record { fields } = value.value() else {
        panic!("bash returns a record")
    };
    let [SchemaValue::U8(exit_code), _] = fields.as_slice() else {
        panic!("bash returns its exit code and directory: {fields:?}")
    };
    let [stdout, stderr] = streams.map(std::cell::RefCell::into_inner);
    BashOutput {
        stdout,
        stderr,
        exit_code: *exit_code,
    }
}

#[agent_implementation]
impl RustResourceToolStreamingCaller for RustResourceToolStreamingCallerImpl {
    fn new(
        _name: String,
        #[agent_config] config: Config<RustResourceToolStreamingCallerConfig>,
    ) -> Self {
        Self { config }
    }

    async fn matrix_secret_observation(&self) -> MatrixResourceObservation {
        let secret = self
            .config
            .get()
            .expect("matrix resource config access is allowed")
            .secret
            .handle()
            .expect("matrix resource secret handle access is allowed");
        let first_secret = MatrixResourceClient::default()
            .secret()
            .exchange(secret)
            .await
            .expect("first matrix secret exchange succeeds");
        let second_secret = MatrixResourceClient::default()
            .secret()
            .exchange(first_secret.secret)
            .await
            .expect("second matrix secret exchange succeeds");

        MatrixResourceObservation {
            secret_first_provider: first_secret.provider,
            secret_second_provider: second_secret.provider,
            secret_first_revealed: first_secret.revealed,
            secret_second_revealed: second_secret.revealed,
            secret_principal: second_secret.principal,
            secret_owner_agent_id: second_secret.owner_agent_id,
            ..empty_matrix_resource_observation()
        }
    }

    async fn matrix_quota_observation(&self) -> MatrixResourceObservation {
        let quota = QuotaToken::new("matrix-capacity", 2);
        let quota_original =
            QuotaToken::from_value(&quota.to_value()).expect("clone matrix quota handle cell");
        let quota_exchange = MatrixResourceClient::default()
            .quota()
            .exchange(quota)
            .await
            .expect("matrix quota exchange succeeds");
        let quota_original_consumed = encode_schema_value(&quota_original.to_value()).is_err();
        let quota_returned_usable = match quota_exchange.token.reserve(0).await {
            Ok(reservation) => {
                reservation.commit(0).await;
                true
            }
            Err(_) => false,
        };

        MatrixResourceObservation {
            quota_provider: quota_exchange.provider,
            quota_reserved: quota_exchange.reserved,
            quota_returned_usable,
            quota_original_consumed,
            quota_principal: quota_exchange.principal,
            quota_owner_agent_id: quota_exchange.owner_agent_id,
            ..empty_matrix_resource_observation()
        }
    }

    async fn matrix_permission_observation(&self) -> MatrixResourceObservation {
        let issue = MatrixPermissionIssuerClient::default()
            .issue()
            .await
            .expect("matrix permission issue succeeds");
        assert_eq!(issue.issuer, "rust");
        let original = issue.card;
        let original_view = GuestPermissionCardHandle::from_value(&original.to_value())
            .expect("clone matrix permission handle cell");
        let id = original.id().await;
        let exchange = MatrixResourceClient::default()
            .permissions()
            .exchange(original)
            .await
            .expect("matrix permission exchange succeeds");
        let same_identity = exchange.card.id().await == id;
        let original_consumed = !original_view.is_present();
        assert_eq!(issue.principal, exchange.principal);
        assert_eq!(issue.owner_agent_id, exchange.owner_agent_id);

        MatrixResourceObservation {
            permission_supported: true,
            permission_provider: exchange.provider,
            permission_same_identity: same_identity,
            permission_original_consumed: original_consumed,
            permission_principal: exchange.principal,
            permission_owner_agent_id: exchange.owner_agent_id,
            ..empty_matrix_resource_observation()
        }
    }

    async fn matrix_parallel_permission_issuance(&self) -> bool {
        let first = MatrixPermissionIssuerClient::default();
        let second = MatrixPermissionIssuerClient::default();
        let (first, second) = (first.issue(), second.issue()).join().await;
        let first = first.expect("first concurrent permission issue succeeds");
        let second = second.expect("second concurrent permission issue succeeds");
        first.card.id().await != second.card.id().await
    }

    async fn matrix_typed_stream_observation(&self) -> MatrixResourceObservation {
        let typed_values = MatrixResourceClient::default()
            .typed()
            .transform(matrix_typed_input([2, 5, 9]))
            .await
            .expect("matrix typed transform starts")
            .collect()
            .await
            .expect("matrix typed transform completes");

        MatrixResourceObservation {
            typed_values,
            ..empty_matrix_resource_observation()
        }
    }

    async fn matrix_resource_observation(&self) -> MatrixResourceObservation {
        let secret = self.matrix_secret_observation().await;
        let quota = self.matrix_quota_observation().await;
        let typed = self.matrix_typed_stream_observation().await;
        MatrixResourceObservation {
            secret_first_provider: secret.secret_first_provider,
            secret_second_provider: secret.secret_second_provider,
            secret_first_revealed: secret.secret_first_revealed,
            secret_second_revealed: secret.secret_second_revealed,
            secret_principal: secret.secret_principal,
            secret_owner_agent_id: secret.secret_owner_agent_id,
            quota_provider: quota.quota_provider,
            quota_reserved: quota.quota_reserved,
            quota_returned_usable: quota.quota_returned_usable,
            quota_original_consumed: quota.quota_original_consumed,
            quota_principal: quota.quota_principal,
            quota_owner_agent_id: quota.quota_owner_agent_id,
            typed_values: typed.typed_values,
            ..empty_matrix_resource_observation()
        }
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

fn sqlite_database(path: &str) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(path).expect("open the SQLite database");
    connection
        .execute("CREATE TABLE IF NOT EXISTS t (v TEXT)", ())
        .expect("create the table");
    connection
}

fn sqlite_rows(path: &str) -> String {
    let connection = rusqlite::Connection::open(path).expect("open the SQLite database");
    let mut statement = connection
        .prepare("SELECT v FROM t ORDER BY rowid")
        .expect("prepare the row query");
    statement
        .query_map((), |row| row.get::<_, String>(0))
        .expect("query the rows")
        .map(|row| row.expect("read a row"))
        .collect::<Vec<_>>()
        .join(",")
}

async fn sqlite_sleep_ms(millis: u64) {
    golem_rust::wasip3::clocks::monotonic_clock::wait_for(millis * 1_000_000).await;
}

/// The outcome a SQLite tool call returned, or `error` when the call failed.
fn sqlite_tool_outcome<E>(result: Result<String, E>) -> String {
    result.unwrap_or_else(|_| "error".to_string())
}

/// The file-lock scenarios. Each uses its own database files, and returns what the agent and
/// its tool calls observed.
async fn sqlite_scenario(scenario: &str) -> Vec<String> {
    let tool = || CapableStreamingClient::default();
    match scenario {
        // The agent holds a write transaction while a tool body inserts into the same file: the
        // tool waits until the agent commits.
        "agent-holds-tool-waits" => {
            let path = "/sqlite-agent-holds.db";
            let connection = sqlite_database(path);
            assert_eq!(
                sqlite_outcome(connection.execute("BEGIN IMMEDIATE", ())),
                "ok"
            );
            assert_eq!(
                sqlite_outcome(connection.execute("INSERT INTO t VALUES ('agent')", ())),
                "ok"
            );
            let commit = async {
                sqlite_sleep_ms(500).await;
                sqlite_outcome(connection.execute("COMMIT", ()))
            };
            let (tool_outcome, commit) = (
                tool().sqlite(path.to_string(), "insert:tool".to_string()),
                commit,
            )
                .join()
                .await;
            vec![sqlite_tool_outcome(tool_outcome), commit, sqlite_rows(path)]
        }
        // Like the first scenario, with the agent's commit after a promise checkpoint, so the
        // test can restart the executor while the tool waits.
        "restart-while-tool-waits" => {
            let path = "/sqlite-restart.db";
            let connection = sqlite_database(path);
            assert_eq!(
                sqlite_outcome(connection.execute("BEGIN IMMEDIATE", ())),
                "ok"
            );
            assert_eq!(
                sqlite_outcome(connection.execute("INSERT INTO t VALUES ('agent')", ())),
                "ok"
            );
            let commit = async {
                wait_at_promise_checkpoint("sqlite-agent-holds").await;
                sqlite_outcome(connection.execute("COMMIT", ()))
            };
            let (tool_outcome, commit) = (
                tool().sqlite(path.to_string(), "insert:tool".to_string()),
                commit,
            )
                .join()
                .await;
            vec![sqlite_tool_outcome(tool_outcome), commit, sqlite_rows(path)]
        }
        // A tool body traps with a transaction open: its lock ends with its Store, and the
        // agent's next write rolls the transaction back.
        "trapped-tool" => {
            let path = "/sqlite-trapped.db";
            drop(sqlite_database(path));
            let trapped = sqlite_tool_outcome(
                tool()
                    .sqlite(path.to_string(), "trap:lost".to_string())
                    .await,
            );
            let connection = rusqlite::Connection::open(path).expect("open the SQLite database");
            connection
                .busy_timeout(std::time::Duration::ZERO)
                .expect("set the busy timeout");
            let after = sqlite_outcome(connection.execute("INSERT INTO t VALUES ('after')", ()));
            vec![trapped, after, sqlite_rows(path)]
        }
        // Two connections of the agent's own Store: the second writer is refused at once instead
        // of sleeping through the busy timeout.
        "two-connections" => {
            let path = "/sqlite-two-connections.db";
            let first = sqlite_database(path);
            let second = rusqlite::Connection::open(path).expect("open the second connection");
            assert_eq!(sqlite_outcome(first.execute("BEGIN IMMEDIATE", ())), "ok");
            assert_eq!(
                sqlite_outcome(first.execute("INSERT INTO t VALUES ('a')", ())),
                "ok"
            );
            let started = std::time::Instant::now();
            let refused = sqlite_outcome(second.execute("INSERT INTO t VALUES ('b')", ()));
            let waited = if started.elapsed() < std::time::Duration::from_secs(1) {
                "fast"
            } else {
                "slow"
            };
            let reader = second
                .query_row("SELECT count(*) FROM t", (), |row| row.get::<_, i64>(0))
                .expect("a reader shares the file with the writer");
            assert_eq!(sqlite_outcome(first.execute("COMMIT", ())), "ok");
            let accepted = sqlite_outcome(second.execute("INSERT INTO t VALUES ('b')", ()));
            vec![
                refused,
                waited.to_string(),
                reader.to_string(),
                accepted,
                sqlite_rows(path),
            ]
        }
        // Two tool bodies each hold one file and then ask for the other's: the request that
        // closes the cycle is refused at once, and the other body completes.
        "cycle" => {
            let (a, b) = ("/sqlite-cycle-a.db", "/sqlite-cycle-b.db");
            drop((sqlite_database(a), sqlite_database(b)));
            let started = std::time::Instant::now();
            let (first, second) = (
                tool().sqlite(a.to_string(), format!("cross:500:{b}:x")),
                tool().sqlite(b.to_string(), format!("cross:500:{a}:y")),
            )
                .join()
                .await;
            let mut outcomes = vec![sqlite_tool_outcome(first), sqlite_tool_outcome(second)];
            outcomes.sort();
            outcomes.push(
                if started.elapsed() < std::time::Duration::from_secs(4) {
                    "fast"
                } else {
                    "slow"
                }
                .to_string(),
            );
            outcomes
        }
        // A tool body holds the file longer than the executor's wait bound: the agent's write
        // is refused after the bound.
        "timeout" => {
            let path = "/sqlite-timeout.db";
            drop(sqlite_database(path));
            let agent = async {
                sqlite_sleep_ms(500).await;
                let connection =
                    rusqlite::Connection::open(path).expect("open the SQLite database");
                let started = std::time::Instant::now();
                let outcome =
                    sqlite_outcome(connection.execute("INSERT INTO t VALUES ('agent')", ()));
                (outcome, started.elapsed())
            };
            let (tool_outcome, (agent_outcome, waited)) = (
                tool().sqlite(path.to_string(), "hold:8000:tool".to_string()),
                agent,
            )
                .join()
                .await;
            vec![
                sqlite_tool_outcome(tool_outcome),
                agent_outcome,
                (waited.as_secs() >= 4 && waited.as_secs() < 7).to_string(),
                sqlite_rows(path),
            ]
        }
        _ => panic!("unknown SQLite scenario {scenario}"),
    }
}
