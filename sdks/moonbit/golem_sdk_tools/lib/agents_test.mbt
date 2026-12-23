///|
fn[T] capture_agent_parse_error(
  f : () -> T raise AgentParseError,
) -> Result[T, AgentParseError] {
  Ok(f()) catch {
    error => Err(error)
  }
}

///|
test "agents reject tool-only endpoint options" {
  for
    annotation in [
      "#derive.endpoint(post=\"/run\", route_id=\"ignored\")", "#derive.endpoint(post=\"/run\", prefix=\"/ignored\")",
      "#derive.endpoint_response_header(\"X-Result\", \"ignored\")",
    ] {
    let source = "#derive.agent\nstruct Runner {}\nfn Runner::new() -> Runner { {} }\n" +
      annotation +
      "\npub fn Runner::run(self : Self) -> Unit { () }"
    match
      capture_agent_parse_error(fn() { parse_agents([("runner.mbt", source)]) }) {
      Err(AgentParseError(message)) =>
        assert_true(message.contains("Tool-only endpoint option"))
      Ok(_) => fail("expected tool-only option rejection")
    }
  }
}

///|
test "agent concurrency defaults and serial options reach metadata" {
  for
    (annotation, serial) in [
      ("#derive.agent", false),
      ("#derive.agent(serial)", true),
      ("#derive.agent(serial=true)", true),
      ("#derive.agent(serial=false)", false),
      ("#derive.actor(serial)", true),
    ] {
    let source = annotation +
      "\nstruct Counter {}\nfn Counter::new() -> Counter { {} }"
    let agents = parse_agents([("counter.mbt", source)])
    assert_eq(agents[0].serial, serial)
    let output = @formatter.impls_to_string(generate_agent_registration(agents))
    assert_true(output.contains("serial: \{serial}"))
  }
  try
    parse_agents([
      (
        "counter.mbt", "#derive.agent(serial=\"yes\")\nstruct Counter {}\nfn Counter::new() -> Counter { {} }",
      ),
    ])
  catch {
    AgentParseError(message) =>
      assert_eq(message, "The serial option must be a Bool")
  } noraise {
    _ => fail("invalid serial option must be rejected")
  }
}

///|
test "parse_agents finds simple agent struct" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|///| Creates a new counter
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(
    agents[0].name,
    content=(
      #|"Counter"
    ),
  )
  debug_inspect(
    agents[0].description,
    content=(
      #|"A counter agent"
    ),
  )
  debug_inspect(
    agents[0].constructor_description,
    content=(
      #|"Creates a new counter"
    ),
  )
  debug_inspect(agents[0].constructor_params.length(), content="1")
  debug_inspect(
    agents[0].constructor_params[0].0,
    content=(
      #|"name"
    ),
  )
  debug_inspect(agents[0].constructor_params[0].1, content="Simple(\"String\")")
  debug_inspect(agents[0].methods.length(), content="0")
}

///|
test "parse_agents finds agent with multiple params" {
  let content =
    #|///| A greeter agent
    #|#derive.agent
    #|pub(all) struct Greeter {
    #|  greeting : String
    #|  count : UInt64
    #|}
    #|
    #|///| Creates a new greeter
    #|pub fn Greeter::new(greeting : String, count : UInt64) -> Greeter {
    #|  { greeting, count }
    #|}
  let agents = parse_agents([("greeter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(
    agents[0].name,
    content=(
      #|"Greeter"
    ),
  )
  debug_inspect(agents[0].constructor_params.length(), content="2")
  debug_inspect(
    agents[0].constructor_params[0].0,
    content=(
      #|"greeting"
    ),
  )
  debug_inspect(agents[0].constructor_params[0].1, content="Simple(\"String\")")
  debug_inspect(
    agents[0].constructor_params[1].0,
    content=(
      #|"count"
    ),
  )
  debug_inspect(agents[0].constructor_params[1].1, content="Simple(\"UInt64\")")
  debug_inspect(agents[0].methods.length(), content="0")
}

///|
test "parse_agents detects public methods" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
    #|
    #|///| Increments the counter
    #|pub fn Counter::increment(self : Self) -> Unit {
    #|  self.value += 1
    #|}
    #|
    #|///| Decrements the counter
    #|pub fn Counter::decrement(self : Self) -> Unit {
    #|  self.value -= 1
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents[0].methods.length(), content="2")
  debug_inspect(
    agents[0].methods[0].name,
    content=(
      #|"increment"
    ),
  )
  debug_inspect(
    agents[0].methods[0].description,
    content=(
      #|"Increments the counter"
    ),
  )
  debug_inspect(agents[0].methods[0].params.length(), content="0")
  debug_inspect(agents[0].methods[0].return_type, content="None")
  debug_inspect(
    agents[0].methods[1].name,
    content=(
      #|"decrement"
    ),
  )
  debug_inspect(
    agents[0].methods[1].description,
    content=(
      #|"Decrements the counter"
    ),
  )
}

///|
test "parse_agents detects method with params and return type" {
  let content =
    #|///| A calculator
    #|#derive.agent
    #|pub(all) struct Calc {
    #|  mut result : Int
    #|}
    #|
    #|pub fn Calc::new() -> Calc {
    #|  { result: 0 }
    #|}
    #|
    #|///| Adds a value
    #|pub fn Calc::add(self : Self, value : Int) -> Int {
    #|  self.result += value
    #|  self.result
    #|}
  let agents = parse_agents([("calc.mbt", content)])
  debug_inspect(agents[0].methods.length(), content="1")
  debug_inspect(
    agents[0].methods[0].name,
    content=(
      #|"add"
    ),
  )
  debug_inspect(
    agents[0].methods[0].description,
    content=(
      #|"Adds a value"
    ),
  )
  debug_inspect(agents[0].methods[0].params.length(), content="1")
  debug_inspect(
    agents[0].methods[0].params[0].0,
    content=(
      #|"value"
    ),
  )
  debug_inspect(agents[0].methods[0].params[0].1, content="Simple(\"Int\")")
  debug_inspect(
    agents[0].methods[0].return_type,
    content="Some(Simple(\"Int\"))",
  )
}

///|
test "parse_agents skips private methods" {
  let content =
    #|///| An agent
    #|#derive.agent
    #|pub(all) struct MyAgent {
    #|  mut x : Int
    #|}
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { x: 0 }
    #|}
    #|
    #|fn MyAgent::helper(self : Self) -> Unit {
    #|  ()
    #|}
    #|
    #|///| Public method
    #|pub fn MyAgent::do_thing(self : Self) -> Unit {
    #|  ()
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].methods.length(), content="1")
  debug_inspect(
    agents[0].methods[0].name,
    content=(
      #|"do_thing"
    ),
  )
}

///|
test "generate_agent_registration for simple agent" {
  let agents : Array[AgentInfo] = [
    {
      name: "Counter",
      description: "A counter agent",
      mode: Durable,
      serial: false,
      constructor_params: [("name", Simple("String"))],
      constructor_description: "Creates a new counter",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  assert_false(output.contains("AgentTypeDef"))
  assert_false(output.contains("into_schema_graph"))
  assert_false(output.contains("to_agent_type"))
  assert_false(output.contains("decode_invocation_input"))
  assert_false(output.contains("@model.SchemaValue"))
  assert_true(output.contains("@common.AgentType"))
  assert_true(output.contains("@schema.WireTypeEncoder::new()"))
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A counter agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new counter\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Counter::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Counter::new\")\n          params.finish()\n          let agent = Counter::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "generate_agent_registration with methods" {
  let agents : Array[AgentInfo] = [
    {
      name: "Counter",
      description: "A counter agent",
      mode: Durable,
      serial: false,
      constructor_params: [("name", Simple("String"))],
      constructor_description: "Creates a new counter",
      constructor_prompt_hint: None,
      methods: [
        {
          name: "increment",
          description: "Increments the counter",
          prompt_hint: None,
          params: [],
          return_type: None,
          http_endpoint: None,
          read_only: None,
        },
        {
          name: "add",
          description: "Adds a value",
          prompt_hint: None,
          params: [("value", Simple("UInt64"))],
          return_type: Some(Simple("UInt64")),
          http_endpoint: None,
          read_only: None,
        },
      ],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A counter agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new counter\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"increment\",\n        description: \"Increments the counter\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Unit,\n        read_only: None,\n      },\n      {\n        name: \"add\",\n        description: \"Adds a value\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters(\n          [\n            {\n              name: \"value\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Counter::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Counter::new\")\n          params.finish()\n          let agent = Counter::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"increment\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Counter.increment\")\n        defer params.abort()\n        params.finish()\n        self.increment()\n        Ok(None)\n      }\n      \"add\" => {\n        let params = @agents.decode_wire_input(input, 1, \"Counter.add\")\n        defer params.abort()\n        let value :UInt64 = @agents.decode_wire_param(params, 0, \"Counter.add\")\n        params.finish()\n        let result = self.add(value)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "parse_agents extracts #derive.read_only annotations" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
    #|
    #|///| Bare read-only (default cache policy: until-write)
    #|#derive.read_only
    #|pub fn Counter::get_value(self : Self) -> UInt64 {
    #|  self.value
    #|}
    #|
    #|///| Read-only with explicit no_cache
    #|#derive.read_only(cache="no_cache")
    #|pub fn Counter::peek(self : Self) -> UInt64 {
    #|  self.value
    #|}
    #|
    #|///| Read-only with explicit until-write
    #|#derive.read_only(cache="until-write")
    #|pub fn Counter::name(self : Self) -> String {
    #|  self.name
    #|}
    #|
    #|///| Read-only with TTL in nanoseconds
    #|#derive.read_only(cache="ttl", ttl="30000000000")
    #|pub fn Counter::cached_value(self : Self) -> UInt64 {
    #|  self.value
    #|}
    #|
    #|///| Plain method, no read_only
    #|pub fn Counter::increment(self : Self) -> Unit {
    #|  self.value += 1
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents[0].methods.length(), content="5")
  debug_inspect(
    agents[0].methods[0].read_only,
    content="Some({ cache_policy: UntilWrite })",
  )
  debug_inspect(
    agents[0].methods[1].read_only,
    content="Some({ cache_policy: NoCache })",
  )
  debug_inspect(
    agents[0].methods[2].read_only,
    content="Some({ cache_policy: UntilWrite })",
  )
  debug_inspect(
    agents[0].methods[3].read_only,
    content="Some({ cache_policy: Ttl(30000000000) })",
  )
  debug_inspect(agents[0].methods[4].read_only, content="None")
}

///|
/// Verifies that `#derive.read_only` is parsed and that an `InvocationContext`
/// parameter is recognised in the method signature.
test "parse_agents recognises an InvocationContext parameter on a read-only method" {
  let content =
    #|///| A read-only agent
    #|#derive.agent
    #|pub(all) struct ReadAgent {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn ReadAgent::new() -> ReadAgent {
    #|  { value: 0 }
    #|}
    #|
    #|///| Plain read-only without context
    #|#derive.read_only
    #|pub fn ReadAgent::get_value(self : Self) -> UInt64 {
    #|  self.value
    #|}
    #|
    #|///| Read-only with context parameter
    #|#derive.read_only
    #|pub fn ReadAgent::get_value_for(
    #|  self : Self,
    #|  context : InvocationContext,
    #|) -> UInt64 {
    #|  self.value
    #|}
  let agents = parse_agents([("read_agent.mbt", content)])
  debug_inspect(agents[0].methods.length(), content="2")
  let has_context_0 = agents[0].methods[0].params
    .iter()
    .any(fn(p) { is_invocation_context_type(p.1) })
  let has_context_1 = agents[0].methods[1].params
    .iter()
    .any(fn(p) { is_invocation_context_type(p.1) })
  debug_inspect(has_context_0, content="false")
  debug_inspect(has_context_1, content="true")
}

///|
test "parse_agents rejects ephemeral + read_only combination" {
  let content =
    #|///| An ephemeral agent
    #|#derive.agent("ephemeral")
    #|pub(all) struct Stateless {
    #|  name : String
    #|}
    #|
    #|pub fn Stateless::new(name : String) -> Stateless {
    #|  { name }
    #|}
    #|
    #|///| This should fail because ephemeral + read_only is not allowed
    #|#derive.read_only
    #|pub fn Stateless::peek(self : Self) -> String {
    #|  self.name
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("stateless.mbt", content)])
  })
  match result {
    Err(AgentParseError(msg)) => {
      assert_true(msg.contains("read-only"))
      assert_true(msg.contains("ephemeral"))
      assert_true(msg.contains("Stateless"))
    }
    Ok(_) => abort("Expected parse_agents to fail on ephemeral + read_only")
  }
}

