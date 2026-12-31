---
name: golem-fire-and-forget-moonbit
description: "Triggering a MoonBit Golem actor (agent) invocation without waiting for the result. Use when the user asks to fire-and-forget, trigger asynchronously, or enqueue an actor call from within actor code."
---

# Fire-and-Forget Actor Invocation (MoonBit)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target actor and continues without waiting for the result. It returns once the target has durably accepted the invocation. The target actor processes the invocation asynchronously. This is for **actor-to-actor calls from code**, not from the CLI.

For CLI fire-and-forget, see the `golem-trigger-agent-moonbit` skill.

## Usage

Methods with recursively stream-free inputs and outputs have an auto-generated async `trigger_` variant. It returns an `@rpc.Invocation[T]` handle, where `T` is the method's return type, and raises when the invocation was not accepted. Run these fragments inside an async function; `AgentClient::scoped_upsert` and its callback are async too. Propagate async to helpers and callers.

The handle owns a host resource: always `drop()` it. Dropping only releases the handle; the invocation keeps running.

```moonbit
AgentClient::scoped_upsert("my-counter", async fn(client) {
  client.trigger_increment().drop()
})
```

With arguments:

```moonbit
DataProcessorClient::scoped_upsert("pipeline-1", async fn(client) {
  client.trigger_process_batch(batch_data).drop()
})
```

## The Invocation Handle

Keep the handle when you need the outcome later:

```moonbit
CounterAgentClient::scoped_upsert("my-counter", async fn(client) {
  let invocation = client.trigger_increment()
  defer invocation.drop()
  let id : @rpc.InvocationId = invocation.id() // to_string() is `<agent-id>.<uuid>`
  let status = invocation.status() // Pending, Running, Completed, ...
  let count = invocation.await_result()
  // ...
})

// In a later invocation of this actor, rebuild the handle from the ID (no remote call):
let again = CounterAgentClient::get_increment_invocation(@rpc.InvocationId::parse(stored))
defer again.drop()
```

- `await_result()` waits without starting or resubmitting the invocation. It raises `RpcError::Cancelled` when the invocation was cancelled.
- `cancel()` returns `true` when it withdrew an invocation that had not started, or recorded a cancel request for a running one, which its code observes; `false` when it already finished or was already withdrawn.
- The ID only locates the invocation. Only the actor that triggered it, or a caller with management permission, can read its status, await it or cancel it; others get `RpcError::Denied`.
- `trigger_` never lends a scope card.

## When to Use

- **Breaking RPC cycles**: If actor A calls actor B and B needs to call back to a serial A, use `trigger_` for the callback; an awaited callback to a serial actor fails with `reentrant-call`
- **Background work**: Enqueue work on another actor without blocking the current actor
- **Fan-out**: Trigger work on many actors in parallel without waiting for all results
- **Event-driven patterns**: Notify other actors about events without coupling to their processing time

## Example: Calling Back the Caller

```moonbit
// In AgentA — calls AgentB and waits
AgentBClient::scoped_upsert("b1", async fn(client) {
  let result = client.do_work(data) // OK: awaited call
  // ...
})

// In AgentB — notifies AgentA without waiting for its result (safe even when A is serial)
AgentAClient::scoped_upsert("a1", async fn(client) {
  client.trigger_on_work_done(result).drop() // OK: waits only for acceptance
})
```

The direction matters. If A *triggers* B instead, an awaited call from B back to a serial A is refused with `reentrant-call`, even after A's invocation finished: trigger or schedule that call too.

## Example: Fan-Out

```moonbit
let regions : Array[String] = ["us-east", "us-west", "eu-central"]
for region in regions {
  RegionProcessorClient::scoped_upsert(region, async fn(client) {
    client.trigger_run_report(report_id).drop()
  })
}
```

## CLI Equivalent

From the command line, use `--trigger`:

```shell
golem actor invoke --trigger 'CounterAgent("my-counter")' increment
```

See the `golem-trigger-agent-moonbit` skill for full CLI details.
