///|
priv enum Failure {
  Rejected
}

///|
impl @function.FunctionErrorSchema for Failure with fn error_cases() {
  Ok([])
}

///|
impl @function.FunctionErrorSchema for Failure with fn to_error_payload_value(_) {
  Err("unused")
}

///|
impl @function.FunctionErrorSchema for Failure with fn from_error_payload_value(
  _,
  _,
) {
  Ok(Rejected)
}

///|
fn[T : @tool.ToolErrorSchema] old_error_constraint(_ : T) -> Unit {
  ()
}

///|
test "function facade preserves neutral constructors methods cases traits and registry" {
  let root : @function.CommandNodeDef = {
    name: "synonym-fixture",
    aliases: [],
    doc: { summary: "", description: "", examples: [], },
    globals: { options: [], flags: [], },
    subcommands: [],
    body: None,
    http: None,
  }
  let def : @function.FunctionDef = {
    version: "1.0.0",
    requires_filesystem: false,
    http_mount: None,
    commands: [root],
  }
  let old : @tool.ToolDef = def
  assert_eq(def.function_name(), old.tool_name())
  old_error_constraint(Failure::Rejected)
  let literal : @function.FunctionLiteral = @function.FunctionLiteral::Scalar(
    "value",
  )
  assert_true(literal is @tool.ToolLiteral::Scalar("value"))
  let before = @tool.discover_tools().length()
  @function.register_function_def(def)
  assert_eq(@tool.discover_tools().length(), before + 1)
  assert_eq(@function.discover_functions().length(), before + 1)
  assert_true(@core.registered_function_def("synonym-fixture") is Some(_))
  let error : @middleware.FunctionInvokeError[Int32] = @middleware.FunctionInvokeError::Tool(
    3,
  )
  assert_true(
    error.map_function(x => x + 1) is @middleware.ToolInvokeError::Tool(4),
  )
}

///|
test "actor reflection schema and management aliases preserve original type identity" {
  let ctor : @actors.ActorConstructorDef = {
    name: None,
    description: "",
    prompt_hint: None,
    input: [],
  }
  let old : @agents.AgentConstructorDef = ctor
  assert_eq(old.input.length(), 0)
  let id : @reflection.ActorType? = None
  let old_id : @reflection.AgentType? = id
  assert_true(old_id is None)
  let binary : @schema.ActorBinary? = None
  let _old_binary : @schema.AgentBinary? = binary
  let filter : @api.ActorAnyFilter? = None
  let _old_filter : @api.AgentAnyFilter? = filter
  assert_eq(
    @actors.get_all_registered_actors().length(),
    @agents.get_all_registered_agents().length(),
  )
}
