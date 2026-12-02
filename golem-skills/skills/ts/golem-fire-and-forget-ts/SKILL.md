---
name: golem-fire-and-forget-ts
description: "Triggering an actor (agent) invocation without waiting for the result in a TypeScript Golem project. Use when the user asks about fire-and-forget calls, async triggers, or enqueuing actor work."
---

# Fire-and-Forget Actor Invocation (TypeScript)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target actor and
continues without waiting for the result. The call resolves once the target has
durably accepted the invocation, and the target actor processes it
asynchronously.

## Usage

Every method on a definition RPC client has a `.trigger()` variant. It takes
the same input record as the awaited call and returns
`Promise<Invocation<T>>`, where `T` is the method's result type:

```typescript
import { CounterAgent } from './counter-agent.js';

const counter = await CounterAgent.client.upsert({ name: 'my-counter' });

// Resolves once the target accepted the invocation, not when it finished
await counter.increment.trigger();          // input: {}

// With arguments
const processor = await DataProcessor.client.upsert({ name: 'pipeline-1' });
await processor.processBatch.trigger({ batch: batchData });
```

Await the returned promise: a rejection means the invocation was not accepted.
Dropping the handle only detaches; the invocation keeps running.

For an actor in another component, the generated guest client exposes the same
`.trigger()` method, but its constructor uses flattened id parameters:

```typescript
import { CounterAgent } from 'counter-agent-guest-client';

const counter = await CounterAgent.upsert('my-counter');
await counter.increment.trigger();
```

See the `golem-call-another-agent-ts` skill for the required `golem.yaml` and
`tsconfig.json` setup. Use the definition's `.client` for same-component calls.

## The Invocation Handle

Keep the handle when you need the outcome later:

```typescript
import { Invocation, InvocationId } from '@golemcloud/golem-ts-sdk';

const invocation = await counter.increment.trigger();
const stored = invocation.id.toString(); // `<agent-id>.<uuid>`; keep it in actor state

const status = await invocation.status(); // 'pending', 'running', 'completed', ...
const count = await invocation.awaitResult();

// In a later invocation of this actor, rebuild the handle from the ID (no remote call):
const again = Invocation.get(InvocationId.parse(stored), CounterAgent.methods.increment);
```

- `awaitResult({ signal })` waits without starting or resubmitting the invocation. Aborting `signal` only stops waiting. It rejects with a `cancelled` `RemoteCallError` when the invocation was cancelled.
- `cancel()` resolves to `true` when it withdrew an invocation that had not started, or recorded a cancel request for a running one, which its code observes; `false` when it already finished or was already withdrawn.
- The ID only locates the invocation. Only the actor that triggered it, or a caller with management permission, can read its status, await it or cancel it.
- `.trigger()` never sends a scope card, and it rejects methods with streams.

## When to Use

- **Breaking RPC cycles**: If actor A calls actor B and B needs to call back to A, use `.trigger()` for the callback; an awaited callback fails with `reentrant-call`
- **Background work**: Enqueue work on another actor without blocking the current actor
- **Fan-out**: Trigger work on many actors in parallel without waiting for all results
- **Event-driven patterns**: Notify other actors about events without coupling to their processing time

## Example: Calling Back the Caller

```typescript
import { AgentA } from './agent-a.js';
import { AgentB } from './agent-b.js';

// In AgentA — calls AgentB and waits
const b = await AgentB.client.upsert({ name: 'b1' });
const result = await b.doWork({ data }); // OK: awaited call

// In AgentB — notifies AgentA without waiting for its result (an awaited call here fails with reentrant-call)
const a = await AgentA.client.upsert({ name: 'a1' });
await a.onWorkDone.trigger({ result }); // OK: waits only for acceptance
```

The direction matters. If A *triggers* B instead, an awaited call from B back to a serial A is refused with `reentrant-call`, even after A's invocation finished: trigger or schedule that call too.

## CLI Equivalent

From the command line, use `--trigger` (or `-t`) to enqueue an invocation without
waiting:

```shell
golem actor invoke --trigger 'CounterAgent("my-counter")' increment
```
