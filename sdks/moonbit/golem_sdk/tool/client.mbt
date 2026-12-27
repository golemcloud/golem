///|
#derive(Eq, Debug)
pub(all) enum RpcError {
  Protocol(String)
  Denied(String)
  NotFound(String)
  RemoteInternal(String)
  RemoteAgent(@types.AgentError)
  Conflict(String)
  Cancelled(String)
  ReentrantCall(String)
  ResourceExhausted(String)
}

///|
pub extend RpcError with Eq::{equal, not_equal}

///|
pub extend RpcError with Debug::{to_repr}

///|
pub(all) enum ToolError[E] {
  Rpc(RpcError)
  RemoteTool(RemoteToolError)
  Tool(E)
  UnknownToolError(String, @types.TypedSchemaValue)
}

///|
#derive(Eq, Debug)
pub(all) enum RemoteToolError {
  InvalidToolName(String)
  InvalidCommandPath(Array[String])
  InvalidInput(String)
  ConstraintViolation(String)
  InvalidResult(String)
}

///|
pub extend RemoteToolError with Eq::{equal, not_equal}

///|
pub extend RemoteToolError with Debug::{to_repr}

///|
fn release_optional_value(
  value : @model.TypedSchemaValue?,
  drops : @model.SchemaValueResourceDrops,
) -> Unit {
  match value {
    Some(value) => value.value.release_resources(drops)
    None => ()
  }
}

///|
pub(all) struct CollectedToolInvocation[T, E] {
  result : Result[T, ToolError[E]]
  stdout : Result[Bytes?, ToolStreamError]
  stderr : Result[Bytes?, ToolStreamError]
}

///|
pub struct ToolInvocation[E] {
  priv observer : ToolInvocationObserver[E]
  priv stdout_source : @async-core.Stream[
    Result[FixedArray[Byte], @toolStreams.ByteStreamFailure],
  ]?
  priv stderr_source : @async-core.Stream[
    Result[FixedArray[Byte], @toolStreams.ByteStreamFailure],
  ]?
  stdout : @async-core.Stream[Byte]?
  stderr : @async-core.Stream[Byte]?
}

///|
priv struct ToolInvocationObserver[E] {
  cancel_operation : Ref[() -> Unit]
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?
  changed : @async-core.CondVar
  cached_result : Ref[Result[@toolCommon.InvocationResult, @types.RpcError]?]
  delivered_result : Ref[Result[@toolCommon.InvocationResult, ToolError[E]]?]
  detached : Ref[Bool]
  observing : Ref[Bool]
  disposed : Ref[Bool]
}

///|
async fn[E] ToolInvocationObserver::get(
  self : ToolInvocationObserver[E],
) -> Result[@toolCommon.InvocationResult, ToolError[E]] {
  self.observe()
  if self.detached.val {
    return Err(tool_protocol_error("result observer was detached"))
  }
  if self.delivered_result.val is Some(result) {
    return result
  }
  let result = match self.cached_result.val.unwrap() {
    Ok(result) => Ok(result)
    Err(error) => Err(map_wire_rpc_error(error, self.decode_error))
  }
  self.delivered_result.val = Some(result)
  result
}

///|
async fn[E] ToolInvocationObserver::observe(
  self : ToolInvocationObserver[E],
) -> Unit {
  if self.detached.val {
    return
  }
  while self.cached_result.val is None && !self.detached.val {
    self.changed.wait()
  }
  @async-core.check_cancellation()
}

///|
fn[E] ToolInvocationObserver::detach(self : ToolInvocationObserver[E]) -> Unit {
  if !self.detached.val {
    self.detached.val = true
    self.changed.broadcast()
    if !self.observing.val {
      self.dispose()
    }
  }
}

