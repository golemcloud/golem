///|
test "middleware shared RPC dispatch preserves transport messages and remote tool routing" {
  let cases : Array[(@types.RpcError, String)] = [
    (@types.ProtocolError("protocol"), "protocol"),
    (@types.Denied("denied"), "denied"),
    (@types.NotFound("missing"), "missing"),
    (@types.RemoteInternalError("internal"), "internal"),
    (@types.Conflict("conflict"), "conflict"),
    (@types.Cancelled("cancelled"), "cancelled"),
    (@types.CannotCancelRunning("running"), "running"),
    (@types.ReentrantCall("self"), "self"),
    (@types.ResourceExhausted("quota"), "quota"),
  ]
  for (wire, expected) in cases {
    let actual : ToolInvokeError[String] = decode_underlying_rpc_error(wire, _ => {
      Tool("wrong route")
    })
    let message = match actual {
      ProtocolError(message)
      | Denied(message)
      | NotFound(message)
      | InternalError(message)
      | Conflict(message)
      | Cancelled(message)
      | CannotCancelRunning(message)
      | ReentrantCall(message)
      | ResourceExhausted(message) => message
      _ => "wrong route"
    }
    assert_eq(message, expected)
  }
  let agent : ToolInvokeError[String] = decode_underlying_rpc_error(
    @types.RemoteAgentError(@types.InvalidType("agent")),
    _ => Tool("wrong route"),
  )
  assert_true(agent is RemoteAgentError(@types.InvalidType("agent")))
  let tool : ToolInvokeError[String] = decode_underlying_rpc_error(
    @types.RemoteToolError(@types.InvalidInput("input")),
    error => {
      match error {
        InvalidInput(message) => Tool(message)
        _ => Tool("wrong route")
      }
    },
  )
  assert_true(tool is Tool("input"))
}
