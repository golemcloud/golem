---
name: golem-multi-instance-agent-effect
description: "Creating and reconnecting multiple Effect-based actor (agent) instances with identical actor id fields. Use for phantom actors, newPhantom/getPhantom, phantom IDs, or independent per-instance state with @golemcloud/effect-golem."
---

# Phantom Actors in Effect Golem

Phantom actors give otherwise identical actor id fields an additional UUID identity. A
regular durable actor is addressed only by its actor id fields, so repeated `client.get`
calls reach the same instance. Each durable `client.newPhantom` call generates a fresh UUID and therefore
addresses an independent instance with its own state.

```text
Collector("shared")
Collector("shared")[a09f61a8-677a-40ea-9ebe-437a0df51749]
```

The bracketed UUID is part of the actor ID. The regular and phantom IDs above never share state.

## Typed Client API

Every value returned by `defineAgent(...)` exposes a typed `client`. Effect clients use named
actor id records and return `Effect` values. This table describes durable targets:

| API | Meaning |
| --- | --- |
| `Agent.client.get({ name: "shared" })` | Address the regular durable instance |
| `Agent.client.newPhantom({ name: "shared" })` | Address a fresh phantom and return a handle with `phantomId: string` |
| `Agent.client.getPhantom({ name: "shared" }, phantomId)` | Reconnect to the phantom with that UUID string |

All three forms optionally accept the client options record as their last argument. Do not use
positional actor id fields, put the UUID in the actor id record, reverse the
`getPhantom` arguments, or translate static methods from the Promise-based TypeScript SDK.

Remote methods also take their declared named parameter record. Pass `{}` to a no-parameter
method. Yield both the client constructor Effect and each remote method Effect:

```typescript
const collector = yield* Collector.client.newPhantom({ name });
yield* collector.addValue({ value: 10 });
const total = yield* collector.getTotal({});
```

Client construction and remote calls have typed RPC/configuration errors. Handle or map them when
they are domain-relevant. Use `Effect.orDie` to turn an unexpected failure into a defect rather
than declaring an unrelated domain error. An unhandled defect fails the invocation without retry.
Host retry policies govern retryable RPC failures. Use an SDK saga for business-level
compensation and explicit guest-code attempts.

## Stateful Multi-Instance Example

Define the target as a normal durable actor. Phantom identity changes how an instance is addressed;
it does not require a different actor definition.

```typescript
import { Effect, Ref, Schema } from "effect";
import { defineAgent, method, Snapshot } from "@golemcloud/effect-golem";

const Values = Schema.Array(Schema.Number);

export const Collector = defineAgent({
  name: "Collector",
  mode: "durable",
  id: {
    name: Schema.String,
  },
  snapshotting: Snapshot.define({
    schema: Values,
    policy: Snapshot.policy.everyN(10),
  }),
  methods: {
    addValue: method({
      input: { value: Schema.Number },
      success: Schema.Void,
    }),
    getValues: method({
      input: {},
      success: Values,
    }),
    getTotal: method({
      input: {},
      success: Schema.Number,
    }),
  },
}).implement({
  init: () => Ref.make<ReadonlyArray<number>>([]),
  methods: (values) => ({
      addValue: ({ value }) =>
        Ref.update(values, (current) => [...current, value]),
      getValues: () => Ref.get(values),
      getTotal: () =>
        Ref.get(values).pipe(
          Effect.map((current) =>
            current.reduce((total, value) => total + value, 0),
          ),
        ),
  }),
  snapshot: Snapshot.ref<ReadonlyArray<number>>(),
});

export const PhantomCoordinator = defineAgent({
  name: "PhantomCoordinator",
  mode: "durable",
  id: {
    name: Schema.String,
  },
  methods: {
    spawnAndFillPhantom: method({
      input: {},
      success: Schema.Number,
    }),
    spawnTwoPhantoms: method({
      input: {},
      success: Schema.Array(Schema.Number),
    }),
    readNonPhantomCollector: method({
      input: {},
      success: Schema.Number,
    }),
  },
}).implement({
  init: ({ name }) => Effect.succeed(name),
  methods: (name) => ({
    spawnAndFillPhantom: () =>
      Effect.gen(function* () {
        const collector = yield* Collector.client.newPhantom({ name });
        yield* collector.addValue({ value: 10 });
        yield* collector.addValue({ value: 20 });
        return yield* collector.getTotal({});
      }).pipe(Effect.scoped, Effect.orDie),

    spawnTwoPhantoms: () =>
      Effect.gen(function* () {
        const first = yield* Collector.client.newPhantom({ name });
        const second = yield* Collector.client.newPhantom({ name });

        yield* first.addValue({ value: 1 });
        yield* second.addValue({ value: 2 });

        const firstTotal = yield* first.getTotal({});
        const secondTotal = yield* second.getTotal({});
        return [firstTotal, secondTotal];
      }).pipe(Effect.scoped, Effect.orDie),

    readNonPhantomCollector: () =>
      Effect.gen(function* () {
        const collector = yield* Collector.client.get({ name });
        return yield* collector.getTotal({});
      }).pipe(Effect.scoped, Effect.orDie),
  }),
});
```

