///|
/// A selected argument in a discovered tool command's canonical input.
#derive(Debug, Eq)
pub struct ToolArgument {
  kind : String
  name : String
  aliases : Array[String]
  short : Char?
  required : Bool
  default : @model.SchemaValue?
  schema : SchemaRef
  optional_carrier : Bool
  priv defaulted : Bool
}

///|
/// A snapshot of one tool registration visible to the calling component.
#derive(Debug, Eq)
pub struct ToolType {
  lookup_name : String
  definition : @toolCommon.Tool
  implemented_by : @types.ComponentId
  priv decoded : @model.DecodedSchemaGraph
}

///|
#derive(Debug, Eq)
pub struct ReflectedToolClient {
  tool : ToolType
}

///|
#derive(Debug, Eq)
pub struct ToolCommand {
  tool : ToolType
  path : Array[String]
  body : @toolCommon.CommandBody?
  subcommands : Array[String]
  arguments : Array[ToolArgument]
  input_schema : SchemaRef
  priv wire_input : @model.SchemaGraph
  result : SchemaRef?
}

///|
pub fn ToolArgument::kind(self : ToolArgument) -> String {
  self.kind
}

///|
pub fn ToolArgument::name(self : ToolArgument) -> String {
  self.name
}

///|
pub fn ToolArgument::aliases(self : ToolArgument) -> Array[String] {
  self.aliases.copy()
}

///|
pub fn ToolArgument::short(self : ToolArgument) -> Char? {
  self.short
}

///|
pub fn ToolArgument::required(self : ToolArgument) -> Bool {
  self.required
}

///|
fn schema_value_contains_capability(value : @model.SchemaValue) -> Bool {
  match value {
    Record(values) | Tuple(values) | List(values) | FixedList(values) => {
      for value in values {
        if schema_value_contains_capability(value) {
          return true
        }
      }
      false
    }
    Variant(_, payload)
    | Option(payload)
    | ResultOk(payload)
    | ResultErr(payload) =>
      match payload {
        Some(value) => schema_value_contains_capability(value)
        None => false
      }
    Map(entries) => {
      for entry in entries {
        if schema_value_contains_capability(entry.key) ||
          schema_value_contains_capability(entry.value) {
          return true
        }
      }
      false
    }
    Union(_, body) => schema_value_contains_capability(body)
    Secret(_) | QuotaToken(_) | Stream(_) | PermissionCard(_) => true
    _ => false
  }
}

///|
pub fn ToolArgument::default(
  self : ToolArgument,
) -> @model.SchemaValue? raise ReflectError {
  match self.default {
    Some(value) => {
      if schema_value_contains_capability(value) {
        raise Schema("tool argument defaults cannot contain capabilities")
      }
      let encoded = @model.schema_value_to_wit(value) catch {
        error =>
          raise Schema("failed to copy tool argument default: \{repr(error)}")
      }
      Some(
        @model_host.schema_value_from_wit(encoded) catch {
          error =>
            raise Schema("failed to copy tool argument default: \{repr(error)}")
        },
      )
    }
    None => None
  }
}

///|
pub fn ToolArgument::schema(self : ToolArgument) -> SchemaRef {
  self.schema
}

///|
pub fn ToolType::lookup_name(self : ToolType) -> String {
  self.lookup_name
}

///|
pub fn ToolType::version(self : ToolType) -> String {
  self.definition.version
}

///|
pub fn ToolType::implemented_by(self : ToolType) -> @types.ComponentId {
  self.implemented_by
}

///|
#alias(function)
pub fn ReflectedToolClient::tool(self : ReflectedToolClient) -> ToolType {
  self.tool
}

///|
#alias(function)
pub fn ToolCommand::tool(self : ToolCommand) -> ToolType {
  self.tool
}

///|
pub fn ToolCommand::path(self : ToolCommand) -> Array[String] {
  self.path.copy()
}

///|
pub fn ToolCommand::subcommands(self : ToolCommand) -> Array[String] {
  self.subcommands.copy()
}

///|
pub fn ToolCommand::arguments(self : ToolCommand) -> Array[ToolArgument] {
  self.arguments.copy()
}

///|
pub fn ToolCommand::input_schema(self : ToolCommand) -> SchemaRef {
  self.input_schema
}

