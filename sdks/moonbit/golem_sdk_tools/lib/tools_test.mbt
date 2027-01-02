///|
test "tool names, version, root, subcommand, and pure dispatcher" {
  let tools = @lib.parse_tools([
    (
      "tools.mbt",
      (
        #|/// HTTP API tool.
        #|#derive.tool
        #|struct HTTPAPI {}
        #|
        #|pub fn HTTPAPI::http_api() -> String { "root" }
        #|pub fn HTTPAPI::list_items(limit : Int) -> Array[String] { [] }
        #|
        #|#derive.tool("custom", version="2.0.0", requires_filesystem=true)
        #|struct CustomTool {}
        #|
        #|#derive.tool
        #|struct EmptyDispatcher {}
        #|
        #|fn EmptyDispatcher::helper() -> Unit {}
        #|
      ),
    ),
  ])
  debug_inspect(
    tools,
    content=(
      #|[
      #|  {
      #|    source_name: "HTTPAPI",
      #|    name: "httpapi",
      #|    aliases: [],
      #|    version: None,
      #|    requires_filesystem: false,
      #|    http_mount: None,
      #|    description: "HTTP API tool.",
      #|    examples: [],
      #|    commands: [
      #|      {
      #|        source_name: "http_api",
      #|        name: "http-api",
      #|        explicit_name: false,
      #|        aliases: [],
      #|        subtree: None,
      #|        read_only: None,
      #|        destructive: None,
      #|        idempotent: None,
      #|        open_world: None,
      #|        cache_ttl_nanos: None,
      #|        params: [],
      #|        args: [],
      #|        success_type: Some(Simple("String")),
      #|        error_type: None,
      #|        error_via_result: false,
      #|        errors: [],
      #|        result: None,
      #|        resource_read: None,
      #|        constraints: [],
      #|        examples: [],
      #|        description: "",
      #|        prompt_hint: None,
      #|        is_root: false,
      #|        http: None,
      #|      },
      #|      {
      #|        source_name: "list_items",
      #|        name: "list-items",
      #|        explicit_name: false,
      #|        aliases: [],
      #|        subtree: None,
      #|        read_only: None,
      #|        destructive: None,
      #|        idempotent: None,
      #|        open_world: None,
      #|        cache_ttl_nanos: None,
      #|        params: [("limit", Public(Simple("Int")))],
      #|        args: [],
      #|        success_type: Some(List(Simple("String"))),
      #|        error_type: None,
      #|        error_via_result: false,
      #|        errors: [],
      #|        result: None,
      #|        resource_read: None,
      #|        constraints: [],
      #|        examples: [],
      #|        description: "",
      #|        prompt_hint: None,
      #|        is_root: false,
      #|        http: None,
      #|      },
      #|    ],
      #|    root_command: None,
      #|  },
      #|  {
      #|    source_name: "CustomTool",
      #|    name: "custom",
      #|    aliases: [],
      #|    version: Some("2.0.0"),
      #|    requires_filesystem: true,
      #|    http_mount: None,
      #|    description: "",
      #|    examples: [],
      #|    commands: [],
      #|    root_command: None,
      #|  },
      #|  {
      #|    source_name: "EmptyDispatcher",
      #|    name: "empty-dispatcher",
      #|    aliases: [],
      #|    version: None,
      #|    requires_filesystem: false,
      #|    http_mount: None,
      #|    description: "",
      #|    examples: [],
      #|    commands: [],
      #|    root_command: None,
      #|  },
      #|]
    ),
  )
  inspect(
    tools[0].client_pascal_case(),
    content=(
      #|Httpapi
    ),
  )
}

///|
test "tool metadata, hidden types, result, and constraints" {
  let tools = @lib.parse_tools([
    (
      "tool.mbt",
      (
        #|#derive.example("tool --help", title="Help")
        #|#derive.tool("tool")
        #|struct Tool {}
        #|
        #|pub fn Tool::execute(path : String, context : @tool.InvocationContext, input : @asyncCore.Stream[Byte], output : @tool.ProviderOutput) -> String { ... }
        #|
      ),
    ),
  ])
  guard tools is [tool] else {
    fail("expected one parsed tool, got \{tools.length()}")
  }
  guard tool.commands is [command] else { fail("expected one parsed command") }
  inspect(command.name, content="execute")
  debug_inspect(
    command.params,
    content=(
      #|[
      #|  ("path", Public(Simple("String"))),
      #|  ("context", Hidden(InvocationContext)),
      #|  ("input", Hidden(InputStream)),
      #|  ("output", Hidden(OutputStream)),
      #|]
    ),
  )
  inspect(command.success_type is Some(_), content="true")
}