///|
/// Verifies that `generate_agent_registration` emits the `read_only` field on
/// the registered `AgentMethod` with the cache policy from the annotation.
test "generate_agent_registration emits read_only for a method with a context parameter" {
  let content =
    #|///| A read-only agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new() -> Counter {
    #|  { value: 0 }
    #|}
    #|
    #|///| Plain read-only without context
    #|#derive.read_only(cache="ttl", ttl="30000000000")
    #|pub fn Counter::get_value(self : Self) -> UInt64 {
    #|  self.value
    #|}
    #|
    #|///| Read-only with context parameter
    #|#derive.read_only
    #|pub fn Counter::get_value_for(
    #|  self : Self,
    #|  context : InvocationContext,
    #|) -> UInt64 {
    #|  self.value
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A read-only agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new Counter\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters([]),\n    },\n    methods: [\n      {\n        name: \"get_value\",\n        description: \"Plain read-only without context\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: Some(\n          (\n            { cache_policy: @common.CachePolicy::Ttl(30000000000UL), }\n            : @common.ReadOnlyConfig\n          ),\n        ),\n      },\n      {\n        name: \"get_value_for\",\n        description: \"Read-only with context parameter\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: Some(\n          (\n            { cache_policy: @common.CachePolicy::UntilWrite, }\n            : @common.ReadOnlyConfig\n          ),\n        ),\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 0, \"Counter::new\")\n          defer params.abort()\n          params.finish()\n          let agent = Counter::new()\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"get_value\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Counter.get_value\")\n        defer params.abort()\n        params.finish()\n        let result = self.get_value()\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      \"get_value_for\" => {\n        let params = \n          @agents.decode_wire_input(input, 0, \"Counter.get_value_for\")\n        defer params.abort()\n        params.finish()\n        let result = self.get_value_for(context)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "parse_agents extracts prompt_hint from constructor and method" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|///| Creates a new counter
    #|#derive.prompt_hint("Provide a unique name for the counter")
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
    #|
    #|///| Increments the counter
    #|#derive.prompt_hint("Call this to increase the value by one")
    #|pub fn Counter::increment(self : Self) -> Unit {
    #|  self.value += 1
    #|}
    #|
    #|///| Decrements the counter
    #|pub fn Counter::decrement(self : Self) -> Unit {
    #|  self.value -= 1
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(
    agents[0].constructor_prompt_hint,
    content="Some(\"Provide a unique name for the counter\")",
  )
  debug_inspect(agents[0].methods.length(), content="2")
  debug_inspect(
    agents[0].methods[0].prompt_hint,
    content="Some(\"Call this to increase the value by one\")",
  )
  debug_inspect(agents[0].methods[1].prompt_hint, content="None")
}

///|
test "generate_agent_registration with prompt_hints" {
  let agents : Array[AgentInfo] = [
    {
      name: "Counter",
      description: "A counter agent",
      mode: Durable,
      serial: false,
      constructor_params: [("name", Simple("String"))],
      constructor_description: "Creates a new counter",
      constructor_prompt_hint: Some("Provide a unique name"),
      methods: [
        {
          name: "increment",
          description: "Increments the counter",
          prompt_hint: Some("Call to increase"),
          params: [],
          return_type: None,
          http_endpoint: None,
          read_only: None,
        },
      ],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A counter agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new counter\",\n      prompt_hint: Some(\"Provide a unique name\"),\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"increment\",\n        description: \"Increments the counter\",\n        http_endpoint: [],\n        prompt_hint: Some(\"Call to increase\"),\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Unit,\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Counter::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Counter::new\")\n          params.finish()\n          let agent = Counter::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"increment\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Counter.increment\")\n        defer params.abort()\n        params.finish()\n        self.increment()\n        Ok(None)\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
/// Parses agent sources and renders the full generated `golem_agents.mbt`
/// (registration `init` + `RawAgent` dispatch) for the new schema model.
fn parse_and_build_agent_type(files : Array[(String, String)]) -> String raise {
  let agents = parse_agents(files)
  guard agents.length() == 1 else {
    fail("Expected exactly 1 agent, got \{agents.length()}")
  }
  let impls = generate_agent_registration(agents)
  @formatter.impls_to_string(impls)
}

///|
test "end-to-end: simple counter agent type" {
  let source =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|///| Creates a new counter
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
  let output = parse_and_build_agent_type([("counter.mbt", source)])
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A counter agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new counter\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Counter::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Counter::new\")\n          params.finish()\n          let agent = Counter::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "end-to-end: agent with methods" {
  let source =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|///| Creates a new counter
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
    #|
    #|///| Increments the counter by one
    #|pub fn Counter::increment(self : Self) -> Unit {
    #|  self.value += 1
    #|}
    #|
    #|///| Adds a value to the counter
    #|pub fn Counter::add(self : Self, value : UInt64) -> UInt64 {
    #|  self.value += value
    #|  self.value
    #|}
  let output = parse_and_build_agent_type([("counter.mbt", source)])
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A counter agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new counter\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"increment\",\n        description: \"Increments the counter by one\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Unit,\n        read_only: None,\n      },\n      {\n        name: \"add\",\n        description: \"Adds a value to the counter\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters(\n          [\n            {\n              name: \"value\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Counter::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Counter::new\")\n          params.finish()\n          let agent = Counter::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"increment\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Counter.increment\")\n        defer params.abort()\n        params.finish()\n        self.increment()\n        Ok(None)\n      }\n      \"add\" => {\n        let params = @agents.decode_wire_input(input, 1, \"Counter.add\")\n        defer params.abort()\n        let value :UInt64 = @agents.decode_wire_param(params, 0, \"Counter.add\")\n        params.finish()\n        let result = self.add(value)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "end-to-end: agent with prompt hints" {
  let source =
    #|///| A smart agent
    #|#derive.agent
    #|pub(all) struct SmartAgent {
    #|  config : String
    #|}
    #|
    #|///| Creates a smart agent
    #|#derive.prompt_hint("Provide a JSON config string")
    #|pub fn SmartAgent::new(config : String) -> SmartAgent {
    #|  { config }
    #|}
    #|
    #|///| Processes input text
    #|#derive.prompt_hint("Pass natural language text")
    #|pub fn SmartAgent::process(self : Self, text : String) -> String {
    #|  self.config + text
    #|}
  let output = parse_and_build_agent_type([("smart.mbt", source)])
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let smartAgent_type_def :@common.AgentType = {\n    type_name: \"SmartAgent\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A smart agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a smart agent\",\n      prompt_hint: Some(\"Provide a JSON config string\"),\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"config\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"process\",\n        description: \"Processes input text\",\n        http_endpoint: [],\n        prompt_hint: Some(\"Pass natural language text\"),\n        input_schema: @common.InputSchema::Parameters(\n          [\n            {\n              name: \"text\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"SmartAgent\",\n      agent_type: smartAgent_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"SmartAgent::new\")\n          defer params.abort()\n          let config :String = \n            @agents.decode_wire_param(params, 0, \"SmartAgent::new\")\n          params.finish()\n          let agent = SmartAgent::new(config)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for SmartAgent with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"process\" => {\n        let params = @agents.decode_wire_input(input, 1, \"SmartAgent.process\")\n        defer params.abort()\n        let text :String = \n          @agents.decode_wire_param(params, 0, \"SmartAgent.process\")\n        params.finish()\n        let result = self.process(text)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "end-to-end: agent with complex param types" {
  let source =
    #|///| A data processor
    #|#derive.agent
    #|pub(all) struct Processor {
    #|  name : String
    #|}
    #|
    #|pub fn Processor::new(name : String) -> Processor {
    #|  { name }
    #|}
    #|
    #|///| Processes a batch of items
    #|pub fn Processor::batch(self : Self, items : Array[String], count : UInt64?) -> Array[String] {
    #|  []
    #|}
  let output = parse_and_build_agent_type([("processor.mbt", source)])
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let processor_type_def :@common.AgentType = {\n    type_name: \"Processor\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A data processor\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new Processor\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"batch\",\n        description: \"Processes a batch of items\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters(\n          [\n            {\n              name: \"items\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[Array[String]]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n            {\n              name: \"count\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UInt64?]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[Array[String]]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Processor\",\n      agent_type: processor_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Processor::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Processor::new\")\n          params.finish()\n          let agent = Processor::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Processor with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"batch\" => {\n        let params = @agents.decode_wire_input(input, 2, \"Processor.batch\")\n        defer params.abort()\n        let items :Array[String] = \n          @agents.decode_wire_param(params, 0, \"Processor.batch\")\n        let count :UInt64? = \n          @agents.decode_wire_param(params, 1, \"Processor.batch\")\n        params.finish()\n        let result = self.batch(items, count)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "end-to-end: agent with no constructor params" {
  let source =
    #|///| A simple worker
    #|#derive.agent
    #|pub(all) struct Worker {
    #|  mut count : Int
    #|}
    #|
    #|///| Creates a default worker
    #|pub fn Worker::new() -> Worker {
    #|  { count: 0 }
    #|}
    #|
    #|///| Does work
    #|pub fn Worker::run(self : Self) -> Int {
    #|  self.count += 1
    #|  self.count
    #|}
  let output = parse_and_build_agent_type([("worker.mbt", source)])
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let worker_type_def :@common.AgentType = {\n    type_name: \"Worker\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A simple worker\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a default worker\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters([]),\n    },\n    methods: [\n      {\n        name: \"run\",\n        description: \"Does work\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[Int]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Worker\",\n      agent_type: worker_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 0, \"Worker::new\")\n          defer params.abort()\n          params.finish()\n          let agent = Worker::new()\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Worker with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"run\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Worker.run\")\n        defer params.abort()\n        params.finish()\n        let result = self.run()\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "end-to-end: agent split across multiple files" {
  let struct_file =
    #|///| A multi-file agent
    #|#derive.agent
    #|pub(all) struct MultiAgent {
    #|  id : UInt64
    #|}
    #|
    #|pub fn MultiAgent::new(id : UInt64) -> MultiAgent {
    #|  { id }
    #|}
  let methods_file =
    #|///| Gets the ID
    #|pub fn MultiAgent::get_id(self : Self) -> UInt64 {
    #|  self.id
    #|}
  let output = parse_and_build_agent_type([
    ("multi_agent.mbt", struct_file),
    ("multi_agent_methods.mbt", methods_file),
  ])
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let multiAgent_type_def :@common.AgentType = {\n    type_name: \"MultiAgent\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A multi-file agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new MultiAgent\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"id\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"get_id\",\n        description: \"Gets the ID\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"MultiAgent\",\n      agent_type: multiAgent_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"MultiAgent::new\")\n          defer params.abort()\n          let id :UInt64 = \n            @agents.decode_wire_param(params, 0, \"MultiAgent::new\")\n          params.finish()\n          let agent = MultiAgent::new(id)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for MultiAgent with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"get_id\" => {\n        let params = @agents.decode_wire_input(input, 0, \"MultiAgent.get_id\")\n        defer params.abort()\n        params.finish()\n        let result = self.get_id()\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "build_raw_agent_impl for counter-like agent" {
  let agent : AgentInfo = {
    name: "Counter",
    description: "A counter agent",
    mode: Durable,
    serial: false,
    constructor_params: [("name", Simple("String"))],
    constructor_description: "Creates a new counter",
    constructor_prompt_hint: None,
    methods: [
      {
        name: "increment",
        description: "Increments the counter",
        prompt_hint: None,
        params: [],
        return_type: None,
        http_endpoint: None,
        read_only: None,
      },
      {
        name: "get_value",
        description: "Gets the current value",
        prompt_hint: None,
        params: [],
        return_type: Some(Simple("UInt64")),
        http_endpoint: None,
        read_only: None,
      },
      {
        name: "add",
        description: "Adds a value",
        prompt_hint: None,
        params: [("value", Simple("UInt64"))],
        return_type: Some(Simple("UInt64")),
        http_endpoint: None,
        read_only: None,
      },
    ],
    has_init: false,
    has_snapshottable: false,
    has_multipart_snapshottable: false,
    has_json_derives: false,
    snapshotting: Disabled,
    snapshot_kind: None,
    fields: [],
    http_mount: None,
    config_type: None,
    a2a: None,
  }
  let output = @formatter.impls_to_string(generate_agent_registration([agent]))
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let counter_type_def :@common.AgentType = {\n    type_name: \"Counter\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A counter agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a new counter\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"name\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[String]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"increment\",\n        description: \"Increments the counter\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Unit,\n        read_only: None,\n      },\n      {\n        name: \"get_value\",\n        description: \"Gets the current value\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters([]),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: None,\n      },\n      {\n        name: \"add\",\n        description: \"Adds a value\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters(\n          [\n            {\n              name: \"value\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[UInt64]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Counter\",\n      agent_type: counter_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"Counter::new\")\n          defer params.abort()\n          let name :String = \n            @agents.decode_wire_param(params, 0, \"Counter::new\")\n          params.finish()\n          let agent = Counter::new(name)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Counter with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"increment\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Counter.increment\")\n        defer params.abort()\n        params.finish()\n        self.increment()\n        Ok(None)\n      }\n      \"get_value\" => {\n        let params = @agents.decode_wire_input(input, 0, \"Counter.get_value\")\n        defer params.abort()\n        params.finish()\n        let result = self.get_value()\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      \"add\" => {\n        let params = @agents.decode_wire_input(input, 1, \"Counter.add\")\n        defer params.abort()\n        let value :UInt64 = @agents.decode_wire_param(params, 0, \"Counter.add\")\n        params.finish()\n        let result = self.add(value)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "encode_qualified creates Simple with @pkg.id format" {
  debug_inspect(
    encode_qualified("types", "Config"),
    content="Simple(\"@types.Config\")",
  )
  debug_inspect(
    encode_qualified("my_pkg", "MyType"),
    content="Simple(\"@my_pkg.MyType\")",
  )
}

///|
test "decode_qualified parses @pkg.id format" {
  debug_inspect(
    decode_qualified("@types.Config"),
    content="Some((\"types\", \"Config\"))",
  )
  debug_inspect(
    decode_qualified("@my_pkg.MyType"),
    content="Some((\"my_pkg\", \"MyType\"))",
  )
  debug_inspect(decode_qualified("String"), content="None")
  debug_inspect(decode_qualified("UserId"), content="None")
  debug_inspect(decode_qualified("@"), content="None")
  debug_inspect(decode_qualified("@."), content="None")
  debug_inspect(decode_qualified("@pkg."), content="None")
  debug_inspect(decode_qualified("@.Type"), content="None")
}

///|
test "encode/decode_qualified roundtrips" {
  let cases = [("types", "Config"), ("my_pkg", "MyType"), ("a", "B")]
  for pair in cases {
    let (pkg, id) = pair
    let encoded = encode_qualified(pkg, id)
    match encoded {
      Simple(name) =>
        debug_inspect(
          decode_qualified(name),
          content="Some((\"\{pkg}\", \"\{id}\"))",
        )
      _ => fail("encode_qualified should return Simple")
    }
  }
}

///|
test "parse_agents with cross-package param types" {
  let content =
    #|///| An agent using cross-package types
    #|#derive.agent
    #|pub(all) struct OrderAgent {
    #|  state : @types.State
    #|}
    #|
    #|pub fn OrderAgent::new(config : @types.Config) -> OrderAgent {
    #|  { state: @types.State::default() }
    #|}
    #|
    #|///| Processes an order
    #|pub fn OrderAgent::process(self : Self, order : @types.Order) -> @types.Result {
    #|  @types.Result::ok()
    #|}
  let agents = parse_agents([("order.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].constructor_params.length(), content="1")
  debug_inspect(
    agents[0].constructor_params[0].1,
    content="Simple(\"@types.Config\")",
  )
  debug_inspect(agents[0].methods.length(), content="1")
  debug_inspect(
    agents[0].methods[0].params[0].1,
    content="Simple(\"@types.Order\")",
  )
  debug_inspect(
    agents[0].methods[0].return_type,
    content="Some(Simple(\"@types.Result\"))",
  )
}

///|
test "parse_agents with type alias in params" {
  let content =
    #|///| Agent using type aliases
    #|#derive.agent
    #|pub(all) struct AliasAgent {
    #|  id : UserId
    #|}
    #|
    #|pub fn AliasAgent::new(id : UserId) -> AliasAgent {
    #|  { id }
    #|}
    #|
    #|///| Looks up a user
    #|pub fn AliasAgent::lookup(self : Self, name : UserName) -> UserId {
    #|  self.id
    #|}
  let agents = parse_agents([("alias.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].constructor_params[0].1, content="Simple(\"UserId\")")
  debug_inspect(
    agents[0].methods[0].params[0].1,
    content="Simple(\"UserName\")",
  )
  debug_inspect(
    agents[0].methods[0].return_type,
    content="Some(Simple(\"UserId\"))",
  )
}

///|
test "parse_agents with cross-package type in compound positions" {
  let content =
    #|///| Agent with nested cross-package types
    #|#derive.agent
    #|pub(all) struct NestedAgent {
    #|  items : Array[@types.Item]
    #|}
    #|
    #|pub fn NestedAgent::new() -> NestedAgent {
    #|  { items: [] }
    #|}
    #|
    #|///| Gets optional info
    #|pub fn NestedAgent::get_info(self : Self) -> @types.Info? {
    #|  None
    #|}
    #|
    #|///| Returns a result with cross-package types
    #|pub fn NestedAgent::try_fetch(self : Self) -> Result[@types.Data, @types.Error] {
    #|  Err(@types.Error::new())
    #|}
  let agents = parse_agents([("nested.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(
    agents[0].methods[0].return_type,
    content="Some(Optional(Simple(\"@types.Info\")))",
  )
  debug_inspect(
    agents[0].methods[1].return_type,
    content="Some(ResultType(Simple(\"@types.Data\"), Simple(\"@types.Error\")))",
  )
}

///|
test "param_type_to_type_string for various types" {
  debug_inspect(
    param_type_to_type_string(Simple("String")),
    content=(
      #|"String"
    ),
  )
  debug_inspect(
    param_type_to_type_string(Simple("UInt64")),
    content=(
      #|"UInt64"
    ),
  )
  debug_inspect(
    param_type_to_type_string(Optional(Simple("String"))),
    content=(
      #|"String?"
    ),
  )
  debug_inspect(
    param_type_to_type_string(List(Simple("Int"))),
    content=(
      #|"Array[Int]"
    ),
  )
  debug_inspect(
    param_type_to_type_string(ResultType(Simple("String"), Simple("Int"))),
    content=(
      #|"Result[String, Int]"
    ),
  )
  debug_inspect(
    param_type_to_type_string(Optional(List(Simple("String")))),
    content=(
      #|"Array[String]?"
    ),
  )
}

///|
test "generate_agent_registration with cross-package types" {
  let agents : Array[AgentInfo] = [
    {
      name: "OrderAgent",
      description: "An order agent",
      mode: Durable,
      serial: false,
      constructor_params: [("config", Simple("@types.Config"))],
      constructor_description: "Creates an order agent",
      constructor_prompt_hint: None,
      methods: [
        {
          name: "process",
          description: "Processes an order",
          prompt_hint: None,
          params: [("order", Simple("@types.Order"))],
          return_type: Some(Simple("@types.Result")),
          http_endpoint: None,
          read_only: None,
        },
      ],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let orderAgent_type_def :@common.AgentType = {\n    type_name: \"OrderAgent\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"An order agent\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates an order agent\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters(\n        [\n          {\n            name: \"config\",\n            source: @common.FieldSource::UserSupplied,\n            schema: @schema.append_wire_type_with(\n              schema_encoder,\n              (@schema.TypeTag::{  } : @schema.TypeTag[@types.Config]),\n            ),\n            metadata: @schema.empty_wire_metadata(),\n          },\n        ],\n      ),\n    },\n    methods: [\n      {\n        name: \"process\",\n        description: \"Processes an order\",\n        http_endpoint: [],\n        prompt_hint: None,\n        input_schema: @common.InputSchema::Parameters(\n          [\n            {\n              name: \"order\",\n              source: @common.FieldSource::UserSupplied,\n              schema: @schema.append_wire_type_with(\n                schema_encoder,\n                (@schema.TypeTag::{  } : @schema.TypeTag[@types.Order]),\n              ),\n              metadata: @schema.empty_wire_metadata(),\n            },\n          ],\n        ),\n        output_schema: @common.OutputSchema::Single(\n          @schema.append_wire_type_with(\n            schema_encoder,\n            (@schema.TypeTag::{  } : @schema.TypeTag[@types.Result]),\n          ),\n        ),\n        read_only: None,\n      },\n    ],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"OrderAgent\",\n      agent_type: orderAgent_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 1, \"OrderAgent::new\")\n          defer params.abort()\n          let config :@types.Config = \n            @agents.decode_wire_param(params, 0, \"OrderAgent::new\")\n          params.finish()\n          let agent = OrderAgent::new(config)\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for OrderAgent with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      \"process\" => {\n        let params = @agents.decode_wire_input(input, 1, \"OrderAgent.process\")\n        defer params.abort()\n        let order :@types.Order = \n          @agents.decode_wire_param(params, 0, \"OrderAgent.process\")\n        params.finish()\n        let result = self.process(order)\n        Ok(Some(@agents.encode_wire_output(result)))\n      }\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "param_type_to_type_string for cross-package types" {
  debug_inspect(
    param_type_to_type_string(Simple("@types.Config")),
    content=(
      #|"@types.Config"
    ),
  )
  debug_inspect(
    param_type_to_type_string(Optional(Simple("@types.Info"))),
    content=(
      #|"@types.Info?"
    ),
  )
  debug_inspect(
    param_type_to_type_string(List(Simple("@types.Item"))),
    content=(
      #|"Array[@types.Item]"
    ),
  )
  debug_inspect(
    param_type_to_type_string(
      ResultType(Simple("@types.Data"), Simple("@types.Error")),
    ),
    content=(
      #|"Result[@types.Data, @types.Error]"
    ),
  )
}

///|
test "param_type_to_type_string for tuples" {
  debug_inspect(
    param_type_to_type_string(Tuple([Simple("String"), Simple("Int")])),
    content=(
      #|"(String, Int)"
    ),
  )
  debug_inspect(
    param_type_to_type_string(
      Tuple([Simple("String"), Simple("Int"), Simple("Bool")]),
    ),
    content=(
      #|"(String, Int, Bool)"
    ),
  )
}

///|
test "parse_agents with tuple return type" {
  let content =
    #|///| Agent with tuples
    #|#derive.agent
    #|pub(all) struct TupleAgent {
    #|  mut x : Int
    #|}
    #|
    #|pub fn TupleAgent::new() -> TupleAgent {
    #|  { x: 0 }
    #|}
    #|
    #|///| Returns a pair
    #|pub fn TupleAgent::get_pair(self : Self) -> (String, Int) {
    #|  ("hello", self.x)
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].methods.length(), content="1")
  debug_inspect(
    agents[0].methods[0].name,
    content=(
      #|"get_pair"
    ),
  )
  debug_inspect(
    agents[0].methods[0].return_type,
    content=(
      #|Some(([Simple("String"), Simple("Int")]))
    ),
  )
}

///|
test "parse_agents defaults to durable mode" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|}
    #|
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents[0].mode, content="Durable")
}

///|
test "parse_agents with explicit durable mode" {
  let content =
    #|///| A counter agent
    #|#derive.agent("durable")
    #|pub(all) struct Counter {
    #|  name : String
    #|}
    #|
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents[0].mode, content="Durable")
}

///|
test "parse_agents with ephemeral mode" {
  let content =
    #|///| An ephemeral agent
    #|#derive.agent("ephemeral")
    #|pub(all) struct EphemeralAgent {
    #|  name : String
    #|}
    #|
    #|pub fn EphemeralAgent::new(name : String) -> EphemeralAgent {
    #|  { name }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].mode, content="Ephemeral")
}

///|
test "generate_agent_registration with ephemeral mode" {
  let agents : Array[AgentInfo] = [
    {
      name: "Worker",
      description: "An ephemeral worker",
      mode: Ephemeral,
      serial: false,
      constructor_params: [],
      constructor_description: "Creates a worker",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let worker_type_def :@common.AgentType = {\n    type_name: \"Worker\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"An ephemeral worker\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a worker\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters([]),\n    },\n    methods: [],\n    dependencies: [],\n    mode: @common.AgentMode::EPHEMERAL,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Disabled,\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Worker\",\n      agent_type: worker_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 0, \"Worker::new\")\n          defer params.abort()\n          params.finish()\n          let agent = Worker::new()\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Worker with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "parse_agent_with_multimodal_return" {
  let source =
    #|///| Echo agent
    #|#derive.agent
    #|pub(all) struct EchoAgent {
    #|  value : String
    #|}
    #|
    #|pub fn EchoAgent::new() -> EchoAgent {
    #|  { value: "" }
    #|}
    #|
    #|///| Echo multimodal
    #|pub fn EchoAgent::echo(self : Self, input : Multimodal[TextOrBinary]) -> Multimodal[TextOrBinary] {
    #|  input
    #|}
  let result = parse_agents([("test.mbt", source)])
  let m = result[0].methods[0]
  debug_inspect(
    m.params,
    content=(
      #|[("input", Parameterized("Multimodal", [Simple("TextOrBinary")]))]
    ),
  )
  debug_inspect(
    m.return_type,
    content=(
      #|Some(Parameterized("Multimodal", [Simple("TextOrBinary")]))
    ),
  )
}

///|
test "parse_agent recognizes @multimodal.Multimodal as MultimodalType" {
  let source =
    #|///| Vision agent
    #|#derive.agent
    #|pub(all) struct VisionAgent {
    #|  value : String
    #|}
    #|
    #|pub fn VisionAgent::new() -> VisionAgent {
    #|  { value: "" }
    #|}
    #|
    #|///| Analyze
    #|pub fn VisionAgent::analyze(self : Self, input : @multimodal.Multimodal[TextOrImage]) -> String {
    #|  ""
    #|}
  let result = parse_agents([("test.mbt", source)])
  let m = result[0].methods[0]
  debug_inspect(
    m.params,
    content=(
      #|[("input", MultimodalType(Simple("TextOrImage")))]
    ),
  )
}

///|
test "parse_agent allows multimodal mixed with a regular parameter" {
  // The new model drops the old "multimodal must be the only param" rule
  // (Rust/TS iterate all params with no such restriction).
  let source =
    #|///| Vision agent
    #|#derive.agent
    #|pub(all) struct VisionAgent {
    #|  value : String
    #|}
    #|
    #|pub fn VisionAgent::new() -> VisionAgent {
    #|  { value: "" }
    #|}
    #|
    #|///| Describe with a prefix
    #|pub fn VisionAgent::describe(self : Self, prefix : String, input : @multimodal.Multimodal[TextOrImage]) -> String {
    #|  ""
    #|}
  // parse_agents raises AgentParseError if mixed multimodal params were
  // rejected; calling it directly makes the test fail in that case.
  let agents = parse_agents([("test.mbt", source)])
  debug_inspect(
    agents[0].methods[0].params,
    content=(
      #|[
      #|  ("prefix", Simple("String")),
      #|  ("input", MultimodalType(Simple("TextOrImage"))),
      #|]
    ),
  )
}

///|
test "parse_agent rejects multimodal nested inside a container" {
  let source =
    #|///| Vision agent
    #|#derive.agent
    #|pub(all) struct VisionAgent {
    #|  value : String
    #|}
    #|
    #|pub fn VisionAgent::new() -> VisionAgent {
    #|  { value: "" }
    #|}
    #|
    #|///| Bad: multimodal inside Array
    #|pub fn VisionAgent::analyze(self : Self, input : Array[@multimodal.Multimodal[TextOrImage]]) -> String {
    #|  ""
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("test.mbt", source)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Multimodal cannot be nested inside Array for parameter 'input'; it must be a direct parameter or return type"))
    ),
  )
}

///|
test "parse_agents detects Snapshottable impl" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new() -> Counter {
    #|  { value: 0 }
    #|}
    #|
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) {
    #|  b""
    #|}
    #|
    #|pub fn Counter::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[Counter, String] {
    #|  Ok({ value: 42 })
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].has_snapshottable, content="true")
}

///|
test "parse_agents rejects snapshot saver without static loader" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new() -> Counter {
    #|  { value: 0 }
    #|}
    #|
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) {
    #|  b""
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("counter.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Agent 'Counter' must define both an @agents.Snapshottable save_snapshot implementation and a static load_snapshot factory"))
    ),
  )
}

///|
test "parse_agents rejects mutating snapshot loader signature" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new() -> Counter {
    #|  { value: 0 }
    #|}
    #|
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) {
    #|  b""
    #|}
    #|
    #|pub fn Counter::load_snapshot(self : Self, _bytes : Bytes) -> Result[Unit, String] {
    #|  Ok(())
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("counter.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Snapshot loader must have signature 'Counter::load_snapshot(Bytes, @agents.SnapshotRestoreContext) -> Result[Counter, String]'"))
    ),
  )
}

///|
test "parse_agents rejects async snapshot loader" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter { value : UInt64 }
    #|pub fn Counter::new() -> Counter { { value: 0 } }
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) { b"" }
    #|pub async fn Counter::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[Counter, String] {
    #|  Ok({ value: 42 })
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("counter.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Snapshot loader must have signature 'Counter::load_snapshot(Bytes, @agents.SnapshotRestoreContext) -> Result[Counter, String]'"))
    ),
  )
}

///|
test "parse_agents rejects labelled snapshot loader parameters" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter { value : UInt64 }
    #|pub fn Counter::new() -> Counter { { value: 0 } }
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) { b"" }
    #|pub fn Counter::load_snapshot(bytes~ : Bytes, context~ : @agents.SnapshotRestoreContext) -> Result[Counter, String] {
    #|  Ok({ value: 42 })
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("counter.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Snapshot loader must have signature 'Counter::load_snapshot(Bytes, @agents.SnapshotRestoreContext) -> Result[Counter, String]'"))
    ),
  )
}

