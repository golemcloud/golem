// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

use futures::{
    FutureExt,
    future::{AbortHandle, Abortable, Either, LocalBoxFuture, select},
};
use golem_rust::wasip3::wit_bindgen::rt::async_support::block_on;
use golem_rust::{
    bindings::golem::tool::{host, streams},
    golem_schema::tool::{
        process::{
            ParsedProcessCommand, command_line_error, parse_command, render_custom_error,
            render_result,
        },
        wit::decode_tool,
    },
    schema::wit::wire::{RpcError, SchemaValueTree},
};
use rquickjs::{
    Class, Ctx, Exception, Function, IntoJs, JsLifetime, Object, TypedArray, Value,
    class::Trace,
    convert::List,
    module::{Declarations, Exports, ModuleDef},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

type Reader = wit_bindgen::StreamReader<host::ByteStreamItem>;
/// The structured terminal of a tool call: its result value, or `None` when it declares none.
type Terminal = Result<Option<SchemaValueTree>, RpcError>;

fn error(ctx: &Ctx<'_>, message: impl std::fmt::Display) -> rquickjs::Error {
    Exception::throw_message(ctx, &message.to_string())
}

struct Command {
    name: String,
    path: Vec<String>,
    input: golem_rust::TypedSchemaValue,
    stdin: bool,
    stdout: bool,
    stderr: bool,
    status: bool,
    /// The declared result of the command.
    result: Option<Box<golem_rust::SchemaGraph>>,
    /// The call runs a shell command through `bash run`, whose result carries its exit code.
    shell: bool,
    errors: BTreeMap<String, u8>,
}

#[derive(Clone, Trace, JsLifetime)]
#[rquickjs::class]
pub struct Prepared {
    #[qjs(skip_trace)]
    inner: Rc<Command>,
}

struct InputState {
    writer: RefCell<Option<Rc<host::ToolStdinWriter>>>,
    source: RefCell<Option<host::ToolStdin>>,
    closed: RefCell<Option<host::ToolStdinClosed>>,
    bytes: RefCell<Option<Vec<u8>>>,
}

#[derive(Clone, Trace, JsLifetime)]
#[rquickjs::class]
pub struct Input {
    #[qjs(skip_trace)]
    inner: Rc<InputState>,
}

struct OutputState {
    target: RefCell<Option<host::ToolOutput>>,
    reader: RefCell<Option<Reader>>,
    max: Option<usize>,
    ended: Cell<bool>,
    reading: Cell<bool>,
}

#[derive(Clone, Trace, JsLifetime)]
#[rquickjs::class]
pub struct Output {
    #[qjs(skip_trace)]
    inner: Rc<OutputState>,
}

struct Call {
    future: RefCell<Option<LocalBoxFuture<'static, Terminal>>>,
    cancel: AbortHandle,
    command: Rc<Command>,
    input: Option<Rc<InputState>>,
    stdout: Option<Rc<OutputState>>,
    stderr: Option<Rc<OutputState>>,
    completed: Cell<bool>,
    collecting: Cell<bool>,
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.completed.get() {
            self.cancel.abort();
        }
    }
}

#[derive(Clone, Trace, JsLifetime)]
#[rquickjs::class]
pub struct Process {
    #[qjs(skip_trace)]
    inner: Option<Rc<Call>>,
}

fn output<'js>(
    ctx: &Ctx<'js>,
    code: u8,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    object.set("exitCode", code)?;
    object.set("stdout", TypedArray::new(ctx.clone(), stdout)?)?;
    object.set("stderr", TypedArray::new(ctx.clone(), stderr)?)?;
    Ok(object)
}

