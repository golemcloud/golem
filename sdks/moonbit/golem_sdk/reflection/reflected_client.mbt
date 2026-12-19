///|
/// A method discovered from the runtime-owned agent schema.
#derive(Debug, Eq)
pub struct AgentMethod {
  name : String
  description : String
  prompt_hint : String?
  input : SchemaRef
  output : SchemaRef?
}

///|
#derive(Debug, Eq)
pub struct ReflectedConfigDeclaration {
  path : Array[String]
  source : @common.AgentConfigSource
  schema : SchemaRef
  default_value : @model.SchemaValue?
}

///|
#derive(Debug, Eq)
pub(all) struct ReflectedConfigJsonValue {
  path : Array[String]
  value : Json
}

///|
#derive(Debug, Eq)
pub(all) struct ReflectedConfigValue {
  path : Array[String]
  value : @model.SchemaValue
}

///|
/// An agent type discovered from the runtime registry.
#derive(Debug, Eq)
pub struct AgentType {
  name : String
  description : String
  source_language : String
  mode : AgentMode
  serial : Bool
  constructor_input : SchemaRef
  methods : Array[AgentMethod]
  config : Array[ReflectedConfigDeclaration]
}

///|
pub fn AgentMethod::name(self : AgentMethod) -> String {
  self.name
}

///|
pub fn AgentMethod::description(self : AgentMethod) -> String {
  self.description
}

///|
pub fn AgentMethod::prompt_hint(self : AgentMethod) -> String? {
  self.prompt_hint
}

///|
pub fn AgentMethod::input(self : AgentMethod) -> SchemaRef {
  self.input
}

///|
pub fn AgentMethod::output(self : AgentMethod) -> SchemaRef? {
  self.output
}

///|
pub fn ReflectedConfigDeclaration::path(
  self : ReflectedConfigDeclaration,
) -> Array[String] {
  self.path.copy()
}

///|
pub fn ReflectedConfigDeclaration::source(
  self : ReflectedConfigDeclaration,
) -> @common.AgentConfigSource {
  self.source
}

///|
pub fn ReflectedConfigDeclaration::schema(
  self : ReflectedConfigDeclaration,
) -> SchemaRef {
  self.schema
}

///|
/// The native default, or `None` when no default is declared.
pub fn ReflectedConfigDeclaration::default_value(
  self : ReflectedConfigDeclaration,
) -> @model.SchemaValue? {
  self.default_value.map(copy_schema_value)
}

///|
pub fn AgentType::name(self : AgentType) -> String {
  self.name
}

///|
pub fn AgentType::description(self : AgentType) -> String {
  self.description
}

///|
pub fn AgentType::source_language(self : AgentType) -> String {
  self.source_language
}

///|
pub fn AgentType::mode(self : AgentType) -> AgentMode {
  self.mode
}

///|
/// Reports whether the agent type runs one invocation at a time.
pub fn AgentType::serial(self : AgentType) -> Bool {
  self.serial
}

///|
pub fn AgentType::constructor_input(self : AgentType) -> SchemaRef {
  self.constructor_input
}

///|
pub fn AgentType::methods(self : AgentType) -> Array[AgentMethod] {
  self.methods.copy()
}

///|
pub fn AgentType::config(self : AgentType) -> Array[ReflectedConfigDeclaration] {
  self.config.copy()
}

///|
/// A client of an agent of a reflected agent type. It validates method inputs
/// and outputs against the reflected schemas.
pub(all) struct ReflectedAgentClient {
  priv agent_type : AgentType
  priv transport : Transport
}

///|
fn decode_root_type(
  decoded : @model.DecodedSchemaGraph,
  root : Int32,
) -> @model.SchemaType raise ReflectError {
  guard decoded.roots.get(root) is Some(selected) else {
    raise Schema("reflected schema root index \{root} is out of range")
  }
  selected
}

///|
fn decode_input(
  decoded : @model.DecodedSchemaGraph,
  input : @common.InputSchema,
) -> SchemaRef raise ReflectError {
  let raw_fields = match input {
    Parameters(fields) => fields
  }
  let fields : Array[@model.NamedFieldType] = []
  for field in raw_fields {
    match field.source {
      UserSupplied =>
        fields.push({
          name: field.name,
          body: decode_root_type(decoded, field.schema),
          metadata: field.metadata,
        })
    }
  }
  SchemaRef::new({
    defs: decoded.graph.defs,
    root: @model.schema_type(Record(fields)),
  })
}