///|
test "parse_agents rejects raising snapshot loader" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter { value : UInt64 }
    #|pub fn Counter::new() -> Counter { { value: 0 } }
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) { b"" }
    #|pub fn Counter::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[Counter, String] raise {
    #|  Ok({ value: 42 })
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("counter.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Snapshot loader must have signature 'Counter::load_snapshot(Bytes, @agents.SnapshotRestoreContext) -> Result[Counter, String]'"))
    ),
  )
}

///|
test "parse_agents rejects snapshot loader with extra Result type argument" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter { value : UInt64 }
    #|pub fn Counter::new() -> Counter { { value: 0 } }
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) { b"" }
    #|pub fn Counter::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[Counter, String, Int] {
    #|  Ok({ value: 42 })
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("counter.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Result type requires exactly two type parameters"))
    ),
  )
}

///|
test "parse_agents detects no Snapshottable when not implemented" {
  let content =
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new() -> Counter {
    #|  { value: 0 }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].has_snapshottable, content="false")
}

///|
test "parse_agents detects Snapshottable across files regardless of order" {
  // Snapshottable impl in first file, agent struct in second file
  let impl_file =
    #|impl @agents.Snapshottable for Counter with save_snapshot(self) {
    #|  b""
    #|}
    #|
    #|pub fn Counter::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[Self, String] {
    #|  Ok({ value: 42 })
    #|}
  let agent_file =
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  mut value : UInt64
    #|}
    #|
    #|pub fn Counter::new() -> Counter {
    #|  { value: 0 }
    #|}
  let agents = parse_agents([
    ("snapshottable.mbt", impl_file),
    ("counter.mbt", agent_file),
  ])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].has_snapshottable, content="true")
}

