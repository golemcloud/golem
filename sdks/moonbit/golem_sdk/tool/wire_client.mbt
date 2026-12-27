///|
/// Decodes a shared tool outcome, retaining declared errors as typed data.
pub fn[T, E] decode_invocation_output(
  output : @types.InvocationOutput,
  decode : (@toolCommon.InvocationResult) -> Result[T, ToolError[E]],
) -> Result[T, ToolError[E]] {
  match output {
    Tool(value) => decode({ result: value, stdout: None, stderr: None, })
    Agent(value) => {
      if value is Some(value) {
        @schema.WireReader::new(value).abort()
      }
      Err(tool_protocol_error("expected a tool invocation output, got agent"))
    }
  }
}

///|
/// Rebuilds a tool handle without submitting work. A client that knows the
/// declared result passes `expected`.
pub fn[T, E] get_invocation(
  id : @rpc.InvocationId,
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?,
  decode : (@toolCommon.InvocationResult) -> Result[T, ToolError[E]],
  expected~ : @rpc.ToolResultDecoder? = None,
) -> @rpc.Invocation[Result[T, ToolError[E]]] {
  @rpc.Invocation::get_output(
    id,
    output => decode_invocation_output(output, decode),
    decode_error=error => Err(map_wire_rpc_error(error, decode_error)),
    tool_result=expected,
  )
}

///|
fn[E] model_accepted_error(
  error : ToolError[NoToolError],
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
) -> ToolError[E] {
  match error {
    Rpc(error) => Rpc(error)
    RemoteTool(error) => RemoteTool(error)
    Tool(impossible) =>
      match impossible {

      }
    UnknownToolError(name, payload) =>
      map_rpc_error(
        @types.RemoteToolError(@types.CustomError({ name, payload, })),
        decode_error,
      )
  }
}

///|
fn[E] model_accepted_invocation(
  accepted : Result[
    @rpc.Invocation[
      Result[@toolCommon.InvocationResult, ToolError[NoToolError]],
    ],
    ToolError[NoToolError],
  ],
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
) -> Result[
  @rpc.Invocation[Result[InvocationResult, ToolError[E]]],
  ToolError[E],
] {
  accepted
  .map_err(error => model_accepted_error(error, decode_error))
  .map(handle => {
    handle.map(outcome => {
      outcome
      .map_err(error => model_accepted_error(error, decode_error))
      .bind(decode_invocation_result)
    })
  })
}

///|
pub async fn[T, E] ToolClient::trigger_wire(
  self : ToolClient,
  command_path : Array[String],
  input : @types.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?,
  decode : (@toolCommon.InvocationResult) -> Result[T, ToolError[E]],
  expected~ : @rpc.ToolResultDecoder? = None,
) -> Result[@rpc.Invocation[Result[T, ToolError[E]]], ToolError[E]] {
  if self.dropped.val {
    @model.drop_wit_capabilities(input.value)
    if stdin is Some(stream) {
      stream.drop_sync()
    }
    return Err(tool_protocol_error("tool client was dropped"))
  }
  self.active.val += 1
  defer {
    self.active.val -= 1
    if self.dropped.val && self.active.val == 0 {
      self.rpc.drop()
    }
  }
  match self.rpc.trigger(command_path, input, prepare_stdin(stdin)) {
    Ok(raw) =>
      Ok(
        @rpc.Invocation::from_output(
          raw,
          output => decode_invocation_output(output, decode),
          decode_error=error => Err(map_wire_rpc_error(error, decode_error)),
          tool_result=expected,
        ),
      )
    Err(error) => Err(map_wire_rpc_error(error, decode_error))
  }
}

///|
pub async fn[T, E] ToolClient::schedule_wire(
  self : ToolClient,
  scheduled_at : @systemClock.Instant,
  command_path : Array[String],
  input : @types.TypedSchemaValue,
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?,
  decode : (@toolCommon.InvocationResult) -> Result[T, ToolError[E]],
  expected~ : @rpc.ToolResultDecoder? = None,
) -> Result[@rpc.Invocation[Result[T, ToolError[E]]], ToolError[E]] {
  if self.dropped.val {
    @model.drop_wit_capabilities(input.value)
    return Err(tool_protocol_error("tool client was dropped"))
  }
  self.active.val += 1
  defer {
    self.active.val -= 1
    if self.dropped.val && self.active.val == 0 {
      self.rpc.drop()
    }
  }
  match self.rpc.schedule(scheduled_at, command_path, input) {
    Ok(raw) =>
      Ok(
        @rpc.Invocation::from_output(
          raw,
          output => decode_invocation_output(output, decode),
          decode_error=error => Err(map_wire_rpc_error(error, decode_error)),
          tool_result=expected,
        ),
      )
    Err(error) => Err(map_wire_rpc_error(error, decode_error))
  }
}

