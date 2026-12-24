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

Use `CounterAgentClient.upsert(...)` with the target actor's constructor parameters:

```scala
val counter = CounterAgentClient.upsert("my-counter")
```

This returns a `Future[CounterAgentRemote]` with per-method wrapper fields for the **keyed** actor of these constructor parameters. The host creates the actor when it is missing; if it already exists, you get a handle to the existing instance. The future fails with `AgentRpcException` when the host rejects the client.

To create a new actor instead, use `CounterAgentClient.create(...)`, and to address an existing actor by its `golem.AgentId`, use `CounterAgentClient.getById(agentId)`. Both return a `Future` of the client; `getById` fails with `AgentRpcException` when no actor of this type has the ID. Compose `counter.flatMap(_.agentId())` to read the client's `AgentId`. See the `golem-multi-instance-agent-scala` skill.

## Awaited Call

Call a method and wait for the result:

```scala
val result: Future[Int] = counter.flatMap(_.increment())
val count: Future[Int] = counter.flatMap(_.getCount())
```

The call uses the asynchronous `invoke-and-await` host function under the hood — the calling actor **suspends** (yields the WASM event loop) until the target actor returns. The returned `Future` is genuinely async, enabling concurrent RPC calls to multiple actors.

## Ephemeral Targets

The signatures above describe durable targets with stream-free methods. Ephemeral clients, native and CLI-generated, expose only `upsert`. Their awaited calls return `Future[golem.runtime.rpc.InvocationResult[T]]`, which pairs the result with the invocation metadata of the one-shot instance that ran it.

To make an awaited call cancellable, pass a `golem.CancellationSignal` as its last argument, `signal`. When the signal aborts, the call withdraws an invocation that has not started and sends a running one a cancel request. Pass the signal of the method's own `InvocationContext` to forward its cancel request:

```scala
val result: Future[Int] = counter.flatMap(_.increment(signal = context.signal))
```

Failures arrive as a failed `Future` with `golem.runtime.rpc.AgentRpcException`, whose `error: AgentRpcError` tells the cases apart: `Denied`, `NotFound`, `Cancelled`, `RemoteInternal`, `Conflict`, and the actor-domain errors.

## Other Call Modes

Each stream-free method also supports trigger and scheduling. Both return `Future[golem.runtime.rpc.Invocation[Out]]`, the handle of the accepted invocation, and never lend a scope card:

```scala
import golem.runtime.rpc.Invocation

// Each future completes once the target accepted the invocation; return or compose it
val triggered: Future[Invocation[Int]] = counter.flatMap(_.increment.trigger())
val scheduled: Future[Invocation[Int]] = counter.flatMap(_.increment.scheduleAt(Datetime.afterSeconds(60)))
```

The handle has `id`, `status()`, `awaitResult()` and `cancel()`. The ID is a locator, not authority: only the starter or a caller with the applicable management permission can observe or cancel the invocation. Dropping the handle only detaches, and `cancel()` on a running invocation records a cancel request, which its code observes. See the `golem-fire-and-forget-scala` and `golem-schedule-future-call-scala` skills.

## Actors Without a Key

To create multiple distinct instances with the same constructor parameters, use `create` without `keyed`: each call makes a new actor with a new actor ID. See the `golem-multi-instance-agent-scala` skill.

## Cross-Component RPC

When calling actors defined in a **different component**, the generated client type is available after running `golem build` — the build step generates bridge SDK code for inter-component dependencies declared in `golem.yaml`.

## Avoiding Call Cycles

**Never create RPC cycles** where A awaits B and B awaits A — Golem refuses the call back with the `reentrant-call` RPC error. Use `.trigger()` (fire-and-forget) for the call back. See the `golem-fire-and-forget-scala` skill.
