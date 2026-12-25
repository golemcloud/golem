---
name: golem-read-only-method-effect
description: "Marking Effect actor (agent) methods as read-only for a side-effect-free guarantee and result caching. Use when the user wants a cacheable query method, a method that must not write to the oplog, or HTTP GET endpoints that emit cache headers."
---

# Marking Actor Methods as Read-Only (Effect)

## Overview

A **read-only** actor method is one you promise is a **pure read** of the actor's already-loaded state: it must not mutate anything and its result must depend only on its inputs and the current state. Golem enforces the most important part of this contract — **writes through durable host APIs (key-value/blob storage, databases, promises, actor management), outgoing HTTP, and RPC calls to other actors trap** at runtime with a typed `ReadOnlyViolation` actor error before they run — but it does **not** detect every source of impurity (in-memory mutation, clocks, randomness, env reads, remote/blob reads, file writes), so keeping the method pure is the author's responsibility (see [What Works in a Read-Only Method](#what-works-in-a-read-only-method)).

Marking a method read-only lets the host bypass the invocation queue and actor loading on a cache hit, and emit HTTP cache headers (`Cache-Control`, `ETag`, `Vary`) for `GET`/`HEAD` routes.

Mark a method read-only by setting `readOnly: true` (or a cache policy object) on the `method(...)` spec.

## Usage

```typescript
import { Effect, Ref, Schema } from "effect";
import { defineAgent, InvocationContext, method } from "@golemcloud/effect-golem";

export const CounterAgent = defineAgent({
  name: "CounterAgent",
  mode: "durable",
  id: { name: Schema.String },
  methods: {
    // Non-read-only: mutates state held in Ref
    increment: method({ input: {}, success: Schema.Number }),
    // Read-only: pure read over already-loaded state (until-write cache default)
    getCount: method({ input: {}, success: Schema.Number, readOnly: true }),
    // Cache options: TTL expiration or never cached ({ cache: "no-cache" })
    recent: method({
      input: {},
      success: Schema.Number,
      readOnly: { cache: { ttlNanos: 30_000_000_000n } },
    }),
    // Reads the caller; the cache is kept per caller
    whoAsked: method({ input: {}, success: Schema.String, readOnly: true }),
  },
}).implement({
  init: () => Ref.make(0),
  methods: (count) => ({
    increment: () => Ref.updateAndGet(count, (value) => value + 1),
    getCount: () => Ref.get(count),
    recent: () => Ref.get(count),
    whoAsked: () =>
      Effect.gen(function* () {
        const { caller } = yield* InvocationContext.InvocationContext;
        return caller.original.toString();
      }),
  }),
});
```

> **Cache policy & per-caller caching.** `readOnly: true` uses the `until-write` policy (cached until the next mutating invocation on the actor). For finer control, pass an object: `readOnly: { cache: 'no-cache' | 'until-write' | { ttlNanos: <bigint> } }` (`no-cache` never caches but enforces side-effect-free rules; `{ ttlNanos }` caches for that duration). The cache is always keyed per caller (the full caller of the invocation and the permissions of its request), and every read-only handler can read `InvocationContext.InvocationContext` (see `golem-add-http-auth-effect`). An authenticated HTTP request gets a `Cache-Control: private` response. Reach for a regular (non-read-only) method whenever you need a side effect.

## What Works in a Read-Only Method

A read-only method must be a **pure function of the actor's already-loaded state and the method inputs**. Operations in the middle column go through Golem's durability layer and **trap** with a typed `ReadOnlyViolation` *before* they run and before anything is persisted. Operations in the right column are **not** detected — they do not trap, so keeping them out is your responsibility.

| Allowed | Not allowed — traps with `ReadOnlyViolation` | Not allowed — not checked, your responsibility |
|---|---|---|
| Reading actor state (`Ref.get(ref)`) | Writing persistent state (storage, databases, promises, actor management) | Mutating in-memory state (`Ref.set`, `Ref.update`, property assignment) |
| Computation over inputs | Outgoing HTTP (`fetch`, `HttpClient`) | Reading the clock / current time (`Date.now()`, `Clock.currentTimeMillis`) |
| Returning derived / aggregated values | RPC calls to other actors | Randomness (`Math.random()`, `Random`) |
| | | Reading environment variables (`process.env`, `ConfigProvider`) |
| | | Remote / blob reads or file writes |

## Common Pitfalls

- **Mutating state in a `Ref` does NOT trap.** Calling `Ref.set` or `Ref.update` inside a read-only handler is a plain in-memory write, not a host call. It does **not** trap, but it silently corrupts actor state and invalidates caching assumptions. Handlers for read-only methods must only call `Ref.get`.
- **Clocks, randomness, and env reads do NOT trap.** Using `Date.now()`, `Clock.currentTimeMillis`, `Math.random()`, or `process.env` does not trap, but introduces non-determinism that poisons cached results. If you need them, use a regular (non-read-only) method instead.
- **Writes to persistent state, outgoing HTTP, and RPC do trap.** Those go through the durability layer and raise `ReadOnlyViolation` before running.
- **Read-only and ephemeral actors are mutually exclusive.** Ephemeral actors (`mode: "ephemeral"`) get a fresh instance per invocation and have no shared state to read from; the host rejects `readOnly` methods on ephemeral actors at registration (see `golem-stateless-agent-effect`).
- **`cache: "no-cache"` does not relax the contract.** It only disables caching of the result; host writes, HTTP, and RPC still trap, and the same purity rules apply.

## Key Points

- `readOnly` is per-method; an actor can mix read-only query methods and mutating methods freely.
- Read-only methods are the natural fit for HTTP `GET`/`HEAD` endpoints (load `golem-add-http-endpoint-effect`).
- A read-only method cannot call another actor via RPC; do read-only RPC fan-out from a regular method instead (see `golem-call-another-agent-effect`).