///|
test "parse_agents with snapshotting disabled" {
  let content =
    #|#derive.agent(snapshotting="disabled")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|}
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].snapshotting, content="Disabled")
}

///|
test "parse_agents passes a declared snapshot kind to the agent type" {
  let content =
    #|#derive.agent(snapshotting="every_n(4)", snapshot_kind="runtime-image")
    #|pub(all) struct ImageAgent { value : Int }
    #|pub fn ImageAgent::new() -> ImageAgent { { value: 0 } }
    #|
    #|#derive.agent(snapshot_kind="application", snapshotting="default")
    #|pub(all) struct AppAgent { value : Int } derive(ToJson, FromJson)
    #|pub fn AppAgent::new() -> AppAgent { { value: 0 } }
    #|
    #|#derive.agent(snapshotting="default")
    #|pub(all) struct UnsetAgent { value : Int } derive(ToJson, FromJson)
    #|pub fn UnsetAgent::new() -> UnsetAgent { { value: 0 } }
    #|
    #|#derive.agent(snapshotting="default", snapshot_kind="runtime-image")
    #|pub(all) struct HooksImageAgent { value : Int }
    #|pub fn HooksImageAgent::new() -> HooksImageAgent { { value: 0 } }
    #|impl @agents.Snapshottable for HooksImageAgent with save_snapshot(self) {
    #|  b""
    #|}
    #|pub fn HooksImageAgent::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[HooksImageAgent, String] {
    #|  Ok({ value: 0 })
    #|}
  let agents = parse_agents([("agents.mbt", content)])
  let by_name = name => {
    agents.search_by(a => a.name == name).map(i => agents[i]).unwrap()
  }
  // The runtime image agent derives nothing and defines no snapshot hooks.
  debug_inspect(
    by_name("ImageAgent").snapshot_kind,
    content="Some(RuntimeImage)",
  )
  debug_inspect(by_name("AppAgent").snapshot_kind, content="Some(Application)")
  // Derived ToJson/FromJson state is not a custom hook, so it takes runtime images.
  debug_inspect(
    by_name("UnsetAgent").snapshot_kind,
    content="Some(RuntimeImage)",
  )
  let image = @formatter.impls_to_string(
    generate_agent_registration([by_name("ImageAgent")]),
  )
  assert_true(image.contains("kind: Some(@common.SnapshotKind::RUNTIME_IMAGE)"))
  let app = @formatter.impls_to_string(
    generate_agent_registration([by_name("AppAgent")]),
  )
  assert_true(app.contains("kind: Some(@common.SnapshotKind::APPLICATION)"))
  let unset = @formatter.impls_to_string(
    generate_agent_registration([by_name("UnsetAgent")]),
  )
  assert_true(unset.contains("kind: Some(@common.SnapshotKind::RUNTIME_IMAGE)"))
  // The kind chooses only what periodic snapshots hold: a runtime image agent with JSON
  // derives or Snapshottable hooks still saves and loads for manual snapshot-based updates.
  assert_true(unset.contains("snapshot_format: Some(@agents.SnapshotFormat::Json)"))
  assert_true(unset.contains("load_snapshot: Some("))
  let hooks = @formatter.impls_to_string(
    generate_agent_registration([by_name("HooksImageAgent")]),
  )
  assert_true(hooks.contains("kind: Some(@common.SnapshotKind::RUNTIME_IMAGE)"))
  assert_true(hooks.contains("HooksImageAgent::load_snapshot(bytes, context)"))
  assert_true(hooks.contains("snapshot_format: Some(@agents.SnapshotFormat::Binary)"))
  // An agent without either has nothing to save.
  assert_true(image.contains("load_snapshot: None"))
}

