///|
fn run_agent_stream_async(body : async () -> Unit) -> Unit raise {
  let mut callback = @async-core.with_waitableset(async fn() {
    body()
    @async-core.task_returned()
  })
  let mut steps = 0
  while callback != 0 {
    steps = steps + 1
    if steps > 1000 {
      fail("agent stream async test did not complete")
    }
    if (callback & 0xf) != 1 {
      fail("agent stream async test unexpectedly waited on a host event")
    }
    callback = @async-core.cb(0, 0, 0)
  }
}

///|
extern "wasm" fn reset_resource_drop_counts() = "golem:test" "reset-resource-drop-counts"

///|
extern "wasm" fn resource_drop_count(kind : Int32) -> Int32 = "golem:test" "resource-drop-count"

///|
extern "wasm" fn set_schema_value_stream_host_mode(mode : Int32) = "golem:test" "set-schema-value-stream-host-mode"

///|
fn fake_agent_stream(id : Int32) -> AgentStream[Int32] {
  {
    handle: @model.GuestSchemaValueStreamHandle::from_wrapped(
      @types.SchemaValueStream::SchemaValueStream(id),
    ),
    ended: Ref(false),
    decode: decode_wire_stream_item,
  }
}

///|
priv enum EncodeProbe {
  EncodeCapability(AgentStream[Int32])
  EncodeInvalid
}

///|
impl FromWire for EncodeProbe with fn read_wire(reader, index) {
  EncodeCapability(FromWire::read_wire(reader, index))
}

///|
impl IntoWire for EncodeProbe with fn append_wire(self, encoder) {
  match self {
    EncodeCapability(stream) => IntoWire::append_wire(stream, encoder)
    EncodeInvalid => raise WireError::Invalid("invalid stream item")
  }
}

///|
impl IntoWire for EncodeProbe with fn release_wire(self, releaser) {
  match self {
    EncodeCapability(stream) => IntoWire::release_wire(stream, releaser)
    EncodeInvalid => ()
  }
}

///|
test "typed producer closes normally and preserves order" {
  run_agent_stream_async(async fn() {
    let stream : AgentStream[Int32] = AgentStream::produce(async fn(writer) {
      assert_true(writer.write_one(1) is Accepted)
      assert_true(writer.write_all([2, 3]) is Accepted)
    })
    assert_eq(stream.read(), Some(Ok(1)))
    assert_eq(stream.read(), Some(Ok(2)))
    assert_eq(stream.read(), Some(Ok(3)))
    assert_true(stream.read() is None)
  })
}

///|
test "explicit close is idempotent and produces clean EOF" {
  run_agent_stream_async(async fn() {
    let (writer, stream) : (AgentStreamWriter[Int32], AgentStream[Int32]) = AgentStream::new()
    writer.close()
    writer.close()
    assert_true(stream.read() is None)
  })
}

///|
test "stream outcomes preserve the prefix and distinguish all terminal failures" {
  run_agent_stream_async(async fn() {
    let tag : TypeTag[Int32] = type_tag()
    let failure : @types.TypedSchemaValue = {
      graph: @model.schema_graph_to_wit(schema_graph_of_tag(tag)),
      value: into_wire(73),
    }
    let cases : Array[@types.StreamError] = [
      @types.StreamError::Failed(failure),
      @types.StreamError::Trapped("trap"),
      @types.StreamError::Cancelled,
      @types.StreamError::Abandoned,
      @types.StreamError::Interrupted("hop lost"),
      @types.StreamError::ResourceExhausted("quota"),
    ]
    for error in cases {
      let (reader, sink) = @async-core.Stream::new_with_cleanup(
        drop_wire_stream_item,
        capacity=1,
      )
      assert_true(sink.write_all([into_wire(17)][:]))
      sink.close()
      let stream : AgentStream[Int32] = AgentStream::from_reader(
        reader,
        from_value_as,
        outcome=@async-core.Future::ready(Err(error)),
      )
      assert_eq(stream.read(), Some(Ok(17)))
      assert_eq(stream.read(), Some(Err(decode_stream_error(error))))
      assert_true(stream.read() is None)
    }
    let stream : AgentStream[Int32] = AgentStream::produce(async fn(writer) {
      ignore(writer.write_one(23))
      raise StreamError::Failed(@model.TypedSchemaValue::{
        graph: schema_graph_of_tag(tag),
        value: @model.S32(91),
      })
    })
    assert_eq(stream.read(), Some(Ok(23)))
    match stream.read() {
      Some(Err(StreamError::Failed(value))) =>
        assert_eq(value.value, @model.S32(91))
      _ => fail("declared producer failure was not preserved")
    }
    assert_true(stream.read() is None)
  })
}

