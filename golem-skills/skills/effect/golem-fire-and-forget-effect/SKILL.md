---
name: golem-fire-and-forget-effect
description: "Triggering actor-to-actor (agent-to-agent) invocations without waiting for their results in an Effect-based Golem project. Use for fire-and-forget RPC, breaking awaited RPC cycles, background work, fan-out, or event notifications with @golemcloud/effect-golem."
---

# Fire-and-Forget Actor Invocation with Effect

A fire-and-forget call submits an invocation to another actor and continues without waiting for
that method's result. Every typed remote method obtained through an Effect Golem actor's `client`
has a `.trigger(input)` form for this purpose.

## Trigger a Remote Method

Obtain the typed remote handle and yield the trigger Effect:

```typescript
const counter = yield* Counter.client.upsert({ name: "my-counter" });

// A method declared with input: {} still requires an empty named-input record.
yield* counter.increment.trigger({});
```

Pass the same named-input record used by an awaited call when the method has parameters:

```typescript
const processor = yield* DataProcessor.client.upsert({ name: "pipeline-1" });
yield* processor.processBatch.trigger({ batch: batchData });
```

Both `client.upsert(...)` and `.trigger(...)` return lazy `Effect` values. Inside `Effect.gen`, use
`yield*` as shown. Calling `processor.processBatch.trigger(...)` and discarding the returned Effect
does not execute the RPC. Do not add an extra `.await()`, use Promise-based Golem SDK examples, or
invent a separate client helper.

## Semantics

`remote.method.trigger(input)` returns
`Effect.Effect<InvocationId.Invocation<A, E>, RemoteCallError, Scope.Scope>`, for durable and
ephemeral targets alike, where `A` is the method's success type and `E` its declared error:

- success means the target durably accepted the invocation;
- it does not wait for the remote method to finish or return its success value;
- request encoding or submission can still fail with `RemoteCallError`;
- the current scope owns the returned handle; closing the scope only detaches, and the invocation
  keeps running;
- the handle never sends a scope card.

Stream-bearing methods (streams in either inputs or outputs) are awaited-only: trigger and
schedule reject them. Use the normal awaited call to consume or supply streams.

The handle observes or withdraws the invocation while its scope is open:

```typescript
import { InvocationId } from "@golemcloud/effect-golem";

const counter = yield* Counter.client.upsert({ name: "my-counter" });
const invocation = yield* counter.increment.trigger({});
const text = InvocationId.format(invocation.id); // `<agent-id>.<uuid>`; keep it in state

const status = yield* invocation.status; // "pending", "running", "completed", ...
const count = yield* invocation.awaitResult; // fails with the method's declared error too

// In a later invocation of this actor, rebuild the handle from the ID (no remote call):
const id = yield* InvocationId.parse(text);
const again = yield* InvocationId.get(id, Counter.methods.increment);
```

- `awaitResult` waits without starting or resubmitting the invocation. It fails with
  `RpcCancelled` when the invocation was cancelled; interrupting it only stops waiting.
- `cancel` succeeds with `true` when it withdrew an invocation that had not started, or recorded
  a cancel request for a running one, which its code observes; `false` when it already finished or
  was already withdrawn.
- The ID only locates the invocation. Only the actor that triggered it, or a caller with
  management permission, can read its status, await it or cancel it.

Handle the client and submission errors when the calling method exposes a matching typed error. If
an unexpected infrastructure failure should fail a caller method whose contract has no error
schema, convert those errors to defects around the composed operation. `Effect.orDie` does not
guarantee durable retry: deterministic or permanent traps can bypass retry policy. Configure host
retry policy for retryable failures, or use explicit guest recovery for application-level attempts.

```typescript
runTest: () =>
  Effect.gen(function* () {
    const callback = yield* Callback.client.upsert({ name });
    yield* callback.run.trigger({});
    return yield* incrementLocalState;
  }).pipe(Effect.scoped, Effect.orDie),
```

Do not use `Effect.fork` as a substitute for `.trigger()`: an awaited remote invocation forked into
a fiber is withdrawn or detached when the fiber is interrupted, and it holds the call open. Use the SDK's trigger form when the
result is intentionally not needed.

## Break an Awaited RPC Cycle

If actor A awaits actor B and B then awaits A, B's call back would wait for the invocation that
waits for it, so Golem refuses it with the `reentrant-call` RPC error. Trigger the callback so B does
not wait for A to become available:

```typescript
// Actor A may await work performed by B.
const worker = yield* AgentB.client.upsert({ name: "b1" });
const result = yield* worker.doWork({ data });

// While handling that work, B submits the callback but does not await its result.
const caller = yield* AgentA.client.upsert({ name: "a1" });
yield* caller.onWorkDone.trigger({ result });
```

The callback can run only after the currently active invocation on A finishes. Do not read its
result or assume its side effects are already visible when `.trigger(...)` returns.

The direction matters. If A *triggers* B instead, an awaited call from B back to a serial A is refused with `reentrant-call`, even after A's invocation finished: trigger or schedule that call too.

## Background Work and Fan-Out

Triggering is also appropriate for background work and event notifications. Enqueue one invocation
per target without awaiting remote completion:

```typescript
for (const region of ["us-east", "us-west", "eu-central"]) {
  const processor = yield* RegionProcessor.client.upsert({ region });
  yield* processor.runReport.trigger({ reportId });
}
```

Each `yield*` waits only for that submission to be accepted. Run the loop inside `Effect.scoped`
(or a scoped handler) because each `trigger` allocates a handle in the current scope. The target actors execute the reports
asynchronously.

## Actor Definitions and Imports

The typed client is attached to the value returned by `defineAgent(...)`. Import that exported
actor spec to access `.client`. For actors shared across components or involved in module cycles,
keep the spec and implementation separate:

- `agents/Counter.ts` exports the `defineAgent(...)` spec without implementing it;
- `agents/Counter.impl.ts` imports the spec and calls `Counter.implement({ init, methods })`;
- the hosting component's `src/main.ts` imports `Counter.impl.js` for registration;
- RPC callers import only `Counter.js`, avoiding implementation side effects.

Use emitted `.js` suffixes for local imports in generated Effect projects. To bind an actor ID in
text form, use `AgentId.parse` followed by `Client.bind(id, Target)` or `Target.client.getById(id)`.
Binding rejects an ID of another actor type and binding an ID to an ephemeral definition. Handle
parse and binding errors too.
For a separately deployed component, declare `dependencies.agents` in `golem.yaml`, run
`golem build`, and import its generated Effect guest client; see
[`golem-call-another-agent-effect`](../golem-call-another-agent-effect/SKILL.md).

## When to Use

- **Breaking RPC cycles** when a callback must not wait for the original caller
- **Background work** whose return value and remote domain error are intentionally ignored
- **Fan-out** to enqueue work on multiple target actors
- **Event notifications** that should not couple the sender to receiver completion time

Use a normal `yield* remote.method(input)` call instead when the result or typed domain error is
required before the caller can continue.

## CLI Equivalent

This skill covers actor-to-actor calls in Effect code. From the CLI, `--trigger` performs a
fire-and-forget invocation; Effect applications use TypeScript casing and value syntax:

```shell
golem actor invoke --trigger 'Counter("my-counter")' increment
```
