---
name: golem-fire-and-forget-ts
description: "Triggering an actor (agent) invocation without waiting for the result in a TypeScript Golem project. Use when the user asks about fire-and-forget calls, async triggers, or enqueuing actor work."
---

# Fire-and-Forget Actor Invocation (TypeScript)

## Overview

A **fire-and-forget** call enqueues a method invocation on the target actor and
returns immediately without waiting for the result. The target actor processes
the invocation asynchronously.

## Usage

Every method on a definition RPC client has a `.trigger()` variant. It takes
the same input record as the awaited call but returns `void` immediately:

```typescript
import { CounterAgent } from './counter-agent.js';

const counter = CounterAgent.client.get({ name: 'my-counter' });

// Fire-and-forget — returns immediately
counter.increment.trigger();          // input: {}

// With arguments
const processor = DataProcessor.client.get({ name: 'pipeline-1' });
processor.processBatch.trigger({ batch: batchData });
```

For an actor in another component, the generated guest client exposes the same
`.trigger()` method, but its constructor uses flattened id parameters:

```typescript
import { CounterAgent } from 'counter-agent-guest-client';

CounterAgent.get('my-counter').increment.trigger();
```

See the `golem-call-another-agent-ts` skill for the required `golem.yaml` and
`tsconfig.json` setup. Use the definition's `.client` for same-component calls.

## When to Use

- **Breaking RPC cycles**: If actor A calls actor B and B needs to call back to A, use `.trigger()` for the callback to avoid deadlocks
- **Background work**: Enqueue work on another actor without blocking the current actor
- **Fan-out**: Trigger work on many actors in parallel without waiting for all results
- **Event-driven patterns**: Notify other actors about events without coupling to their processing time

## Example: Breaking a Deadlock

```typescript
import { AgentA } from './agent-a.js';
import { AgentB } from './agent-b.js';

// In AgentA — calls AgentB and waits
const b = AgentB.client.get({ name: 'b1' });
const result = await b.doWork({ data }); // OK: awaited call

// In AgentB — notifies AgentA without waiting (would deadlock if awaited)
const a = AgentA.client.get({ name: 'a1' });
a.onWorkDone.trigger({ result }); // OK: fire-and-forget
```

## CLI Equivalent

From the command line, use `--trigger` (or `-t`) to enqueue an invocation without
waiting:

```shell
golem actor invoke --trigger 'CounterAgent("my-counter")' increment
```
