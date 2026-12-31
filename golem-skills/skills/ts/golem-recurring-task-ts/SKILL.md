---
name: golem-recurring-task-ts
description: "Implementing a recurring (cron-like) task in a TypeScript Golem actor (agent) by self-scheduling future invocations. Use when the user asks about periodic tasks, recurring jobs, cron-like scheduling, polling loops, heartbeats, or self-scheduling actors."
---

# Recurring Tasks via Self-Scheduling (TypeScript)

## Overview

A Golem actor can act as its own scheduler by scheduling one of its own methods to run again at the end of each invocation. This creates a durable, crash-resilient recurring task — if the actor restarts, the scheduled invocation is still pending and will fire at the designated time.

Because a method handler's `this` is bound to the actor's **state** (not to its other methods), factor the self-scheduling logic into a small module-level helper that binds a client to the current actor with `client.bindSelf()` and calls `.schedule()`. `bindSelf` reaches the same actor whether or not it has a key; `client.upsert(id)` would reach the keyed actor of `id`, which is another actor when the current one was created without a key.

## Basic Pattern

The actor schedules its own `poll` method to run again after a delay.
Call `start` only once per actor identity in the basic and backoff variants;
each call enqueues another independent recurring chain:

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

export const PollerAgent = defineAgent({
    name: 'PollerAgent',
    serial: true,
    id: { name: z.string() },
    methods: {
        start: method({ input: {}, returns: z.void() }),
        poll: method({ input: {}, returns: z.void() }),
    },
});

// Self-scheduling helper: enqueue this actor's own `poll` to run after a delay.
async function scheduleNext(delaySecs: bigint): Promise<void> {
    const nowSecs = BigInt(Math.floor(Date.now() / 1000));
    await (await PollerAgent.client.bindSelf()).poll.schedule({ seconds: nowSecs + delaySecs, nanoseconds: 0 });
}

export const PollerAgentImpl = PollerAgent.implement({
    init: ({ id }) => ({ name: id.name }),
    methods: {
        async start() {
            // Kick off the loop by enqueueing the first poll.
            await scheduleNext(0n);
        },
        async poll() {
            // 1. Do the recurring work.
            doWork();
            // 2. Schedule the next run (60 seconds from now).
            await scheduleNext(60n);
        },
    },
});
```

## Exponential Backoff

Increase the delay on repeated failures, reset on success. Keep the counters in the actor's state:

```typescript
export const PollerAgentImpl = PollerAgent.implement({
    init: ({ id }) => ({
        name: id.name,
        consecutiveFailures: 0,
        baseIntervalSecs: 60n,
        maxIntervalSecs: 3600n,
    }),
    methods: {
        async start() {
            await scheduleNext(0n);
        },
        async poll() {
            const success = tryWork();

            let delay: bigint;
            if (success) {
                this.consecutiveFailures = 0;
                delay = this.baseIntervalSecs;
            } else {
                this.consecutiveFailures++;
                const exp = Math.min(this.consecutiveFailures, 6);
                delay = this.baseIntervalSecs * BigInt(2 ** exp);
                if (delay > this.maxIntervalSecs) delay = this.maxIntervalSecs;
            }

            await scheduleNext(delay);
        },
    },
});
```

## Cancellation

For a restartable loop, include a generation in every scheduled tick. `cancel`
stops work logically; a pending tick still arrives but exits without doing work.
Repeated `start` calls while running are no-ops. After cancellation, `start`
advances the generation so an old tick cannot create a second chain.

This complete variant replaces the basic definition and implementation. It stores
only logical state, which the typed snapshot schema can restore:

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

const PollerState = z.object({
    name: z.string(), running: z.boolean(), generation: z.number(),
});

export const PollerAgent = defineAgent({
    name: 'PollerAgent',
    serial: true,
    id: { name: z.string() },
    snapshotting: { state: PollerState, policy: { everyNInvocations: 10 } },
    methods: {
        start: method({ input: {}, returns: z.void() }),
        poll: method({ input: { generation: z.number() }, returns: z.void() }),
        cancel: method({ input: {}, returns: z.void() }),
    },
});

async function scheduleNext(generation: number, delaySecs: bigint): Promise<void> {
    const nowSecs = BigInt(Math.floor(Date.now() / 1000));
    await (await PollerAgent.client.bindSelf()).poll.schedule({
        seconds: nowSecs + delaySecs, nanoseconds: 0,
    }, { generation });
}

export const PollerAgentImpl = PollerAgent.implement<z.infer<typeof PollerState>>({
    init: ({ id }) => ({
        name: id.name,
        running: false,
        generation: 0,
    }),
    methods: {
        async start() {
            if (this.running) return;
            this.running = true;
            this.generation++;
            await scheduleNext(this.generation, 0n);
        },
        async poll({ generation }) {
            if (!this.running || this.generation !== generation) return;
            console.log('Polling', this.name); // Replace with recurring work.
            await scheduleNext(generation, 60n);
        },
        cancel() {
            this.running = false;
            this.generation++;
        },
    },
});
```

