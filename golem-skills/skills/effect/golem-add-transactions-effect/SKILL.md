---
name: golem-add-transactions-effect
description: "Adding Effect-based saga transactions with compensating rollback to a Golem actor (agent). Use when an @golemcloud/effect-golem project needs fallible multi-step operations, reverse-order compensation, rollback reporting, or durable saga recovery."
---

# Saga-Pattern Transactions in Effect Golem Actors

Use the `Saga` namespace from `@golemcloud/effect-golem`. A saga is an ordinary Effect program:
each successful step registers an Effect that can compensate it, and the transaction wrapper runs
registered compensations in reverse order when the body fails.

```typescript
import { Cause, Effect, Exit, Schema } from "effect";
import {
  FetchHttpClient,
  HttpClient,
  HttpClientRequest,
  HttpClientResponse,
} from "effect/http";
import { method, Saga } from "@golemcloud/effect-golem";
```

Do not import transaction helpers from `@golemcloud/golem-ts-sdk`; its Promise/`Result` API is not
the Effect SDK API.

## Choose the Compensation API

The Effect SDK provides three ways to define a step:

- `Saga.withCompensation(effect, compensate)` registers an infallible compensation whose error
  channel is `never`.
- `Saga.withFallibleCompensation(effect, compensate)` allows compensation to fail. A failed
  rollback becomes `FailedAndRolledBackPartially`; remaining compensations still run.
- `Saga.operation({ execute, compensate })` creates a reusable `(input) => Effect` step. The
  compensation receives `(input, output, cause)`, but it must be infallible.

Use `withFallibleCompensation` for outgoing HTTP calls because a remote compensation can fail in
the HTTP client's typed error channel. Do not hide that error merely to satisfy
`Saga.operation`'s `never` requirement.

Assuming these application functions already return Effects, a reusable infallible operation looks
like this:

```typescript
const reserveInventory = Saga.operation({
  execute: (sku: string) => reserve(sku),
  compensate: (_sku, reservation, _cause) => release(reservation.reservationId),
});
```

The compensation is registered only after `execute` succeeds. A failing execute path therefore
does not compensate itself.

## Fallible Transactions

Wrap the complete sequence in `Saga.fallibleTransaction`. Signal expected failures that should
trigger rollback with `Effect.fail`, not `throw` or `Effect.die`:

```typescript
const transaction = Saga.fallibleTransaction(
  Effect.gen(function* () {
    const reservation = yield* reserveInventory("SKU-123");
    const charge = yield* chargePayment(4999);

    if (mustRollback) {
      return yield* Effect.fail("requested-rollback" as const);
    }

    return { reservation, charge };
  }),
);
```

A typed failure returns one of these through the Effect error channel:

```typescript
type TransactionFailure<E> =
  | { readonly _tag: "FailedAndRolledBackCompletely"; readonly error: E }
  | {
      readonly _tag: "FailedAndRolledBackPartially";
      readonly error: E;
      readonly compensationError: unknown;
    };
```

`fallibleTransaction` can also fail with SDK host errors or `NestedSagaError`. If an actor method
returns a business-result DTO, convert only the two transaction-failure tags into that DTO. Do not
misreport unexpected host failures as a successful rollback.

## External HTTP Ledger Pattern

Use Effect's `HttpClient` when saga execute and compensation steps call an external service. The
caller supplies a stable `requestId`, and each logical action gets its own idempotency key so replay
or compensation retries do not duplicate that action. The external service must enforce those
keys; headers alone do not provide deduplication.

This handler performs two HTTP steps and reports rollback as a `ProcessOrderResult`:

```typescript
const ProcessOrderInputSchema = Schema.Struct({
  requestId: Schema.String,
  orderId: Schema.String,
  failAfterCharge: Schema.Boolean,
});

const ProcessOrderResultSchema = Schema.Struct({
  success: Schema.Boolean,
  error: Schema.NullOr(Schema.String),
});

type ProcessOrderInput = typeof ProcessOrderInputSchema.Type;
type ProcessOrderResult = typeof ProcessOrderResultSchema.Type;

// Add this entry to the actor's methods record.
const processOrderMethod = method({
  input: { input: ProcessOrderInputSchema },
  success: ProcessOrderResultSchema,
});

const ledgerCall = (
  action: "reserve" | "release" | "charge" | "refund",
  orderId: string,
  requestId: string,
) =>
  HttpClientRequest.post(`https://ledger.example.com/orders/${action}`).pipe(
    HttpClientRequest.setHeader("Idempotency-Key", `${requestId}:${action}`),
    HttpClientRequest.bodyJson({ orderId }),
    Effect.flatMap(HttpClient.execute),
    Effect.flatMap(HttpClientResponse.filterStatusOk),
    Effect.asVoid,
  );