#[rquickjs::function]
fn prepare_command<'js>(
    ctx: Ctx<'js>,
    name: String,
    args: Vec<String>,
    variables: Vec<List<(String, String)>>,
    shell: bool,
) -> rquickjs::Result<Value<'js>> {
    let Some(registered) = block_on(host::get_tool(name.clone())) else {
        return Ok(Value::new_undefined(ctx));
    };
    let tool =
        decode_tool(registered.definition).map_err(|_| error(&ctx, "invalid tool metadata"))?;
    let parsed = parse_command(
        &tool,
        &args,
        &variables
            .into_iter()
            .map(|entry| entry.0)
            .collect::<HashMap<_, _>>(),
    );
    let object = Object::new(ctx.clone())?;
    match parsed {
        Ok(ParsedProcessCommand::Invoke {
            command_path,
            input,
            stdin,
            stdout,
            stderr,
            result_is_status,
            result,
            errors,
        }) => {
            object.set("tag", "invoke")?;
            let spec = Object::new(ctx.clone())?;
            spec.set("stdin", stdin)?;
            spec.set("stdout", stdout)?;
            spec.set("stderr", stderr)?;
            spec.set("commandPath", command_path.clone())?;
            spec.set(
                "input",
                Prepared {
                    inner: Rc::new(Command {
                        name,
                        path: command_path,
                        input: *input,
                        stdin,
                        stdout,
                        stderr,
                        status: result_is_status,
                        result,
                        shell,
                        errors,
                    }),
                },
            )?;
            object.set("val", spec)?;
        }
        result => {
            object.set("tag", "output")?;
            let rendered = match result {
                Ok(ParsedProcessCommand::Help(text)) => output(&ctx, 0, text.into_bytes(), vec![])?,
                Err(message) => output(
                    &ctx,
                    2,
                    vec![],
                    format!("{}\n", command_line_error(message)).into_bytes(),
                )?,
                _ => unreachable!(),
            };
            object.set("val", rendered)?;
        }
    }
    object.into_js(&ctx)
}

#[rquickjs::function]
fn create_input(ctx: Ctx<'_>, bytes: Option<TypedArray<'_, u8>>) -> rquickjs::Result<Input> {
    let bytes = bytes
        .map(|bytes| {
            // SAFETY: the bytes are copied before any JavaScript runs.
            unsafe { bytes.as_bytes() }
                .map(Vec::from)
                .ok_or_else(|| error(&ctx, "detached stdin buffer"))
        })
        .transpose()?;
    let (writer, source, closed) = block_on(host::create_stdin());
    let closed = if bytes.is_some() {
        drop(closed);
        None
    } else {
        Some(closed)
    };
    Ok(Input {
        inner: Rc::new(InputState {
            writer: RefCell::new(Some(Rc::new(writer))),
            source: RefCell::new(Some(source)),
            closed: RefCell::new(closed),
            bytes: RefCell::new(bytes),
        }),
    })
}

#[rquickjs::function]
fn create_output(max: Option<f64>) -> Output {
    let (target, reader) = block_on(host::create_output());
    // JavaScript limits can exceed a 32-bit usize; any limit beyond it is unbounded.
    let max = max.map(|max| {
        if max.is_finite() && max >= 0.0 {
            usize::try_from(max as u64).unwrap_or(usize::MAX)
        } else {
            usize::MAX
        }
    });
    Output {
        inner: Rc::new(OutputState {
            target: RefCell::new(Some(target)),
            reader: RefCell::new(Some(reader)),
            max,
            ended: Cell::new(false),
            reading: Cell::new(false),
        }),
    }
}

