///|
/// Return this error to end an invocation as cancelled. The host refuses it
/// when no cancellation request was recorded for that invocation.
#derive(Debug)
pub(all) suberror Cancelled

///|
/// Cooperative cancellation of the running invocation. Keep the signal within
/// its invocation, including producers of a returned stream. A request does
/// not interrupt a task: race `cancelled` with the work that should stop.
struct CancelSignal {
  mut requested : Bool
}

///|
/// Whether cancellation was requested. Until this first returns true, each
/// call makes a recorded host read. Copies of the signal share the answer.
/// A task that the invocation left can still ask after the invocation settled,
/// and sees a request that was recorded before the settlement.
pub fn CancelSignal::is_requested(self : CancelSignal) -> Bool {
  if !self.requested {
    self.requested = @invocationContext.is_cancel_requested()
  }
  self.requested
}

///|
/// Raises `Cancelled` when cancellation was requested.
pub fn CancelSignal::check(self : CancelSignal) -> Unit raise Cancelled {
  if self.is_requested() {
    raise Cancelled
  }
}

///|
/// Waits for delivery of the request at a guest quiescence boundary. A task
/// that loses a race drops its read without marking the invocation cancelled.
/// It never returns when the invocation settles before the delivery, or when it
/// is called after the invocation settled, also if the request was delivered
/// before. A task that the invocation left uses `is_requested` instead.
pub async fn CancelSignal::cancelled(self : CancelSignal) -> Cancelled {
  let requested = @invocationContext.cancel_requested()
  defer @async_core.protect_from_cancel(() => requested.drop())
  requested.get()
  self.requested = true
  Cancelled
}