///|
test "tool output channels are selected explicitly and independently" {
  let tools = @lib.parse_tools([
    (
      "channels.mbt",
      (
        #|#derive.tool("channels")
        #|struct Channels {}
        #|#derive.arg("diagnostics", channel="stderr")
        #|pub fn Channels::both(output : @tool.ProviderOutput, diagnostics : @tool.ProviderOutput) -> Unit { () }
        #|#derive.arg("diagnostics", channel="stderr")
        #|pub fn Channels::stderr_only(diagnostics : @tool.ProviderOutput) -> Unit { () }
      ),
    ),
  ])
  guard tools is [tool] else { fail("expected one parsed tool") }
  guard tool.commands is [both, stderr_only] else {
    fail("expected both output combinations")
  }
  debug_inspect(
    both.params,
    content=(
      #|[
      #|  ("output", Hidden(OutputStream)),
      #|  ("diagnostics", Hidden(ErrorStream)),
      #|]
    ),
  )
  debug_inspect(
    stderr_only.params,
    content="[(\"diagnostics\", Hidden(ErrorStream))]",
  )
}

///|
test "tool output channel selectors reject invalid targets and duplicate roles" {
  let non_output =
    #|#derive.tool("channels")
    #|struct Channels {}
    #|#derive.arg("value", channel="stderr")
    #|pub fn Channels::run(value : String) -> Unit { () }
  assert_true(parse_error(non_output).contains("ProviderOutput"))
  let duplicate =
    #|#derive.tool("channels")
    #|struct Channels {}
    #|#derive.arg("first", channel="stderr")
    #|#derive.arg("second", channel="stderr")
    #|pub fn Channels::run(first : @tool.ProviderOutput, second : @tool.ProviderOutput) -> Unit { () }
  assert_true(parse_error(duplicate).contains("duplicate stream parameters"))
}

///|
test "typed raise and suberror variants" {
  let tools = @lib.parse_tools([
    (
      "tool.mbt",
      (
        #|#derive.tool
        #|struct Runner {}
        #|pub fn Runner::run(value : Int) -> String raise RunError { ... }
        #|suberror RunError {
        #|  #derive.error(kind="runtime-error", exit_code="7")
        #|  Broken(String)
        #|}
        #|
      ),
    ),
  ])
  debug_inspect(
    tools[0].commands[0].error_type,
    content="Some(Simple(\"RunError\"))",
  )
  debug_inspect(
    tools[0].commands[0].errors[0].payload,
    content="Single(Simple(\"String\"))",
  )
  debug_inspect(tools[0].commands[0].errors[0].payload_label, content="None")
}

///|
test "labelled tool error payload" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run() -> Result[String, RunError] { Err(Broken(message="x")) }
    #|enum RunError {
    #|  #derive.error(kind="runtime-error")
    #|  Broken(message~ : String)
    #|}
  let tools = @lib.parse_tools([("tool.mbt", source)])
  debug_inspect(
    tools[0].commands[0].errors[0].payload,
    content="Single(Simple(\"String\"))",
  )
  debug_inspect(
    tools[0].commands[0].errors[0].payload_label,
    content="Some(\"message\")",
  )
}

///|
fn parse_error(source : String) -> String {
  try @lib.parse_tools([("bad.mbt", source)]) catch {
    @lib.ToolParseError(message) => message
  } noraise {
    _ => "NO ERROR"
  }
}

