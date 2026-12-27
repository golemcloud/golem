///|
fn ToolCommand::wire_error_decoder(
  self : ToolCommand,
) -> (String, @types.TypedSchemaValue) -> Result[
  ReflectedToolCustomError,
  String,
]? {
  fn(name, payload) {
    let declared = match self.body {
      Some(body) => body.errors.any(error => error.name == name)
      None => false
    }
    if !declared {
      return None
    }
    let decoded = @model_host.typed_schema_value_from_wit(payload) catch {
      error => return Some(Err("failed to decode tool error: \{Repr(error)}"))
    }
    let result = self.decode_error(name, decoded)
    if result is Some(Err(_)) {
      decoded.value.release_resources(@model_host.resource_drops())
    }
    result
  }
}

///|
/// The declared result as one handle expects it. The handle releases it, because
/// nothing releases a reflected command.
fn ToolCommand::expected_result(self : ToolCommand) -> @rpc.ToolResultDecoder {
  @rpc.ToolResultDecoder::for_handle(() => {
    match self.result {
      Some(schema) =>
        Some(
          @model.schema_graph_to_wit({
            defs: schema.graph.defs,
            root: schema.root,
          }),
        )
      None => None
    }
  })
}

///|
pub fn ToolCommand::get_invocation(
  self : ToolCommand,
  id : @rpc.InvocationId,
) -> @rpc.Invocation[
  Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]],
] {
  @tool.get_invocation(
    id,
    self.wire_error_decoder(),
    value => self.decode_result(value),
    expected=Some(self.expected_result()),
  )
}

///|
pub async fn ToolCommand::schedule_value(
  self : ToolCommand,
  scheduled_at : @systemClock.Instant,
  input : @model.SchemaValue,
) -> Result[
  @rpc.Invocation[
    Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]],
  ],
  @tool.ToolError[ReflectedToolCustomError],
] {
  let body = match self.body {
    Some(body) => body
    None =>
      return Err(
        reflected_invalid_input(
          "selected command is a namespace and cannot be invoked",
        ),
      )
  }
  if body.stdin is Some(spec) && spec.required {
    return Err(
      reflected_invalid_input("scheduled command cannot require stdin"),
    )
  }
  let input = match self.checked_input(input) {
    Ok(input) => input
    Err(error) => return Err(error)
  }
  let client = match @tool.ToolClient::try_new(self.tool.lookup_name) {
    Ok(client) => client
    Err(error) => {
      input.value.rollback_input_resources(@model_host.resource_drops())
      return Err(error)
    }
  }
  defer client.drop()
  let wire = match encode_reflected_input(input) {
    Ok(wire) => wire
    Err(error) => return Err(error)
  }
  client.schedule_wire(
    scheduled_at,
    self.path,
    wire,
    self.wire_error_decoder(),
    value => self.decode_result(value),
    expected=Some(self.expected_result()),
  )
}

///|
pub async fn ToolCommand::schedule_json(
  self : ToolCommand,
  scheduled_at : @systemClock.Instant,
  input : Json,
) -> Result[
  @rpc.Invocation[Result[Json?, @tool.ToolError[ReflectedToolCustomError]]],
  @tool.ToolError[ReflectedToolCustomError],
] {
  let value = match self.pack_json(input) {
    Ok(value) => value
    Err(error) => return Err(error)
  }
  self
  .schedule_value(scheduled_at, value)
  .map(handle => handle.map(value => self.invocation_json(value)))
}

///|
fn ToolCommand::invocation_json(
  self : ToolCommand,
  outcome : Result[
    @model.SchemaValue?,
    @tool.ToolError[ReflectedToolCustomError],
  ],
) -> Result[Json?, @tool.ToolError[ReflectedToolCustomError]] {
  match outcome {
    Err(error) => Err(error)
    Ok(None) => Ok(None)
    Ok(Some(value)) => {
      defer value.release_resources(@model_host.resource_drops())
      match self.result {
        None => Err(reflected_protocol_error("unexpected tool result"))
        Some(schema) =>
          try schema.unpack_json(value) catch {
            error => Err(reflected_protocol_error(repr(error)))
          } noraise {
            json => Ok(Some(json))
          }
      }
    }
  }
}

///|
pub async fn DynamicToolClient::schedule_value(
  self : DynamicToolClient,
  scheduled_at : @systemClock.Instant,
  path : Array[String],
  input : @model.TypedSchemaValue,
) -> Result[
  @rpc.Invocation[
    Result[@tool.InvocationResult, @tool.ToolError[ReflectedToolCustomError]],
  ],
  @tool.ToolError[ReflectedToolCustomError],
] {
  let client = match @tool.ToolClient::try_new(self.name) {
    Ok(client) => client
    Err(error) => {
      input.value.rollback_input_resources(@model_host.resource_drops())
      return Err(error)
    }
  }
  defer client.drop()
  client.schedule(scheduled_at, path, input, fn(name, payload) {
    Some(Ok({ name, payload, }))
  })
}

///|
pub fn DynamicToolClient::get_invocation(
  _self : DynamicToolClient,
  id : @rpc.InvocationId,
) -> @rpc.Invocation[
  Result[@tool.InvocationResult, @tool.ToolError[ReflectedToolCustomError]],
] {
  @tool.get_invocation(
    id,
    fn(name, payload) {
      let payload = @model_host.typed_schema_value_from_wit(payload) catch {
        error => return Some(Err(repr(error)))
      }
      Some(Ok({ name, payload, }))
    },
    decode_reflected_result,
  )
}
