///|
#derive.golem_schema
enum LifecycleError {
  #derive.error(kind="runtime-error", exit_code="17")
  Expected(String)
}

///|
#derive.tool("moonbit-lifecycle-gol40", version="1.0.0")
struct MoonBitLifecycleGol40 {}

///|
pub fn MoonBitLifecycleGol40::accepted(
  value : UInt64,
  reject : Bool,
) -> Result[UInt64, LifecycleError] {
  if reject {
    Err(Expected("accepted-error"))
  } else {
    Ok(value)
  }
}

///|
pub async fn MoonBitLifecycleGol40::accepted_input(
  stdin : @asyncCore.Stream[Byte],
) -> UInt64 {
  let mut count = 0UL
  while stdin.read(65536) is Some(bytes) {
    count += bytes.length().to_uint64()
  }
  count
}

///|
pub async fn MoonBitLifecycleGol40::detached_complete(
  stdin : @asyncCore.Stream[Byte],
  stdout : @tool.ProviderOutput,
) -> UInt64 {
  ignore(stdin.read(1))
  guard stdout.write_all_bytes(b"complete:\x00\xff") else {
    abort("detached complete write")
  }
  41UL
}

///|
pub async fn MoonBitLifecycleGol40::complete(
  stdout : @tool.ProviderOutput,
) -> Result[UInt64, LifecycleError] {
  guard stdout.write_all_bytes(b"complete:\x00\xff") else {
    abort("complete write")
  }
  41UL |> Ok
}

///|
pub async fn MoonBitLifecycleGol40::declared(
  stdout : @tool.ProviderOutput,
) -> Result[UInt64, LifecycleError] {
  guard stdout.write_all_bytes(b"declared:\x80") else {
    abort("declared write")
  }
  Err(Expected("planned"))
}

///|
pub async fn MoonBitLifecycleGol40::exception(
  stdout : @tool.ProviderOutput,
) -> UInt64 {
  guard stdout.write_all_bytes(b"exception:") else { abort("exception write") }
  abort("moonbit lifecycle exception")
}

///|
pub async fn MoonBitLifecycleGol40::abandon(
  stdout : @tool.ProviderOutput,
) -> UInt64 {
  guard stdout.write_all_bytes(b"abandoned:") else { abort("abandon write") }
  stdout.drop()
  43UL
}

///|
pub async fn MoonBitLifecycleGol40::blocked(
  stdin : @asyncCore.Stream[Byte],
  stdout : @tool.ProviderOutput,
  context : @tool.InvocationContext,
) -> UInt64 {
  guard stdout.write_all_bytes(b"blocked:") else { abort("blocked write") }
  @asyncCore.with_task_group(async fn(group) {
    group.spawn_bg(no_wait=true, async fn() {
      raise context.signal().cancelled()
    })
    ignore(stdin.read(1))
    47UL
  })
}

///|
pub async fn MoonBitLifecycleGol40::finish_after_input(
  stdin : @asyncCore.Stream[Byte],
  stdout : @tool.ProviderOutput,
) -> String {
  guard stdout.write_all_bytes(b"finish:") else { abort("finish marker") }
  ignore(stdin.read(1))
  try stdout.finish() catch {
    @toolStreams.StreamWriteError::Closed(
      @toolStreams.ByteStreamCloseCause::ConsumerCancelled,
    ) => "consumer-cancelled"
    error => "unexpected:" + repr(error)
  } noraise {
    _ => "unexpected-success"
  }
}

///|
pub async fn MoonBitLifecycleGol40::reader_wait(
  stdin : @asyncCore.Stream[Byte],
  stdout : @tool.ProviderOutput,
) -> UInt64 {
  ignore(stdout)
  ignore(stdin.read(1))
  53UL
}

///|
#derive.golem_schema
struct LifecycleObservation {
  bytes : Array[Byte]
  streamTerminal : String
  resultTerminal : String
}

///|
#derive.agent
struct MoonBitLifecycleGol40Caller {
  name : String
}

///|
fn MoonBitLifecycleGol40Caller::new(name : String) -> Self {
  { name, }
}