///|
fn[E] ToolInvocationObserver::dispose(self : ToolInvocationObserver[E]) -> Unit {
  if !self.disposed.val {
    self.disposed.val = true
    if self.delivered_result.val is None {
      match self.cached_result.val {
        Some(Ok(result)) => {
          if result.result is Some(payload) {
            @model.drop_wit_capabilities(payload.value)
          }
          if result.stdout is Some(stream) {
            stream.drop_sync()
          }
          if result.stderr is Some(stream) {
            stream.drop_sync()
          }
        }
        Some(Err(@types.RemoteToolError(@types.CustomError(error)))) =>
          @model.drop_wit_capabilities(error.payload.value)
        Some(
          Err(@types.RemoteAgentError(@types.AgentError::CustomError(payload))),
        ) => @model.drop_wit_capabilities(payload.value)
        _ => ()
      }
    }
    self.cached_result.val = None
    self.delivered_result.val = None
    self.cancel_operation.val = fn() {  }
  }
}

///|
pub struct TypedToolInvocation[T, E] {
  priv invocation : ToolInvocation[E]
  priv decode : (@toolCommon.InvocationResult) -> Result[T, ToolError[E]]
  priv terminal : Ref[Result[T, ToolError[E]]?]
  stdout : @async-core.Stream[Byte]?
  stderr : @async-core.Stream[Byte]?
}

///|
pub fn[T, E] typed_invocation(
  invocation : ToolInvocation[E],
  stdout : Bool,
  stderr : Bool,
  decode : (@toolCommon.InvocationResult) -> Result[T, ToolError[E]],
) -> Result[TypedToolInvocation[T, E], ToolError[E]] {
  if stdout && invocation.stdout is None {
    return Err(
      tool_protocol_error("tool invocation did not create declared stdout"),
    )
  }
  if stderr && invocation.stderr is None {
    return Err(
      tool_protocol_error("tool invocation did not create declared stderr"),
    )
  }
  Ok({
    invocation,
    decode,
    terminal: Ref(None),
    stdout: invocation.stdout,
    stderr: invocation.stderr,
  })
}

///|
pub fn[T, E] TypedToolInvocation::cancel(
  self : TypedToolInvocation[T, E],
) -> Unit {
  self.invocation.cancel()
}

///|
/// Stops observing the structured result without cancelling the accepted
/// invocation or closing its output streams.
pub fn[T, E] TypedToolInvocation::detach_result_observer(
  self : TypedToolInvocation[T, E],
) -> Unit {
  self.invocation.detach_result_observer()
}

///|
pub fn[T, E] TypedToolInvocation::drop(
  self : TypedToolInvocation[T, E],
) -> Unit {
  self.invocation.drop()
}

///|
pub async fn[T, E] TypedToolInvocation::get(
  self : TypedToolInvocation[T, E],
) -> Result[T, ToolError[E]] {
  if self.terminal.val is Some(result) {
    return result
  }
  let raw = self.invocation.get()
  if self.terminal.val is Some(result) {
    return result
  }
  let result = match raw {
    Err(error) => Err(error)
    Ok(result) => (self.decode)(result)
  }
  self.terminal.val = Some(result)
  result
}

///|
pub async fn[T, E] TypedToolInvocation::collect(
  self : TypedToolInvocation[T, E],
) -> CollectedToolInvocation[T, E] {
  collect_tool_channels(self.stdout, self.stderr, () => self.get())
}

///|
pub fn[E] ToolInvocation::cancel(self : ToolInvocation[E]) -> Unit {
  if self.observer.observing.val {
    (self.observer.cancel_operation.val)()
  }
}

///|
/// Stops observing the structured result without cancelling the accepted
/// invocation or closing its output streams.
pub fn[E] ToolInvocation::detach_result_observer(
  self : ToolInvocation[E],
) -> Unit {
  self.observer.detach()
}

///|
pub fn[E] ToolInvocation::stdout_stream(
  self : ToolInvocation[E],
) -> @async-core.Stream[Byte]? {
  self.stdout
}

///|
pub fn[E] ToolInvocation::stderr_stream(
  self : ToolInvocation[E],
) -> @async-core.Stream[Byte]? {
  self.stderr
}

///|
pub fn[E] ToolInvocation::drop(self : ToolInvocation[E]) -> Unit {
  self.observer.detach()
  match self.stdout_source {
    Some(source) => source.drop_sync()
    None => ()
  }
  match self.stderr_source {
    Some(source) => source.drop_sync()
    None => ()
  }
  match self.stdout {
    Some(stdout) => stdout.drop_sync()
    None => ()
  }
  match self.stderr {
    Some(stderr) => stderr.drop_sync()
    None => ()
  }
}

