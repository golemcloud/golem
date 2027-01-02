///|
test "tool emitters generate root, leaf, registration, and typed clients" {
  let source =
    #|/// Search files.
    #|/// Root details.
    #|#derive.tool("grep", version="1.2.3")
    #|struct Grep {}
    #|
    #|#derive.arg("verbose", scope="global", kind="flag")
    #|pub fn Grep::grep(verbose : Bool, pattern : String) -> String { "" }
    #|
    #|#derive.arg("verbose", scope="global", kind="flag")
    #|#derive.arg("files", scope="tail")
    #|pub fn Grep::count(verbose : Bool, files : Array[String]) -> Unit { () }
  let tools = @lib.parse_tools([("grep.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(registration.contains("fn __golem_tool_def_Grep"))
  assert_true(registration.contains("@tool.register_wire_tool_invoker"))
  assert_true(registration.contains("Grep::count"))
  assert_true(registration.contains("subcommands: [1]"))
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(clients.contains("pub(all) struct GrepClient"))
  assert_true(clients.contains("GrepClient::new_for"))
  assert_true(clients.contains("GrepClient::count"))
  assert_true(clients.contains("[\"count\"]"))
  assert_true(clients.contains("@tool.NoToolError"))
}

///|
test "pure dispatcher, subtree authoring, and stdout support" {
  let dispatcher =
    #|#derive.tool
    #|struct Dispatcher {}
    #|pub fn Dispatcher::run(value : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("dispatcher.mbt", dispatcher)]),
    ),
  )
  assert_true(generated.contains("body: None"))
  let subtree =
    #|#derive.tool
    #|struct Root {}
    #|#derive.command(subtree="Child")
    #|pub fn Root::child() -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|pub fn Child::run(value : String) -> Unit { () }
  let subtree_generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("subtree.mbt", subtree)]),
    ),
  )
  assert_true(subtree_generated.contains("name: \"child\""))
  assert_true(subtree_generated.contains("fn __golem_tool_def_Child"))
  assert_false(subtree_generated.contains("@tool.register_subtool_def_invoker"))
  assert_true(subtree_generated.contains("__golem_tool_invoke_Root_subtree_0"))
  let subtree_clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("subtree.mbt", subtree)])),
  )
  assert_true(subtree_clients.contains("pub(all) struct RootChildClient"))
  assert_true(subtree_clients.contains("RootClient::child"))
  assert_true(subtree_clients.contains("RootChildClient::run"))
  assert_false(subtree_clients.contains("pub fn ChildClient::new()"))
  let stdout =
    #|#derive.tool
    #|struct Out {}
    #|pub fn Out::out(input : @asyncCore.Stream[Byte], output : @tool.ProviderOutput) -> Unit { () }
  let stdout_tools = @lib.parse_tools([("stdout.mbt", stdout)])
  let stdout_registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(stdout_tools),
  )
  assert_true(stdout_registration.contains("stdout: Some("))
  assert_true(stdout_registration.contains("match __golem_stdin"))
  assert_true(
    stdout_registration.contains("__golem_stdout : @tool.ProviderOutput?"),
  )
  assert_true(
    stdout_registration.contains("Some(__golem_output) => __golem_output"),
  )
  assert_false(stdout_registration.contains("@tool.new_stdout()"))
  assert_true(stdout_registration.contains("@tool.invocation_result_empty()"))
  let stdout_client = @formatter.impls_to_string(
    @lib.generate_tool_client_code(stdout_tools),
  )
  assert_true(stdout_client.contains("@tool.TypedToolInvocation[Unit"))
  assert_false(stdout_client.contains("output : @tool.ProviderOutput"))
  assert_true(stdout_client.contains("@tool.typed_invocation"))
}

///|
test "async tool commands generate async provider invokers" {
  let source =
    #|#derive.tool
    #|struct Streaming {}
    #|pub async fn Streaming::stream(input : @asyncCore.Stream[Byte], output : @tool.ProviderOutput) -> UInt64 { 0UL }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("streaming.mbt", source)]),
    ),
  )
  assert_true(generated.contains("async fn __golem_tool_invoke_Streaming"))
  assert_true(generated.contains("Streaming::stream"))
}

///|
test "labelled stdout is injected and returned by generated invoker" {
  let source =
    #|#derive.tool
    #|struct Out {}
    #|pub fn Out::out(output~ : @tool.ProviderOutput) -> Unit { ignore(output) }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("stdout.mbt", source)])),
  )
  assert_true(generated.contains("Some(__golem_output) => __golem_output"))
  assert_true(generated.contains("Out::out(output~)"))
  assert_true(generated.contains("@tool.invocation_result_empty()"))
}

///|
test "stdout result does not reuse the stream handle owned by the tool method" {
  let source =
    #|#derive.tool
    #|struct Out {}
    #|pub fn Out::out(output : @tool.ProviderOutput) -> Unit {
    #|  output.drop()
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("stdout.mbt", source)])),
  )
  assert_true(generated.contains("Some(__golem_output) => __golem_output"))
  assert_true(generated.contains("@tool.invocation_result_empty()"))
}

///|
test "stdout parameter is not shadowed by a generated result binding" {
  let source =
    #|#derive.tool
    #|struct Out {}
    #|pub fn Out::out(value : @tool.ProviderOutput) -> String {
    #|  ignore(value)
    #|  "ok"
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("stdout.mbt", source)])),
  )
  assert_false(
    generated.contains(
      "@tool.invocation_result_value_with_stdout(value, value)",
    ),
  )
  let compact = generated
    .replace_all(old=" ", new="")
    .replace_all(old="\n", new="")
  assert_true(
    compact.contains(
      "letvalue=match__golem_stdout{Some(__golem_output)=>__golem_output",
    ),
  )
  assert_true(
    compact.contains(
      "@tool.invocation_result_wire(__golem_value)catch{@types.ToolError::InvalidResult(message)",
    ),
  )
}

///|
test "stdout parameter cannot collide with reserved result binding" {
  let source =
    #|#derive.tool
    #|struct Out {}
    #|pub fn Out::out(__golem_value : @tool.ProviderOutput) -> String {
    #|  ignore(__golem_value)
    #|  "ok"
    #|}
  expect_tool_emit_error(source, "reserved __golem_ generator prefix")
}

///|
test "tool generated internals use runtime facades instead of consumer aliases" {
  let source =
    #|#derive.tool
    #|struct Out {}
    #|pub fn Out::out(output : @tool.ProviderOutput) -> Unit { ignore(output) }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("stdout.mbt", source)])),
  )
  assert_true(generated.contains("@tool.InvocationContext"))
  assert_true(generated.contains("Some(__golem_output) => __golem_output"))
  assert_false(generated.contains("@common.InvocationContext"))
  assert_false(generated.contains("@stdout.get_stdout()"))
}

///|
test "async tool commands use async ownership-aware invokers" {
  let source =
    #|#derive.tool
    #|struct AsyncTool {}
    #|pub async fn AsyncTool::run(value : String) -> String { value }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("async.mbt", source)])),
  )
  assert_true(generated.contains("async fn __golem_tool_invoke_AsyncTool"))
  assert_true(generated.contains("AsyncTool::run(value)"))
  assert_true(generated.contains("@tool.reject_wire_invocation"))
  assert_true(generated.contains("@tool.reject_undecoded_invocation"))
  assert_true(generated.contains("@schema.FromWire::read_wire"))
}

///|
test "generated invokers claim stdout only after fallible input decoding" {
  let source =
    #|#derive.tool
    #|struct StreamAfterInput {}
    #|pub fn StreamAfterInput::run(
    #|  output : @tool.ProviderOutput,
    #|  value : String,
    #|) -> String {
    #|  ignore(output)
    #|  value
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("stdout-after-input.mbt", source)]),
    ),
  )
  let before_stdout = generated
    .split("Some(__golem_output) => __golem_output")
    .collect()[0]
  assert_true(before_stdout.contains("@schema.FromWire::read_wire"))
}

