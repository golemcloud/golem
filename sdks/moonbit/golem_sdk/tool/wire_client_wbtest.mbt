///|
test "concrete client decoding does not consult a supplied result graph" {
  let payload : @types.TypedSchemaValue = {
    graph: { type_nodes: [], defs: [], root: 731, },
    value: @schema.into_wire(
      (Some([Ok(17U), Err("no")]) : Array[Result[UInt32, String]]?),
    ),
  }
  let result : Result[Array[Result[UInt32, String]]?, ToolError[NoToolError]] = decode_wire_result_value({
      result: Some(payload),
      stdout: None,
      stderr: None,
    },
  )
  guard result is Ok(Some([Ok(17U), Err("no")])) else {
    fail("concrete decoder must consume the wire nodes, not the graph")
  }
}

///|
test "concrete client rejects mismatched values and out-of-bounds children" {
  let graph : @types.SchemaGraph = { type_nodes: [], defs: [], root: 0, }
  let wrong : Result[UInt32, ToolError[NoToolError]] = decode_wire_result_value({
      result: Some({
        graph,
        value: { value_nodes: [@types.StringValue("17")], root: 0, },
      }),
      stdout: None,
      stderr: None,
    },
  )
  assert_true(wrong is Err(Rpc(Protocol(_))))
  let invalid_child : Result[Array[UInt32], ToolError[NoToolError]] = decode_wire_result_value({
      result: Some({
        graph,
        value: { value_nodes: [@types.ListValue([19])], root: 0, },
      }),
      stdout: None,
      stderr: None,
    },
  )
  assert_true(invalid_child is Err(Rpc(Protocol(_))))
}

///|
test "unknown wire tool errors preserve their payload without schema construction" {
  let payload : @types.TypedSchemaValue = {
    graph: { type_nodes: [], defs: [], root: 63, },
    value: { value_nodes: [@types.StringValue("opaque")], root: 0, },
  }
  let mapped : ToolError[NoToolError] = map_wire_rpc_error(
    @types.RemoteToolError(
      @types.CustomError({ name: "future-error", payload, }),
    ),
    (_, _) => None,
  )
  guard mapped is UnknownToolError(name, actual) else {
    fail("unknown errors must stay on the wire")
  }
  assert_eq(name, "future-error")
  assert_eq(actual, payload)
}

///|
test "wire structural tool errors map to remote tool errors" {
  let cases : Array[(@types.ToolError, RemoteToolError)] = [
    (@types.InvalidToolName("bad"), InvalidToolName("bad")),
    (@types.InvalidCommandPath(["bad"]), InvalidCommandPath(["bad"])),
    (@types.InvalidInput("input"), InvalidInput("input")),
    (
      @types.ConstraintViolation("constraint"),
      ConstraintViolation("constraint"),
    ),
    (@types.InvalidResult("result"), InvalidResult("result")),
  ]
  for pair in cases {
    let (wire, expected) = pair
    let mapped : ToolError[NoToolError] = map_wire_rpc_error(
      @types.RemoteToolError(wire),
      (_, _) => None,
    )
    guard mapped is RemoteTool(actual) else {
      fail("structural error must map to RemoteTool")
    }
    assert_eq(actual, expected)
  }
  let internal : ToolError[NoToolError] = map_wire_rpc_error(
    @types.RemoteInternalError("internal"),
    (_, _) => None,
  )
  assert_true(internal is Rpc(RemoteInternal("internal")))
  let cancelled : ToolError[NoToolError] = map_wire_rpc_error(
    @types.RemoteToolError(@types.ToolError::Cancelled),
    (_, _) => None,
  )
  assert_true(cancelled is Rpc(Cancelled))
}

///|
test "text input refinement follows option and list fields without changing other strings" {
  let value = @schema.into_wire_record([Some(["blue", "green"]), "untouched"])
  wire_text_input_field(value, 0)
  guard value.value_nodes[value.root] is @types.RecordValue([first, second]) &&
    value.value_nodes[first] is @types.OptionValue(Some(list)) &&
    value.value_nodes[list] is @types.ListValue([blue, green]) else {
    fail("input shape changed")
  }
  assert_true(
    value.value_nodes[blue]
    is @types.TextValue({ text: "blue", language: None, }),
  )
  assert_true(
    value.value_nodes[green]
    is @types.TextValue({ text: "green", language: None, }),
  )
  assert_true(value.value_nodes[second] is @types.StringValue("untouched"))
}
