///|
test "actor external runtime aliases preserve record representation" {
  let id : @runtime.ActorId = { uuid: @runtime.Uuid::from_bits(1, 2) }
  let old : @runtime.AgentId = id
  assert_eq(id.uuid, old.uuid)
  let config : @runtime.ActorConfigEntry = {
    path: ["key"],
    value: Json::string("value"),
  }
  let old_config : @runtime.AgentConfigEntry = config
  assert_eq(old_config.path, ["key"])
  let reference : @runtime.ActorReference = {
    agent_id: id,
    agent_fingerprint: "fingerprint",
  }
  let old_reference : @runtime.AgentReference = reference
  assert_eq(old_reference.agent_fingerprint, "fingerprint")
}
