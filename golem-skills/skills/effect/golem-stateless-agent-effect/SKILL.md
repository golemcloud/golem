---
name: golem-stateless-agent-effect
description: "Creates ephemeral, stateless Effect Golem actors (agents) with fresh handlers for every invocation. Use for pure request handlers, independent transformations, or actors that must not share state between calls."
---

# Creating Ephemeral Actors with Effect

An ephemeral actor gets a fresh implementation for every invocation. Its actor id fields
still describe its logical identity, but values captured by one invocation's handlers are discarded
when that invocation completes. The oplog remains available for inspection, but Golem does not
replay it to recover an ephemeral actor.

Use ephemeral actors for independent request handling, transformations, validation, adapters, and
other work where one call must not depend on an earlier call. Use a durable actor instead for
counters, carts, workflows, long-running orchestration, or external operations that require durable
recovery.

## Define and Implement the Actor

Set `mode: "ephemeral"` in `defineAgent(...)`. Declare constructor and method contracts with Effect
Schema, return `Effect` values from every handler, and omit `snapshot` for a stateless actor:

```typescript
import { Effect, Schema } from "effect";
import { defineAgent, method } from "@golemcloud/effect-golem";

export const TextProcessorAgent = defineAgent({
  name: "TextProcessorAgent",
  mode: "ephemeral",
  id: {
    processorName: Schema.String,
  },
  methods: {
    toUpper: method({
      input: { input: Schema.String },
      success: Schema.String,
    }),
    toLower: method({
      input: { input: Schema.String },
      success: Schema.String,
    }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    toUpper: ({ input }) => Effect.succeed(input.toUpperCase()),
    toLower: ({ input }) => Effect.succeed(input.toLowerCase()),
  }),
});
```

The `.implement({ init, methods })` call registers the actor eagerly when the module is evaluated. Import the
implementation module from the component entry point so registration occurs:

```typescript
// src/main.ts
import "./text-processor-agent.js";
```

Generated Effect projects use ESM and NodeNext module resolution, so local imports use the emitted
`.js` suffix.

## Fresh Invocation Semantics

For every invocation, Golem:

1. Starts a fresh ephemeral actor instance.
2. Runs `init` and then `methods` to obtain that instance's handlers.
3. Runs the requested handler.
4. Discards the instance and its captured in-memory values.

Do not add `Snapshot.define(...)` or create mutable state merely to
represent a stateless handler. Omitting `snapshot` disables snapshotting. If calls must observe or
update shared state, the actor is not stateless; use a durable actor and the normal snapshot-backed
state pattern instead.

## Effect and CLI Conventions

- Import Effect APIs from `effect` and Golem APIs from `@golemcloud/effect-golem`.
- Use `Schema` values for actor id fields, method parameters, successes, and typed errors.
- Handlers receive named parameter records and return Effects; do not use plain `async` or
  Promise-returning handlers from the non-Effect TypeScript SDK.
- Method names use TypeScript casing. For the example above, invoke `toUpper` and `toLower`, not
  snake_case names.
- Effect components report TypeScript as their source language, so constructor values in CLI actor
  keys and method arguments use TypeScript value syntax.
- Constructor parameters remain part of the CLI address. The example is addressed by its key
  `TextProcessorAgent("processor-1")`; each invocation runs on a new one-shot instance.
- Ephemeral actors can still expose HTTP routes, call other actors, and use Golem host APIs;
  ephemeral mode changes instance lifetime and recovery, not the available capabilities.
- Do not call a runner or registration helper. The top-level `.implement({ ... })` call plus the
  `src/main.ts` side-effect import is the registration path.

## Choosing Ephemeral Mode

Choose `mode: "ephemeral"` when every invocation is independent and losing its in-memory values at
the end of the call is intentional. Keep the default durable mode when:

- a result depends on an earlier invocation;
- an actor coordinates a workflow or saga;
- state must survive suspension, failure, or update; or
- host-operation replay and durable recovery are part of the correctness model.