///|
fn[T] detach_accepted_handle(
  handle : @rpc.Invocation[T],
  owner : @rpc.InvocationOwner,
) -> String raise {
  defer handle.drop()
  let id = handle.id()
  guard id.owner() == owner else {
    abort("accepted invocation lost its hosted agent owner")
  }
  guard @rpc.InvocationId::parse(id.to_string()) == id else {
    abort("accepted invocation ID did not round-trip")
  }
  id.to_string()
}

///|
pub async fn MoonBitLifecycleGol40Caller::accepted_start(
  self : Self,
) -> Array[String] {
  ignore(self)
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let owner = @rpc.InvocationOwner::Agent(
    @schema.AgentId::from_wit(@api.get_self_metadata().agent_id),
  )
  let ids = []
  ids.push(
    detach_accepted_handle(client.trigger_accepted(61UL, false).unwrap(), owner),
  )
  ids.push(
    detach_accepted_handle(client.trigger_accepted(62UL, true).unwrap(), owner),
  )
  let stdin : @asyncCore.Stream[Byte] = @asyncCore.Stream::produce(sink => {
    ignore(sink.write_all([b'a', b'b', b'c']))
  })
  ids.push(
    detach_accepted_handle(client.trigger_accepted_input(stdin).unwrap(), owner),
  )
  ids.push(
    detach_accepted_handle(
      client
      .schedule_accepted({ seconds: 0L, nanoseconds: 0U, }, 63UL, false)
      .unwrap(),
      owner,
    ),
  )
  let now = @systemClock.now()
  let scheduled = client
    .schedule_accepted(
      { seconds: now.seconds + 3600L, nanoseconds: now.nanoseconds, },
      64UL,
      false,
    )
    .unwrap()
  let scheduled_id = scheduled.id()
  scheduled.drop()
  let pending = client.get_accepted_invocation(scheduled_id)
  defer pending.drop()
  guard pending.status() == @rpc.InvocationStatus::Scheduled else {
    abort("scheduled invocation did not survive handle drop")
  }
  guard pending.cancel() && !pending.cancel() else {
    abort("scheduled invocation cancellation was not immutable")
  }
  guard pending.status() == @rpc.InvocationStatus::Cancelled else {
    abort("scheduled invocation lost its cancellation terminal")
  }
  ids.push(
    detach_accepted_handle(client.get_accepted_invocation(scheduled_id), owner),
  )
  ids
}

///|
pub async fn MoonBitLifecycleGol40Caller::accepted_observe(
  self : Self,
  ids : Array[String],
) -> Unit {
  ignore(self)
  guard ids.length() == 5 else {
    abort("expected five accepted invocation IDs")
  }
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  for (index, value) in [(0, 61UL), (3, 63UL)] {
    let restored = client.get_accepted_invocation(
      @rpc.InvocationId::parse(ids[index]),
    )
    defer restored.drop()
    guard restored.await_result() is Ok(actual) && actual == value else {
      abort("dropped accepted invocation did not complete")
    }
    guard restored.status() == @rpc.InvocationStatus::Completed else {
      abort("accepted invocation did not retain its terminal")
    }
    guard !restored.cancel() &&
      restored.await_result() is Ok(actual) &&
      actual == value else {
      abort("accepted invocation terminal changed after cancellation")
    }
  }
  let rejected = client.get_accepted_invocation(
    @rpc.InvocationId::parse(ids[1]),
  )
  defer rejected.drop()
  guard rejected.await_result()
    is Err(@tool.ToolError::Tool(Expected("accepted-error"))) else {
    abort("accepted invocation lost its declared error")
  }
  guard !rejected.cancel() &&
    rejected.await_result()
    is Err(@tool.ToolError::Tool(Expected("accepted-error"))) else {
    abort("accepted declared error changed after cancellation")
  }
  let input_handle = client.get_accepted_input_invocation(
    @rpc.InvocationId::parse(ids[2]),
  )
  defer input_handle.drop()
  guard input_handle.await_result() is Ok(3UL) else {
    abort("accepted stdin producer did not survive acceptance")
  }
  guard !input_handle.cancel() && input_handle.await_result() is Ok(3UL) else {
    abort("accepted stdin result changed after cancellation")
  }
  let cancelled = client.get_accepted_invocation(
    @rpc.InvocationId::parse(ids[4]),
  )
  defer cancelled.drop()
  for _ in 0..<2 {
    guard cancelled.status() == @rpc.InvocationStatus::Cancelled &&
      !cancelled.cancel() else {
      abort("reconstructed scheduled invocation lost its cancellation terminal")
    }
    guard cancelled.await_result()
      is Err(@tool.ToolError::Rpc(@tool.RpcError::Cancelled(_))) else {
      abort("cancelled scheduled invocation returned a result")
    }
  }
}

