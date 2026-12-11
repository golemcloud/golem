// Phase 3d tests for the schema-carrier config layer.
//
// The `load`/`get` paths call the WASM host import `get_config_value` and so
// cannot run in a unit test. The host-free surface is config-declaration
// assembly (`collect_entries_of` → `@agents.AgentConfigDef`), which these tests
// cover: source kind (LOCAL vs SECRET), path threading, and a non-empty schema
// graph for the declared value type.

///|
extern "wasm" fn reset_resource_drop_counts() = "golem:test" "reset-resource-drop-counts"

///|
extern "wasm" fn resource_drop_count(kind : Int32) -> Int32 = "golem:test" "resource-drop-count"

///|
priv struct ValueFieldFixture {
  value : String
}

///|
test "materialized Config retains whole-record access and a value field escape hatch" {
  let loaded : Config[ValueFieldFixture] = { value: { value: "captured", }, }
  let whole : ValueFieldFixture = loaded.value
  assert_eq(whole.value, "captured")
  assert_eq(loaded.value.value, "captured")
}

///|
test "opaque secret capability is borrowed and dropped without reveal" {
  reset_resource_drop_counts()
  let seen = with_owned_handle(@types.Secret::Secret(77), fn(handle) {
    let @types.Secret::Secret(raw) = handle
    raw
  })
  assert_eq(seen, 77)
  assert_eq(resource_drop_count(0), 1)
}

///|
test "collect_entries_of - primitive String is a LOCAL declaration" {
  let entries = collect_entries_of(
    (@schema.TypeTag::{ } : @schema.TypeTag[String]),
    ["db", "url"],
  )
  debug_inspect(entries.length(), content="1")
  debug_inspect(entries[0].source, content="LOCAL")
  assert_eq(entries[0].default_value, None)
  debug_inspect(
    entries[0].path,
    content=(
      #|["db", "url"]
    ),
  )
  debug_inspect(
    entries[0].value_type.root,
    content=(
      #|{
      #|  body: String,
      #|  metadata: { doc: None, aliases: [], examples: [], deprecated: None, role: None },
      #|}
    ),
  )
}

///|
test "collect_entries_of - Secret is a SECRET declaration over the inner type" {
  let entries = collect_entries_of(
    (@schema.TypeTag::{ } : @schema.TypeTag[Secret[String]]),
    ["api", "key"],
  )
  debug_inspect(entries.length(), content="1")
  debug_inspect(entries[0].source, content="SECRET")
  assert_eq(entries[0].default_value, None)
  debug_inspect(
    entries[0].value_type.root,
    content=(
      #|{
      #|  body: Secret(
      #|    {
      #|      inner: {
      #|        body: String,
      #|        metadata: { doc: None, aliases: [], examples: [], deprecated: None, role: None },
      #|      },
      #|      category: None,
      #|    },
      #|  ),
      #|  metadata: { doc: None, aliases: [], examples: [], deprecated: None, role: None },
      #|}
    ),
  )
}

///|
test "collect_entries_of - Option field is a LOCAL declaration" {
  let entries = collect_entries_of(
    (@schema.TypeTag::{ } : @schema.TypeTag[Int32?]),
    ["timeout"],
  )
  debug_inspect(entries.length(), content="1")
  debug_inspect(entries[0].source, content="LOCAL")
  let defaulted = local_entry(
    (@schema.type_tag() : @schema.TypeTag[Int32?]),
    ["timeout"],
    default_value="null",
  )
  assert_eq(entries[0].default_value, None)
  assert_eq(defaulted[0].default_value, Some(@model.Option(None)))
  assert_eq(defaulted[0].path, entries[0].path)
  assert_eq(defaulted[0].value_type, entries[0].value_type)
}