const processOrder = ({
  requestId,
  orderId,
  failAfterCharge,
}: ProcessOrderInput) =>
  Effect.gen(function* () {
    const exit = yield* Effect.exit(
      Saga.fallibleTransaction(
        Effect.gen(function* () {
          yield* Saga.withFallibleCompensation(
            ledgerCall("reserve", orderId, requestId),
            () => ledgerCall("release", orderId, requestId),
          );

          yield* Saga.withFallibleCompensation(
            ledgerCall("charge", orderId, requestId),
            () => ledgerCall("refund", orderId, requestId),
          );

          if (failAfterCharge) {
            return yield* Effect.fail("requested-rollback" as const);
          }

          return "committed" as const;
        }),
      ),
    );

    if (Exit.isSuccess(exit)) {
      return { success: true, error: null } satisfies ProcessOrderResult;
    }

    const failReason = exit.cause.reasons.find(Cause.isFailReason);
    const failure = failReason?.error;

    if (
      typeof failure === "object" &&
      failure !== null &&
      "_tag" in failure &&
      (failure._tag === "FailedAndRolledBackCompletely" ||
        failure._tag === "FailedAndRolledBackPartially")
    ) {
      const rollback = failure as Saga.TransactionFailure<unknown>;
      const error =
        rollback._tag === "FailedAndRolledBackPartially"
          ? `${String(rollback.error)}; compensation: ${String(rollback.compensationError)}`
          : String(rollback.error);
      return { success: false, error } satisfies ProcessOrderResult;
    }

    return yield* Effect.failCause(exit.cause).pipe(Effect.orDie);
  }).pipe(Effect.provide(FetchHttpClient.layer));
```

For non-domain failures, `Effect.failCause(exit.cause).pipe(Effect.orDie)` preserves interruption
and existing defects while converting typed infrastructure failures to defects. Do not put the
whole Cause inside `Effect.die`: that turns interruption into a new defect.

Put `processOrder: processOrderMethod` in the actor definition's `methods` record. The one
top-level parameter named `input` is intentional: it lets callers provide the three fields as one
TypeScript record value. The implementation receives the named-parameter wrapper, so expose the
handler as follows:

```typescript
processOrder: ({ input }) => processOrder(input),
```

The handler must return that Effect, and every successful branch of the Effect must return a
`ProcessOrderResult`. Do not declare `success: Schema.Void`, drop the result with `Effect.tap`, or
yield the mapping Effect and then fall through. A void method omits `resultJson` from CLI JSON
output.

The CLI accepts one shell positional per top-level method parameter. With the single `input` record
above, invoke it with one record positional:

```shell
golem actor invoke 'CounterAgent("main")' processOrder \
  '{ requestId: "request-1", orderId: "order-1", failAfterCharge: true }'
```

If instead a method declares
`input: { requestId: ..., orderId: ..., failAfterCharge: ... }`, pass three separate shell
positionals. Do not combine multiple top-level parameters into one comma-separated argument.

For rollback order `refund` then `release`, register the reserve step first and the charge step
second. Execute every request with `HttpClient.execute`, reject non-`2xx` responses with
`HttpClientResponse.filterStatusOk`, and provide `FetchHttpClient.layer` around the composed
handler Effect.

## Infallible Transactions

`Saga.infallibleTransaction(body)` accepts a typed failure channel. After each completely
compensated failure, it resolves the host policy with verb `saga`, noun the actor URN, and
`attempt`/`error-kind` properties. `next-retry-delay` uses the existing evaluator and opaque
binary continuation; the SDK uses durable clocks and timers. No match selects the actor default.
Unbounded policies are rejected rather than silently capped. Count/time/never exhaustion and
selector/evaluator errors return `SagaRetryFailure` retaining the original Cause. New attempts
append history; they do not rewind it. Caught defects and self-interruption can be policy-retried.
External cancellation terminates retries while retaining original and compensation evidence in
the Cause. Prefer a fallible saga when the caller must observe a domain failure.

Use `fallibleTransaction` whenever failure is an acceptable caller-visible outcome. It is the right
choice for methods returning `{ success, error }`.

## Failure and Durability Rules

- Keep execute and compensation actions idempotent; durable replay or interruption can repeat work.
- Compensations run sequentially in reverse registration order.
- Await every step by yielding its Effect. Starting work outside the returned Effect breaks ordering.
- Caught failures, defects and interruption run reverse-order compensation. A fallible saga
  propagates the original Cause only after complete rollback; partial rollback retains both
  original and compensation failures. Uncatchable guest traps cannot run compensation.
- Do not nest `fallibleTransaction` or `infallibleTransaction`; nested sagas fail with
  `NestedSagaError`.
- Do not use compensation combinators outside a transaction; the step runs but no rollback is
  retained.
- Saga execute and compensation calls are individually durable. Recovery repairs an eligible
  incomplete call at its own `Start`, while completed calls replay their results. New attempts
  append new calls without erasing earlier work; sagas do not make external systems ACID.
- Await every outgoing HTTP execute and compensation request; do not start either one in a detached
  Effect.
- Keep the actor durable so the oplog can recover saga steps.

## Authoritative API Sources

- [`Saga` implementation and signatures](https://github.com/golemcloud/golem/blob/main/sdks/effect/src/Saga.ts)
- [Pinned booking-saga actor example](https://github.com/golemcloud/effect-golem/blob/4b75f5e4d3cc306c3df75050db93d93aaa379ec3/integration-test/components/agents/src/booking-saga-agent.ts)
- [Method schemas and handler input](https://github.com/golemcloud/effect-golem/blob/4b75f5e4d3cc306c3df75050db93d93aaa379ec3/src/internal/method.ts)
- [Effect HTTP client skill](../golem-make-http-request-effect/SKILL.md)