///|
test "parse_agents rejects a snapshot kind without a trigger, with an unknown value or with a non-string value" {
  for
    case in [
      (
        "snapshot_kind=\"runtime-image\"", "Agent 'Counter' declares snapshot_kind, which needs enabled snapshotting; declare a snapshotting trigger too",
      ),
      (
        "snapshotting=\"disabled\", snapshot_kind=\"application\"", "Agent 'Counter' declares snapshot_kind, which needs enabled snapshotting; declare a snapshotting trigger too",
      ),
      (
        "snapshotting=\"default\", snapshot_kind=\"runtime_image\"", "Unknown snapshot_kind value 'runtime_image'. Expected: application or runtime-image",
      ),
      (
        "snapshotting=\"default\", snapshot_kind=runtime_image", "snapshot_kind must be a string: \"application\" or \"runtime-image\"",
      ),
    ] {
    let (props, expected) = case
    let content =
      $|#derive.agent(\{props})
      $|pub(all) struct Counter { value : Int } derive(ToJson, FromJson)
      $|pub fn Counter::new() -> Counter { { value: 0 } }
    try parse_agents([("counter.mbt", content)]) catch {
      AgentParseError(message) => assert_eq(message, expected)
    } noraise {
      _ => fail("expected \{props} to fail")
    }
  }
}

///|
test "parse_agents rejects application snapshots without restoration support" {
  for policy in ["default", "periodic(100)", "every_n(5)"] {
    for derives in ["", " derive(ToJson)", " derive(FromJson)"] {
      let content =
        $|#derive.agent(snapshotting="\{policy}", snapshot_kind="application")
        $|pub(all) struct Counter { value : Int }\{derives}
        $|pub fn Counter::new() -> Counter { { value: 0 } }
      try parse_agents([("counter.mbt", content)]) catch {
        AgentParseError(message) =>
          assert_eq(
            message, "Agent 'Counter' has enabled snapshotting but must derive both ToJson and FromJson or define both an @agents.Snapshottable save_snapshot implementation and a static load_snapshot factory",
          )
      } noraise {
        _ =>
          fail(
            "expected enabled snapshotting without restoration support to fail",
          )
      }
    }
  }
}

///|
test "parse_agents takes runtime images for enabled snapshotting without restoration support" {
  for derives in ["", " derive(ToJson)"] {
    let content =
      $|#derive.agent(snapshotting="every_n(5)")
      $|pub(all) struct Counter { value : Int }\{derives}
      $|pub fn Counter::new() -> Counter { { value: 0 } }
    let agents = parse_agents([("counter.mbt", content)])
    debug_inspect(agents[0].snapshot_kind, content="Some(RuntimeImage)")
  }
}

///|
test "parse_agents accepts enabled snapshotting with custom saver and loader" {
  for policy in ["default", "periodic(100)", "every_n(5)"] {
    let content =
      $|#derive.agent(snapshotting="\{policy}")
      $|pub(all) struct Counter { value : Int }
      $|pub fn Counter::new() -> Counter { { value: 0 } }
      $|impl @agents.Snapshottable for Counter with save_snapshot(self) { b"" }
      $|pub fn Counter::load_snapshot(_bytes : Bytes, _context : @agents.SnapshotRestoreContext) -> Result[Counter, String] {
      $|  Ok({ value: 42 })
      $|}
    let agents = parse_agents([("counter.mbt", content)])
    assert_true(agents[0].has_snapshottable)
    assert_false(agents[0].has_json_derives)
    // A Snapshottable implementation is custom code: application snapshots.
    debug_inspect(agents[0].snapshot_kind, content="Some(Application)")
    let output = @formatter.impls_to_string(generate_agent_registration(agents))
    assert_true(output.contains("load_snapshot: Some"))
  }
}

///|
test "parse_agents with snapshotting default" {
  let content =
    #|#derive.agent(snapshotting="default")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].snapshotting, content="Default")
}

///|
test "parse_agents with snapshotting periodic" {
  let content =
    #|#derive.agent(snapshotting="periodic(100)")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].snapshotting, content="Periodic(100)")
}

///|
test "parse_agents with snapshotting every_n" {
  let content =
    #|#derive.agent(snapshotting="every_n(5)")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].snapshotting, content="EveryNInvocation(5)")
}

///|
test "parse_agents rejects ephemeral with snapshotting" {
  let content =
    #|#derive.agent("ephemeral", snapshotting="periodic(50)")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_agents([("agent.mbt", content)])
  })
  match result {
    Err(AgentParseError(msg)) =>
      assert_eq(
        msg, "Agent 'MyAgent' is ephemeral and declares snapshotting, but ephemeral agents take no snapshots. Remove the snapshotting option or make the agent durable.",
      )
    Ok(_) => abort("Expected parse_agents to fail on ephemeral + snapshotting")
  }
}

///|
test "parse_agents accepts ephemeral with disabled snapshotting" {
  let content =
    #|#derive.agent("ephemeral", snapshotting="disabled")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|}
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].mode, content="Ephemeral")
  debug_inspect(agents[0].snapshotting, content="Disabled")
}

///|
test "parse_agents with snapshotting periodic human-readable" {
  let content =
    #|#derive.agent(snapshotting="periodic(10 minutes)")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].snapshotting, content="Periodic(600)")
}

///|
test "parse_agents with snapshotting periodic compound duration" {
  let content =
    #|#derive.agent(snapshotting="periodic(1 hour 30 minutes)")
    #|pub(all) struct MyAgent {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|
    #|pub fn MyAgent::new() -> MyAgent {
    #|  { value: "" }
    #|}
  let agents = parse_agents([("agent.mbt", content)])
  debug_inspect(agents[0].snapshotting, content="Periodic(5400)")
}

///|
test "periodic snapshot metadata uses nanoseconds and rejects overflow" {
  for
    (duration, nanos) in [
      ("100", "100000000000"),
      ("10 minutes", "600000000000"),
      ("1 hour 30 minutes", "5400000000000"),
      ("18446744073", "18446744073000000000"),
    ] {
    let source =
      $|#derive.agent(snapshotting="periodic(\{duration})")
      $|pub(all) struct Worker {
      $|  value : String
      $|} derive(ToJson, FromJson)
      $|fn Worker::new() -> Worker { { value: "" } }
    let agents = parse_agents([("worker.mbt", source)])
    let output = @formatter.impls_to_string(generate_agent_registration(agents))
    assert_true(output.contains("Periodic(\{nanos}UL)"))
  }
  for
    duration in [
      "18446744074", "18446744073709551617", "18446744073709551615 minutes", "18446744073709551615 seconds 1 second",
    ] {
    let source =
      $|#derive.agent(snapshotting="periodic(\{duration})")
      $|pub(all) struct Worker {
      $|  value : String
      $|} derive(ToJson, FromJson)
      $|fn Worker::new() -> Worker { { value: "" } }
    try parse_agents([("worker.mbt", source)]) catch {
      AgentParseError(_) => ()
    } noraise {
      _ => fail("expected overflowing periodic duration to fail: \{duration}")
    }
  }
  let source =
    #|#derive.actor
    #|pub(all) struct Worker {
    #|  value : String
    #|} derive(ToJson, FromJson)
    #|fn Worker::new() -> Worker { { value: "" } }
  let actor = parse_agents([("worker.mbt", source)])[0]
  let largest = { ..actor, snapshotting: Periodic(18446744073UL), }
  let output = @formatter.impls_to_string(
    generate_actor_registration([largest]),
  )
  assert_true(output.contains("Periodic(18446744073000000000UL)"))
  let overflowing = { ..actor, snapshotting: Periodic(18446744074UL), }
  try generate_actor_registration([overflowing]) catch {
    AgentParseError(_) => ()
  } noraise {
    _ => fail("expected programmatic periodic overflow to fail")
  }
}