///|
async fn stream_terminal(stream : @asyncCore.Stream[Byte]) -> String {
  try stream.read(1) catch {
    @tool.ToolStreamError::Cancelled => "cancelled"
    @tool.ToolStreamError::Abandoned => "abandoned"
    @tool.ToolStreamError::ResourceExhausted => "resource-exhausted"
    @tool.ToolStreamError::Failed(message) => "failed:" + message
    error => "unexpected:" + repr(error)
  } noraise {
    None => "finished"
    Some(_) => "data"
  }
}

///|
async fn first_bytes(stream : @asyncCore.Stream[Byte]) -> Bytes {
  match stream.read(65536) {
    Some(chunk) =>
      Bytes::from_array(Array::makei(chunk.length(), i => chunk[i]))
    None => b""
  }
}

///|
pub async fn MoonBitLifecycleGol40Caller::complete(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.complete().unwrap()
  defer invocation.drop()
  let stdout = invocation.stdout.unwrap()
  let bytes = first_bytes(stdout)
  let streamTerminal = stream_terminal(stdout)
  let resultTerminal = match invocation.get() {
    Ok(41UL) => "ok:41"
    Ok(value) => "unexpected-ok:" + value.to_string()
    Err(_) => "error"
  }
  invocation.cancel()
  guard invocation.get() is Ok(41UL) else {
    abort("native invocation terminal changed after completion")
  }
  { bytes: bytes.to_array(), streamTerminal, resultTerminal, }
}

///|
pub async fn MoonBitLifecycleGol40Caller::declared(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.declared().unwrap()
  defer invocation.drop()
  let stdout = invocation.stdout.unwrap()
  let bytes = first_bytes(stdout)
  let streamTerminal = stream_terminal(stdout)
  let resultTerminal = match invocation.get() {
    Err(@tool.ToolError::Tool(Expected(message))) => "declared:" + message
    Ok(value) => "unexpected-ok:" + value.to_string()
    Err(_) => "unexpected"
  }
  { bytes: bytes.to_array(), streamTerminal, resultTerminal, }
}

///|
pub async fn MoonBitLifecycleGol40Caller::writer_abandonment(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.abandon().unwrap()
  defer invocation.drop()
  let stdout = invocation.stdout.unwrap()
  let bytes = first_bytes(stdout)
  let streamTerminal = stream_terminal(stdout)
  let resultTerminal = match invocation.get() {
    Ok(43UL) => "ok:43"
    Ok(value) => "unexpected-ok:" + value.to_string()
    Err(_) => "error"
  }
  { bytes: bytes.to_array(), streamTerminal, resultTerminal, }
}

///|
pub async fn MoonBitLifecycleGol40Caller::exception(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.exception().unwrap()
  defer invocation.drop()
  let stdout = invocation.stdout.unwrap()
  let bytes = first_bytes(stdout)
  let streamTerminal = stream_terminal(stdout)
  let resultTerminal = match invocation.get() {
    Err(@tool.ToolError::Rpc(@tool.RpcError::RemoteInternal(_))) =>
      "remote-internal"
    Ok(value) => "unexpected-ok:" + value.to_string()
    Err(_) => "unexpected"
  }
  { bytes: bytes.to_array(), streamTerminal, resultTerminal, }
}

