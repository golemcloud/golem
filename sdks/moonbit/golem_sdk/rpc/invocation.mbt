///|
/// The handle of an accepted invocation of an agent method or tool command, returned by the
/// `trigger_*` and `schedule_*` methods of a generated client, and rebuilt
/// from its ID by the generated `get_*_invocation`.
///
/// The ID only locates the invocation; it is not authority. Only the caller
/// that started the invocation, or a caller with the applicable management
/// permission, may observe or cancel it: the target authorizes every
/// operation, and denies the others with `RpcError::Denied`.
///
/// Dropping the handle, or cancelling a task that waits in `await_result`,
/// only detaches the caller: the invocation keeps running. Agent trigger and
/// schedule refuse streaming methods. Tool trigger supports stdin; tool schedule
/// accepts only structured input. Neither lends a scope card. `cancel` withdraws
/// an invocation that has not started, and asks a running one to stop: its code
/// observes the request and decides when to return.
struct Invocation[T] {
  id : InvocationId
  raw : @agentHost.Invocation
  decode : (@types.InvocationOutput) -> T raise
  decode_error : (@types.RpcError) -> T raise
  tool_result : ToolResultDecoder?
}

///|
/// The handle of an invocation resource, whose result `decode` reads. The
/// handle owns the resource.
pub fn[T] Invocation::from_raw(
  raw : @agentHost.Invocation,
  decode : (@types.SchemaValueTree?) -> T raise,
) -> Invocation[T] {
  Invocation::from_output(raw, output => {
    match output {
      Agent(value) => decode(value)
      Tool(value) => {
        release_tool_output(value)
        raise @types.RpcError::ProtocolError(
          "expected an agent invocation output, got tool",
        )
      }
    }
  })
}

///|
/// Owns a shared invocation and decodes its agent or tool outcome. A tool
/// client that knows the declared result passes `tool_result`; without it, each
/// awaited result brings its schema.
pub fn[T] Invocation::from_output(
  raw : @agentHost.Invocation,
  decode : (@types.InvocationOutput) -> T raise,
  decode_error~ : (@types.RpcError) -> T raise = error => raise error,
  tool_result~ : ToolResultDecoder? = None,
) -> Invocation[T] {
  {
    id: InvocationId::from_wit(raw.id()),
    raw,
    decode,
    decode_error,
    tool_result,
  }
}

///|
fn release_tool_output(value : @types.TypedSchemaValue?) -> Unit {
  match value {
    Some(value) => @schema.WireReader::new(value.value).abort()
    None => ()
  }
}

///|
/// Rebuilds the handle of the invocation with the given ID, whose result
/// `decode` reads. Makes no remote call.
pub fn[T] Invocation::get(
  id : InvocationId,
  decode : (@types.SchemaValueTree?) -> T raise,
) -> Invocation[T] {
  Invocation::from_raw(@agentHost.Invocation::get(id.to_wit()), decode)
}

///|
/// Rebuilds a shared invocation without making a remote call.
pub fn[T] Invocation::get_output(
  id : InvocationId,
  decode : (@types.InvocationOutput) -> T raise,
  decode_error~ : (@types.RpcError) -> T raise = error => raise error,
  tool_result~ : ToolResultDecoder? = None,
) -> Invocation[T] {
  Invocation::from_output(
    @agentHost.Invocation::get(id.to_wit()),
    decode,
    decode_error~,
    tool_result~,
  )
}

///|
/// Replaces the result decoder. The returned handle owns the same resource;
/// use it instead of the original handle.
pub fn[T, U] Invocation::map(
  self : Invocation[T],
  f : (T) -> U raise,
) -> Invocation[U] {
  {
    id: self.id,
    raw: self.raw,
    decode: output => f((self.decode)(output)),
    decode_error: error => f((self.decode_error)(error)),
    tool_result: self.tool_result,
  }
}

///|
/// The ID of the invocation. Store it to reach the invocation from a later
/// invocation of this agent.
pub fn[T] Invocation::id(self : Invocation[T]) -> InvocationId {
  self.id
}

///|
/// The current lifecycle state of the invocation. Raises
/// `RpcError::NotFound` when the invocation or its agent no longer exists.
pub async fn[T] Invocation::status(self : Invocation[T]) -> InvocationStatus {
  match self.raw.status() {
    Ok(status) => InvocationStatus::from_host(status)
    Err(error) => raise error
  }
}

///|
/// Awaits the result of the invocation, without starting, resuming or
/// resubmitting it. Raises `RpcError::Cancelled` when the invocation was
/// cancelled before it started, and the error of `decode` when the result does
/// not decode. Every call asks the host again.
pub async fn[T] Invocation::await_result(self : Invocation[T]) -> T {
  let awaited = match self.tool_result {
    Some(decoder) => decoder.await_result(self.raw)
    None => self.raw.await_()
  }
  match awaited {
    Ok(output) => (self.decode)(output)
    Err(error) => (self.decode_error)(error)
  }
}

///|
/// Withdraws the invocation if it has not started yet, and returns `true`.
/// When it has started, records a cancel request, which the invocation's code
/// observes, and returns `true`, also when a request was already recorded; the
/// invocation keeps running until its code returns. Returns `false` when the
/// invocation already finished and its background work ended, or was already
/// withdrawn.
pub async fn[T] Invocation::cancel(self : Invocation[T]) -> Bool {
  match self.raw.cancel() {
    Ok(cancelled) => cancelled
    Err(error) => raise error
  }
}

///|
/// Releases the handle. The invocation keeps running.
pub fn[T] Invocation::drop(self : Invocation[T]) -> Unit {
  if self.tool_result is Some(decoder) {
    decoder.release_with_handle()
  }
  self.raw.drop()
}

///|
/// The lifecycle state of an accepted invocation.
#derive(Debug, Eq)
pub(all) enum InvocationStatus {
  /// Accepted and waiting for its turn
  Pending
  /// Accepted and waiting for its scheduled time
  Scheduled
  /// Started and executing
  Running
  /// Started and waiting, for example for a promise or a timer
  Waiting
  /// Started and waiting to retry after a failure
  Retrying
  /// Started, and Golem interrupted its agent, for example to clean up an unfinished HTTP request
  Interrupted
  /// Finished with a result
  Completed
  /// Finished with a failure
  Failed
  /// Withdrawn before it started
  Cancelled
  /// Recorded its result, then its agent failed during the invocation's
  /// background work
  BackgroundFailed
}

///|
pub extend InvocationStatus with Debug::{to_repr}

///|
pub extend InvocationStatus with Eq::{equal, not_equal}

///|
fn InvocationStatus::from_host(
  status : @agentHost.InvocationStatus,
) -> InvocationStatus {
  match status {
    PENDING => Pending
    SCHEDULED => Scheduled
    RUNNING => Running
    WAITING => Waiting
    RETRYING => Retrying
    INTERRUPTED => Interrupted
    COMPLETED => Completed
    FAILED => Failed
    CANCELLED => Cancelled
    BACKGROUND_FAILED => BackgroundFailed
  }
}
