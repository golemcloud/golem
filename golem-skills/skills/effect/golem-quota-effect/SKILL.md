---
name: golem-quota-effect
description: "Adding resource quotas to an Effect-based Golem actor (agent). Use when the user asks about rate limiting, resource quotas, Quota tokens, Quota.acquireQuotaToken, Quota.withReservation, throttling API calls, limiting concurrency, capacity limits, or splitting tokens between actors."
---

# Adding Resource Quotas to an Effect Golem Actor

Golem provides distributed resource quotas through the `Quota` namespace from
`@golemcloud/effect-golem`. The manifest defines each resource's policy; actor code acquires a
token for that resource and performs Effect-based reservations against it.

## 1. Define Resources in the Application Manifest

Add resource definitions under `resourceDefaults` in `golem.yaml`, scoped per environment:

```yaml
resourceDefaults:
  prod:
    api-calls:
      limit:
        type: Rate
        value: 100
        period: minute
        max: 1000
      enforcementAction: reject
      unit: request
      units: requests
    storage:
      limit:
        type: Capacity
        value: 1073741824 # 1 GB
      enforcementAction: reject
      unit: byte
      units: bytes
    connections:
      limit:
        type: Concurrency
        value: 50
      enforcementAction: throttle
      unit: connection
      units: connections
```

### Limit Types

- **`Rate`** refills `value` tokens every `period` (`second`, `minute`, `hour`, or `day`),
  capped at `max`. Use it for API-call rates.
- **`Capacity`** is a fixed pool of `value` tokens. Used capacity does not refill. Use it for
  storage or budget limits.
- **`Concurrency`** is a pool of `value` tokens returned when released. Use it to bound parallel
  connections or jobs.

### Enforcement Actions

- **`reject`** makes `Quota.reserve` or `Quota.withReservation` fail with a typed
  `Quota.FailedReservationError`, whose `estimatedWaitNanos` is `bigint | undefined`.
- **`throttle`** suspends the actor in the host until capacity is available.
- **`terminate`** terminates the offending actor in the host.

The resource name passed from code must exactly match the manifest key. Do not recreate limit or
enforcement policy in the Effect implementation.

## 2. Acquire and Reuse a Token

Import Effect APIs from `effect` and quota APIs through the SDK's `Quota` namespace:

```typescript
import { Effect, Schema } from "effect";
import { defineAgent, method, Quota } from "@golemcloud/effect-golem";
```

`Quota.acquireQuotaToken` is an Effect. Acquire it once in the actor's `init` Effect
and pass it to `methods` as state. This is the Effect equivalent of keeping
the token in the constructed actor's state; do not acquire a new token for every invocation or at
module top level.

```typescript
const QuotaCallResult = Schema.Struct({
  input: Schema.String,
  success: Schema.Boolean,
});

export const QuotaAgent = defineAgent({
  name: "QuotaAgent",
  mode: "durable",
  id: { instanceName: Schema.String },
  methods: {
    rateLimitedCall: method({
      input: { input: Schema.String },
      success: QuotaCallResult,
    }),
  },
}).implement({
  init: () => Quota.acquireQuotaToken("api-calls", 1n),
  methods: (token) => ({
      rateLimitedCall: ({ input }) =>
        Quota.withReservation(token, 1n, () =>
          Effect.succeed({
            used: 1n,
            value: { input, success: true },
          }),
        ).pipe(
          Effect.catchTag("FailedReservationError", () =>
            Effect.succeed({ input, success: false }),
          ),
          Effect.orDie,
        ),
  }),
});
```

The second acquisition argument is the expected amount per reservation and is used for fair
scheduling. All quota amounts are `bigint` values. In the example, `Effect.catchTag` recovers only
the normal `reject` outcome; `Effect.orDie` converts the remaining unexpected `QuotaHostError` into
an invocation failure instead of incorrectly reporting quota exhaustion. If callers should
recover from host failures, map them to a domain error declared by the method instead.

## 3. Reserve Fixed or Variable Costs

`Quota.withReservation` reserves an amount, runs an Effect, commits the reported usage, and returns
the callback's `value`:

```typescript
const response = yield* Quota.withReservation(token, 1n, () =>
  callSimpleApi().pipe(
    Effect.map((value) => ({
      used: 1n,
      value,
    })),
  ),
);
```