///|
pub async fn MoonBitLifecycleGol40Caller::explicit_cancellation(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let (pending, promise) = @asyncCore.Future::new()
  let stdin = @asyncCore.Stream::produce(async fn(_) { pending.get() })
  let released = Ref(false)
  defer (if !released.val {
    released.val = true
    ignore(promise.complete(()))
  })
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.blocked(stdin).unwrap()
  let stdout = invocation.stdout.unwrap()
  guard first_bytes(stdout) == b"blocked:" else {
    abort("native invocation did not start before result observation")
  }
  invocation.cancel()
  let resultTerminal = match invocation.get() {
    Err(@tool.ToolError::Rpc(@tool.RpcError::Cancelled(_))) => "cancelled"
    Ok(value) => "unexpected-ok:" + value.to_string()
    Err(_) => "unexpected"
  }
  let streamTerminal = stream_terminal(stdout)
  released.val = true
  ignore(promise.complete(()))
  invocation.drop()
  { bytes: [], streamTerminal, resultTerminal, }
}

///|
pub async fn MoonBitLifecycleGol40Caller::finish_failure(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let (release, release_input) = @asyncCore.Future::new()
  let stdin = @asyncCore.Stream::produce(async fn(sink) {
    release.get()
    ignore(sink.write_all([b"x"[0]]))
  })
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.finish_after_input(stdin).unwrap()
  defer invocation.drop()
  let stdout = invocation.stdout.unwrap()
  let bytes = first_bytes(stdout)
  stdout.drop()
  ignore(release_input.complete(()))
  let resultTerminal = match invocation.get() {
    Ok(value) => value
    Err(_) => "unexpected-error"
  }
  {
    bytes: bytes.to_array(),
    streamTerminal: "consumer-cancelled",
    resultTerminal,
  }
}

///|
pub async fn MoonBitLifecycleGol40Caller::output_reader_cancellation(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let (release, release_input) = @asyncCore.Future::new()
  let (started, input_started) = @asyncCore.Future::new()
  let stdin = @asyncCore.Stream::produce(async fn(sink) {
    ignore(input_started.complete(()))
    release.get()
    ignore(sink.write_all([b"x"[0]]))
  })
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let invocation = client.reader_wait(stdin).unwrap()
  defer invocation.drop()
  started.get()
  let stdout = invocation.stdout.unwrap()
  let readCancelled = @asyncCore.with_task_group(async fn(group) {
    let read = group.spawn(async fn() { stdout.read(1) })
    let (turn, next_turn) = @asyncCore.Future::new()
    group.spawn_bg(fn() { ignore(next_turn.complete(())) })
    turn.get()
    let was_pending = read.try_wait() is None
    read.cancel()
    let cancelled = try read.wait() catch {
      @asyncCore.TaskCancelled::TaskCancelled => true
      _ => false
    } noraise {
      _ => false
    }
    was_pending && cancelled
  })
  ignore(release_input.complete(()))
  let resultTerminal = match invocation.get() {
    Ok(53UL) => "ok:53"
    Ok(value) => "unexpected-ok:" + value.to_string()
    Err(_) => "unexpected-error"
  }
  {
    bytes: [],
    streamTerminal: if readCancelled {
      "reader-cancelled"
    } else {
      "unexpected"
    },
    resultTerminal,
  }
}

///|
pub async fn MoonBitLifecycleGol40Caller::dropped_observer(
  self : Self,
) -> LifecycleObservation {
  ignore(self)
  let client = MoonbitLifecycleGol40Client::new()
  defer client.drop()
  let (release, release_input) = @asyncCore.Future::new()
  let stdin = @asyncCore.Stream::produce(sink => {
    release.get()
    ignore(sink.write_all([b'x']))
  })
  let invocation = client.detached_complete(stdin).unwrap()
  let stdout = invocation.stdout.unwrap()
  invocation.detach_result_observer()
  ignore(release_input.complete(()))
  let bytes = first_bytes(stdout)
  let streamTerminal = stream_terminal(stdout)
  invocation.drop()
  {
    bytes: bytes.to_array(),
    streamTerminal,
    resultTerminal: "observer-dropped",
  }
}