#[rquickjs::function]
fn invoke(
    ctx: Ctx<'_>,
    prepared: Prepared,
    input: Option<Input>,
    stdout: Option<Output>,
    stderr: Option<Output>,
) -> rquickjs::Result<Process> {
    let command = prepared.inner;
    if command.stdin != input.is_some()
        || command.stdout != stdout.is_some()
        || command.stderr != stderr.is_some()
    {
        return Err(error(&ctx, "invalid tool process attachments"));
    }
    let value = golem_rust::encode_typed_schema_value(&command.input)
        .map_err(|_| error(&ctx, "invalid canonical input"))?;
    let input = input.map(|input| input.inner);
    let stdout = stdout.map(|output| output.inner);
    let stderr = stderr.map(|output| output.inner);
    let source = input
        .as_ref()
        .and_then(|input| input.source.borrow_mut().take());
    let stdout_target = stdout
        .as_ref()
        .and_then(|output| output.target.borrow_mut().take());
    let stderr_target = stderr
        .as_ref()
        .and_then(|output| output.target.borrow_mut().take());
    if command.stdin != source.is_some()
        || command.stdout != stdout_target.is_some()
        || command.stderr != stderr_target.is_some()
    {
        return Err(error(&ctx, "tool process attachment already used"));
    }
    let rpc =
        host::ToolRpc::create(&command.name).map_err(|reason| rejected(&ctx, &command, reason))?;
    let (cancel, registration) = AbortHandle::new_pair();
    let path = command.path.clone();
    let future = async move {
        Abortable::new(
            rpc.invoke_and_await(path, value, source, stdout_target, stderr_target),
            registration,
        )
        .await
        .unwrap_or(Err(RpcError::Cancelled("Cancelled".into())))
    }
    .boxed_local();
    Ok(Process {
        inner: Some(Rc::new(Call {
            future: RefCell::new(Some(future)),
            cancel,
            command,
            input,
            stdout,
            stderr,
            completed: Cell::new(false),
            collecting: Cell::new(false),
        })),
    })
}

/// A call the host rejects before it starts completes with the rendered exit code.
fn rejected(ctx: &Ctx<'_>, command: &Command, reason: RpcError) -> rquickjs::Error {
    let (code, message, _) = rpc_error(reason, &command.errors);
    let value = match Object::new(ctx.clone()).and_then(|value| {
        value.set("tag", "rejected")?;
        value.set(
            "rendered",
            output(ctx, code, vec![], format!("{message}\n").into_bytes())?,
        )?;
        Ok(value)
    }) {
        Ok(value) => value,
        Err(error) => return error,
    };
    ctx.throw(value.into_value())
}

#[rquickjs::function]
fn cancel(process: Process) {
    if let Some(call) = process.inner
        && !call.completed.get()
    {
        call.cancel.abort();
    }
}

#[rquickjs::function]
fn dispose_process(process: Class<'_, Process>) {
    process.borrow_mut().inner.take();
}

fn write_error(ctx: &Ctx<'_>, reason: streams::StreamWriteError) -> rquickjs::Error {
    let value = match Object::new(ctx.clone()).and_then(|value| {
        value.set(
            "tag",
            match reason {
                streams::StreamWriteError::Closed(_) => "closed",
                streams::StreamWriteError::ConcurrentOperation => "concurrent-operation",
            },
        )?;
        Ok(value)
    }) {
        Ok(value) => value,
        Err(error) => return error,
    };
    ctx.throw(value.into_value())
}

#[rquickjs::function]
async fn write<'js>(
    ctx: Ctx<'js>,
    input: Input,
    bytes: TypedArray<'js, u8>,
) -> rquickjs::Result<()> {
    // SAFETY: the bytes are copied before any JavaScript runs.
    let bytes = unsafe { bytes.as_bytes() }
        .ok_or_else(|| error(&ctx, "detached stdin buffer"))?
        .to_vec();
    let writer = input
        .inner
        .writer
        .borrow()
        .clone()
        .ok_or_else(|| error(&ctx, "stdin closed"))?;
    for chunk in bytes.chunks(32 * 1024) {
        writer
            .write(chunk.to_vec())
            .await
            .map_err(|reason| write_error(&ctx, reason))?;
    }
    Ok(())
}

#[rquickjs::function]
async fn finish(ctx: Ctx<'_>, input: Input, failed: bool) -> rquickjs::Result<()> {
    let writer = input.inner.writer.borrow_mut().take();
    if let Some(writer) = writer {
        let result = if failed {
            writer.fail(streams::ByteStreamFailure::Abandoned).await
        } else {
            writer.finish().await
        };
        result.map_err(|reason| write_error(&ctx, reason))?;
    }
    Ok(())
}

#[rquickjs::function]
async fn wait_input_closed(input: Input) {
    let closed = input.inner.closed.borrow_mut().take();
    if let Some(closed) = closed {
        closed.wait().await;
    }
}

