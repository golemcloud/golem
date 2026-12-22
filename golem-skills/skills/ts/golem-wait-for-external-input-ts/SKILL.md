---
name: golem-wait-for-external-input-ts
description: "Waiting for external input using Golem promises in a TypeScript Golem project. Use when the user asks about promises, waiting for external events, human-in-the-loop workflows, pausing an actor (agent) until an external signal, or suspending execution until data arrives from outside."
---

# Waiting for External Input with Golem Promises (TypeScript)

## Overview

A **Golem promise** lets an actor suspend its execution until an external event completes it. The actor creates a promise, passes the promise ID to an external system (another actor, a webhook, a UI, an HTTP API call), and then awaits the result. Creation does not suspend the actor. For durable actors awaiting a pending promise, suspension can occur after the suspension policy delay when all active work permits it. Suspension frees guest execution resources; persisted state and other resources remain.

## API

All functions are in `@golemcloud/golem-ts-sdk`:

| Function | Signature | Description |
|----------|-----------|-------------|
| `createPromise` | `() => Promise<PromiseId>` | Creates a new promise and returns its ID |
| `awaitPromise` | `(id: PromiseId) => Promise<Uint8Array>` | Awaits promise completion (non-blocking) |
| `completePromise` | `(id: PromiseId, data: Uint8Array) => Promise<boolean>` | Completes a promise with raw bytes |

## Imports

```typescript
import { createPromise, awaitPromise, completePromise } from '@golemcloud/golem-ts-sdk';
import type { PromiseId } from '@golemcloud/golem-ts-sdk';
```

## Usage Pattern

### 1. Create a Promise and Wait

```typescript
const promiseId = await createPromise();
// Pass promiseId to an external system...

// Awaiting can suspend the durable actor after the suspension policy delay
const resultBytes = await awaitPromise(promiseId);
const result = new TextDecoder().decode(resultBytes);
```

### 2. Complete a Promise from Another Actor

```typescript
const data = new TextEncoder().encode(JSON.stringify({ status: "approved" }));
await completePromise(promiseId, data);
```

### 3. Decode JSON from a Completed Promise

```typescript
const promiseId = await createPromise();
const bytes = await awaitPromise(promiseId);
const decision = JSON.parse(new TextDecoder().decode(bytes));
```

## PromiseId Structure

A `PromiseId` contains an `agentId`, a `fingerprint`, and an `oplogIdx`. The `fingerprint` is a UUID (`{ highBits, lowBits }`) that identifies the actor incarnation that created the promise: a deleted and re-created actor keeps its actor ID but gets a new fingerprint, so the promise IDs of the deleted incarnation do not complete the promises of the new one. To let an external system complete the promise via the Golem REST API, the actor must expose all three fields. Convert the actor ID and the fingerprint to their string forms with `uuidToString`:

```typescript
import { uuidToString } from 'golem:core/types@2.0.0';

const agentId = uuidToString(promiseId.agentId.uuid);
const fingerprint = uuidToString(promiseId.fingerprint);
const oplogIdx = promiseId.oplogIdx.toString();
```

The external caller then sends:

```
POST /v1/runtime/envs/{environment_id}/agents/{agent_id}/complete
Content-Type: application/json

{"oplogIdx": <oplog_idx>, "fingerprint": "<fingerprint_uuid>", "data": [<bytes>]}
```

All three body fields are required. The display form of a promise ID is `<agent-id>/<fingerprint>/<oplog-idx>`.

## Full Example: Human-in-the-Loop Approval

```typescript
import { z } from 'zod';
import { defineAgent, method, http, createPromise, awaitPromise } from '@golemcloud/golem-ts-sdk';

export const WorkflowAgent = defineAgent({
  name: 'WorkflowAgent',
  id: { name: z.string() },
  http: http.mount('/workflows/{name}'),
  methods: {
    startApproval: method({ input: {}, returns: z.string(), http: http.post('/approve') }),
  },
});

export const WorkflowAgentImpl = WorkflowAgent.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: {
    async startApproval() {
      // 1. Create a promise
      const promiseId = await createPromise();

      // 2. Pass promiseId.agentId, promiseId.fingerprint and promiseId.oplogIdx to an external system.
      // Creation does not suspend the actor; awaiting can suspend it after the policy delay.

      // 3. Wait for external completion
      const bytes = await awaitPromise(promiseId);
      const decision = JSON.parse(new TextDecoder().decode(bytes));

      return decision.status === 'approved'
        ? `Workflow ${this.name} approved ✅`
        : `Workflow ${this.name} rejected ❌`;
    },
  },
});
```

## Use Cases

- **Human-in-the-loop**: Pause a workflow until a human approves or rejects
- **Webhook callbacks**: Wait for an external HTTP callback to arrive
- **Inter-actor synchronization**: One actor creates a promise, another completes it
- **External event ingestion**: Suspend until an IoT sensor, payment gateway, or third-party API sends a signal
