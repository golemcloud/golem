---
name: golem-call-another-agent-rust
description: "Calling another actor (agent) and awaiting the result in a Rust Golem project. Use when the user asks about actor-to-actor RPC, calling remote actors, or inter-component communication."
---

# Calling Another Actor (Rust)

## Overview

The `#[agent_definition]` macro auto-generates a `<AgentName>Client` type for each actor, enabling actor-to-actor communication via RPC. An awaited call blocks the calling actor until the target actor returns a result.

## Getting a Client

Use `<AgentName>Client::get(...)` with the target actor's constructor parameters:

```rust
let counter = CounterAgentClient::get("my-counter".to_string());
```

This does **not** create the actor — the actor is created implicitly on its first invocation. If it already exists, you get a handle to the existing instance.

## Awaited Call

Call a method and wait for the result:

```rust
let result = counter.increment().await;
let count = counter.get_count().await;
```

The calling actor **blocks** until the target actor processes the request and returns. This is the standard RPC pattern.

## Phantom Actors

To create multiple distinct instances with the same constructor parameters, use phantom actors. See the `golem-multi-instance-agent-rust` skill.

## Cross-Component RPC

When calling actors defined in a **different component**, the generated client type is available after running `golem build` — the build step generates bridge SDK code for inter-component dependencies declared in `golem.yaml`.

## Avoiding Deadlocks

**Never create RPC cycles** where A awaits B and B awaits A — this deadlocks both actors. Use `trigger_` (fire-and-forget) to break cycles. See the `golem-fire-and-forget-rust` skill.
