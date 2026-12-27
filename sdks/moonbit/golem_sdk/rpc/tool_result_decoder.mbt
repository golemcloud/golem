///|
/// The result that a client expects of one tool command. All handles of the
/// command share it, so its schema crosses the component boundary once, when a
/// handle first awaits a result.
struct ToolResultDecoder {
  expected : () -> @types.SchemaGraph? raise
  owned_by_handle : Bool
  mut host : (@agentHost.ToolResultDecoder, @types.SchemaGraph?)?
}

///|
/// A decoder that lives as long as the guest instance. `expected` returns the
/// declared result, or `None` for a command that declares none.
pub fn ToolResultDecoder::new(
  expected : () -> @types.SchemaGraph? raise,
) -> ToolResultDecoder {
  { expected, owned_by_handle: false, host: None, }
}

///|
/// A decoder of a single handle, which releases it.
pub fn ToolResultDecoder::for_handle(
  expected : () -> @types.SchemaGraph? raise,
) -> ToolResultDecoder {
  { expected, owned_by_handle: true, host: None, }
}

///|
/// Awaits the invocation. The host refuses a result of another declared type,
/// so the value gets the expected schema back.
#warnings("-result_error_return")
async fn ToolResultDecoder::await_result(
  self : ToolResultDecoder,
  raw : @agentHost.Invocation,
) -> Result[@types.InvocationOutput, @types.RpcError] {
  let (decoder, graph) = match self.host {
    Some(host) => host
    None => {
      let graph = (self.expected)()
      let host = (
        @agentHost.ToolResultDecoder::tool_result_decoder(graph),
        graph,
      )
      self.host = Some(host)
      host
    }
  }
  match (raw.await_tool(decoder), graph) {
    (Err(error), _) => Err(error)
    (Ok(None), _) => Ok(Tool(None))
    (Ok(Some(value)), Some(graph)) => Ok(Tool(Some({ graph, value, })))
    (Ok(Some(value)), None) => {
      @schema.WireReader::new(value).abort()
      Err(ProtocolError("the tool returned a value but declares none"))
    }
  }
}

///|
fn ToolResultDecoder::release_with_handle(self : ToolResultDecoder) -> Unit {
  if self.owned_by_handle && self.host is Some((decoder, _)) {
    self.host = None
    decoder.drop()
  }
}
