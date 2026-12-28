---
name: golem-multi-instance-agent-ts
description: "Creating multiple actors (agents) with the same constructor parameters in TypeScript: actors without a key, client.create, client.getById, and actor IDs. Use when the user needs multiple distinct actors sharing constructor values, asks how to create a new actor and address it later by its actor ID, or asks about multi-instance actors in TypeScript."
---

# Multiple Actors with the Same Constructor Parameters in TypeScript

Every actor has an **actor ID**: a UUID that Golem issues. The `Type(params)` text of the actor type and its `id` record is the actor's **key**. Addressing an actor by its key always reaches the same actor, the **keyed actor** of those parameters. To have many independent actors with identical `id` values, create **actors without a key**: each one gets a new actor ID, and only that ID reaches it again.

## Addresses

The CLI and the REST API address an actor by its key or by its ID:

```
agent-type(param1, param2)                                   // key: the keyed actor
agent-type[a09f61a8-677a-80ea-9ebe-437a0df51749]             // ID
a09f61a8-677a-80ea-9ebe-437a0df51749                         // ID
```

## Creating and Addressing Actors (RPC)

You address another actor through the typed `client` namespace attached to its `defineAgent` definition:

```typescript
await Def.client.upsert(id)                         // the keyed actor; created when missing
await Def.client.create(id, { keyed?, config?, env? })  // a new actor
await Def.client.getById(agentId)                   // an existing actor
```

| Call | Description |
|--------|-------------|
| `await Def.client.upsert(id)` | Address the **keyed** actor of the id record, and create it when it is missing. Takes no config or env |
| `await Def.client.create(id)` | Create a **new actor without a key**, with a new actor ID, after its initialization |
| `await Def.client.create(id, { keyed: true })` | Create the keyed actor; rejects with a `conflict` `RemoteCallError` when it exists |
| `await Def.client.create(id, { config: { foo }, env: { K: 'v' } })` | Set the new actor's non-secret config values and add environment variables (secrets stay host-provisioned) |
| `await Def.client.getById(agentId)` | Address an **existing** actor by its ID; an unknown ID, or the ID of an actor of another type, rejects with a `not-found` `RemoteCallError` |
| `await client.agentId()` | The `AgentId` of the actor the client connects to |

Each method on the client has, besides the awaited call: `.trigger(input)` and `.schedule(at, input)`, which both resolve to an `Invocation` handle once the target accepted the invocation; its `.cancel()` withdraws the invocation while it has not started, and sends it a cancel request while it runs. Withdraw an awaited call with the trailing `{ signal }` option: `method(input, { signal })`, or `method({ signal })` for a method with no input. Aborting withdraws the invocation on a best-effort basis while it has not started; after it starts, aborting sends it a cancel request, which its code may honour or ignore.

### Example

```typescript
import { z } from 'zod';
import { AgentId, defineAgent, method } from '@golemcloud/golem-ts-sdk';

export const Counter = defineAgent({
    name: 'Counter',
    id: { name: z.string() },
    methods: { increment: method({ input: {}, returns: z.number() }) },
});

Counter.implement({
    init: () => ({ count: 0 }),
    methods: {
        increment() {
            this.count += 1;
            return this.count;
        },
    },
});

// Keyed: always the same actor for the same name
const shared = await Counter.client.upsert({ name: 'shared' });
await shared.increment();

// Without a key: every create makes a new actor with a new ID.
const first = await Counter.client.create({ name: 'shared' });
const second = await Counter.client.create({ name: 'shared' });
// first and second are different actors, both with name="shared"

// Reconnect to an existing actor by its ID.
const firstId = await first.agentId();
const sameAgent = await Counter.client.getById(firstId);

// A persisted ID string can be restored later.
const restored = await Counter.client.getById(AgentId.parse(savedIdString));
```

An `AgentId` is a branded string, so persist the actor ID yourself as text (reparsed with `AgentId.parse(...)`) whenever you need to reach an actor without a key again later.

### Actors in Another Component

A generated durable guest client has static `upsert`, `create`, and `getById` methods, with flattened id parameters rather than the definition-client id record. `create` takes the options `{ keyed?, config?, env? }` after the id parameters. For example:

```typescript
const shared = await CounterAgent.upsert('shared');
const fresh = await CounterAgent.create('shared');
const existing = await CounterAgent.getById(await fresh.agentId());
```

See the `golem-call-another-agent-ts` skill for cross-component manifest, TypeScript
source-path, and import setup. The definition-client forms above are for calls
within the component that defines the actor.

## Querying the Actor ID from Inside an Actor

A handler reads its own actor ID with `this.getId()`. Golem also sets `GOLEM_AGENT_ID`, `GOLEM_AGENT_TYPE`, and, only for a keyed actor, `GOLEM_AGENT_KEY` in the actor's environment:

```typescript
export const MyAgent = defineAgent({
    name: 'MyAgent',
    id: { name: z.string() },
    methods: { whoAmI: method({ input: {}, returns: z.string() }) },
});

MyAgent.implement({
    init: () => ({}),
    methods: {
        whoAmI() {
            const agentId = this.getId(); // AgentId
            const key = process.env.GOLEM_AGENT_KEY;
            return key
                ? `I am the keyed agent ${key} with ID ${agentId}`
                : `I am an agent without a key, with ID ${agentId}`;
        },
    },
});
```

## HTTP-Mounted Phantom Actors

When an actor is mounted as an HTTP endpoint, set `phantomAgent: true` in the mount options to make every incoming HTTP request create a **new actor instance** automatically:

```typescript
import { http } from '@golemcloud/golem-ts-sdk';

export const RequestHandler = defineAgent({
    name: 'RequestHandler',
    id: { name: z.string() },
    http: http.mount('/api/{name}', { phantomAgent: true }),
    methods: { /* ... */ },
});
```

Each HTTP request will be handled by a fresh actor instance, even though all instances share the same id values.

## Key Points

- Actors without a key are **fully durable** — they persist just like keyed actors.
- An actor ID is opaque: it does not contain the actor type name or the constructor parameters. Do not build one yourself; get it from `client.agentId()`, `this.getId()`, or the CLI output.
- `upsert` with the same id values always returns the same keyed actor; `create` without `keyed` never does.
- An actor without a key and the keyed actor with the same id values are **different actors** — they do not share state.
