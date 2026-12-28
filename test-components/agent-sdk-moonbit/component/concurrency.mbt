///|
/// A serial agent whose background task parks until a later invocation wakes it.
#derive.agent(serial)
struct MoonbitSerial {
  name : String
  mut wake : @asyncCore.Promise[Unit]?
  mut done : @asyncCore.Future[Unit]?
}

///|
fn MoonbitSerial::new(name : String) -> MoonbitSerial {
  { name, wake: None, done: None, }
}

///|
pub async fn MoonbitSerial::park(
  self : Self,
  context : @agents.InvocationContext,
) -> Unit {
  ignore(self.name)
  let (wake, release) = @asyncCore.Future::new()
  let (done, finish) = @asyncCore.Future::new()
  let (entered, enter) = @asyncCore.Future::new()
  self.wake = Some(release)
  self.done = Some(done)
  context.spawn(async fn() {
    let before = @agents.InvocationContext::current().caller().original.to_string()
    @logging.log(INFO, "task-attribution", before)
    let wallet = @permissions.wallet()
    @logging.log(
      INFO,
      "task-authority",
      inspectable_scope_count(wallet).to_string(),
    )
    @permissions.drop_all(wallet)
    ignore(enter.complete(()))
    wake.get()
    context.spawn(async fn() {
      let after = @agents.InvocationContext::current().caller().original.to_string()
      @logging.log(INFO, "task-attribution", after)
      let wallet = @permissions.wallet()
      @logging.log(
        INFO,
        "task-authority",
        inspectable_scope_count(wallet).to_string(),
      )
      @permissions.drop_all(wallet)
      ignore(finish.complete(()))
    })
  })
  entered.get()
}

///|
async fn inspectable_scope_count(
  wallet : Array[@permissions.WalletCard],
) -> Int32 {
  let mut count = 0
  for card in wallet {
    if card is Scope(scope) {
      try {
        ignore(scope.inspect())
        count += 1
      } catch {
        @permissions.PermissionError::NotPermitted(_) => ()
        error => raise error
      }
    }
  }
  count
}

///|
pub async fn MoonbitSerial::wake(self : Self) -> Unit {
  guard self.wake is Some(release) && self.done is Some(done) else {
    abort("no background task was parked")
  }
  self.wake = None
  self.done = None
  ignore(release.complete(()))
  done.get()
}

///|
/// The default admission policy must allow increment while wait is suspended.
#derive.agent
struct MoonbitConcurrent {
  name : String
  mut gate : @types.PromiseId?
  mut completed : Int32
  mut waiting_context : @agents.InvocationContext?
}

///|
fn MoonbitConcurrent::new(name : String) -> MoonbitConcurrent {
  { name, gate: None, completed: 0, waiting_context: None, }
}

///|
pub async fn MoonbitConcurrent::create_gate(self : Self) -> UInt64 {
  ignore(self.name)
  let gate = @api.create_promise()
  self.gate = Some(gate)
  gate.oplog_idx
}

///|
pub async fn MoonbitConcurrent::wait(
  self : Self,
  context : @agents.InvocationContext,
) -> Int32 {
  guard self.gate is Some(gate) else { abort("no gate") }
  self.waiting_context = Some(context)
  @logging.log(INFO, "concurrency", "waiting")
  ignore(@api.await_promise(gate))
  self.completed += 1
  self.completed
}

///|
pub fn MoonbitConcurrent::reject_foreign_spawn(self : Self) -> Bool {
  guard self.waiting_context is Some(context) else {
    abort("no waiting context")
  }
  try context.spawn(async fn() { self.completed += 100 }) catch {
    @agents.SpawnError::SpawnError(_) => true
  } noraise {
    _ => false
  }
}

///|
pub fn MoonbitConcurrent::increment(self : Self) -> Int32 {
  self.completed += 1
  self.completed
}

///|
suberror BackgroundFailure {
  BackgroundFailure
}

///|
/// A checked error after the result must become a visible background failure.
pub async fn MoonbitConcurrent::background_failure(
  self : Self,
  context : @agents.InvocationContext,
) -> Int32 {
  guard self.gate is Some(gate) else { abort("no gate") }
  context.spawn(async fn() {
    ignore(@api.await_promise(gate))
    raise BackgroundFailure
  })
  42
}

///|
/// The cancellation waiter remains on this invocation after its result.
pub async fn MoonbitConcurrent::background(
  self : Self,
  tag : String,
  context : @agents.InvocationContext,
) -> Unit {
  ignore(self.name)
  guard self.gate is Some(gate) else { abort("no gate") }
  let (entered, enter) = @asyncCore.Future::new()
  context.spawn(async fn() {
    let signal = context.signal()
    if signal.is_requested() {
      abort("a fresh invocation inherited cancellation")
    }
    @asyncCore.with_task_group(async fn(group) {
      group.spawn_bg(
        async fn() { ignore(@api.await_promise(gate)) },
        no_wait=true,
      )
      ignore(enter.complete(()))
      ignore(signal.cancelled())
      if !signal.is_requested() {
        abort("the task did not share its invocation's cancellation")
      }
    })
    @logging.log(INFO, "background-cancelled", tag)
  })
  entered.get()
}
