---
name: golem-parallel-workers-ts
description: "Fan out work to multiple parallel actors (agents) and collect results in a TypeScript Golem project. Use when the user asks about parallel execution, fan-out/fan-in, spawning child actors for parallel work, forking, or aggregating results from multiple actors."
---

# Parallel Workers — Fan-Out / Fan-In (TypeScript)

## Overview

Golem actors admit overlapping invocations by default. Invocations share state and interleave at waits, without CPU-thread parallelism. Distribute CPU work across **multiple actor instances** for independently scheduled execution. Set `serial: true` on `defineAgent` when all calls must wait for exclusive access. This skill covers two approaches:

1. **Child actors via `await AgentDef.client.create(id)`** — create separate actor instances, dispatch work, and collect results
2. **`fork()`** — clone the current actor at the current execution point for lightweight parallel execution

## Approach 1: Child Actor Fan-Out

Spawn child actors, call them concurrently with `Promise.all`, and aggregate results.

### Basic Pattern

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

export const Worker = defineAgent({
    name: 'Worker',
    id: { id: z.number() },
    methods: {
        process: method({ input: { data: z.string() }, returns: z.string() }),
    },
});

export const WorkerImpl = Worker.implement({
    init: ({ id }) => ({ id: id.id }),
    methods: {
        process({ data }) {
            return `processed-${data}`;
        },
    },
});

export const Coordinator = defineAgent({
    name: 'Coordinator',
    id: { name: z.string() },
    methods: {
        fanOut: method({ input: { items: z.array(z.string()) }, returns: z.array(z.string()) }),
    },
});

export const CoordinatorImpl = Coordinator.implement({
    init: () => ({}),
    methods: {
        async fanOut({ items }) {
            // Create a new actor without a key for each child, even across coordinators.
            const promises = items.map(async (item, i) =>
                (await Worker.client.create({ id: i })).process({ data: item }),
            );
            // Wait for all children to finish.
            return await Promise.all(promises);
        },
    },
});
```

### Chunked Fan-Out

When spawning many children, batch them to limit concurrency:

```typescript
async fanOutChunked({ items }) {
    const chunks = arrayChunks(items, 5); // Process 5 at a time
    const results: string[] = [];

    for (const chunk of chunks) {
        const promises = chunk.map(async (item, i) =>
            (await Worker.client.create({ id: i })).process({ data: item }),
        );
        results.push(...await Promise.all(promises));
    }
    return results;
}

function arrayChunks<T>(arr: T[], size: number): T[][] {
    const chunks: T[][] = [];
    for (let i = 0; i < arr.length; i += size) {
        chunks.push(arr.slice(i, i + size));
    }
    return chunks;
}
```

### Fire-and-Forget with Promise Collection

For long-running work, trigger children with `.trigger()` and collect results via
Golem promises. A `PromiseId` is a nested record that holds bigints (the actor ID, the fingerprint
of the actor incarnation that created it, and the oplog index), so ship it across the
actor boundary as a bigint-aware JSON string:

```typescript
import { z } from 'zod';
import {
    defineAgent, method,
    createPromise, awaitPromise, completePromise, PromiseId,
} from '@golemcloud/golem-ts-sdk';

export function encodePromiseId(id: PromiseId): string {
    return JSON.stringify(id, (_k, v) => (typeof v === 'bigint' ? { '#bigint': v.toString() } : v));
}
export function decodePromiseId(text: string): PromiseId {
    return JSON.parse(text, (_k, v) =>
        v && typeof v === 'object' && '#bigint' in v ? BigInt(v['#bigint']) : v,
    ) as PromiseId;
}

export const RegionWorker = defineAgent({
    name: 'RegionWorker',
    id: { region: z.string() },
    methods: {
        runReport: method({ input: { promiseId: z.string() }, returns: z.void() }),
    },
});

export const RegionWorkerImpl = RegionWorker.implement({
    init: ({ id }) => ({ region: id.region }),
    methods: {
        async runReport({ promiseId }) {
            const report = `Report for ${this.region}: OK`;
            await completePromise(decodePromiseId(promiseId), new TextEncoder().encode(report));
        },
    },
});