///|
test "generate_agent_registration with snapshotting periodic" {
  let agents : Array[AgentInfo] = [
    {
      name: "Worker",
      description: "A worker",
      mode: Durable,
      serial: false,
      snapshotting: Periodic(100),
      snapshot_kind: None,
      constructor_params: [],
      constructor_description: "Creates a worker",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let worker_type_def :@common.AgentType = {\n    type_name: \"Worker\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A worker\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a worker\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters([]),\n    },\n    methods: [],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Enabled(\n      {\n        trigger: @common.SnapshottingConfig::Periodic(100000000000UL),\n        kind: None,\n      },\n    ),\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Worker\",\n      agent_type: worker_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 0, \"Worker::new\")\n          defer params.abort()\n          params.finish()\n          let agent = Worker::new()\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Worker with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"

    ),
  )
}

///|
test "generate_agent_registration with snapshotting default" {
  let agents : Array[AgentInfo] = [
    {
      name: "Worker",
      description: "A worker",
      mode: Durable,
      serial: false,
      snapshotting: Default,
      snapshot_kind: None,
      constructor_params: [],
      constructor_description: "Creates a worker",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let worker_type_def :@common.AgentType = {\n    type_name: \"Worker\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A worker\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a worker\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters([]),\n    },\n    methods: [],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Enabled(\n      { trigger: @common.SnapshottingConfig::Default, kind: None }\n    ),\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Worker\",\n      agent_type: worker_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 0, \"Worker::new\")\n          defer params.abort()\n          params.finish()\n          let agent = Worker::new()\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Worker with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "generate_agent_registration with snapshotting every_n" {
  let agents : Array[AgentInfo] = [
    {
      name: "Worker",
      description: "A worker",
      mode: Durable,
      serial: false,
      snapshotting: EveryNInvocation(5),
      snapshot_kind: None,
      constructor_params: [],
      constructor_description: "Creates a worker",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      fields: [],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(
    output,
    content=(
      #|"///|\n///\nfn init {\n  let schema_encoder = @schema.WireTypeEncoder::new()\n  let schema_root = schema_encoder.push(@types.RecordType([]))\n  let worker_type_def :@common.AgentType = {\n    type_name: \"Worker\",\n    kind: @common.AgentTypeKind::REGULAR,\n    description: \"A worker\",\n    source_language: \"moonbit\",\n    constructor_: {\n      name: Some(\"new\"),\n      description: \"Creates a worker\",\n      prompt_hint: None,\n      input_schema: @common.InputSchema::Parameters([]),\n    },\n    methods: [],\n    dependencies: [],\n    mode: @common.AgentMode::DURABLE,\n    serial: false,\n    http_mount: None,\n    snapshotting: @common.Snapshotting::Enabled(\n      { trigger: @common.SnapshottingConfig::EveryNInvocation(5U), kind: None }\n    ),\n    config: [],\n    a2a: None,\n    schema: {\n      type_nodes: schema_encoder.nodes,\n      defs: schema_encoder.defs,\n      root: schema_root,\n    },\n  }\n  @agents.register_agent(\n    {\n      name: \"Worker\",\n      agent_type: worker_type_def,\n      construct: async fn(input, context) {\n        let _ = context\n        try {\n          let params = @agents.decode_wire_input(input, 0, \"Worker::new\")\n          defer params.abort()\n          params.finish()\n          let agent = Worker::new()\n          let constructed = @agents.ConstructedAgent::{\n            raw: agent,\n            snapshottable: None,\n            snapshot_format: None,\n            multipart_snapshottable: None,\n          }\n          Ok(constructed)\n        } catch {\n          @types.AgentError::InvalidInput(value) => \n            Err(@types.AgentError::InvalidInput(value))\n          @types.AgentError::InvalidMethod(value) => \n            Err(@types.AgentError::InvalidMethod(value))\n          @types.AgentError::InvalidType(value) => \n            Err(@types.AgentError::InvalidType(value))\n          @types.AgentError::InvalidAgentId(value) => \n            Err(@types.AgentError::InvalidAgentId(value))\n          @types.AgentError::CustomError(value) => \n            Err(@types.AgentError::CustomError(value))\n          @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n          e => raise  e\n        }\n      },\n      load_snapshot: None,\n    },\n  )\n}\n\n///|\n///\n#warnings(\"-partial_match\")\nimpl @agents.RawAgent for Worker with fn invoke(\n  self,\n  method_name,\n  input,\n  context,\n) {\n  let _ = context\n  try (\n    match method_name {\n      other => {\n        @agents.discard_wire_value(input)\n        Err(@types.AgentError::InvalidMethod(other))\n      }\n    }\n  ) catch {\n    @types.AgentError::InvalidInput(message) => \n      Err(@types.AgentError::InvalidInput(message))\n    @types.AgentError::InvalidMethod(method_name) => \n      Err(@types.AgentError::InvalidMethod(method_name))\n    @types.AgentError::InvalidType(message) => \n      Err(@types.AgentError::InvalidType(message))\n    @types.AgentError::InvalidAgentId(message) => \n      Err(@types.AgentError::InvalidAgentId(message))\n    @types.AgentError::CustomError(value) => \n      Err(@types.AgentError::CustomError(value))\n    @types.AgentError::Cancelled => Err(@types.AgentError::Cancelled)\n    e => raise  e\n  }\n}\n\n"
    ),
  )
}

///|
test "parse_duration_seconds plain number" {
  debug_inspect(parse_duration_seconds("100"), content="100")
}

///|
test "parse_duration_seconds seconds" {
  debug_inspect(parse_duration_seconds("30 seconds"), content="30")
  debug_inspect(parse_duration_seconds("1 second"), content="1")
  debug_inspect(parse_duration_seconds("5 secs"), content="5")
  debug_inspect(parse_duration_seconds("10 sec"), content="10")
  debug_inspect(parse_duration_seconds("2 s"), content="2")
}

///|
test "parse_duration_seconds minutes" {
  debug_inspect(parse_duration_seconds("10 minutes"), content="600")
  debug_inspect(parse_duration_seconds("1 minute"), content="60")
  debug_inspect(parse_duration_seconds("5 mins"), content="300")
  debug_inspect(parse_duration_seconds("3 min"), content="180")
  debug_inspect(parse_duration_seconds("2 m"), content="120")
}

///|
test "parse_duration_seconds hours" {
  debug_inspect(parse_duration_seconds("2 hours"), content="7200")
  debug_inspect(parse_duration_seconds("1 hour"), content="3600")
  debug_inspect(parse_duration_seconds("3 hrs"), content="10800")
  debug_inspect(parse_duration_seconds("1 hr"), content="3600")
  debug_inspect(parse_duration_seconds("1 h"), content="3600")
}

///|
test "parse_duration_seconds days" {
  debug_inspect(parse_duration_seconds("1 day"), content="86400")
  debug_inspect(parse_duration_seconds("2 days"), content="172800")
  debug_inspect(parse_duration_seconds("1 d"), content="86400")
}

///|
test "parse_agents detects derive(ToJson, FromJson)" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|} derive(ToJson, FromJson)
    #|
    #|///| Creates a new counter
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].has_json_derives, content="true")
  debug_inspect(agents[0].has_snapshottable, content="false")
}

///|
test "parse_agents detects derive(ToJson, @json.FromJson)" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|} derive(ToJson, @json.FromJson)
    #|
    #|///| Creates a new counter
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].has_json_derives, content="true")
}

///|
test "parse_agents no json derives without derive annotation" {
  let content =
    #|///| A counter agent
    #|#derive.agent
    #|pub(all) struct Counter {
    #|  name : String
    #|  mut value : UInt64
    #|}
    #|
    #|///| Creates a new counter
    #|pub fn Counter::new(name : String) -> Counter {
    #|  { name, value: 0 }
    #|}
  let agents = parse_agents([("counter.mbt", content)])
  debug_inspect(agents.length(), content="1")
  debug_inspect(agents[0].has_json_derives, content="false")
}