///|
pub fn ToolCommand::result(self : ToolCommand) -> SchemaRef? {
  self.result
}

///|
pub fn ToolCommand::is_callable(self : ToolCommand) -> Bool {
  self.body is Some(_)
}

///|
#derive(Debug, Eq)
pub(all) struct ReflectedToolCustomError {
  name : String
  payload : @model.TypedSchemaValue
}

///|
fn reflected_invalid_input(
  message : String,
) -> @tool.ToolError[ReflectedToolCustomError] {
  @tool.ToolError::RemoteTool(@tool.RemoteToolError::InvalidInput(message))
}

///|
fn[E] reflected_protocol_error(message : String) -> @tool.ToolError[E] {
  @tool.tool_protocol_error(message)
}

///|
async fn[E] encode_reflected_input(
  input : @model.TypedSchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[@types.TypedSchemaValue, @tool.ToolError[E]] {
  try {
    errdefer {
      input.value.rollback_input_resources(@model_host.resource_drops())
      if stdin is Some(stream) {
        stream.drop_sync()
      }
    }
    @model.typed_schema_value_to_wit_async(input)
  } catch {
    error =>
      Err(
        reflected_protocol_error("failed to encode tool input: \{Repr(error)}"),
      )
  } noraise {
    wire => Ok(wire)
  }
}

///|
fn[E] decode_reflected_result(
  result : @toolCommon.InvocationResult,
) -> Result[@tool.InvocationResult, @tool.ToolError[E]] {
  let decoded = match result.result {
    Some(value) => {
      let decoded = @model_host.typed_schema_value_from_wit(value) catch {
        error => {
          match result.stdout {
            Some(stdout) => stdout.drop_sync()
            None => ()
          }
          match result.stderr {
            Some(stderr) => stderr.drop_sync()
            None => ()
          }
          return Err(
            reflected_protocol_error(
              "failed to decode tool result: \{Repr(error)}",
            ),
          )
        }
      }
      Some(decoded)
    }
    None => None
  }
  Ok({ result: decoded, stdout: result.stdout, stderr: result.stderr, })
}

///|
struct ReflectedToolInvocation {
  command : ToolCommand
  invocation : @tool.ToolInvocation[ReflectedToolCustomError]
  terminal : Ref[
    Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]]?,
  ]
}

///|
#derive(Debug, Eq)
pub(all) struct DynamicToolClient {
  name : String
}

///|
/// A caller-owned typed tool definition. The supplied client factory may expose
/// any compile-time command subset and performs no deployment discovery or
/// compatibility preflight.
pub(all) struct ToolClientDefinition[Client] {
  name : String?
  priv create_client : (String) -> Client
}

///|
pub fn[Client] ToolClientDefinition::named(
  name : String,
  create_client : (String) -> Client,
) -> ToolClientDefinition[Client] {
  { name: Some(name), create_client, }
}

///|
pub fn[Client] ToolClientDefinition::unnamed(
  create_client : (String) -> Client,
) -> ToolClientDefinition[Client] {
  { name: None, create_client, }
}

///|
pub fn[Client] ToolClientDefinition::client(
  self : ToolClientDefinition[Client],
) -> Client raise ReflectError {
  match self.name {
    Some(name) => self.client_for(name)
    None =>
      raise Discovery(
        "a nameless tool client definition requires a target name",
      )
  }
}

///|
pub fn[Client] ToolClientDefinition::client_for(
  self : ToolClientDefinition[Client],
  target_name : String,
) -> Client raise ReflectError {
  let name = self.name.unwrap_or(target_name)
  guard !name.trim().is_empty() else {
    raise Discovery("tool client target name cannot be empty")
  }
  (self.create_client)(name)
}

///|
#alias(get_all_function_types)
pub async fn get_all_tool_types() -> Array[ToolType] raise ReflectError {
  let registered_tools = @toolHost.get_all_tools() catch {
    error => raise Discovery("tool discovery failed: \{error}")
  }
  let result : Array[ToolType] = []
  for registered in registered_tools {
    result.push(ToolType::from_registered(registered))
  }
  result
}

///|
#alias(get_function_type)
pub async fn get_tool_type(name : String) -> ToolType raise ReflectError {
  let found = @toolHost.get_tool(name) catch {
    error => raise Discovery("tool discovery failed: \{error}")
  }
  match found {
    Some(registered) => ToolType::from_registered(registered)
    None => raise Discovery("tool '" + name + "' was not found")
  }
}

