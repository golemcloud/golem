---
name: golem-streaming-agent-moonbit
description: "Declares, implements, and calls streaming MoonBit actor (agent) methods. Use for AgentStream input or output, nested streams, back-pressure, drop and cancellation, generated RPC clients, bridge SDKs, or CLI streaming."
---

# Streaming Actor Methods in MoonBit

Use `@schema.AgentStream[T]` in actor method parameters and results. A stream is recursive: it may
be direct, nested in a struct, tuple, option, result, variant, or array, inside a streamed item, or
beside independent sibling streams. Do not assign streams static positions outside their values.

```moonbit nocheck
///|
#derive.golem_schema
pub(all) struct Batch {
  label : String
  values : @schema.AgentStream[UInt]
}

///|
pub async fn StreamingAgent::sum(
  self : Self,
  values : @schema.AgentStream[UInt],
) -> UInt { ... }

///|
pub fn StreamingAgent::doubled(
  self : Self,
  values : @schema.AgentStream[UInt],
) -> @schema.AgentStream[UInt] { ... }
```

## Consume, Produce, and Forward

Read incrementally. `read()` returns `Result[T, StreamError]?`: `None` means normal close, and a terminal failure appears once as `Some(Err(error))`, followed by `None`. Ownership, transport, wire-decode, and item-decode failures are `AgentStreamReadError`; operation cancellation propagates as cancellation, not EOF.

```moonbit nocheck
///|
async fn sum_stream(input : @schema.AgentStream[UInt]) -> UInt {
  defer input.drop()
  let mut total = 0U
  for ;; {
    match input.read() {
      Some(Ok(value)) => total += value
      Some(Err(error)) => raise error
      None => return total
    }
  }
}
```

Create a lazy producer with `AgentStream::produce`:

```moonbit nocheck
///|
fn doubled_stream(
  input : @schema.AgentStream[UInt],
) -> @schema.AgentStream[UInt] {
  @schema.AgentStream::produce(
    async fn(writer) {
      defer input.drop()
      for ;; {
        match input.read() {
          Some(Ok(value)) =>
            if writer.write_one(value * 2U) is @schema.PeerDropped {
              return
            }
          Some(Err(error)) => raise error
          None => return
        }
      }
    },
    on_unstarted_drop=fn() { input.drop() },
  )
}
```

Each `Accepted` write waits for transport acceptance and applies back-pressure; it does not prove
that caller code processed the value. Normal producer return closes the stream. Call `drop()` when
stopping early. A producer observes consumer drop cooperatively when a later write returns
`PeerDropped`.

Endpoints are affine even though MoonBit's type system does not enforce this. Encoding, returning,
or forwarding transfers ownership once. Do not read or send after transfer, EOF, or drop. Return an
unread input directly for zero-copy forwarding; a partially read stream cannot be forwarded.

## Ordering and Errors

- Each stream preserves its own item order. Independent sibling streams have no relative ordering
  guarantee; use a task group to consume them concurrently when back-pressure could block either.
- `StreamError::Failed` carries a typed schema value. Raise it from a producer to declare failure; ordinary producer errors become a typed string failure. `produce` closes successfully on normal return; manual writers must call `close()` for success or `finish(error)` for failure.
- `Trapped`, `Cancelled`, `Abandoned`, `Interrupted`, and `ResourceExhausted` are host outcomes. Guests may author only success or `Failed`. An unsettled writer becomes `Abandoned` when its body completes normally, or `Trapped` when its body traps.
- Catch a terminal failure without failing unrelated sibling streams. `AgentStream[Result[T, E]]` remains useful for per-item errors that do not end the stream. Item EOF alone is not success; the reader waits for its completion outcome.
- `write_one` and `write_all` consume their values even on peer drop or failure; never retry an
  unaccepted suffix that may own nested stream handles.

## Calling Through Actor RPC

Native and generated guest clients expose awaited methods for recursively stream-bearing schemas:

```moonbit nocheck
let target = @streamingClient.StreamingAgent::upsert("main")
let output = target.doubled(
  @schema.AgentStream::produce(async fn(writer) {
    let _ = writer.write_all([1U, 2U, 3U])
  }),
)
defer output.drop()
```

The generated native guest client accepts `@schema.AgentStream[T]` directly, so construct inputs
with `@schema.AgentStream::produce`. External bridge clients may instead generate factory names that
identify the method, direction, and recursive occurrence; nested occurrences append child indices.
Use those bridge factories when a MoonBit type cannot identify the exact wire schema (for example
`Int` could represent several integer widths). Stream-bearing methods do not generate `trigger_*`,
`schedule_*`, or `get_*_invocation`, and constructors cannot contain streams.

For a native external application, declare `bridge.moonbit.external` and follow
`golem-call-from-external-moonbit`. Generated clients expose their runtime `AgentStream`, producer
factories, awaited calls, incremental reads, and `drop()`. Keep the async runtime alive until all
outputs are consumed or dropped.

## CLI and MCP

The `golem-invoke-agent-moonbit` guide covers CLI stream framing. `-` supplies one direct stream
parameter; nested or multiple stream inputs require an SDK client. Structured output consists of
lifecycle documents. Ctrl-C or disconnect detaches from, but does not cancel, the durable
invocation; save and resume the CLI session when needed.

MCP's Streamable HTTP transport does not make actor stream values MCP-compatible. Methods whose
schemas recursively contain streams are currently rejected. Expose a bounded stream-free adapter
for MCP clients.

## Start and Verify

```shell
golem new --yes --template moonbit streaming-agent
golem build
golem deploy --yes
```

For runnable input, output, mixed, nested, sibling, forwarding, cancellation, and failure examples,
see the repository's [MoonBit streaming RPC actor](https://github.com/golemcloud/golem/blob/main/test-components/agent-rpc/golem-it-agent-rpc-moonbit/main.mbt)
and the complete [cross-language fixture](https://github.com/golemcloud/golem/tree/main/test-components/agent-rpc).
