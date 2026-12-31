---
name: golem-fire-and-forget-scala
description: "Triggering an actor (agent) invocation without waiting for the result in a Scala Golem project. Use when the user asks about fire-and-forget calls, async triggers, or enqueuing actor work."
---

# Fire-and-Forget Actor Invocation (Scala)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target actor and returns its handle once the target has durably accepted the invocation, without waiting for the result. The target actor processes the invocation asynchronously.

## Usage

For stream-free methods, access `.trigger()` on the per-method wrapper. In both durable and ephemeral clients it returns `Future[golem.runtime.rpc.Invocation[Out]]`, where `Out` is the method's result type. The future completes with the invocation's handle once the target has durably accepted the invocation, without waiting for its result; it fails with `golem.runtime.rpc.AgentRpcException` when the target rejects it. Compose or return that future to observe acceptance. Streaming methods require awaited calls; bridge clients omit trigger helpers for those methods, while definition-derived clients can expose helpers that reject live stream inputs at runtime. `trigger` never lends a scope card.

```scala
import golem.concurrent.Implicits.global
import scala.concurrent.Future

val counter = CounterAgentClient.upsert("my-counter")

// Fire-and-forget — the returned future completes when the target accepted the invocation
def bump(): Future[Unit] =
  counter.flatMap(_.increment.trigger()).map(_ => ())

// With arguments
val processor = DataProcessorAgentClient.upsert("pipeline-1")
def submit(): Future[Unit] =
  processor.flatMap(_.processBatch.trigger(batchData)).map(_ => ())
```

## The Invocation Handle

The handle has `id: golem.InvocationId`, `status(): Future[InvocationStatus]`, `awaitResult(): Future[Out]` and `cancel(): Future[Boolean]`:

```scala
import golem.runtime.rpc.{Invocation, InvocationStatus}

for {
  client     <- processor
  invocation <- client.processBatch.trigger(batchData)
  status     <- invocation.status()          // e.g. InvocationStatus.Pending
  result     <- invocation.awaitResult()     // awaits without resubmitting
} yield result
```

- The ID only locates the invocation; it is not authority. Only the actor that started the invocation, or a caller with the applicable management permission, can observe or cancel it; others fail with `AgentRpcError.Denied`.
- Store `invocation.id` to await the result in a later invocation of the same actor: `Invocation.get[Out](id).awaitResult()`. `Invocation.get` makes no remote call; `Out` must have a `Schema`.
- Dropping the handle, or not awaiting `awaitResult()`, only detaches: the invocation keeps running.
- `cancel()` withdraws the invocation if it has not started and returns `true`; for a running invocation it records a cancel request, which the invocation's code observes, and returns `true` as well. It returns `false` when the invocation already finished or was already withdrawn.
- `awaitResult()` of a cancelled invocation fails with `AgentRpcError.Cancelled`; unknown or deleted work fails with `AgentRpcError.NotFound`.

## When to Use

- **Breaking RPC cycles**: If actor A calls actor B and B needs to call back to A, use `.trigger` for the callback; an awaited callback fails with `reentrant-call`
- **Background work**: Enqueue work on another actor without blocking the current actor
- **Fan-out**: Trigger work on many actors in parallel without waiting for all results
- **Event-driven patterns**: Notify other actors about events without coupling to their processing time

## Example: Calling Back the Caller

```scala
// In AgentAImpl: return B's Future, keeping A's invocation open until B returns.
override def run(data: String): Future[String] =
  AgentBClient.upsert("b1").flatMap(_.doWork(data))

// In AgentBImpl: enqueue the callback without waiting for A to execute it.
override def doWork(data: String): Future[String] = {
  val computed = s"processed: $data"
  AgentAClient.upsert("a1").flatMap(_.onWorkDone.trigger(computed)).map(_ => computed)
}
```

The traits must declare `run`, `doWork`, and `onWorkDone`; use an execution
context for `map`. B waits for callback enqueue acceptance, not callback execution.

The direction matters. If A *triggers* B instead, an awaited call from B back to a serial A is refused with `reentrant-call`, even after A's invocation finished: trigger or schedule that call too.

## CLI Equivalent

From the command line, use `--trigger`:

```shell
golem actor invoke --trigger 'CounterAgent("my-counter")' increment
```
