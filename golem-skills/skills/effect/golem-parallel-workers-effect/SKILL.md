---
name: golem-parallel-workers-effect
description: "Fans out work to multiple durable actors (agents) and collects results with Effect structured concurrency. Use for parallel execution, fan-out/fan-in, bounded concurrency, child fibers, actor forks, or aggregating remote actor results in an @golemcloud/effect-golem project."
---

# Parallel Workers with Effect

Golem admits overlapping invocations to one durable actor by default. They share state and interleave at waits, without CPU-thread parallelism. For independently scheduled CPU work, send
the work to distinct actor instances and compose their typed remote-call Effects with Effect v4
structured-concurrency operators. Do not translate `Promise.all`, floating promises, or `async`
handlers from the Promise-based TypeScript SDK.

Use the mechanisms according to their semantics:

| Mechanism                         | Purpose                                                             |
| --------------------------------- | ------------------------------------------------------------------- |
| `Effect.all`                      | Run remote-call Effects concurrently and collect ordered results    |
| `Effect.forkChild` / `Fiber.join` | Manage individual child fibers within the current invocation        |
| `remote.method.trigger(input)`    | Submit durable background work; the handle can collect the result later |
| `Agents.fork`                     | Clone the current Golem actor and its state into a new actor without a key |

## Fan Out to Durable Child Actors

Define each worker as a normal durable actor. Constructor parameters form its key, so `upsert` with
different `id` values addresses different worker instances.

```typescript
import { Effect, Schema } from "effect";
import { defineAgent, method } from "@golemcloud/effect-golem";

const Numbers = Schema.Array(Schema.Number);

export const Worker = defineAgent({
  name: "Worker",
  mode: "durable",
  id: {
    id: Schema.Number,
  },
  methods: {
    compute: method({
      input: { value: Schema.Number },
      success: Schema.Number,
    }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    compute: ({ value }) => Effect.succeed(value * 2),
  }),
});

export const Coordinator = defineAgent({
  name: "Coordinator",
  mode: "durable",
  id: {
    name: Schema.String,
  },
  methods: {
    fanOut: method({
      input: { items: Numbers },
      success: Numbers,
    }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    fanOut: ({ items }) =>
      Effect.all(
        items.map((value, id) =>
          Effect.gen(function* () {
            const worker = yield* Worker.client.upsert({ id });
            return yield* worker.compute({ value });
          }),
        ),
        { concurrency: "unbounded" },
      ).pipe(Effect.orDie),
  }),
});
```

`Worker.client.upsert({ id })` and `worker.compute({ value })` both return lazy Effects. `Effect.all`
executes those Effects concurrently, retains input order in its output, and returns an empty array
for empty input. In a stateful existing application, add the method contract and handler to the
existing coordinator instead of registering a duplicate actor type.

Import every implementation module from `src/main.ts` using its emitted `.js` suffix:

```typescript
import "./worker.js";
import "./coordinator.js";
```

## Bound Concurrency

Use a numeric `concurrency` value when the input can be large or a downstream system has a capacity
limit:

```typescript
const calls = items.map((value, id) =>
  Effect.gen(function* () {
    const worker = yield* Worker.client.upsert({ id });
    return yield* worker.compute({ value });
  }),
);

const results = yield * Effect.all(calls, { concurrency: 5 });
```

This runs at most five lookup-and-call Effects at once. It is preferable to manually slicing the
input into batches because Effect owns scheduling, interruption, and result ordering. Pick stable worker
identities when calls across invocations should reach the same worker; include a job identity when
each fan-out must use a separate durable worker set.

## Fail-Fast and Partial Results

By default, `Effect.all` fails on the first typed failure. Effects that have not started are
skipped, and already-started siblings may be interrupted. Remote cancellation is best-effort: a
worker invocation that already began can still finish and apply side effects even when its caller
fiber is interrupted. Make remote work idempotent when retries or interruption can overlap.

When every worker outcome must be retained, turn each typed failure into data before collecting:

```typescript
const outcomes =
  yield *
  Effect.all(
    calls.map((call) =>
      Effect.match(call, {
        onFailure: (error) => ({
          _tag: "Failure" as const,
          error: String(error),
        }),
        onSuccess: (value) => ({
          _tag: "Success" as const,
          value,
        }),
      }),
    ),
    { concurrency: 8 },
  );
```

`Effect.match` handles typed failures, not defects or interruption. If those outcomes must also be
returned as data, use `Effect.exit` for each call and declare a schema-safe public result. Do not
silently apply `Effect.orDie` when the caller is expected to recover; either handle the remote
error or map it to a domain error declared in the coordinator method.

