///|
test "parse struct with primitive fields" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Point {
    #|  x : Double
    #|  y : Double
    #|}
  let types = parse_value_types([("point.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Point"
    ),
  )
  debug_inspect(
    types[0].kind,
    content="Record([(\"x\", Simple(\"Double\")), (\"y\", Simple(\"Double\"))])",
  )
}

///|
test "parse struct with compound fields" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Config {
    #|  name : String
    #|  tags : Array[String]
    #|  description : String?
    #|}
  let types = parse_value_types([("config.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Config"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|Record(
      #|  [
      #|    ("name", Simple("String")),
      #|    ("tags", List(Simple("String"))),
      #|    ("description", Optional(Simple("String"))),
      #|  ],
      #|)
    ),
  )
}

///|
test "parse simple enum (all unit cases)" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Priority {
    #|  Low
    #|  Medium
    #|  High
    #|}
  let types = parse_value_types([("priority.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Priority"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|SimpleEnum(
      #|  [
      #|    { source_name: "Low", name: "Low" },
      #|    { source_name: "Medium", name: "Medium" },
      #|    { source_name: "High", name: "High" },
      #|  ],
      #|)
    ),
  )
}

///|
test "parse inline simple enum with authored case names" {
  let content =
    #|///|
    #|#derive.golem_schema(inline=true)
    #|pub(all) enum Profile {
    #|  #derive.case(name="debug")
    #|  Debug
    #|  #derive.case("release")
    #|  Release
    #|}
  let types = parse_value_types([("profile.mbt", content)])
  assert_eq(types, [
    {
      name: "Profile",
      inline: true,
      kind: SimpleEnum([
        { source_name: "Debug", name: "debug", },
        { source_name: "Release", name: "release", },
      ]),
    },
  ])
}

///|
test "inline schema rejects records and payload variants" {
  let record =
    #|#derive.golem_schema(inline=true)
    #|pub(all) struct Request { source : String }
  let record_result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_value_types([("request.mbt", record)])
  })
  debug_inspect(
    record_result,
    content=(
      #|Err(AgentParseError("#derive.golem_schema(inline=true) is only supported on enums"))
    ),
  )
  let variant =
    #|#derive.golem_schema(inline=true)
    #|pub(all) enum Result { Ok(String) }
  let variant_result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_value_types([("result.mbt", variant)])
  })
  debug_inspect(
    variant_result,
    content=(
      #|Err(AgentParseError("#derive.golem_schema(inline=true) is only supported on unit-case enums"))
    ),
  )
}

///|
test "parse enum with mixed unit and payload cases" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Shape {
    #|  Circle(Double)
    #|  Square(Double)
    #|  None_
    #|}
  let types = parse_value_types([("shape.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Shape"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|VariantEnum(
      #|  [
      #|    ({ source_name: "Circle", name: "Circle" }, Single(Simple("Double"))),
      #|    ({ source_name: "Square", name: "Square" }, Single(Simple("Double"))),
      #|    ({ source_name: "None_", name: "None_" }, None),
      #|  ],
      #|)
    ),
  )
}

///|
test "parse enum with multi-field positional case" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Shape {
    #|  Circle(Double)
    #|  Rectangle(Double, Double)
    #|}
  let types = parse_value_types([("shape.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Shape"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|VariantEnum(
      #|  [
      #|    ({ source_name: "Circle", name: "Circle" }, Single(Simple("Double"))),
      #|    (
      #|      { source_name: "Rectangle", name: "Rectangle" },
      #|      Multi(
      #|        [("field0", Simple("Double")), ("field1", Simple("Double"))],
      #|        false,
      #|      ),
      #|    ),
      #|  ],
      #|)
    ),
  )
}

///|
test "parse enum with labelled fields" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Shape {
    #|  Circle(radius~ : Double)
    #|  Rect(width~ : Double, height~ : Double)
    #|}
  let types = parse_value_types([("shape.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Shape"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|VariantEnum(
      #|  [
      #|    (
      #|      { source_name: "Circle", name: "Circle" },
      #|      Multi([("radius", Simple("Double"))], true),
      #|    ),
      #|    (
      #|      { source_name: "Rect", name: "Rect" },
      #|      Multi(
      #|        [("width", Simple("Double")), ("height", Simple("Double"))],
      #|        true,
      #|      ),
      #|    ),
      #|  ],
      #|)
    ),
  )
}

///|
test "multiple types in one file" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Point {
    #|  x : Double
    #|  y : Double
    #|}
    #|
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Color {
    #|  Red
    #|  Green
    #|  Blue
    #|}
  let types = parse_value_types([("types.mbt", content)])
  debug_inspect(types.length(), content="2")
  debug_inspect(
    types[0].name,
    content=(
      #|"Point"
    ),
  )
  debug_inspect(
    types[0].kind,
    content="Record([(\"x\", Simple(\"Double\")), (\"y\", Simple(\"Double\"))])",
  )
  debug_inspect(
    types[1].name,
    content=(
      #|"Color"
    ),
  )
  debug_inspect(
    types[1].kind,
    content=(
      #|SimpleEnum(
      #|  [
      #|    { source_name: "Red", name: "Red" },
      #|    { source_name: "Green", name: "Green" },
      #|    { source_name: "Blue", name: "Blue" },
      #|  ],
      #|)
    ),
  )
}

///|
test "types across multiple files" {
  let file1 =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Point {
    #|  x : Double
    #|  y : Double
    #|}
  let file2 =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Direction {
    #|  North
    #|  South
    #|  East
    #|  West
    #|}
  let types = parse_value_types([("point.mbt", file1), ("direction.mbt", file2)])
  debug_inspect(types.length(), content="2")
  debug_inspect(
    types[0].name,
    content=(
      #|"Point"
    ),
  )
  debug_inspect(
    types[0].kind,
    content="Record([(\"x\", Simple(\"Double\")), (\"y\", Simple(\"Double\"))])",
  )
  debug_inspect(
    types[1].name,
    content=(
      #|"Direction"
    ),
  )
  debug_inspect(
    types[1].kind,
    content=(
      #|SimpleEnum(
      #|  [
      #|    { source_name: "North", name: "North" },
      #|    { source_name: "South", name: "South" },
      #|    { source_name: "East", name: "East" },
      #|    { source_name: "West", name: "West" },
      #|  ],
      #|)
    ),
  )
}

///|
test "parse struct with tuple field" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct PairHolder {
    #|  pair : (String, Int)
    #|  triple : (String, Int, Bool)
    #|}
  let types = parse_value_types([("pair.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"PairHolder"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|Record(
      #|  [
      #|    ("pair", ([Simple("String"), Simple("Int")])),
      #|    ("triple", ([Simple("String"), Simple("Int"), Simple("Bool")])),
      #|  ],
      #|)
    ),
  )
}

///|
test "parse struct with cross-package type field" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Order {
    #|  id : UInt64
    #|  status : @types.OrderStatus
    #|  items : Array[@types.Item]
    #|  note : @types.Note?
    #|}
  let types = parse_value_types([("order.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Order"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|Record(
      #|  [
      #|    ("id", Simple("UInt64")),
      #|    ("status", Simple("@types.OrderStatus")),
      #|    ("items", List(Simple("@types.Item"))),
      #|    ("note", Optional(Simple("@types.Note"))),
      #|  ],
      #|)
    ),
  )
}

///|
test "parse variant enum with cross-package payload" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Event {
    #|  Created(@types.Info)
    #|  Updated(@types.Info, @types.Metadata)
    #|  Deleted
    #|}
  let types = parse_value_types([("event.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Event"
    ),
  )
  debug_inspect(
    types[0].kind,
    content=(
      #|VariantEnum(
      #|  [
      #|    (
      #|      { source_name: "Created", name: "Created" },
      #|      Single(Simple("@types.Info")),
      #|    ),
      #|    (
      #|      { source_name: "Updated", name: "Updated" },
      #|      Multi(
      #|        [
      #|          ("field0", Simple("@types.Info")),
      #|          ("field1", Simple("@types.Metadata")),
      #|        ],
      #|        false,
      #|      ),
      #|    ),
      #|    ({ source_name: "Deleted", name: "Deleted" }, None),
      #|  ],
      #|)
    ),
  )
}

///|
test "parse_multimodal_enum" {
  let content =
    #|///|
    #|#derive.multimodal
    #|pub(all) enum TextOrImage {
    #|  Text(String)
    #|  Image(Bytes)
    #|}
  let result = parse_multimodal_enums([("test.mbt", content)])
  debug_inspect(
    result,
    content=(
      #|[
      #|  {
      #|    name: "TextOrImage",
      #|    variants: [("Text", Simple("String")), ("Image", Simple("Bytes"))],
      #|  },
      #|]
    ),
  )
}

///|
test "non-annotated types are skipped" {
  let content =
    #|///|
    #|pub(all) struct Internal {
    #|  x : Int
    #|}
    #|
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Public {
    #|  name : String
    #|}
    #|
    #|///|
    #|pub(all) enum Status {
    #|  Active
    #|  Inactive
    #|}
  let types = parse_value_types([("mixed.mbt", content)])
  debug_inspect(types.length(), content="1")
  debug_inspect(
    types[0].name,
    content=(
      #|"Public"
    ),
  )
  debug_inspect(
    types[0].kind,
    content="Record([(\"name\", Simple(\"String\"))])",
  )
}

///|
test "parse_value_types rejects multimodal in golem_schema payload" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) struct Wrapper {
    #|  data : @multimodal.Multimodal[Foo]
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_value_types([("w.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Multimodal type is not allowed in field 'data' of #derive.golem_schema type 'Wrapper'; multimodal is only supported as a direct agent method parameter or return type"))
    ),
  )
}

///|
test "parse_value_types rejects multimodal nested in golem_schema variant" {
  let content =
    #|///|
    #|#derive.golem_schema
    #|pub(all) enum Shape {
    #|  Tagged(Array[@multimodal.Multimodal[Foo]])
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_value_types([("s.mbt", content)])
  })
  debug_inspect(
    result,
    content=(
      #|Err(AgentParseError("Multimodal type is not allowed in field 'Tagged' of #derive.golem_schema type 'Shape'; multimodal is only supported as a direct agent method parameter or return type"))
    ),
  )
}

///|
test "golem_schema record field rejects Principal, Caller and TokenProvenance" {
  for
    ty in [
      "@common.Principal", "@agents.Caller", "TokenProvenance", "Array[@agentCommon.Principal]",
      "@tool.Principal?",
    ] {
    let content = "#derive.golem_schema\npub(all) struct Holder {\n  who : \{ty}\n}\n"
    let result = capture_agent_parse_error(fn() raise AgentParseError {
      parse_value_types([("holder.mbt", content)]) |> ignore
    })
    match result {
      Err(AgentParseError(msg)) => {
        assert_true(
          msg.contains("Field 'who' of #derive.golem_schema type 'Holder'"),
        )
        assert_true(msg.contains(live_value_message))
      }
      Ok(_) =>
        abort("expected a live value in a value type to be refused: " + ty)
    }
  }
}

///|
test "golem_schema variant payload rejects a live value" {
  let content =
    #|#derive.golem_schema
    #|pub(all) enum Who {
    #|  Named(@common.Principal)
    #|}
  let result = capture_agent_parse_error(fn() raise AgentParseError {
    parse_value_types([("who.mbt", content)]) |> ignore
  })
  assert_true(result is Err(_))
}

///|
test "explicit sum authoring rejects incompatible kinds and missing rules" {
  for
    source in [
      "#derive.golem_schema(kind=\"enum\")\nenum Value { Payload(String) }", "#derive.golem_schema(kind=\"invalid\")\nenum Value { Empty }",
      "#derive.golem_schema(kind=\"variant\")\nstruct Value { value : String }",
      "#derive.golem_schema(kind=\"union\")\nenum Value { Payload(String) }", "#derive.golem_schema(kind=\"union\")\nenum Value {\n#derive.union_case(prefix=\"a\")\nEmpty\n}",
      "#derive.golem_schema\nenum Value {\n#derive.union_case(prefix=\"a\")\nPayload(String)\n}",
      "#derive.golem_schema(kind=\"union\")\nenum Value {\n#derive.union_case(prefix=\"a\", suffix=\"z\")\nPayload(String)\n}",
      "#derive.golem_schema(kind=\"union\")\nenum Value {\n#derive.union_case(prefix=\"a\", literal=\"x\")\nPayload(String)\n}",
    ] {
    let result = capture_agent_parse_error(fn() raise AgentParseError {
      parse_value_types([("invalid.mbt", source)]) |> ignore
    })
    assert_true(result is Err(_), msg=source)
  }
}
