///|
fn field(json : Json, key : String) -> Json {
  guard json is Object(fields) && fields.get(key) is Some(value) else {
    abort("missing corpus field: " + key)
  }
  value
}

///|
fn text(json : Json) -> String {
  guard json is String(value) else { abort("expected corpus string") }
  value
}

///|
fn array(json : Json) -> Array[Json] {
  guard json is Array(values) else { abort("expected corpus array") }
  values
}

///|
fn corpus() -> Json raise {
  @json.parse(schema_type_corpus_json)
}

///|
// Compare the native schema directly with the independent corpus. Resolve
// definition IDs without requiring language-specific names to be identical.
fn same_shape(
  graph : @model.SchemaGraph,
  actual : @model.SchemaType,
  expected : Json,
  defs : Array[Json],
  seen : Array[(String, String)],
) -> Bool {
  let kind = text(field(expected, "kind"))
  let body = field(expected, "value")
  if actual.body is Ref(id) && kind == "ref" {
    let other = text(field(body, "id"))
    if seen.contains((id, other)) {
      return true
    }
    let a = graph.defs.iter().find_first(d => d.id == id).unwrap()
    let b = defs.iter().find_first(d => text(field(d, "id")) == other).unwrap()
    return same_shape(
      graph,
      a.body,
      field(b, "body"),
      defs,
      seen + [(id, other)],
    )
  }
  if actual.body is Ref(id) {
    return same_shape(
      graph,
      graph.defs.iter().find_first(d => d.id == id).unwrap().body,
      expected,
      defs,
      seen,
    )
  }
  if kind == "ref" {
    let id = text(field(body, "id"))
    return same_shape(
      graph,
      actual,
      field(
        defs.iter().find_first(d => text(field(d, "id")) == id).unwrap(),
        "body",
      ),
      defs,
      seen,
    )
  }
  fn child(a, b) {
    same_shape(graph, a, b, defs, seen)
  }
  match actual.body {
    Bool => kind == "bool"
    S16(_) => kind == "s16"
    S32(_) => kind == "s32"
    S64(_) => kind == "s64"
    U8(_) => kind == "u8"
    U16(_) => kind == "u16"
    U32(_) => kind == "u32"
    U64(_) => kind == "u64"
    F32(_) => kind == "f32"
    F64(_) => kind == "f64"
    Char => kind == "char"
    String => kind == "string"
    Enum(names) =>
      kind == "enum" && names == array(field(body, "cases")).map(text)
    Option(inner) => kind == "option" && child(inner, field(body, "inner"))
    List(inner) => kind == "list" && child(inner, field(body, "element"))
    Map(key, value) =>
      kind == "map" &&
      child(key, field(body, "key")) &&
      child(value, field(body, "value"))
    Result(Some(ok), Some(err)) =>
      kind == "result" &&
      child(ok, field(field(body, "spec"), "ok")) &&
      child(err, field(field(body, "spec"), "err"))
    Tuple(elements) => {
      if kind != "tuple" {
        return false
      }
      let expected = array(field(body, "elements"))
      elements.length() == expected.length() &&
      elements.iter2().iter().all(pair => child(pair.1, expected[pair.0]))
    }
    Record(fields) => {
      if kind != "record" {
        return false
      }
      let expected = array(field(body, "fields"))
      fields.length() == expected.length() &&
      fields
      .iter2()
      .iter()
      .all(pair => {
        let (i, f) = pair
        f.name == text(field(expected[i], "name")) &&
        child(f.body, field(expected[i], "body"))
      })
    }
    Variant(cases) => {
      if kind != "variant" {
        return false
      }
      let expected = array(field(body, "cases"))
      cases.length() == expected.length() &&
      cases
      .iter2()
      .iter()
      .all(pair => {
        let (i, c) = pair
        guard expected[i] is Object(fields) else { return false }
        c.name == text(field(expected[i], "name")) &&
        (match (c.payload, fields.get("payload")) {
          (Some(a), Some(b)) => child(a, b)
          (None, None) => true
          _ => false
        })
      })
    }
    Union(branches) => {
      if kind != "union" {
        return false
      }
      let expected = array(field(field(body, "spec"), "branches"))
      branches.length() == expected.length() &&
      branches
      .iter2()
      .iter()
      .all(pair => {
        let (i, branch) = pair
        let discriminator = field(expected[i], "discriminator")
        let value = field(discriminator, "value")
        let rule = match branch.discriminator {
          Prefix(v) =>
            text(field(discriminator, "rule")) == "prefix" &&
            text(field(value, "prefix")) == v
          Suffix(v) =>
            text(field(discriminator, "rule")) == "suffix" &&
            text(field(value, "suffix")) == v
          Contains(v) =>
            text(field(discriminator, "rule")) == "contains" &&
            text(field(value, "substring")) == v
          Regex(v) =>
            text(field(discriminator, "rule")) == "regex" &&
            text(field(value, "regex")) == v
          FieldAbsent(v) =>
            text(field(discriminator, "rule")) == "field-absent" &&
            text(field(value, "fieldName")) == v
          FieldEquals(v) => {
            guard value is Object(fields) else { return false }
            text(field(discriminator, "rule")) == "field-equals" &&
            text(field(value, "fieldName")) == v.field_name &&
            fields.get("literal").map(text) == v.literal
          }
        }
        branch.tag == text(field(expected[i], "tag")) &&
        child(branch.body, field(expected[i], "body")) &&
        rule
      })
    }
    _ => false
  }
}