#[rquickjs::function]
fn dispose_input(input: Input, part: String) {
    match part.as_str() {
        "writer" => {
            input.inner.writer.borrow_mut().take();
        }
        "source" => {
            input.inner.source.borrow_mut().take();
        }
        "closed" => {
            input.inner.closed.borrow_mut().take();
        }
        _ => {}
    }
}

#[rquickjs::function]
fn dispose_output(output: Output, target: bool) {
    if target {
        output.inner.target.borrow_mut().take();
    } else {
        output.inner.ended.set(true);
        output.inner.reader.borrow_mut().take();
    }
}

struct ReadGuard {
    output: Rc<OutputState>,
    reader: Option<Reader>,
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.output.reading.set(false);
        if !self.output.ended.get() {
            *self.output.reader.borrow_mut() = self.reader.take();
        }
    }
}

#[rquickjs::function]
async fn read_output<'js>(
    ctx: Ctx<'js>,
    output: Output,
) -> rquickjs::Result<Option<TypedArray<'js, u8>>> {
    if output.inner.ended.get() {
        return Ok(None);
    }
    if output.inner.reading.replace(true) {
        return Err(error(&ctx, "concurrent output read"));
    }
    let reader = output.inner.reader.borrow_mut().take();
    let mut guard = ReadGuard {
        output: output.inner,
        reader,
    };
    let Some(reader) = guard.reader.as_mut() else {
        return Err(error(&ctx, "output reader unavailable"));
    };
    match reader.next().await {
        Some(Ok(bytes)) => Ok(Some(TypedArray::new(ctx, bytes)?)),
        Some(Err(reason)) => {
            guard.output.ended.set(true);
            let value = Object::new(ctx.clone())?;
            value.set(
                "tag",
                if matches!(reason, streams::ByteStreamFailure::Cancelled) {
                    "cancelled"
                } else {
                    "failed"
                },
            )?;
            Err(ctx.throw(value.into_value()))
        }
        None => {
            guard.output.ended.set(true);
            Ok(None)
        }
    }
}

#[derive(Default)]
struct Collected {
    bytes: Vec<u8>,
    overflow: bool,
    failure: Option<&'static str>,
}

async fn drain<'js>(
    output: Option<Rc<OutputState>>,
    cancel: &AbortHandle,
    forward: Option<(&Ctx<'js>, &Function<'js>)>,
) -> Collected {
    let mut result = Collected::default();
    let Some(output) = output else {
        return result;
    };
    let reader = output.reader.borrow_mut().take();
    let Some(mut reader) = reader else {
        return result;
    };
    while let Some(item) = reader.next().await {
        match item {
            Ok(chunk) => {
                if let Some((ctx, forward)) = forward {
                    let accepted = TypedArray::new(ctx.clone(), chunk)
                        .and_then(|chunk| forward.call::<_, bool>((chunk,)));
                    if !matches!(accepted, Ok(true)) {
                        if matches!(accepted, Err(rquickjs::Error::Exception)) {
                            ctx.catch();
                        }
                        result.failure = Some("failed");
                        cancel.abort();
                        break;
                    }
                } else if let Some(max) = output.max {
                    let remaining = max - result.bytes.len();
                    result
                        .bytes
                        .extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    if chunk.len() > remaining {
                        result.overflow = true;
                        cancel.abort();
                        break;
                    }
                }
            }
            Err(reason) => {
                result.failure = Some(if matches!(reason, streams::ByteStreamFailure::Cancelled) {
                    "cancelled"
                } else {
                    "failed"
                });
                break;
            }
        }
    }
    result
}