///|
pub fn ToolType::from_registered(
  registered : @toolHost.RegisteredTool,
) -> ToolType raise ReflectError {
  guard registered.definition.commands.nodes.length() > 0 else {
    raise Discovery("tool '" + registered.lookup_name + "' has no root command")
  }
  let decoded = @model.schema_graph_roots_from_wit(registered.definition.schema) catch {
    error => raise Schema("failed to decode tool schema: \{Repr(error)}")
  }
  {
    lookup_name: registered.lookup_name,
    definition: registered.definition,
    implemented_by: registered.implemented_by,
    decoded,
  }
}

///|
fn tool_schema_at(
  tool : ToolType,
  root : Int32,
) -> SchemaRef raise ReflectError {
  guard tool.decoded.roots.get(root) is Some(selected) else {
    raise Schema("tool schema root index \{root} is out of range")
  }
  SchemaRef::new({ defs: tool.decoded.graph.defs, root: selected, })
}

///|
fn tool_option_argument(
  tool : ToolType,
  spec : @toolCommon.OptionSpec,
) -> ToolArgument raise ReflectError {
  let scalar_shape = match spec.shape {
    Scalar(_) | OptionalScalar(_) => true
    RepeatableList(_) | RepeatableMap(_) => false
  }
  let optional_carrier = !spec.required && spec.default is None && scalar_shape
  let defaulted = scalar_shape && spec.default is Some(_)
  let schema = match spec.shape {
    Scalar(root) | OptionalScalar(root) => tool_schema_at(tool, root)
    RepeatableList(shape) => {
      let item = tool_schema_at(tool, shape.item_type)
      SchemaRef::new({
        defs: item.graph.defs,
        root: @model.schema_type(List(item.root)),
      })
    }
    RepeatableMap(shape) => tool_schema_at(tool, shape.map_type)
  }
  {
    kind: "option",
    name: spec.long,
    aliases: spec.aliases,
    short: spec.short,
    required: spec.required,
    default: match spec.default {
      Some(value) =>
        Some(
          @model_host.schema_value_from_wit(value) catch {
            error =>
              raise Schema("failed to decode tool default: \{Repr(error)}")
          },
        )
      None => None
    },
    schema,
    optional_carrier,
    defaulted,
  }
}

///|
fn tool_flag_argument(
  tool : ToolType,
  spec : @toolCommon.FlagSpec,
) -> ToolArgument {
  let root = match spec.shape {
    BoolFlag(_) => @model.schema_type(Bool)
    CountFlag(_) => @model.schema_type(U32(None))
  }
  {
    kind: "flag",
    name: spec.long,
    aliases: spec.aliases,
    short: spec.short,
    required: false,
    default: Some(
      match spec.shape {
        BoolFlag(shape) => @model.SchemaValue::Bool(shape.default)
        CountFlag(_) => @model.SchemaValue::U32(0U)
      },
    ),
    schema: SchemaRef::new({ defs: tool.decoded.graph.defs, root, }),
    optional_carrier: false,
    defaulted: true,
  }
}