///|
test "accepted write waits for reader demand" {
  run_agent_stream_async(async fn() {
    let (writer, stream) : (AgentStreamWriter[Int32], AgentStream[Int32]) = AgentStream::new()
    let (started, started_promise) = @async-core.Future::new()
    let completed = [false]
    @async-core.with_task_group(async fn(group) {
      let write = group.spawn(async fn() {
        ignore(started_promise.complete(()))
        let outcome = writer.write_one(9)
        completed[0] = true
        outcome
      })
      started.get()
      assert_false(completed[0])
      assert_eq(stream.read(), Some(Ok(9)))
      assert_true(write.wait() is Accepted)
    })
    writer.close()
    assert_true(stream.read() is None)
  })
}

///|
test "partial write_all owns and cleans every nested stream" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let values = Array::makei(70, fake_agent_stream)
    let (writer, stream) : (
      AgentStreamWriter[AgentStream[Int32]],
      AgentStream[AgentStream[Int32]],
    ) = AgentStream::new()
    @async-core.with_task_group(async fn(group) {
      let write = group.spawn(async fn() { writer.write_all(values) })
      match stream.read() {
        Some(Ok(first)) => first.drop()
        Some(Err(error)) => raise error
        None => fail("partial write produced no first item")
      }
      stream.drop()
      assert_true(write.wait() is PeerDropped)
    })
  })
  assert_eq(resource_drop_count(3), 70)
}

///|
test "cancelled writes propagate cancellation and clean pending items" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let value = fake_agent_stream(100)
    let (writer, stream) : (
      AgentStreamWriter[AgentStream[Int32]],
      AgentStream[AgentStream[Int32]],
    ) = AgentStream::new()
    let (started, started_promise) = @async-core.Future::new()
    @async-core.with_task_group(async fn(group) {
      let write = group.spawn(async fn() {
        ignore(started_promise.complete(()))
        writer.write_one(value)
      })
      started.get()
      write.cancel()
      try write.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        _ => fail("writer cancellation changed error category")
      } noraise {
        _ => fail("cancelled writer unexpectedly completed")
      }
    })
    stream.drop()
  })
  assert_eq(resource_drop_count(3), 1)
}

///|
test "encoding failure cleans prior and unattempted capability items" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let (writer, stream) : (
      AgentStreamWriter[EncodeProbe],
      AgentStream[EncodeProbe],
    ) = AgentStream::new()
    try
      writer.write_all([
        EncodeCapability(fake_agent_stream(110)),
        EncodeInvalid,
        EncodeCapability(fake_agent_stream(111)),
      ])
    catch {
      WireError::Invalid("invalid stream item") => ()
      error => fail("unexpected encoding failure: \{Repr(error)}")
    } noraise {
      _ => fail("invalid item unexpectedly encoded")
    }
    writer.close()
    stream.drop()
  })
  assert_eq(resource_drop_count(3), 2)
}

///|
test "cancellation while wrapping a nested stream stays canonical" {
  reset_resource_drop_counts()
  let cleanup_runs = [0]
  let producer_started = [false]
  run_agent_stream_async(async fn() {
    set_schema_value_stream_host_mode(3)
    defer set_schema_value_stream_host_mode(0)
    let captured = fake_agent_stream(120)
    let nested : AgentStream[Int32] = AgentStream::produce(
      async fn(writer) {
        producer_started[0] = true
        captured.drop()
        writer.close()
      },
      on_unstarted_drop=fn() {
        cleanup_runs[0] += 1
        captured.drop()
      },
    )
    let (writer, stream) : (
      AgentStreamWriter[AgentStream[Int32]],
      AgentStream[AgentStream[Int32]],
    ) = AgentStream::new()
    let (started, started_promise) = @async-core.Future::new()
    @async-core.with_task_group(async fn(group) {
      let write = group.spawn(async fn() {
        ignore(started_promise.complete(()))
        writer.write_one(nested)
      })
      started.get()
      write.cancel()
      try write.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        error =>
          fail("nested wrap cancellation changed category: \{Repr(error)}")
      } noraise {
        _ => fail("cancelled nested wrap unexpectedly completed")
      }
    })
    writer.close()
    stream.drop()
  })
  assert_false(producer_started[0])
  assert_eq(cleanup_runs[0], 1)
  assert_eq(resource_drop_count(3), 1)
}

