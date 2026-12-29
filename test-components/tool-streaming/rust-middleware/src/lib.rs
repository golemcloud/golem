use futures_concurrency::prelude::*;
use golem_rust::agentic::{AgentStream, Secret, spawn_local};
use golem_rust::golem_agentic::golem::tool::streams::{ByteStreamCloseCause, StreamWriteError};
use golem_rust::schema::tool::{ErrorCase, ErrorKind};
use golem_rust::schema::try_into_schema_graph;
use golem_rust::secrets::GuestSecretHandle;
use golem_rust::tool::{
    EmptyMiddlewareParameters, InputStream, InvocationContext, InvocationResult,
    MonomorphicToolMiddlewareScope, OutputStream, RawCustomToolError, Tool, ToolInvokeError,
    ToolMiddleware, ToolMiddlewareInvokeFuture, ToolMiddlewareScope, ToolUnderlying,
    UnderlyingTool,
};
use golem_rust::{
    FromSchema, FromWire, IntoSchema, IntoTypedSchemaValue, IntoWire, SchemaType, SchemaValue,
    TypedSchemaValue, WireSchema, agent_client, decode_schema_value, encode_schema_graph,
    tool_definition, tool_middleware, universal_tool_middleware,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;

#[tool_definition(version = "1.0.0")]
pub trait MiddlewareProbe {
    async fn apply(&self, value: String) -> String;
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct StreamSummary {
    pub chunks_read: u32,
    pub bytes_read: u64,
    pub output_closed: bool,
}

#[derive(Debug, Clone, golem_rust::ToolError)]
pub enum StreamingError {
    #[tool_error(kind = "runtime-error", exit_code = 7)]
    Declared { bytes_read: u64 },
    #[tool_error(kind = "runtime-error", exit_code = 130)]
    Cancelled,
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
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct SecretPolicyObservation {
    pub label: String,
    pub config_resolved: bool,
    pub configured_secret_revealed: bool,
    pub input_secret_revealed: bool,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct SecretPolicyEvidence {
    pub middleware: Vec<SecretPolicyObservation>,
    pub leaf_revealed: bool,
}

#[tool_definition(version = "1.0.0")]
pub trait SecretPolicyProbe {
    async fn inspect(&self, value: GuestSecretHandle) -> SecretPolicyEvidence;
}

#[derive(IntoSchema, FromSchema)]
struct SecretPolicyParameters {
    label: String,
}

struct SecretPolicyAudit {
    parameters: SecretPolicyParameters,
}

impl SecretPolicyAudit {
    fn new(parameters: SecretPolicyParameters) -> Self {
        Self { parameters }
    }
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

#[tool_middleware(
    name = "streaming-secret-policy-audit",
    constructor = SecretPolicyAudit::new,
    parameters = SecretPolicyParameters
)]
impl SecretPolicyProbeMiddleware for SecretPolicyAudit {
    async fn inspect(
        &self,
        underlying: &SecretPolicyProbeUnderlying,
        value: GuestSecretHandle,
    ) -> Result<SecretPolicyEvidence, ToolInvokeError<Infallible>> {
        if self.parameters.label == "restricted"
            && std::env::var("MIDDLEWARE_PROMISE_CHECKPOINT_PORT").is_ok()
        {
            wait_at_middleware_promise_checkpoint("secret-policy-before-access").await;
        }
        let configured = Secret::<String>::new(vec!["toolSecret".to_string()]).handle();
        let config_resolved = configured.is_ok();
        let configured_secret_revealed = match configured {
            Ok(ref configured) => reveal_string(configured).await.is_ok(),
            Err(_) => false,
        };
        let input_secret_revealed = reveal_string(&value).await.is_ok();
        let mut evidence = underlying.inspect(value).await?;
        if self.parameters.label == "restricted"
            && std::env::var("MIDDLEWARE_PROMISE_CHECKPOINT_PORT").is_ok()
        {
            wait_at_middleware_promise_checkpoint("secret-policy-after-forward").await;
        }
        evidence.middleware.push(SecretPolicyObservation {
            label: self.parameters.label.clone(),
            config_resolved,
            configured_secret_revealed,
            input_secret_revealed,
        });
        Ok(evidence)
    }
}

mod expected_mcp_probe {
    use super::*;

    #[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
    pub struct Evidence {
        pub evidence: String,
    }

    #[tool_definition(version = "1.0.0")]
    pub trait MiddlewareProbe {
        async fn middleware_probe(&self, value: String, stdout: Option<OutputStream>) -> Evidence;
    }
}

mod presented_mcp_probe {
    pub use super::expected_mcp_probe::Evidence;
    use super::*;

    #[tool_definition(version = "1.0.0")]
    pub trait MiddlewareProbe {
        async fn middleware_probe(&self, value: String, stdout: Option<OutputStream>) -> Evidence;
    }
}

struct McpProbeProjection;

impl McpProbeProjection {
    fn new() -> Self {
        Self
    }
}

#[tool_middleware(name = "streaming-monomorphic-mcp-projection-typed", constructor = McpProbeProjection::new)]
impl presented_mcp_probe::MiddlewareProbeMiddleware<expected_mcp_probe::MiddlewareProbeUnderlying>
    for McpProbeProjection
{
    async fn middleware_probe(
        &self,
        underlying: &expected_mcp_probe::MiddlewareProbeUnderlying,
        value: String,
        mut stdout: Option<OutputStream>,
    ) -> Result<presented_mcp_probe::Evidence, ToolInvokeError<Infallible>> {
        let mut invocation = underlying.start_middleware_probe(value).await?;
        let mut underlying_stdout = invocation
            .stdout
            .take()
            .expect("declared stdout is validated by generated start method");
        let forward = async move {
            while let Some(item) = underlying_stdout.next().await {
                match item {
                    Ok(bytes) => {
                        if let Some(stdout) = &mut stdout {
                            let _ = stdout.write(bytes).await;
                        }
                    }
                    Err(failure) => {
                        if let Some(stdout) = stdout.take() {
                            let _ = stdout.fail(failure).await;
                        }
                        return;
                    }
                }
            }
            if let Some(stdout) = stdout {
                let _ = stdout.finish().await;
            }
        };
        let (result, ()) = (invocation.get(), forward).join().await;
        let result = result?;
        Ok(presented_mcp_probe::Evidence {
            evidence: format!("monomorphic({})", result.evidence),
        })
    }
}

fn invoke_mcp_projection(
    _tool_name: String,
    _tool_metadata: Tool,
    _parameters: TypedSchemaValue,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> ToolMiddlewareInvokeFuture {
    Box::pin(async move {
        let (graph, mut value) = input.into_parts();
        let SchemaValue::Record { fields } = &mut value else {
            panic!("MCP input is a record");
        };
        let SchemaValue::String(argument) = &mut fields[0] else {
            panic!("MCP value argument is a string");
        };
        *argument = format!("monomorphic({argument})");
        let mut completed = underlying
            .invoke_forwarding_outputs(
                command_path,
                TypedSchemaValue::new(graph, value),
                stdin,
                stdout,
                stderr,
            )
            .await?;
        completed.result = None;
        Ok(completed)
    })
}

golem_rust::ctor::__support::ctor_parse!(
    #[ctor]
    fn register_mcp_projection() {
        let mut presented =
            <McpProbeProjection as presented_mcp_probe::MiddlewareProbeMiddleware<
                expected_mcp_probe::MiddlewareProbeUnderlying,
            >>::__golem_presented_tool_descriptor();
        let mut expected = <expected_mcp_probe::MiddlewareProbeUnderlying as ToolUnderlying>::__golem_tool_descriptor();
        for descriptor in [&mut presented, &mut expected] {
            let body = descriptor.commands.nodes[0].body.as_mut().unwrap();
            body.stdout.as_mut().unwrap().mime = vec!["*/*".to_string()];
        }
        presented.commands.nodes[0].body.as_mut().unwrap().result = None;
        let expected_body = expected.commands.nodes[0].body.as_mut().unwrap();
        expected_body.result.as_mut().unwrap().type_ = SchemaType::record(Vec::new());
        expected_body.errors.push(ErrorCase {
            name: "mcp-tool-error".to_string(),
            doc: Default::default(),
            kind: ErrorKind::RuntimeError,
            exit_code: 1,
            payload: Some(SchemaType::string()),
        });
        golem_rust::tool::register_tool_middleware(
            ToolMiddleware {
                name: "streaming-monomorphic-mcp-projection".to_string(),
                version: "0.0.0".to_string(),
                aliases: Vec::new(),
                doc: Default::default(),
                scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                    presented,
                    expected: Some(expected),
                })),
                skip_on_cache_hit: false,
                parameter_schema: try_into_schema_graph::<EmptyMiddlewareParameters>().unwrap(),
            },
            invoke_mcp_projection,
        );
    }
);

mod expected_typed_output {
    use super::*;

    #[derive(IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
    pub struct Item {
        pub ordinal: u32,
        pub label: String,
        pub asymmetric_extra: u64,
    }

    #[tool_definition(version = "1.0.0")]
    pub trait TypedOutputStream {
        async fn produce(&self, tag: String) -> AgentStream<Item>;
    }
}

mod presented_typed_output {
    use super::*;

    #[derive(IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
    pub struct Item {
        pub label: String,
        pub ordinal: u32,
    }

    #[tool_definition(version = "1.0.0")]
    pub trait TypedOutputStream {
        async fn produce(&self, tag: String) -> AgentStream<Item>;
    }
}

struct TypedOutputProjection;

impl TypedOutputProjection {
    fn new() -> Self {
        Self
    }
}

#[tool_middleware(name = "streaming-typed-output-projection", constructor = TypedOutputProjection::new)]
impl
    presented_typed_output::TypedOutputStreamMiddleware<
        expected_typed_output::TypedOutputStreamUnderlying,
    > for TypedOutputProjection
{
    async fn produce(
        &self,
        underlying: &expected_typed_output::TypedOutputStreamUnderlying,
        tag: String,
    ) -> Result<AgentStream<presented_typed_output::Item>, ToolInvokeError<Infallible>> {
        let mut source = underlying.produce(tag).await?;
        let (mut writer, output) = AgentStream::new();
        spawn_local(async move {
            while let Some(item) = source.next().await {
                let item = item.expect("read provider typed output");
                writer
                    .write_one(presented_typed_output::Item {
                        label: item.label,
                        ordinal: item.ordinal,
                    })
                    .await
                    .expect("write projected typed output");
            }
            writer.close().await.unwrap();
        });
        Ok(output)
    }
}

mod expected_typed_input {
    use super::*;

    #[derive(IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
    pub struct Item {
        pub ordinal: u32,
        pub caller_extra: u64,
        pub label: String,
    }

    #[derive(IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
    pub struct Evidence {
        pub label: String,
        pub ordinal: u32,
    }

    #[tool_definition(version = "1.0.0")]
    pub trait TypedInputStream {
        async fn consume(&self, input: AgentStream<Item>) -> Result<Vec<Evidence>, StreamingError>;
    }
}

mod presented_typed_input {
    pub use super::expected_typed_input::{Evidence, Item};
    use super::*;

    #[tool_definition(version = "1.0.0")]
    pub trait TypedInputStream {
        async fn consume(&self, input: AgentStream<Item>) -> Result<Vec<Evidence>, StreamingError>;
    }
}

struct TypedInputProjection;

impl TypedInputProjection {
    fn new() -> Self {
        Self
    }
}

#[tool_middleware(name = "streaming-typed-input-projection", constructor = TypedInputProjection::new)]
impl
    presented_typed_input::TypedInputStreamMiddleware<
        expected_typed_input::TypedInputStreamUnderlying,
    > for TypedInputProjection
{
    async fn consume(
        &self,
        underlying: &expected_typed_input::TypedInputStreamUnderlying,
        input: AgentStream<presented_typed_input::Item>,
    ) -> Result<Vec<presented_typed_input::Evidence>, ToolInvokeError<StreamingError>> {
        underlying.consume(input).await
    }
}

/// Passes the call, its outputs and a cancel request of this layer through to the next layer.
#[universal_tool_middleware(name = "streaming-universal-pass-through")]
async fn universal_pass_through(
    _tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    let mut invocation = underlying.start(command_path, input, stdin).await?;
    let stdout = forward_output(invocation.stdout.take(), stdout);
    let stderr = forward_output(invocation.stderr.take(), stderr);
    let completed = (invocation.get(), stdout, stderr).join();
    let forward_cancellation = async {
        context.signal().cancelled().await;
        invocation.cancel();
        std::future::pending().await
    };
    let (result, stdout, stderr) = (completed, forward_cancellation).race().await;
    let result = result?;
    stdout?;
    stderr?;
    Ok(InvocationResult {
        result,
        stdout: None,
        stderr: None,
    })
}

async fn forward_output(
    source: Option<InputStream>,
    target: Option<OutputStream>,
) -> Result<(), ToolInvokeError<RawCustomToolError>> {
    match copy_output(source, target).await {
        // The reader of this layer stopped reading.
        Err(StreamWriteError::Closed(ByteStreamCloseCause::ConsumerCancelled)) => Ok(()),
        result => result.map_err(|error| {
            ToolInvokeError::InvalidResult(format!("failed to forward an output: {error:?}"))
        }),
    }
}

async fn copy_output(
    source: Option<InputStream>,
    mut target: Option<OutputStream>,
) -> Result<(), StreamWriteError> {
    if let Some(mut source) = source {
        while let Some(item) = source.next().await {
            match (item, &mut target) {
                (Ok(bytes), Some(target)) => target.write(bytes).await?,
                (Ok(_), None) => {}
                (Err(_), None) => return Ok(()),
                (Err(failure), Some(_)) => {
                    return target.take().expect("matched target").fail(failure).await;
                }
            }
        }
    }
    match target {
        Some(target) => target.finish().await,
        None => Ok(()),
    }
}

/// The provider's agent that records the caller of each call to it, its creation included.
#[allow(dead_code)]
#[agent_client(type_name = "CallerReport")]
trait CallerReport {
    fn new(name: String) -> Self;
}

/// The name of the agent whose tool call checks the identity of this middleware's own calls.
const OUTGOING_IDENTITY_AGENT: &str = "middleware-outgoing-identity";

/// Creates a report agent from the layer's body, so that its creation records the caller of the
/// body's calls, and then calls the wrapped tool.
#[universal_tool_middleware(name = "outgoing-identity-probe")]
async fn outgoing_identity_probe(
    _tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    let _created = CallerReportClient::upsert(format!("{OUTGOING_IDENTITY_AGENT}-body")).await;
    underlying
        .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
        .await
}

/// A layer of a nested `env-overlay-probe` call. When it sees `COLUMNS`, it announces the value
/// it sees and waits on a durable promise before it calls the next layer.
#[universal_tool_middleware(name = "env-overlay-layer")]
async fn env_overlay_layer(
    tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    if tool_name == "env-overlay-probe"
        && let Ok(columns) = std::env::var("COLUMNS")
    {
        wait_at_middleware_promise_checkpoint(&format!("env-overlay-layer-{columns}")).await;
    }
    underlying
        .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
        .await
}

/// A layer that a cached result may skip. It adds its own random number to the result, so equal
/// results show which layers ran. The file name in the input selects what else it does.
#[universal_tool_middleware(name = "cache-layer", skip_on_cache_hit = true)]
async fn cache_layer(
    _tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    add_run_number(command_path, input, stdin, stdout, stderr, underlying).await
}

/// The same layer without the permission to skip it.
#[universal_tool_middleware(name = "cache-layer-that-always-runs")]
async fn cache_layer_that_always_runs(
    _tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    add_run_number(command_path, input, stdin, stdout, stderr, underlying).await
}

async fn add_run_number(
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    let SchemaValue::Record { fields } = input.value() else {
        return Err(ToolInvokeError::ProtocolError(
            "the input is a record".into(),
        ));
    };
    let Some(SchemaValue::String(name)) = fields.first() else {
        return Err(ToolInvokeError::ProtocolError(
            "the input names a file".into(),
        ));
    };
    let behavior = name.clone();
    let run = format!("{:016x}", wasi::random::random::get_random_u64());
    let string_of =
        |result: InvocationResult| match result.result.as_ref().map(TypedSchemaValue::value) {
            Some(SchemaValue::String(inner)) => Ok(inner.clone()),
            _ => Err(ToolInvokeError::InvalidResult("not a string".into())),
        };
    let inner = match behavior.as_str() {
        "layer-answers" => "answered".to_string(),
        "layer-shows-two-calls" => {
            let first = underlying
                .invoke(command_path.clone(), input.clone(), None)
                .await?;
            let second = underlying.invoke(command_path, input, None).await?;
            format!("{}|{}", string_of(first)?, string_of(second)?)
        }
        behavior => {
            match behavior {
                "layer-recovers" => {
                    let failed = underlying
                        .invoke(vec!["fail".to_string()], input.clone(), None)
                        .await;
                    if failed.is_ok() {
                        return Err(ToolInvokeError::ProtocolError("`fail` must fail".into()));
                    }
                }
                "layer-calls-twice" => {
                    underlying
                        .invoke(vec!["read-briefly".to_string()], input.clone(), None)
                        .await?;
                }
                "layer-writes" => std::fs::write("/layer-writes", &run)
                    .expect("the middleware shares the owner's files"),
                _ => {}
            }
            let result = underlying
                .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
                .await?;
            string_of(result)?
        }
    };
    Ok(InvocationResult {
        result: Some(
            format!("{run}[{inner}]")
                .into_typed_schema_value()
                .map_err(|error| ToolInvokeError::InvalidResult(error.to_string()))?,
        ),
        stdout: None,
        stderr: None,
    })
}

#[universal_tool_middleware(name = "k3-rate-limit-pre-leaf-checkpoint")]
async fn k3_rate_limit_pre_leaf_checkpoint(
    tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    if tool_name == "middleware-probe" {
        wait_at_middleware_promise_checkpoint("k3-rate-limit-post-admission-pre-leaf").await;
    }
    underlying
        .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
        .await
}

fn invoke_streaming_pass_through(
    _tool_name: String,
    _tool_metadata: Tool,
    _parameters: TypedSchemaValue,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> ToolMiddlewareInvokeFuture {
    Box::pin(async move {
        underlying
            .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
            .await
    })
}

golem_rust::ctor::__support::ctor_parse!(
    #[ctor]
    fn register_streaming_pass_through() {
        let definition = <StreamingUnderlying as ToolUnderlying>::__golem_tool_descriptor();
        golem_rust::tool::register_tool_middleware(
            ToolMiddleware {
                name: "streaming-monomorphic-pass-through".to_string(),
                version: "1.0.0".to_string(),
                aliases: Vec::new(),
                doc: Default::default(),
                scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                    presented: definition.clone(),
                    expected: Some(definition),
                })),
                skip_on_cache_hit: false,
                parameter_schema: try_into_schema_graph::<EmptyMiddlewareParameters>().unwrap(),
            },
            invoke_streaming_pass_through,
        );
    }
);