// Inside a coordinator method handler:
async dispatchAndCollect({ regions }) {
    // Create one promise per child.
    const promiseIds = await Promise.all(regions.map(() => createPromise()));

    // Fire-and-forget: trigger each child with its (encoded) promise ID.
    await Promise.all(
        regions.map(async (region, i) => {
            const worker = await RegionWorker.client.create({ region });
            await worker.runReport.trigger({ promiseId: encodePromiseId(promiseIds[i]) });
        }),
    );

    // Collect all results (the actor suspends until each promise completes).
    return await Promise.all(
        promiseIds.map(async (pid) => new TextDecoder().decode(await awaitPromise(pid))),
    );
}
```

`.trigger()` resolves to an `Invocation` handle once the child accepted the
invocation. When the coordinator only needs each child's return value, it can
keep the handles instead of promises and `await Promise.all(handles.map((h) =>
h.awaitResult()))`. To collect in a later invocation, store `h.id.toString()`
and rebuild the handle with `Invocation.get(InvocationId.parse(text),
RegionWorker.methods.runReport)`. Dropping a handle does not stop the child.

### Error Handling

Use `Promise.allSettled` to handle partial failures:

```typescript
async fanOutWithErrors({ items }) {
    const promises = items.map(async (item, i) =>
        (await Worker.client.create({ id: i })).process({ data: item }),
    );
    const settled = await Promise.allSettled(promises);

    const successes: string[] = [];
    const failures: string[] = [];

    settled.forEach((result, i) => {
        if (result.status === 'fulfilled') {
            successes.push(result.value);
        } else {
            failures.push(`Item ${items[i]} failed: ${result.reason}`);
        }
    });

    return { successes, failures };
}
```

## Approach 2: `fork()`

`fork()` clones the current actor at the current execution point, creating a new actor instance with the same state, a new actor ID, and no key. Both sides receive the forked actor's ID in `result.val.forkedAgentId`. Only a durable actor can fork, and the forked actor is durable too. Use Golem promises to synchronize between the original and forked actors.

### Basic Fork Pattern

```typescript
import { z } from 'zod';
import {
    defineAgent, method,
    fork, createPromise, awaitPromise, completePromise,
} from '@golemcloud/golem-ts-sdk';

export const ForkAgent = defineAgent({
    name: 'ForkAgent',
    id: { name: z.string() },
    methods: {
        parallelCompute: method({ input: {}, returns: z.string() }),
    },
});

export const ForkAgentImpl = ForkAgent.implement({
    init: () => ({}),
    methods: {
        async parallelCompute() {
            const promiseId = await createPromise();

            const result = await fork();
            switch (result.tag) {
                case 'original': {
                    // Wait for the forked actor to complete the promise.
                    const bytes = await awaitPromise(promiseId);
                    const forkedResult = new TextDecoder().decode(bytes);
                    return `Combined: original + ${forkedResult}`;
                }
                case 'forked': {
                    // Do work in the forked copy.
                    const computed = 'forked-result';
                    await completePromise(promiseId, new TextEncoder().encode(computed));
                    return 'forked done'; // This return is only seen by the forked actor.
                }
            }
        },
    },
});
```

### Multi-Fork Fan-Out

Fork multiple times for N-way parallelism:

```typescript
async multiFork({ n }) {
    const promiseIds = await Promise.all(Array.from({ length: n }, () => createPromise()));

    for (let i = 0; i < n; i++) {
        const result = await fork();
        if (result.tag === 'forked') {
            // Each forked actor does its slice of work.
            const output = `result-from-fork-${i}`;
            await completePromise(promiseIds[i], new TextEncoder().encode(output));
            return []; // Forked actor exits here.
        }
    }

    // Original actor collects all results.
    return await Promise.all(
        promiseIds.map(async (pid) => new TextDecoder().decode(await awaitPromise(pid))),
    );
}
```

`.trigger()` resolves to an `Invocation` handle once the child accepted the
invocation. When the coordinator only needs each child's return value, it can
keep the handles instead of promises and `await Promise.all(handles.map((h) =>
h.awaitResult()))`. To collect in a later invocation, store `h.id.toString()`
and rebuild the handle with `Invocation.get(InvocationId.parse(text),
RegionWorker.methods.runReport)`. Dropping a handle does not stop the child.

## When to Use Which Approach

| Criteria | Child Actors | `fork()` |
|----------|-------------|----------|
| Work is **independent** and stateless | ✅ Best fit | Works but overkill |
| Need to **share current state** with workers | ❌ Must pass via args | ✅ Forked copy inherits state |
| Need a **caller-selected key** | ✅ Use `client.upsert(id)` with a coordinator/job namespace | New actor ID and no key; durable and addressable with `client.getById(result.val.forkedAgentId)` |
| Number of parallel tasks is **dynamic** | ✅ Spawn as many as needed | ✅ Fork in a loop |
| Need **simple error isolation** | ✅ Child failure doesn't crash parent | ⚠️ Forked actor shares oplog lineage |

## Key Points

- **No threads**: Golem is single-threaded per actor — parallelism is achieved by distributing across actor instances
- **Durability**: All RPC calls, promises, and fork operations are durably recorded — work survives crashes
- **Call cycles**: Two actors awaiting each other get a `reentrant-call` RPC error for the call back — use `.trigger()` for it
- **Identity**: These examples create new durable actors without a key with `create(...)`. Retain `await client.agentId()` to address one later with `getById`. If using `upsert(id)` instead, namespace the id records by coordinator and job to avoid sharing children unintentionally.
- **Cleanup**: Durable children and forks persist after the coordinator finishes. Delete only instances the coordinator owns and no caller still needs; never delete shared workers merely because one job finished.
