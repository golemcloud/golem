---
name: golem-call-another-agent-effect
description: "Calling another actor (agent) and awaiting its typed result in an Effect-based Golem project. Use for actor-to-actor RPC, remote actor handles, singleton calls, or typed remote failures with @golemcloud/effect-golem."
---

# Calling Another Actor from an Effect Golem Actor

Every value returned by `defineAgent(...)` has a typed `client`. For durable targets, obtain a remote handle by yielding
`Target.client.get(id)`, then invoke one of its methods with the declared named-input
record. Both operations return Effects; do not translate Promise-based SDK examples or invent an
additional `.await()` call.

Ephemeral clients have no `get`: use `newPhantom` or `getPhantom`. Their awaited calls return
`{ value, metadata }`, not the durable method's bare success value.

```typescript
const registerCount = (name: string, count: number) =>
  Effect.gen(function* () {
    const registry = yield* GlobalRegistry.client.get({});
    return yield* registry.register({ name, count });
  });
```

The function-call form of `register(...)` invokes the target and suspends the caller until the
typed result arrives. Actor handlers already receive the SDK's host services, so production handler
code does not provide a separate RPC `Layer`.

## Define and Address the Target

Define the target contract with `defineAgent`, `method`, and Effect Schema. The implemented value
retains the same typed `client` as the unimplemented actor spec.

```typescript
import { Effect, Ref, Schema } from "effect";
import { defineAgent, method, Snapshot } from "@golemcloud/effect-golem";

const RegistryEntry = Schema.Struct({
  name: Schema.String,
  count: Schema.Number,
});

const RegistryState = Schema.Record(Schema.String, RegistryEntry);
const RegistryEntries = Schema.Array(RegistryEntry);

export const GlobalRegistry = defineAgent({
  name: "GlobalRegistry",
  mode: "durable",
  id: {},
  snapshotting: Snapshot.define({
    schema: RegistryState,
    policy: Snapshot.policy.everyN(10),
  }),
  methods: {
    register: method({
      input: { name: Schema.String, count: Schema.Number },
      success: Schema.Boolean,
    }),
    getAll: method({
      input: {},
      success: RegistryEntries,
    }),
  },
}).implement({
  init: () => Ref.make<Record<string, typeof RegistryEntry.Type>>({}),
  methods: (state) => ({
      register: ({ name, count }) =>
        Ref.update(state, (entries) => ({
          ...entries,
          [name]: { name, count },
        })).pipe(Effect.as(count < 5)),

      getAll: () => Ref.get(state).pipe(Effect.map(Object.values)),
  }),
  snapshot: Snapshot.ref<Record<string, typeof RegistryEntry.Type>>(),
});
```

Constructor parameters and method parameters/results/errors must use WIT-representable schemas.
Automatic snapshot schemas are private JSON state and may additionally use JSON-representable
Effect schemas such as `Schema.Record(...)`. For a dynamic string-keyed snapshot collection, use a
record when keyed lookup is the natural state model; convert it to an array only at a public method
boundary whose WIT schema is `Schema.Array(...)`.

Constructor parameters identify the durable target instance. Pass the complete named record to
`client.get`:

```typescript
const getCounter = Effect.gen(function* () {
  return yield* CounterAgent.client.get({ name: "my-counter" });
});
```

For a singleton declared with `id: {}`, pass an empty record; `get()` and
`get(undefined)` are not the typed API:

```typescript
const getRegistry = Effect.gen(function* () {
  return yield* GlobalRegistry.client.get({});
});
```

Getting a handle does not eagerly run the target constructor. The target actor is created or loaded
when first invoked, and later calls with the same actor id fields address the same durable
instance.

## Await a Remote Result in a Handler

Remote method inputs are always named records. Pass `{}` when the method declares `input: {}`.
Yield the remote call directly to use its success value:

```typescript
increment: () =>
  Effect.gen(function* () {
    const { count } = yield* Ref.updateAndGet(state, ({ count }) => ({
      count: count + 1,
    }));

    const registry = yield* GlobalRegistry.client.get({});
    return yield* registry.register({ name, count });
  }).pipe(Effect.scoped, Effect.orDie),
```

Here `increment` can declare `success: Schema.Boolean`: the returned boolean is the awaited result
of `register`. `Effect.scoped` owns the remote handle through the complete operation.
`Effect.orDie` removes typed client/transport failures from this public method's
error channel by converting them to defects. Use that only when an RPC infrastructure failure
should fail the invocation. If the caller should recover, use `Effect.catch` to return a fallback
or map the failure into a domain error declared by the caller method.

If the target method declares an `error` schema, that domain error is part of the remote call's
typed Effect error channel alongside RPC transport failures. Handle or map it deliberately; do not
use `try`/`catch` around an unexecuted Effect.

## Imports and Registration

- Import local modules with their emitted `.js` suffix under the generated NodeNext/ESM setup.
- Import the target's exported actor spec or implemented value to access `.client`.
- Ensure `src/main.ts` imports every implementation module for side-effect registration.
- For larger layouts, keep the `defineAgent(...)` spec in one module and call `.implement({ ... })` in
  a separate implementation module. Callers can then import the spec without registering another
  implementation.

## SDK Boundary

An encoded actor identity can be parsed once and bound to a typed definition:

```typescript
import { AgentIdentity, Client } from "@golemcloud/effect-golem";

const bindCounter = (encoded: string) => Effect.gen(function* () {
  const identity = yield* AgentIdentity.parse(encoded);
  return yield* identity.client(CounterAgent);
  // Equivalent: yield* Client.bind(identity, CounterAgent)
});
```

Full-definition binding validates the type name and constructor schema, and rejects binding an
existing identity to an ephemeral definition. Method-only bindings do not validate a constructor
or type name. Binding is not remote schema discovery and does not grant permissions: invocation
still requires host authorization. Handle parse, binding, and invocation errors deliberately.

For a separately deployed component, declare an actor dependency in the consuming component:

```yaml
components:
  my-app:consumer:
    dir: consumer
    templates: effect
    dependencies:
      agents:
        - my-app:provider/TsPeer
```

Run `golem build` to generate the Effect guest bridge, then import its exported class, for
example `import { TsPeer } from "ts-peer-guest-client"`. Unlike definition-owned clients, generated
guest bridges use positional arguments: `const peer = yield* TsPeer.get("peer")`, then, for
example, `yield* peer.echo("hello")`. These calls return Effects, not Promises. Read the generated
declarations for the exact identity, method, and configuration shapes; do not edit generated files.
This guest bridge is distinct from the external REST bridge used by Node.js applications.

Avoid awaited RPC cycles such as A waiting for B while B waits for A; sequential durable actors can
deadlock. Use the real remote method's `.trigger(input)` form only when fire-and-forget semantics are
acceptable and the result is not needed.
