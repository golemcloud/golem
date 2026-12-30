///|
/// Capture the current task's identity without relying on a reusable host handle.
#doc(hidden)
pub fn current_component_task_owner() -> (() -> Bool)? {
  guard component_task_state(current_waitableset()) is Some(owner) else {
    return None
  }
  let lane = owner.lane
  Some(() => {
    match component_task_state(current_waitableset()) {
      Some(current) => physical_equal(lane, current.lane)
      None => false
    }
  })
}

///|
/// Starts owned work in the current component task and returns its explicit
/// cancellation action. Waiting callers do not own this coroutine. Application
/// tasks use `producer=false` so custom durability scopes require them to join.
#warnings("-fragile_catch_all")
#doc(hidden)
pub fn spawn_cancellable_component_task(
  f : async () -> Unit,
  producer~ : Bool = true,
) -> () -> Unit {
  let waitable_set = current_waitableset()
  guard! component_task_state(waitable_set) is Some(task_state)
  let start = () => {
    spawn_owned(
      async fn() -> Unit {
        let coro = current_coroutine()
        defer task_state.owned_coroutines.remove(coro)
        f() catch {
          err => {
            begin_owned_failure_drain(task_state, coro)
            raise err
          }
        }
      },
      task_state.lane,
      Some(spawn_component_task_current),
    )
  }
  let coro = if producer { spawn_producer(start) } else { start() }
  task_state.owned_coroutines.add(coro)
  if task_state.owned_failure || task_state.cancellation_requested {
    coro.cancel()
  }
  () => coro.cancel()
}