///|
test "generated missing attachment failures release decoded invocation inputs" {
  let source =
    #|#derive.tool
    #|struct Streams {}
    #|pub fn Streams::run(
    #|  input : @asyncCore.Stream[Byte],
    #|  output : @tool.ProviderOutput,
    #|) -> Unit {
    #|  ignore(input)
    #|  ignore(output)
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("streams.mbt", source)])),
  )
  let helper_calls = generated
    .split("@tool.reject_undecoded_invocation")
    .length()
  assert_true(helper_calls >= 3)
  assert_true(generated.contains("\"required stdin stream is missing\""))
  assert_true(generated.contains("\"required stdout stream is missing\""))
}

///|
test "generated invokers reject unexpected stdout attachments" {
  let source =
    #|#derive.tool
    #|struct NoStreams {}
    #|pub fn NoStreams::run() -> Unit {}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("no-streams.mbt", source)]),
    ),
  )
  assert_true(generated.contains("command does not accept a stdout stream"))
  let compact = generated
    .replace_all(old=" ", new="")
    .replace_all(old="\n", new="")
  assert_true(
    compact.contains(
      "if__golem_stdoutisSome(_){__golem_reader.abort()return@tool.reject_undecoded_invocation(__golem_stdin,",
    ),
  )
  let accepts_stdout =
    #|#derive.tool
    #|struct Output {}
    #|pub fn Output::run(stdout : @tool.ProviderOutput) -> Unit {}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("output.mbt", accepts_stdout)]),
    ),
  )
  assert_false(generated.contains("command does not accept a stdout stream"))
}

///|
test "reexported tool InvocationContext is injected as invocation context" {
  let source =
    #|#derive.tool
    #|struct Whoami {}
    #|pub fn Whoami::whoami(context : @tool.InvocationContext) -> Unit {
    #|  ignore(context)
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("principal.mbt", source)]),
    ),
  )
  assert_true(generated.contains("Whoami::whoami(__golem_context)"))
  assert_false(generated.contains("decode_canonical_field"))
}

///|
test "generated invoker passes diagnostic context to direct wire decoders" {
  let source =
    #|#derive.tool
    #|struct Echo {}
    #|pub fn Echo::run(value : String) -> String { value }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("echo.mbt", source)])),
  )
  assert_true(generated.contains("@schema.WireReader::new("))
  assert_true(generated.contains("@schema.wire_record("))
  assert_true(generated.contains("@schema.FromWire::read_wire("))
  assert_true(generated.contains("\"tool echo command run\""))
}

///|
test "value-is constraints are preserved in generated descriptors" {
  let source =
    #|#derive.tool
    #|struct Render {}
    #|#derive.arg("format", scope="option")
    #|#derive.constraint("requires_all", value_is="format=json")
    #|pub fn Render::render(format : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("render.mbt", source)])),
  )
  assert_true(generated.contains("@tool.RefDef::ValueIs"))
}

///|
test "each authored value-is constraint reference is emitted once" {
  let source =
    #|#derive.tool
    #|struct Render {}
    #|#derive.arg("format", scope="option")
    #|#derive.constraint("requires_all", value_is="format=json")
    #|pub fn Render::render(format : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("render.mbt", source)])),
  )
  assert_eq(generated.split("@tool.RefDef::ValueIs").count() - 1, 1)
}

///|
test "globals declared by a leaf command are emitted on that command node" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("token", scope="global")
    #|pub fn Runner::run(token : String) -> String { token }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  let wire = generated.split("fn __golem_tool_wire_Runner").last().unwrap()
  assert_eq(wire.split("long: \"token\"").count() - 1, 1)
}

///|
test "direct wire descriptors preserve requires_filesystem" {
  let source =
    #|#derive.tool("files", requires_filesystem=true)
    #|struct Files {}
    #|pub fn Files::read(path : String) -> String { path }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("files.mbt", source)])),
  )
  let wire = generated.split("fn __golem_tool_wire_Files").last().unwrap()
  assert_true(wire.contains("requires_filesystem: true"))
}

///|
test "options are optional by default" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("format", scope="option")
    #|pub fn Runner::run(format : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("required: false"))
}

///|
test "subtree invoker specializes the child under its parent" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(name="child", subtree="Child")
    #|pub fn Parent::child() -> Unit { () }
    #|#derive.tool("wire-child")
    #|struct Child {}
    #|pub fn Child::run(value : String) -> String { value }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("subtree.mbt", source)])),
  )
  assert_true(
    generated.contains("return __golem_tool_invoke_Parent_subtree_0("),
  )
  assert_true(generated.contains("\"wire-child\""))
  assert_true(
    generated.contains(
      (
        #|    let child = __golem_tool_def_prepare_Child(
        #|      descendant_ancestors,
        #|      { options: [], flags: [] },
        #|      Some("child"),
      ),
    ),
  )
  assert_true(
    generated.contains("__golem_tool_def_prepare_Child(") &&
    generated.contains(".normalize_inherited_globals()"),
  )
}

///|
test "grafted child root aliases are accepted by the parent invoker" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(subtree="Child")
    #|pub fn Parent::child() -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|#derive.command(alias="kid")
    #|pub fn Child::child() -> String { "reached" }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("subtree.mbt", source)])),
  )
  assert_true(
    generated.contains(
      (
        #|["child", "kid"].contains(
        #|    __golem_command_path[0],
        #|  )
      ),
    ),
  )
}

///|
test "grafted child root aliases cannot shadow parent commands" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(subtree="Child")
    #|pub fn Parent::child() -> Unit { () }
    #|pub fn Parent::run() -> String { "parent" }
    #|#derive.tool
    #|struct Child {}
    #|#derive.command(alias="run")
    #|pub fn Child::child() -> String { "child" }
  expect_tool_emit_error(source, "")
}

///|
test "distinct subtree globals cannot share only a short form" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(subtree="Child")
    #|#derive.arg("parent_verbose", scope="global", short="v", kind="flag")
    #|pub fn Parent::child(parent_verbose : Bool) -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|#derive.arg("child_verbose", scope="global", short="v", kind="flag")
    #|pub fn Child::child(child_verbose : Bool) -> Unit { () }
  expect_tool_emit_error(source, "short form 'v'")
}

///|
test "distinct leaf globals cannot share only a short form" {
  let source =
    #|#derive.tool
    #|struct Root {}
    #|#derive.arg("root_verbose", scope="global", short="v", kind="flag")
    #|pub fn Root::root(root_verbose : Bool) -> Unit { () }
    #|#derive.arg("leaf_verbose", scope="global", short="v", kind="flag")
    #|pub fn Root::run(leaf_verbose : Bool) -> Unit { () }
  expect_tool_emit_error(source, "short form 'v'")
}

///|
test "invoker decodes a reverse-alias global through the inherited canonical name" {
  let source =
    #|#derive.tool
    #|struct Root {}
    #|#derive.arg("format", scope="global")
    #|pub fn Root::root(format : String) -> Unit { () }
    #|#derive.arg("count", scope="global", alias="format")
    #|pub fn Root::run(count : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("alias.mbt", source)])),
  )
  assert_true(generated.contains("let count"))
  assert_true(generated.contains("@schema.FromWire::read_wire"))
  assert_true(generated.contains("failed decoding `format`: "))
}

///|
test "nested subtree globals cannot deproject by short form" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(subtree="Child")
    #|#derive.arg("count", scope="global", short="f")
    #|pub fn Parent::child(count : String) -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|#derive.arg("format", scope="global", short="f")
    #|pub fn Child::child(format : String) -> Unit { () }
    #|#derive.arg("format", scope="option")
    #|pub fn Child::run(format : String) -> Unit { () }
  expect_tool_emit_error(source, "short form 'f'")
}

