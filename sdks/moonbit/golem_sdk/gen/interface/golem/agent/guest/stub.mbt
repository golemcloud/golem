///|
/// Installed by generated registration only when the component defines agents.
pub(all) struct Handlers {
  initialize : async (
    String,
    @types.SchemaValueTree,
    @async-core.TaskGroup[Unit],
  ) -> Result[Unit, @types.AgentError]
  invoke : async (String, @types.SchemaValueTree, @async-core.TaskGroup[Unit]) -> Result[
    @types.SchemaValueTree?,
    @types.AgentError,
  ]
  get_definition : () -> @common.AgentType
  discover_agent_types : () -> Result[
    Array[@common.AgentType],
    @types.AgentError,
  ]
}

///|
pub let handlers : Ref[Handlers?] = Ref(None)

///|
pub async fn initialize(
  agent_type : String,
  input : @types.SchemaValueTree,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[Unit, @types.AgentError] {
  match handlers.val {
    Some(h) => (h.initialize)(agent_type, input, background_group)
    None => {
      @model.drop_wit_capabilities(input)
      Err(@types.AgentError::InvalidType(agent_type))
    }
  }
}

///|
pub async fn invoke(
  method_name : String,
  input : @types.SchemaValueTree,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[@types.SchemaValueTree?, @types.AgentError] {
  match handlers.val {
    Some(h) => (h.invoke)(method_name, input, background_group)
    None => {
      @model.drop_wit_capabilities(input)
      Err(@types.AgentError::InvalidMethod(method_name))
    }
  }
}

///|
pub fn get_definition() -> @common.AgentType {
  match handlers.val {
    Some(h) => (h.get_definition)()
    None => abort("Agent instance is not initialized")
  }
}

///|
pub fn discover_agent_types() -> Result[
  Array[@common.AgentType],
  @types.AgentError,
] {
  match handlers.val {
    Some(h) => (h.discover_agent_types)()
    None => Ok([])
  }
}
