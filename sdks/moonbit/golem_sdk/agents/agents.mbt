// TODO: should not be public

///|
/// Global singleton holding all registered agents and the current agent instance.
let state : AgentState = AgentState::new()

///|
/// Internal mutable state for the agent registry.
priv struct AgentState {
  registered_agents : @hashmap.HashMap[String, RegisteredAgent]
  declaration_errors : Array[String]
  mut agent_instance : AgentInstance?
}

///|
/// Creates a new empty agent state.
fn AgentState::new() -> AgentState {
  {
    registered_agents: @hashmap.HashMap([]),
    declaration_errors: [],
    agent_instance: None,
  }
}

///|
/// Registers an agent type in the global registry. Called during `init` by generated code.
#alias(register_actor)
pub fn register_agent(agent : RegisteredAgent) -> Unit {
  state.registered_agents.set(agent.name, agent)
}

///|
/// Retains a declaration failure for discovery without trapping initialization.
pub fn register_declaration_error(
  name : String,
  error : @types.AgentError,
) -> Unit {
  state.declaration_errors.push(name + ": " + repr(error))
}

///|
/// Looks up a registered agent by its type name.
#alias(get_registered_actor)
pub fn get_registered_agent(name : String) -> RegisteredAgent? {
  state.registered_agents.get(name)
}

///|
/// Returns the `AgentType` definitions for all registered agents.
#alias(get_all_registered_actors)
pub fn get_all_registered_agents() -> Array[@common.AgentType] raise @types.AgentError {
  if !state.declaration_errors.is_empty() {
    raise @types.AgentError::InvalidInput(state.declaration_errors.join("\n"))
  }
  state.registered_agents.to_array().map(kv => kv.1.agent_type)
}

///|
/// Returns the currently initialized agent instance, if any.
#alias(get_actor_instance)
pub fn get_agent_instance() -> AgentInstance? {
  state.agent_instance
}

///|
/// Sets the current agent instance after initialization.
#alias(set_actor_instance)
pub fn set_agent_instance(instance : AgentInstance) -> Unit {
  state.agent_instance = Some(instance)
}

///|
/// Optional trait that agents can implement to support snapshot-based state persistence.
/// Snapshot restoration is a separate static factory registered for the agent type.
pub(open) trait Snapshottable {
  fn save_snapshot(Self) -> Bytes
}

///|
/// Async custom multipart save; restoration is a separate static factory.
pub(open) trait MultipartSnapshottable {
  async fn save_snapshot_parts(Self) -> Result[MultipartSnapshot, String]
}

///|
#derive(Debug, Eq)
pub(all) enum SnapshotData {
  Json(Bytes)
  Binary(Bytes)
  Multipart(MultipartSnapshot)
}

///|
pub extend SnapshotData with Debug::{to_repr}

///|
pub extend SnapshotData with Eq::{equal, not_equal}

///|
/// Indicates the serialization format used for snapshots.
#derive(Debug, Eq)
pub(all) enum SnapshotFormat {
  Json
  Binary
}

///|
pub extend SnapshotFormat with Debug::{to_repr}

///|
pub extend SnapshotFormat with Eq::{equal, not_equal}

///|
/// Result of constructing an agent, containing the raw dispatch interface
/// and optionally the snapshot interface.
pub(all) struct ConstructedAgent {
  raw : &RawAgent
  snapshottable : &Snapshottable?
  snapshot_format : SnapshotFormat?
  multipart_snapshottable : &MultipartSnapshottable?
}

///|
/// A FIFO mutex for shared agent state. Acquiring it keeps it held across
/// awaits; release it in a `defer` at the end of the critical section.
pub using @async-core {type Mutex}

///|
pub using @caller {
  type Caller,
  type Cancelled,
  type CancelSignal,
  type InvocationContext,
  type SpawnError,
  type Principal,
  type PrincipalKind,
  type PrincipalRef,
  type TokenProvenance,
  type UserPrincipal,
  type AccountPrincipal,
  type AgentPrincipal,
  type ToolPrincipal,
  type AccountAuthentication,
}

///|
/// Information available while constructing a fresh agent from a snapshot.
/// `identity_fields` holds the constructor parameters that the host passes
/// to `load`, in the form that `initialize` received them.
pub(all) struct SnapshotRestoreContext {
  agent_id : @schema.AgentId
  agent_type : String
  identity_fields : WireInput
}

///|
/// Decodes the constructor parameter at `index`. A restoration that does not
/// decode a constructor parameter holding a resource fails.
pub fn[T : @schema.FromWire] SnapshotRestoreContext::identity(
  self : SnapshotRestoreContext,
  index : Int32,
) -> T raise @types.AgentError {
  decode_wire_param(self.identity_fields, index, "\{self.agent_type}::new")
}