///|
test "unstarted producer cleanup runs exactly once" {
  reset_resource_drop_counts()
  let producer_started = [false]
  let cleanup_runs = [0]
  let captured = fake_agent_stream(130)
  let stream : AgentStream[Int32] = AgentStream::produce(
    async fn(writer) {
      producer_started[0] = true
      captured.drop()
      writer.close()
    },
    on_unstarted_drop=fn() {
      cleanup_runs[0] += 1
      captured.drop()
    },
  )
  stream.drop()
  stream.drop()
  assert_false(producer_started[0])
  assert_eq(cleanup_runs[0], 1)
  assert_eq(resource_drop_count(3), 1)
}

///|
test "starting a producer clears its unstarted cleanup" {
  reset_resource_drop_counts()
  let producer_started = [false]
  let cleanup_runs = [0]
  run_agent_stream_async(async fn() {
    let captured = fake_agent_stream(131)
    let stream : AgentStream[Int32] = AgentStream::produce(
      async fn(writer) {
        producer_started[0] = true
        captured.drop()
        writer.close()
      },
      on_unstarted_drop=fn() {
        cleanup_runs[0] += 1
        captured.drop()
      },
    )
    assert_true(stream.read() is None)
    stream.drop()
  })
  assert_true(producer_started[0])
  assert_eq(cleanup_runs[0], 0)
  assert_eq(resource_drop_count(3), 1)
}

///|
test "cancelled reads propagate canonical cancellation" {
  run_agent_stream_async(async fn() {
    let (writer, stream) : (AgentStreamWriter[Int32], AgentStream[Int32]) = AgentStream::new()
    let (started, started_promise) = @async-core.Future::new()
    @async-core.with_task_group(async fn(group) {
      let read = group.spawn(async fn() {
        ignore(started_promise.complete(()))
        stream.read()
      })
      started.get()
      read.cancel()
      try read.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        _ => fail("reader cancellation changed error category")
      } noraise {
        _ => fail("cancelled reader unexpectedly completed")
      }
    })
    writer.close()
    stream.drop()
  })
}

///|
test "cancellation while unwrapping a stream stays canonical and drops it" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    set_schema_value_stream_host_mode(4)
    defer set_schema_value_stream_host_mode(0)
    let stream = fake_agent_stream(190)
    let (started, started_promise) = @async-core.Future::new()
    @async-core.with_task_group(async fn(group) {
      let read = group.spawn(async fn() {
        ignore(started_promise.complete(()))
        stream.read()
      })
      started.get()
      read.cancel()
      try read.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        error => fail("stream unwrap changed cancellation: \{Repr(error)}")
      } noraise {
        _ => fail("cancelled stream unwrap unexpectedly completed")
      }
    })
    stream.drop()
  })
  assert_eq(resource_drop_count(3), 1)
}

///|
test "a ready owned result is not lost when its waiting task is cancelled" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let (result, complete) : (
      @async-core.Future[AgentStream[Int32]],
      @async-core.Promise[AgentStream[Int32]],
    ) = @async-core.Future::new_with_cleanup(value => value.drop())
    let (started, ready) = @async-core.Future::new()
    @async-core.with_task_group(async fn(group) {
      let read = group.spawn(async fn() {
        ignore(ready.complete(()))
        let stream = result.get()
        stream.drop()
      })
      started.get()
      assert_true(complete.complete(fake_agent_stream(191)))
      read.cancel()
      read.wait()
    })
    result.drop()
    result.drop()
    started.drop()
  })
  assert_eq(resource_drop_count(3), 1)
}