///|
test "nested subtree preparation carries complete strict ancestry" {
  let source =
    #|#derive.tool
    #|struct Outer {}
    #|#derive.arg("tenant", scope="global", alias="profile")
    #|pub fn Outer::outer(tenant : String) -> Unit { () }
    #|#derive.command(subtree="Middle")
    #|pub fn Outer::middle() -> Unit { () }
    #|#derive.tool
    #|struct Middle {}
    #|#derive.arg("profile", scope="global", alias="config")
    #|pub fn Middle::middle(profile : String) -> Unit { () }
    #|#derive.command(subtree="Leaf")
    #|pub fn Middle::leaf() -> Unit { () }
    #|#derive.tool
    #|struct Leaf {}
    #|#derive.arg("config", scope="global")
    #|pub fn Leaf::leaf(config : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("nested.mbt", source)])),
  )
  assert_true(generated.contains("fn __golem_tool_def_prepare_Outer("))
  assert_true(
    generated.contains("let child = __golem_tool_def_prepare_Middle("),
  )
  assert_true(generated.contains("let child = __golem_tool_def_prepare_Leaf("))
  assert_true(generated.split("descendant_ancestors,").count() - 1 >= 2)
  assert_true(generated.contains("let descendant_ancestors ="))
  assert_true(generated.contains("__golem_tool_concat_globals("))
  assert_true(generated.contains("strict_ancestors"))
  assert_true(generated.contains("prepared.commands[0].globals"))
  assert_true(generated.contains("__golem_tool_append_prepared(def, child)"))
  assert_eq(generated.split(".normalize_inherited_globals()").count() - 1, 3)
}

///|
test "distinct subtree paths do not emit duplicate client wrapper types" {
  let source =
    #|#derive.tool
    #|struct Root {}
    #|#derive.command(name="foo-bar", subtree="Leaf")
    #|pub fn Root::direct() -> Unit { () }
    #|#derive.command(name="foo", subtree="Middle")
    #|pub fn Root::middle() -> Unit { () }
    #|#derive.tool
    #|struct Middle {}
    #|#derive.command(name="bar", subtree="Leaf")
    #|pub fn Middle::nested() -> Unit { () }
    #|#derive.tool
    #|struct Leaf {}
    #|pub fn Leaf::run() -> Unit { () }
  try
    @lib.generate_tool_client_code(@lib.parse_tools([("subtree.mbt", source)]))
  catch {
    @lib.ToolEmitError(message) => {
      assert_true(message.contains("RootFooBarClient"))
      assert_true(message.contains("root/foo-bar"))
      assert_true(message.contains("root/foo/bar"))
      assert_true(message.contains("name="))
    }
    _ => fail("expected colliding generated client type error")
  } noraise {
    _ => fail("expected colliding generated client type error")
  }
}

///|
test "top-level and subtree-only tools cannot share a wire name" {
  let source =
    #|#derive.tool("same")
    #|struct Child {}
    #|pub fn Child::leaf() -> Unit { () }
    #|
    #|#derive.tool("root")
    #|struct Root {}
    #|#derive.command(subtree="Child")
    #|pub fn Root::child() -> Unit { () }
    #|
    #|#derive.tool("same")
    #|struct Standalone {}
    #|pub fn Standalone::run() -> Unit { () }
  expect_tool_emit_error(source, "same")
}

///|
test "command aliases are accepted and preserved" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.command(alias="r")
    #|pub fn Runner::run() -> String { "ok" }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("aliases: [\"r\"]"))
}

///|
test "custom tool errors encode the declared case payload" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run() -> Result[String, RunError] { Err(Broken("boom")) }
    #|#derive.golem_schema
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Broken(String)
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("impl @tool.ToolErrorSchema for RunError"))
  assert_true(generated.contains("with fn to_error_payload_value"))
  assert_true(
    generated.contains("try_into_typed_schema_value(__golem_payload)"),
  )
  assert_false(generated.contains("RunError::to_error_payload_value(error)"))
  assert_true(generated.contains("@tool.encode_wire_result(__golem_payload)"))
  assert_false(generated.contains("@asyncCore.Cancelled"))
  assert_true(
    generated.split("@types.ToolError::InvalidResult(message)").count() - 1 >= 2,
  )
}

///|
test "raised custom tool errors encode the declared case payload" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run() -> String raise RunError { raise Broken("boom") }
    #|suberror RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Broken(String)
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("Broken(payload) => Err(Broken(payload))"))
  assert_true(
    generated.contains("try_into_typed_schema_value(__golem_payload)"),
  )
  assert_false(generated.contains("RunError::to_error_payload_value(error)"))
  assert_true(generated.contains("@tool.encode_wire_result(__golem_payload)"))
}

///|
test "tool error schemas are reusable across descriptors and typed clients" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::first() -> Result[String, RunError] { Err(Broken("boom")) }
    #|pub fn Runner::second() -> Result[String, RunError] { Err(NotFound) }
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Broken(String)
    #|  #derive.error(kind="usage-error", exit_code="4")
    #|  NotFound
    #|}
  let tools = @lib.parse_tools([("runner.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_eq(
    registration.split("impl @tool.ToolErrorSchema for RunError").count() - 1,
    3,
  )
  assert_true(registration.contains("with fn error_cases"))
  assert_true(registration.contains("payload: None"))
  assert_true(registration.contains("exit_code: 4"))
  assert_true(registration.contains("try_into_typed_schema_value(())"))
  assert_true(registration.contains("with fn from_error_payload_value"))
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(clients.contains("invoke_and_await_wire"))
  assert_true(clients.contains("@schema.from_wire(__golem_value.value)"))
  assert_false(clients.contains("from_error_payload_value"))
  assert_false(clients.contains("__golem_tool_decode_error"))
}

///|
test "tool error schemas preserve labelled payload constructors" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run() -> Result[String, RunError] { Err(Broken(message="boom")) }
    #|pub fn Runner::raised() -> String raise RunError { raise Broken(message="boom") }
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Broken(message~ : String)
    #|}
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("Broken(message~)"))
  assert_true(generated.contains("try_into_typed_schema_value(message)"))
  assert_true(generated.contains("Broken(message=__golem_payload)"))
  assert_true(generated.contains("Broken(message~) => Err(Broken(message~))"))
}

///|
test "generated clients handle raising canonical input APIs" {
  let source =
    #|#derive.tool
    #|struct Echo {}
    #|pub fn Echo::run(value : String) -> String { value }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("echo.mbt", source)])),
  )
  assert_false(
    generated.contains("match def.canonical_input_model(index) {\n    Ok("),
  )
  assert_false(
    generated.contains(
      "match @tool.build_canonical_input(model, values) {\n    Ok(",
    ),
  )
}

///|
test "inout path direction uses the declared MoonBit constructor" {
  let source =
    #|#derive.tool
    #|struct Files {}
    #|#derive.arg("path", kind="file", direction="inout")
    #|pub fn Files::open(path : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("files.mbt", source)])),
  )
  assert_true(generated.contains("@types.PathDirection::IN_OUT"))
  assert_false(generated.contains("@types.PathDirection::INOUT"))
}

///|
fn expect_tool_emit_error(source : String, expected : String) -> Unit raise {
  try
    @lib.generate_tool_registration(
      @lib.parse_tools([("invalid_tool.mbt", source)]),
    )
  catch {
    @lib.ToolEmitError(message) => assert_true(message.contains(expected))
    @lib.ToolParseError(message) => assert_true(message.contains(expected))
    error => fail("unexpected error: " + error.to_string())
  } noraise {
    _ => fail("expected invalid tool definition to be rejected")
  }
}

///|
test "duplicate sibling command names are rejected" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.command(name="same")
    #|pub fn Runner::first() -> String { "first" }
    #|#derive.command(name="same")
    #|pub fn Runner::second() -> String { "second" }
  expect_tool_emit_error(source, "same")
}

///|
test "root subcommand indices follow emitted node order" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::first() -> String { "first" }
    #|pub fn Runner::runner() -> String { "root" }
    #|pub fn Runner::second() -> String { "second" }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("subcommands: [1, 2]"))
}