///|
pub async fn[E] ToolInvocation::get(
  self : ToolInvocation[E],
) -> Result[@toolCommon.InvocationResult, ToolError[E]] {
  self.observer.get()
}

///|
async fn collect_tool_output(
  stream : @async-core.Stream[Byte]?,
) -> Result[Bytes?, ToolStreamError] {
  try {
    let collected = match stream {
      None => None
      Some(stream) => {
        let bytes : Array[Byte] = []
        for ;; {
          match stream.read(65536) {
            None => break
            Some(chunk) => bytes.append(chunk)
          }
        }
        Some(Bytes::from_array(bytes))
      }
    }
    Ok(collected)
  } catch {
    ToolStreamError::Cancelled => Err(ToolStreamError::Cancelled)
    ToolStreamError::Abandoned => Err(ToolStreamError::Abandoned)
    ToolStreamError::ResourceExhausted =>
      Err(ToolStreamError::ResourceExhausted)
    ToolStreamError::Failed(message) => Err(ToolStreamError::Failed(message))
    error => Err(ToolStreamError::Failed(repr(error)))
  }
}

///|
async fn[T, E] collect_tool_result(
  get : async () -> Result[T, ToolError[E]],
) -> Result[T, ToolError[E]] {
  get() catch {
    error =>
      Err(tool_protocol_error("failed to observe tool result: \{repr(error)}"))
  }
}

///|
async fn[T, E] collect_tool_channels(
  stdout_stream : @async-core.Stream[Byte]?,
  stderr_stream : @async-core.Stream[Byte]?,
  get : async () -> Result[T, ToolError[E]],
) -> CollectedToolInvocation[T, E] {
  @async-core.with_task_group(async fn(group) {
    let stdout = group.spawn(() => collect_tool_output(stdout_stream))
    let stderr = group.spawn(() => collect_tool_output(stderr_stream))
    let result = collect_tool_result(get)
    let stdout = stdout.wait()
    let stderr = stderr.wait()
    select_collected_terminals(result, stdout, stderr)
  })
}

///|
/// Drains both outputs concurrently with the structured result. Ordinary
/// checked errors are retained in their corresponding outcome. Task
/// cancellation and runtime aborts remain outside the collected envelope.
pub async fn[E] ToolInvocation::collect(
  self : ToolInvocation[E],
) -> CollectedToolInvocation[@toolCommon.InvocationResult, E] {
  collect_tool_channels(self.stdout, self.stderr, () => self.get())
}

///|
fn[T, E] select_collected_terminals(
  result : Result[T, ToolError[E]],
  stdout : Result[Bytes?, ToolStreamError],
  stderr : Result[Bytes?, ToolStreamError],
) -> CollectedToolInvocation[T, E] {
  { result, stdout, stderr, }
}

///|
pub(all) struct ToolClient {
  rpc : @toolHost.ToolRpc
  priv active : Ref[Int32]
  priv dropped : Ref[Bool]
}

///|
pub fn ToolClient::new(tool_name : String) -> ToolClient {
  ToolClient::from_rpc(@toolHost.ToolRpc::tool_rpc(tool_name))
}

///|
fn ToolClient::from_rpc(rpc : @toolHost.ToolRpc) -> ToolClient {
  { rpc, active: Ref(0), dropped: Ref(false), }
}

///|
/// Reflected callers open the RPC resource through this fallible constructor.
pub fn[E] ToolClient::try_new(
  tool_name : String,
) -> Result[ToolClient, ToolError[E]] {
  match @toolHost.ToolRpc::create(tool_name) {
    Ok(rpc) => Ok(ToolClient::from_rpc(rpc))
    Err(error) => Err(map_rpc_error(error, fn(_name, _value) { None }))
  }
}

///|
/// Creates a client for a presented descriptor while routing calls by the
/// registered leaf tool identity.
pub fn ToolClient::for_definition(
  lookup_name : String,
  _definition : @toolCommon.Tool,
) -> ToolClient {
  ToolClient::new(lookup_name)
}

