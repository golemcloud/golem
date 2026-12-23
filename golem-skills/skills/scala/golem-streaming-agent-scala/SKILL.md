---
name: golem-streaming-agent-scala
description: "Declares, implements, and calls streaming Scala actor (agent) methods. Use for AgentStream input or output, nested streams, pull-based back-pressure, cancellation, generated RPC clients, bridge SDKs, or CLI streaming."
---

# Streaming Actor Methods in Scala

Use `golem.schema.AgentStream[A]` anywhere in an actor method's input or output graph. Streams may
be direct values or nested in case classes, tuples, options, either/results, collections, and other
stream items. Each endpoint travels with its containing value; do not model streams as fixed slots.

```scala
import golem.BaseAgent
import golem.runtime.annotations.{agentDefinition, agentImplementation}
import golem.schema.AgentStream
import scala.concurrent.Future

@agentDefinition()
trait StreamingAgent extends BaseAgent:
  class Id(val name: String)
  def sum(values: AgentStream[Long]): Future[Long]
  def doubled(values: AgentStream[Long]): Future[AgentStream[Long]]
  def siblings(): Future[(AgentStream[String], AgentStream[Long])]
```

## Consume, Produce, and Forward

`pull()` returns `Future[Option[A]]`: `None` is normal close and a failed future is an actual
producer, decode, transport, or invocation failure.

```scala
import scala.concurrent.{ExecutionContext, Future}

private given ExecutionContext = ExecutionContext.parasitic

def collectSum(input: AgentStream[Long]): Future[Long] =
  def loop(total: Long): Future[Long] = input.pull().flatMap:
    case Some(value) => loop(total + value)
    case None        => Future.successful(total)
  loop(0L)

def doubledStream(input: AgentStream[Long]): AgentStream[Long] =
  input.map(_ * 2)
```

Build a demand-driven producer from a ZIO Blocks `Stream`. The stream runs only after downstream demand, which provides back-pressure. Throw `StreamError.Failed(typedValue)` for a declared typed terminal failure; ordinary producer errors become typed string failures. Use `Either[E, A]` for per-item errors that do not end the stream. Attach `ensuringAsync` when the producer owns resources that must be released on completion, failure, or explicit close.

```scala
import zio.blocks.async.*
import zio.blocks.streams.Stream

val output = AgentStream.fromStream(
  Stream
    .fromIterable(List(0L, 1L, 2L))
    .ensuringAsync(Async.fromFuture(releaseProducerResources()))
)
```

Call and await `stream.close()` when stopping early. Closing fails an active pull promptly and
awaits local finalization; cancellation of remote producer work is cooperative. Forward an unread
input directly by returning it. Passing, returning, mapping, or forwarding a stream transfers
ownership, so the original cannot be pulled, closed, or sent again.

## Ordering and Errors

- Items in one stream remain ordered. Separate sibling streams have no relative ordering
  guarantee; consume them concurrently if either producer may block waiting for demand.
- Normal `None`, explicit `close`, transport disconnect, producer failure, and fatal invocation
  failure are distinct outcomes.
- After item EOF, `pull()` awaits the completion outcome. A failure rejects the future once with `golem.schema.StreamError`; later pulls return `None`. Catch the failed future to preserve unrelated sibling streams.
- `Failed` carries a typed schema value. `Trapped`, `Cancelled`, `Abandoned`, `Interrupted`, and `ResourceExhausted` are host outcomes; guests may author only success or `Failed`. `Cancelled.name` is `AbortError`. An unsettled writer becomes `Abandoned` on normal body completion, or `Trapped` when its body traps.
- Forward an unread stream to preserve its original outcome; item EOF alone is not proof of success. Explicit close releases the endpoint without awaiting its outcome.
- Closing cannot interrupt arbitrary producer work already running, and remote cleanup need not
  complete before a later invocation.

## Calling Through Actor RPC

Definition-derived and generated guest clients accept and return `AgentStream` recursively:

```scala
val target = StreamingAgentClient.upsert("main")
val input  = AgentStream.fromStream(Stream.fromIterable(values))
val result: Future[AgentStream[Long]] = target.flatMap(_.doubled(input))
```

Declare cross-component dependencies in `golem.yaml` and follow the
`golem-call-another-agent-scala` guide. Streaming methods are awaited only. CLI-generated internal
and external bridge clients omit fire-and-forget and scheduling helpers for recursively stream-bearing
methods. Definition-derived clients still expose those helpers; live stream inputs fail runtime
encoding at those boundaries. Their presence is not a supported way to trigger or schedule streaming
methods, including methods with stream-free inputs but streaming outputs. A constructor containing
a stream is rejected.

For an external JVM application, declare `bridge.scala.external` as described by
`golem-call-from-external-scala`. Generated methods return the external bridge runtime's
`Future[AgentStream[A]]`. Claim it once with `consume()`, call `pull()` on the resulting consumer,
and call `cancel()` or `drop()` on that consumer when stopping early. Keep the client/session alive
until every returned stream is drained or cancelled.

## CLI and MCP

The `golem-invoke-agent-scala` guide documents direct CLI streaming. Stdin can feed exactly one
direct stream parameter with `-`; nested or sibling input streams require an SDK client. Structured
output is a lifecycle-document sequence. A CLI disconnect detaches rather than cancelling the
durable invocation; save and resume the session to reconnect.

MCP uses Streamable HTTP, but currently excludes every method whose schema recursively contains an
actor stream. Add a bounded, stream-free adapter if the same capability must be exposed over MCP.

## Start and Verify

```shell
golem new --yes --template scala streaming-agent
golem build
golem deploy --yes
```

The repository's
[cross-language streaming RPC fixture](https://github.com/golemcloud/golem/tree/main/test-components/agent-rpc)
exercises direct, nested, sibling, forwarding, cancellation, and failure behavior across the
shared RPC contract.