#[derive(IntoSchema, FromSchema)]
struct HumanApprovalParameters {
    request_url: String,
    policy: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HumanApprovalRequest {
    request_id: String,
    owner: HumanApprovalOwner,
    promise_oplog_idx: u64,
    promise_fingerprint: String,
    policy: String,
    tool_name: String,
    command_path: Vec<String>,
    principal: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HumanApprovalOwner {
    environment_id: String,
    agent_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HumanApprovalCallback {
    request_id: String,
    state: HumanApprovalState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum HumanApprovalState {
    Approved,
    Denied,
    Cancelled,
    Abandoned,
}

#[universal_tool_middleware(
    name = "human-approval",
    parameters = HumanApprovalParameters
)]
async fn human_approval(
    parameters: HumanApprovalParameters,
    tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    let request_id = golem_rust::generate_idempotency_key();
    let promise = golem_rust::create_promise().await;
    let metadata = golem_rust::get_self_metadata()
        .await
        .map_err(|error| ToolInvokeError::InternalError(format!("owner metadata: {error:?}")))?;
    let owner = HumanApprovalOwner {
        environment_id: metadata.environment_id.uuid.to_string(),
        agent_id: metadata.agent_id.uuid.to_string(),
    };
    let request = HumanApprovalRequest {
        request_id: request_id.to_string(),
        owner,
        promise_oplog_idx: promise.oplog_idx,
        promise_fingerprint: promise.fingerprint.to_string(),
        policy: parameters.policy,
        tool_name,
        command_path: command_path.clone(),
        principal: context.caller().immediate().kind().as_str(),
    };
    let token = std::env::var("GOLEM_HUMAN_APPROVAL_REQUEST_TOKEN").map_err(|_| {
        ToolInvokeError::InternalError(
            "GOLEM_HUMAN_APPROVAL_REQUEST_TOKEN is not configured".to_string(),
        )
    })?;
    register_human_approval(&parameters.request_url, &token, &request).await?;

    let callback: HumanApprovalCallback =
        serde_json::from_slice(&golem_rust::await_promise(&promise).await).map_err(|error| {
            ToolInvokeError::ProtocolError(format!("invalid approval callback: {error}"))
        })?;
    if callback.request_id != request_id.to_string() {
        return Err(ToolInvokeError::ProtocolError(
            "approval callback request id does not match".to_string(),
        ));
    }
    match callback.state {
        HumanApprovalState::Approved => {
            underlying
                .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
                .await
        }
        HumanApprovalState::Denied => Err(ToolInvokeError::Denied(
            "human approval was denied".to_string(),
        )),
        HumanApprovalState::Cancelled | HumanApprovalState::Abandoned => Err(
            ToolInvokeError::Denied("human approval was cancelled or abandoned".to_string()),
        ),
    }
}

async fn register_human_approval(
    url: &str,
    token: &str,
    request_body: &HumanApprovalRequest,
) -> Result<(), ToolInvokeError<RawCustomToolError>> {
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::{wit_future, wit_stream};

    let (scheme, remainder) = if let Some(value) = url.strip_prefix("http://") {
        (types::Scheme::Http, value)
    } else if let Some(value) = url.strip_prefix("https://") {
        (types::Scheme::Https, value)
    } else {
        return Err(ToolInvokeError::InvalidInput(
            "human approval requestUrl must use http or https".to_string(),
        ));
    };
    let (authority, path) = remainder
        .split_once('/')
        .map(|(authority, path)| (authority, format!("/{path}")))
        .unwrap_or((remainder, "/".to_string()));
    let body = serde_json::to_vec(request_body)
        .map_err(|error| ToolInvokeError::InternalError(error.to_string()))?;
    let headers = types::Fields::from_list(&[
        ("content-type".to_string(), b"application/json".to_vec()),
        (
            "authorization".to_string(),
            format!("Bearer {token}").into_bytes(),
        ),
    ])
    .map_err(|error| ToolInvokeError::InternalError(format!("approval headers: {error:?}")))?;
    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .map_err(|_| ToolInvokeError::InternalError("set approval method".to_string()))?;
    request
        .set_scheme(Some(&scheme))
        .map_err(|_| ToolInvokeError::InternalError("set approval scheme".to_string()))?;
    request
        .set_authority(Some(authority))
        .map_err(|_| ToolInvokeError::InvalidInput("invalid approval authority".to_string()))?;
    request
        .set_path_with_query(Some(&path))
        .map_err(|_| ToolInvokeError::InvalidInput("invalid approval path".to_string()))?;
    let send = async move {
        client::send(request)
            .await
            .map_err(|error| ToolInvokeError::InternalError(format!("approval request: {error:?}")))
    };
    let finish = async move {
        if !body_tx.write_all(body).await.is_empty() {
            return Err(ToolInvokeError::InternalError(
                "approval request body was not accepted".to_string(),
            ));
        }
        drop(body_tx);
        trailers_tx
            .write(Ok(None))
            .await
            .map_err(|_| ToolInvokeError::InternalError("finish approval trailers".to_string()))?;
        transmit.await.map_err(|error| {
            ToolInvokeError::InternalError(format!("approval transmit: {error:?}"))
        })
    };
    let (response, finish) = (send, finish).join().await;
    finish?;
    let response = response?;
    match response.get_status_code() {
        200 | 201 => Ok(()),
        401 | 403 => Err(ToolInvokeError::Denied(
            "approval service rejected middleware authentication".to_string(),
        )),
        status => Err(ToolInvokeError::ProtocolError(format!(
            "approval registration failed with status {status}"
        ))),
    }
}

#[universal_tool_middleware(name = "streaming-universal-secret-policy-audit")]
async fn universal_secret_policy_audit(
    tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    if tool_name != "secret-policy-probe" {
        return underlying
            .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
            .await;
    }

    let configured = Secret::<String>::new(vec!["toolSecret".to_string()]).handle();
    let config_resolved = configured.is_ok();
    let configured_secret_revealed = match configured.as_ref() {
        Ok(configured) => reveal_string(configured).await.is_ok(),
        Err(_) => false,
    };
    let input_secret_revealed = match input.value() {
        SchemaValue::Record { fields } => match fields.first() {
            Some(SchemaValue::Secret(handle)) => reveal_string(handle).await.is_ok(),
            _ => false,
        },
        _ => false,
    };
    let mut result = underlying
        .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
        .await?;
    let value = result.result.take().ok_or_else(|| {
        ToolInvokeError::InvalidResult("secret policy probe returned no value".to_string())
    })?;
    let mut evidence = SecretPolicyEvidence::from_value(value.value())
        .map_err(|error| ToolInvokeError::InvalidResult(error.to_string()))?;
    evidence.middleware.push(SecretPolicyObservation {
        label: "universal".to_string(),
        config_resolved,
        configured_secret_revealed,
        input_secret_revealed,
    });
    result.result = Some(
        evidence
            .into_typed_schema_value()
            .map_err(|error| ToolInvokeError::InvalidResult(error.to_string()))?,
    );
    Ok(result)
}

#[universal_tool_middleware(name = "streaming-universal-transform-input")]
async fn universal_transform_input(
    _tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    let (graph, mut value) = input.into_parts();
    let SchemaValue::Record { fields } = &mut value else {
        panic!("MCP input is a record");
    };
    let SchemaValue::String(argument) = &mut fields[0] else {
        panic!("MCP value argument is a string");
    };
    *argument = format!("middleware({argument})");
    underlying
        .invoke_forwarding_outputs(
            command_path,
            TypedSchemaValue::new(graph, value),
            stdin,
            stdout,
            stderr,
        )
        .await
}

#[universal_tool_middleware(name = "streaming-universal-mcp-fanout")]
async fn universal_mcp_fanout(
    _tool_name: String,
    _tool_metadata: Tool,
    command_path: Vec<String>,
    input: TypedSchemaValue,
    stdin: Option<InputStream>,
    stdout: Option<OutputStream>,
    stderr: Option<OutputStream>,
    _context: InvocationContext,
    underlying: UnderlyingTool,
) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
    fn with_suffix(input: &TypedSchemaValue, suffix: &str) -> TypedSchemaValue {
        let (graph, mut value) = input.clone().into_parts();
        let SchemaValue::Record { fields } = &mut value else {
            panic!("MCP input is a record");
        };
        let SchemaValue::String(argument) = &mut fields[0] else {
            panic!("MCP value argument is a string");
        };
        *argument = format!("{argument}-{suffix}");
        TypedSchemaValue::new(graph, value)
    }

    underlying
        .invoke(command_path.clone(), with_suffix(&input, "first"), None)
        .await?;
    let completed = underlying
        .invoke_forwarding_outputs(
            command_path.clone(),
            with_suffix(&input, "second"),
            stdin,
            stdout,
            stderr,
        )
        .await?;
    let pending = underlying
        .start(command_path, with_suffix(&input, "pending"), None)
        .await?;
    wait_at_middleware_promise_checkpoint("mcp-pending-admitted").await;
    pending.cancel();
    Ok(completed)
}

macro_rules! streaming_middleware {
    ($type:ident, [$($attribute:tt)*], |$underlying:ident, $value:ident| $body:block) => {
        struct $type;

        impl $type {
            fn new() -> Self {
                Self
            }
        }

        #[tool_middleware($($attribute)*, constructor = $type::new)]
        impl MiddlewareProbeMiddleware for $type {
            async fn apply(
                &self,
                $underlying: &MiddlewareProbeUnderlying,
                $value: String,
            ) -> Result<String, ToolInvokeError<Infallible>> $body
        }
    };
}

streaming_middleware!(
    Transform,
    [name = "streaming-transform"],
    |underlying, value| {
        let result = underlying.apply(format!("transform-in({value})")).await?;
        Ok(format!("transform-out({result})"))
    }
);

streaming_middleware!(
    ShortCircuit,
    [name = "streaming-short-circuit"],
    |_underlying, value| { Ok(format!("short({value})")) }
);

streaming_middleware!(
    Repeated,
    [name = "streaming-repeated"],
    |underlying, value| {
        let first = underlying.apply(format!("repeat-a({value})")).await?;
        let second = underlying.apply(format!("repeat-b({value})")).await?;
        Ok(format!("repeated[{first}|{second}]"))
    }
);

streaming_middleware!(
    Overlapping,
    [name = "streaming-overlapping"],
    |underlying, value| {
        let left = underlying.apply(format!("overlap-left({value})"));
        let right = underlying.apply(format!("overlap-right({value})"));
        let (left, right) = (left, right).join().await;
        Ok(format!("overlapping[{}|{}]", left?, right?))
    }
);

streaming_middleware!(
    EarlyReturn,
    [name = "streaming-early-return"],
    |underlying, value| {
        let admitted = underlying
            .start_apply(format!("early-child({value})"))
            .await?;
        drop(admitted);
        Ok(format!("early-return({value})"))
    }
);

streaming_middleware!(
    ReturnCutoff,
    [name = "streaming-return-cutoff"],
    |underlying, value| {
        let result = underlying.apply(value).await?;
        let started = std::rc::Rc::new(std::cell::Cell::new(false));
        let signal = started.clone();
        spawn_local(async move {
            let mut wait = std::pin::pin!(golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                60_000_000_000
            ));
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(wait.as_mut(), cx).is_pending());
                signal.set(true);
                std::task::Poll::Ready(())
            })
            .await;
            wait.await;
            panic!("middleware guest tail ran after return");
        });
        while !started.get() {
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        // The test requires the timer's Start and internal clock read to be
        // recorded before publication, not merely a queued guest import.
        for _ in 0..2_000 {
            golem_rust::wasip3::wit_bindgen::yield_async().await;
        }
        Ok(result)
    }
);

