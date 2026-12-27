///|
extern "wasm" fn accepted_id_buffer(ptr : Int32, size : Int32) = "golem:test" "push-permission-host-buffer"

///|
fn prepare_accepted_id() -> Unit {
  accepted_id_buffer(@gen.mbt_ffi_cabi_realloc(0, 0, 2, 12), 12)
}

///|
test "pending trigger and schedule retain a dropped client through success error and cancellation" {
  for scheduled in [false, true] {
    for mode in [12, 13, 14] {
      reset_tool_client_resource_drop_counts()
      set_tool_client_host_mode(mode)
      defer set_tool_client_host_mode(0)
      run_tool_client_stream_async(() => {
        let client = ToolClient::new("sample")
        let decode_error = fn(_, _) -> Result[NoToolError, String]? { None }
        if mode == 12 {
          prepare_accepted_id()
        }
        if mode == 13 {
          accepted_id_buffer(@gen.mbt_ffi_cabi_realloc(0, 0, 2, 128), 128)
        }
        let (entered, signal) = @async-core.Future::new()
        @async-core.with_task_group(group => {
          let call = group.spawn(() => {
            ignore(signal.complete(()))
            if scheduled {
              client.schedule_wire(
                { seconds: 123L, nanoseconds: 0U, },
                [],
                empty_tool_input(),
                decode_error,
                decode_wire_result_empty,
              )
            } else {
              client.trigger_wire(
                [],
                empty_tool_input(),
                None,
                decode_error,
                decode_wire_result_empty,
              )
            }
          })
          entered.get()
          assert_eq(client.active.val, 1)
          client.drop()
          assert_eq(tool_client_host_count(14), 0)
          if mode == 14 {
            call.cancel()
            try call.wait() catch {
              @async-core.TaskCancelled::TaskCancelled => ()
              error =>
                fail("acceptance cancellation changed category: \{repr(error)}")
            } noraise {
              _ => fail("cancelled acceptance completed")
            }
          } else {
            match call.wait() {
              Ok(handle) => {
                assert_eq(mode, 12)
                handle.drop()
              }
              Err(Rpc(Cancelled(_))) => assert_eq(mode, 13)
              _ => fail("unexpected acceptance result")
            }
          }
          assert_eq(client.active.val, 0)
          assert_eq(tool_client_host_count(14), 1)
          let rejected = if scheduled {
            client.schedule_wire(
              { seconds: 123L, nanoseconds: 0U, },
              [],
              empty_tool_input(),
              decode_error,
              decode_wire_result_empty,
            )
          } else {
            client.trigger_wire(
              [],
              empty_tool_input(),
              None,
              decode_error,
              decode_wire_result_empty,
            )
          }
          assert_true(rejected is Err(Rpc(Protocol("tool client was dropped"))))
          assert_eq(tool_client_host_count(11), 1)
        })
      })
    }
  }
}