///|
test "read distinguishes ownership wire and item failures" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let (ownership_writer, ownership_stream) : (
      AgentStreamWriter[Int32],
      AgentStream[Int32],
    ) = AgentStream::new()
    ownership_writer.close()
    assert_true(ownership_stream.read() is None)
    assert_true(ownership_stream.read() is None)

    let (wire_reader, wire_sink) = @async-core.Stream::new_with_cleanup(
      @model.drop_wit_capabilities,
      capacity=1,
    )
    let malformed : @types.SchemaValueTree = {
      value_nodes: [
        @types.S32Value(1),
        @types.StreamValue(@types.SchemaValueStream::SchemaValueStream(200)),
      ],
      root: 0,
    }
    assert_true(wire_sink.write_all([malformed][:]))
    wire_sink.close()
    let wire_stream : AgentStream[Int32] = AgentStream::from_reader(
      wire_reader, from_value_as,
    )
    try wire_stream.read() catch {
      AgentStreamReadError::WireDecode(_) => ()
      error => fail("unexpected wire error: \{Repr(error)}")
    } noraise {
      _ => fail("malformed wire item unexpectedly decoded")
    }

    let (item_reader, item_sink) = @async-core.Stream::new_with_cleanup(
      @model.drop_wit_capabilities,
      capacity=1,
    )
    let wrong_item : @types.SchemaValueTree = {
      value_nodes: [
        @types.StreamValue(@types.SchemaValueStream::SchemaValueStream(201)),
      ],
      root: 0,
    }
    assert_true(item_sink.write_all([wrong_item][:]))
    item_sink.close()
    let item_stream : AgentStream[Int32] = AgentStream::from_reader(
      item_reader, from_value_as,
    )
    try item_stream.read() catch {
      AgentStreamReadError::ItemDecode(ShapeMismatch(..)) => ()
      error => fail("unexpected item error: \{Repr(error)}")
    } noraise {
      _ => fail("wrong typed item unexpectedly decoded")
    }

    let (partial_reader, partial_sink) = @async-core.Stream::new_with_cleanup(
      @model.drop_wit_capabilities,
      capacity=1,
    )
    let partial_item : @types.SchemaValueTree = {
      value_nodes: [
        @types.StreamValue(@types.SchemaValueStream::SchemaValueStream(202)),
        @types.StringValue("not an int"),
        @types.TupleValue([0, 1]),
      ],
      root: 2,
    }
    assert_true(partial_sink.write_all([partial_item][:]))
    partial_sink.close()
    let partial_stream : AgentStream[(AgentStream[Int32], Int32)] = AgentStream::from_reader(
      partial_reader, from_value_as,
    )
    try partial_stream.read() catch {
      AgentStreamReadError::ItemDecode(ShapeMismatch(..)) => ()
      error => fail("unexpected partial item error: \{Repr(error)}")
    } noraise {
      _ => fail("partially decoded item unexpectedly succeeded")
    }
  })
  assert_eq(resource_drop_count(3), 3)
}

///|
test "read after explicit drop reports ownership without a second drop" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let stream = fake_agent_stream(210)
    stream.drop()
    try stream.read() catch {
      AgentStreamReadError::Ownership(_) => ()
      error => fail("unexpected read-after-drop error: \{Repr(error)}")
    } noraise {
      _ => fail("read after explicit drop unexpectedly succeeded")
    }
    stream.drop()
  })
  assert_eq(resource_drop_count(3), 1)
}

///|
test "unread stream transfer is affine" {
  reset_resource_drop_counts()
  run_agent_stream_async(async fn() {
    let original = fake_agent_stream(220)
    let (writer, stream) : (
      AgentStreamWriter[AgentStream[Int32]],
      AgentStream[AgentStream[Int32]],
    ) = AgentStream::new()
    @async-core.with_task_group(async fn(group) {
      let write = group.spawn(async fn() { writer.write_one(original) })
      let forwarded = match stream.read() {
        Some(Ok(forwarded)) => forwarded
        Some(Err(error)) => raise error
        None => fail("forwarded stream was lost")
      }
      assert_true(write.wait() is Accepted)
      forwarded.drop()
    })
    let (duplicate_writer, duplicate_stream) : (
      AgentStreamWriter[AgentStream[Int32]],
      AgentStream[AgentStream[Int32]],
    ) = AgentStream::new()
    try duplicate_writer.write_one(original) catch {
      WireError::Invalid("stream has already been transferred") => ()
      error => fail("unexpected duplicate-transfer error: \{Repr(error)}")
    } noraise {
      _ => fail("duplicate stream transfer unexpectedly succeeded")
    }
    original.drop()
    duplicate_writer.close()
    duplicate_stream.drop()
    writer.close()
    assert_true(stream.read() is None)
  })
  assert_eq(resource_drop_count(3), 1)
}

