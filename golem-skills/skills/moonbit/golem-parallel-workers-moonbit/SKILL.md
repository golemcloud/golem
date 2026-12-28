---
name: golem-parallel-workers-moonbit
description: "Fan out work to multiple parallel actors (agents) and collect results in a MoonBit Golem project. Use when the user asks about parallel execution, fan-out/fan-in, spawning child actors for parallel work, forking, or aggregating results from multiple actors."
---

# Parallel Workers — Fan-Out / Fan-In (MoonBit)

## Overview

MoonBit actors admit **overlapping invocations by default**. Methods share state and can interleave across waits. Use `#derive.agent(serial)` for sequential admission or `@actors.Mutex` to protect shared state across waits. Cooperative overlap does not provide CPU-thread parallelism. Distribute independent CPU work across **multiple actor instances**. This skill covers two approaches:

1. **Child actors via `AgentClient::scoped_upsert`** — spawn separate actor instances, dispatch work, and collect results
2. **`@api.fork()`** — clone the current actor at the current execution point for lightweight parallel execution

## Approach 1: Child Actor Fan-Out

Spawn child actors, dispatch work via fire-and-forget triggers, and collect results via Golem promises.

Import `"moonbitlang/core/encoding/utf8" @utf8` in `moon.pkg`.
Raw `@types.PromiseId` has no `IntoWire` implementation. Transport its primitive
fields (actor ID, fingerprint and oplog index) across RPC, then
reconstruct the host record in the worker. The fingerprint identifies the actor
incarnation that created the promise, so carry it unchanged.

### Basic Pattern with Promises

```moonbit
#derive.agent
struct Coordinator {
  batch_name : String
}

fn Coordinator::new(batch_name : String) -> Coordinator { { batch_name } }

/// Fan out work to child actors and collect results
pub async fn Coordinator::fan_out(self : Self, items : Array[String]) -> Array[String] {
  // Create one promise per child
  let promise_ids : Array[@types.PromiseId] = []
  for _ in items {
    promise_ids.push(@api.create_promise())
  }

  // Fire-and-forget: trigger each child with its promise ID. `trigger_` returns
  // once the child accepted the invocation; dropping the handle only detaches.
  for i, item in items {
    WorkerClient::scoped_upsert(i.to_uint64(), async fn(child) {
      let pid = promise_ids[i]
      let uuid = pid.agent_id.uuid
      child.trigger_process(
        item,
        uuid.high_bits,
        uuid.low_bits,
        pid.fingerprint.high_bits,
        pid.fingerprint.low_bits,
        pid.oplog_idx,
      ).drop()
    })
  }

  // Collect all results (actor suspends on each until completed)
  let results : Array[String] = []
  for pid in promise_ids {
    let bytes = @api.await_promise(pid)
    results.push(@utf8.decode_lossy(bytes[:]))
  }
  results
}
```

```moonbit
#derive.agent
struct Worker {
  id : UInt64
}

fn Worker::new(id : UInt64) -> Worker { { id, } }

/// Process data and complete the promise with the result
pub async fn Worker::process(
  self : Self,
  data : String,
  agent_high : UInt64,
  agent_low : UInt64,
  fingerprint_high : UInt64,
  fingerprint_low : UInt64,
  oplog_idx : UInt64,
) -> Unit {
  let promise_id = @types.PromiseId::{
    agent_id: { uuid: { high_bits: agent_high, low_bits: agent_low } },
    fingerprint: { high_bits: fingerprint_high, low_bits: fingerprint_low },
    oplog_idx,
  }
  let result = "processed-\{data}"
  let payload = @utf8.encode(result[:])
  let _ = @api.complete_promise(promise_id, payload)
}
```

### Chunked Fan-Out

Batch children to limit concurrency:

