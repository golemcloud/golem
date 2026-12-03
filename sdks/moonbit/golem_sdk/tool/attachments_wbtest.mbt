///|
fn run_attachment_async(body : async () -> Unit) -> Unit raise {
  let mut callback = @async-core.with_waitableset(async fn() {
    body()
    @async-core.task_returned()
  })
  let mut steps = 0
  while callback != 0 {
    steps = steps + 1
    if steps > 1000 {
      fail("attachment async test did not complete")
    }
    if (callback & 0xf) != 1 {
      fail("attachment async test unexpectedly waited on a host event")
    }
    callback = @async-core.cb(0, 0, 0)
  }
}

///|
async fn[T] cancelled_task_result() -> T {
  @async-core.with_task_group(group => {
    let (blocked, _unblock) = @async-core.Future::new()
    let task = group.spawn(() => blocked.get())
    task.cancel()
    task.wait()
  })
}

///|
fn assert_encoded_source_failure(
  error : ToolStreamError,
  expected : @toolStreams.ByteStreamFailure,
) -> Unit raise {
  run_attachment_async(async fn() {
    let closes = Ref(0)
    let closed = Ref(false)
    let close = fn() {
      if !closed.val {
        closed.val = true
        closes.val += 1
      }
    }
    let source = @async-core.Stream::from_source(
      _ => raise error,
      fn() { close() },
      close,
    )
    let encoded = stdin_byte_stream(source)
    guard encoded.read(1) is Some(items) && items.length() == 1 else {
      fail("expected one encoded stdin failure")
    }
    guard items[0] is Err(actual) else {
      fail("expected an encoded stdin failure")
    }
    assert_eq(actual, expected)
    encoded.drop_sync()
    assert_eq(closes.val, 1)
  })
}

///|
test "stdin preserves known tool stream failure variants" {
  assert_encoded_source_failure(
    ToolStreamError::Cancelled,
    @toolStreams.ByteStreamFailure::Cancelled,
  )
  assert_encoded_source_failure(
    ToolStreamError::Abandoned,
    @toolStreams.ByteStreamFailure::Abandoned,
  )
  assert_encoded_source_failure(
    ToolStreamError::ResourceExhausted,
    @toolStreams.ByteStreamFailure::ResourceExhausted,
  )
  assert_encoded_source_failure(
    ToolStreamError::Failed("source failed"),
    @toolStreams.ByteStreamFailure::Failed("source failed"),
  )
}

///|
test "stdin skips empty source chunks before producing host items" {
  run_attachment_async(async fn() {
    let mut reads = 0
    let source : @async-core.Stream[Byte] = @async-core.Stream::from_source(
      fn(_) {
        reads += 1
        match reads {
          1 => Some([])
          2 => Some([42])
          _ => None
        }
      },
      () => (),
      () => (),
    )
    let encoded = stdin_byte_stream(source)
    guard encoded.read(1) is Some(items) && items.length() == 1 else {
      fail("expected one non-empty encoded stdin item")
    }
    assert_eq(items[0], Ok([42]))
    assert_eq(encoded.read(1), None)
  })
}

///|
test "stdin treats an observed cancelled task as an ordinary source failure" {
  run_attachment_async(async fn() {
    let closes = Ref(0)
    let source = @async-core.Stream::from_source(
      _ => cancelled_task_result(),
      fn() { closes.val += 1 },
      fn() { closes.val += 1 },
    )
    let encoded = stdin_byte_stream(source)
    guard encoded.read(1) is Some(items) && items.length() == 1 else {
      fail("expected one encoded stdin failure")
    }
    assert_true(items[0] is Err(@toolStreams.ByteStreamFailure::Failed(_)))
    encoded.drop_sync()
    assert_eq(closes.val, 1)
  })
}

///|
test "cancelling a stdin producer publishes cancellation and closes its source" {
  run_attachment_async(async fn() {
    let (started, started_promise) = @async-core.Future::new()
    let (blocked, _blocked_promise) = @async-core.Future::new()
    let closes = Ref(0)
    let closed = Ref(false)
    let close = fn() {
      if !closed.val {
        closed.val = true
        closes.val += 1
      }
    }
    let source = @async-core.Stream::from_source(
      async fn(_) {
        ignore(started_promise.complete(()))
        blocked.get()
        None
      },
      fn() { close() },
      close,
    )
    let producer = match stdin_byte_stream(source).take_producer() {
      Some(producer) => producer
      None => abort("stdin stream did not expose its producer")
    }
    let (encoded, sink) = @async-core.Stream::new(capacity=1)
    @async-core.with_task_group(async fn(group) {
      let task = group.spawn(async fn() { producer(sink) })
      started.get()
      task.cancel()
      try task.wait() catch {
        @async-core.TaskCancelled::TaskCancelled => ()
        error => raise error
      } noraise {
        _ => fail("cancelled stdin producer unexpectedly completed")
      }
    })
    guard encoded.read(1) is Some(items) && items.length() == 1 else {
      fail("cancelled stdin producer did not publish one terminal")
    }
    assert_true(items[0] is Err(@toolStreams.ByteStreamFailure::Cancelled))
    assert_eq(closes.val, 1)
    encoded.drop()
  })
}