fn rpc_error(error: RpcError, declared: &BTreeMap<String, u8>) -> (u8, String, &'static str) {
    use golem_rust::schema::wit::wire::{AgentError, ToolError};
    match error {
        RpcError::Cancelled(message) => (130, message, "cancelled"),
        RpcError::RemoteToolError(ToolError::Cancelled) => {
            (130, "tool invocation was cancelled".into(), "cancelled")
        }
        RpcError::RemoteAgentError(AgentError::Cancelled) => {
            (130, "invocation was cancelled".into(), "cancelled")
        }
        RpcError::Denied(message) => (3, message, "denied"),
        RpcError::NotFound(message) => (127, message, "not-found"),
        RpcError::RemoteToolError(
            ToolError::InvalidInput(message) | ToolError::ConstraintViolation(message),
        ) => (2, message, "remote-tool-error"),
        RpcError::RemoteToolError(ToolError::CustomError(custom)) => {
            let payload = golem_rust::decode_typed_schema_value_owned(custom.payload).ok();
            let (code, message) = render_custom_error(&custom.name, payload.as_ref(), declared);
            (code, message, "remote-tool-error")
        }
        RpcError::ProtocolError(message)
        | RpcError::RemoteInternalError(message)
        | RpcError::Conflict(message)
        | RpcError::ReentrantCall(message)
        | RpcError::ResourceExhausted(message) => (1, message, "rpc-error"),
        RpcError::RemoteAgentError(_)
        | RpcError::RemoteToolError(
            ToolError::InvalidToolName(_)
            | ToolError::InvalidCommandPath(_)
            | ToolError::InvalidResult(_),
        ) => (1, "tool call failed".into(), "rpc-error"),
    }
}

struct Collection {
    terminal: Terminal,
    pumped: Result<(), &'static str>,
    stdout: Collected,
    stderr: Collected,
    timed_out: bool,
}

async fn collect_inner<'js>(
    call: Rc<Call>,
    timeout: Option<u64>,
    collect_outputs: bool,
    ctx: &Ctx<'js>,
    forward: [Option<&Function<'js>>; 2],
) -> Result<Collection, &'static str> {
    if call.collecting.replace(true) {
        return Err("tool process collection already started");
    }
    let pump = async {
        if let Some(input) = &call.input {
            let bytes = input.bytes.borrow_mut().take();
            if let Some(bytes) = bytes {
                let writer = input.writer.borrow_mut().take();
                if let Some(writer) = writer {
                    let failure = |reason| match reason {
                        streams::StreamWriteError::Closed(_) => "closed",
                        _ => "failed",
                    };
                    for chunk in bytes.chunks(32 * 1024) {
                        writer.write(chunk.to_vec()).await.map_err(failure)?;
                    }
                    writer.finish().await.map_err(failure)?;
                }
            }
        }
        Ok::<_, &'static str>(())
    };
    let mut timed_out = false;
    let outputs = async {
        if collect_outputs {
            futures::join!(
                drain(
                    call.stdout.clone(),
                    &call.cancel,
                    forward[0].map(|f| (ctx, f))
                ),
                drain(
                    call.stderr.clone(),
                    &call.cancel,
                    forward[1].map(|f| (ctx, f))
                )
            )
        } else {
            (Collected::default(), Collected::default())
        }
    };
    let future = call
        .future
        .borrow_mut()
        .take()
        .ok_or("tool process already collected")?;
    let collected = async { futures::join!(future, pump, outputs) };
    let (terminal, pumped, (stdout, stderr)) = if let Some(timeout) = timeout {
        let wait = golem_rust::wasip3::clocks::monotonic_clock::wait_for(
            timeout.saturating_mul(1_000_000),
        );
        match select(collected.boxed_local(), wait.boxed_local()).await {
            Either::Left((result, _)) => result,
            Either::Right((_, collected)) => {
                timed_out = true;
                call.cancel.abort();
                collected.await
            }
        }
    } else {
        collected.await
    };
    call.completed.set(true);
    Ok(Collection {
        terminal,
        pumped,
        stdout,
        stderr,
        timed_out,
    })
}