For variable-cost work, reserve the maximum expected cost and report actual usage:

```typescript
const response = yield* Quota.withReservation(token, 4_000n, () =>
  Effect.gen(function* () {
    const result = yield* callLlm(prompt, { maxTokens: 4_000 });
    return {
      used: BigInt(result.tokensUsed),
      value: result,
    };
  }),
);
```

The callback must return an `Effect` whose success value is `{ used: bigint, value: A }`.
`Quota.withReservation` already manages its own scope; do not add a redundant `Effect.scoped`
around it. If the callback fails, dies, or is interrupted, the reservation finalizer commits `0n`
and preserves the original cause.

## 4. Reserve and Commit Manually

Use `Quota.reserve` and `Quota.commit` for finer control. A manual reservation requires a Scope, so
wrap the complete lifetime in `Effect.scoped`:

```typescript
const result = yield* Effect.scoped(
  Effect.gen(function* () {
    const reservation = yield* Quota.reserve(token, 100n);
    const result = yield* doWork();
    yield* Quota.commit(reservation, BigInt(result.actualUsage));
    return result;
  }),
);
```

Committing less than the reserved amount returns unused capacity. Committing more records debt
against the token. If the scope closes before an explicit commit, the SDK performs a best-effort
async `commit(0n)` and waits for it. Starting an explicit commit consumes the reservation, even if that commit later fails or is interrupted; the finalizer must not commit it again. Cancellation before host terminal acceptance publishes no refund or debt. After acceptance, the host completes accounting even when the caller discards the result.

## 5. Split Tokens Across Actor RPC

Use `Quota.QuotaTokenSchema` (or `Quota.quotaTokenSchema({ resourceName: "api-calls" })`) as
the Effect Schema for quota-token method parameters and results. `Quota.QuotaToken` is the opaque
handle class, not a schema. The SDK codec transfers ownership of the live token through RPC;
it does not produce a reusable wire record:

```typescript
const SummaryResult = Schema.Struct({
  summary: Schema.String,
  token: Quota.QuotaTokenSchema,
});

const summarize = method({
  input: {
    text: Schema.String,
    token: Quota.QuotaTokenSchema,
  },
  success: SummaryResult,
});
```

Split from the parent, send the child token through an existing typed actor client, and merge the
returned token:

After the RPC transfers `childToken`, the sender must not reserve with it, send it again, or
merge that original handle. Only the token returned by the callee can be merged back. A caller
must not assume ownership returns when an RPC fails after transfer.

```typescript
const parentToken = yield* Quota.acquireQuotaToken("api-calls", 400n);
const childToken = yield* Quota.split(parentToken, 200n);
const summarizer = yield* SummarizerAgent.client.upsert({ name: "sum-1" });
const { summary, token: returnedToken } = yield* summarizer.summarize({
  text,
  token: childToken,
});
yield* Quota.merge(parentToken, returnedToken);
return summary;
```

`Quota.split` fails with `QuotaHostError` if the child expected use exceeds the parent's current
expected use. `Quota.merge` requires tokens from the same resource and environment. A successful
merge consumes the returned child token, so do not use it afterward.

## 6. Update a Deployed Resource

Resource updates affect running actors without changing their Effect code:

```shell
golem resource update api-calls --limit '{"type":"Rate","value":200,"period":"minute","max":2000}' --environment prod
```

## Key Constraints

- Import `Quota` from `@golemcloud/effect-golem`; there are no flat public quota functions and the
  host quota client is internal.
- Acquire each shared token once in the actor implementation Effect and reuse it.
- Use `bigint` amounts such as `1n`, `200n`, and `4_000n`.
- Use `Quota.withReservation` for automatic lifetime management and `Effect.scoped` for manual
  `Quota.reserve` / `Quota.commit` lifetimes.
- Recover a rejected reservation with `Effect.catchTag("FailedReservationError", ...)`; do not use
  a broad catch that also hides body failures or `QuotaHostError`.
- Resource names in code must exactly match their `golem.yaml` `resourceDefaults` keys.
- Use `Quota.QuotaTokenSchema` or `Quota.quotaTokenSchema(...)` in actor RPC schemas, not the
  opaque `Quota.QuotaToken` class. Tokens cannot be serialized as ordinary JSON or snapshot state.