In an existing application, merge the coordinator methods and handlers into the existing actor
instead of registering a duplicate actor type. Import every implementation module from
`src/main.ts` using its emitted `.js` suffix.

## Save and Reconnect to a Phantom

`newPhantom` adds a canonical UUID string to the returned remote handle. Persist that string in
schema-serializable durable state if another invocation must reconnect later:

```typescript
const first = yield* Collector.client.newPhantom({ name: "shared" });
const savedPhantomId: string = first.phantomId;

const sameInstance = yield* Collector.client.getPhantom(
  { name: "shared" },
  savedPhantomId,
);
const values = yield* sameInstance.getValues({});
```

Calling `getPhantom` again with the same actor id record and UUID is idempotent. No UUID helper
is needed: `newPhantom` already returns the format accepted by `getPhantom`. The caller can capture
`remote.phantomId`. Inside the implementation, read the self identity and parse its encoded ID:

```typescript
import { AgentIdentity, SelfAgentId } from "@golemcloud/effect-golem";

const ownPhantomId = Effect.gen(function* () {
  const self = yield* SelfAgentId.SelfAgentId;
  const identity = yield* AgentIdentity.parse(self.agentId);
  return identity.phantomId; // undefined for a regular identity
});
```

Self metadata reads require view permission on the running actor, not merely an identity-only
grant. `Agents.getSelfMetadata` exposes the same identity plus full metadata, including stored
environment and config fields. Handle parse errors; self host failures through `SelfAgentId` are
defects. Read again after a fork rather than relying on a previously saved identity.

## Ephemeral and HTTP Cases

- A durable actor client exposes `get`, `newPhantom`, and `getPhantom`.
- An ephemeral actor client exposes only `newPhantom` and `getPhantom`; it cannot be addressed by
  actor id fields alone and its state is not durable. Unlike durable `newPhantom`, ephemeral
  `newPhantom` returns an `EphemeralRemoteAgent` directly, without a `phantomId` property. Its
  awaited method calls return `{ value, metadata }`. Do not use the durable save-and-reconnect
  example to capture a UUID from an ephemeral handle.

```typescript
const ephemeralCall = Effect.gen(function* () {
  const remote = yield* EphemeralWorker.client.newPhantom({ name: "task" });
  const { value, metadata } = yield* remote.run({});
  return { value, metadata };
});
```

- To route every HTTP request to a fresh phantom instance, use the mount option:

```typescript
import { Http } from "@golemcloud/effect-golem";

http: Http.mount("/api/{name}", { phantomAgent: true }),
```

This HTTP option asks the host for a fresh instance per request. It does not expose the generated
UUID to the handler.

## Key Constraints

- Two `newPhantom` calls with identical actor id records produce independent identities.
- `client.get` with the same actor id record reaches the same regular durable actor.
- Phantom and regular instances with identical actor id records do not share state.
- `phantomId` is a lowercase hyphenated UUID string; pass it directly to `getPhantom`.
- Keep remote inputs as named records and execute RPC by yielding the returned Effects.
- Do not invent `getOwnPhantomId`, positional client constructors, or Promise-based wrappers.