///|
fn wire_json(value : @model.SchemaValue) -> Json {
  fn tagged(kind, value) {
    Json::object({ "kind": Json::string(kind), "value": value })
  }
  fn elements(kind : String, values : Array[@model.SchemaValue]) -> Json {
    tagged(
      kind,
      Json::object({ "elements": Json::array(values.map(wire_json)) }),
    )
  }
  match value {
    Bool(v) => tagged("bool", Json(v))
    S16(v) => tagged("s16", Json(v))
    S32(v) => tagged("s32", Json(v))
    S64(v) => tagged("s64", Json::string(v.to_string()))
    U8(v) => tagged("u8", Json(v.to_int()))
    U16(v) => tagged("u16", Json(v))
    U32(v) => tagged("u32", Json(v))
    U64(v) => tagged("u64", Json::string(v.to_string()))
    F32(v) => tagged("f32", Json(v.to_double()))
    F64(v) => tagged("f64", Json(v))
    Char(v) => tagged("char", Json::string(v.to_string()))
    String(v) => tagged("string", Json::string(v))
    Enum(index) => tagged("enum", Json::object({ "case": Json(index) }))
    Union(tag, body) =>
      tagged(
        "union",
        Json::object({ "tag": Json(tag), "body": wire_json(body) }),
      )
    Variant(index, payload) => {
      let fields = { "case": Json(index) }
      if payload is Some(value) {
        fields["payload"] = wire_json(value)
      }
      tagged("variant", Json::object(fields))
    }
    Record(values) =>
      tagged(
        "record",
        Json::object({ "fields": Json::array(values.map(wire_json)) }),
      )
    Tuple(values) => elements("tuple", values)
    List(values) => elements("list", values)
    Option(inner) =>
      tagged(
        "option",
        Json::object({ "inner": inner.map(wire_json).unwrap_or(Json::null()) }),
      )
    Map(entries) =>
      tagged(
        "map",
        Json::object({
          "entries": Json::array(
            entries.map(e => Json::array([wire_json(e.key), wire_json(e.value)])),
          ),
        }),
      )
    ResultOk(Some(v)) =>
      tagged(
        "result",
        Json::object({ "tag": Json::string("ok"), "value": wire_json(v) }),
      )
    ResultErr(Some(v)) =>
      tagged(
        "result",
        Json::object({ "tag": Json::string("err"), "value": wire_json(v) }),
      )
    _ => abort("unexpected native corpus value")
  }
}