///|
fn decode_output(
  decoded : @model.DecodedSchemaGraph,
  output : @common.OutputSchema,
) -> SchemaRef? raise ReflectError {
  match output {
    Unit => None
    Single(root) =>
      Some(
        SchemaRef::new({
          defs: decoded.graph.defs,
          root: decode_root_type(decoded, root),
        }),
      )
  }
}

///|
fn decode_agent_type(
  registered : @common.RegisteredAgentType,
) -> AgentType raise ReflectError {
  let raw = registered.agent_type
  let decoded = @model.schema_graph_roots_from_wit(raw.schema) catch {
    error => raise Schema("failed to decode reflected schema: \{repr(error)}")
  }
  let methods : Array[AgentMethod] = []
  for raw_method in raw.methods {
    methods.push({
      name: raw_method.name,
      description: raw_method.description,
      prompt_hint: raw_method.prompt_hint,
      input: decode_input(decoded, raw_method.input_schema),
      output: decode_output(decoded, raw_method.output_schema),
    })
  }
  let config : Array[ReflectedConfigDeclaration] = []
  for declaration in raw.config {
    config.push({
      path: declaration.path,
      source: declaration.source,
      schema: SchemaRef::new({
        defs: decoded.graph.defs,
        root: decode_root_type(decoded, declaration.value_type),
      }),
      default_value: declaration.default_value.map(value => {
        @model_host.schema_value_from_wit(value) catch {
          error => raise Schema("invalid config default: " + repr(error))
        }
      }),
    })
  }
  {
    name: raw.type_name,
    description: raw.description,
    source_language: raw.source_language,
    mode: match raw.mode {
      DURABLE => Durable
      EPHEMERAL => Ephemeral
    },
    serial: raw.serial,
    constructor_input: decode_input(decoded, raw.constructor_.input_schema),
    methods,
    config,
  }
}

///|
#alias(get_all_actor_types)
pub fn get_all_agent_types() -> Array[AgentType] raise ReflectError {
  @agentHost.get_all_agent_types().map(decode_agent_type)
}

///|
#alias(get_actor_type)
pub fn get_agent_type(name : String) -> AgentType? raise ReflectError {
  match @agentHost.get_agent_type(name) {
    Some(agent_type) => Some(decode_agent_type(agent_type))
    None => None
  }
}

///|
/// Gets the deployed agent type that the type tag of an agent ID names.
/// Returns `None` when no deployed agent type has that tag.
#alias(get_actor_type_by_actor_id)
pub fn get_agent_type_by_agent_id(
  agent_id : @schema.AgentId,
) -> AgentType? raise ReflectError {
  match @agentHost.get_agent_type_by_agent_id(agent_id.to_wit()) {
    Some(agent_type) => Some(decode_agent_type(agent_type))
    None => None
  }
}

///|
pub fn AgentType::find_method(self : AgentType, name : String) -> AgentMethod? {
  self.methods.iter().find_first(entry => entry.name == name)
}

///|
fn AgentType::require_durable(
  self : AgentType,
  operation : String,
) -> Unit raise ReflectError {
  guard self.mode == Durable else {
    raise Identity("\{operation} is unavailable for ephemeral agents")
  }
}

///|
fn AgentType::client(
  self : AgentType,
  transport : Transport,
) -> ReflectedAgentClient {
  { agent_type: self, transport, }
}

///|
/// Connects to the keyed agent of the constructor value, which the host
/// creates when it is missing.
pub fn AgentType::upsert_value(
  self : AgentType,
  constructor_value : @model.SchemaValue,
) -> ReflectedAgentClient raise ReflectError {
  self.require_durable("upsert")
  self.constructor_input.validate_value(constructor_value)
  self.client(Transport::upsert(self.name, constructor_value))
}

///|
pub fn AgentType::upsert_json(
  self : AgentType,
  constructor_json : Json,
) -> ReflectedAgentClient raise ReflectError {
  self.upsert_value(self.constructor_input.pack_json(constructor_json))
}

///|
/// Connects to the existing agent of this type with the given ID. An unknown
/// ID, or the ID of an agent of another type, raises `Remote(NotFound(_))`.
pub fn AgentType::get_by_id(
  self : AgentType,
  agent_id : @schema.AgentId,
) -> ReflectedAgentClient raise ReflectError {
  self.require_durable("get by ID")
  self.client(Transport::get_by_id(self.name, agent_id))
}