///|
pub fn ToolClient::from_registered(
  tool : @toolHost.RegisteredTool,
) -> ToolClient {
  ToolClient::for_definition(tool.lookup_name, tool.definition)
}

///|
pub fn ToolClient::drop(self : ToolClient) -> Unit {
  if !self.dropped.val {
    self.dropped.val = true
    if self.active.val == 0 {
      self.rpc.drop()
    }
  }
}

///|
pub async fn[E] ToolClient::start(
  self : ToolClient,
  command_path : Array[String],
  input : @types.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
  stdout : Bool,
  stderr : Bool,
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?,
) -> Result[ToolInvocation[E], ToolError[E]] {
  guard !self.dropped.val else {
    return Err(tool_protocol_error("tool client was dropped"))
  }
  let wire_stdin = prepare_stdin(stdin)
  let (wire_stdout, stdout_source) = if stdout {
    let (target, stream) = @toolHost.create_output()
    (Some(target), Some(stream))
  } else {
    (None, None)
  }
  let (wire_stderr, stderr_source) = if stderr {
    let (target, stream) = @toolHost.create_output()
    (Some(target), Some(stream))
  } else {
    (None, None)
  }
  let observer : ToolInvocationObserver[E] = {
    cancel_operation: Ref(fn() {  }),
    decode_error,
    changed: @async-core.CondVar(),
    cached_result: Ref(None),
    delivered_result: Ref(None),
    detached: Ref(false),
    observing: Ref(true),
    disposed: Ref(false),
  }
  let entered = @async-core.CondVar()
  let started = Ref(false)
  self.active.val += 1
  observer.cancel_operation.val = @async-core.spawn_cancellable_component_task(async fn() {
    defer {
      self.active.val -= 1
      if self.dropped.val && self.active.val == 0 {
        self.rpc.drop()
      }
      observer.observing.val = false
      if observer.cached_result.val is None {
        observer.cached_result.val = Some(
          Err(@types.Cancelled("tool invocation was cancelled")),
        )
      }
      observer.changed.broadcast()
      if observer.detached.val {
        observer.dispose()
      }
    }
    started.val = true
    entered.broadcast()
    observer.cached_result.val = Some(
      self.rpc.invoke_and_await(
        command_path, input, wire_stdin, wire_stdout, wire_stderr,
      ),
    )
  })
  errdefer {
    observer.detach()
    if stdout_source is Some(source) {
      source.drop_sync()
    }
    if stderr_source is Some(source) {
      source.drop_sync()
    }
  }
  while !started.val {
    entered.wait()
  }
  let output = stdout_source.map(stream => invocation_stdout(stream, fn() {  }))
  let error_output = stderr_source.map(stream => {
    invocation_stdout(stream, fn() {  })
  })
  Ok({
    observer,
    stdout_source,
    stderr_source,
    stdout: output,
    stderr: error_output,
  })
}

///|
pub async fn[E] ToolClient::trigger(
  self : ToolClient,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
  expected~ : @rpc.ToolResultDecoder? = None,
) -> Result[
  @rpc.Invocation[Result[InvocationResult, ToolError[E]]],
  ToolError[E],
] {
  let wire_input = try {
    errdefer {
      release_failed_tool_input(input, @model_host.resource_drops())
      match stdin {
        Some(stream) => stream.drop_sync()
        None => ()
      }
    }
    @model.typed_schema_value_to_wit_async(input)
  } catch {
    e =>
      return Err(tool_protocol_error("failed to encode tool input: \{Repr(e)}"))
  }
  let accepted = self.trigger_wire(
    command_path,
    wire_input,
    stdin,
    fn(_, _) -> Result[NoToolError, String]? { None },
    result => Ok(result),
    expected~,
  )
  model_accepted_invocation(accepted, decode_error)
}

///|
pub async fn[E] ToolClient::invoke_and_await(
  self : ToolClient,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
) -> Result[InvocationResult, ToolError[E]] {
  invoke_and_await(self.rpc, command_path, input, stdin, decode_error)
}