///|
test "wire configuration declarations share one type pool and preserve secret wrappers" {
  let encoder = @schema.WireTypeEncoder::new()
  let local_entries = append_wire_entries_with(
    encoder,
    (@schema.type_tag() : @schema.TypeTag[UInt64?]),
    ["limits", "max"],
  )
  let secret = append_wire_entries_with(
    encoder,
    (@schema.type_tag() : @schema.TypeTag[Secret[String]]),
    ["api", "key"],
  )
  assert_eq(local_entries[0].source, @common.AgentConfigSource::LOCAL)
  assert_eq(local_entries[0].default_value, None)
  assert_eq(local_entries[0].path, ["limits", "max"])
  assert_eq(local_entries[0].value_type, 1)
  assert_eq(encoder.nodes[0].body, @types.U64Type(None))
  assert_eq(encoder.nodes[1].body, @types.OptionType(0))
  assert_eq(secret[0].source, @common.AgentConfigSource::SECRET)
  assert_eq(secret[0].default_value, None)
  assert_eq(secret[0].path, ["api", "key"])
  assert_eq(secret[0].value_type, 3)
  assert_eq(encoder.nodes[2].body, @types.StringType)
  assert_eq(
    encoder.nodes[3].body,
    @types.SecretType({ inner: 2, category: None, }),
  )
  let defaulted = wire_local_entry(
    encoder,
    (@schema.type_tag() : @schema.TypeTag[UInt64?]),
    ["limits", "cleared"],
    default_value="null",
  )
  let expected_default : @model.SchemaValue? = Some(Option(None))
  assert_eq(
    defaulted[0].default_value.map(@model_host.schema_value_from_wit),
    expected_default,
  )
  assert_eq(defaulted[0].path, ["limits", "cleared"])
  guard encoder.nodes[defaulted[0].value_type].body is @types.OptionType(inner) else {
    fail("defaulted optional declaration lost its option type")
  }
  assert_eq(encoder.nodes[inner].body, @types.U64Type(None))
}

///|
priv struct MetadataFixture {}

///|
impl @schema.WireSchema for MetadataFixture with fn append_wire_type(encoder) {
  let reference = encoder.named("MetadataFixture", () => {
    encoder.push(@types.StringType)
  })
  encoder.nodes[reference] = {
    ..encoder.nodes[reference],
    metadata: {
      ..@schema.empty_wire_metadata(),
      doc: Some("config reference"),
    },
  }
  reference
}

///|
test "wire config preserves reference metadata and canonical u64 defaults" {
  ignore(MetadataFixture::{ })
  let encoder = @schema.WireTypeEncoder::new()
  let entry = wire_local_entry(
      encoder,
      (@schema.type_tag() : @schema.TypeTag[MetadataFixture]),
      ["label"],
    )[0]
  assert_eq(
    encoder.nodes[entry.value_type].metadata.doc,
    Some("config reference"),
  )
  let limit = wire_local_entry(
      encoder,
      (@schema.type_tag() : @schema.TypeTag[UInt64]),
      ["limit"],
      default_value="\"18446744073709551615\"",
    )[0]
  assert_eq(
    limit.default_value.map(@model_host.schema_value_from_wit),
    Some(@model.U64(18446744073709551615UL)),
  )
}

///|
priv struct NamingFixture {}

///|
impl @schema.WireSchema for NamingFixture with fn append_wire_type(encoder) {
  encoder.named("NamingFixture", () => {
    let text = @schema.append_wire_type_with(
      encoder,
      (@schema.type_tag() : @schema.TypeTag[String]),
    )
    let next = @schema.append_wire_type_with(
      encoder,
      (@schema.type_tag() : @schema.TypeTag[NamingFixture?]),
    )
    let record = encoder.push(
      @types.RecordType([
        {
          name: "display_name",
          body: text,
          metadata: @schema.empty_wire_metadata(),
        },
        { name: "next", body: next, metadata: @schema.empty_wire_metadata(), },
      ]),
    )
    encoder.push(
      @types.UnionType({
        branches: [
          {
            tag: "selected",
            body: record,
            discriminator: @types.FieldEquals({
              field_name: "display_name",
              literal: Some("Exact_Value"),
            }),
            metadata: @schema.empty_wire_metadata(),
          },
          {
            tag: "other",
            body: encoder.push(@types.RecordType([])),
            discriminator: @types.FieldAbsent("display_name"),
            metadata: @schema.empty_wire_metadata(),
          },
        ],
      }),
    )
  })
}