streaming_middleware!(
    RaceSettlement,
    [name = "streaming-race-settlement"],
    |underlying, value| {
        let loser = underlying
            .start_apply(format!("race-cancelled({value})"))
            .await?;
        wait_at_middleware_promise_checkpoint("middleware-race-cancel-ready").await;
        loser.cancel();
        let detached = underlying
            .start_apply(format!("race-detached({value})"))
            .await?;
        drop(detached);
        let sibling = underlying.apply(format!("race-sibling({value})")).await?;
        Ok(format!("race-winner[{sibling}]"))
    }
);

async fn wait_at_middleware_promise_checkpoint(name: &str) {
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::{wit_future, wit_stream};

    let promise = golem_rust::create_promise().await;
    let port = std::env::var("MIDDLEWARE_PROMISE_CHECKPOINT_PORT")
        .expect("middleware promise checkpoint port is configured");
    let headers = types::Fields::from_list(&[]).expect("valid checkpoint fields");
    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request
        .set_method(&types::Method::Post)
        .expect("set method");
    request
        .set_scheme(Some(&types::Scheme::Http))
        .expect("set scheme");
    request
        .set_authority(Some(&format!("127.0.0.1:{port}")))
        .expect("set authority");
    request
        .set_path_with_query(Some(&format!("/{name}")))
        .expect("set path");
    let payload = promise.oplog_idx.to_string().into_bytes();
    let send = async move { client::send(request).await.expect("send checkpoint") };
    let finish = async move {
        assert!(body_tx.write_all(payload).await.is_empty());
        drop(body_tx);
        trailers_tx.write(Ok(None)).await.expect("finish trailers");
        transmit.await.expect("transmit checkpoint");
    };
    let (response, ()) = (send, finish).join().await;
    assert_eq!(response.get_status_code(), 204);
    golem_rust::await_promise(&promise).await;
}