///|
fn[
  T : @schema.IntoSchema + @schema.FromSchema + @schema.WireSchema + @schema.IntoWire + @schema.FromWire + Eq + Debug,
] check_native(
  name : String,
  values : Array[(String, T)],
  config_projection~ : Bool,
) -> Unit raise {
  let data = corpus()
  let tag : @schema.TypeTag[T] = @schema.type_tag()
  let wire_graph = @schema.wire_schema(tag)
  let graph = @model.schema_graph_from_wit(
    if config_projection {
      @schema.canonical_config_graph(wire_graph)
    } else {
      wire_graph
    },
  )
  let expected = field(field(data, "types"), name)
  assert_true(
    same_shape(graph, graph.root, expected, array(field(data, "defs")), []),
    msg=name,
  )
  let native_graph = @schema.into_schema_graph(tag)
  let model_graph = if config_projection {
    @model.schema_graph_from_wit(
      @schema.canonical_config_graph(@model.schema_graph_to_wit(native_graph)),
    )
  } else {
    native_graph
  }
  assert_true(
    same_shape(
      model_graph,
      model_graph.root,
      expected,
      array(field(data, "defs")),
      [],
    ),
    msg=name,
  )
  let schema_ref = @reflection.SchemaRef::new(graph)
  let rows = array(field(data, "values")).filter(row => {
    text(field(row, "type")) == name
  })
  let ids = values.map(v => v.0)
  let expected_ids = rows.map(r => text(field(r, "id")))
  ids.sort()
  expected_ids.sort()
  assert_eq(ids, expected_ids)
  for (id, native) in values {
    let row = rows.iter().find_first(r => text(field(r, "id")) == id).unwrap()
    let expected_wire = field(row, "wire")
    let value = @schema.to_value_as(native)
    assert_eq(wire_json(value), expected_wire, msg=id)
    let wit = @schema.into_wire(native)
    assert_eq(
      wire_json(@model_host.schema_value_from_wit(wit)),
      expected_wire,
      msg=id,
    )
    assert_eq(@schema.from_wire(wit), native, msg=id)
    let packed = schema_ref.pack_json(field(row, "json"))
    assert_eq(wire_json(packed), expected_wire, msg=id)
    assert_eq(@schema.from_value_as(packed), native, msg=id)
    assert_eq(schema_ref.unpack_json(value), field(row, "json"), msg=id)
  }
  for row in array(field(data, "errors")) {
    if text(field(row, "type")) == name {
      try schema_ref.pack_json(field(row, "json")) catch {
        _ => ()
      } noraise {
        _ => fail("accepted invalid corpus value: " + text(field(row, "id")))
      }
    }
  }
}

