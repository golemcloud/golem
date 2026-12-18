///|
test "shared RPC errors preserve every transport case through both tool decoders" {
  let cases : Array[(@types.RpcError, RpcError)] = [
    (@types.ProtocolError("protocol"), Protocol("protocol")),
    (@types.Denied("denied"), Denied("denied")),
    (@types.NotFound("missing"), NotFound("missing")),
    (@types.RemoteInternalError("internal"), RemoteInternal("internal")),
    (
      @types.RemoteAgentError(@types.InvalidType("agent")),
      RemoteAgent(@types.InvalidType("agent")),
    ),
    (@types.Conflict("conflict"), Conflict("conflict")),
    (@types.Cancelled("cancelled"), Cancelled("cancelled")),
    (@types.CannotCancelRunning("running"), CannotCancelRunning("running")),
    (@types.ReentrantCall("self"), ReentrantCall("self")),
    (@types.ResourceExhausted("quota"), ResourceExhausted("quota")),
  ]
  for (wire, expected) in cases {
    let model : ToolError[NoToolError] = map_rpc_error(wire, fn(_, _) { None })
    let raw : ToolError[NoToolError] = map_wire_rpc_error(wire, fn(_, _) {
      None
    })
    for actual in [model, raw] {
      match actual {
        Rpc(actual) => assert_eq(actual, expected)
        _ => fail("transport error lost its shared RPC case")
      }
    }
  }
}

///|
test "remote agent capability rejection releases duplicate raw handles once" {
  let payload : @types.TypedSchemaValue = {
    graph: @model.schema_graph_to_wit({
      root: @model.schema_type(String),
      defs: [],
    }),
    value: {
      root: 0,
      value_nodes: [
        @types.SecretValue(@types.Secret(42)),
        @types.SecretValue(@types.Secret(42)),
      ],
    },
  }
  for raw in [false, true] {
    reset_tool_client_resource_drop_counts()
    let wire = @types.RpcError::RemoteAgentError(
      @types.AgentError::CustomError(payload),
    )
    let result : ToolError[NoToolError] = if raw {
      map_wire_rpc_error(wire, fn(_, _) { None })
    } else {
      map_rpc_error(wire, fn(_, _) { None })
    }
    assert_true(result is Rpc(RemoteAgent(@types.InvalidType(_))))
    assert_eq(tool_client_host_count(0), 1)
  }
}