///|
impl @schema.IntoSchema for NamingFixture with fn type_id() {
  "NamingFixture"
}

///|
impl @schema.IntoSchema for NamingFixture with fn register_in(builder) {
  builder.register(
    "NamingFixture",
    () => {
      let record = @model.schema_type(
        Record([
          @model.field("display_name", @model.schema_type(String)),
          @model.field(
            "next",
            @model.schema_type(Option(builder.ref_("NamingFixture"))),
          ),
        ]),
      )
      @model.schema_type(
        Union([
          {
            tag: "selected",
            body: record,
            discriminator: @types.FieldEquals({
              field_name: "display_name",
              literal: Some("Exact_Value"),
            }),
            metadata: @model.empty_metadata(),
          },
          {
            tag: "other",
            body: @model.schema_type(Record([])),
            discriminator: @types.FieldAbsent("display_name"),
            metadata: @model.empty_metadata(),
          },
        ]),
      )
    },
    Some("NamingFixture"),
  )
}

///|
impl @schema.IntoSchema for NamingFixture with fn to_value(_) {
  abort("schema-only fixture")
}

///|
test "config names and recursive definitions do not change ordinary schemas" {
  ignore(NamingFixture::{ })
  let tag = (@schema.type_tag() : @schema.TypeTag[NamingFixture])
  let ordinary = @schema.wire_schema(tag)
  let encoder = @schema.WireTypeEncoder::new()
  let method_root = @schema.append_wire_type_with(encoder, tag)
  let first = wire_local_entry(encoder, tag, ["tree"])
  let second = wire_local_entry(encoder, tag, ["other"])
  let config_graph : @types.SchemaGraph = {
    type_nodes: encoder.nodes,
    defs: encoder.defs,
    root: first[0].value_type,
  }
  let config = @model.schema_graph_from_wit(config_graph)
  guard config.defs[0].body.body is Union(ordinary_branches) else {
    fail("ordinary union")
  }
  guard ordinary_branches[0].body.body is Record(ordinary_fields) else {
    fail("ordinary record")
  }
  assert_eq(ordinary_fields[0].name, "display_name")
  guard encoder.nodes[method_root].body is @types.RefType(method_def) else {
    fail("ordinary reference")
  }
  guard encoder.nodes[second[0].value_type].body is @types.RefType(second_def) else {
    fail("second config reference")
  }
  guard encoder.nodes[first[0].value_type].body is @types.RefType(first_def) else {
    fail("first config reference")
  }
  assert_eq(first_def, second_def)
  assert_true(method_def != first_def)
  let config_type = config.defs[first_def].body
  guard config_type.body is Union(branches) else { fail("config union") }
  assert_eq(
    branches[0].discriminator,
    @types.FieldEquals({
      field_name: "displayName",
      literal: Some("Exact_Value"),
    }),
  )
  assert_eq(branches[1].discriminator, @types.FieldAbsent("displayName"))
  guard branches[0].body.body is Record(fields) else { fail("config record") }
  assert_eq(fields[0].name, "displayName")
  assert_eq(
    fields[1].body.body,
    Option(@model.schema_type(Ref(config.defs[first_def].id))),
  )
  let declaration = local_entry(tag, ["tree"])
  assert_eq(declaration[0].value_type.defs[0].body, config_type)
  assert_eq(@schema.wire_schema(tag), ordinary)
}

///|
priv struct CollidingFixture {}

///|
impl @schema.WireSchema for CollidingFixture with fn append_wire_type(encoder) {
  let text = encoder.push(@types.StringType)
  encoder.push(
    @types.RecordType([
      {
        name: "max_chars",
        body: text,
        metadata: @schema.empty_wire_metadata(),
      },
      { name: "maxChars", body: text, metadata: @schema.empty_wire_metadata(), },
    ]),
  )
}