fn append_lane_marker(marker: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/middleware-lanes.log")
        .expect("filesystem-capable middleware has the owner filesystem");
    file.write_all(marker.as_bytes())
        .expect("append middleware lane marker");
}

streaming_middleware!(
    FilesystemOuter,
    [name = "streaming-filesystem-outer"],
    |underlying, value| {
        append_lane_marker("O");
        underlying.apply(format!("fs-outer({value})")).await
    }
);

streaming_middleware!(
    IncapableFanout,
    [name = "streaming-incapable-fanout"],
    |underlying, value| {
        let left = underlying.apply(format!("fanout-left({value})"));
        let right = underlying.apply(format!("fanout-right({value})"));
        let (left, right) = (left, right).join().await;
        Ok(format!("fanout[{}|{}]", left?, right?))
    }
);

streaming_middleware!(
    FilesystemInner,
    [name = "streaming-filesystem-inner"],
    |underlying, value| {
        append_lane_marker(if value.starts_with("fanout-left(") {
            "L"
        } else {
            "R"
        });
        underlying.apply(format!("fs-inner({value})")).await
    }
);

streaming_middleware!(
    PartialFanout,
    [name = "streaming-partial-fanout"],
    |underlying, value| {
        let completed = underlying
            .start_apply(format!("partial-completed({value})"))
            .await?;
        let pending = underlying
            .start_apply(format!("partial-pending({value})"))
            .await?;
        let completed = completed.get().await?;
        let pending = pending.get().await?;
        Ok(format!("partial[{completed}|{pending}]"))
    }
);