///|
pub async fn[E : @schema.FromSchema] ToolClient::invoke_and_await_payload_error(
  self : ToolClient,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
) -> Result[InvocationResult, ToolError[E]] {
  invoke_and_await_payload_error(self.rpc, command_path, input, stdin)
}

///|
#alias(invoke_and_await_function_error)
pub async fn[E : ToolErrorSchema] ToolClient::invoke_and_await_tool_error(
  self : ToolClient,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
) -> Result[InvocationResult, ToolError[E]] {
  invoke_and_await_tool_error(self.rpc, command_path, input, stdin)
}

///|
#alias(invoke_and_await_no_function_error)
pub async fn ToolClient::invoke_and_await_no_tool_error(
  self : ToolClient,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
) -> Result[InvocationResult, ToolError[NoToolError]] {
  invoke_and_await_no_tool_error(self.rpc, command_path, input, stdin)
}

///|
pub async fn[E] invoke_and_await(
  rpc : @toolHost.ToolRpc,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
) -> Result[InvocationResult, ToolError[E]] {
  let wire_input = try {
    errdefer {
      release_failed_tool_input(input, @model_host.resource_drops())
      match stdin {
        Some(stdin) => stdin.drop_sync()
        None => ()
      }
    }
    @model.typed_schema_value_to_wit_async(input)
  } catch {
    e =>
      return Err(tool_protocol_error("failed to encode tool input: \{Repr(e)}"))
  }
  let wire_stdin = prepare_stdin(stdin)
  let wire_result = rpc.invoke_and_await(
    command_path,
    wire_input,
    wire_stdin,
    None,
    None,
  )
  let wire_result = match wire_result {
    Ok(result) => result
    Err(e) => return Err(map_rpc_error(e, decode_error))
  }
  decode_invocation_result(wire_result)
}

///|
/// Rolls back a tool input that was not sent. The host never took the
/// caller's permission cards, so they stay with their holders.
fn release_failed_tool_input(
  input : @model.TypedSchemaValue,
  drops : @model.SchemaValueResourceDrops,
) -> Unit {
  input.value.rollback_input_resources(drops)
}

///|
pub async fn[E : @schema.FromSchema] invoke_and_await_payload_error(
  rpc : @toolHost.ToolRpc,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
) -> Result[InvocationResult, ToolError[E]] {
  invoke_and_await(rpc, command_path, input, stdin, fn(_name, value) {
    Some(decode_custom_tool_error(value))
  })
}

///|
#alias(invoke_and_await_function_error)
pub async fn[E : ToolErrorSchema] invoke_and_await_tool_error(
  rpc : @toolHost.ToolRpc,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
) -> Result[InvocationResult, ToolError[E]] {
  invoke_and_await(rpc, command_path, input, stdin, fn(name, value) {
    @toolCore.decode_named_tool_error(name, value)
  })
}

///|
#alias(invoke_and_await_no_function_error)
pub async fn invoke_and_await_no_tool_error(
  rpc : @toolHost.ToolRpc,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
) -> Result[InvocationResult, ToolError[NoToolError]] {
  invoke_and_await(rpc, command_path, input, stdin, fn(_name, _value) { None })
}

///|
fn[E] decode_invocation_result(
  result : @toolCommon.InvocationResult,
) -> Result[InvocationResult, ToolError[E]] {
  if result.stdout is Some(_) || result.stderr is Some(_) {
    match result.stdout {
      Some(stdout) => stdout.drop_sync()
      None => ()
    }
    match result.stderr {
      Some(stderr) => stderr.drop_sync()
      None => ()
    }
    return Err(
      tool_protocol_error(
        "tool result unexpectedly returned output streams; attachments use pre-created endpoints",
      ),
    )
  }
  let decoded = match result.result {
    Some(value) => {
      let decoded_value = @model_host.typed_schema_value_from_wit(value) catch {
        e => {
          match result.stdout {
            Some(stdout) => stdout.drop_sync()
            None => ()
          }
          match result.stderr {
            Some(stderr) => stderr.drop_sync()
            None => ()
          }
          return Err(
            tool_protocol_error("failed to decode tool result: \{Repr(e)}"),
          )
        }
      }
      Some(decoded_value)
    }
    None => None
  }
  Ok({ result: decoded, stdout: None, stderr: None, })
}

