///|
/// Failure reported while discovering, packing, or invoking an agent through
/// the reflection APIs.
#derive(Debug, Eq)
pub(all) suberror ReflectError {
  Discovery(String)
  Identity(String)
  Schema(String)
  /// Canonical JSON was rejected. `path` locates the rejected value from the
  /// packed root through record field names, variant case names, `ok`/`err`
  /// result tags, and decimal list, tuple, flags, and map-entry indexes; a
  /// map entry adds `0` for its key or `1` for its value.
  Json(String, path~ : Array[String])
  Remote(AgentRpcError)
}

///|
/// Structured RPC and remote-agent failures retained by every reflected,
/// caller-defined static, and fully dynamic agent client.
#derive(Debug, Eq)
pub(all) enum AgentRpcError {
  Protocol(String)
  Denied(String)
  NotFound(String)
  RemoteInternal(String)
  RemoteTool(@types.ToolError)
  ResourceExhausted(String)
  InvalidInput(String)
  InvalidMethod(String)
  InvalidType(String)
  InvalidAgentId(String)
  Custom(@model.TypedSchemaValue)
  /// A keyed create found an agent that already has the key.
  Conflict(String)
  /// The awaited invocation was cancelled: withdrawn before it started, or
  /// ended early because a cancel request reached it.
  Cancelled(String)
  /// A cancellation found the invocation already running.
  CannotCancelRunning(String)
  /// The call would wait for an invocation of its target that the call itself
  /// descends from, so it would never run.
  ReentrantCall(String)
}

///|
#derive(Debug, Eq)
pub(all) enum AgentMode {
  Durable
  Ephemeral
}

///|
/// The final identity of one invocation. For an ephemeral agent type,
/// `agent_id` is the ID of the one-shot instance that ran it.
#derive(Debug, Eq)
pub(all) struct InvocationMetadata {
  agent_id : @schema.AgentId
  invocation_id : @rpc.InvocationId
}

///|
/// The result of an awaited invocation together with its final identity.
#derive(Debug, Eq)
pub(all) struct InvocationOutput[T] {
  metadata : InvocationMetadata
  value : T
}

///|
fn agent_error_message(error : @types.AgentError) -> String {
  match error {
    InvalidInput(message) => "invalid input: " + message
    InvalidMethod(message) => "invalid method: " + message
    InvalidType(message) => "invalid type: " + message
    InvalidAgentId(message) => "invalid agent id: " + message
    CustomError(_) => "custom remote agent error"
    Cancelled => "cancelled"
  }
}

///|
fn rpc_error(error : @types.RpcError) -> ReflectError {
  Remote(
    match error {
      ProtocolError(message) => AgentRpcError::Protocol(message)
      Denied(message) => AgentRpcError::Denied(message)
      NotFound(message) => AgentRpcError::NotFound(message)
      RemoteInternalError(message) => AgentRpcError::RemoteInternal(message)
      RemoteToolError(error) => AgentRpcError::RemoteTool(error)
      ResourceExhausted(message) => AgentRpcError::ResourceExhausted(message)
      Conflict(message) => AgentRpcError::Conflict(message)
      Cancelled(message) => AgentRpcError::Cancelled(message)
      CannotCancelRunning(message) =>
        AgentRpcError::CannotCancelRunning(message)
      ReentrantCall(message) => AgentRpcError::ReentrantCall(message)
      RemoteAgentError(error) =>
        match @model.sanitize_agent_error(error) {
          InvalidInput(message) => AgentRpcError::InvalidInput(message)
          InvalidMethod(message) => AgentRpcError::InvalidMethod(message)
          InvalidType(message) => AgentRpcError::InvalidType(message)
          InvalidAgentId(message) => AgentRpcError::InvalidAgentId(message)
          Cancelled => AgentRpcError::Cancelled("the invocation was cancelled")
          CustomError(payload) => {
            let decoded = @model_host.typed_schema_value_from_wit(payload) catch {
              error =>
                return Remote(
                  AgentRpcError::RemoteInternal(
                    "failed to decode custom remote agent error: \{repr(error)}",
                  ),
                )
            }
            AgentRpcError::Custom(decoded)
          }
        }
    },
  )
}
