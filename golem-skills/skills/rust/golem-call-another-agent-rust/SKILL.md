---
name: golem-call-another-agent-rust
description: "Calling another actor (agent) and awaiting the result in a Rust Golem project. Use when the user asks about actor-to-actor RPC, calling remote actors, or inter-component communication."
---

# Calling Another Actor (Rust)

## Overview

The `#[agent_definition]` macro auto-generates a `<AgentName>Client` type for each actor, enabling actor-to-actor communication via RPC. An awaited call suspends the calling invocation until the target actor returns a result. Other invocations of a concurrent actor can continue.

## Getting a Client

Use `<AgentName>Client::upsert(...)` with the target actor's constructor parameters:

```rust
let counter = CounterAgentClient::upsert("my-counter".to_string()).await;
```

`upsert` connects to the **keyed** actor of these constructor parameters. If the actor does not exist yet, `upsert` creates it and returns after its initialization. If it already exists, you get a handle to the existing instance, and its constructor does not run again.

To connect to an existing actor by its actor ID (a UUID that Golem issues), use `get_by_id`. It never creates the actor and fails with `GolemReflectError::RemoteNotFound` when no actor of this type has the ID:

```rust
let id: golem_rust::AgentId = counter.agent_id().await?;
let same = CounterAgentClient::get_by_id(&id).await?;
```

## Awaited Call

Call a method and wait for the result:

```rust
let result = counter.increment().await;
let count = counter.get_count().await;
```

The calling invocation **waits** until the target actor processes the request and returns. This is the standard RPC pattern. An awaited call is a single async call: to run several at once, join their futures (see the `golem-parallel-workers-rust` skill). Dropping an unfinished awaited call withdraws the invocation on a best-effort basis while it has not started, and sends it a cancel request while it runs.

For an **ephemeral** target, the awaited call returns `golem_rust::InvocationOutput<R>`: the result is in `value`, and `metadata` names the one-shot instance and the invocation that ran.

To start an invocation without waiting for it, use the async `trigger_<method>` or `schedule_<method>`. Both return a `golem_rust::Invocation<R>` handle once the target has accepted the invocation; see the `golem-fire-and-forget-rust` and `golem-schedule-future-call-rust` skills.

## Multiple Actors With the Same Parameters

To create multiple distinct actors with the same constructor parameters, use the async `create`, which creates an actor without a key and with a new actor ID. See the `golem-multi-instance-agent-rust` skill.

## Cross-Component RPC

When calling actors defined in a **different component**, the generated client type is available after running `golem build` — the build step generates bridge SDK code for inter-component dependencies declared in `golem.yaml`.

## Avoiding Call Cycles

**Never create RPC cycles** where A awaits B and B awaits A — Golem refuses the call back with the `reentrant-call` RPC error. Use `trigger_` (fire-and-forget), which waits only until the target accepts the invocation, for the call back. See the `golem-fire-and-forget-rust` skill.
