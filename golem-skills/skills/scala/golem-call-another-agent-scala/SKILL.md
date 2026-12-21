---
name: golem-call-another-agent-scala
description: "Calling another actor (agent) and awaiting the result in a Scala Golem project. Use when the user asks about actor-to-actor RPC, calling remote actors, or inter-component communication."
---

# Calling Another Actor (Scala)

## Overview

Native definition-derived SDK clients extend `AgentCompanionBase`. CLI-generated internal bridge clients do not. The examples below use native SDK clients; no manually defined companion is required.

## Setup

Define the actor trait. The SDK auto-generates a `CounterAgentClient` companion object at build time:

```scala
import golem.BaseAgent
import golem.runtime.annotations.agentDefinition

import scala.concurrent.Future

@agentDefinition()
trait CounterAgent extends BaseAgent {
  class Id(val name: String)
  def increment(): Future[Int]
  def getCount(): Future[Int]
}
```

## Getting a Client

Use `CounterAgentClient.get(...)` with the target actor's constructor parameters:

```scala
val counter = CounterAgentClient.get("my-counter")
```

This returns a `CounterAgentRemote` with per-method wrapper fields. It does **not** create the actor — the actor is created implicitly on its first invocation. If it already exists, you get a handle to the existing instance.

## Awaited Call

Call a method and wait for the result:

```scala
val result: Future[Int] = counter.increment()
val count: Future[Int] = counter.getCount()
```

The call uses `async-invoke-and-await` under the hood — the calling actor **suspends** (yields the WASM event loop) until the target actor returns. The returned `Future` is genuinely async, enabling concurrent RPC calls to multiple actors.

## Cancelable Call

The signatures here describe native SDK durable targets with stream-free methods. Native ephemeral clients expose `newPhantom` / `getPhantom`; CLI-generated ephemeral guest bridges expose only `newPhantom`. Their awaited calls return `Future[InvocationResult[T]]`, cancelable calls return `Future[CancelableAsyncInvocation[T]]`, trigger/schedule return `Future[InvocationReceipt]`, and cancelable scheduling returns `Future[CancelableInvocationReceipt]` (types in `golem.runtime.rpc`).

Get a `(Future[Out], CancellationToken)` pair to cancel a pending call:

```scala
val (result, token) = counter.increment.cancelable()
// Later: token.cancel() — best-effort cancellation
```

## Other Call Modes

Each method also supports fire-and-forget and scheduling:

```scala
counter.increment.trigger()                          // fire-and-forget
counter.increment.scheduleAt(Datetime.afterSeconds(60)) // scheduled
counter.increment.scheduleCancelableAt(Datetime.afterSeconds(60)) // cancelable scheduled
```

See the `golem-fire-and-forget-scala` and `golem-schedule-future-call-scala` skills.

## Phantom Actors

To create multiple distinct instances with the same constructor parameters, use phantom actors. See the `golem-multi-instance-agent-scala` skill.

## Cross-Component RPC

When calling actors defined in a **different component**, the generated client type is available after running `golem build` — the build step generates bridge SDK code for inter-component dependencies declared in `golem.yaml`.

## Avoiding Deadlocks

**Never create RPC cycles** where A awaits B and B awaits A — this deadlocks both actors. Use `.trigger()` (fire-and-forget) to break cycles. See the `golem-fire-and-forget-scala` skill.