///|
/// Decodes the constructor parameters that `load` receives against the
/// constructor schema of the registered agent type, as `initialize` decodes
/// its input. The capabilities in `input` are dropped on failure.
pub fn decode_snapshot_constructor(
  agent_type : String,
  input : @types.SchemaValueTree,
) -> WireInput raise @types.AgentError {
  guard get_registered_agent(agent_type) is Some(registered_agent) else {
    @model.drop_wit_capabilities(input)
    raise @types.AgentError::InvalidType("Agent type not found: \{agent_type}")
  }
  let @common.InputSchema::Parameters(fields) = registered_agent.agent_type.constructor_.input_schema
  let arity = fields.filter(field => field.source is UserSupplied).length()
  decode_wire_input(input, arity, "\{agent_type}::new")
}

///|
/// A registered agent type with distinct initialization and restoration factories.
pub(all) struct RegisteredAgent {
  name : String
  agent_type : @common.AgentType
  construct : async (@types.SchemaValueTree, InvocationContext) -> Result[
    ConstructedAgent,
    @types.AgentError,
  ]
  load_snapshot : (async (SnapshotData, SnapshotRestoreContext) -> Result[
    ConstructedAgent,
    String,
  ])?
}

///|
/// A live agent instance with its name, type definition, dispatch interface,
/// and snapshot support.
pub(all) struct AgentInstance {
  name : String
  agent_type : @common.AgentType
  interface : &RawAgent
  snapshottable : &Snapshottable?
  snapshot_format : SnapshotFormat?
  multipart_snapshottable : &MultipartSnapshottable?
}

///|
/// Installs a complete agent returned by an initialization or restoration factory.
fn install_constructed_agent(
  registered_agent : RegisteredAgent,
  constructed : ConstructedAgent,
) -> Unit {
  set_agent_instance({
    name: registered_agent.name,
    agent_type: registered_agent.agent_type,
    interface: constructed.raw,
    snapshottable: constructed.snapshottable,
    snapshot_format: constructed.snapshot_format,
    multipart_snapshottable: constructed.multipart_snapshottable,
  })
}

///|
/// Commits a restoration result atomically to the agent singleton.
fn finish_restoration(
  registered_agent : RegisteredAgent,
  restored : Result[ConstructedAgent, String],
) -> Result[Unit, String] {
  match restored {
    Err(e) => Err(e)
    Ok(constructed) => {
      install_constructed_agent(registered_agent, constructed)
      Ok(())
    }
  }
}

///|
/// Constructs an agent and sets it as the current instance.
#warnings("-result_error_return")
pub async fn construct_and_set_instance(
  agent_type : String,
  input : @types.SchemaValueTree,
  context : InvocationContext,
) -> Result[Unit, @types.AgentError] {
  match get_registered_agent(agent_type) {
    None =>
      panic_with_message(
        "construct_and_set_instance",
        "Agent type not found: \{agent_type}",
      )
    Some(registered_agent) => {
      let constructed = (registered_agent.construct)(input, context)
      match constructed {
        Ok(constructed) => {
          install_constructed_agent(registered_agent, constructed)
          Ok(())
        }
        Err(e) => Err(e)
      }
    }
  }
}

///|
/// Restores an agent and sets it as the current instance only after the
/// restoration factory has returned a complete agent successfully.
pub async fn restore_and_set_instance(
  agent_type : String,
  snapshot : SnapshotData,
  context : SnapshotRestoreContext,
) -> Result[Unit, String] {
  defer context.identity_fields.abort()
  match get_registered_agent(agent_type) {
    None => Err("Agent type not found: \{agent_type}")
    Some(registered_agent) =>
      match registered_agent.load_snapshot {
        None => Err("Agent does not support snapshots")
        Some(load_snapshot) => {
          let restored = match load_snapshot(snapshot, context) {
            Ok(restored) => restored
            Err(error) => return Err(error)
          }
          context.identity_fields.finish() catch {
            error =>
              return Err("Invalid constructor parameters: \{repr(error)}")
          }
          finish_restoration(registered_agent, Ok(restored))
        }
      }
  }
}

///|
/// Logs an error message and panics. Used for unrecoverable SDK errors.
pub fn[T] panic_with_message(context : String, message : String) -> T {
  @logging.log(@logging.Level::ERROR, context, message)
  panic()
}

///|
/// Low-level trait that every agent must implement. Generated code provides
/// `invoke` dispatch by method name.
#alias(RawActor)
pub(open) trait RawAgent {
  async fn invoke(
    Self,
    method_name : String,
    input : @types.SchemaValueTree,
    context : InvocationContext,
  ) -> Result[@types.SchemaValueTree?, @types.AgentError]
}