///|
test "generate_agent_registration restores complete JSON-deserialized agent" {
  let agents : Array[AgentInfo] = [
    {
      name: "Counter",
      description: "A counter agent",
      mode: Durable,
      serial: false,
      constructor_params: [("name", Simple("String"))],
      constructor_description: "Creates a new counter",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: true,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [("name", false), ("value", true)],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let impls = generate_agent_registration(agents)
  let output = @formatter.impls_to_string(impls)
  debug_inspect(output.contains("SnapshotCell"), content="false")
  debug_inspect(output.contains("Snapshottable for Counter"), content="true")
  debug_inspect(output.contains("load_snapshot: Some"), content="true")
  debug_inspect(output.contains("@json.from_json(json)"), content="true")
  debug_inspect(output.contains("SnapshotFormat::Json"), content="true")
  debug_inspect(output.contains("self.name ="), content="false")
  debug_inspect(output.contains("self.value ="), content="false")
  guard output.split_once("load_snapshot: Some") is Some((_, restoration)) else {
    fail("generated registration has no snapshot restoration factory")
  }
  debug_inspect(
    restoration.to_owned().contains("Counter::new"),
    content="false",
  )
}

///|
test "generate_agent_registration delegates custom loading to static factory" {
  let agents : Array[AgentInfo] = [
    {
      name: "Counter",
      description: "A counter agent",
      mode: Durable,
      serial: false,
      constructor_params: [("name", Simple("String"))],
      constructor_description: "Creates a new counter",
      constructor_prompt_hint: None,
      methods: [],
      has_init: false,
      has_snapshottable: true,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [("name", false), ("value", true)],
      http_mount: None,
      config_type: None,
      a2a: None,
    },
  ]
  let output = @formatter.impls_to_string(generate_agent_registration(agents))
  assert_true(output.contains("kind: @common.AgentTypeKind::REGULAR"))
  debug_inspect(
    output.contains("Counter::load_snapshot(bytes, context)"),
    content="true",
  )
  debug_inspect(output.contains("SnapshotFormat::Binary"), content="true")
  debug_inspect(output.contains("@json.from_json"), content="false")
  guard output.split_once("load_snapshot: Some") is Some((_, restoration)) else {
    fail("generated registration has no snapshot restoration factory")
  }
  debug_inspect(
    restoration.to_owned().contains("Counter::new"),
    content="false",
  )
}

///|
test "parse_duration_seconds compound" {
  debug_inspect(parse_duration_seconds("1 hour 30 minutes"), content="5400")
  debug_inspect(
    parse_duration_seconds("1 day 2 hours 30 minutes 15 seconds"),
    content="95415",
  )
  debug_inspect(parse_duration_seconds("2 hours 0 seconds"), content="7200")
}

///|
test "generate_agent_registration emits HTTP endpoint + mount metadata" {
  let agents : Array[AgentInfo] = [
    {
      name: "WeatherAgent",
      description: "A weather agent",
      mode: Durable,
      serial: false,
      constructor_params: [("city", Simple("String"))],
      constructor_description: "Creates a weather agent",
      constructor_prompt_hint: None,
      methods: [
        {
          name: "get_temperature",
          description: "Get current temperature",
          prompt_hint: None,
          params: [("unit", Simple("String"))],
          return_type: Some(Simple("Double")),
          http_endpoint: Some({
            http_method: Concrete("get"),
            path: "/current?unit={unit}",
            headers: [],
            auth: None,
            cors: [],
            durable_streams: None,
            mode: None,
          }),
          read_only: None,
        },
        {
          name: "set_temperature",
          description: "Set the temperature",
          prompt_hint: None,
          params: [
            ("temperature", Simple("Double")),
            ("source", Simple("String")),
          ],
          return_type: Some(Simple("String")),
          http_endpoint: Some({
            http_method: Concrete("post"),
            path: "/set",
            headers: [("X-Source", "source")],
            auth: None,
            cors: [],
            durable_streams: None,
            mode: None,
          }),
          read_only: None,
        },
      ],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: Some({
        path: "/api/{city}/weather",
        auth: Some(false),
        phantom: false,
        agent_id_binding: None,
        create_route: None,
        cors: ["https://app.acme.com"],
        webhook_suffix: None,
        router: false,
        static_bindings: [],
        filesystem_bindings: [],
        file_response_headers: [],
        openapi_provider_method: None,
      }),
      config_type: None,
      a2a: None,
    },
  ]
  let output = @formatter.impls_to_string(generate_agent_registration(agents))
  // GET endpoint with a query variable.
  assert_true(
    output.contains(
      "http_method: @common.HttpMethod::Method(@coreHttp.HttpMethod::Get)",
    ),
  )
  assert_true(
    strip_whitespace(output).contains(
      "path_suffix:[@common.PathSegment::Segment(@coreHttp.PathSegment::Literal(\"current\"),),]",
    ),
  )
  assert_true(
    output.contains(
      "query_vars: [{ query_param_name: \"unit\", variable_name: \"unit\" }]",
    ),
  )
  // POST endpoint with a header variable.
  assert_true(
    output.contains(
      "http_method: @common.HttpMethod::Method(@coreHttp.HttpMethod::Post)",
    ),
  )
  assert_true(
    output.contains("{ header_name: \"X-Source\", variable_name: \"source\" }"),
  )
  // Mount metadata: path prefix with a path variable, auth, and cors.
  // (the formatter appends a trailing comma to single-field record literals,
  // so match only up to the field value, not the closing brace)
  assert_true(
    strip_whitespace(output).contains(
      "@common.PathSegment::Segment(@coreHttp.PathSegment::PathVariable({variable_name:\"city\"",
    ),
  )
  assert_true(output.contains("auth_details: Some({ required: false"))
  assert_true(output.contains("phantom_agent: false"))
  assert_true(output.contains("agent_id_binding: None"))
  assert_true(output.contains("allowed_patterns: [\"https://app.acme.com\"]"))
  assert_true(output.contains("static_bindings: []"))
  assert_true(output.contains("filesystem_bindings: []"))
  assert_true(output.contains("openapi_provider_method: None"))
}

///|
test "generate_agent_registration emits remaining/system path vars, required auth, phantom mount and webhook suffix" {
  let agents : Array[AgentInfo] = [
    {
      name: "FileAgent",
      description: "A file agent",
      mode: Durable,
      serial: false,
      constructor_params: [],
      constructor_description: "Creates a file agent",
      constructor_prompt_hint: None,
      methods: [
        {
          name: "fetch",
          description: "Fetch a file",
          prompt_hint: None,
          params: [],
          return_type: Some(Simple("String")),
          http_endpoint: Some({
            http_method: Concrete("get"),
            path: "/files/{agent-type}/{agent-version}/{*rest}",
            headers: [],
            auth: Some(true),
            cors: [],
            durable_streams: None,
            mode: None,
          }),
          read_only: None,
        },
      ],
      has_init: false,
      has_snapshottable: false,
      has_multipart_snapshottable: false,
      has_json_derives: false,
      snapshotting: Disabled,
      snapshot_kind: None,
      fields: [],
      http_mount: Some({
        path: "/files",
        auth: Some(true),
        phantom: true,
        agent_id_binding: None,
        create_route: None,
        cors: [],
        webhook_suffix: Some("/events/{id}"),
        router: false,
        static_bindings: [],
        filesystem_bindings: [],
        file_response_headers: [],
        openapi_provider_method: None,
      }),
      config_type: None,
      a2a: None,
    },
  ]
  // The formatter wraps long array literals across multiple lines, so
  // normalize whitespace before matching structural fragments.
  let output = strip_whitespace(
    @formatter.impls_to_string(generate_agent_registration(agents)),
  )
  // System path variables.
  assert_true(
    output.contains(
      "@common.PathSegment::SystemVariable(@common.SystemVariable::AGENT_TYPE",
    ),
  )
  assert_true(
    output.contains(
      "@common.PathSegment::SystemVariable(@common.SystemVariable::AGENT_VERSION",
    ),
  )
  // Remaining-path variable ({*rest}).
  assert_true(
    output.contains(
      "@common.PathSegment::Segment(@coreHttp.PathSegment::RemainingPathVariable({variable_name:\"rest\"",
    ),
  )
  // Required auth on the endpoint.
  assert_true(output.contains("auth_details:Some({required:true"))
  // Phantom mount + webhook suffix path segments.
  assert_true(output.contains("phantom_agent:true"))
  assert_true(
    output.contains(
      "webhook_suffix:[@common.PathSegment::Segment(@coreHttp.PathSegment::Literal(\"events\")),@common.PathSegment::Segment(@coreHttp.PathSegment::PathVariable({variable_name:\"id\"",
    ),
  )
}

///|
test "durable stream all-options source emits route metadata" {
  let source =
    #|#derive.agent
    #|#derive.mount("/streams")
    #|struct Streams {}
    #|fn Streams::new() -> Streams { {} }
    #|#derive.endpoint(post="/events", mode="sse")
    #|#derive.durable_stream_slot(input="input", name="messages")
    #|#derive.durable_stream_slot(output="$result", name="results", content_type="application/vnd.golem.events")
    #|#derive.durable_streams(max_concurrent_readers_per_stream="8", max_append_requests_per_second_per_stream="25")
    #|pub fn Streams::events(self : Self, input : String) -> String { input }
  let agents = parse_agents([("streams.mbt", source)])
  let endpoint = agents[0].methods[0].http_endpoint.unwrap()
  debug_inspect(
    endpoint.durable_streams,
    content=(
      #|Some(
      #|  {
      #|    slots: [
      #|      { source: Input("input"), name: Some("messages"), content_type: None },
      #|      {
      #|        source: Output("$result"),
      #|        name: Some("results"),
      #|        content_type: Some("application/vnd.golem.events"),
      #|      },
      #|    ],
      #|    max_concurrent_readers_per_stream: Some(8),
      #|    max_append_requests_per_second_per_stream: Some(25),
      #|  },
      #|)
    ),
  )
  let emitted = @formatter.impls_to_string(generate_agent_registration(agents))
  let compact = strip_whitespace(emitted)
  assert_true(compact.contains(strip_whitespace("durable_streams: Some({")))
  assert_true(
    compact.contains(
      strip_whitespace(
        "source: @coreHttp.DurableStreamSlotSource::Input(\"input\")",
      ),
    ),
  )
  assert_true(
    compact.contains(
      strip_whitespace(
        "source: @coreHttp.DurableStreamSlotSource::Output(\"$result\")",
      ),
    ),
  )
  assert_true(
    compact.contains(
      strip_whitespace("max_append_requests_per_second_per_stream: Some(25)"),
    ),
  )
  assert_eq(endpoint.mode, Some("sse"))
  assert_true(compact.contains("mode:Some(@coreHttp.HttpRouteMode::SSE)"))
}

///|
test "durable stream slot strings support escaped quotes and commas" {
  let source =
    #|#derive.agent
    #|#derive.mount("/streams")
    #|struct Streams {}
    #|fn Streams::new() -> Streams { {} }
    #|#derive.endpoint(post="/events")
    #|#derive.durable_stream_slot(input="input", name="events\",archive")
    #|pub fn Streams::events(self : Self, input : String) -> Unit {}
  let route = parse_agents([("streams.mbt", source)])[0].methods[0].http_endpoint.unwrap().durable_streams.unwrap()
  assert_eq(route.slots[0].name, Some("events\",archive"))
}

///|
test "durable stream limits preserve u32 maximum and reject overflow" {
  let source =
    #|#derive.agent
    #|#derive.mount("/streams")
    #|struct Streams {}
    #|fn Streams::new() -> Streams { {} }
    #|#derive.endpoint(post="/events")
    #|#derive.durable_streams(max_append_requests_per_second_per_stream="4294967295")
    #|pub fn Streams::events(self : Self, input : String) -> Unit {}
  let route = parse_agents([("streams.mbt", source)])[0].methods[0].http_endpoint.unwrap().durable_streams.unwrap()
  assert_eq(route.max_append_requests_per_second_per_stream, Some(4294967295U))
  for
    value in [
      "4294967296", "4294967304", "18446744073709551616", "18446744073709551624",
    ] {
    let invalid = source.replace_all(old="4294967295", new=value)
    assert_true(
      capture_agent_parse_error(() => parse_agents([("streams.mbt", invalid)]))
      is Err(_),
    )
  }
}

///|
test "durable stream attributes require endpoint" {
  let source =
    #|#derive.agent
    #|struct Streams {}
    #|fn Streams::new() -> Streams { {} }
    #|#derive.durable_stream_slot(input="input", name="messages")
    #|pub fn Streams::events(self : Self, input : String) -> Unit {}
  debug_inspect(
    capture_agent_parse_error(() => parse_agents([("streams.mbt", source)])),
    content=(
      #|Err(AgentParseError("Durable stream attributes require exactly one #derive.endpoint"))
    ),
  )
}

///|
test "durable stream attributes reject conflicts, duplicates, and malformed properties" {
  let attributes = [
    "#derive.durable_stream_slot(input=\"input\", output=\"$result\")", "#derive.durable_streams()\n#derive.durable_streams()",
    "#derive.durable_stream_slot(input=\"input\", mystery=\"x\")", "#derive.durable_streams(allow_stream_delete=maybe)",
    "#derive.durable_streams(max_concurrent_readers_per_stream=\"-1\")", "#derive.durable_streams(max_concurrent_readers_per_stream=\"4294967296\")",
  ]
  for attribute in attributes {
    let source = "#derive.agent\nstruct Streams {}\nfn Streams::new() -> Streams { {} }\n#derive.endpoint(post=\"/events\")\n" +
      attribute +
      "\npub fn Streams::events(self : Self, input : String) -> Unit {}\n"
    assert_true(
      capture_agent_parse_error(() => parse_agents([("streams.mbt", source)]))
      is Err(_),
    )
  }
}

///|
test "agent ID annotations preserve exclusive selection and full create paths" {
  for item in [("path", "/c/{instance}", "Path"), ("query", "/c", "Query")] {
    let (source, path, variant) = item
    for create in ["", "#derive.mount_create(\"/new/{agent-type}\")"] {
      let text = "#derive.agent\n#derive.mount(\"\{path}\")\n#derive.mount_agent_id(\{source}=\"instance\")\n\{create}\n#derive.expose_files(\"/*\",\"/public/$1\")\nstruct Selected { customer: String }\nfn Selected::new(customer: String) -> Selected { { customer } }\n#derive.endpoint(get=\"/read\")\npub fn Selected::read(self: Self) -> String { self.customer }"
      let agents = parse_agents([("selected.mbt", text)])
      let binding = agents[0].http_mount.unwrap().agent_id_binding
      assert_eq(
        binding,
        if source == "path" {
          Some(Path("instance"))
        } else {
          Some(Query("instance"))
        },
      )
      let output = strip_whitespace(
        @formatter.impls_to_string(generate_agent_registration(agents)),
      )
      assert_true(
        output.contains(
          "agent_id_binding:Some(@common.AgentIdBinding::\{variant}({name:\"instance\",})",
        ),
        msg=output,
      )
      assert_true(
        output.contains(
          if create == "" {
            "create_route:None"
          } else {
            "create_route:Some([@common.PathSegment::Segment(@coreHttp.PathSegment::Literal(\"new\")),@common.PathSegment::SystemVariable(@common.SystemVariable::AGENT_TYPE,),],)"
          },
        ),
        msg=output,
      )
    }
  }
}

///|
test "agent ID bindings reject malformed declarations and invalid ownership" {
  for
    item in [
      ("#derive.mount_agent_id()", "/c", ""),
      ("#derive.mount_agent_id(query=\"\")", "/c", ""),
      ("#derive.mount_agent_id(path=\"instance\",query=\"instance\")", "/c", ""),
      ("#derive.mount_agent_id(query=\"instance\",optional=true)", "/c", ""),
      (
        "#derive.mount_agent_id(query=\"instance\")\n#derive.mount_agent_id(query=\"instance\")",
        "/c", "",
      ),
      ("#derive.mount_agent_id(path=\"instance\")", "/c", ""),
      ("#derive.mount_agent_id(path=\"instance\")", "/c/{instance}/{other}", ""),
      ("#derive.mount_agent_id(query=\"instance\")", "/c/{instance}", ""),
      ("#derive.mount_agent_id(query=\"instance\")", "/c", "\"ephemeral\""),
      (
        "#derive.mount_agent_id(query=\"instance\")\n#derive.mount_phantom(true)",
        "/c", "",
      ),
      ("#derive.mount_create(\"/new\")", "/c", ""),
      (
        "#derive.mount_agent_id(query=\"instance\")\n#derive.mount_create(\"/new/{key}\")",
        "/c", "",
      ),
      (
        "#derive.mount_agent_id(query=\"instance\")\n#derive.mount_create(\"/new/{*rest}\")",
        "/c", "",
      ),
      (
        "#derive.mount_agent_id(query=\"instance\")\n#derive.mount_create(\"/new?x={x}\")",
        "/c", "",
      ),
    ] {
    let (annotation, mount, mode) = item
    let text = "#derive.agent(\{mode})\n#derive.mount(\"\{mount}\")\n\{annotation}\nstruct Selected {}\nfn Selected::new() -> Selected { {} }\n#derive.endpoint(get=\"/read\")\npub fn Selected::read(self: Self) -> String { \"ok\" }"
    assert_true(
      capture_agent_parse_error(() => parse_agents([("selected.mbt", text)]))
      is Err(_),
      msg=text,
    )
  }
}

///|
test "query ID permits body inputs and reserves implicit query inputs" {
  for method in ["get", "head", "delete", "post", "put", "patch"] {
    let source = "#derive.agent\n#derive.mount(\"/c\")\n#derive.mount_agent_id(query=\"instance\")\nstruct Selected {}\nfn Selected::new(customer: String) -> Selected { {} }\n#derive.endpoint(\{method}=\"/read\")\npub fn Selected::read(self: Self, instance: String) -> String { instance }"
    let result = capture_agent_parse_error(() => {
      parse_agents([("selected.mbt", source)])
    })
    if ["get", "head", "delete"].contains(method) {
      assert_true(result is Err(_), msg=source)
    } else {
      assert_true(result is Ok(_), msg=source)
    }
  }
}

///|
test "query ID excludes native stream inputs but reserves explicit query wire names" {
  for method in ["get", "head", "delete"] {
    for stream in ["AgentStream[String]", "@schema.AgentStream[Byte]"] {
      let source = "#derive.agent\n#derive.mount(\"/c\")\n#derive.mount_agent_id(query=\"instance\")\nstruct Selected {}\nfn Selected::new(customer: String) -> Selected { {} }\n#derive.endpoint(\{method}=\"/read\")\npub fn Selected::read(self: Self, instance: \{stream}) -> Unit { () }"
      let agents = parse_agents([("selected.mbt", source)])
      @lib.validate_http_routes(agents)
      let explicit = source.replace(
        old="/read",
        new="/read?instance={instance}",
      )
      assert_true(
        capture_agent_parse_error(() => {
          parse_agents([("selected.mbt", explicit)])
        })
        is Err(_),
      )
    }
  }
}

///|
test "query ID rejects explicit query wire name conflicts for every method" {
  for method in ["get", "head", "delete", "post", "put", "patch"] {
    let source = "#derive.agent\n#derive.mount(\"/c\")\n#derive.mount_agent_id(query=\"instance\")\nstruct Selected {}\nfn Selected::new(customer: String) -> Selected { {} }\n#derive.endpoint(\{method}=\"/read?instance={value}\")\npub fn Selected::read(self: Self, value: String) -> String { value }"
    assert_true(
      capture_agent_parse_error(() => parse_agents([("selected.mbt", source)]))
      is Err(_),
      msg=source,
    )
  }
}

///|
test "query ID permits inputs explicitly bound to other sources" {
  for method in ["get", "head", "delete", "post", "put", "patch"] {
    for
      binding in [
        "#derive.endpoint(\{method}=\"/read/{instance}\")",
        "#derive.endpoint(\{method}=\"/read\")\n#derive.endpoint_header(\"X-Instance\",\"instance\")",
        "#derive.endpoint(\{method}=\"/read?other={instance}\")",
      ] {
      let source = "#derive.agent\n#derive.mount(\"/c\")\n#derive.mount_agent_id(query=\"instance\")\nstruct Selected {}\nfn Selected::new(customer: String) -> Selected { {} }\n\{binding}\npub fn Selected::read(self: Self, instance: String) -> String { instance }"
      assert_true(
        capture_agent_parse_error(() => parse_agents([("selected.mbt", source)]))
        is Ok(_),
        msg=source,
      )
    }
  }
}

///|
test "ID and create annotations require a mount and reject malformed create declarations" {
  for
    annotation in [
      "#derive.mount_agent_id(query=\"id\")", "#derive.mount_create(\"/new\")",
    ] {
    let source = "#derive.agent\n\{annotation}\nstruct Selected {}\nfn Selected::new() -> Selected { {} }"
    assert_true(
      capture_agent_parse_error(() => parse_agents([("selected.mbt", source)]))
      is Err(_),
    )
  }
  for
    create in [
      "#derive.mount_create()", "#derive.mount_create(true)", "#derive.mount_create(\"relative\")",
      "#derive.mount_create(\"/new\")\n#derive.mount_create(\"/other\")",
    ] {
    let source = "#derive.agent\n#derive.mount(\"/c\")\n#derive.mount_agent_id(query=\"id\")\n\{create}\nstruct Selected {}\nfn Selected::new() -> Selected { {} }"
    assert_true(
      capture_agent_parse_error(() => parse_agents([("selected.mbt", source)]))
      is Err(_),
      msg=source,
    )
  }
}

///|
/// Removes all ASCII whitespace from a string. Used in tests to match
/// structural fragments without depending on the formatter's line wrapping.
fn strip_whitespace(s : String) -> String {
  let sb = StringBuilder()
  for c in s {
    if c != ' ' && c != '\n' && c != '\t' && c != '\r' {
      sb.write_char(c)
    }
  }
  sb.to_string()
}

///|
/// A Principal, Caller or TokenProvenance is a live value: it is refused in a
/// method parameter, a return type and a constructor parameter.
test "parse_agents refuses live values in method and constructor signatures" {
  let agent =
    #|#derive.agent
    #|pub(all) struct Holder {
    #|  mut value : UInt64
    #|}
  let cases = [
    (
      agent +
      "\npub fn Holder::new() -> Holder { { value: 0 } }\npub fn Holder::act(self : Self, who : @common.Principal) -> Unit { () }\n",
      "Parameter 'who' of method 'act' of agent 'Holder'",
    ),
    (
      agent +
      "\npub fn Holder::new() -> Holder { { value: 0 } }\npub fn Holder::act(self : Self) -> @agents.Caller { abort(\"x\") }\n",
      "Return type of method 'act' of agent 'Holder'",
    ),
    (
      agent +
      "\npub fn Holder::new(who : TokenProvenance) -> Holder { { value: 0 } }\n",
      "Constructor parameter 'who' of agent 'Holder'",
    ),
    (
      agent +
      "\npub fn Holder::new() -> Holder { { value: 0 } }\npub fn Holder::act(self : Self, who : Array[@common.Principal]) -> Unit { () }\n",
      "Parameter 'who' of method 'act' of agent 'Holder'",
    ),
  ]
  for c in cases {
    let result = capture_agent_parse_error(fn() raise AgentParseError {
      parse_agents([("holder.mbt", c.0)]) |> ignore
    })
    match result {
      Err(AgentParseError(msg)) => {
        assert_true(msg.contains(c.1))
        assert_true(msg.contains(live_value_message))
      }
      Ok(_) => abort("expected a live value to be refused: " + c.1)
    }
  }
}

///|
fn a2a_agent_source(handler : String, params : String) -> String {
  a2a_agent_source_with(
    "#derive.a2a(handler=\"\{handler}\", accepts(\"text/plain\", \"application/json\"), skill(id=\"order-help\", name=\"Order help\", tags(\"orders\")), skill(id=\"refunds\", name=\"Refunds\", description=\"Handles refunds\", examples(\"refund order 7\")))",
    params,
  )
}

///|
fn a2a_agent_source_with(attribute : String, params : String) -> String {
  (
    $|#derive.agent
    $|\{attribute}
    $|pub(all) struct Desk {
    $|  value : String
    $|}
    $|
    $|pub fn Desk::new() -> Desk {
    $|  { value: "" }
    $|}
    $|
    $|pub fn Desk::on_message(self : Self, \{params}) -> @multimodal.Standard {
    $|  ignore(self)
    $|  @multimodal.Standard::new([])
    $|}
  )
}

///|
test "parse_agents reads #derive.a2a and emits it on the agent type" {
  let agents = parse_agents([
    (
      "desk.mbt",
      a2a_agent_source(
        "on_message", "message : @multimodal.Standard, ctx : @agents.InvocationContext",
      ),
    ),
  ])
  assert_eq(
    agents[0].a2a,
    Some({
      handler: "on_message",
      accepts: ["text/plain", "application/json"],
      produces: [],
      skills: [
        {
          id: "order-help",
          name: "Order help",
          description: None,
          tags: ["orders"],
          examples: [],
        },
        {
          id: "refunds",
          name: "Refunds",
          description: Some("Handles refunds"),
          tags: [],
          examples: ["refund order 7"],
        },
      ],
    }),
  )
  let output = @formatter.impls_to_string(generate_agent_registration(agents))
  assert_true(
    output.contains(
      "a2a: Some(\n      {\n        handler: \"on_message\",\n        accepts: [\"text/plain\", \"application/json\"],\n        produces: [],",
    ),
  )
  assert_true(output.contains("description: Some(\"Handles refunds\")"))
}

///|
test "parse_agents rejects an A2A handler that is not a method or has the wrong input" {
  let cases = [
    (
      a2a_agent_source("on_mesage", "message : @multimodal.Standard"),
      "Agent 'Desk' declares A2A handler 'on_mesage', but it has no method with that name",
    ),
    (
      a2a_agent_source(
        "on_message", "message : @multimodal.Standard, extra : String",
      ),
      "Agent 'Desk' A2A handler 'on_message' must take exactly one @multimodal.Standard parameter",
    ),
    (
      a2a_agent_source("on_message", "message : String"),
      "Agent 'Desk' A2A handler 'on_message' must take exactly one @multimodal.Standard parameter",
    ),
    (
      a2a_agent_source_with("#derive.a2a", "message : @multimodal.Standard"),
      "#derive.a2a is malformed; write #derive.a2a(handler=\"method\", ...)",
    ),
    (
      a2a_agent_source_with(
        "#derive.a2a(handler=\"on_message\" accepts(\"text/plain\"))", "message : @multimodal.Standard",
      ),
      "#derive.a2a is malformed; write #derive.a2a(handler=\"method\", ...)",
    ),
    (
      a2a_agent_source_with(
        "#derive.a2a(handler=\"on_message\", handler=\"other\")", "message : @multimodal.Standard",
      ),
      "#derive.a2a takes one handler=",
    ),
  ]
  for case in cases {
    let (source, expected) = case
    match
      capture_agent_parse_error(fn() raise AgentParseError {
        parse_agents([("desk.mbt", source)])
      }) {
      Err(AgentParseError(msg)) => assert_eq(msg, expected)
      Ok(_) => fail("expected an A2A handler error")
    }
  }
}