///|
pub fn ToolType::command(
  self : ToolType,
  path : Array[String],
) -> ToolCommand raise ReflectError {
  let nodes = self.definition.commands.nodes
  let mut index = 0
  let indices : Array[Int32] = [0]
  let canonical : Array[String] = []
  for segment in path {
    let next = nodes[index].subcommands
      .iter()
      .find_first(fn(child) {
        let node = nodes[child]
        node.name == segment || node.aliases.contains(segment)
      })
    index = match next {
      Some(next) => next
      None => raise Discovery("tool command '" + segment + "' was not found")
    }
    indices.push(index)
    canonical.push(nodes[index].name)
  }
  let body = nodes[index].body
  let local_names : Array[String] = []
  match body {
    Some(body) => {
      for item in body.positionals.fixed {
        local_names.push(item.name)
      }
      match body.positionals.tail {
        Some(item) => local_names.push(item.name)
        None => ()
      }
      for item in body.options {
        local_names.push(item.long)
        local_names.append(item.aliases)
      }
      for item in body.flags {
        local_names.push(item.long)
        local_names.append(item.aliases)
      }
    }
    None => ()
  }
  let arguments : Array[ToolArgument] = []
  for node_index in indices {
    let node = nodes[node_index]
    for item in node.globals.options {
      let argument = tool_option_argument(self, item)
      if !local_names.contains(argument.name) &&
        !argument.aliases.any(fn(alternative) {
          local_names.contains(alternative)
        }) {
        arguments.push(argument)
      }
    }
    for item in node.globals.flags {
      let argument = tool_flag_argument(self, item)
      if !local_names.contains(argument.name) &&
        !argument.aliases.any(fn(alternative) {
          local_names.contains(alternative)
        }) {
        arguments.push(argument)
      }
    }
  }
  match body {
    Some(body) => {
      for item in body.positionals.fixed {
        arguments.push({
          kind: "positional",
          name: item.name,
          aliases: [],
          short: None,
          required: item.required,
          default: match item.default {
            Some(value) =>
              Some(
                @model_host.schema_value_from_wit(value) catch {
                  error =>
                    raise Schema(
                      "failed to decode tool default: \{Repr(error)}",
                    )
                },
              )
            None => None
          },
          schema: tool_schema_at(self, item.type_),
          optional_carrier: !item.required && item.default is None,
          defaulted: item.default is Some(_),
        })
      }
      match body.positionals.tail {
        Some(item) => {
          let inner = tool_schema_at(self, item.item_type)
          arguments.push({
            kind: "tail",
            name: item.name,
            aliases: [],
            short: None,
            required: item.min > 0,
            default: None,
            schema: SchemaRef::new({
              defs: inner.graph.defs,
              root: @model.schema_type(List(inner.root)),
            }),
            optional_carrier: false,
            defaulted: false,
          })
        }
        None => ()
      }
      for item in body.options {
        arguments.push(tool_option_argument(self, item))
      }
      for item in body.flags {
        arguments.push(tool_flag_argument(self, item))
      }
    }
    None => ()
  }
  let input_fields : Array[@model.NamedFieldType] = []
  for argument in arguments {
    input_fields.push({
      name: argument.name,
      body: if argument.optional_carrier &&
        !@model.schema_root_is_option(argument.schema.graph) {
        @model.schema_type(Option(argument.schema.root))
      } else {
        argument.schema.root
      },
      metadata: @model.empty_metadata(),
    })
  }
  let result = match body {
    Some(body) =>
      match body.result {
        Some(spec) => Some(tool_schema_at(self, spec.type_))
        None => None
      }
    None => None
  }
  let input_root = @model.schema_type(Record(input_fields))
  let field_graphs = arguments.map(argument => {
    @model.schema_graph_closure({
      defs: argument.schema.graph.defs,
      root: argument.schema.root,
    })
  })
  let defs = @model.merge_graph_defs(field_graphs) catch {
    error => raise Schema("failed to merge tool input schemas: \{Repr(error)}")
  }
  let wire_input : @model.SchemaGraph = { defs, root: input_root, }
  let root_defaults : Map[String, @model.SchemaValue] = Map([])
  for argument in arguments {
    match argument.default {
      Some(default) =>
        if argument.defaulted && !schema_value_contains_capability(default) {
          root_defaults[argument.name] = default
        }
      None => ()
    }
  }
  {
    tool: self,
    path: canonical,
    body,
    subcommands: nodes[index].subcommands.map(child => nodes[child].name),
    arguments,
    input_schema: SchemaRef::new(wire_input, root_defaults~),
    wire_input,
    result,
  }
}

///|
pub fn ToolType::client(self : ToolType) -> ReflectedToolClient {
  { tool: self, }
}

///|
pub fn ReflectedToolClient::command(
  self : ReflectedToolClient,
  path : Array[String],
) -> ToolCommand raise ReflectError {
  self.tool.command(path)
}

///|
/// Pack canonical JSON input against the command's canonical input record and
/// check its constraints. An omitted scalar option, fixed positional, or flag
/// takes its declared default (`0` for a count flag); other omitted
/// non-option arguments are rejected. The packed value is the unchanged wire
/// record.
pub fn ToolCommand::pack_json(
  self : ToolCommand,
  input : Json,
) -> Result[@model.SchemaValue, @tool.ToolError[ReflectedToolCustomError]] {
  if self.body is None {
    return Err(
      reflected_invalid_input(
        "selected command is a namespace and cannot be invoked",
      ),
    )
  }
  let value = self.input_schema.pack_json(input) catch {
    error => return Err(reflected_invalid_input("\{Repr(error)}"))
  }
  match self.check_constraints(value) {
    Ok(_) => Ok(value)
    Err(error) => Err(error)
  }
}