fn render_collection<'js>(
    ctx: Ctx<'js>,
    call: &Call,
    collection: Collection,
) -> rquickjs::Result<Object<'js>> {
    let Collection {
        terminal,
        pumped,
        stdout,
        stderr,
        timed_out,
    } = collection;
    let result = Object::new(ctx.clone())?;
    let (rendered, tag, failure) = match terminal {
        Ok(value) => {
            let rendered = value
                .map(golem_rust::decode_schema_value)
                .transpose()
                .map_err(|_| "invalid tool result".to_string())
                .and_then(|value| {
                    // Bash streams the script's output, so the shell's result is rendered
                    // although `run` declares stdout: it carries the exit code.
                    let output_on_stdout = call.command.stdout && !call.command.shell;
                    render_result(
                        output_on_stdout,
                        call.command.status,
                        call.command.result.as_deref(),
                        value.as_ref(),
                    )
                });
            match rendered {
                Ok(rendered) => (
                    output(
                        &ctx,
                        rendered.exit_code,
                        rendered.stdout.unwrap_or_default(),
                        vec![],
                    )?,
                    "ok",
                    None,
                ),
                Err(message) => (
                    output(&ctx, 1, vec![], format!("{message}\n").into_bytes())?,
                    "ok",
                    None,
                ),
            }
        }
        Err(reason) => {
            let (code, message, reason) = rpc_error(reason, &call.command.errors);
            (
                output(&ctx, code, vec![], format!("{message}\n").into_bytes())?,
                "err",
                Some(reason),
            )
        }
    };
    result.set("tag", tag)?;
    if let Some(failure) = failure {
        let value = Object::new(ctx.clone())?;
        value.set("tag", failure)?;
        result.set("val", value)?;
    }
    result.set("rendered", rendered)?;
    let collected = Object::new(ctx.clone())?;
    collected.set("result", result)?;
    collected.set("timedOut", timed_out)?;
    // A stdin failure is its own: a tool that finished without reading all of its
    // input closes stdin, which Node reports as EPIPE with the exit status kept.
    if let Err(reason) = pumped
        && failure.is_none()
    {
        let stdin = Object::new(ctx.clone())?;
        let value = Object::new(ctx.clone())?;
        value.set("tag", reason)?;
        stdin.set("failure", value)?;
        collected.set("stdin", stdin)?;
    }
    for (name, stream) in [("stdout", stdout), ("stderr", stderr)] {
        let object = Object::new(ctx.clone())?;
        object.set("bytes", TypedArray::new(ctx.clone(), stream.bytes)?)?;
        object.set("overflow", stream.overflow)?;
        if let Some(failure) = stream.failure {
            let value = Object::new(ctx.clone())?;
            value.set("tag", failure)?;
            object.set("failure", value)?;
        }
        collected.set(name, object)?;
    }
    Ok(collected)
}

#[rquickjs::function]
fn collect_sync<'js>(
    ctx: Ctx<'js>,
    process: Process,
    timeout: Option<u64>,
    stdout: Option<Function<'js>>,
    stderr: Option<Function<'js>>,
) -> rquickjs::Result<Object<'js>> {
    let call = process
        .inner
        .ok_or_else(|| error(&ctx, "tool process disposed"))?;
    let collected = block_on(collect_inner(
        call.clone(),
        timeout,
        true,
        &ctx,
        [stdout.as_ref(), stderr.as_ref()],
    ))
    .map_err(|message| error(&ctx, message))?;
    render_collection(ctx, &call, collected)
}

#[rquickjs::function]
async fn collect_async<'js>(ctx: Ctx<'js>, process: Process) -> rquickjs::Result<Object<'js>> {
    let call = process
        .inner
        .ok_or_else(|| error(&ctx, "tool process disposed"))?;
    let collected = collect_inner(call.clone(), None, false, &ctx, [None, None])
        .await
        .map_err(|message| error(&ctx, message))?;
    render_collection(ctx, &call, collected)
}