///|
#derive(Debug)
priv suberror UnknownSourceFailure

///|
test "stdin maps unknown source errors to generic failure" {
  run_attachment_async(async fn() {
    let closes = Ref(0)
    let source = @async-core.Stream::from_source(
      _ => raise UnknownSourceFailure,
      fn() { closes.val += 1 },
      fn() { closes.val += 1 },
    )
    let encoded = stdin_byte_stream(source)
    guard encoded.read(1) is Some(items) && items.length() == 1 else {
      fail("expected one encoded stdin failure")
    }
    guard items[0] is Err(@toolStreams.ByteStreamFailure::Failed(message)) else {
      fail("expected a generic encoded stdin failure")
    }
    assert_true(message.contains("UnknownSourceFailure"))
    encoded.drop_sync()
    assert_eq(closes.val, 1)
  })
}

///|
test "host stream failures retain their SDK identity" {
  assert_eq(
    stream_failure(@toolStreams.ByteStreamFailure::Cancelled),
    ToolStreamError::Cancelled,
  )
  assert_eq(
    stream_failure(@toolStreams.ByteStreamFailure::Abandoned),
    ToolStreamError::Abandoned,
  )
  assert_eq(
    stream_failure(@toolStreams.ByteStreamFailure::ResourceExhausted),
    ToolStreamError::ResourceExhausted,
  )
  assert_eq(
    stream_failure(@toolStreams.ByteStreamFailure::Failed("host failed")),
    ToolStreamError::Failed("host failed"),
  )
}

///|
test "byte stream surfaces a host terminal failure" {
  run_attachment_async(async fn() {
    let mut read = false
    let source : @async-core.Stream[
      Result[FixedArray[Byte], @toolStreams.ByteStreamFailure],
    ] = @async-core.Stream::from_source(
      fn(_) {
        if read {
          None
        } else {
          read = true
          Some([Err(@toolStreams.ByteStreamFailure::ResourceExhausted)])
        }
      },
      () => (),
      () => (),
    )
    let bytes = byte_stream(source)
    let terminal = try bytes.read(1) catch {
      ToolStreamError::ResourceExhausted => "resource-exhausted"
      error => "unexpected: \{Repr(error)}"
    } noraise {
      None => "eof"
      Some(_) => "data"
    }
    assert_eq(terminal, "resource-exhausted")
    assert_eq(bytes.read(1), None)
  })
}

///|
test "byte stream retains unread bytes between bounded reads" {
  run_attachment_async(async fn() {
    let mut read = false
    let source : @async-core.Stream[
      Result[FixedArray[Byte], @toolStreams.ByteStreamFailure],
    ] = @async-core.Stream::from_source(
      fn(_) {
        if read {
          None
        } else {
          read = true
          Some([Ok([1, 2, 3, 4])])
        }
      },
      () => (),
      () => (),
    )
    let bytes = byte_stream(source)
    assert_eq(bytes.read(2), Some([1, 2]))
    assert_eq(bytes.read(1), Some([3]))
    assert_eq(bytes.read(2), Some([4]))
    assert_eq(bytes.read(1), None)
  })
}

///|
test "byte stream keeps returned chunks independent of reused source storage" {
  run_attachment_async(async fn() {
    for count in [2, 4, 8] {
      let buffer : FixedArray[Byte] = [1, 2, 3, 4]
      let mut reads = 0
      let source : @async-core.Stream[
        Result[FixedArray[Byte], @toolStreams.ByteStreamFailure],
      ] = @async-core.Stream::from_source(
        fn(_) {
          reads += 1
          if reads > 1 {
            None
          } else {
            Some([Ok(buffer)])
          }
        },
        () => (),
        () => (),
      )
      let bytes = byte_stream(source)
      let first = match bytes.read(count) {
        Some(chunk) => chunk
        None => abort("missing first chunk")
      }
      first[0] = 42
      assert_eq(buffer[0], 1)
      buffer[1] = 43
      assert_eq(first[1], 2)
      if count == 2 {
        assert_eq(bytes.read(4), Some([3, 4]))
        assert_eq(first.length(), 2)
      } else {
        assert_eq(first.length(), 4)
      }
      assert_eq(bytes.read(1), None)
    }
  })
}

///|
test "byte stream skips empty successful host items" {
  run_attachment_async(async fn() {
    let mut reads = 0
    let source : @async-core.Stream[
      Result[FixedArray[Byte], @toolStreams.ByteStreamFailure],
    ] = @async-core.Stream::from_source(
      fn(_) {
        reads += 1
        match reads {
          1 => Some([Ok([])])
          2 => Some([Ok([42])])
          _ => None
        }
      },
      () => (),
      () => (),
    )
    let bytes = byte_stream(source)
    assert_eq(bytes.read(1), Some([42]))
    assert_eq(bytes.read(1), None)
  })
}