///|
/// Creates a new agent of this type. With `keyed`, the new agent is the keyed
/// agent of the constructor value, and the creation raises
/// `Remote(Conflict(_))` when that agent already exists; otherwise it has no
/// key and a new ID. `config` values are validated against the reflected
/// configuration declarations, and `env` adds environment variables to the
/// ones the manifest defines.
pub async fn AgentType::create_value(
  self : AgentType,
  constructor_value : @model.SchemaValue,
  keyed~ : Bool = false,
  config~ : Array[ReflectedConfigValue] = [],
  env~ : Array[(String, String)] = [],
) -> ReflectedAgentClient {
  self.require_durable("create")
  self.constructor_input.validate_value(constructor_value)
  let overrides = self.validate_config_values(config)
  self.client(
    Transport::create(self.name, constructor_value, keyed, overrides, env),
  )
}

///|
pub async fn AgentType::create_json(
  self : AgentType,
  constructor_json : Json,
  keyed~ : Bool = false,
  config~ : Array[ReflectedConfigJsonValue] = [],
  env~ : Array[(String, String)] = [],
) -> ReflectedAgentClient {
  self.require_durable("create")
  let constructor_value = self.constructor_input.pack_json(constructor_json)
  let overrides = self.pack_config_json(config)
  self.client(
    Transport::create(self.name, constructor_value, keyed, overrides, env),
  )
}

///|
/// Addresses an ephemeral agent type: every invocation runs on a new one-shot
/// instance, whose ID the invocation metadata returns.
pub fn AgentType::ephemeral_value(
  self : AgentType,
  constructor_value : @model.SchemaValue,
) -> ReflectedAgentClient raise ReflectError {
  guard self.mode == Ephemeral else {
    raise Identity("ephemeral invocation is unavailable for durable agents")
  }
  self.constructor_input.validate_value(constructor_value)
  self.client(Transport::upsert(self.name, constructor_value))
}

///|
pub fn AgentType::ephemeral_json(
  self : AgentType,
  constructor_json : Json,
) -> ReflectedAgentClient raise ReflectError {
  self.ephemeral_value(self.constructor_input.pack_json(constructor_json))
}

///|
/// The ID of the agent this client connects to. On an upsert client the host
/// creates the agent when it is missing, without invoking a method.
pub async fn ReflectedAgentClient::agent_id(
  self : ReflectedAgentClient,
) -> @schema.AgentId {
  self.transport.agent_id()
}

///|
fn ReflectedAgentClient::require_method(
  self : ReflectedAgentClient,
  name : String,
) -> AgentMethod raise ReflectError {
  match self.agent_type.find_method(name) {
    Some(entry) => entry
    None =>
      raise Discovery(
        "agent type '" + self.agent_type.name + "' has no method '" + name + "'",
      )
  }
}

///|
/// Sets the scope card that awaited invocations of this client attach when the
/// call does not pass its own `scope_card`. `None` removes the default. The
/// client borrows the card; trigger and schedule invocations never attach it.
pub fn ReflectedAgentClient::set_default_scope_card(
  self : ReflectedAgentClient,
  card : @permissions.ScopeCard?,
) -> Unit {
  self.transport.default_scope_card = card
}

///|
/// `scope_card` lends an invocation-local scope card to the callee for this
/// call and overrides the client default. The card is borrowed, not consumed.
pub async fn ReflectedAgentClient::invoke_value(
  self : ReflectedAgentClient,
  method_name : String,
  input : @model.SchemaValue,
  scope_card? : @permissions.ScopeCard,
) -> InvocationOutput[@model.SchemaValue?] {
  let entry = self.require_method(method_name)
  entry.input.validate_value(input)
  let invocation = self.transport.invoke_value(method_name, input, scope_card)
  {
    metadata: invocation.metadata,
    value: validate_output(entry, invocation.value),
  }
}

///|
/// `scope_card` lends an invocation-local scope card to the callee for this
/// call and overrides the client default. The card is borrowed, not consumed.
pub async fn ReflectedAgentClient::invoke_json(
  self : ReflectedAgentClient,
  method_name : String,
  input : Json,
  scope_card? : @permissions.ScopeCard,
) -> InvocationOutput[Json?] {
  let entry = self.require_method(method_name)
  let invocation = self.transport.invoke_value(
    method_name,
    entry.input.pack_json(input),
    scope_card,
  )
  {
    metadata: invocation.metadata,
    value: unpack_output_json(entry, invocation.value),
  }
}