///|
test "duplicate argument short forms are rejected" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("left", scope="option", short="x")
    #|#derive.arg("right", scope="option", short="x")
    #|pub fn Runner::run(left : String, right : String) -> Unit { () }
  expect_tool_emit_error(source, "x")
}

///|
test "constraint references must resolve to a declared argument" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.constraint("requires_all", "missing")
    #|pub fn Runner::run(value : String) -> Unit { () }
  expect_tool_emit_error(source, "missing")
}

///|
test "at most one argument can be the tail positional" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("left", scope="tail")
    #|#derive.arg("right", scope="tail")
    #|pub fn Runner::run(left : Array[String], right : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "tail")
}

///|
test "a tail positional cannot precede a fixed positional" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="tail")
    #|pub fn Runner::run(items : Array[String], target : String) -> Unit { () }
  expect_tool_emit_error(source, "tail")
}

///|
test "tail min and max only constrain occurrence count" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="tail", min="1", max="3")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("min: 1U"))
  assert_true(generated.contains("max: Some(3U)"))
  assert_false(generated.contains("@tool.refine_numeric"))
}

///|
test "generated invokers preserve labelled parameter calls" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run(value~ : String) -> String { value }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("Runner::run(value~)"))
}

///|
test "generated invokers preserve question-optional parameter calls" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run(value? : String) -> String { value.unwrap_or("") }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("Runner::run(value?)"))
}

///|
test "implies defaults both quantifiers to all" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("a", kind="flag")
    #|#derive.arg("b", kind="flag")
    #|#derive.arg("c", kind="flag")
    #|#derive.constraint("implies", lhs="a", rhs="b", rhs="c")
    #|pub fn Runner::run(a : Bool, b : Bool, c : Bool) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("rhs_quant: @toolCommon.Quantifier::ALL"))
}

///|
test "result formatting is rejected for a unit success type" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.result("json", default="json")
    #|pub fn Runner::run() -> Unit { () }
  expect_tool_emit_error(source, "unit")
}

///|
test "delimited repeatable options require an explicit delimiter" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", repeatable="delimited")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "delim")
}

///|
test "delimiter metadata requires a delimiter-aware repetition mode" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", delim=",")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "delim")
}

///|
test "repeatable options without authored defaults emit empty collection defaults" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("tags", scope="option", repeatable="either", delim=",")
    #|#derive.arg("defines", scope="option", repeatable="repeated")
    #|pub fn Runner::run(tags : Array[String], defines : Map[String, Int64]) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  let compact = generated.split(" ").join("").split("\n").join("")
  assert_true(compact.contains("@tool.ToolLiteral::List([])"))
  assert_true(compact.contains("@tool.ToolLiteral::Map([])"))
}

///|
test "argument description metadata does not require a doc summary" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("input", description="Long argument description.")
    #|pub fn Runner::run(input : String) -> String { input }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("Long argument description."))
}

///|
test "result description metadata does not require a doc summary" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.result("json", description="Long result description.")
    #|pub fn Runner::run(input : String) -> String { input }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("Long result description."))
}

///|
test "result documentation preserves command examples" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.example("runner run input", title="Example run")
    #|#derive.result("json", doc="Result summary")
    #|pub fn Runner::run(input : String) -> String { input }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  let compact = generated.split(" ").join("").split("\n").join("")
  assert_true(
    compact.contains(
      "summary:\"Resultsummary\",description:\"\",examples:[{title:\"Examplerun\",body:\"runnerruninput\"}]",
    ),
  )
}

///|
test "repeatable option delimiters must be one character" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", repeatable="delimited", delim="::")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "character")
}

///|
test "repeatable delimiter metadata is rejected on scalar parameters" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("item", scope="option", repeatable="delimited", delim=",")
    #|pub fn Runner::run(item : String) -> Unit { () }
  expect_tool_emit_error(source, "repeatable")
}

///|
test "a one-character backslash delimiter is accepted" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", repeatable="delimited", delim="\\")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  ignore(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  ) catch {
    @lib.ToolEmitError(message) | @lib.ToolParseError(message) => fail(message)
    error => fail("unexpected error: " + error.to_string())
  }
}

///|
test "a one-character form-feed escape delimiter is accepted" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", repeatable="delimited", delim="\f")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  ignore(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  ) catch {
    @lib.ToolEmitError(message) | @lib.ToolParseError(message) => fail(message)
    error => fail("unexpected error: " + error.to_string())
  }
}

///|
test "an out-of-range unicode escape delimiter is rejected as metadata" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", repeatable="delimited", delim="\u{110000}")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "character")
}

///|
test "a surrogate unicode escape delimiter is rejected as metadata" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="option", repeatable="delimited", delim="\u{d800}")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "character")
}

///|
test "escaped short forms are decoded and emitted canonically" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("item", scope="option", short="\x76")
    #|pub fn Runner::run(item : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("short: Some('\\u{76}')"))
}

///|
test "out-of-range unicode escape short forms are rejected as metadata" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("item", scope="option", short="\u{110000}")
    #|pub fn Runner::run(item : String) -> Unit { () }
  expect_tool_emit_error(source, "character")
}

///|
test "value refinements are rejected on flags" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("verbose", kind="flag", regex=".+")
    #|pub fn Runner::run(verbose : Bool) -> Unit { () }
  expect_tool_emit_error(source, "flag")
}

///|
test "value refinements are rejected on map options" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("labels", scope="option", min="1")
    #|pub fn Runner::run(labels : Map[String, String]) -> Unit { () }
  expect_tool_emit_error(source, "map option")
}

///|
test "max remains valid as a count-flag occurrence cap" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("verbose", kind="count-flag", max="3")
    #|pub fn Runner::run(verbose : UInt) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("CountFlag(Some(3U))"))
}

///|
test "count-flag max must be a u32 literal" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("verbose", kind="count-flag", max="limit")
    #|pub fn Runner::run(verbose : UInt) -> Unit { () }
  expect_tool_emit_error(source, "max")
}

///|
test "constraint quantifiers reject unknown values" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("a", kind="flag")
    #|#derive.arg("b", kind="flag")
    #|#derive.constraint("implies", lhs="a", rhs="b", rhs_quant="some")
    #|pub fn Runner::run(a : Bool, b : Bool) -> Unit { () }
  expect_tool_emit_error(source, "quant")
}

///|
test "forbids rejects unsupported rhs quantifier metadata" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("a", kind="flag")
    #|#derive.arg("b", kind="flag")
    #|#derive.constraint("forbids", lhs="a", rhs="b", rhs_quant="any")
    #|pub fn Runner::run(a : Bool, b : Bool) -> Unit { () }
  expect_tool_emit_error(source, "rhs_quant")
}

///|
test "verbatim tail requires a separator" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("args", scope="tail", verbatim=true)
    #|pub fn Runner::run(args : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "separator")
}

///|
test "implicit root command preserves authored aliases" {
  let source =
    #|#derive.tool("runner")
    #|struct Runner {}
    #|#derive.command(alias="r")
    #|pub fn Runner::runner() -> String { "ok" }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("aliases: [\"r\"]"))
}

///|
test "typed client preserves a parameter named values" {
  let source =
    #|#derive.tool
    #|struct Echo {}
    #|pub fn Echo::run(values : String) -> String { values }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("echo.mbt", source)])),
  )
  assert_false(
    generated.contains(
      "let values = []\n  values.push((\"values\", @schema.to_value_as(values)))",
    ),
  )
  assert_true(generated.contains("__golem_values.push(values)"))
  assert_false(generated.contains("canonical_input_model"))
  assert_false(generated.contains("@model.SchemaValue"))
  assert_false(generated.contains("@schema.to_value_as"))
}

///|
test "typed client lifecycle method does not collide with a drop command" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::drop() -> Unit { () }
  expect_tool_emit_error(source, "reserved")
}