///|
test "accepted tool trigger and schedule preserve host IDs and independent observation" {
  reset_tool_client_resource_drop_counts()
  set_tool_client_host_mode(11)
  defer set_tool_client_host_mode(0)
  run_tool_client_stream_async(() => {
    let client = ToolClient::new("sample")
    defer client.drop()
    let decode_error = fn(_, _) -> Result[NoToolError, String]? { None }
    prepare_accepted_id()
    let handle = match
      client.trigger_wire(
        [],
        empty_tool_input(),
        None,
        decode_error,
        decode_wire_result_empty,
      ) {
      Ok(handle) => handle
      Err(_) => fail("trigger was not accepted")
    }
    let id = handle.id()
    assert_eq(id.owner(), @rpc.InvocationOwner::Tool("sample"))
    assert_eq(id.agent_id(), None)
    assert_eq(id.to_wit().id, { high_bits: 17UL, low_bits: 29UL, })
    assert_eq(@rpc.InvocationId::parse(id.to_string()), id)
    assert_true(handle.await_result() is Ok(_))
    assert_false(handle.cancel())
    assert_true(handle.await_result() is Ok(_))
    handle.drop()
    prepare_accepted_id()
    let restored = get_invocation(id, decode_error, decode_wire_result_empty)
    assert_eq(restored.id(), id)
    assert_eq(restored.status(), @rpc.InvocationStatus::Completed)
    assert_true(restored.await_result() is Ok(_))
    restored.drop()
    set_tool_client_host_mode(10)
    prepare_accepted_id()
    let scheduled = match
      client.schedule_wire(
        { seconds: 123L, nanoseconds: 456U, },
        [],
        empty_tool_input(),
        decode_error,
        decode_wire_result_empty,
      ) {
      Ok(handle) => handle
      Err(_) => fail("schedule was not accepted")
    }
    assert_eq(scheduled.status(), @rpc.InvocationStatus::Scheduled)
    assert_true(scheduled.cancel())
    assert_false(scheduled.cancel())
    assert_eq(scheduled.status(), @rpc.InvocationStatus::Cancelled)
    accepted_id_buffer(@gen.mbt_ffi_cabi_realloc(0, 0, 2, 128), 128)
    assert_true(
      scheduled.await_result()
      is Err(Rpc(Cancelled("invocation was cancelled"))),
    )
    scheduled.drop()
  })
  assert_eq(tool_client_host_count(11), 2)
  assert_eq(tool_client_host_count(12), 1)
  assert_eq(tool_client_host_count(13), 3)
  assert_eq(tool_client_host_count(8), 0)
}

///|
test "shared tool outcomes retain declared errors and release wrong agent payloads" {
  let payload : @types.TypedSchemaValue = {
    graph: { type_nodes: [], defs: [], root: 0, },
    value: @schema.into_wire("declared payload"),
  }
  let decoded : ToolError[String] = map_wire_rpc_error(
    @types.RemoteToolError(@types.CustomError({ name: "broken", payload, })),
    fn(name, payload) {
      if name != "broken" {
        return Some(Err("wrong declared error name"))
      }
      Some(
        Ok(
          @schema.from_wire(payload.value) catch {
            error => return Some(Err(repr(error)))
          },
        ),
      )
    },
  )
  assert_true(decoded is Tool("declared payload"))
  reset_tool_client_resource_drop_counts()
  let wrong : Result[Unit, ToolError[NoToolError]] = decode_invocation_output(
    @types.Agent(
      Some({
        value_nodes: [@types.SecretValue(@types.Secret::Secret(42))],
        root: 0,
      }),
    ),
    decode_wire_result_empty,
  )
  assert_true(wrong is Err(Rpc(Protocol(_))))
  assert_eq(tool_client_host_count(0), 1)
}

///|
test "model accepted error adapters release rejected and unknown permission cards" {
  for declared in [false, true] {
    reset_tool_client_resource_drop_counts()
    let raw = @types.PermissionCard::PermissionCard(880)
    let payload : @types.TypedSchemaValue = {
      graph: @model.schema_graph_to_wit({
        defs: [],
        root: @model.schema_type(String),
      }),
      value: { root: 0, value_nodes: [@types.PermissionCardHandle(raw)], },
    }
    let error : ToolError[String] = model_accepted_error(
      UnknownToolError("broken", payload),
      fn(_, _) { if declared { Some(Err("malformed")) } else { None } },
    )
    assert_false(@card.is_held(raw))
    if declared {
      assert_true(error is Rpc(Protocol("malformed")))
    } else {
      guard error is UnknownToolError("broken", payload) else {
        fail("unknown model error did not retain its payload")
      }
      @schema.WireReader::new(payload.value).abort()
    }
    assert_eq(tool_client_host_count(2), 1)
  }
}

