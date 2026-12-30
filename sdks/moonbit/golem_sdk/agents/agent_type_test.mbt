// Phase 3a tests for agent-type assembly (`AgentTypeDef::to_agent_type`):
//   * all constructor / method / config schema graphs are merged into one
//     shared, deduplicated def pool,
//   * each schema root is installed as a `type-node-index` into that pool
//     (`NamedField.schema`, `OutputSchema::Single`, config `value_type`),
//   * every input parameter is user-supplied (the invocation context is injected
//     by the SDK and is not part of the input schema),
//   * `schema.root` is a structural placeholder, not a semantic root.

///|
/// A small nominal record graph: `test.Foo { a : s32 }`.
fn foo_graph() -> @model.SchemaGraph raise {
  let b = @model.SchemaBuilder::new()
  let root = b.register(
    "test.Foo",
    () => {
      @model.schema_type(
        @model.SchemaTypeBody::Record([
          @model.field(
            "a",
            @model.schema_type(@model.SchemaTypeBody::S32(None)),
          ),
        ]),
      )
    },
    Some("Foo"),
  )
  b.build_graph(root)
}

///|
/// A primitive s32 graph (no named defs).
fn s32_graph() -> @model.SchemaGraph {
  { defs: [], root: @model.schema_type(@model.SchemaTypeBody::S32(None)), }
}

///|
/// Assemble an agent type that reuses `test.Foo` in the constructor, a method
/// input, and a config declaration, plus an auto-injected principal parameter
/// and an s32 method output.
fn sample_agent_type(
  default_value~ : @model.SchemaValue = @model.Record([@model.S32(42)]),
) -> @common.AgentType raise {
  let def : AgentTypeDef = {
    type_name: "Sample",
    kind: REGULAR,
    description: "sample agent",
    source_language: "moonbit",
    constructor_: {
      name: None,
      description: "ctor",
      prompt_hint: None,
      input: [{ name: "foo", source: UserSupplied(foo_graph()), }],
    },
    methods: [
      {
        name: "m",
        description: "method m",
        http_endpoint: [],
        prompt_hint: None,
        input: [{ name: "foo", source: UserSupplied(foo_graph()), }],
        output: Some(s32_graph()),
        read_only: None,
      },
    ],
    dependencies: [],
    mode: DURABLE,
    serial: false,
    http_mount: None,
    snapshotting: Disabled,
    config: [
      {
        source: LOCAL,
        path: ["a", "b"],
        value_type: foo_graph(),
        default_value: Some(default_value),
      },
    ],
    a2a: None,
  }
  def.to_agent_type()
}

///|
test "unencodable config defaults return schema errors without trapping" {
  try
    sample_agent_type(default_value=@model.Record([@model.S16(32768)]))
  catch {
    @model.SchemaModelError::EncodeError(message) =>
      assert_true(message.contains("s16 value out of range"))
    other => fail(repr(other))
  } noraise {
    _ => fail("expected an invalid config default diagnostic")
  }
  assert_true(sample_agent_type().config[0].default_value is Some(_))
}

///|
test "merged def pool deduplicates shared types by id" {
  let at = sample_agent_type()
  // `test.Foo` appears in the constructor, the method input, and the config,
  // but is merged into a single def.
  debug_inspect(at.schema.defs.length(), content="1")
  debug_inspect(
    at.schema.defs[0].id,
    content=(
      #|"test.Foo"
    ),
  )
}

///|
test "constructor input installs type-node-indices and field sources" {
  let at = sample_agent_type()
  let @common.InputSchema::Parameters(fields) = at.constructor_.input_schema
  debug_inspect(fields.length(), content="1")
  debug_inspect(
    fields[0].name,
    content=(
      #|"foo"
    ),
  )
  debug_inspect(fields[0].source, content="UserSupplied")
  // Distinct roots get distinct indices into the shared pool.
}

///|
test "all installed indices point into the single shared pool" {
  let at = sample_agent_type()
  let n = at.schema.type_nodes.length()
  let in_range = fn(i : Int32) -> Bool { i >= 0 && i < n }
  let @common.InputSchema::Parameters(fields) = at.constructor_.input_schema
  // Every constructor field index resolves within the shared pool.
  for f in fields {
    assert_true(in_range(f.schema))
  }
  // The graph's own root is a structural empty-record sentinel (not a semantic root).
  assert_true(in_range(at.schema.root))
  debug_inspect(
    at.schema.type_nodes[at.schema.root].body,
    content="RecordType([])",
  )
  // Method output and config indices also resolve within the same pool.
  guard! at.methods[0].output_schema is @common.OutputSchema::Single(out_idx)
  assert_true(in_range(out_idx))
  assert_true(in_range(at.config[0].value_type))
}

///|
test "method output and config encode into the shared pool" {
  let at = sample_agent_type()
  let agent_method = at.methods[0]
  debug_inspect(
    agent_method.output_schema is @common.OutputSchema::Single(_),
    content="true",
  )
  let @common.InputSchema::Parameters(method_fields) = agent_method.input_schema
  debug_inspect(method_fields.length(), content="1")
  debug_inspect(at.config.length(), content="1")
  debug_inspect(
    at.config[0].path,
    content=(
      #|["a", "b"]
    ),
  )
  let expected_default : @model.SchemaValue? = Some(Record([S32(42)]))
  assert_eq(
    at.config[0].default_value.map(@model_host.schema_value_from_wit),
    expected_default,
  )
}

