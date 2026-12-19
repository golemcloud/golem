///|
test "native typed results decode once across get and collection" {
  set_tool_client_host_mode(2)
  defer set_tool_client_host_mode(0)
  run_tool_client_stream_async(() => {
    let client = ToolClient::new("terminal-test")
    defer client.drop()
    let raw = start_output_invocation(client)
    let decoded = Ref(0)
    let typed = match
      typed_invocation(raw, true, false, fn(_) {
        decoded.val += 1
        Ok(decoded.val)
      }) {
      Ok(typed) => typed
      Err(_) => fail("failed to create typed invocation")
    }
    assert_true(typed.get() is Ok(1))
    typed.cancel()
    assert_true(typed.get() is Ok(1))
    assert_true(typed.collect().result is Ok(1))
    assert_eq(decoded.val, 1)
    typed.drop()
  })
}

///|
test "a cancelled result waiter leaves the native operation and sibling waiter running" {
  reset_tool_client_resource_drop_counts()
  set_tool_client_host_mode(4)
  defer set_tool_client_host_mode(0)
  tool_client_reply_secret()
  run_tool_client_stream_async(() => {
    let client = ToolClient::new("terminal-test")
    let invocation = start_output_invocation(client)
    client.drop()
    @async-core.with_task_group(group => {
      let waiter = group.spawn(() => invocation.get())
      let (turn, signal) = @async-core.Future::new()
      group.spawn_bg(() => ignore(signal.complete(())))
      turn.get()
      waiter.cancel()
      try waiter.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        error => fail("unexpected waiter error: \{repr(error)}")
      } noraise {
        _ => fail("waiter was not cancelled")
      }
      assert_eq(tool_client_host_count(9), 0)
    })
    match invocation.get() {
      Ok(result) =>
        @schema.WireReader::new(result.result.unwrap().value).abort()
      Err(_) => fail("waiter cancellation changed the native result")
    }
    invocation.drop()
  })
  assert_eq(tool_client_host_count(0), 1)
  assert_eq(tool_client_host_count(8), 1)
  assert_eq(tool_client_host_count(9), 0)
  assert_eq(tool_client_host_count(10), 1)
}

///|
test "cancelled nested tool input releases unstarted sibling producers" {
  reset_tool_client_resource_drop_counts()
  let cleaned = [0, 0]
  let started = [false, false]
  run_tool_client_stream_async(() => {
    set_tool_client_stream_host_mode(3)
    defer set_tool_client_stream_host_mode(0)
    fn source(index : Int32) -> @schema.AgentStream[Int32] {
      @schema.AgentStream::produce(
        writer => {
          started[index] = true
          writer.close()
        },
        on_unstarted_drop=() => cleaned[index] += 1,
      )
    }
    let input = @schema.try_into_typed_schema_value((source(0), [source(1)]))
    let (entered, signal) = @async-core.Future::new()
    @async-core.with_task_group(group => {
      let call = group.spawn(() => {
        ignore(signal.complete(()))
        let result : Result[InvocationResult, ToolError[NoToolError]] = invoke_and_await(
          @toolHost.ToolRpc::ToolRpc(151),
          [],
          input,
          None,
          fn(_, _) { None },
        )
        result
      })
      entered.get()
      call.cancel()
      try call.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        error => fail("nested tool input changed cancellation: \{repr(error)}")
      } noraise {
        _ => fail("cancelled encoding completed")
      }
    })
  })
  assert_eq(started, [false, false])
  assert_eq(cleaned, [1, 1])
}

///|
test "prehost model encoding cancellation closes required and optional stdin once" {
  for
    (optional, source_backed) in [
      (false, false),
      (true, false),
      (false, true),
      (true, true),
    ] {
    let cleaned = Ref(0)
    let started = Ref(false)
    let sync_closed = Ref(0)
    run_tool_client_stream_async(() => {
      set_tool_client_stream_host_mode(3)
      defer set_tool_client_stream_host_mode(0)
      let structured : @schema.AgentStream[Int32] = @schema.AgentStream::produce(writer => {
          writer.close()
        },
      )
      let input = @schema.try_into_typed_schema_value(structured)
      let stdin : @async-core.Stream[Byte] = if source_backed {
        @async-core.Stream::from_source(
          _ => {
            started.val = true
            None
          },
          () => {
            @async-core.with_task_group(group => {
              let (turn, signal) = @async-core.Future::new()
              group.spawn_bg(() => ignore(signal.complete(())))
              turn.get()
            })
            cleaned.val += 1
          },
          () => sync_closed.val += 1,
        )
      } else {
        @async-core.Stream::produce(
          sink => {
            started.val = true
            sink.close()
          },
          on_unstarted_drop=() => cleaned.val += 1,
        )
      }
      let (entered, signal) = @async-core.Future::new()
      @async-core.with_task_group(group => {
        let encode = group.spawn(() => {
          ignore(signal.complete(()))
          errdefer {
            input.value.rollback_input_resources(@model_host.resource_drops())
            if optional {
              let optional_stdin = Some(stdin)
              if optional_stdin is Some(stream) {
                @async-core.protect_from_cancel(() => stream.drop())
              }
            } else {
              @async-core.protect_from_cancel(() => stdin.drop())
            }
          }
          @model.typed_schema_value_to_wit_async(input)
        })
        entered.get()
        encode.cancel()
        try encode.wait() catch {
          @async-core.TaskCancelled::TaskCancelled => ()
          error => fail("prehost cancellation changed category: \{repr(error)}")
        } noraise {
          _ => fail("cancelled prehost encoding completed")
        }
      })
    })
    assert_false(started.val)
    assert_eq(cleaned.val, 1)
    assert_eq(sync_closed.val, 0)
  }
}
