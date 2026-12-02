---
name: golem-fire-and-forget-scala
description: "Triggering an agent invocation without waiting for the result in a Scala Golem project. Use when the user asks about fire-and-forget calls, async triggers, or enqueuing agent work."
---

# Fire-and-Forget Agent Invocation (Scala)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target agent and returns its handle once the target has durably accepted the invocation, without waiting for the result. The target agent processes the invocation asynchronously.

## Usage

For stream-free methods, access `.trigger()` on the per-method wrapper. In both durable and ephemeral clients it returns `Future[golem.runtime.rpc.Invocation[Out]]`, where `Out` is the method's result type. The future completes with the invocation's handle once the target has durably accepted the invocation, without waiting for its result; it fails with `golem.runtime.rpc.AgentRpcException` when the target rejects it. Compose or return that future to observe acceptance. Streaming methods require awaited calls; bridge clients omit trigger helpers for those methods, while definition-derived clients can expose helpers that reject live stream inputs at runtime. `trigger` never lends a scope card.

```scala
import golem.concurrent.Implicits.global
import scala.concurrent.Future

val counter = CounterAgentClient.upsert("my-counter")

// Fire-and-forget — the returned future completes when the target accepted the invocation
def bump(): Future[Unit] =
  counter.increment.trigger().map(_ => ())

// With arguments
val processor = DataProcessorAgentClient.upsert("pipeline-1")
def submit(): Future[Unit] =
  processor.processBatch.trigger(batchData).map(_ => ())
```

## The Invocation Handle

The handle has `id: golem.InvocationId`, `status(): Future[InvocationStatus]`, `awaitResult(): Future[Out]` and `cancel(): Future[Boolean]`:

```scala
import golem.runtime.rpc.{Invocation, InvocationStatus}

for {
  invocation <- processor.processBatch.trigger(batchData)
  status     <- invocation.status()          // e.g. InvocationStatus.Pending
  result     <- invocation.awaitResult()     // awaits without resubmitting
} yield result
```

- The ID only locates the invocation; it is not authority. Only the agent that started the invocation, or a caller with the applicable management permission, can observe or cancel it; others fail with `AgentRpcError.Denied`.
- Store `invocation.id` to await the result in a later invocation of the same agent: `Invocation.get[Out](id).awaitResult()`. `Invocation.get` makes no remote call; `Out` must have a `Schema`.
- Dropping the handle, or not awaiting `awaitResult()`, only detaches: the invocation keeps running.
- `cancel()` withdraws the invocation if it has not started and returns `true`; it returns `false` when the invocation already finished or was already cancelled. Cancelling a running invocation is not supported: it fails with `AgentRpcError.CannotCancelRunning`.
- `awaitResult()` of a cancelled invocation fails with `AgentRpcError.Cancelled`; unknown or deleted work fails with `AgentRpcError.NotFound`.

## When to Use

- **Background work**: Enqueue work on another agent without blocking the current agent
- **Fan-out**: Trigger work on many agents in parallel without waiting for all results
- **Event-driven patterns**: Notify other agents about events without coupling to their processing time

## Calling Back the Caller

A trigger does **not** break an RPC cycle. Golem records the call tree of every invocation, and a triggered invocation descends from the invocation that triggered it. When B calls back A, which called or triggered B, Golem refuses the call with the `reentrant-call` RPC error: on a serial agent (the default) always, even after A's invocation finished. Schedule the callback for the current time instead. A scheduled invocation starts a new call tree, so A accepts it and runs it after its current invocation.

```scala
// In AgentAImpl: return B's Future, keeping A's invocation open until B returns.
override def run(data: String): Future[String] =
  AgentBClient.upsert("b1").doWork(data)

// In AgentBImpl: schedule the callback; a trigger here fails with reentrant-call.
override def doWork(data: String): Future[String] = {
  val computed = s"processed: $data"
  AgentAClient.upsert("a1").onWorkDone
    .scheduleAt(computed, golem.Datetime.afterSeconds(0))
    .map(_ => computed)
}
```

The traits must declare `run`, `doWork`, and `onWorkDone`; use an execution
context for `map`. B waits for callback enqueue acceptance, not callback execution.

## CLI Equivalent

From the command line, use `--trigger`:

```shell
golem agent invoke --trigger 'CounterAgent("my-counter")' increment
```