///|
fn ToolCommand::checked_input(
  self : ToolCommand,
  input : @model.SchemaValue,
) -> Result[@model.TypedSchemaValue, @tool.ToolError[ReflectedToolCustomError]] {
  if self.body is None {
    return Err(
      reflected_invalid_input(
        "selected command is a namespace and cannot be invoked",
      ),
    )
  }
  self.input_schema.validate_value(input) catch {
    error => return Err(reflected_invalid_input("\{Repr(error)}"))
  }
  match self.check_constraints(input) {
    Ok(_) => Ok({ graph: self.wire_input, value: input, })
    Err(error) => Err(error)
  }
}

///|
fn ToolCommand::check_constraints(
  self : ToolCommand,
  value : @model.SchemaValue,
) -> Result[Unit, @tool.ToolError[ReflectedToolCustomError]] {
  let fields = match value {
    Record(fields) => fields
    _ => return Err(reflected_invalid_input("tool input must be a record"))
  }
  if fields.length() != self.arguments.length() {
    return Err(
      reflected_invalid_input("tool input field count differs from declaration"),
    )
  }
  let constraints = match self.body {
    Some(body) => body.constraints
    None =>
      return Err(
        reflected_invalid_input(
          "selected command is a namespace and cannot be invoked",
        ),
      )
  }
  for constraint in constraints {
    let okay = match constraint {
      RequiresAll(refs) => self.constraint_refs_match(refs, fields, true)
      RequiresAny(refs) => self.constraint_refs_match(refs, fields, false)
      AllOrNone(refs) => {
        let count = refs
          .iter()
          .filter(fn(reference) {
            self.constraint_ref_matches(reference, fields)
          })
          .count()
        count == 0 || count == refs.length()
      }
      MutexGroups(groups) => {
        let count = groups
          .iter()
          .filter(fn(group) {
            self.constraint_refs_match(group.refs, fields, true)
          })
          .count()
        count <= 1
      }
      Implies(item) =>
        !self.constraint_refs_match(item.lhs, fields, item.lhs_quant == ALL) ||
        self.constraint_refs_match(item.rhs, fields, item.rhs_quant == ALL)
      Forbids(item) =>
        !self.constraint_refs_match(item.lhs, fields, item.lhs_quant == ALL) ||
        !self.constraint_refs_match(item.rhs, fields, false)
    }
    if !okay {
      return Err(reflected_invalid_input("tool command constraint failed"))
    }
  }
  Ok(())
}

///|
fn ToolCommand::constraint_refs_match(
  self : ToolCommand,
  refs : Array[@toolCommon.Ref],
  values : Array[@model.SchemaValue],
  all : Bool,
) -> Bool {
  if all {
    refs.all(fn(reference) { self.constraint_ref_matches(reference, values) })
  } else {
    refs.any(fn(reference) { self.constraint_ref_matches(reference, values) })
  }
}

///|
fn ToolCommand::constraint_ref_matches(
  self : ToolCommand,
  reference : @toolCommon.Ref,
  values : Array[@model.SchemaValue],
) -> Bool {
  let name = match reference {
    Present(name) => name
    ValueIs(item) => item.name
  }
  let mut index = -1
  for i = 0; i < self.arguments.length(); i = i + 1 {
    let argument = self.arguments[i]
    if argument.name == name || argument.aliases.contains(name) {
      index = i
      break
    }
  }
  if index < 0 {
    return false
  }
  let actual = values[index]
  match reference {
    Present(_) =>
      if self.arguments[index].kind == "flag" {
        match self.arguments[index].default {
          Some(default) => actual != default
          None => false
        }
      } else if self.arguments[index].default == Some(actual) {
        false
      } else {
        match actual {
          Option(inner) => inner is Some(_)
          List(values) | FixedList(values) => !values.is_empty()
          Map(entries) => !entries.is_empty()
          Bool(value) => value
          U32(value) => value != 0U
          _ => true
        }
      }
    ValueIs(item) => {
      let expected = @model_host.schema_value_from_wit(item.value) catch {
        _ => return false
      }
      tool_value_matches(actual, expected)
    }
  }
}

