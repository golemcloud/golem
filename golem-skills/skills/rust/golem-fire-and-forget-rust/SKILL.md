---
name: golem-fire-and-forget-rust
description: "Triggering an actor (agent) invocation without waiting for the result in a Rust Golem project. Use when the user asks about fire-and-forget calls, async triggers, or enqueuing actor work."
---

# Fire-and-Forget Actor Invocation (Rust)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target actor and continues without waiting for the result. The call returns once the target has durably accepted the invocation, and the target actor processes it asynchronously.

## Usage

Every method on the generated `<AgentName>Client` has a corresponding async `trigger_` variant. It returns `Result<golem_rust::Invocation<R>, golem_rust::GolemReflectError>`, where `R` is the method's return type, for durable and ephemeral targets alike:

```rust
let counter = CounterAgentClient::upsert("my-counter".to_string()).await;

// Returns once the target accepted the invocation, not when it finished
counter.trigger_increment().await?;

// With arguments
let processor = DataProcessorClient::upsert("pipeline-1".to_string()).await;
processor.trigger_process_batch(batch_data).await?;
```

An error means the invocation was not accepted. Dropping the returned handle only detaches: the invocation keeps running.

## The Invocation Handle

Keep the handle when you need the outcome later:

```rust
use golem_rust::{Invocation, InvocationStatus, OwnedInvocationId};

let invocation = counter.trigger_increment().await?;
let id: OwnedInvocationId = invocation.id().clone(); // text form `<agent-id>.<uuid>`

let status: InvocationStatus = invocation.status().await?; // Pending, Running, Completed, ...
let count: u32 = invocation.await_result().await?;

// In a later invocation of this actor, rebuild the handle from the ID (no remote call):
let again = Invocation::<u32>::get(&id);
```

- `await_result` waits for the result without starting or resubmitting the invocation. It fails with `GolemReflectError::Cancelled` when the invocation was cancelled.
- `cancel().await` returns `true` when it withdrew an invocation that had not started, or recorded a cancel request for a running one, which its code observes; `false` when it already finished or was already withdrawn.
- The ID only locates the invocation. Only the actor that triggered it, or a caller with management permission, can read its status, await it or cancel it.
- `trigger_` never lends a scope card, and it rejects methods with stream parameters or results.

## When to Use

- **Breaking RPC cycles**: If actor A calls actor B and B needs to call back to A, use `trigger_` for the callback; an awaited callback fails with `reentrant-call`
- **Background work**: Enqueue work on another actor without blocking the current actor
- **Fan-out**: Trigger work on many actors in parallel without waiting for all results
- **Event-driven patterns**: Notify other actors about events without coupling to their processing time

## Example: Calling Back the Caller

```rust
// In AgentA — calls AgentB and waits
let b = AgentBClient::upsert("b1".to_string()).await;
let result = b.do_work(data).await; // OK: awaited call

// In AgentB — notifies AgentA without waiting for its result (an awaited call here fails with reentrant-call)
let a = AgentAClient::upsert("a1".to_string()).await;
a.trigger_on_work_done(result).await?; // OK: waits only for acceptance
```

The direction matters. If A *triggers* B instead, an awaited call from B back to a serial A is refused with `reentrant-call`, even after A's invocation finished: trigger or schedule that call too.

## CLI Equivalent

From the command line, use `--trigger`:

```shell
golem actor invoke --trigger 'CounterAgent("my-counter")' increment
```