///|
test "config projection rejects colliding record names" {
  ignore(CollidingFixture::{ })
  try
    wire_local_entry(
      @schema.WireTypeEncoder::new(),
      (@schema.type_tag() : @schema.TypeTag[CollidingFixture]),
      ["settings"],
    )
  catch {
    @common.AgentError::InvalidInput(message) => {
      assert_true(message.contains("settings"))
      assert_true(message.contains("maxChars"))
    }
    other => fail(repr(other))
  } noraise {
    _ => fail("expected a declaration diagnostic")
  }
}

///|
test "invalid defaults return diagnostics without preventing later declarations" {
  let encoder = @schema.WireTypeEncoder::new()
  let tag = (@schema.type_tag() : @schema.TypeTag[UInt32])
  try local_entry(tag, ["settings", "limit"], default_value="\"wrong\"") catch {
    @common.AgentError::InvalidInput(message) =>
      assert_true(message.contains("settings.limit"))
    other => fail(repr(other))
  } noraise {
    _ => fail("expected wrong-typed model default to fail")
  }
  try
    wire_local_entry(
      encoder,
      tag,
      ["settings", "limit"],
      default_value="\"wrong\"",
    )
  catch {
    @common.AgentError::InvalidInput(message) =>
      assert_true(message.contains("settings.limit"))
    other => fail(repr(other))
  } noraise {
    _ => fail("expected wrong-typed default to fail")
  }
  let valid = wire_local_entry(
    encoder,
    tag,
    ["settings", "limit"],
    default_value="17",
  )
  assert_eq(valid.length(), 1)
  assert_true(valid[0].default_value is Some(_))
}

///|
test "config projection normalizes record enum and variant names and rejects collisions" {
  let metadata = @schema.empty_wire_metadata()
  let cases = [
    // Also exercise the native generator's declaration-path cases.
    ("httpURL", "httpUrl"),
    ("http2_value", "http2Value"),
    ("http2Value", "http2Value"),
    ("xmlHTTPParser", "xmlHttpParser"),
    ("alreadyCamel", "alreadyCamel"),
    ("value", "value"),
    ("éCOLE", "éCole"),
    ("éUrl", "éUrl"),
    ("HTTPServer", "httpServer"),
    ("XMLHTTPParser", "xmlhttpParser"),
    ("version2Value", "version2Value"),
    ("HTTP2Server", "http2Server"),
    ("max__chars", "maxChars"),
    ("Already-Camel", "alreadyCamel"),
    ("ÉCOLE", "école"),
    ("ΟΣ", "ος"),
    ("Σ", "ς"),
    ("A_Σ", "aΣ"),
    ("ΟΣ1", "οσ1"),
    ("İName", "i\u0307Name"),
    ("foo_İ", "fooİ"),
    ("foo_ß", "fooSS"),
    ("foo_ﬃ", "fooFFI"),
    ("foo—bar", "fooBar"),
    ("foo1BAR", "foo1Bar"),
    ("ABC123def", "abc123def"),
    ("aⅠb", "aⅠb"),
    ("ǅfoo", "ǆfoo"),
    ("ＡＢＣＤ", "ａｂｃｄ"),
  ]
  for (native, canonical) in cases {
    let encoder = @schema.WireTypeEncoder::new()
    let text = encoder.push(@types.StringType)
    let record = encoder.push(
      @types.RecordType([{ name: native, body: text, metadata, }]),
    )
    let enumeration = encoder.push(@types.EnumType([native]))
    let variant = encoder.push(
      @types.VariantType([{ name: native, payload: Some(record), metadata, }]),
    )
    let graph : @types.SchemaGraph = {
      type_nodes: encoder.nodes,
      defs: [],
      root: variant,
    }
    let projected = @schema.canonical_config_graph(graph)
    guard projected.type_nodes[record].body is @types.RecordType(fields) else {
      fail("record")
    }
    assert_eq(fields[0].name, canonical)
    assert_eq(
      projected.type_nodes[enumeration].body,
      @types.EnumType([canonical]),
    )
    guard projected.type_nodes[variant].body is @types.VariantType(variants) else {
      fail("variant")
    }
    assert_eq(variants[0].name, canonical)
    assert_eq(graph.type_nodes[enumeration].body, @types.EnumType([native]))
  }
  for
    names in [
      ["HTTPServer", "http_server"],
      ["HTTP2Server", "http2_server"],
      ["max__chars", "maxChars"],
      ["ÉCOLE", "école"],
      ["foo_ß", "foo_s_s"],
      ["foo—bar", "foo_bar"],
    ] {
    let bodies = [
      @types.RecordType(names.map(name => { name, body: 0, metadata, })),
      @types.EnumType(names),
      @types.VariantType(names.map(name => { name, payload: None, metadata, })),
    ]
    for body in bodies {
      let graph : @types.SchemaGraph = {
        type_nodes: [
          { body: @types.StringType, metadata, },
          { body, metadata, },
        ],
        defs: [],
        root: 1,
      }
      try @schema.canonical_config_graph(graph) catch {
        @schema.WireError::Invalid(message) =>
          assert_true(message.contains("duplicate canonical config name"))
      } noraise {
        _ => fail("expected a projected name collision")
      }
    }
  }
}