///|
test "argument aliases are accepted and preserved" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("value", scope="option", alias="v")
    #|pub fn Runner::run(value : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("runner.mbt", source)])),
  )
  assert_true(generated.contains("aliases: [\"v\"]"))
}

///|
test "tail bounds must be UInt literals" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("items", scope="tail", max="4294967296")
    #|pub fn Runner::run(items : Array[String]) -> Unit { () }
  expect_tool_emit_error(source, "max")
}

///|
test "accepts_stdio is rejected on options" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("input", scope="option", accepts_stdio=true)
    #|pub fn Runner::run(input : String) -> Unit { () }
  expect_tool_emit_error(source, "accepts_stdio")
}

///|
test "invalid tool identifiers are rejected before registration" {
  let source =
    #|#derive.tool("Bad_Name")
    #|struct Bad {}
  expect_tool_emit_error(source, "identifier")
}

///|
test "structural metadata is closed over each inferred argument surface" {
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("verbose", required=true)
      #|pub fn Runner::run(verbose : Bool) -> Unit { () }
    ),
    "required",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("args", scope="tail", default="value")
      #|pub fn Runner::run(args : Array[String]) -> Unit { () }
    ),
    "default",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("value", alias="v")
      #|pub fn Runner::run(value : String) -> Unit { () }
    ),
    "alias",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("verbose", value_name="LEVEL")
      #|pub fn Runner::run(verbose : Bool) -> Unit { () }
    ),
    "value_name",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("stream", required=true)
      #|pub fn Runner::run(stream : @asyncCore.Stream[Byte]) -> Unit { () }
    ),
    "required",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("context", doc="caller")
      #|pub fn Runner::run(context : @tool.InvocationContext) -> Unit { () }
    ),
    "InvocationContext parameter",
  )
}

///|
test "boolean flag defaults are validated" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("verbose", default="yes")
    #|pub fn Runner::run(verbose : Bool) -> Unit { () }
  expect_tool_emit_error(source, "true or false")
}

///|
test "text UInt bounds and their ordering are validated" {
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("value", min_length="many")
      #|pub fn Runner::run(value : String) -> Unit { () }
    ),
    "min_length",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("value", min_length="5", max_length="2")
      #|pub fn Runner::run(value : String) -> Unit { () }
    ),
    "cannot exceed",
  )
}

///|
test "all emitted contract identifiers use lower-kebab-case" {
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.command(name="BadCommand")
      #|pub fn Runner::run() -> Unit { () }
    ),
    "command identifier",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.arg("value", scope="option", alias="BadAlias")
      #|pub fn Runner::run(value : String) -> Unit { () }
    ),
    "argument alias identifier",
  )
  expect_tool_emit_error(
    (
      #|#derive.tool
      #|struct Runner {}
      #|#derive.result(formatter="Pretty_JSON")
      #|pub fn Runner::run() -> String { "" }
    ),
    "result formatter identifier",
  )
}

///|
test "compatible child options and flags deproject onto inherited identities" {
  let source =
    #|#derive.tool("runner")
    #|struct Runner {}
    #|#derive.arg("global_value", scope="global", name="token")
    #|#derive.arg("global_verbose", scope="global", name="verbose", kind="flag")
    #|pub fn Runner::runner(global_value : String, global_verbose : Bool) -> Unit { () }
    #|#derive.arg("local_value", scope="option", name="token")
    #|#derive.arg("local_verbose", scope="flag", name="verbose", kind="flag")
    #|pub fn Runner::run(local_value : String, local_verbose : Bool) -> Unit { () }
  let tools = @lib.parse_tools([("compatible.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(
    registration.contains(
      "let local_value :String = @schema.FromWire::read_wire(",
    ),
  )
  assert_true(
    registration.contains(
      "let local_verbose :Bool = @schema.FromWire::read_wire(",
    ),
  )
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(clients.contains("global_value : String"))
  assert_true(clients.contains("global_verbose : Bool"))
  assert_false(clients.contains("local_value : String"))
  assert_false(clients.contains("local_verbose : Bool"))
}

///|
test "compatible child positional and tail deproject onto inherited identities" {
  let source =
    #|#derive.tool("runner")
    #|struct Runner {}
    #|#derive.arg("global_value", scope="global", name="token")
    #|#derive.arg("global_items", scope="global", name="items")
    #|pub fn Runner::runner(global_value : String, global_items : Array[String]) -> Unit { () }
    #|#derive.arg("local_value", scope="positional", name="token")
    #|#derive.arg("local_items", scope="tail", name="items")
    #|pub fn Runner::run(local_value : String, local_items : Array[String]) -> Unit { () }
  let tools = @lib.parse_tools([("compatible.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(
    registration.contains(
      "let local_value :String = @schema.FromWire::read_wire(",
    ),
  )
  assert_true(
    registration.contains(
      "let local_items :Array[String] = @schema.FromWire::read_wire(",
    ),
  )
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(clients.contains("global_value : String"))
  assert_true(clients.contains("global_items : Array[String]"))
  assert_false(clients.contains("local_value : String"))
  assert_false(clients.contains("local_items : Array[String]"))
}

///|
test "authored string aliases and short forms use separate namespaces" {
  let source =
    #|#derive.tool("alias-first")
    #|struct AliasFirst {}
    #|#derive.arg("format", scope="global", alias="f")
    #|pub fn AliasFirst::alias_first(format : String) -> Unit { () }
    #|#derive.arg("file", scope="option", short="f")
    #|pub fn AliasFirst::run(file : String) -> Unit { () }
    #|#derive.tool("short-first")
    #|struct ShortFirst {}
    #|#derive.arg("format", scope="global", short="f")
    #|pub fn ShortFirst::short_first(format : String) -> Unit { () }
    #|#derive.arg("file", scope="option", alias="f")
    #|pub fn ShortFirst::run(file : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("separate_namespaces.mbt", source)]),
    ),
  )
  assert_true(generated.contains("fn __golem_tool_def_AliasFirst"))
  assert_true(generated.contains("fn __golem_tool_def_ShortFirst"))
}

///|
test "constraints resolve authored aliases but not short forms" {
  let short_only =
    #|#derive.tool
    #|struct ShortOnly {}
    #|#derive.arg("format", scope="global", short="f")
    #|pub fn ShortOnly::short_only(format : String) -> Unit { () }
    #|#derive.arg("output", scope="option")
    #|#derive.constraint("requires_all", value_is="f=json")
    #|pub fn ShortOnly::run(output : String) -> Unit { () }
  expect_tool_emit_error(short_only, "Constraint reference 'f'")
  let authored_alias =
    #|#derive.tool
    #|struct AuthoredAlias {}
    #|#derive.arg("format", scope="global", alias="f")
    #|pub fn AuthoredAlias::authored_alias(format : String) -> Unit { () }
    #|#derive.arg("output", scope="option")
    #|#derive.constraint("requires_all", value_is="f=json")
    #|pub fn AuthoredAlias::run(output : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("authored_alias.mbt", authored_alias)]),
    ),
  )
  assert_true(generated.contains("@tool.RefDef::ValueIs"))
}

///|
test "direct dispatch orders global options before flags and deduplicates inherited aliases" {
  let source =
    #|#derive.tool
    #|struct Root {}
    #|#derive.arg("verbose", scope="global", kind="flag")
    #|#derive.arg("tenant", scope="global", alias="profile")
    #|pub fn Root::root(verbose : Bool, tenant : String) -> Unit { () }
    #|#derive.arg("verbose", scope="global", kind="flag")
    #|#derive.arg("profile", scope="global")
    #|pub fn Root::run(verbose : Bool, profile : String, input : Int) -> Unit { () }
  let generated = @formatter.impls_to_string(
      @lib.generate_tool_registration(
        @lib.parse_tools([("ordering.mbt", source)]),
      ),
    )
    .replace_all(old=" ", new="")
    .replace_all(old="\n", new="")
  assert_true(
    generated.contains(
      "letverbose:Bool=@schema.FromWire::read_wire(__golem_reader,__golem_fields[1]",
    ),
  )
  assert_true(
    generated.contains(
      "letprofile:String=@schema.FromWire::read_wire(__golem_reader,__golem_fields[0]",
    ),
  )
  assert_true(
    generated.contains(
      "letinput:Int=@schema.FromWire::read_wire(__golem_reader,__golem_fields[2]",
    ),
  )
  assert_true(
    generated.contains(
      "@schema.wire_record(__golem_reader,__golem_input.value.root,3,",
    ),
  )
}

