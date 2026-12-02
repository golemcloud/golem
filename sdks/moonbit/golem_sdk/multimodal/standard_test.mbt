// Round-trip tests for the standard multimodal value and the task update on
// the schema-model and wire paths.

///|
fn every_part() -> Standard {
  let metadata : Map[String, Json] = { "lang": "en", "score": 3 }
  Standard::new([
    Part::text("plain"),
    Part::text(
      "# notes",
      media_type="text/markdown",
      filename="notes.md",
      metadata~,
    ),
    Part::binary(b"\x00\xff\x07", "image/png"),
    Part::url("https://example.com/a.pdf", filename="a.pdf"),
    Part::data({ "pages": 3 }),
    Part::data(Json::null(), metadata=Map([])),
  ])
}

///|
fn updates() -> Array[TaskUpdate] {
  [
    TaskUpdate::progress([Part::text("working")]),
    TaskUpdate::artifact("a", [Part::text("1")]),
    TaskUpdate::artifact("b", [Part::text("2")], append=true),
    TaskUpdate::artifact("c", [Part::text("3")], last=true),
    TaskUpdate::artifact("d", [], append=true, last=true),
  ]
}

///|
fn[
  T : @schema.IntoSchema + @schema.FromSchema + @schema.IntoWire + @schema.FromWire + @schema.WireSchema + Eq + Debug,
] round_trips(
  value : T,
  root : @model.SchemaType,
) -> Unit raise {
  let graph = @schema.into_schema_graph(
    (@schema.type_tag() : @schema.TypeTag[T]),
  )
  assert_eq(graph.root, root)
  assert_eq(@model.validate_graph(graph).length(), 0)
  let schema_value = @schema.IntoSchema::to_value(value)
  let decoded : T = @schema.FromSchema::from_value(schema_value)
  assert_eq(decoded, value)
  let wire = @schema.into_wire(value)
  assert_eq(wire, @model.schema_value_to_wit(schema_value))
  let from_wire : T = @schema.from_wire(wire)
  assert_eq(from_wire, value)
  let wire_graph = @schema.wire_schema(
    (@schema.type_tag() : @schema.TypeTag[T]),
  )
  assert_eq(@model.schema_graph_from_wit(wire_graph), graph)
}

///|
test "every part kind round-trips, keeping absent and empty metadata apart" {
  let value = every_part()
  round_trips(value, @model.standard_multimodal_type())
  let decoded : Standard = @schema.FromSchema::from_value(
    @schema.IntoSchema::to_value(value),
  )
  assert_eq(decoded.parts[4].annotations().metadata, None)
  assert_eq(decoded.parts[5].annotations().metadata, Some(Map([])))
}

///|
test "every task update case and flag combination round-trips" {
  for update in updates() {
    round_trips(update, @model.task_update_type())
  }
}

///|
test "a value of another shape is rejected" {
  let wrong : Standard? = Some(
    @schema.FromSchema::from_value(@model.SchemaValue::String("x")),
  ) catch {
    _ => None
  }
  assert_true(wrong is None)
  let wrong_wire : TaskUpdate? = Some(@schema.from_wire(@schema.into_wire("x"))) catch {
    _ => None
  }
  assert_true(wrong_wire is None)
}