pub struct ToolProcessBridge;
impl ModuleDef for ToolProcessBridge {
    fn declare(decl: &Declarations) -> rquickjs::Result<()> {
        for name in [
            "prepareCommand",
            "createInput",
            "createOutput",
            "invoke",
            "cancel",
            "write",
            "finish",
            "waitInputClosed",
            "disposeInput",
            "disposeOutput",
            "disposeProcess",
            "collectSync",
            "collectAsync",
            "readOutput",
        ] {
            decl.declare(name)?;
        }
        Ok(())
    }
    fn evaluate<'js>(_: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
        exports.export("prepareCommand", js_prepare_command)?;
        exports.export("createInput", js_create_input)?;
        exports.export("createOutput", js_create_output)?;
        exports.export("invoke", js_invoke)?;
        exports.export("cancel", js_cancel)?;
        exports.export("write", js_write)?;
        exports.export("finish", js_finish)?;
        exports.export("waitInputClosed", js_wait_input_closed)?;
        exports.export("disposeInput", js_dispose_input)?;
        exports.export("disposeOutput", js_dispose_output)?;
        exports.export("disposeProcess", js_dispose_process)?;
        exports.export("collectSync", js_collect_sync)?;
        exports.export("collectAsync", js_collect_async)?;
        exports.export("readOutput", js_read_output)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_rust::IntoTypedSchemaValue;
    use golem_rust::schema::wit::wire::{AgentError, CustomToolError, ToolError};

    #[test]
    fn shared_rpc_failures_keep_process_exit_categories() {
        let cases = [
            (
                RpcError::Cancelled("Cancelled".into()),
                130,
                "Cancelled",
                "cancelled",
            ),
            (
                RpcError::RemoteToolError(ToolError::Cancelled),
                130,
                "tool invocation was cancelled",
                "cancelled",
            ),
            (RpcError::Denied("denied".into()), 3, "denied", "denied"),
            (
                RpcError::NotFound("missing".into()),
                127,
                "missing",
                "not-found",
            ),
            (
                RpcError::ProtocolError("protocol".into()),
                1,
                "protocol",
                "rpc-error",
            ),
            (
                RpcError::RemoteInternalError("internal".into()),
                1,
                "internal",
                "rpc-error",
            ),
            (
                RpcError::Conflict("conflict".into()),
                1,
                "conflict",
                "rpc-error",
            ),
            (
                RpcError::ReentrantCall("self call".into()),
                1,
                "self call",
                "rpc-error",
            ),
            (
                RpcError::ResourceExhausted("limit".into()),
                1,
                "limit",
                "rpc-error",
            ),
            (
                RpcError::RemoteAgentError(AgentError::Cancelled),
                130,
                "invocation was cancelled",
                "cancelled",
            ),
            (
                RpcError::RemoteAgentError(AgentError::InvalidInput("agent input".into())),
                1,
                "tool call failed",
                "rpc-error",
            ),
            (
                RpcError::RemoteToolError(ToolError::InvalidInput("tool input".into())),
                2,
                "tool input",
                "remote-tool-error",
            ),
            (
                RpcError::RemoteToolError(ToolError::ConstraintViolation("constraint".into())),
                2,
                "constraint",
                "remote-tool-error",
            ),
        ];
        for (error, code, message, category) in cases {
            assert_eq!(
                rpc_error(error, &BTreeMap::new()),
                (code, message.into(), category)
            );
        }
    }

    #[test]
    fn other_tool_protocol_failures_keep_the_generic_exit() {
        for error in [
            ToolError::InvalidToolName("missing".into()),
            ToolError::InvalidCommandPath(vec!["invalid".into()]),
            ToolError::InvalidResult("invalid".into()),
        ] {
            assert_eq!(
                rpc_error(RpcError::RemoteToolError(error), &BTreeMap::new()),
                (1, "tool call failed".into(), "rpc-error"),
            );
        }
    }

    #[test]
    fn custom_errors_keep_the_name_payload_and_declared_exit_status() {
        for (name, code) in [("declared", 42), ("unknown", 1)] {
            let payload = "bad value".to_string().into_typed_schema_value().unwrap();
            let error = RpcError::RemoteToolError(ToolError::CustomError(CustomToolError {
                name: name.into(),
                payload: golem_rust::encode_typed_schema_value_owned(payload).unwrap(),
            }));
            assert_eq!(
                rpc_error(error, &BTreeMap::from([("declared".into(), 42)])),
                (
                    code,
                    format!("tool error: {name}: \"bad value\""),
                    "remote-tool-error"
                ),
            );
        }
    }
}