///|
fn check_native_corpus(config_projection~ : Bool) -> Unit raise {
  let supported = [
    "bool", "s16", "s32", "s64", "u8", "u16", "u32", "u64", "f32", "f64", "char",
    "string", "variant", "enum", "tuple", "list", "optional-list", "map", "result",
    "recursive", "unit-variant", "payload-variant", "record-union", "prefix-union",
    "suffix-union", "contains-union", "regex-union", "overlap-union", "presence-union",
    "nested-union", "record",
  ]
  let unsupported : Map[String, String] = {
    "s8": "No signed 8-bit native type or IntoSchema implementation",
    "flags": "No native flags authoring trait",
    "fixed-list": "Array derives List; native types do not encode a fixed length",
  }
  guard field(corpus(), "types") is Object(types) else {
    fail("expected type roots")
  }
  assert_eq(supported.length() + unsupported.length(), types.length())
  for name, _ in types {
    assert_true(
      supported.contains(name) != unsupported.contains(name),
      msg=name,
    )
  }
  for _, reason in unsupported {
    assert_false(reason.is_empty())
  }
  check_native("bool", [("bool/false", false)], config_projection~)
  check_native("s16", [("s16/max", (32767 : Int16))], config_projection~)
  check_native("s32", [("s32/min", -2147483648)], config_projection~)
  check_native(
    "s64",
    [("s64/beyond-js-integer", -9007199254740993L)],
    config_projection~,
  )
  check_native("u8", [("u8/max", (255 : Byte))], config_projection~)
  check_native("u16", [("u16/max", (65535 : UInt16))], config_projection~)
  check_native("u32", [("u32/max", 4294967295U)], config_projection~)
  check_native("u64", [("u64/max", 18446744073709551615UL)], config_projection~)
  check_native("f32", [("f32/fraction", (1.25 : Float))], config_projection~)
  check_native("f64", [("f64/fraction", -19.625)], config_projection~)
  check_native("char", [("char/unicode", '中')], config_projection~)
  check_native(
    "string",
    [("string/yaml-boolean-looking", "true"), ("string/empty", "")],
    config_projection~,
  )
  check_native(
    "variant",
    [
      ("variant/unit", Delivery::Disabled),
      ("variant/record", Delivery::Mail({ address: "ops@example.test", })),
      ("variant/zero", Delivery::Retry(0U)),
    ],
    config_projection~,
  )
  check_native("enum", [("enum/second", Mode::Enabled)], config_projection~)
  check_native(
    "tuple",
    [("tuple/absent-first-slot", ((None : UInt32?), "retained"))],
    config_projection~,
  )
  check_native(
    "list",
    [
      (
        "list/optional-slots",
        [Some(Delivery::Disabled), None, Some(Delivery::Retry(7U))],
      ),
      ("list/empty", []),
    ],
    config_projection~,
  )
  check_native(
    "optional-list",
    [
      ("optional-list/absent", (None : Array[String]?)),
      ("optional-list/present-empty", Some([])),
    ],
    config_projection~,
  )
  check_native(
    "map",
    [("map/entry", ({ "jobs": 7U } : Map[String, UInt32]))],
    config_projection~,
  )
  check_native(
    "result",
    [
      ("result/ok", (Ok("ready") : Result[String, UInt32])),
      ("result/err", Err(7U)),
    ],
    config_projection~,
  )
  check_native(
    "recursive",
    [
      (
        "recursive/finite",
        Node::{
          displayName: "outer",
          next: Some({ displayName: "inner", next: None, }),
        },
      ),
    ],
    config_projection~,
  )
  check_native(
    "unit-variant",
    [("unit-variant/second", UnitVariant::Enabled)],
    config_projection~,
  )
  check_native(
    "payload-variant",
    [
      ("payload-variant/none", PayloadVariant::None_),
      ("payload-variant/scalar", PayloadVariant::Scalar(3)),
      ("payload-variant/record", PayloadVariant::Record(value=5)),
      (
        "payload-variant/empty-record",
        PayloadVariant::EmptyRecord_(EmptyRecord::{ }),
      ),
      ("payload-variant/empty-tuple", PayloadVariant::EmptyTuple(())),
      ("payload-variant/tuple", PayloadVariant::Tuple(@schema.Tuple1(7))),
      ("payload-variant/pair", PayloadVariant::Pair(-2, "retained")),
      ("payload-variant/other", PayloadVariant::Other(3)),
    ],
    config_projection~,
  )
  check_native(
    "record-union",
    [
      (
        "union/mail",
        DeliveryUnion::Mail(kind="mail", address="ops@example.test"),
      ),
      ("union/queue", DeliveryUnion::Queue(kind="queue", queueName="jobs")),
    ],
    config_projection~,
  )
  check_native(
    "prefix-union",
    [
      ("union/prefix-mail", PrefixUnion::Mail("mail:ops")),
      ("union/prefix-queue", PrefixUnion::Queue("queue:jobs")),
    ],
    config_projection~,
  )
  check_native(
    "suffix-union",
    [("union/suffix", SuffixUnion::Queue("jobs.queue"))],
    config_projection~,
  )
  check_native(
    "contains-union",
    [("union/contains", ContainsUnion::Cache("app:cache:primary"))],
    config_projection~,
  )
  check_native(
    "regex-union",
    [("union/regex", RegexUnion::Job("job-17"))],
    config_projection~,
  )
  check_native(
    "overlap-union",
    [
      ("union/overlap-mail-only", OverlapUnion::Mail("mail:ops")),
      ("union/overlap-queue-only", OverlapUnion::Queue("jobs.queue")),
    ],
    config_projection~,
  )
  check_native(
    "presence-union",
    [
      ("union/presence-null", PresenceUnion::Configured(timeout=None)),
      ("union/presence-zero", PresenceUnion::Configured(timeout=Some(0U))),
      ("union/field-absent", PresenceUnion::Inherited(EmptyRecord::{ })),
    ],
    config_projection~,
  )
  check_native(
    "nested-union",
    [
      (
        "nested-union/variant",
        NestedUnion::Mail(kind="mail", delivery=Delivery::Retry(13U)),
      ),
    ],
    config_projection~,
  )
  check_native(
    "record",
    [
      (
        "record/nested-sums",
        Settings::{
          displayName: "nested",
          delivery: Delivery::Retry(9U),
          fallback: Some(DeliveryUnion::Queue(kind="queue", queueName="backup")),
        },
      ),
    ],
    config_projection~,
  )
}

///|
test "native schema type and value corpus with explicit authoring gaps" {
  check_native_corpus(config_projection=false)
}

///|
test "config projection consumes the native schema type and value corpus" {
  check_native_corpus(config_projection=true)
}
