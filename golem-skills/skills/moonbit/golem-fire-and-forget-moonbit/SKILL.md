---
name: golem-fire-and-forget-moonbit
description: "Triggering a MoonBit Golem agent invocation without waiting for the result. Use when the user asks to fire-and-forget, trigger asynchronously, or enqueue an agent call from within agent code."
---

# Fire-and-Forget Agent Invocation (MoonBit)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target agent and continues without waiting for the result. It returns once the target has durably accepted the invocation. The target agent processes the invocation asynchronously. This is for **agent-to-agent calls from code**, not from the CLI.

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

// In a later invocation of this agent, rebuild the handle from the ID (no remote call):
let again = CounterAgentClient::get_increment_invocation(@rpc.InvocationId::parse(stored))
defer again.drop()
```

- `await_result()` waits without starting or resubmitting the invocation. It raises `RpcError::Cancelled` when the invocation was cancelled.
- `cancel()` returns `true` when it withdrew an invocation that had not started, `false` when it already finished or was already cancelled, and raises `RpcError::CannotCancelRunning` while it runs.
- The ID only locates the invocation. Only the agent that triggered it, or a caller with management permission, can read its status, await it or cancel it; others get `RpcError::Denied`.
- `trigger_` never lends a scope card.

## When to Use

- **Background work**: Enqueue work on another agent without blocking the current agent
- **Fan-out**: Trigger work on many agents in parallel without waiting for all results
- **Event-driven patterns**: Notify other agents about events without coupling to their processing time

## Calling Back the Caller

A trigger does **not** break an RPC cycle. Golem records the call tree of every invocation, and a triggered invocation descends from the invocation that triggered it. When B calls back A, which called or triggered B, Golem refuses the call with the `reentrant-call` RPC error: on a serial agent (the default) always, even after A's invocation finished. Schedule the callback for the current time instead. A scheduled invocation starts a new call tree, so A accepts it and runs it after its current invocation.

```moonbit
// In moon.pkg:
// import { "golemcloud/golem_sdk/interface/wasi/clocks/system-clock" @systemClock }

// In AgentA — calls AgentB and waits
AgentBClient::scoped_upsert("b1", async fn(client) {
  let result = client.do_work(data) // OK: awaited call
  // ...
})

// In AgentB — a callback to AgentA, which is up the call tree, must be scheduled
AgentAClient::scoped_upsert("a1", async fn(client) {
  // a trigger_ call here fails with reentrant-call
  client.schedule_on_work_done(@systemClock.now(), result).drop()
})
```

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
golem agent invoke --trigger 'CounterAgent("my-counter")' increment
```

See the `golem-trigger-agent-moonbit` skill for full CLI details.