///|
test "config examples follow source schemas at roots fields cases branches and containers" {
  let metadata = @schema.empty_wire_metadata()
  let payload_example : Json = { "HTTPServer": "Exact_Value" }
  let projected_payload : Json = { "httpServer": "Exact_Value" }
  let example_metadata = {
    ..metadata,
    examples: [payload_example.stringify()],
  }
  let encoder = @schema.WireTypeEncoder::new()
  let text = encoder.push_with_metadata(@types.StringType, {
    ..metadata,
    examples: ["\"HTTPServer\""],
  })
  let payload = encoder.push_with_metadata(
    @types.RecordType([{ name: "HTTPServer", body: text, metadata, }]),
    example_metadata,
  )
  let enumeration = encoder.push_with_metadata(@types.EnumType(["HTTPReady"]), {
    ..metadata,
    examples: ["\"HTTPReady\""],
  })
  let variant = encoder.push(
    @types.VariantType([
      {
        name: "HTTPReady",
        payload: None,
        metadata: { ..metadata, examples: ["\"HTTPReady\""], },
      },
      {
        name: "WithHTTPData",
        payload: Some(payload),
        metadata: example_metadata,
      },
    ]),
  )
  let union = encoder.push(
    @types.UnionType({
      branches: [
        {
          tag: "Exact_Tag",
          body: payload,
          discriminator: @types.FieldEquals({
            field_name: "HTTPServer",
            literal: Some("Exact_Value"),
          }),
          metadata: example_metadata,
        },
      ],
    }),
  )
  let fields = [
    ("some_mode", enumeration),
    ("selected_value", variant),
    ("lookup_map", encoder.push(@types.MapType({ key: text, value: payload, }))),
    ("optional_node", encoder.push(@types.OptionType(payload))),
    ("child_nodes", encoder.push(@types.ListType(payload))),
    (
      "fixed_nodes",
      encoder.push(@types.FixedListType({ element: payload, length: 1, })),
    ),
    ("tuple_value", encoder.push(@types.TupleType([payload, enumeration]))),
    (
      "outcome_result",
      encoder.push(@types.ResultType({ ok: Some(payload), err: None, })),
    ),
    ("union_value", union),
  ]
  let native_example : Json = {
    "some_mode": "HTTPReady",
    "selected_value": { "WithHTTPData": payload_example },
    "lookup_map": [["HTTPServer.$\\\"", payload_example]],
    "optional_node": payload_example,
    "child_nodes": [payload_example],
    "fixed_nodes": [payload_example],
    "tuple_value": [payload_example, "HTTPReady"],
    "outcome_result": { "ok": payload_example },
    "union_value": payload_example,
  }
  let expected : Json = {
    "someMode": "httpReady",
    "selectedValue": { "withHttpData": projected_payload },
    "lookupMap": [["HTTPServer.$\\\"", projected_payload]],
    "optionalNode": projected_payload,
    "childNodes": [projected_payload],
    "fixedNodes": [projected_payload],
    "tupleValue": [projected_payload, "httpReady"],
    "outcomeResult": { "ok": projected_payload },
    "unionValue": projected_payload,
  }
  let record = encoder.push(
    @types.RecordType(
      fields.map(pair => {
        name: pair.0,
        body: pair.1,
        metadata: if pair.0 == "selected_value" {
          { ..metadata, examples: ["\"HTTPReady\""], }
        } else {
          metadata
        },
      }),
    ),
  )
  let root = encoder.named("ExampleConfig", () => record)
  encoder.nodes[root] = {
    ..encoder.nodes[root],
    metadata: { ..metadata, examples: [native_example.stringify()], },
  }
  let ordinary : @types.SchemaGraph = {
    type_nodes: encoder.nodes,
    defs: encoder.defs,
    root,
  }
  let projected = @schema.canonical_config_graph(ordinary)
  let schema = @reflection.SchemaRef::new(
    @model.schema_graph_from_wit(projected),
  )
  let original = @reflection.SchemaRef::new(
    @model.schema_graph_from_wit(ordinary),
  )
  assert_eq(schema.pack_json(expected), original.pack_json(native_example))
  assert_eq(schema.unpack_json(schema.pack_json(expected)), expected)
  assert_eq(
    @json.parse(projected.type_nodes[root].metadata.examples[0]),
    expected,
  )
  assert_eq(
    @json.parse(ordinary.type_nodes[root].metadata.examples[0]),
    native_example,
  )
  for index, node in projected.type_nodes {
    let examples = [(index, node.metadata.examples)]
    match node.body {
      @types.RecordType(fields) =>
        for field in fields {
          examples.push((field.body, field.metadata.examples))
        }
      @types.VariantType(cases) =>
        for case in cases {
          examples.push((case.payload.unwrap_or(index), case.metadata.examples))
        }
      @types.UnionType(spec) =>
        for branch in spec.branches {
          examples.push((branch.body, branch.metadata.examples))
        }
      _ => ()
    }
    for (body, values) in examples {
      let node_schema = @reflection.SchemaRef::new(
        @model.schema_graph_from_wit({ ..projected, root: body, }),
      )
      for example in values {
        node_schema.validate_value(node_schema.pack_json(@json.parse(example)))
      }
    }
  }
  guard projected.type_nodes[variant].body is @types.VariantType(cases) else {
    fail("variant")
  }
  assert_eq(
    @json.parse(cases[0].metadata.examples[0]),
    Json::string("httpReady"),
  )
  assert_eq(@json.parse(cases[1].metadata.examples[0]), projected_payload)
  guard projected.type_nodes[union].body is @types.UnionType(spec) else {
    fail("union")
  }
  assert_eq(spec.branches[0].tag, "Exact_Tag")
  assert_eq(
    @json.parse(spec.branches[0].metadata.examples[0]),
    projected_payload,
  )
  guard schema.to_json_schema() is { "examples": Array([rendered]), .. } else {
    fail("root examples")
  }
  assert_eq(rendered, expected)
  let exported = @schema.WireTypeEncoder::new()
  let exported_root = append_config_type(exported, projected, projected.root)
  let exported_schema = @reflection.SchemaRef::new(
    @model.schema_graph_from_wit({
      type_nodes: exported.nodes,
      defs: exported.defs,
      root: exported_root,
    }),
  )
  guard exported_schema.to_json_schema()
    is { "examples": Array([exported_example]), .. } else {
    fail("exported examples")
  }
  assert_eq(exported_example, expected)
  exported_schema.validate_value(exported_schema.pack_json(exported_example))
  let variant_schema = @reflection.SchemaRef::new(
    @model.schema_graph_from_wit({ ..projected, root: variant, }),
  )
  guard variant_schema.to_json_schema()
    is {
      "oneOf": Array(
        [
          { "examples": Array([ready]), .. },
          {
            "properties": {
              "withHttpData": { "examples": Array([body]), .. },
              ..
            },
            ..
          },
        ],
      ),
      ..
    } else {
    fail("case examples")
  }
  assert_eq(ready, Json::string("httpReady"))
  assert_eq(body, projected_payload)
}