///|
pub fn[T : @schema.FromSchema + @schema.IntoSchema, E] decode_result_with_stdout(
  result : InvocationResult,
) -> Result[(T, @async-core.Stream[Byte]), ToolError[E]] {
  let drops = @model_host.resource_drops()
  let stdout = match expect_stdout(result.stdout) {
    Ok(stdout) => stdout
    Err(e) => {
      release_optional_value(result.result, drops)
      return Err(e)
    }
  }
  match decode_expected_value(result.result, drops) {
    Ok(value) => Ok((value, stdout))
    Err(e) => {
      stdout.drop_sync()
      Err(e)
    }
  }
}

///|
pub fn[T : @schema.FromSchema + @schema.IntoSchema, E] decode_result_value(
  result : InvocationResult,
) -> Result[T, ToolError[E]] {
  let drops = @model_host.resource_drops()
  match expect_no_stdout(result.stdout) {
    Err(e) => {
      release_optional_value(result.result, drops)
      Err(e)
    }
    Ok(_) => decode_expected_value(result.result, drops)
  }
}

///|
pub fn[E] decode_result_stdout_only(
  result : InvocationResult,
) -> Result[@async-core.Stream[Byte], ToolError[E]] {
  let drops = @model_host.resource_drops()
  let stdout = match expect_stdout(result.stdout) {
    Ok(stdout) => stdout
    Err(e) => {
      release_optional_value(result.result, drops)
      return Err(e)
    }
  }
  match expect_no_value_with_resource_drops(result.result, drops) {
    Ok(_) => Ok(stdout)
    Err(e) => {
      stdout.drop_sync()
      Err(e)
    }
  }
}

///|
pub fn[E] decode_result_empty(
  result : InvocationResult,
) -> Result[Unit, ToolError[E]] {
  let drops = @model_host.resource_drops()
  match expect_no_stdout(result.stdout) {
    Err(e) => {
      release_optional_value(result.result, drops)
      Err(e)
    }
    Ok(_) => expect_no_value_with_resource_drops(result.result, drops)
  }
}

///|
pub fn[E] expect_stdout(
  stdout : @async-core.Stream[Byte]?,
) -> Result[@async-core.Stream[Byte], ToolError[E]] {
  match stdout {
    Some(stdout) => Ok(stdout)
    None =>
      Err(
        tool_protocol_error(
          "tool result did not contain declared stdout stream",
        ),
      )
  }
}

///|
pub fn[E] expect_no_stdout(
  stdout : @async-core.Stream[Byte]?,
) -> Result[Unit, ToolError[E]] {
  match stdout {
    Some(stdout) => {
      stdout.drop_sync()
      Err(
        tool_protocol_error("tool result unexpectedly contained stdout stream"),
      )
    }
    None => Ok(())
  }
}

///|
pub fn[E] expect_value(
  value : @model.TypedSchemaValue?,
) -> Result[@model.TypedSchemaValue, ToolError[E]] {
  match value {
    Some(value) => Ok(value)
    None => Err(tool_protocol_error("tool result did not contain a value"))
  }
}

///|
pub fn[E] expect_no_value(
  value : @model.TypedSchemaValue?,
) -> Result[Unit, ToolError[E]] {
  expect_no_value_with_resource_drops(value, @model_host.resource_drops())
}

///|
fn[E] expect_no_value_with_resource_drops(
  value : @model.TypedSchemaValue?,
  drops : @model.SchemaValueResourceDrops,
) -> Result[Unit, ToolError[E]] {
  match value {
    Some(value) => {
      value.value.release_resources(drops)
      Err(tool_protocol_error("tool result unexpectedly contained a value"))
    }
    None => Ok(())
  }
}

///|
#alias(function_protocol_error)
pub fn[E] tool_protocol_error(message : String) -> ToolError[E] {
  ToolError::Rpc(RpcError::Protocol(message))
}