///|
test "accepted outer tool errors dispatch through trigger schedule reconstruction and map" {
  for route in 0..<3 {
    for declared in [false, true] {
      reset_tool_client_resource_drop_counts()
      set_tool_client_host_mode(11)
      defer set_tool_client_host_mode(0)
      run_tool_client_stream_async(() => {
        let client = ToolClient::new("sample")
        defer client.drop()
        let decode_error = fn(
          name : String,
          payload : @types.TypedSchemaValue,
        ) -> Result[String, String]? {
          if !declared {
            return None
          }
          let valid = name == "broken" &&
            payload.value.value_nodes[0]
            is @types.SecretValue(@types.Secret(42))
          @schema.WireReader::new(payload.value).abort()
          Some(
            if valid {
              Ok("declared secret error")
            } else {
              Err("wrong custom error payload")
            },
          )
        }
        prepare_accepted_id()
        let handle = if route == 1 {
          client
          .schedule_wire(
            { seconds: 123L, nanoseconds: 0U, },
            [],
            empty_tool_input(),
            decode_error,
            decode_wire_result_empty,
          )
          .unwrap()
        } else {
          client
          .trigger_wire(
            [],
            empty_tool_input(),
            None,
            decode_error,
            decode_wire_result_empty,
          )
          .unwrap()
        }
        let handle = if route == 2 {
          let id = handle.id()
          handle.drop()
          prepare_accepted_id()
          get_invocation(id, decode_error, decode_wire_result_empty)
        } else {
          handle
        }
        let handle = handle.map(result => result.map(_ => 42))
        defer handle.drop()
        tool_client_reply_secret()
        set_tool_client_host_mode(15)
        accepted_id_buffer(@gen.mbt_ffi_cabi_realloc(0, 0, 2, 128), 128)
        match handle.await_result() {
          Err(Tool(message)) => {
            assert_true(declared)
            assert_eq(message, "declared secret error")
          }
          Err(UnknownToolError(name, payload)) => {
            assert_false(declared)
            assert_eq(name, "broken")
            assert_true(
              payload.value.value_nodes[0]
              is @types.SecretValue(@types.Secret(42)),
            )
            assert_eq(tool_client_host_count(0), 0)
            @schema.WireReader::new(payload.value).abort()
          }
          _ => fail("outer RPC failure did not use the tool error decoder")
        }
        assert_eq(tool_client_host_count(0), 1)
      })
    }
  }
}

///|
test "handles share a declared result and release one that a handle owns" {
  for owned in [false, true] {
    reset_tool_client_resource_drop_counts()
    set_tool_client_host_mode(16)
    defer set_tool_client_host_mode(0)
    let graph : @types.SchemaGraph = { type_nodes: [], defs: [], root: 7, }
    let expected = if owned {
      @rpc.ToolResultDecoder::for_handle(() => Some(graph))
    } else {
      @rpc.ToolResultDecoder::new(() => Some(graph))
    }
    let id = @rpc.InvocationId::parse(
      "tool:sample.00000000-0000-0011-0000-00000000001d",
    )
    run_tool_client_stream_async(() => {
      for _ in 0..<2 {
        prepare_accepted_id()
        let handle : @rpc.Invocation[Result[Unit, ToolError[NoToolError]]] = get_invocation(
          id,
          fn(_, _) { None },
          result => {
            guard result.result is Some(value) else {
              return Err(tool_protocol_error("no value"))
            }
            let valid = value.graph.root == 7 &&
              value.value.value_nodes[0]
              is @types.SecretValue(@types.Secret(42))
            @schema.WireReader::new(value.value).abort()
            if valid {
              Ok(())
            } else {
              Err(tool_protocol_error("wrong value"))
            }
          },
          expected=Some(expected),
        )
        for _ in 0..<2 {
          tool_client_reply_secret()
          assert_true(handle.await_result() is Ok(_))
        }
        handle.drop()
      }
    })
    assert_eq(tool_client_host_count(0), 4)
    assert_eq(tool_client_host_count(15), if owned { 2 } else { 1 })
    assert_eq(tool_client_host_count(16), if owned { 2 } else { 0 })
  }
}