Restore the running flag and generation together. Do not reset the generation or
enqueue a replacement during restoration: an existing scheduled tick may still arrive.

To also withdraw the pending tick, keep the handle that `.schedule()` resolves
to: store `invocation.id.toString()` in state (a string, so the snapshot schema
can hold it as `z.string().optional()`), and in `cancel` rebuild the handle with
`Invocation.get(InvocationId.parse(stored), PollerAgent.methods.poll)` and
`await` its `.cancel()`. It resolves to `true` when it withdrew the tick and
`false` when the tick already finished; for a running invocation it records a
cancel request, which the tick's code observes. Keep the generation check as well: a tick whose ID was
not stored, for example one scheduled from the CLI, still exits without doing
work. The logical variant above needs no stored ID or custom snapshot hooks.

### Cancellation from the CLI

For the basic no-input `poll` contract, schedule from the CLI with an explicit
idempotency key, then cancel the pending invocation by key:

```shell
# Schedule with a known idempotency key
golem actor invoke --trigger --schedule-at 2026-03-15T10:30:00Z -i 'poll-next' 'PollerAgent("my-poller")' poll

# Cancel the pending invocation
golem invocation cancel --actor 'PollerAgent("my-poller")' --idempotency-key 'poll-next'
```

## Common Use Cases

### Periodic Polling

Check an external API or queue for new work at regular intervals:

```typescript
async poll() {
    const items = fetchPendingItems();
    for (const item of items) {
        process(item);
    }
    await scheduleNext(60n);
}
```

### Periodic Cleanup

Replace the basic pattern's `poll` handler with cleanup work (and initialize
`entries` in state):

```typescript
async poll() {
    this.entries = this.entries.filter((e) => !e.isExpired());
    await scheduleNext(3600n); // run hourly
}
```

### Heartbeat / Keep-Alive

Replace the basic pattern's `poll` handler with heartbeat work (and initialize
`serviceUrl` in state):

```typescript
async poll() {
    sendHeartbeat(this.serviceUrl);
    await scheduleNext(30n); // every 30s
}
```

## Helper for Scheduling Self

Keep the scheduling logic in one module-level helper so every method stays clean. `PollerAgent.client` is the typed RPC factory for this same actor type; its `bindSelf()` targets this instance:

```typescript
async function scheduleNext(delaySecs: bigint): Promise<void> {
    const nowSecs = BigInt(Math.floor(Date.now() / 1000));
    await (await PollerAgent.client.bindSelf()).poll.schedule({ seconds: nowSecs + delaySecs, nanoseconds: 0 });
}
```

## Key Points

- The actor is durable — if it crashes, the pending scheduled invocation still fires and the actor recovers
- Use schedule, not `.trigger()`, for a self-loop, even to run the next step at once: a trigger chain stays in the call tree of the call that started it, so a serial actor above the loop refuses an awaited call from any step with `reentrant-call`, while a scheduled invocation starts a new call tree
- Invocations overlap by default. These pollers set `serial: true` so a second `poll` waits while the first runs.
- Each `.schedule()` call resolves once the target accepted the invocation; it does not wait for the tick to run. Await it, so a failed enqueue fails the current invocation instead of silently ending the chain
- Use a state flag or generation counter to stop the loop gracefully
- Keep the scheduled method idempotent — it may be retried on recovery

## Recovery & Oplog Growth

Each scheduled tick (heartbeat, poll, cleanup) appends entries to the actor's oplog. For long-running or high-frequency recurring tasks, the oplog grows unboundedly, and recovery on crash will replay the full history — which becomes slow over time.

**You cannot opt out of oplog writes for a durable actor.** Enable snapshot-based recovery with a schema for every ordinary state field and a policy, as in the cancellation variant above. For the basic pattern, use `snapshotting: { state: z.object({ name: z.string() }), policy: { everyNInvocations: 10 } }`. A policy without a state schema requires custom `snapshot: { save, load }` hooks, even for JSON state. See [`golem-custom-snapshot-ts`](../golem-custom-snapshot-ts/SKILL.md).
