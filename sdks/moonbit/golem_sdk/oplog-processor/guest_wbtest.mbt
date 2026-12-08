///|
priv struct FixtureConfig {}

///|
impl @config.WireConfigField for FixtureConfig with fn append_wire_entries(
  encoder,
  path,
) {
  let tags : @schema.TypeTag[Array[String]] = @schema.type_tag()
  let entries = @config.wire_local_entry(
    encoder,
    tags,
    path + ["settings", "tags"],
    default_value="[\"default-tag\"]",
  )
  let name : @schema.TypeTag[String] = @schema.type_tag()
  entries.append(@config.wire_local_entry(encoder, name, path + ["name"]))
  entries
}

///|
test "installation schema shares the field type pool and preserves defaults" {
  let tag : @schema.TypeTag[FixtureConfig] = @schema.type_tag()
  let { schema, fields, } = installation_config_schema(tag)
  assert_eq(schema.type_nodes[schema.root].body, @types.RecordType([]))
  assert_eq(fields.map(field => field.path), [["settings", "tags"], ["name"]])
  guard schema.type_nodes[fields[0].value_type].body is @types.ListType(item) else {
    fail("expected a list type at the settings.tags field index")
  }
  assert_eq(schema.type_nodes[item].body, @types.StringType)
  guard fields[0].default_value is Some(default_value) else {
    fail("expected the source default on settings.tags")
  }
  let decoded : Array[String] = @schema.from_wire(default_value)
  assert_eq(decoded, ["default-tag"])
  assert_eq(schema.type_nodes[fields[1].value_type].body, @types.StringType)
  assert_eq(fields[1].default_value, None)
}

///|
test "installation schema rejects secret fields" {
  let tag : @schema.TypeTag[@config.Secret[String]] = @schema.type_tag()
  try installation_config_schema(tag) catch {
    @common.AgentError::InvalidInput(message) =>
      assert_true(
        message.has_prefix("oplog processor installation config must be static"),
      )
    error => fail("unexpected error: " + repr(error))
  } noraise {
    _ => fail("a secret must not be declared as static installation config")
  }
}
