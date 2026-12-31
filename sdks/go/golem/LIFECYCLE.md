# Invocation task ownership

Go agent types admit concurrent invocations by default. Set `Serial: true` in
`golem.Spec` for serial admission. Serial admission does not serialize goroutines
within one invocation. Use `sync.Mutex` to protect shared state across RPC waits.

Before returning a result, an in-guest channel receive needs a live progress
source, such as another runnable goroutine, a pending host call or a timer.
Concurrent admission alone does not keep a channel-only wait alive for a future
invocation; without a progress source, the handler fails to produce a result.
For coordination with a later caller, create a Golem promise in a preparation
method, return its ID, and await that promise in the waiting method. The host
promise keeps the wait resumable until the caller completes it.

A handler's goroutine can park on an in-guest channel after the result without
keeping the agent busy. A later invocation can wake it. The goroutine, its children,
timer callbacks and iterators retain their owning component task and outgoing
RPC caller. Capture `ctx.Caller()` before a non-stream handler returns if a child
will read it later: a first local read after the result is rejected.
Pass `ctx` to share the invocation's cancellation signal. When the result returns,
new background host calls use the agent's authority without the invocation's lent
scope card or a later invocation's scope card. Calls admitted before the result
retain their admitted authority. Background work parked only on guest state is not saved in an
application snapshot; save any state needed to reconstruct it in the actor.

Pending timer callbacks keep their owning component task alive even after its
last goroutine exits. Stopping the last timer of a task with no goroutines
releases its host clock wait and closes the task. A task with parked goroutines
can retain an obsolete clock wait until that wait completes or the task closes.
Timers created during package initialization join the first component task
that services them. Their callbacks run on that task; its ordinary clock reads
and yields service the timers without advancing custom durability clocks.

# Results and tool outputs

`tool.Invocation.Detach` permanently stops local result delivery. A later `Wait` returns
`ErrResultDetached`. Detach does not cancel the invocation or close either tool
output. It releases the result observer immediately unless a host Get is active.
In that case an already blocked Wait and physical release wait for Get to settle;
delivery is marked detached immediately, but the SDK does not interrupt Get.
Late success values and
custom tool-error payloads are disposed in their raw form before decoding or
transferring capabilities. Capabilities already delivered belong to the caller;
detaching does not revoke them. Concurrent waiters share one observation and see
the same completed outcome, not an intermediate zero value.

`tool.Invocation.Cancel` explicitly requests invocation cancellation. It does not detach the
result or close local output readers. The runtime can complete the invocation
before cancellation takes effect. Cancel after physical observer release is a
no-op. Cancel during a detached but still active Get can still reach the runtime.

Closing stdout or stderr is permanent and independent of its sibling and of the
invocation. `Close` returns promptly while an active native read continues. The
SDK suppresses late bytes and releases the reader after that read settles. It
does not interrupt the native read, promise resumable pending reads, or install a
new buffering mechanism. An active read that never settles can retain its host
resource. A taken output must be read or closed by its owner; Wait drains only
untaken outputs. After detachment, Wait still starts those drains (or forwards
untaken outputs beneath middleware), but returns `ErrResultDetached` without
waiting for them. Detach alone does not start output drains. Take an output
before Wait to retain control of reading or closing it. After Detach, the caller
must still call Wait, or take and read or close each output. An unread output
can retain its host resource and block the producer on backpressure. Detach is
result-only, not a fire-and-forget operation for the whole call.

Tool handlers and middleware use the same output terminal rules:

| Handler outcome | Invocation outcome | Implicit outputs |
| --- | --- | --- |
| Successful return | Success | Attempt finish independently |
| Declared RaisedError, returned or panicked | Custom error | Attempt finish independently |
| Undeclared named RaisedError | Invalid result | Attempt finish independently |
| Intentional SDK error or forwarded tool error | Preserve its category | Attempt finish independently |
| Ordinary panic or unclassified returned error | Component trap | Attempt fail independently, then panic unchanged |

An implicit finish error or cleanup panic never replaces the handler outcome,
skips cleanup of its sibling, or overwrites an explicit output terminal.

## Static command resource reads

A callable tool command can select an existing output for resource-serving
surfaces in its `CommandSpec`:

```go
s.Resource(tool.ResourceReadSpec{Payload: "result", NotFound: "not-found"})
s.Raises(notFound, offline)
```

`Payload: "result"` selects the structured result already declared by the
command's result type. A `golem.Unit` result does not declare a result channel.
`Payload: "stdout"` or `Payload: "stderr"` selects that existing stream, not
the structured result. Declare the stream with `s.Stdout()` or `s.Stderr()` on
an `OutputCommand` or `OutputBody`. The declaration order does not matter.

`NotFound` is optional. When present, it must be the canonical name of an error
listed with `s.Raises`, not a Go error type or a message. That error identifies
an absent resource to a resource-serving surface; other errors remain failures.
Leave `NotFound` empty to keep every error an ordinary failure.

The SDK diagnoses invalid output and error references early. The host remains
authoritative for metadata validation. This declaration does not export a
resource, imply read-only behavior, enable caching, or change ordinary command
calls. Calls still return the same structured result and declared errors, and
stream readers still follow the output lifecycle described above.
Resource serving is not available yet. The current manifest does not accept
`mcp.resources`. A future deployment option will control resource export;
GOL-1660 will add serving for declared payload selections.

`reflection.Command.ResourceRead()` returns the declaration and a presence flag.
Commands without a declaration, including namespace-only nodes, return false.
Declarations apply only to their own command body; children do not inherit them.

## Compensable transactions

`transaction.Fallible` and `transaction.Infallible` compensate successful steps in
reverse order after a body error or a catchable panic. A failed or panicking step
does not register its compensation. Compensation stops at its first error or panic.
`Fallible` returns a `Failure` after a returned error. After a panic it compensates,
then re-panics with the original value only after complete rollback. Partial rollback
returns a `Failure` that preserves the original panic and the compensation failure.

`Infallible` returns `golem.Result[Out, transaction.Failure[E]]`, not a bare `Out`.
Handle its error arm: a partial rollback, an exhausted retry policy, or a policy
error must not be ignored. `Failure.Error` holds the returned body error;
`Failure.Panic` holds the original recovered value instead when the body panicked.
`CompensationFailure` and `CompensationPanic` preserve rollback failures.
`RolledBackFully` accounts for both kinds of rollback failure.

After a complete rollback, `Infallible` resolves a policy with verb `saga`, the
current agent's `urn:worker:<component-id>/<agent-id>` URI, a one-based `attempt`,
and `error-kind` (`operation-error` or `panic`). No transaction name is available
in this API. It passes that same context and the opaque retry state to the host
evaluator. The first state is empty; subsequent decisions receive the returned
state. The host uses its configured retry policy when no rule matches. A saga
policy must have a finite retry count or time bound, or use `Never`; policy changes
and invalid policies return `Failure.PolicyError`. Exhaustion returns
`Failure.Exhausted`. Partial rollback never starts another attempt.

The durable clock is observed before the first attempt. Elapsed time includes
the body, rollback, and each durable `time.Sleep`. Saga retries use the host
evaluator, not `retry.Policy.Schedule`. Attempts append history; they do not
rewind previous calls. A process abort or an uncatchable runtime trap cannot run
Go compensation code.