///|
fn[T : @schema.FromSchema + @schema.IntoSchema, E] decode_expected_value(
  value : @model.TypedSchemaValue?,
  drops : @model.SchemaValueResourceDrops,
) -> Result[T, ToolError[E]] {
  let value = match expect_value(value) {
    Ok(value) => value
    Err(e) => return Err(e)
  }
  let tag : @schema.TypeTag[T] = @schema.type_tag()
  let expected = @schema.schema_graph_of_tag(tag) catch {
    error => {
      value.value.release_resources(drops)
      return Err(
        tool_protocol_error("failed to build client result schema: \{error}"),
      )
    }
  }
  if value.graph != expected {
    value.value.release_resources(drops)
    return Err(
      tool_protocol_error(
        "tool result schema does not match the client result schema",
      ),
    )
  }
  try @schema.from_value_as(value.value) catch {
    e => {
      value.value.release_resources(drops)
      Err(tool_protocol_error("failed to decode tool result: \{Repr(e)}"))
    }
  } noraise {
    decoded => Ok(decoded)
  }
}

///|
fn[E : @schema.FromSchema] decode_custom_tool_error(
  value : @model.TypedSchemaValue,
) -> Result[E, String] {
  @toolCore.decode_custom_error(value)
}

///|
fn[E] map_rpc_error(
  error : @types.RpcError,
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
) -> ToolError[E] {
  match error {
    @types.RpcError::ProtocolError(message) =>
      ToolError::Rpc(RpcError::Protocol(message))
    @types.RpcError::Denied(message) =>
      ToolError::Rpc(RpcError::Denied(message))
    @types.RpcError::NotFound(message) =>
      ToolError::Rpc(RpcError::NotFound(message))
    @types.RpcError::RemoteInternalError(message) =>
      ToolError::Rpc(RpcError::RemoteInternal(message))
    @types.RpcError::RemoteAgentError(error) =>
      ToolError::Rpc(RpcError::RemoteAgent(@model.sanitize_agent_error(error)))
    @types.RpcError::Conflict(message) =>
      ToolError::Rpc(RpcError::Conflict(message))
    @types.RpcError::Cancelled(message) =>
      ToolError::Rpc(RpcError::Cancelled(message))
    @types.RpcError::ReentrantCall(message) =>
      ToolError::Rpc(RpcError::ReentrantCall(message))
    @types.RpcError::ResourceExhausted(message) =>
      ToolError::Rpc(RpcError::ResourceExhausted(message))
    @types.RpcError::RemoteToolError(error) =>
      map_remote_tool_error(error, decode_error)
  }
}

///|
fn[E] map_remote_tool_error(
  error : @types.ToolError,
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
) -> ToolError[E] {
  match error {
    @types.ToolError::CustomError(error) => {
      let decoded = @model_host.typed_schema_value_from_wit(error.payload) catch {
        e =>
          return tool_protocol_error(
            "failed to decode remote tool error: \{Repr(e)}",
          )
      }
      match decode_error(error.name, decoded) {
        Some(Ok(error)) => ToolError::Tool(error)
        Some(Err(message)) => {
          decoded.value.release_resources(@model_host.resource_drops())
          ToolError::Rpc(RpcError::Protocol(message))
        }
        None => {
          let wire = @model.typed_schema_value_to_wit(decoded) catch {
            e => {
              decoded.value.release_resources(@model_host.resource_drops())
              return tool_protocol_error(repr(e))
            }
          }
          ToolError::UnknownToolError(error.name, wire)
        }
      }
    }
    @types.ToolError::InvalidToolName(name) =>
      ToolError::RemoteTool(RemoteToolError::InvalidToolName(name))
    @types.ToolError::InvalidCommandPath(path) =>
      ToolError::RemoteTool(RemoteToolError::InvalidCommandPath(path))
    @types.ToolError::InvalidInput(message) =>
      ToolError::RemoteTool(RemoteToolError::InvalidInput(message))
    @types.ToolError::ConstraintViolation(message) =>
      ToolError::RemoteTool(RemoteToolError::ConstraintViolation(message))
    @types.ToolError::InvalidResult(message) =>
      ToolError::RemoteTool(RemoteToolError::InvalidResult(message))
    @types.ToolError::Cancelled =>
      ToolError::Rpc(RpcError::Cancelled("tool invocation was cancelled"))
  }
}
