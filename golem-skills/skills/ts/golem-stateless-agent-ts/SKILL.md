---
name: golem-stateless-agent-ts
description: "Creating ephemeral (stateless) actors (agents) in a TypeScript Golem project. Use when the user wants a stateless actor, a fresh instance per invocation, no shared state between calls, or a request-handler style actor."
---

# Creating Ephemeral (Stateless) Actors (TypeScript)

## Overview

An **ephemeral actor** is a Golem actor that gets a **fresh instance for every invocation**. Unlike the default durable actors, ephemeral actors:

- **No shared state**: Each invocation starts from a fresh `init()` call — state set in one call is gone by the next
- **No method recovery replay**: An oplog is still recorded lazily (useful for debugging via `golem actor oplog`). If the executor restarts while preparing an invocation, Golem can replay the recorded initialization so that the method can still start. Once the method starts, a failure is terminal; Golem does not replay the method.
- **No persistence**: The actor's memory is discarded after each invocation completes
- **Logical target versus concrete identity**: The `id` record selects the logical target; each call uses a fresh, one-shot concrete actor identity

This makes ephemeral actors ideal for **pure request handlers**, **stateless transformers**, **adapters**, and **serverless-style functions** where each call is independent.

## How to Create an Ephemeral Actor

Set `mode: 'ephemeral'` on the `defineAgent(...)` spec:

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

export const RequestHandler = defineAgent({
    name: 'RequestHandler',
    mode: 'ephemeral',
    id: { name: z.string() },
    methods: {
        handle: method({ input: { input: z.string() }, returns: z.string() }),
    },
});

export const RequestHandlerImpl = RequestHandler.implement({
    init: () => ({}),
    methods: {
        handle({ input }) {
            return `processed: ${input}`;
        },
    },
});
```

## What "Fresh Instance Per Invocation" Means

Consider a durable actor vs an ephemeral one:

```typescript
// DURABLE (default) — state accumulates across calls
export const DurableCounter = defineAgent({
    name: 'DurableCounter',
    id: { name: z.string() },
    methods: { increment: method({ input: {}, returns: z.number() }) },
});
DurableCounter.implement({
    init: () => ({ count: 0 }),
    methods: {
        increment() {
            this.count += 1;
            return this.count;
        },
    },
});
// Call increment() three times → returns 1, 2, 3

// EPHEMERAL — state resets every call
export const EphemeralCounter = defineAgent({
    name: 'EphemeralCounter',
    mode: 'ephemeral',
    id: { name: z.string() },
    methods: { increment: method({ input: {}, returns: z.number() }) },
});
EphemeralCounter.implement({
    init: () => ({ count: 0 }),
    methods: {
        increment() {
            this.count += 1;
            return this.count;
        },
    },
});
// Call increment() three times → returns 1, 1, 1
```

Each invocation of an ephemeral actor:
1. Creates a fresh instance via `init()`
2. Executes the method
3. Discards the instance entirely

## Combining with HTTP Endpoints

Ephemeral actors are a natural fit for HTTP request handlers. Declare an `http` mount on the actor and an `http` endpoint on each method:

```typescript
import { z } from 'zod';
import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';

export const ConverterAgent = defineAgent({
    name: 'ConverterAgent',
    mode: 'ephemeral',
    id: { name: z.string() },
    http: http.mount('/api/convert/{name}'),
    methods: {
        toUpper: method({ input: { input: z.string() }, returns: z.string(), http: http.post('/to-upper') }),
        toLower: method({ input: { input: z.string() }, returns: z.string(), http: http.post('/to-lower') }),
    },
});

export const ConverterAgentImpl = ConverterAgent.implement({
    init: () => ({}),
    methods: {
        toUpper({ input }) {
            return input.toUpperCase();
        },
        toLower({ input }) {
            return input.toLowerCase();
        },
    },
});
```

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

- Ephemeral mode is set at the **actor type level** via `mode: 'ephemeral'` — all instances of the type are ephemeral
- The `id` record defines the logical target, not a reusable concrete instance across calls
- Ephemeral actors can call other actors via RPC and make HTTP requests, but do not support durable suspension or unlimited waits
- The oplog is still recorded lazily, so you can inspect what an ephemeral actor did via `golem actor oplog`. If the executor restarts while preparing an invocation, Golem can replay the recorded initialization so that the method can still start. Once the method starts, a failure is terminal; Golem does not replay the method.
