---
name: golem-schedule-future-call-scala
description: "Scheduling a future actor (agent) invocation in a Scala Golem project. Use when the user asks about delayed invocations, scheduling calls for later, or timed actor execution."
---

# Scheduling a Future Actor Invocation (Scala)

## Overview

A **scheduled invocation** enqueues a method call on the target actor to be executed at a specific future time. The call returns the invocation's handle once the target has durably accepted it; the target actor processes it when the scheduled time arrives.

## Usage

For stream-free methods, `.scheduleAt(when)` enqueues the call for the given time. In both durable and ephemeral clients it returns `Future[golem.runtime.rpc.Invocation[Out]]`: the invocation's handle, once the target has durably accepted it. Return or compose the future to observe acceptance errors (`golem.runtime.rpc.AgentRpcException`); it does not await execution of the scheduled method. `scheduleAt` never lends a scope card and is not available for streaming methods.

```scala
import golem.Datetime
import golem.concurrent.Implicits.global
import scala.concurrent.Future

val counter = CounterAgentClient.upsert("my-counter")

// Schedule increment to run 5 seconds from now; the future completes on acceptance
def scheduleIncrement(): Future[Unit] =
  counter.flatMap(_.increment.scheduleAt(Datetime.afterSeconds(5))).map(_ => ())

// Schedule with arguments — method params first, then when
val reporter = ReportAgentClient.upsert("daily")
def scheduleReport(): Future[Unit] =
  reporter.flatMap(_.generateReport
    .scheduleAt(
      "summary",
      when = Datetime.afterSeconds(3600) // 1 hour from now
    ))
    .map(_ => ())
```

## Datetime Helper

The `golem.Datetime` type provides helper methods:

```scala
import golem.Datetime

Datetime.afterSeconds(60)     // 60 seconds from now
Datetime.afterSeconds(3600)   // 1 hour from now
```

## Cancelling a Scheduled Invocation

The handle's `cancel(): Future[Boolean]` withdraws the invocation if it has not started yet and returns `true`. For a running invocation it records a cancel request, which the invocation's code observes, and returns `true` as well. It returns `false` when the invocation already finished or was already withdrawn. Use asynchronous composition in Scala.js, never `Await.result`. To cancel from a later invocation, keep the `InvocationId`, not a `Future`, and rebuild the handle with `Invocation.get`, which makes no remote call:

```scala
import golem.InvocationId
import golem.concurrent.Implicits.global
import golem.runtime.rpc.Invocation
import scala.concurrent.Future

private var pending: Option[InvocationId] = None

def schedule(): Future[Unit] =
  counter.flatMap(_.increment.scheduleAt(Datetime.afterSeconds(60))).map { invocation =>
    pending = Some(invocation.id)
  }

// From a later invocation of the same actor:
def cancelPending(): Future[Boolean] =
  pending match {
    case Some(id) =>
      pending = None
      Invocation.get[Unit](id).cancel()
    case None => Future.successful(false)
  }
```

The ID only locates the invocation; it is not authority. Only the actor that scheduled the invocation, or a caller with the applicable management permission, can observe or cancel it. Dropping the handle only detaches: the scheduled invocation still runs. The handle also has `status()` and `awaitResult()`; see the `golem-fire-and-forget-scala` skill.

## Use Cases

- **Periodic tasks**: Schedule the next run at the end of each invocation
- **Delayed processing**: Process an order after a cooling-off period
- **Reminders and notifications**: Send a reminder at a specific time
- **Retry with backoff**: Schedule a retry after a delay on failure
