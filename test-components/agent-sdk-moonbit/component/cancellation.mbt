///|
#derive.agent
struct MoonbitCancellation {
  name : String
  mut gate : @types.PromiseId?
}

///|
fn MoonbitCancellation::new(name : String) -> MoonbitCancellation raise {
  if name == "constructor-cancelled" {
    raise @agents.Cancelled
  }
  if name == "constructor-failed" {
    raise @types.AgentError::InvalidInput("constructor failure")
  }
  { name, gate: None, }
}

///|
/// Chooses an explicit result after delivery, rather than cancelling the task.
pub async fn MoonbitCancellation::wait(
  self : Self,
  outcome : String,
  context : @agents.InvocationContext,
) -> String {
  ignore(self.name)
  let signal = context.signal()
  let cancelled = signal.cancelled()
  if !context.signal().is_requested() {
    abort("the delivered signal was not shared")
  }
  match outcome {
    "cancelled" => {
      signal.check()
      raise cancelled
    }
    "completed" => "completed"
    _ => raise @types.AgentError::InvalidInput("failed after delivery")
  }
}

///|
pub fn MoonbitCancellation::unrequested(self : Self) -> String raise {
  ignore(self.name)
  raise @agents.Cancelled
}

///|
pub async fn MoonbitCancellation::normal(
  self : Self,
  context : @agents.InvocationContext,
) -> String {
  ignore(self.name)
  let signal = context.signal()
  if signal.is_requested() {
    abort("a later invocation inherited cancellation")
  }
  let (started, ready) = @asyncCore.Future::new()
  defer started.drop()
  @asyncCore.with_task_group(async fn(group) {
    let waiter = group.spawn(async fn() {
      ignore(ready.complete(()))
      signal.cancelled()
    })
    started.get()
    waiter.cancel()
    try waiter.wait() catch {
      @asyncCore.TaskCancelled => ()
      error => raise error
    } noraise {
      _ => abort("an unrequested signal was delivered")
    }
  })
  if signal.is_requested() {
    abort("dropping a signal waiter requested cancellation")
  }
  "normal"
}

///|
pub async fn MoonbitCancellation::create_gate(self : Self) -> UInt64 {
  ignore(self.name)
  let gate = @api.create_promise()
  self.gate = Some(gate)
  gate.oplog_idx
}

///|
pub async fn MoonbitCancellation::poll(
  self : Self,
  context : @agents.InvocationContext,
) -> String {
  guard self.gate is Some(gate) else { abort("no gate was created") }
  let first = context.signal()
  let second = context.signal()
  if first.is_requested() {
    abort("cancellation arrived before the first poll")
  }
  let _ = @api.await_promise(gate)
  if !second.is_requested() || !first.is_requested() || !second.is_requested() {
    abort("the requested poll was not shared")
  }
  "polled"
}

///|
pub fn MoonbitCancellation::produce(
  self : Self,
  context : @agents.InvocationContext,
) -> @schema.AgentStream[UInt32] {
  ignore(self.name)
  @schema.AgentStream::produce(async fn(writer) {
    if writer.write_one(31) is @schema.PeerDropped {
      return
    }
    raise context.signal().cancelled()
  })
}

///|
pub async fn MoonbitCancellation::read(self : Self, target : String) -> String {
  ignore(self.name)
  MoonbitCancellationClient::scoped_upsert(target, async fn(client) {
    let stream = client.produce()
    defer stream.drop()
    guard stream.read() is Some(Ok(31)) else { abort("missing first item") }
    guard stream.read() is Some(Err(_)) else {
      abort("the cancelled producer did not fail its stream")
    }
    "31|failed"
  })
}

///|
/// Cancels a task awaiting an RPC only after the test opens its local gate.
pub async fn MoonbitCancellation::drop_await(
  self : Self,
  target : String,
  observation : Bool,
) -> String {
  ignore(self.name)
  guard self.gate is Some(gate) else { abort("no gate was created") }
  MoonbitCancellationClient::scoped_upsert(target, async fn(client) {
    @asyncCore.with_task_group(async fn(group) {
      let pending = group.spawn(async fn() {
        if observation {
          let invocation = client.trigger_wait("completed")
          defer invocation.drop()
          invocation.await_result()
        } else {
          client.wait("completed")
        }
      })
      let _ = @api.await_promise(gate)
      pending.cancel()
      try pending.wait() catch {
        @asyncCore.TaskCancelled => ()
        error => raise error
      } noraise {
        _ => abort("the cancelled awaited call completed")
      }
      "dropped"
    })
  })
}