///|
test "direct subtree input includes ancestor globals and releases unused fields" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.arg("tenant", scope="global")
    #|pub fn Parent::parent(tenant : String) -> Unit { () }
    #|#derive.command(subtree="Child")
    #|#derive.arg("verbose", scope="global", kind="flag")
    #|pub fn Parent::child(verbose : Bool) -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|pub fn Child::run(value : Int) -> Unit { () }
  let generated = @formatter.impls_to_string(
      @lib.generate_tool_registration(
        @lib.parse_tools([("subtree-layout.mbt", source)]),
      ),
    )
    .replace_all(old=" ", new="")
    .replace_all(old="\n", new="")
  assert_true(
    generated.contains("asyncfn__golem_tool_invoke_Parent_subtree_1("),
  )
  assert_true(
    generated.contains(
      "letvalue:Int=@schema.FromWire::read_wire(__golem_reader,__golem_fields[2]",
    ),
  )
  assert_true(generated.contains("@schema.release_wire(__golem_unused_0)"))
  assert_true(generated.contains("@schema.release_wire(__golem_unused_1)"))
}

///|
test "direct text refinement reads wire text rather than a string model" {
  let source =
    #|#derive.tool
    #|struct Text {}
    #|#derive.arg("value", regex="[a-z]+")
    #|pub fn Text::text(value : String) -> String { value }
    #|#derive.arg("items", scope="option", regex="[a-z]+")
    #|pub fn Text::many(items : Array[String]) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(@lib.parse_tools([("text.mbt", source)])),
  )
  assert_true(
    generated.contains("@types.SchemaValueNode::TextValue(value) => value.text"),
  )
  assert_true(generated.contains("@types.SchemaValueNode::ListValue(children)"))
  assert_false(generated.contains("canonical_value_for_sdk"))
}

///|
test "discarded identity short does not collide with a surviving local short" {
  let source =
    #|#derive.tool("runner")
    #|struct Runner {}
    #|#derive.arg("global_token", scope="global", name="token", short="t")
    #|pub fn Runner::runner(global_token : String) -> Unit { () }
    #|#derive.arg("local_token", scope="option", name="token", short="x")
    #|#derive.arg("other", scope="option", short="x")
    #|pub fn Runner::run(local_token : String, other : String) -> Unit { () }
  let tools = @lib.parse_tools([("discarded_short.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(
    registration.contains(
      "let local_token :String = @schema.FromWire::read_wire(",
    ),
  )
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(clients.contains("global_token : String"))
  assert_true(clients.contains("other : String"))
  assert_false(clients.contains("local_token : String"))
}

///|
fn canonical_tool(tools : Array[@lib.ToolInfo], name : String) -> @lib.ToolInfo {
  for tool in tools {
    if tool.name == name {
      return tool
    }
  }
  abort("missing canonical tool: " + name)
}

///|
fn canonical_command(
  tool : @lib.ToolInfo,
  name : String,
) -> @lib.ToolCommandInfo {
  for command in tool.commands {
    if command.name == name {
      return command
    }
  }
  abort("missing canonical command: " + tool.name + " " + name)
}

///|
test "canonical MoonBit tools preserve the shared Rust and Scala contract" {
  let package_info = @lib.PackageInfo::{
    rel_path: "golem_moonbit_examples",
    dir: "../golem_sdk_example1/golem_moonbit_examples",
  }
  let fixture_names = [
    "canonical-grep", "canonical-git", "remote", "stash", "canonical-big-bound",
    "moonbit-streaming",
  ]
  let tools = @lib.parse_tools(@lib.scan_package(package_info).files).filter(fn(
    tool,
  ) {
    fixture_names.contains(tool.name)
  })
  assert_eq(tools.length(), 6)
  let grep = canonical_tool(tools, "canonical-grep")
  assert_eq(grep.version, Some("2.0.0"))
  guard grep.root_command is Some(grep_root_index) else {
    fail("canonical grep must have a root command")
  }
  let grep_root = grep.commands[grep_root_index]
  assert_true(
    grep_root.params.any(param => param.1 is @lib.Hidden(InputStream)),
  )
  assert_true(
    grep_root.params.any(param => param.1 is @lib.Hidden(OutputStream)),
  )
  debug_inspect(
    grep_root.errors.map(error => {
      let exit_code = match error.exit_code {
        Some(code) => "Some(" + code.to_string() + ")"
        None => "None"
      }
      "\{error.name}:\{exit_code}"
    }),
    content="[\"InvalidPattern:Some(2)\", \"NoMatch:Some(1)\"]",
  )
  let git = canonical_tool(tools, "canonical-git")
  assert_true(git.root_command is None)
  let commit = canonical_command(git, "commit")
  assert_true(commit.aliases.contains("ci"))
  assert_eq(commit.destructive, Some(true))
  guard commit.result is Some(result) else {
    fail("canonical commit must define result formatters")
  }
  debug_inspect(
    result.formatters,
    content="[\"human\", \"porcelain\", \"json\"]",
  )
  debug_inspect(result.defaults, content="[\"human\"]")
  let log = canonical_command(git, "log")
  assert_eq(log.read_only, Some(true))
  assert_eq(log.idempotent, Some(true))
  assert_eq(canonical_command(git, "remote").subtree, Some("CanonicalRemote"))
  assert_eq(canonical_command(git, "stash").subtree, Some("CanonicalStash"))
  let remote = canonical_tool(tools, "remote")
  assert_true(canonical_command(remote, "remove").aliases.contains("rm"))
  let set_url = canonical_command(remote, "set-url")
  assert_true(
    set_url.constraints.any(constraint => constraint.kind == "mutex_groups"),
  )
  let stash = canonical_tool(tools, "stash")
  assert_true(stash.root_command is Some(_))
  assert_true(stash.commands.any(command => command.name == "pop"))
  let big = canonical_tool(tools, "canonical-big-bound")
  let big_root = big.commands[big.root_command.unwrap()]
  guard big_root.args[0].max is Some(max) else {
    fail("canonical big bound must have a maximum")
  }
  assert_eq(max, "18446744073709551615")
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_eq(registration.split("@tool.register_wire_tool_invoker").length(), 5)
  assert_false(registration.contains("@tool.register_subtool_def_invoker"))
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(clients.contains("pub(all) struct CanonicalGitRemoteClient"))
  assert_true(clients.contains("pub(all) struct CanonicalGitStashClient"))
  assert_false(clients.contains("pub fn RemoteClient::new()"))
  assert_false(clients.contains("pub fn StashClient::new()"))
}

///|
test "child constraint resolves parent subtree global" {
  let source =
    #|#derive.tool
    #|struct Parent {}
    #|#derive.command(subtree="Child")
    #|#derive.arg("format", scope="global")
    #|pub fn Parent::child(format : String) -> Unit { () }
    #|#derive.tool
    #|struct Child {}
    #|#derive.constraint("requires_all", value_is="format=json")
    #|pub fn Child::run(name : String) -> Unit { () }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_registration(
      @lib.parse_tools([("ancestor_constraint.mbt", source)]),
    ),
  )
  let wire = generated.split("fn __golem_tool_wire_Parent").last().unwrap()
  assert_true(wire.contains("@toolCommon.Ref::ValueIs"))
  assert_true(wire.contains("long: \"format\""))
  assert_true(wire.contains("@tool.wire_value_is_literal"))
  assert_false(wire.contains("SchemaValue"))
  assert_false(wire.contains("__golem_tool_wire_Child"))
}

