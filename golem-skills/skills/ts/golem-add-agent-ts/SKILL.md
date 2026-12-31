---
name: golem-add-agent-ts
description: "Adding a new TypeScript actor (agent) to a Golem component. Use when the user asks to create, add, or define a new actor type, implement an actor class, or add actor methods in a TypeScript Golem project."
---

# Adding a New Actor to a TypeScript Golem Component

## Overview

An **actor** is a durable, stateful unit of computation in Golem. Each actor type is declared with `defineAgent(...)` and given behaviour with `.implement(...)` from `@golemcloud/golem-ts-sdk`. Method inputs and return values are described with [Standard Schema](https://standardschema.dev/) values (Zod is used throughout these examples; Valibot, ArkType, and Effect Schema also work).

## Steps

1. **Create the actor file** — add a new file `src/<agent-name>.ts`
2. **Declare the contract** — `defineAgent({ name, id, methods })`
3. **Supply the behaviour** — `<Def>.implement({ init, methods })`
4. **Import from `main.ts`** — add `import './<agent-name>.js';` to `src/main.ts`
5. **Build** — run `golem build` to verify

`src/main.ts` is the entrypoint module that must import each actor module for side effects. `defineAgent` / `.implement` register the actor at module-load time, so importing the module is sufficient for discovery — no class needs to be exported.

## Actor Definition

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

// The contract: `name` is the wire-level actor type, `id` is the identity record
// (its fields form the constructor parameters), and `methods` declares the typed
// method surface.
export const Counter = defineAgent({
    name: 'Counter',
    id: { name: z.string() },
    methods: {
        increment: method({ input: {}, returns: z.number() }),
        getCount: method({ input: {}, returns: z.number() }),
    },
});

// The behaviour: `init` returns the initial state; each handler's `this` is bound
// to that state (plus SDK helpers like `getId()`).
export const CounterImpl = Counter.implement({
    init: () => ({ value: 0 }),
    methods: {
        increment() {
            this.value += 1;
            return this.value;
        },
        getCount() {
            return this.value;
        },
    },
});
```

State lives in the object returned by `init()` and is read/written through `this` inside the handlers — there are no class fields. A method with no parameters declares `input: {}` and its handler takes no argument; a method with parameters declares one schema per named parameter and receives them as a single destructured object.

Do not use `config` or `getId` as top-level state fields returned by `init()` or a snapshot `load()`. These names belong to the SDK's configuration accessor and identity helper. Initialization and restoration reject these fields even when their value is `undefined`. Rename them or put them inside another state field; nested fields may use these names.

## Custom Types

Describe parameter and return shapes with schemas. For object types, define a schema once and derive the TypeScript type from it with `z.infer`. Use `z.enum([...])` for string-literal unions. String-valued TypeScript enums also work when backed by `z.enum(MyEnum)` in Zod 4 or `z.nativeEnum(MyEnum)` in Zod 3; this does not promise numeric-enum support:

```typescript
const Coordinates = z.object({ lat: z.number(), lon: z.number() });
const WeatherReport = z.object({ temperature: z.number(), description: z.string() });
const Priority = z.enum(['low', 'medium', 'high']);

export const WeatherAgent = defineAgent({
    name: 'WeatherAgent',
    id: { apiKey: z.string() },
    methods: {
        getWeather: method({ input: { coords: Coordinates }, returns: WeatherReport }),
    },
});

export const WeatherAgentImpl = WeatherAgent.implement({
    init: () => ({}),
    methods: {
        getWeather({ coords }) {
            // ...
            return { temperature: 21, description: 'clear' };
        },
    },
});
```

## Returning Failures

Actor methods should distinguish between **domain errors** (expected failure outcomes) and **uncaught errors**:

- **Uncaught errors** (thrown exceptions, rejected promises) fail the invocation without retry. They are not a signal to repeat completed effects.
- **Domain errors** that the caller should observe as a normal failure result must be expressed in the method's `returns` schema as `s.result(okSchema, errSchema)`. The handler then returns `Result.ok(v)` / `Result.err(e)`, and the caller receives a decoded `Result<Ok, Err>`.

```typescript
import { z } from 'zod';
import { defineAgent, method, s, Result } from '@golemcloud/golem-ts-sdk';

const WithdrawError = z.discriminatedUnion('tag', [
    z.object({ tag: z.literal('insufficientFunds'), available: z.number() }),
    z.object({ tag: z.literal('accountClosed') }),
]);

export const Wallet = defineAgent({
    name: 'Wallet',
    id: { owner: z.string() },
    methods: {
        withdraw: method({
            input: { amount: z.number() },
            returns: s.result(z.number(), WithdrawError),
        }),
    },
});

export const WalletImpl = Wallet.implement({
    init: () => ({ balance: 0, closed: false }),
    methods: {
        withdraw({ amount }) {
            if (this.closed) {
                return Result.err({ tag: 'accountClosed' as const });
            }
            if (amount > this.balance) {
                return Result.err({ tag: 'insufficientFunds' as const, available: this.balance });
            }
            this.balance -= amount;
            return Result.ok(this.balance);
        },
    },
});
```

Returning `Result.err(...)` completes the invocation successfully — the caller receives the error as a value. Throwing (e.g. `throw new Error(...)`) or returning a rejected promise instead fails the invocation without retry.

If the throw happens **after** a durable side effect has completed, it does not make that side effect retryable. Use a host `status-code` retry policy for HTTP status retries. Use explicit guest control flow or an SDK saga for application-level retry and compensation; new attempts append new calls.

## Related Skills

- Load `golem-js-runtime` for details on the QuickJS runtime environment, available Web/Node.js APIs, and npm compatibility
- Load `golem-file-io-ts` for reading and writing files from actor code

## Key Constraints

- Every actor is declared with `defineAgent({...})` and given behaviour with `<Def>.implement({...})`
- The `id` record fields are the constructor parameters and form the actor's key, `Counter("name")` — they must be serializable schema types. Golem issues each actor a separate actor ID, a UUID
- State is the object returned by `init()` and is accessed through `this` in the handlers — do not use class fields
- String enums need a schema: use `z.enum(MyEnum)` (Zod 4) or `z.nativeEnum(MyEnum)` (Zod 3), or use `z.enum([...])` for string-literal unions
- A keyed actor is created implicitly on its first invocation — no separate creation step
- Invocations overlap by default and interleave at waits, without CPU-thread parallelism. Set `serial: true` on `defineAgent` for whole-actor exclusion, or use `navigator.locks.request(name, async () => { ... })` for a critical section across awaits
- Each method's `input` is a record of one schema per named parameter; `returns` is the success-value schema (use `z.void()` for no return value)