## Child Fibers Are Structured, Not Background Actors

Use child fibers when individual calls need separate handles, cancellation, or joins:

```typescript
import { Effect, Fiber } from "effect";

const left = yield * Effect.forkChild(firstWorker.compute({ value: 1 }));
const right = yield * Effect.forkChild(secondWorker.compute({ value: 2 }));

const results =
  yield *
  Effect.all([Fiber.join(left), Fiber.join(right)], {
    concurrency: "unbounded",
  });
```

`Effect.forkChild` creates a fiber in the current actor invocation; it does not create a Golem
actor, clone state, or make work outlive the parent. Prefer direct `Effect.all` unless individual
fiber control is needed.

## Fire-and-Forget Fan-Out

If results are intentionally not needed, submit each remote method through its real `.trigger`
form. Yield the trigger Effects—the calls do nothing if their Effects are discarded:

```typescript
yield *
  Effect.all(
    regions.map((region) =>
      Effect.gen(function* () {
        const worker = yield* RegionWorker.client.upsert({ region });
        yield* worker.runReport.trigger({ reportId });
      }),
    ),
    { concurrency: "unbounded" },
  );
```

Trigger success means the target accepted the invocation, not that the worker completed. Each
trigger succeeds with an `InvocationId.Invocation` handle owned by the current Scope; yielding its
`awaitResult` later collects the result or the remote domain error, and closing the Scope only
detaches. To collect in a later invocation, store `InvocationId.format(handle.id)` and rebuild the
handle with `InvocationId.get`. Use awaited calls when fan-in within the same invocation is
simpler.
Host-backed `Agents.Promises` can implement an explicit later rendezvous, but it is unrelated to a
JavaScript `Promise`; this SDK version does not export a ready-made Effect Schema for passing its
`PromiseId` through an actor method.

## Clone the Current Actor with `Agents.fork`

`Agents.fork` is an Effect value that asks Golem to clone the current actor at the current execution
point. Both actors resume from it: the source sees `tag: "original"`, and the clone sees
`tag: "forked"`; both receive the clone's actor ID in `branch.val.forkedAgentId`. The clone has a
new actor ID and no key. Only a durable actor can fork, and the clone is durable too. This is different from
`Effect.forkChild`.

Use a host-backed Golem promise created before the fork to return data from the cloned actor:

```typescript
import { Effect } from "effect";
import { Agents } from "@golemcloud/effect-golem";

const parallelCompute = Effect.gen(function* () {
  const promiseId = yield* Agents.Promises.create;
  const branch = yield* Agents.fork;

  if (branch.tag === "forked") {
    const payload = new TextEncoder().encode("forked-result");
    yield* Agents.Promises.complete(promiseId, payload);
    return "forked done";
  }

  const payload = yield* Agents.Promises.await(promiseId);
  const forkedResult = new TextDecoder().decode(payload);
  return `Combined: original + ${forkedResult}`;
}).pipe(Effect.orDie);
```

The forked branch must finish its handler after completing its slice; otherwise it can continue
through coordinator-only logic. `Agents.Promises.await` is durably suspendable. Interrupting the
JavaScript wait does not cancel or complete the host promise, so every created promise still needs
a peer that completes it.

## Choosing a Pattern

| Requirement                                         | Use                                    |
| --------------------------------------------------- | -------------------------------------- |
| Independent work with persistent worker identities  | Distinct durable actors + `Effect.all` |
| Limit pressure on workers or dependencies           | Numeric `Effect.all` concurrency       |
| Need every typed success and failure                | Per-call `Effect.match` + `Effect.all` |
| Work should continue without returning a value      | Remote `.trigger(...)`                 |
| Need individual in-invocation cancellation or joins | `Effect.forkChild` + `Fiber`           |
| Need a copy of the current actor state              | `Agents.fork` + `Agents.Promises`      |

## Key Constraints

- Calls to the same actor identity interleave at waits. Use distinct identities for CPU parallelism, or `serial: true` on `defineAgent` when all calls need exclusive access.
- Compose SDK-returned Effects. Do not use `Promise.all`, plain `async` handlers, or floating Effects.
- Use named records for `client.upsert` and remote method inputs, including `{}` for no parameters.
- Avoid awaited RPC cycles through serial actors; use `.trigger`
  only when the callback result is not required.
- Durable child actors remain addressable after fan-in. The pinned Effect SDK client has no remote
  actor deletion method, so do not invent `delete`, `remove`, or `destroy` on a remote handle.
- Put arbitrary external or nondeterministic side effects behind host-backed SDK APIs or an
  appropriate durable wrapper; Effect concurrency alone does not make a raw JavaScript side effect
  replay-safe.
