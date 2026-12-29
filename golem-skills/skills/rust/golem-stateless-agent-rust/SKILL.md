---
name: golem-stateless-agent-rust
description: "Creating ephemeral (stateless) actors (agents) in a Rust Golem project. Use when the user wants a stateless actor, a fresh instance per invocation, no shared state between calls, or a request-handler style actor."
---

# Creating Ephemeral (Stateless) Actors (Rust)

## Overview

An **ephemeral actor** is a Golem actor that gets a **fresh instance for every invocation**. Unlike the default durable actors, ephemeral actors:

- **No shared state**: Each invocation starts from a clean `new()` — field values set in one call are gone by the next
- **No method recovery replay**: An oplog is still recorded lazily (useful for debugging via `golem actor oplog`). If the executor restarts while preparing an invocation, Golem can replay the recorded initialization so that the method can still start. Once the method starts, a failure is terminal; Golem does not replay the method.
- **No persistence**: The actor's memory is discarded after each invocation completes
- **Logical identity**: Constructor parameters address a logical actor proxy; the generated client of an ephemeral actor has only `upsert`. Each invocation runs on a new one-shot instance with its own actor ID, which the invocation metadata reports. A completed one-shot instance is terminal and cannot be reused for another invocation.

This makes ephemeral actors ideal for **pure request handlers**, **stateless transformers**, **adapters**, and **serverless-style functions** where each call is independent.

## How to Create an Ephemeral Actor

Add `ephemeral` to the `#[agent_definition]` attribute:

```rust
use golem_rust::{agent_definition, agent_implementation};

#[agent_definition(ephemeral)]
pub trait RequestHandler {
    fn new() -> Self;
    fn handle(&self, input: String) -> String;
}

struct RequestHandlerImpl;

#[agent_implementation]
impl RequestHandler for RequestHandlerImpl {
    fn new() -> Self {
        Self
    }

    fn handle(&self, input: String) -> String {
        format!("processed: {input}")
    }
}
```

## What "Fresh Instance Per Invocation" Means

Consider a durable actor vs an ephemeral one:

```rust
// DURABLE (default) — state accumulates across calls
#[agent_definition(serial = true)]
pub trait DurableCounter {
    fn new() -> Self;
    fn increment(&mut self) -> u32;
}

// Call increment() three times → returns 1, 2, 3

// EPHEMERAL — state resets every call
#[agent_definition(ephemeral, serial = true)]
pub trait EphemeralCounter {
    fn new() -> Self;
    fn increment(&mut self) -> u32;
}

// Call increment() three times → returns 1, 1, 1
```

Each invocation of an ephemeral actor:
1. Calls `new()` to create a fresh instance
2. Executes the method
3. Discards the instance entirely

## Combining with HTTP Endpoints

Ephemeral actors are a natural fit for HTTP request handlers:

```rust
use golem_rust::{agent_definition, agent_implementation, endpoint};

#[agent_definition(ephemeral, mount = "/api/convert/{name}")]
pub trait ConverterAgent {
    fn new(name: String) -> Self;

    #[endpoint(post = "/to-upper")]
    fn to_upper(&self, input: String) -> String;

    #[endpoint(post = "/to-lower")]
    fn to_lower(&self, input: String) -> String;
}

struct ConverterAgentImpl {
    name: String,
}

#[agent_implementation]
impl ConverterAgent for ConverterAgentImpl {
    fn new(name: String) -> Self {
        Self { name }
    }

    fn to_upper(&self, input: String) -> String {
        input.to_uppercase()
    }

    fn to_lower(&self, input: String) -> String {
        input.to_lowercase()
    }
}
```

POST JSON such as `{"input":"Hello"}` to `/api/convert/demo/to-upper`. The structured body
uses the method parameter name; do not send a bare JSON string.

## When to Use Ephemeral Actors

| Use Case | Why Ephemeral? |
|----------|---------------|
| Stateless HTTP API (REST adapter, proxy) | No state to persist between requests |
| Data transformation / format conversion | Pure function — input in, output out |
| Validation service | Each validation is independent |
| Webhook receiver that forwards events | No need to remember previous webhooks |
| Stateless computation (math, encoding) | No side effects worth persisting |

## When NOT to Use Ephemeral Actors

- **Counters, accumulators, shopping carts** — need state across calls → use durable (default)
- **Workflow orchestrators, sagas** — need oplog for recovery → use durable (default)
- **Actors calling external APIs** where at-least-once semantics matter → use durable (default)
- **Any actor where one call's result depends on a previous call** → use durable (default)

## Key Points

- Ephemeral mode is set at the **actor type level** — all instances of the type are ephemeral
- Constructor parameters still address the logical actor — you can have multiple ephemeral actors with different parameters
- Ephemeral actors can call other actors via RPC and make HTTP requests, but do not durably suspend. Long waits can fail at the executor's `ephemeral_max_sleep` limit.
- The oplog is still recorded lazily, so you can inspect what an ephemeral actor did via `golem actor oplog`. If the executor restarts while preparing an invocation, Golem can replay the recorded initialization so that the method can still start. Once the method starts, a failure is terminal; Golem does not replay the method.
