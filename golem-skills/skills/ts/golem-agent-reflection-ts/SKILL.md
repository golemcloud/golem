---
name: golem-agent-reflection-ts
description: "Composing caller-defined static, discovered, and fully dynamic Golem clients in TypeScript. Use when schemas are caller-owned or discovered at runtime, or an existing AgentId must be bound to a client."
---

# Calling Actors with Runtime Reflection (TypeScript)

Normal RPC is the non-reflective baseline: when producer and caller share a
source definition, use the SDK's ordinary `Target.client` surface. Reflection
adds caller-defined static clients, discovered clients, and fully dynamic
clients. These surfaces compose through immutable schema snapshots and typed
`AgentId` values: opaque UUIDs that Golem issues.

## Discover Actor Types

The reflection API exposes actor types visible in the current environment:

```typescript
import {
  getAllAgentTypes,
  getReflectedAgentType,
} from '@golemcloud/golem-ts-sdk';

const available = await getAllAgentTypes();
const counterType = await getReflectedAgentType('CounterAgent');

if (!counterType) {
  throw new Error('CounterAgent is not visible in this environment');
}

console.log(counterType.name, counterType.mode, counterType.sourceLanguage);
console.log(counterType.methods.map((method) => method.name));
```

An `AgentType` contains its constructor schema, method schemas, descriptions,
implementation identity, and lifecycle mode. Use `method(name)` when selecting
a method dynamically; it returns `undefined` for an unknown method.

## Inspect and Validate Schemas

Constructor and method schemas are exposed as `SchemaRef` values. They accept
canonical JSON, report structured validation issues, and can render JSON
Schema:

```typescript
const method = counterType.method('add');
if (!method) throw new Error('CounterAgent.add is not registered');

const validation = method.input.validateJson({ by: 5 });
if (!validation.success) {
  throw new Error(JSON.stringify(validation.issues));
}

const jsonSchema = method.input.toJsonSchema();
```

Use `packJson` and `unpackJson` only when integrating with APIs that explicitly
exchange schema-native values. Normal reflected calls accept and return JSON.

## Invoke a Durable Actor

Use the reflected type's client factory just like a typed definition factory,
then select the method by name:

```typescript
const counter = await counterType.client.upsert({ name: 'main' });
const invocation = await counter.method('add').invoke({ by: 5 });

console.log(invocation.value);
console.log(invocation.metadata.agentId);
console.log(invocation.metadata.invocationId.toString()); // <agent-id>.<uuid>
```

`upsert` addresses the keyed actor of the constructor input and creates it when it is missing; it takes no overrides. To set configuration, create the actor with `create`, with one canonical JSON value per declared path:

```typescript
const configured = await counterType.client.create(
  { name: 'other' },
  { keyed: true, config: [{ path: ['threshold'], value: 10 }], env: { MODE: 'test' } },
);
```

With `keyed: true`, `create` creates the keyed actor and rejects with a `conflict` `RemoteCallError` when it exists; without it, every `create` makes a new actor without a key, with a new actor ID. The reflected factory rejects unknown paths, secret fields, and invalid values locally. Required local fields may already have component defaults. The host validates the effective configuration when it creates the actor and supplies secrets. An existing actor keeps its original configuration.

`invoke` and `invokeJson` return `{ value, metadata }`. `trigger(input)` and
`schedule(at, input)` (and `triggerValue` / `scheduleValue` for schema values)
resolve to an `Invocation` handle once the target accepted the invocation; its
`id` identifies the invocation, and `status()`, `awaitResult()` and `cancel()`
observe or withdraw it. `invocation(id)` (and `invocationValue(id)` for schema
values) rebuilds the handle of the method from a stored ID without a remote
call. Client creation and invocation failures are
reported as structured `RemoteCallError` values; use `isRemoteCallError` to
inspect their `cause` without parsing messages.

## Choose Between Method-Only and Full Clients

`defineAgentClient({ methods })` creates a caller-defined static method-only client. Use it only with an existing durable actor, through `getById(agentId)`. It performs no discovery, creates no actors, and has no lifecycle mode or declaration-aware config validation.

`defineAgentClient({ name, id, methods, mode?, config? })` creates a caller-defined static full client. Use it when the caller owns the complete local definition and needs the lifecycle factories: `upsert`, `create`, and `getById` for a durable mode, only `upsert` for an ephemeral mode. It still performs no deployment discovery.

## Bind with a Method-Only Client

Use a method-only client when the ID of an existing durable actor is known.
`getById` takes the actor type from the type tag of the `AgentId`:

```typescript
import { AgentId, defineAgentClient, method } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';

const existingAgentId = AgentId.parse(savedAgentIdText);
const PingClient = defineAgentClient({
  methods: {
    ping: method({ input: {}, returns: z.string() }),
  },
});

const client = await PingClient.getById(existingAgentId);
const result = await client.ping();
```