///|
/// Reads a method's result as canonical JSON against the snapshot.
fn unpack_output_json(
  entry : AgentMethod,
  output : @model.SchemaValue?,
) -> Json? raise ReflectError {
  match (entry.output, output) {
    (None, None) => None
    (Some(schema), Some(value)) => {
      let json = {
        errdefer value.release_resources(@model_host.resource_drops())
        schema.unpack_json(value)
      }
      value.release_resources(@model_host.resource_drops())
      Some(json)
    }
    (None, Some(value)) => {
      value.release_resources(@model_host.resource_drops())
      raise Schema("unit method returned a value")
    }
    (Some(_), None) => raise Schema("value-returning method returned unit")
  }
}

///|
/// Starts a method without waiting for its result, and returns the handle of
/// the invocation once the target has durably accepted it. The handle's result
/// is validated against the snapshot. A trigger never attaches a scope card,
/// and is unavailable for a streaming method. The handle's methods raise
/// `@agentHost.RpcError`.
pub async fn ReflectedAgentClient::trigger_value(
  self : ReflectedAgentClient,
  method_name : String,
  input : @model.SchemaValue,
) -> @rpc.Invocation[@model.SchemaValue?] {
  let entry = self.require_method(method_name)
  entry.input.validate_value(input)
  reject_non_awaited_streams(entry, "trigger")
  self.transport.trigger_value(method_name, input, value => {
    validate_output(entry, value)
  })
}

///|
/// `trigger_value` with canonical JSON input, whose handle reads the result as
/// canonical JSON.
pub async fn ReflectedAgentClient::trigger_json(
  self : ReflectedAgentClient,
  method_name : String,
  input : Json,
) -> @rpc.Invocation[Json?] {
  let entry = self.require_method(method_name)
  reject_non_awaited_streams(entry, "trigger")
  self.transport.trigger_value(method_name, entry.input.pack_json(input), value => {
    unpack_output_json(entry, value)
  })
}

///|
/// Schedules a method for `scheduled_at`, and returns the handle of the
/// invocation once the target has durably accepted it; the handle can cancel
/// it until it starts. A schedule never attaches a scope card, and is
/// unavailable for a streaming method.
pub async fn ReflectedAgentClient::schedule_value(
  self : ReflectedAgentClient,
  scheduled_at : @systemClock.Instant,
  method_name : String,
  input : @model.SchemaValue,
) -> @rpc.Invocation[@model.SchemaValue?] {
  let entry = self.require_method(method_name)
  entry.input.validate_value(input)
  reject_non_awaited_streams(entry, "schedule")
  self.transport.schedule_value(scheduled_at, method_name, input, value => {
    validate_output(entry, value)
  })
}

///|
/// `schedule_value` with canonical JSON input, whose handle reads the result
/// as canonical JSON.
pub async fn ReflectedAgentClient::schedule_json(
  self : ReflectedAgentClient,
  scheduled_at : @systemClock.Instant,
  method_name : String,
  input : Json,
) -> @rpc.Invocation[Json?] {
  let entry = self.require_method(method_name)
  reject_non_awaited_streams(entry, "schedule")
  self.transport.schedule_value(
    scheduled_at,
    method_name,
    entry.input.pack_json(input),
    value => unpack_output_json(entry, value),
  )
}

///|
fn reject_non_awaited_streams(
  entry : AgentMethod,
  operation : String,
) -> Unit raise ReflectError {
  let output_contains_stream = match entry.output {
    Some(output) => output.contains_stream()
    None => false
  }
  guard !entry.input.contains_stream() && !output_contains_stream else {
    raise Schema(
      operation + " is unavailable for streaming method '" + entry.name + "'",
    )
  }
}

///|
/// Checks a method's result against the snapshot.
fn validate_output(
  entry : AgentMethod,
  output : @model.SchemaValue?,
) -> @model.SchemaValue? raise ReflectError {
  match (entry.output, output) {
    (None, None) => output
    (Some(schema), Some(value)) => {
      {
        errdefer value.release_resources(@model_host.resource_drops())
        schema.validate_value(value)
      }
      output
    }
    (None, Some(value)) => {
      value.release_resources(@model_host.resource_drops())
      raise Schema("unit method returned a value")
    }
    (Some(_), None) => raise Schema("single-output method returned no value")
  }
}

///|
pub fn ReflectedAgentClient::drop(self : ReflectedAgentClient) -> Unit {
  self.transport.drop()
}
