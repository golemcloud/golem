///|
/// Agent errors are replayable data, never capability transfers.
#doc(hidden)
pub fn agent_error_schema_is_capability_free(
  graph : @types.SchemaGraph,
) -> Bool {
  !graph.type_nodes.any(node => {
    match node.body {
      SecretType(_)
      | QuotaTokenType(_)
      | PermissionCardType(_)
      | FutureType(_)
      | StreamType(_) => true
      _ => false
    }
  })
}

///|
#doc(hidden)
pub fn agent_error_payload_is_capability_free(
  payload : @types.TypedSchemaValue,
) -> Bool {
  agent_error_schema_is_capability_free(payload.graph) &&
  !payload.value.value_nodes.any(node => {
    match node {
      SecretValue(_)
      | QuotaTokenHandle(_)
      | PermissionCardHandle(_)
      | StreamValue(_) => true
      _ => false
    }
  })
}

///|
/// Releases a forbidden payload before replacing it with a data-only error.
#doc(hidden)
pub fn sanitize_agent_error(error : @types.AgentError) -> @types.AgentError {
  match error {
    CustomError(payload) if !agent_error_payload_is_capability_free(payload) => {
      drop_wit_capabilities(payload.value)
      @types.AgentError::InvalidType(
        "agent error payloads cannot contain capabilities",
      )
    }
    _ => error
  }
}
