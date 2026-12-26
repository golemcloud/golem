///|
test "messages round-trip with their kind on the model and wire paths" {
  let graph = @schema.into_schema_graph(
    (@schema.type_tag() : @schema.TypeTag[Message]),
  )
  assert_eq(graph.root.metadata.role, Some(message_role))
  assert_eq(@model.validate_graph(graph).length(), 0)
  let wire_graph = @schema.wire_schema(
    (@schema.type_tag() : @schema.TypeTag[Message]),
  )
  assert_eq(@model.schema_graph_from_wit(wire_graph), graph)
  for
    message in [
      Message::Text("hello"),
      Text(""),
      Binary(b"\x00\x9f\xff"),
      Binary(b""),
      Binary(b"valid utf-8"),
    ] {
    let value = @schema.IntoSchema::to_value(message)
    let decoded : Message = @schema.FromSchema::from_value(value)
    assert_eq(decoded, message)
    let wire = @schema.into_wire(message)
    assert_eq(wire, @model.schema_value_to_wit(value))
    let from_wire : Message = @schema.from_wire(wire)
    assert_eq(from_wire, message)
  }
}