///|
test "unwrap and reader failures report transport errors" {
  run_agent_stream_async(async fn() {
    defer set_schema_value_stream_host_mode(0)
    set_schema_value_stream_host_mode(1)
    let unwrap_failure = fake_agent_stream(230)
    try unwrap_failure.read() catch {
      AgentStreamReadError::Transport(_) => ()
      error => fail("unexpected unwrap failure: \{Repr(error)}")
    } noraise {
      _ => fail("failed unwrap unexpectedly produced a value")
    }

    set_schema_value_stream_host_mode(2)
    let read_failure = fake_agent_stream(231)
    try read_failure.read() catch {
      AgentStreamReadError::Transport(_) => ()
      error => fail("unexpected reader failure: \{Repr(error)}")
    } noraise {
      _ => fail("failed reader unexpectedly produced a value")
    }
    read_failure.drop()
  })
}

///|
priv struct CodecItem {
  stream : AgentStream[Int32]
  value : Int32
}

///|
test "fallible item codec releases prefix failing item and unconverted suffix" {
  reset_resource_drop_counts()
  let encoded = Ref(0)
  let released = Ref(0)
  run_agent_stream_async(async fn() {
    let (writer, stream) : (
      AgentStreamWriter[CodecItem],
      AgentStream[CodecItem],
    ) = AgentStream::new_with_codec(
      item => {
        encoded.val += 1
        let first = item.stream.to_schema_value()
        if item.value > 127 {
          raise FromSchemaError::Custom("original narrow integer failure")
        }
        @model.Tuple([first, @model.S8(item.value)])
      },
      _ => raise FromSchemaError::Custom("not read"),
      item => {
        released.val += 1
        item.stream.drop()
      },
    )
    let items = [
      CodecItem::{ stream: fake_agent_stream(300), value: 1, },
      CodecItem::{ stream: fake_agent_stream(301), value: 999, },
      CodecItem::{ stream: fake_agent_stream(302), value: 2, },
    ]
    try writer.write_all(items) catch {
      FromSchemaError::Custom(message) =>
        assert_eq(message, "original narrow integer failure")
      error => fail("wrong error: \{Repr(error)}")
    } noraise {
      _ => fail("expected item conversion failure")
    }
    assert_eq(encoded.val, 2)
    assert_eq(released.val, 2)
    assert_eq(resource_drop_count(3), 3)
    writer.close()
    stream.drop()
  })
}

///|
test "codec-bound producer forwards unread without running either item codec" {
  let calls = Ref(0)
  let unstarted = Ref(0)
  let stream : AgentStream[Int32] = AgentStream::produce_with_codec(
    _ => calls.val += 1,
    _ => {
      calls.val += 1
      @model.S8(1)
    },
    _ => {
      calls.val += 1
      1
    },
    _ => (),
    on_unstarted_drop=() => unstarted.val += 1,
  )
  let model = stream.to_schema_value()
  let forwarded : AgentStream[Int32] = AgentStream::from_value_with_codec(
    model, from_value_as,
  )
  assert_eq(calls.val, 0)
  forwarded.drop()
  stream.drop()
  assert_eq(calls.val, 0)
  assert_eq(unstarted.val, 1)
}

///|
test "wire record failure keeps permission cards and a discard releases them" {
  reset_resource_drop_counts()
  let consumed = @model.GuestSecretHandle::new(@types.Secret::Secret(501))
  ignore(consumed.take())
  let quota = @model.GuestQuotaTokenHandle::new(
    @types.QuotaToken::QuotaToken(502),
  )
  let card = @card.adopt(@types.PermissionCard::PermissionCard(503))
  try into_wire_record([quota, consumed, card, quota]) catch {
    WireError::Invalid(_) => ()
  } noraise {
    _ => fail("encoded an already transferred secret")
  }
  assert_false(quota.is_present())
  // The host never took the card, so the caller keeps it.
  assert_true(card.is_present())
  assert_eq(resource_drop_count(0), 0)
  assert_eq(resource_drop_count(1), 1)
  assert_eq(resource_drop_count(2), 0)
  // Discarding a value outside an input rollback releases the card.
  release_wire(card)
  assert_false(card.is_present())
  assert_eq(resource_drop_count(2), 1)
}

///|
test "a failed output payload encode releases its permission cards" {
  reset_resource_drop_counts()
  let consumed = @model.GuestSecretHandle::new(@types.Secret::Secret(641))
  ignore(consumed.take())
  let card = @card.adopt(@types.PermissionCard::PermissionCard(642))
  run_agent_stream_async(async fn() {
    let result = Ok(into_wire_payload_record_async([card, consumed])) catch {
      error => Err(error)
    }
    assert_true(result is Err(_))
  })
  // Nothing owns a discarded payload, so its card is dropped.
  assert_false(card.is_present())
  assert_eq(resource_drop_count(2), 1)
}