///|
test "wire client orders inherited globals before leaf globals and fields" {
  let source =
    #|#derive.tool
    #|struct Root {}
    #|#derive.arg("verbose", scope="global")
    #|#derive.arg("format", scope="global")
    #|pub fn Root::root(verbose : Bool, format : String) -> Unit { () }
    #|#derive.arg("limit", scope="global")
    #|pub fn Root::run(item : String, limit : UInt) -> String { item }
  let generated = @formatter.impls_to_string(
    @lib.generate_tool_client_code(@lib.parse_tools([("ordered.mbt", source)])),
  )
  let run = generated.split("RootClient::run").last().unwrap()
  let format = run.find("__golem_values.push(format)").unwrap()
  let verbose = run.find("__golem_values.push(verbose)").unwrap()
  let limit = run.find("__golem_values.push(limit)").unwrap()
  let item = run.find("__golem_values.push(item)").unwrap()
  assert_true(format < verbose && verbose < limit && limit < item)
  assert_false(run.contains("command_index_by_path"))
  assert_false(run.contains("build_canonical_input"))
}

///|
test "multi-field errors preserve each constructor field's label mode" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Failed(String, code~ : UInt)
    #|}
    #|
    #|pub fn Runner::run() -> Result[Unit, RunError] { Ok(()) }
  let tools = @lib.parse_tools([("mixed-error.mbt", source)])
  let error = tools[0].commands[0].errors[0]
  assert_eq(error.payload_field_labels, [false, true])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_true(
    registration.contains(
      "Failed(__golem_error_payload_0, code=__golem_error_payload_1)",
    ),
  )
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_true(
    clients.contains(
      "Failed(__golem_error_payload_0, code=__golem_error_payload_1)",
    ),
  )
}

///|
test "multi-field error synthetic names do not collide with authored labels" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Failed(String, field0~ : UInt)
    #|}
    #|
    #|pub fn Runner::run() -> Result[Unit, RunError] { Ok(()) }
  let tools = @lib.parse_tools([("colliding-error.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  assert_false(registration.contains("Failed(field0, field0~)"))
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools),
  )
  assert_false(clients.contains("Failed(field0, field0~)"))
}

///|
test "multi-field error labels do not collide with generated locals" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Failed(__golem_error_schema~ : String, code~ : UInt)
    #|}
    #|
    #|pub fn Runner::run() -> Result[Unit, RunError] { Ok(()) }
  let tools = @lib.parse_tools([("local-collision-error.mbt", source)])
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools),
  )
  let compact_registration = registration
    .split(" ")
    .join("")
    .split("\n")
    .join("")
  assert_true(
    compact_registration.contains(
      "Failed(__golem_error_schema=__golem_error_payload_0,code=__golem_error_payload_1",
    ),
  )
}