///|
pub async fn[E] ToolClient::schedule(
  self : ToolClient,
  scheduled_at : @systemClock.Instant,
  command_path : Array[String],
  input : @model.TypedSchemaValue,
  decode_error : (String, @model.TypedSchemaValue) -> Result[E, String]?,
  expected~ : @rpc.ToolResultDecoder? = None,
) -> Result[
  @rpc.Invocation[Result[InvocationResult, ToolError[E]]],
  ToolError[E],
] {
  let wire = try {
    errdefer input.value.rollback_input_resources(@model_host.resource_drops())
    @model.typed_schema_value_to_wit_async(input)
  } catch {
    error => return Err(tool_protocol_error(repr(error)))
  }
  let accepted = self.schedule_wire(
    scheduled_at,
    command_path,
    wire,
    fn(_, _) -> Result[NoToolError, String]? { None },
    result => Ok(result),
    expected~,
  )
  model_accepted_invocation(accepted, decode_error)
}

///|
pub async fn[E] ToolClient::invoke_and_await_wire(
  self : ToolClient,
  command_path : Array[String],
  input : @types.TypedSchemaValue,
  stdin : @async-core.Stream[Byte]?,
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?,
) -> Result[@toolCommon.InvocationResult, ToolError[E]] {
  match
    self.rpc.invoke_and_await(
      command_path,
      input,
      prepare_stdin(stdin),
      None,
      None,
    ) {
    Ok(result) => Ok(result)
    Err(error) => Err(map_wire_rpc_error(error, decode_error))
  }
}

///|
/// A decoder returning Some owns the error payload, including failure cleanup.
/// None leaves ownership with the returned unknown error.
fn[E] map_wire_rpc_error(
  error : @types.RpcError,
  decode_error : (String, @types.TypedSchemaValue) -> Result[E, String]?,
) -> ToolError[E] {
  match error {
    @types.ProtocolError(message) => Rpc(Protocol(message))
    @types.Denied(message) => Rpc(Denied(message))
    @types.NotFound(message) => Rpc(NotFound(message))
    @types.RemoteInternalError(message) => Rpc(RemoteInternal(message))
    @types.RemoteAgentError(error) =>
      Rpc(RemoteAgent(@model.sanitize_agent_error(error)))
    @types.Conflict(message) => Rpc(Conflict(message))
    @types.Cancelled(message) => Rpc(Cancelled(message))
    @types.ReentrantCall(message) => Rpc(ReentrantCall(message))
    @types.ResourceExhausted(message) => Rpc(ResourceExhausted(message))
    @types.RemoteToolError(@types.CustomError(error)) =>
      match decode_error(error.name, error.payload) {
        Some(Ok(value)) => Tool(value)
        Some(Err(message)) => tool_protocol_error(message)
        None => UnknownToolError(error.name, error.payload)
      }
    @types.RemoteToolError(@types.InvalidToolName(name)) =>
      RemoteTool(InvalidToolName(name))
    @types.RemoteToolError(@types.InvalidCommandPath(path)) =>
      RemoteTool(InvalidCommandPath(path))
    @types.RemoteToolError(@types.InvalidInput(message)) =>
      RemoteTool(InvalidInput(message))
    @types.RemoteToolError(@types.ConstraintViolation(message)) =>
      RemoteTool(ConstraintViolation(message))
    @types.RemoteToolError(@types.InvalidResult(message)) =>
      RemoteTool(InvalidResult(message))
    @types.RemoteToolError(@types.ToolError::Cancelled) =>
      Rpc(Cancelled("tool invocation was cancelled"))
  }
}

///|
pub fn[T : @schema.FromWire, E] decode_wire_result_value(
  result : @toolCommon.InvocationResult,
) -> Result[T, ToolError[E]] {
  if expect_no_stdout(result.stdout) is Err(error) {
    if result.result is Some(value) {
      @schema.WireReader::new(value.value).abort()
    }
    return Err(error)
  }
  guard result.result is Some(value) else {
    return Err(tool_protocol_error("tool result did not contain a value"))
  }
  try @schema.from_wire(value.value) catch {
    error => Err(tool_protocol_error(repr(error)))
  } noraise {
    value => Ok(value)
  }
}

///|
pub fn[E] decode_wire_result_empty(
  result : @toolCommon.InvocationResult,
) -> Result[Unit, ToolError[E]] {
  let stdout = expect_no_stdout(result.stdout)
  if result.result is Some(value) {
    @schema.WireReader::new(value.value).abort()
    return Err(
      tool_protocol_error("tool result unexpectedly contained a value"),
    )
  }
  stdout
}

///|
/// Applies a text annotation to a freshly encoded concrete input field.
pub fn wire_text_input_field(
  tree : @types.SchemaValueTree,
  field : Int32,
) -> Unit {
  guard tree.value_nodes[tree.root] is @types.RecordValue(fields) else {
    abort("generated input must be a record")
  }
  fn refine(index : Int32) -> Unit {
    match tree.value_nodes[index] {
      @types.StringValue(text) =>
        tree.value_nodes[index] = @types.TextValue({ text, language: None, })
      @types.OptionValue(Some(child)) => refine(child)
      @types.OptionValue(None) => ()
      @types.ListValue(children) =>
        for child in children {
          refine(child)
        }
      _ => abort("text annotation requires a string input")
    }
  }
  refine(fields[field])
}
