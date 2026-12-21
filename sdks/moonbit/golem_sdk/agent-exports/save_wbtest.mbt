///|
/// An instance of an agent type with the given snapshotting and no snapshot
/// hooks.
fn hookless_instance(
  snapshotting : @common.Snapshotting,
) -> @agents.AgentInstance raise {
  let def : @agents.AgentTypeDef = {
    type_name: "HooklessAgent",
    kind: REGULAR,
    description: "",
    source_language: "moonbit",
    constructor_: { name: None, description: "", prompt_hint: None, input: [], },
    methods: [],
    dependencies: [],
    mode: DURABLE,
    http_mount: None,
    snapshotting,
    a2a: None,
    config: [],
  }
  let agent = LoadTestAgent::{
    agent_id: "",
    agent_type: "HooklessAgent",
    name: "",
    count: 0U,
    state: b"",
  }
  {
    name: "HooklessAgent",
    agent_type: def.to_agent_type(),
    interface: agent,
    snapshottable: None,
    snapshot_format: None,
    multipart_snapshottable: None,
  }
}

///|
test "save declines for a runtime image agent type without snapshot hooks" {
  let image = hookless_instance(
    Enabled({ trigger: Default, kind: Some(RUNTIME_IMAGE), }),
  )
  let application = hookless_instance(
    Enabled({ trigger: Default, kind: Some(APPLICATION), }),
  )
  let server_default = hookless_instance(
    Enabled({ trigger: Default, kind: None, }),
  )
  let disabled = hookless_instance(Disabled)
  @test_support.run_async(async fn() {
    assert_eq(
      save_instance(Some(image)),
      Err(
        "agent type 'HooklessAgent' has no snapshot hooks, so it can only have runtime image snapshots",
      ),
    )
    for instance in [application, server_default, disabled] {
      guard save_instance(Some(instance)) is Ok({ payload, .. }) &&
        payload.length() == 0 else {
        fail(
          "a hookless agent without runtime image snapshots must save an empty snapshot",
        )
      }
    }
  })
}