A method-only client contains only `methods`; it cannot declare `name`,
`id`, `config`, or `mode`. It performs no discovery and uses durable result
semantics. An ID whose type tag names no deployed actor type, an ephemeral actor
type, or an unknown actor rejects with a `not-found` `RemoteCallError`.
`AgentId.parse` checks only the text form and throws a `TypeError` for text that
is not a UUID.

## Address Actors with Caller-Owned Schemas

A fully defined client is the caller-defined static option when the target name,
constructor shape, and methods are known locally but the target implementation
is not imported. Its factories accept constructor values described by any
supported Standard Schema library:

```typescript
import { z } from 'zod';
import { defineAgentClient, method } from '@golemcloud/golem-ts-sdk';

const CounterClient = defineAgentClient({
  name: 'CounterAgent',
  id: { name: z.string() },
  methods: {
    echo: method({ input: { message: z.string() }, returns: z.string() }),
  },
});

const counter = await CounterClient.client.upsert({ name: 'main' });
const first = await counter.echo({ message: 'from Zod' });

const agentId = await counter.agentId();
const same = await CounterClient.client.getById(agentId);
const second = await same.echo({ message: 'by ID' });
```

The factories validate and pack constructor fields through the caller's
schema library before opening RPC. `getById` connects only to an actor of the
declared actor type; an unknown ID, or the ID of an actor of another type,
rejects with a `not-found` `RemoteCallError`. For infrastructure that already
owns a Golem `SchemaValue` for the constructor, use the reflected factory's
`upsertValue(value)` or `createValue(value, options)`; record fields must be in
the target constructor's declared order. When runtime metadata is available,
pack JSON with `agentType.constructorInput.packJson(json)`.

## Bind a Concrete Actor ID

After an actor exists, resolve the schema registered for the actor type of its
ID and bind it:

```typescript
import { AgentId, getAgentTypeByAgentId } from '@golemcloud/golem-ts-sdk';

async function bindExisting(agentId: AgentId) {
  const reflected = await getAgentTypeByAgentId(agentId);
  if (!reflected || reflected.mode !== 'durable') {
    throw new Error('No deployed durable agent type has the type tag of this ID');
  }
  return await reflected.client.getById(agentId);
}
```

`getAgentTypeByAgentId` reads the actor type from the type tag of the ID. It
does not check that the actor exists, and returns `undefined` when no deployed
actor type has that tag. `getById` never creates the actor: an unknown ID rejects
with a `not-found` `RemoteCallError`. `AgentId.parse(text)` is the strict local
operation when malformed ID text must be reported. Use
`DynamicAgentClient.getById(agentId)` only for lifecycle-free
infrastructure that already holds schema-native values and intentionally
invokes arbitrary method names without discovery.

## Actors Without a Key and Ephemeral Actors

Reflected durable types expose the same factories as definition clients:
`upsert`, `create`, and `getById`. Without `keyed`, `create` makes a new actor
without a key; only its ID reaches it again:

```typescript
const created = await counterType.client.create({ name: 'main' });
const createdId = await created.agentId();
const again = await counterType.client.getById(createdId);
```

For an ephemeral reflected type, only `upsert` and `upsertValue` are available;
`create` and `getById` reject with a `TypeError`, and the client's `agentId()`
throws one. Each invocation returns its allocated one-shot identity in metadata:

```typescript
const requestType = await getReflectedAgentType('RequestAgent');
if (!requestType || requestType.mode !== 'ephemeral') {
  throw new Error('RequestAgent must be ephemeral');
}

const request = await requestType.client.upsert({ route: 'summarize' });

const result = await request.method('run').invoke({ text: 'hello' });
console.log(result.metadata.agentId, result.metadata.invocationId.toString());
```

Do not treat an ephemeral client as having a reusable actor ID. A one-shot
ephemeral instance cannot accept another invocation or be resumed.

## Validation, Optional Values, and Wide Integers

Validation happens at several boundaries:

- `defineAgentClient` compiles the caller-owned schemas. A full client validates constructor values and declared config overrides before opening RPC; a method-only client cannot validate constructor or config declarations it does not own.
- Reflected `packJson`, `validateJson`, and calls apply the complete discovered schema, including restrictions and nested values, before opening RPC. For a function command, an omitted scalar option, positional with a declared default, or flag takes its declared default, and `command.inputSchema.toJsonSchema()` does not require it.
- The host authorizes the caller, resolves the actor by its key or ID within the environment, validates effective configuration, and checks the deployed input schema.
- Awaited typed and reflected calls verify unit/non-unit cardinality and decode the declared result. Catch `RemoteCallError` with `isRemoteCallError(error)` and handle `error.cause` as a tagged value; do not parse messages.

In Normal RPC and caller-defined static inputs, declare optional fields with the schema library, for example `z.string().optional()`, and omit them normally. Reflected JSON accepts either an omitted option record field or an explicit `null` as absent; re-encoding may include the field with `null`. Reflection JSON Schema omits that field from `required`:

```typescript
import { getReflectedAgentType } from '@golemcloud/golem-ts-sdk';

const type = await getReflectedAgentType('SearchAgent');
const search = type?.method('search');
if (!type || !search || type.mode !== 'durable') throw new Error('SearchAgent.search unavailable');

const checked = search.input.validateJson({ query: 'golem' });
if (!checked.success) throw new Error(JSON.stringify(checked.issues));
const client = await type.client.upsert({ tenant: 'docs' });
const result = await client.method('search').invoke({
  query: 'golem',
});
console.log(result.value);
```

Canonical JSON represents `s64` and `u64` as decimal strings. Duration is `{ nanoseconds: "..." }`, and quantity uses a decimal-string `mantissa`. Smaller integers remain numbers. The generated JSON Schema uses matching patterns and exact range metadata.

Capabilities, futures, and streams cannot be packed or unpacked as reflected JSON. Their reflection JSON Schema projection is unsatisfiable; use schema-native value APIs for those leaves.

## Cancellation, Streams, and Cleanup

Withdraw an awaited actor call with `AbortSignal`: an abort before the invocation starts withdraws it on a best-effort basis, and an abort after it starts sends it a cancel request, which its code may honour or ignore. Cancel a triggered or scheduled call with its handle: it withdraws an invocation that has not started, and sends a running one a cancel request:

```typescript
import { getReflectedAgentType, isRemoteCallError } from '@golemcloud/golem-ts-sdk';

const type = await getReflectedAgentType('CounterAgent');
if (!type || type.mode !== 'durable') throw new Error('CounterAgent unavailable');
const client = await type.client.upsert({ name: 'main' });
const add = client.method('add');
const abort = new AbortController();

try {
  const pending = add.invoke({ by: 1 }, abort.signal);
  // abort.abort(); // stops waiting; remote side effects may already have happened
  console.log((await pending).value);
} catch (error) {
  if (isRemoteCallError(error)) console.error(error.cause);
  else throw error;
}

const scheduled = await add.schedule({ seconds: 1n, nanoseconds: 0 }, { by: 2 });
const cancelled = await scheduled.cancel(); // true if withdrawn or requested; false once it finished
```

Schema-native streams and opaque capabilities cannot be packed as JSON. Use `invokeValue`, transfer an owned input stream once, consume returned streams to EOF or call `return()` when abandoning them, and do not reuse transferred handles. For reflected functions, `startJson`/`startValue` return independent `stdout`, `stderr`, `result`, `collect()`, and `cancel()` handles. `collect()` concurrently settles both outputs and the result, reporting a result failure before output failures; always consume or cancel a started operation.

## Discovery to a Fully Dynamic Actor

Keep the discovered method snapshot beside the dynamic client. The dynamic
client does not inherit validation merely because its values came from
discovery:

```typescript
import {
  DynamicAgentClient,
  getReflectedAgentType,
  isRemoteCallError,
} from '@golemcloud/golem-ts-sdk';

async function callDynamically() {
  const type = await getReflectedAgentType('SearchAgent');
  const method = type?.method('search');
  if (!type || type.mode !== 'durable' || !method) {
    throw new Error('SearchAgent.search is unavailable');
  }

  const input = method.input.packJson({ query: 'golem', cursor: null });
  const inputCheck = method.input.validateValue(input);
  if (!inputCheck.success) throw new Error(JSON.stringify(inputCheck.issues));

  try {
    const client = await type.client.upsert({ tenant: 'docs' });
    const id = await client.agentId();
    const dynamic = await DynamicAgentClient.getById(id);
    const result = await dynamic.method(method.name).invokeValue(input);
    if (!method.output || result.value === undefined) {
      throw new Error('search returned an unexpected unit result');
    }
    const outputCheck = method.output.validateValue(result.value);
    if (!outputCheck.success) throw new Error(JSON.stringify(outputCheck.issues));
    return method.output.unpackJson(result.value);
  } catch (error) {
    if (isRemoteCallError(error)) {
      console.error('dynamic search failed', error.cause);
    }
    throw error;
  }
}
```

This awaited example owns no stream or cancellation handle. If a packed input
or output contains owned streams, transfer each input once and consume or close
every returned stream according to the cleanup rules above.

## Choosing the Client Surface

| Situation | Use |
|---|---|
| Target definition and method known in source | `Target.client` |
| Type or method selected at runtime | `getReflectedAgentType` / `getAllAgentTypes` |
| Existing actor ID needs its current schema | `getAgentTypeByAgentId(agentId)`, then `client.getById(agentId)` |
| Existing actor ID plus a caller-owned method-only or full client | `clientDefinition.getById(agentId)` or `clientDefinition.client.getById(agentId)` |
| Lifecycle-free invocation with schema-native values | `DynamicAgentClient.getById(agentId)` |
