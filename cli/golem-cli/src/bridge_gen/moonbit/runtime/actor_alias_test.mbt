///|
test "actor external runtime aliases preserve record representation" {
  let id : @runtime.ActorId = {
    component_id: "component",
    agent_id: "Counter()",
  }
  let old : @runtime.AgentId = id
  assert_eq(id.agent_id, old.agent_id)
  let config : @runtime.ActorConfigEntry = {
    path: ["key"],
    value: Json::string("value"),
  }
  let old_config : @runtime.AgentConfigEntry = config
  assert_eq(old_config.path, ["key"])
  let response : @runtime.CreateActorResponse = {
    agent_id: id,
    component_revision: None,
  }
  let old_response : @runtime.CreateAgentResponse = response
  assert_eq(old_response.agent_id.agent_id, id.agent_id)
}