///|
test "strict tool parser diagnostics" {
  inspect(
    parse_error("#derive.tool\nstruct Bad { value : Int }\n"),
    content="#derive.tool struct 'Bad' must be empty",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\npub fn Bad::run(self : Self) -> Unit {}\n",
    ),
    content="Tool command 'Bad::run' must not have a self receiver",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.arg(\"missing\", kind=\"flag\")\npub fn Bad::run(ok : Bool) -> Unit {}\n",
    ),
    content="#derive.arg references missing parameter 'missing' on Bad::run",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\npub fn Bad::run(p : InvocationContext) -> Unit {}\n",
    ),
    content="Hidden SDK type 'InvocationContext' must use its exact qualified name",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.command(ttl=\"30000000000\")\npub fn Bad::run() -> Unit {}\n",
    ),
    content="#derive.command ttl on Bad::run needs read_only=true: only the result of a read-only command can be reused",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.command(read_only=false, idempotent=true, ttl=\"30000000000\")\npub fn Bad::run() -> Unit {}\n",
    ),
    content="#derive.command ttl on Bad::run needs read_only=true: only the result of a read-only command can be reused",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.command(read_only=true, ttl=\"0\")\npub fn Bad::run() -> Unit {}\n",
    ),
    content="#derive.command ttl on Bad::run must not be zero; leave it out to run every call",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.command(read_only=true, ttl=\"-5\")\npub fn Bad::run() -> Unit {}\n",
    ),
    content="Invalid #derive.command ttl value '-5' on Bad::run: must be a positive integer of nanoseconds that fits UInt64",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.command(read_only=true, ttl=\"18446744073709551616\")\npub fn Bad::run() -> Unit {}\n",
    ),
    content="Invalid #derive.command ttl value '18446744073709551616' on Bad::run: must be a positive integer of nanoseconds that fits UInt64",
  )
  inspect(
    parse_error(
      "#derive.tool\nstruct Bad {}\n#derive.command(read_only=true, ttl=\"1\", ttl=\"2\")\npub fn Bad::run() -> Unit {}\n",
    ),
    content="Duplicate 'ttl' property",
  )
}

///|
test "subtree commands accept an implicit Unit return" {
  let source =
    #|#derive.tool
    #|struct Root {}
    #|#derive.command(subtree="Child")
    #|pub fn Root::child() { () }
    #|#derive.tool
    #|struct Child {}
    #|pub fn Child::run() -> Unit { () }
  let tools = @lib.parse_tools([("subtree.mbt", source)])
  assert_eq(tools.length(), 2)
}

///|
test "a public method named new gets an explicit reserved-name diagnostic" {
  let source =
    #|#derive.tool
    #|struct Project {}
    #|pub fn Project::new(name : String) -> String { name }
  let message = parse_error(source)
  assert_true(message.contains("Project::new"))
  assert_true(message.contains("reserved"))
}

///|
test "a public method named new_for gets an explicit reserved-name diagnostic" {
  let source =
    #|#derive.tool
    #|struct Project {}
    #|pub fn Project::new_for(name : String) -> String { name }
  let message = parse_error(source)
  assert_true(message.contains("Project::new_for"))
  assert_true(message.contains("reserved"))
}

///|
test "custom error exit codes must fit the declared Byte field" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|pub fn Runner::run() -> Result[String, RunError] { Err(Broken("boom")) }
    #|#derive.golem_schema
    #|enum RunError {
    #|  #derive.error(kind="runtime-error", exit_code="256")
    #|  Broken(String)
    #|}
  let message = parse_error(source)
  assert_false(message == "NO ERROR")
  assert_true(message.contains("exit_code"))
}

///|
test "a parameter cannot have duplicate derive.arg declarations" {
  let source =
    #|#derive.tool
    #|struct Runner {}
    #|#derive.arg("value", scope="option", name="first")
    #|#derive.arg("value", scope="option", name="second")
    #|pub fn Runner::run(value : String) -> Unit { () }
  let message = parse_error(source)
  assert_false(message == "NO ERROR")
  assert_true(message.contains("duplicate"))
  assert_true(message.contains("value"))
}

///|
test "tool helper annotations reject invalid placement" {
  inspect(
    parse_error(
      "#derive.arg(\"value\", scope=\"option\")\npub fn run(value : String) -> Unit { () }\n",
    ),
    content="#derive.arg must annotate a public method of a #derive.tool struct",
  )
  inspect(
    parse_error("#derive.command(name=\"run\")\nstruct Runner {}\n"),
    content="#derive.command must annotate a public method of a #derive.tool struct",
  )
  inspect(
    parse_error("#derive.tool\npub fn run() -> Unit { () }\n"),
    content="#derive.tool must annotate an empty struct",
  )
  assert_true(
    parse_error("#derive.example(\"orphan\")\npub fn run() -> Unit { () }\n") !=
    "NO ERROR",
  )
  assert_true(
    parse_error(
      "struct Payload {\n  #derive.example(\"orphan\")\n  value : String\n}\n",
    ) !=
    "NO ERROR",
  )
}

///|
test "orphan derive.example rejects an ordinary enum case" {
  assert_true(
    parse_error(
      "enum Status {\n  #derive.example(\"status failed\")\n  Broken\n}\n",
    ) !=
    "NO ERROR",
  )
}

///|
test "orphan derive.error rejects an ordinary enum case" {
  assert_true(
    parse_error(
      "enum Status {\n  #derive.error(kind=\"runtime-error\")\n  Broken\n}\n",
    ) !=
    "NO ERROR",
  )
}