///|
test "GOL-40 artifact fixture preserves rich metadata and client call shape" {
  let package_info = @lib.PackageInfo::{
    rel_path: "gol40-conformance",
    dir: "test-data/gol40-conformance",
  }
  let files = @lib.scan_package(package_info).files
  let tools = @lib.parse_tools(files) catch {
    error => fail("GOL-40 fixture did not parse: " + repr(error))
  }
  let value_types = @lib.parse_value_types(files) catch {
    error => fail("GOL-40 value metadata did not parse: " + repr(error))
  }
  assert_eq(tools.length(), 2)
  assert_eq(value_types.map(type_ => (type_.name, type_.inline)), [
    ("ArtifactRequest", false),
    ("ArtifactReport", false),
    ("ValidationFailure", false),
    ("Region", true),
    ("Profile", true),
    ("ReportFormat", true),
    ("ColorMode", true),
    ("ArtifactStatus", true),
  ])
  assert_eq(
    value_types.filter_map(type_ => {
      match type_.kind {
        @lib.ValueTypeKind::SimpleEnum(cases) =>
          Some((type_.name, cases.map(case => case.name)))
        _ => None
      }
    }),
    [
      ("Region", ["eu-west-1", "us-east-1"]),
      ("Profile", ["debug", "release"]),
      ("ReportFormat", ["json", "text"]),
      ("ColorMode", ["auto", "always", "never"]),
      ("ArtifactStatus", ["queued", "ready", "failed"]),
    ],
  )
  let artifact = canonical_tool(tools, "artifact")
  assert_eq(artifact.version, Some("1.0.0"))
  assert_eq(artifact.aliases, ["art"])
  assert_eq(
    artifact.description,
    "Build and inspect artifacts\n A deliberately asymmetric conformance tool.",
  )
  assert_eq(artifact.examples, [
    {
      title: Some("Render"),
      body: "artifact --region eu-west-1 render src/main.wasm --format json",
    },
  ])
  let mount = canonical_command(artifact, "render")
  assert_eq(mount.aliases, ["build"])
  assert_true(mount.explicit_name)
  assert_eq(mount.subtree, Some("ArtifactRender"))
  assert_eq(mount.params.map(param => param.0), ["region", "trace"])
  assert_eq(mount.args.map(arg => arg.scope), [
    Some("root-global"),
    Some("root-global"),
  ])
  assert_eq(mount.params[0].1, @lib.ToolParamType::Public(Simple("Region")))
  assert_eq(
    mount.args[0].description,
    Some("Inherited by every executable descendant."),
  )
  let render_tool = canonical_tool(tools, "artifact-render")
  let render = canonical_command(render_tool, "artifact-render")
  assert_eq(render_tool.root_command, Some(0))
  assert_eq(render.source_name, "artifact_render")
  assert_eq(render.aliases, [])
  assert_eq(
    render.description,
    "Render one artifact\n Build an artifact and return a structured report.",
  )
  assert_eq(render.idempotent, Some(true))
  assert_eq(render.destructive, Some(false))
  assert_eq(render.read_only, Some(false))
  assert_eq(render.open_world, Some(false))
  assert_eq(render.params.map(param => param.0), [
    "profile", "request", "inputs", "format", "tag", "define", "color", "checksum",
    "verbose", "stdin", "stdout", "stderr", "context",
  ])
  assert_eq(render.params[0].1, @lib.ToolParamType::Public(Simple("Profile")))
  assert_eq(
    render.params[3].1,
    @lib.ToolParamType::Public(Simple("ReportFormat")),
  )
  assert_eq(
    render.params[6].1,
    @lib.ToolParamType::Public(Optional(Simple("ColorMode"))),
  )
  assert_true(
    render.params.any(param => param.1 is @lib.OptionalHidden(InputStream)),
  )
  assert_true(render.params.any(param => param.1 is @lib.Hidden(OutputStream)))
  assert_true(
    render.params.any(param => param.1 is @lib.OptionalHidden(ErrorStream)),
  )
  assert_true(
    render.params.any(param => param.1 is @lib.Hidden(InvocationContext)),
  )
  let inputs = render.args
    .iter()
    .find_first(arg => arg.source_param == "inputs")
    .unwrap()
  assert_eq(inputs.extensions, ["wasm", "wat"])
  assert_eq(inputs.value_name, Some("INPUT"))
  assert_eq(inputs.min, Some("1"))
  assert_eq(inputs.max, Some("3"))
  assert_eq(inputs.separator, Some("--"))
  assert_eq(inputs.verbatim, Some(true))
  assert_eq(inputs.direction, Some("input"))
  assert_eq(inputs.description, Some("One to three source modules."))
  let report = value_types
    .iter()
    .find_first(type_ => type_.name == "ArtifactReport")
    .unwrap()
  guard report.kind is @lib.ValueTypeKind::Record(report_fields) else {
    fail("ArtifactReport did not emit record metadata")
  }
  assert_eq(
    report_fields[1],
    (
      "digest",
      @lib.ParamType::Parameterized("@schema.Text", [
        @lib.ParamType::Simple("DigestText"),
      ]),
    ),
  )
  let status_type = value_types
    .iter()
    .find_first(type_ => type_.name == "ArtifactStatus")
    .unwrap()
  assert_eq(
    status_type.kind,
    @lib.ValueTypeKind::SimpleEnum([
      @lib.ValueCase::{ source_name: "Queued", name: "queued", },
      @lib.ValueCase::{ source_name: "Ready", name: "ready", },
      @lib.ValueCase::{ source_name: "Failed", name: "failed", },
    ]),
  )
  assert_eq(render.constraints, [
    {
      kind: "requires_all",
      refs: ["checksum", "format"],
      lhs: [],
      rhs: [],
      lhs_quant: None,
      rhs_quant: None,
      lhs_value_is: [],
      rhs_value_is: [],
      value_is: [],
    },
    {
      kind: "implies",
      refs: [],
      lhs: [],
      rhs: ["tag"],
      lhs_quant: None,
      rhs_quant: Some("any"),
      lhs_value_is: ["profile=release"],
      rhs_value_is: [],
      value_is: [],
    },
    {
      kind: "forbids",
      refs: [],
      lhs: [],
      rhs: ["define"],
      lhs_quant: Some("any"),
      rhs_quant: None,
      lhs_value_is: ["format=text"],
      rhs_value_is: [],
      value_is: [],
    },
  ])
  assert_eq(render.result.unwrap().formatters, ["json", "table"])
  assert_eq(render.result.unwrap().defaults, ["json"])
  assert_eq(render.result.unwrap().doc, Some("Artifact report"))
  assert_eq(render.result.unwrap().formatter_docs, [
    ("json", "JSON report"),
    ("table", "Tabular report"),
  ])
  assert_eq(
    render.errors.map(error => (error.name, error.kind, error.exit_code)),
    [
      ("InvalidRequest", "usage-error", Some("2")),
      ("RenderFailed", "runtime-error", Some("70")),
    ],
  )
  assert_eq(
    render.errors[1].payload,
    @lib.VariantPayload::Multi(
      [
        ("stage", @lib.ParamType::Simple("String")),
        ("code", @lib.ParamType::Simple("UInt")),
      ],
      true,
    ),
  )
  assert_eq(render.errors[1].payload_field_labels, [true, true])
  assert_eq(
    render.resource_read,
    Some({ payload: "stdout", not_found: Some("render-failed"), }),
  )
  let status = canonical_command(render_tool, "status")
  assert_eq(status.aliases, ["show"])
  assert_eq(status.read_only, Some(true))
  assert_eq(status.idempotent, Some(true))
  assert_eq(status.cache_ttl_nanos, Some(30000000000UL))
  assert_eq(render.cache_ttl_nanos, None)
  assert_eq(status.args[0].source_param, "artifactId")
  assert_eq(status.args[0].name, Some("artifact-id"))
  assert_eq(status.result.unwrap().doc, Some("Current status"))
  assert_eq(status.result.unwrap().formatter_docs, [("json", "JSON status")])
  assert_eq(status.resource_read, Some({ payload: "result", not_found: None, }))
  let registration = @formatter.impls_to_string(
    @lib.generate_tool_registration(tools) catch {
      error => fail("GOL-40 provider generation failed: " + repr(error))
    },
  )
  assert_true(registration.contains("name: \"artifact\""))
  assert_true(registration.contains("aliases: [\"art\"]"))
  assert_true(registration.contains("name: \"render\""))
  assert_true(registration.contains("name: \"status\""))
  assert_true(registration.contains("Some(\"render\")"))
  assert_true(registration.contains("@toolCommon.Constraint::RequiresAll"))
  assert_true(registration.contains("@toolCommon.Constraint::Implies"))
  assert_true(registration.contains("@toolCommon.Constraint::Forbids"))
  assert_true(registration.contains("stdout: Some("))
  assert_true(registration.contains("stderr: Some("))
  let compact_registration = registration
    .split(" ")
    .join("")
    .split("\n")
    .join("")
  assert_true(
    compact_registration.contains("mime:[\"application/wasm\"],required:false"),
  )
  assert_true(
    compact_registration.contains(
      "mime:[\"text/plain;charset=utf-8\"],required:true",
    ),
  )
  assert_true(
    compact_registration.contains(
      "mime:[\"application/octet-stream\"],required:false",
    ),
  )
  assert_true(compact_registration.contains("RecordType([{name:\"stage\""))
  assert_true(
    compact_registration.contains("extensions=Some([\"wasm\",\"wat\"])"),
  )
  assert_true(compact_registration.contains("summary:\"Artifactreport\""))
  assert_true(compact_registration.contains("summary:\"JSONreport\""))
  assert_true(compact_registration.contains("summary:\"Tabularreport\""))
  assert_true(compact_registration.contains("summary:\"Currentstatus\""))
  assert_true(compact_registration.contains("summary:\"JSONstatus\""))
  assert_true(compact_registration.contains("ToolLiteral::List([])"))
  assert_true(
    compact_registration.contains(
      "read_only:true,destructive:false,idempotent:true,open_world:false,cache_ttl_nanos:Some(30000000000UL)",
    ),
  )
  assert_true(
    compact_registration.contains(
      "read_only:false,destructive:false,idempotent:true,open_world:false,cache_ttl_nanos:None",
    ),
  )
  assert_true(compact_registration.contains("ToolLiteral::Map([])"))
  assert_true(registration.contains("context : @tool.InvocationContext"))
  let value_impls = @formatter.impls_to_string(
    @lib.generate_value_type_impls(
      value_types,
      type_id_prefix="gol40-conformance",
    ),
  )
  assert_true(value_impls.contains("@schema.TypeTag[@schema.Text[DigestText]]"))
  assert_true(value_impls.contains("Enum([\"queued\", \"ready\", \"failed\"])"))
  assert_true(value_impls.contains("Some(\"ArtifactRequest\")"))
  assert_true(value_impls.contains("Some(\"ArtifactReport\")"))
  assert_true(value_impls.contains("Some(\"ValidationFailure\")"))
  let compact_value_impls = value_impls.split(" ").join("").split("\n").join("")
  assert_true(
    compact_value_impls.contains("EnumType([\"eu-west-1\",\"us-east-1\"])"),
  )
  assert_true(compact_value_impls.contains("EnumType([\"debug\",\"release\"])"))
  assert_true(compact_value_impls.contains("EnumType([\"json\",\"text\"])"))
  assert_true(
    compact_value_impls.contains("EnumType([\"auto\",\"always\",\"never\"])"),
  )
  assert_true(
    compact_value_impls.contains("EnumType([\"queued\",\"ready\",\"failed\"])"),
  )
  let clients = @formatter.impls_to_string(
    @lib.generate_tool_client_code(tools) catch {
      error => fail("GOL-40 client generation failed: " + repr(error))
    },
  )
  assert_true(clients.contains("pub(all) struct ArtifactRenderClient"))
  assert_true(clients.contains("ArtifactClient::new()"))
  assert_true(clients.contains("ArtifactClient::new_for"))
  assert_true(clients.contains("ArtifactClient::render"))
  assert_true(clients.contains("ArtifactRenderClient::artifact_render"))
  assert_true(clients.contains("ArtifactRenderClient::status"))
  let mount_client = clients.split("ArtifactClient::render").last().unwrap()
  assert_true(mount_client.contains("region : Region"))
  assert_true(mount_client.contains("trace : Bool"))
  let render_client = clients
    .split("ArtifactRenderClient::artifact_render")
    .last()
    .unwrap()
  let profile = render_client.find("__golem_values.push(profile)").unwrap()
  let request = render_client.find("__golem_values.push(request)").unwrap()
  assert_true(profile < request)
  assert_true(render_client.contains("errdefer"))
  assert_false(render_client.contains("@asyncCore.Cancelled"))
  assert_true(
    render_client.contains(
      "match stdin {\n        Some(__golem_stdin) => __golem_stdin.drop_sync()\n        None => ()",
    ),
  )
  assert_true(render_client.contains("ArtifactReport"))
  assert_true(render_client.contains("ArtifactError"))
}