///|
fn tool_value_matches(
  actual : @model.SchemaValue,
  expected : @model.SchemaValue,
) -> Bool {
  if actual == expected {
    return true
  }
  match actual {
    Option(Some(inner)) => tool_value_matches(inner, expected)
    List(values) | FixedList(values) =>
      values.any(value => tool_value_matches(value, expected))
    Map(entries) =>
      entries.any(entry => tool_value_matches(entry.value, expected))
    _ => false
  }
}

///|
fn ToolCommand::decode_result(
  self : ToolCommand,
  wire_outcome : @toolCommon.InvocationResult,
) -> Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]] {
  let outcome = match decode_reflected_result(wire_outcome) {
    Ok(outcome) => outcome
    Err(error) => return Err(error)
  }
  match outcome.stdout {
    Some(stdout) => {
      stdout.drop_sync()
      return Err(
        reflected_protocol_error(
          "remote tool returned an embedded stdout stream",
        ),
      )
    }
    None => ()
  }
  match outcome.stderr {
    Some(stderr) => {
      stderr.drop_sync()
      return Err(
        reflected_protocol_error(
          "remote tool returned an embedded stderr stream",
        ),
      )
    }
    None => ()
  }
  match (self.result, outcome.result) {
    (None, None) => Ok(None)
    (Some(schema), Some(payload)) => {
      if payload.graph.root != schema.root {
        payload.value.release_resources(@model_host.resource_drops())
        return Err(
          reflected_protocol_error(
            "remote tool result schema does not match its declaration",
          ),
        )
      }
      schema.validate_value(payload.value) catch {
        error => {
          payload.value.release_resources(@model_host.resource_drops())
          return Err(reflected_protocol_error("\{Repr(error)}"))
        }
      }
      Ok(Some(payload.value))
    }
    (_, Some(payload)) => {
      payload.value.release_resources(@model_host.resource_drops())
      Err(reflected_protocol_error("remote tool returned an unexpected value"))
    }
    _ => Err(reflected_protocol_error("remote tool omitted a declared value"))
  }
}

///|
fn ToolCommand::decode_error(
  self : ToolCommand,
  name : String,
  payload : @model.TypedSchemaValue,
) -> Result[ReflectedToolCustomError, String]? {
  let errors = match self.body {
    Some(body) => body.errors
    None => return None
  }
  let declaration = errors.iter().find_first(fn(item) { item.name == name })
  match declaration {
    None => None
    Some(declaration) =>
      match declaration.payload {
        Some(root) => {
          let schema = tool_schema_at(self.tool, root) catch {
            error => return Some(Err("\{Repr(error)}"))
          }
          if payload.graph.root != schema.root {
            return Some(Err("custom tool error has the wrong schema"))
          }
          schema.validate_value(payload.value) catch {
            error => return Some(Err("\{Repr(error)}"))
          }
          Some(Ok({ name, payload, }))
        }
        None =>
          match payload.value {
            Tuple(elements) if elements.is_empty() =>
              Some(Ok({ name, payload, }))
            _ => Some(Err("custom tool error has an unexpected payload"))
          }
      }
  }
}

