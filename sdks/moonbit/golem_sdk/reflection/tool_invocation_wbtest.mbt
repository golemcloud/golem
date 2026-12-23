///|
extern "wasm" fn reflected_acceptance_mode(mode : Int32) = "golem:test" "set-tool-host-mode"

///|
extern "wasm" fn reflected_invocation_buffer(ptr : Int32, size : Int32) = "golem:test" "push-permission-host-buffer"

///|
fn prepare_reflected_invocation_id() -> Unit {
  reflected_invocation_buffer(@gen.mbt_ffi_cabi_realloc(0, 0, 2, 12), 12)
}

///|
test "reflected tool acceptance and reconstruction reuse the shared invocation" {
  reflected_acceptance_mode(11)
  defer reflected_acceptance_mode(0)
  let command = sample_tool().command(["run"])
  let input = expect_packed_json(command, { "message": "hello" })
  @test_support.run_async(() => {
    prepare_reflected_invocation_id()
    let triggered = match command.trigger_value(input) {
      Ok(handle) => handle
      Err(_) => fail("reflected trigger was not accepted")
    }
    let id = triggered.id()
    assert_eq(id.owner(), @rpc.InvocationOwner::Tool("sample"))
    assert_eq(triggered.status(), @rpc.InvocationStatus::Completed)
    assert_false(triggered.cancel())
    triggered.drop()
    prepare_reflected_invocation_id()
    let restored = command.get_invocation(id)
    assert_eq(restored.id(), id)
    assert_eq(restored.status(), @rpc.InvocationStatus::Completed)
    restored.drop()
    reflected_acceptance_mode(10)
    prepare_reflected_invocation_id()
    let scheduled = match
      command.schedule_value({ seconds: 123L, nanoseconds: 456U, }, input) {
      Ok(handle) => handle
      Err(_) => fail("reflected schedule was not accepted")
    }
    assert_eq(scheduled.status(), @rpc.InvocationStatus::Scheduled)
    assert_true(scheduled.cancel())
    scheduled.drop()
  })
}

///|
test "reflected declared error rejection releases lifted permission cards" {
  @test_support.reset_resource_drop_counts()
  let base = sample_tool().command(["run"])
  let body = base.body.unwrap()
  let command : ToolCommand = {
    ..base,
    body: Some({
      ..body,
      errors: [
        {
          name: "broken",
          doc: { summary: "", description: "", examples: [], },
          kind: @toolCommon.ErrorKind::RUNTIME_ERROR,
          exit_code: b'\x01',
          payload: Some(0),
        },
      ],
    }),
  }
  let raw = @types.PermissionCard::PermissionCard(871)
  let payload : @types.TypedSchemaValue = {
    graph: @model.schema_graph_to_wit({
      defs: [],
      root: @model.schema_type(String),
    }),
    value: { root: 0, value_nodes: [@types.PermissionCardHandle(raw)], },
  }
  assert_true(command.wire_error_decoder()("broken", payload) is Some(Err(_)))
  assert_false(@card.is_held(raw))
  assert_eq(
    @test_support.resource_drop_count(@test_support.PERMISSION_CARD_DROPS),
    1,
  )
}

///|
test "unknown reflected errors leave permission cards in their original wire tree" {
  @test_support.reset_resource_drop_counts()
  let command = sample_tool().command(["run"])
  let raw = @types.PermissionCard::PermissionCard(872)
  let payload : @types.TypedSchemaValue = {
    graph: @model.schema_graph_to_wit({
      defs: [],
      root: @model.schema_type(String),
    }),
    value: { root: 0, value_nodes: [@types.PermissionCardHandle(raw)], },
  }
  assert_true(command.wire_error_decoder()("unknown", payload) is None)
  assert_false(@card.is_held(raw))
  assert_eq(
    @test_support.resource_drop_count(@test_support.PERMISSION_CARD_DROPS),
    0,
  )
  @schema.WireReader::new(payload.value).abort()
  assert_eq(
    @test_support.resource_drop_count(@test_support.PERMISSION_CARD_DROPS),
    1,
  )
}