```moonbit
pub async fn Coordinator::fan_out_chunked(
  self : Self,
  items : Array[String],
) -> Array[String] {
  let results : Array[String] = []
  let chunk_size = 5
  let mut offset = 0

  while offset < items.length() {
    let end = (offset + chunk_size).min(items.length())
    let promise_ids : Array[@types.PromiseId] = []
    for i = offset; i < end; i = i + 1 {
      let pid = @api.create_promise()
      promise_ids.push(pid)
      WorkerClient::scoped_upsert(i.to_uint64(), async fn(child) {
        let uuid = pid.agent_id.uuid
        child.trigger_process(
          items[i],
          uuid.high_bits,
          uuid.low_bits,
          pid.fingerprint.high_bits,
          pid.fingerprint.low_bits,
          pid.oplog_idx,
        ).drop()
      })
    }
    for pid in promise_ids {
      let bytes = @api.await_promise(pid)
      results.push(@utf8.decode_lossy(bytes[:]))
    }
    offset = end
  }
  results
}
```

## Approach 2: `@api.fork()`

`@api.fork()` clones the current actor at the current execution point, creating a new actor instance with the same state, a new actor ID and no key. Only a durable actor can fork, and the forked actor is durable too. Use Golem promises to synchronize between the original and forked actors.

### Basic Fork Pattern

```moonbit
#derive.agent
struct ForkAgent {
  mut result : String
}

fn ForkAgent::new() -> ForkAgent { { result: "" } }

/// Fork the actor and collect result via a promise
pub async fn ForkAgent::parallel_compute(self : Self) -> String {
  let promise_id = @api.create_promise()

  match @api.fork() {
    Original(_details) => {
      // Wait for the forked actor to complete the promise
      let bytes = @api.await_promise(promise_id)
      let forked_result = @utf8.decode_lossy(bytes[:])
      "Combined: original + \{forked_result}"
    }
    Forked(_details) => {
      // Do work in the forked copy
      let computed = "forked-result"
      let payload = @utf8.encode(computed[:])
      let _ = @api.complete_promise(promise_id, payload)
      "forked done" // Only seen by the forked actor
    }
  }
}
```

### Multi-Fork Fan-Out

Fork multiple times for N-way parallelism:

```moonbit
pub async fn ForkAgent::multi_fork(self : Self, n : UInt64) -> Array[String] {
  let promise_ids : Array[@types.PromiseId] = []
  for i = 0UL; i < n; i = i + 1UL {
    promise_ids.push(@api.create_promise())
  }

  for i = 0; i < promise_ids.length(); i = i + 1 {
    match @api.fork() {
      Original(_) => {
        () // Continue to next fork
      }
      Forked(_) => {
        // Each forked actor does its slice of work
        let output = "result-from-fork-\{i}"
        let payload = @utf8.encode(output[:])
        let _ = @api.complete_promise(promise_ids[i], payload)
        return [] // Forked actor exits here
      }
    }
  }

  // Original actor collects all results
  let results : Array[String] = []
  for pid in promise_ids {
    let bytes = @api.await_promise(pid)
    results.push(@utf8.decode_lossy(bytes[:]))
  }
  results
}
```

## When to Use Which Approach

| Criteria | Child Actors | `@api.fork()` |
|----------|-------------|---------------|
| Work is **independent** and stateless | ✅ Best fit | Works but overkill |
| Need to **share current state** with workers | ❌ Must pass via args | ✅ Forked copy inherits state |
| Workers need **persistent identity** | ✅ Each has own ID | ❌ Each forked actor gets a new actor ID and no key |
| Number of parallel tasks is **dynamic** | ✅ Spawn as many as needed | ✅ Fork in a loop |
| Need **simple error isolation** | ✅ Child failure doesn't crash parent | ⚠️ Forked actor shares oplog lineage |

## Key Points

- **No threads**: Golem is single-threaded per actor — parallelism is achieved by distributing across actor instances
- **Durability**: All RPC calls, promises, and fork operations are durably recorded — work survives crashes
- **Call cycles**: Two actors awaiting each other get a `reentrant-call` RPC error for the call back — use `trigger_` for it
- **Cleanup**: Child actors persist after the coordinator finishes; delete them explicitly if they hold unwanted state
- **Scoped clients**: Always prefer `AgentClient::scoped_upsert` over manual `upsert`/`drop` for client lifecycle management
- **Aggregation**: Collect results by iterating over promise IDs and calling `@api.await_promise` for each
