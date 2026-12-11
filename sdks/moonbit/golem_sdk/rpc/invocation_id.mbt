///|
/// Identifies one invocation by its host-issued owner and UUID. Agent IDs
/// print as `<agent-id>.<uuid>`; tool IDs print as `tool:<name>.<uuid>`.
#derive(Debug, Eq, Hash)
pub struct InvocationId {
  owner : InvocationOwner
  uuid : @schema.Uuid
}

///|
#derive(Debug, Eq, Hash)
pub(all) enum InvocationOwner {
  Agent(@schema.AgentId)
  Tool(String)
}

///|
pub extend InvocationOwner with Debug::{to_repr}

///|
pub extend InvocationOwner with Eq::{equal, not_equal}

///|
pub extend InvocationOwner with Hash::{hash, hash_combine}

///|
pub extend InvocationId with Debug::{to_repr}

///|
pub extend InvocationId with Eq::{equal, not_equal}

///|
pub extend InvocationId with Hash::{hash, hash_combine}

///|
pub extend InvocationId with Show::{output}

///|
#derive(Debug, Eq)
pub suberror InvocationIdParseError {
  InvocationIdParseError(String)
}

///|
pub extend InvocationIdParseError with Debug::{to_repr}

///|
pub extend InvocationIdParseError with Eq::{equal, not_equal}

///|
pub fn InvocationId::new(
  agent_id : @schema.AgentId,
  uuid : @schema.Uuid,
) -> InvocationId {
  { owner: Agent(agent_id), uuid, }
}

///|
pub fn InvocationId::agent_id(self : InvocationId) -> @schema.AgentId? {
  match self.owner {
    Agent(id) => Some(id)
    Tool(_) => None
  }
}

///|
pub fn InvocationId::owner(self : InvocationId) -> InvocationOwner {
  self.owner
}

///|
pub fn InvocationId::for_tool(
  name : String,
  uuid : @schema.Uuid,
) -> InvocationId {
  { owner: Tool(name), uuid, }
}

///|
pub fn InvocationId::uuid(self : InvocationId) -> @schema.Uuid {
  self.uuid
}

///|
pub fn InvocationId::to_string(self : InvocationId) -> String {
  match self.owner {
    Agent(id) => "\{id}.\{self.uuid}"
    Tool(name) => "tool:\{name}.\{self.uuid}"
  }
}

///|
pub impl Show for InvocationId with fn output(self, logger) {
  logger.write_string(self.to_string())
}

///|
/// The length of the hyphenated UUID text form.
let uuid_text_length : Int32 = 36

///|
/// Parses the text form `<agent-id>.<uuid>`, where both parts are hyphenated
/// UUIDs.
pub fn InvocationId::parse(
  value : String,
) -> InvocationId raise InvocationIdParseError {
  let invalid = InvocationIdParseError(
    "invalid invocation id: expected <agent-id>.<uuid>, got '\{value}'",
  )
  if value.has_prefix("tool:") {
    let split = value.length() - uuid_text_length - 1
    guard split > 5 && value.code_unit_at(split).to_int() == '.' else {
      raise invalid
    }
    let uuid = @schema.Uuid::parse(value[split + 1:].to_owned()) catch {
      _ => raise invalid
    }
    return InvocationId::for_tool(value[5:split].to_owned(), uuid)
  }
  if value.length() != 2 * uuid_text_length + 1 ||
    value.code_unit_at(uuid_text_length).to_int() != '.' {
    raise invalid
  }
  let agent_id = @schema.AgentId::parse(value[:uuid_text_length].to_owned()) catch {
    _ => raise invalid
  }
  let uuid = @schema.Uuid::parse(value[uuid_text_length + 1:].to_owned()) catch {
    _ => raise invalid
  }
  InvocationId::new(agent_id, uuid)
}

///|
/// Builds the invocation ID of host invocation metadata from its agent ID and
/// the UUID of its invocation ID.
pub fn InvocationId::from_host(
  metadata : @agentHost.InvocationMetadata,
) -> InvocationId {
  {
    owner: Agent(@schema.AgentId::from_wit(metadata.agent_id)),
    uuid: @schema.Uuid::from_wit(metadata.invocation_id.id),
  }
}

///|
/// Reads the host-issued ID without changing its owner.
pub fn InvocationId::from_wit(id : @types.InvocationId) -> InvocationId {
  match id.owner {
    Agent(agent_id) =>
      {
        owner: Agent(@schema.AgentId::from_wit(agent_id)),
        uuid: @schema.Uuid::from_wit(id.id),
      }
    Tool(tool) => InvocationId::for_tool(tool, @schema.Uuid::from_wit(id.id))
  }
}

///|
/// The host form of the invocation ID.
pub fn InvocationId::to_wit(self : InvocationId) -> @types.InvocationId {
  {
    owner: match self.owner {
      Agent(id) => Agent(id.to_wit())
      Tool(name) => Tool(name)
    },
    id: self.uuid.to_wit(),
  }
}