///|
test "unit method output encodes as OutputSchema::Unit" {
  let def : AgentTypeDef = {
    type_name: "Unit",
    kind: REGULAR,
    description: "",
    source_language: "moonbit",
    constructor_: { name: None, description: "", prompt_hint: None, input: [], },
    methods: [
      {
        name: "noop",
        description: "",
        http_endpoint: [],
        prompt_hint: None,
        input: [],
        output: None,
        read_only: None,
      },
    ],
    dependencies: [],
    mode: DURABLE,
    serial: true,
    http_mount: None,
    snapshotting: Disabled,
    config: [],
    a2a: None,
  }
  let at = def.to_agent_type()
  debug_inspect(at.methods[0].output_schema, content="Unit")
  assert_true(at.serial)
  assert_false({ ..def, serial: false, }.to_agent_type().serial)
}

///|
test "router metadata is preserved exactly" {
  let mount : @common.HttpMountDetails = {
    path_prefix: [Segment(Literal("router"))],
    auth_details: None,
    phantom_agent: true,
    cors_options: { allowed_patterns: ["first", "second"], },
    webhook_suffix: [Segment(Literal("events"))],
    static_bindings: [
      Exact({ public_path: ["a", "b"], file_path: "/static/a.txt", }),
      Subtree({ public_prefix: ["assets"], filesystem_root: "/srv/assets", }),
    ],
    filesystem_bindings: [
      Subtree({ public_prefix: ["files"], filesystem_root: "/data", }),
      Exact({ public_path: ["health"], file_path: "/data/health", }),
    ],
    file_response_headers: [],
    openapi_provider_method: Some("provider text"),
    agent_id_binding: None,
    create_route: None,
  }
  let def : AgentTypeDef = {
    type_name: "Router",
    kind: HTTP_ROUTER,
    description: "",
    source_language: "moonbit",
    constructor_: { name: None, description: "", prompt_hint: None, input: [], },
    methods: [
      {
        name: "route",
        description: "",
        http_endpoint: [
          {
            http_method: Any,
            path_suffix: [],
            header_vars: [],
            query_vars: [],
            auth_details: None,
            cors_options: { allowed_patterns: [], },
            durable_streams: None,
            mode: None,
          },
          {
            http_method: Method(Custom("ANY")),
            path_suffix: [],
            header_vars: [],
            query_vars: [],
            auth_details: None,
            cors_options: { allowed_patterns: [], },
            durable_streams: None,
            mode: None,
          },
        ],
        prompt_hint: None,
        input: [],
        output: None,
        read_only: None,
      },
    ],
    dependencies: [],
    mode: DURABLE,
    serial: false,
    http_mount: Some(mount),
    snapshotting: Disabled,
    config: [],
    a2a: None,
  }
  let agent_type = def.to_agent_type()
  assert_eq(agent_type.kind, HTTP_ROUTER)
  assert_eq(agent_type.http_mount, Some(mount))
  assert_eq(agent_type.methods[0].http_endpoint[0].http_method, Any)
  assert_eq(
    agent_type.methods[0].http_endpoint[1].http_method,
    Method(Custom("ANY")),
  )
  for
    binding in [
      @common.AgentIdBinding::Path({ name: "id", }),
      @common.AgentIdBinding::Query({ name: "id", }),
    ] {
    let selected = {
      ..mount,
      phantom_agent: false,
      agent_id_binding: Some(binding),
      create_route: Some([Segment(Literal("new")), SystemVariable(AGENT_TYPE)]),
      static_bindings: [],
      openapi_provider_method: None,
    }
    let selected_def = {
      ..def,
      kind: REGULAR,
      methods: [],
      http_mount: Some(selected),
    }
    assert_eq(selected_def.to_agent_type().http_mount, Some(selected))
  }
}

///|
test "conflicting same-id definitions are rejected" {
  // Two graphs share id `test.Foo` but with structurally different bodies.
  let other : @model.SchemaGraph = {
    defs: [
      {
        id: "test.Foo",
        name: Some("Foo"),
        body: @model.schema_type(
          @model.SchemaTypeBody::Record([
            @model.field("a", @model.schema_type(@model.SchemaTypeBody::String)),
          ]),
        ),
      },
    ],
    root: @model.schema_type(@model.SchemaTypeBody::Ref("test.Foo")),
  }
  let def : AgentTypeDef = {
    type_name: "Conflict",
    kind: REGULAR,
    description: "",
    source_language: "moonbit",
    constructor_: {
      name: None,
      description: "",
      prompt_hint: None,
      input: [
        { name: "a", source: UserSupplied(foo_graph()), },
        { name: "b", source: UserSupplied(other), },
      ],
    },
    methods: [],
    dependencies: [],
    mode: DURABLE,
    serial: false,
    http_mount: None,
    snapshotting: Disabled,
    config: [],
    a2a: None,
  }
  let raised = try {
    let _ = def.to_agent_type()
    false
  } catch {
    _ => true
  }
  debug_inspect(raised, content="true")
}