///|
pub async fn ToolCommand::start_value(
  self : ToolCommand,
  input : @model.SchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[ReflectedToolInvocation, @tool.ToolError[ReflectedToolCustomError]] {
  let body = match self.body {
    Some(body) => body
    None =>
      return Err(
        reflected_invalid_input(
          "selected command is a namespace and cannot be invoked",
        ),
      )
  }
  if body.stdin is Some(spec) && spec.required && stdin is None {
    return Err(reflected_invalid_input("command requires stdin"))
  }
  let input = match self.checked_input(input) {
    Ok(input) => input
    Err(error) => return Err(error)
  }
  let client = match @tool.ToolClient::try_new(self.tool.lookup_name) {
    Ok(client) => client
    Err(error) => {
      input.value.rollback_input_resources(@model_host.resource_drops())
      match stdin {
        Some(stdin) => stdin.drop_sync()
        None => ()
      }
      return Err(error)
    }
  }
  defer client.drop()
  let wire_input = match encode_reflected_input(input, stdin~) {
    Ok(input) => input
    Err(error) => return Err(error)
  }
  let started = client.start(
    self.path,
    wire_input,
    stdin,
    body.stdout is Some(_),
    body.stderr is Some(_),
    self.wire_error_decoder(),
  )
  match started {
    Ok(invocation) => Ok({ command: self, invocation, terminal: Ref(None), })
    Err(error) => Err(error)
  }
}

///|
pub async fn ToolCommand::invoke_value(
  self : ToolCommand,
  input : @model.SchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]] {
  let body = match self.body {
    Some(body) => body
    None =>
      return Err(
        reflected_invalid_input(
          "selected command is a namespace and cannot be invoked",
        ),
      )
  }
  if body.stdout is Some(spec) && spec.required {
    return Err(
      reflected_invalid_input("command requires caller-readable stdout"),
    )
  }
  if body.stderr is Some(spec) && spec.required {
    return Err(
      reflected_invalid_input("command requires caller-readable stderr"),
    )
  }
  let started = match self.start_value(input, stdin~) {
    Ok(started) => started
    Err(error) => return Err(error)
  }
  defer started.drop()
  if body.stdout is Some(_) || body.stderr is Some(_) {
    let collected = started.collect()
    match collected.result {
      Err(error) => Err(error)
      Ok(result) =>
        match (collected.stdout, collected.stderr) {
          (Err(error), _) => raise error
          (_, Err(error)) => raise error
          (Ok(_), Ok(_)) => Ok(result)
        }
    }
  } else {
    started.get()
  }
}

///|
pub async fn ToolCommand::invoke_json(
  self : ToolCommand,
  input : Json,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[Json?, @tool.ToolError[ReflectedToolCustomError]] {
  let packed = match self.pack_json(input) {
    Ok(value) => value
    Err(error) => return Err(error)
  }
  let result = match self.invoke_value(packed, stdin~) {
    Ok(result) => result
    Err(error) => return Err(error)
  }
  match (self.result, result) {
    (Some(schema), Some(value)) => {
      let json = schema.unpack_json(value) catch {
        error => {
          value.release_resources(@model_host.resource_drops())
          return Err(reflected_protocol_error("\{Repr(error)}"))
        }
      }
      value.release_resources(@model_host.resource_drops())
      Ok(Some(json))
    }
    _ => Ok(None)
  }
}

///|
pub async fn ToolCommand::trigger_value(
  self : ToolCommand,
  input : @model.SchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[
  @rpc.Invocation[
    Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]],
  ],
  @tool.ToolError[ReflectedToolCustomError],
] {
  let body = match self.body {
    Some(body) => body
    None =>
      return Err(
        reflected_invalid_input(
          "selected command is a namespace and cannot be invoked",
        ),
      )
  }
  if body.stdin is Some(spec) && spec.required && stdin is None {
    return Err(reflected_invalid_input("command requires stdin"))
  }
  let input = match self.checked_input(input) {
    Ok(input) => input
    Err(error) => return Err(error)
  }
  let client = match @tool.ToolClient::try_new(self.tool.lookup_name) {
    Ok(client) => client
    Err(error) => {
      input.value.rollback_input_resources(@model_host.resource_drops())
      if stdin is Some(stream) {
        stream.drop_sync()
      }
      return Err(error)
    }
  }
  defer client.drop()
  let wire = match encode_reflected_input(input, stdin~) {
    Ok(wire) => wire
    Err(error) => return Err(error)
  }
  client.trigger_wire(
    self.path,
    wire,
    stdin,
    self.wire_error_decoder(),
    value => self.decode_result(value),
    expected=Some(self.expected_result()),
  )
}