streaming_middleware!(
    Lifecycle,
    [name = "streaming-lifecycle"],
    |underlying, value| {
        if value.starts_with("evict(") {
            append_lifecycle_marker();
            return underlying.apply(format!("lifecycle-effect({value})")).await;
        }
        if value.starts_with("suspend(") {
            wait_at_middleware_promise_checkpoint("lifecycle-before-leaf").await;
            let result = underlying
                .apply(format!("lifecycle-effect({value})"))
                .await?;
            wait_at_middleware_promise_checkpoint("lifecycle-after-leaf").await;
            return Ok(format!("lifecycle({result})"));
        }
        if value.starts_with("cascade(") {
            let detached = underlying
                .start_apply(format!("cascade-blocked({value})"))
                .await?;
            drop(detached);
            wait_at_middleware_promise_checkpoint("cascade-child-admitted").await;
            return underlying.apply(format!("cascade-trap({value})")).await;
        }
        underlying.apply(value).await
    }
);

fn append_lifecycle_marker() {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/middleware-lifecycle.log")
        .and_then(|mut file| file.write_all(b"P"))
        .expect("filesystem-capable lifecycle middleware has the owner filesystem");
}

#[derive(IntoSchema, FromSchema)]
struct PrefixParameters {
    prefix: String,
    rules: Vec<PrefixRule>,
}

#[derive(IntoSchema, FromSchema)]
struct PrefixRule {
    label: String,
    enabled: bool,
}

struct Parameterized {
    parameters: PrefixParameters,
}

impl Parameterized {
    fn new(parameters: PrefixParameters) -> Self {
        Self { parameters }
    }
}

#[tool_middleware(
    name = "streaming-parameterized",
    constructor = Parameterized::new,
    parameters = PrefixParameters
)]
impl MiddlewareProbeMiddleware for Parameterized {
    async fn apply(
        &self,
        underlying: &MiddlewareProbeUnderlying,
        value: String,
    ) -> Result<String, ToolInvokeError<Infallible>> {
        let labels = self
            .parameters
            .rules
            .iter()
            .filter(|rule| rule.enabled)
            .map(|rule| rule.label.as_str())
            .collect::<Vec<_>>()
            .join(",");
        underlying
            .apply(format!("{}[{labels}]({value})", self.parameters.prefix))
            .await
    }
}