///|
test "tool annotations reject fields of function-local records" {
  assert_true(
    parse_error(
      "fn outer() -> Unit {\n  struct Payload {\n    #derive.command\n    value : String\n  }\n}\n",
    ) !=
    "NO ERROR",
  )
}

///|
test "root command invariants are rejected while parsing" {
  inspect(
    parse_error(
      "#derive.tool(\"runner\")\nstruct Runner {}\n#derive.command(name=\"other\")\npub fn Runner::runner() -> Unit { () }\n",
    ),
    content="Root command 'Runner::runner' cannot override its wire name",
  )
  inspect(
    parse_error(
      "#derive.tool(\"runner\")\nstruct Runner {}\n#derive.command(name=\"runner\")\npub fn Runner::run() -> Unit { () }\n",
    ),
    content="Command 'Runner::run' cannot override itself into the tool root",
  )
}

///|
test "a tool signature refuses live values" {
  for ty in ["@common.Principal", "Caller", "Array[TokenProvenance]"] {
    inspect(
      parse_error(
        "#derive.tool\nstruct Bad {}\npub fn Bad::run(p : \{ty}) -> Unit {}\n",
      ),
      content=live_value_message,
    )
    inspect(
      parse_error(
        "#derive.tool\nstruct Bad {}\npub fn Bad::run() -> \{ty} { abort(\"x\") }\n",
      ),
      content=live_value_message,
    )
  }
}

///|
test "tools reject agent-only HTTP options and orphan endpoint options" {
  for
    mount in [
      "#derive.mount(\"/tools\", phantom_agent=\"true\")", "#derive.mount_auth(\"required\")",
      "#derive.mount_cors(\"*\")", "#derive.mount_phantom_agent(\"true\")",
    ] {
    assert_true(
      parse_error("#derive.tool\n" + mount + "\nstruct Runner {}") != "NO ERROR",
    )
  }
  for
    annotation in [
      "#derive.endpoint(post=\"/run\")\n#derive.endpoint_auth(\"required\")", "#derive.endpoint(post=\"/run\")\n#derive.endpoint_cors(\"*\")",
      "#derive.endpoint(route_id=\"orphan\")", "#derive.endpoint_response_header(\"X-Result\", \"orphan\")",
      "#derive.endpoint(prefix=\"/run\")\n#derive.durable_streams(max_concurrent_readers_per_stream=\"7\")",
    ] {
    let source = "#derive.tool\nstruct Runner {}\n" +
      annotation +
      "\npub fn Runner::run() -> Unit { () }"
    assert_true(parse_error(source) != "NO ERROR")
  }
}

///|
test "HTTP report authoring matches shared declarations" {
  let source = @fs.read_file_to_string(
    "../golem_sdk/tool-http-authoring-test/authoring.mbt",
  )
  let tools = @lib.parse_tools([("authoring.mbt", source)])
  let report = tools.iter().find_first(tool => tool.name == "report").unwrap()
  fn walk(tool : @lib.ToolInfo, ancestors : Array[String]) -> Array[Json] {
    let result : Array[Json] = []
    for command in tool.commands {
      if command.is_root {
        continue
      }
      let names = ancestors.copy()
      names.push(command.name)
      match command.http {
        Some(@lib.ToolHttpInfo::Prefix(path)) =>
          result.push({
            "command": ToJson::to_json(names.join(".")),
            "prefix": ToJson::to_json(path),
          })
        Some(@lib.ToolHttpInfo::Endpoint(endpoint, _, _)) => {
          guard endpoint.http_method is @lib.HttpMethodMatcher::Concrete(method) else {
            abort("expected concrete method")
          }
          result.push({
            "command": ToJson::to_json(names.join(".")),
            "method": ToJson::to_json(method.to_upper()),
            "suffix": ToJson::to_json(endpoint.path),
          })
        }
        None => ()
      }
      if command.subtree is Some(target) {
        let child = tools
          .iter()
          .find_first(tool => tool.source_name == target)
          .unwrap()
        for declaration in walk(child, names) {
          result.push(declaration)
        }
      }
    }
    result
  }
  let actual : Json = {
    "mount": ToJson::to_json(report.http_mount.unwrap()),
    "commands": ToJson::to_json(walk(report, [])),
  }
  let expected = @json.parse(
    @fs.read_file_to_string("../../../test-data/tool-http-report.json"),
  )
  assert_eq(actual, expected)
}