///|
pub async fn ToolCommand::trigger_json(
  self : ToolCommand,
  input : Json,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[
  @rpc.Invocation[Result[Json?, @tool.ToolError[ReflectedToolCustomError]]],
  @tool.ToolError[ReflectedToolCustomError],
] {
  match self.pack_json(input) {
    Ok(value) =>
      self
      .trigger_value(value, stdin~)
      .map(handle => handle.map(value => self.invocation_json(value)))
    Err(error) => Err(error)
  }
}

///|
pub fn ReflectedToolInvocation::cancel(self : ReflectedToolInvocation) -> Unit {
  self.invocation.cancel()
}

///|
pub fn ReflectedToolInvocation::drop(self : ReflectedToolInvocation) -> Unit {
  self.invocation.drop()
}

///|
pub fn ReflectedToolInvocation::stdout(
  self : ReflectedToolInvocation,
) -> @async-core.Stream[Byte]? {
  self.invocation.stdout_stream()
}

///|
pub fn ReflectedToolInvocation::stderr(
  self : ReflectedToolInvocation,
) -> @async-core.Stream[Byte]? {
  self.invocation.stderr_stream()
}

///|
pub async fn ReflectedToolInvocation::get(
  self : ReflectedToolInvocation,
) -> Result[@model.SchemaValue?, @tool.ToolError[ReflectedToolCustomError]] {
  if self.terminal.val is Some(result) {
    return result
  }
  let raw = self.invocation.get()
  if self.terminal.val is Some(result) {
    return result
  }
  let result = match raw {
    Ok(outcome) => self.command.decode_result(outcome)
    Err(error) => Err(error)
  }
  self.terminal.val = Some(result)
  result
}

///|
pub async fn ReflectedToolInvocation::collect(
  self : ReflectedToolInvocation,
) -> @tool.CollectedToolInvocation[
  @model.SchemaValue?,
  ReflectedToolCustomError,
] {
  let collected = self.invocation.collect()
  let result = if self.terminal.val is Some(result) {
    result
  } else {
    let result = collected.result.bind(value => {
      self.command.decode_result(value)
    })
    self.terminal.val = Some(result)
    result
  }
  { result, stdout: collected.stdout, stderr: collected.stderr, }
}

///|
pub fn DynamicToolClient::new(name : String) -> DynamicToolClient {
  { name, }
}

///|
pub async fn DynamicToolClient::invoke_value(
  self : DynamicToolClient,
  path : Array[String],
  input : @model.TypedSchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[@tool.InvocationResult, @tool.ToolError[ReflectedToolCustomError]] {
  let client = match @tool.ToolClient::try_new(self.name) {
    Ok(client) => client
    Err(error) => return Err(error)
  }
  let outcome = client.invoke_and_await(path, input, stdin, fn(name, payload) {
    Some(Ok({ name, payload, }))
  })
  client.drop()
  outcome
}

///|
pub async fn DynamicToolClient::start_value(
  self : DynamicToolClient,
  path : Array[String],
  input : @model.TypedSchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
  stdout~ : Bool = false,
  stderr~ : Bool = false,
) -> Result[
  @tool.ToolInvocation[ReflectedToolCustomError],
  @tool.ToolError[ReflectedToolCustomError],
] {
  let client = match @tool.ToolClient::try_new(self.name) {
    Ok(client) => client
    Err(error) => {
      input.value.rollback_input_resources(@model_host.resource_drops())
      match stdin {
        Some(stdin) => stdin.drop_sync()
        None => ()
      }
      return Err(error)
    }
  }
  defer client.drop()
  let wire_input = match encode_reflected_input(input, stdin~) {
    Ok(input) => input
    Err(error) => return Err(error)
  }
  let started = client.start(path, wire_input, stdin, stdout, stderr, fn(
    name,
    payload,
  ) {
    let decoded = @model_host.typed_schema_value_from_wit(payload) catch {
      error => return Some(Err("failed to decode tool error: \{Repr(error)}"))
    }
    Some(Ok({ name, payload: decoded, }))
  })
  started
}

///|
pub async fn DynamicToolClient::trigger_value(
  self : DynamicToolClient,
  path : Array[String],
  input : @model.TypedSchemaValue,
  stdin~ : @async-core.Stream[Byte]? = None,
) -> Result[
  @rpc.Invocation[
    Result[@tool.InvocationResult, @tool.ToolError[ReflectedToolCustomError]],
  ],
  @tool.ToolError[ReflectedToolCustomError],
] {
  let client = match @tool.ToolClient::try_new(self.name) {
    Ok(client) => client
    Err(error) => {
      input.value.rollback_input_resources(@model_host.resource_drops())
      if stdin is Some(stream) {
        stream.drop_sync()
      }
      return Err(error)
    }
  }
  defer client.drop()
  let outcome = client.trigger(path, input, stdin, fn(name, payload) {
    Some(Ok({ name, payload, }))
  })
  outcome
}
