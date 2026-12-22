---
name: migrate-ts-decorator-sdk
description: "Migrating a TypeScript Golem agent from the removed decorator/base API (@agent + BaseAgent) to the current schema-driven defineAgent API. Use when porting an existing decorator-based TS agent, when you see @agent()/extends BaseAgent/@endpoint/@description code that no longer compiles, or when asked to modernize a TS component to the current SDK."
---

# Migrating TypeScript Agents from the Decorator SDK

The decorator/base surface of `@golemcloud/golem-ts-sdk` (`@agent()` classes extending `BaseAgent`, `@golemcloud/golem-ts-typegen`) has been **removed**. The schema-driven API — `defineAgent({...}).implement({...})` — is now the TypeScript authoring surface. This skill maps every old construct to its current replacement.

Verify each API name against `sdks/ts/packages/golem-ts-sdk/src/` and
`sdks/ts/packages/golem-ts-sdk/src/host/` as you go; public APIs are exported from `src/index.ts`.
Migrate directly to the current API. Do not add decorator facades, compatibility wrappers, aliases,
or adapters that preserve the removed surface.

## Mental model shift

| Decorator/base | Current SDK |
|----------------|--------|
| `@agent()` class `extends BaseAgent` | `defineAgent({ name, id, methods })` (contract) + `.implement({ init, methods })` (behaviour) |
| `constructor(name) { super() }` params | `id` record on `defineAgent`; the values become the constructor parameters |
| private class fields (`this.value = 0`) | state object returned by `init()`; read/write via `this` in handlers |
| method signature types (`increment(): Promise<number>`) | `method({ input: {...}, returns: <schema> })` with Standard Schema |
| `this.getId()` | `this.getId()` (same, on the handler `this`) |
| `getPrincipal()` | `ctx.caller.original` in a handler (`ctx` is the second argument) or in `init` (`ctx`); store `ctx.caller.original.ref` (a `PrincipalRef`) to remember the creator |
| injected `Principal` constructor/method param | `ctx.caller` from the invocation context; the `Principal` parameter goes (a `Principal` in a signature is a build error) |

There are **no agent classes or decorators, and no decorator type-generation step during
authoring**. Handlers are plain functions whose `this` is the state. The SDK build still generates
and packages runtime/WIT artifacts as part of its normal toolchain.

## Imports

The decorator exports are gone. Remove them and the typegen package:

```ts
// OLD — delete
import { BaseAgent, agent, prompt, description, endpoint, readonly, Config, Secret, Result } from '@golemcloud/golem-ts-sdk';
// import ... from '@golemcloud/golem-ts-typegen';   // gone entirely

// NEW — import what you use
import { z } from 'zod';                              // or valibot / arktype
import { defineAgent, method, s, http, Result } from '@golemcloud/golem-ts-sdk';
```

`Result` still exists (host `Result.ok` / `Result.err`). `Config` and `Secret` as **constructor parameter types** are gone — config is now a `config` record on `defineAgent` and secrets are `s.secret(...)` markers surfaced as `Secret<T>` handles on `this.config`.

## tsconfig

Drop the decorator flags; keep bundler resolution:

```jsonc
{
  "compilerOptions": {
    "moduleResolution": "bundler",   // keep
    // "experimentalDecorators": true,   // REMOVE
    // "emitDecoratorMetadata": true,    // REMOVE
    "strict": true,
    "useDefineForClassFields": false
  }
}
```

## Agent class → defineAgent + implement

OLD:

```ts
@agent({ mount: '/counters/{name}' })
class CounterAgent extends BaseAgent {
  private readonly name: string;
  private value: number = 0;
  constructor(name: string) { super(); this.name = name; }

  @prompt('Increase the count by one')
  @description('Increases the count by one and returns the new value')
  @endpoint({ post: '/increment' })
  async increment(): Promise<number> {
    this.value += 1;
    return this.value;
  }
}
```

NEW:

```ts
import { z } from 'zod';
import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';

export const Counter = defineAgent({
  name: 'CounterAgent',
  id: { name: z.string() },                       // constructor param → id record
  http: http.mount('/counters/{name}'),           // @agent({ mount }) → http.mount
  methods: {
    increment: method({
      input: {},
      returns: z.number(),
      description: 'Increases the count by one and returns the new value',   // @description
      promptHint: 'Increase the count by one',                              // @prompt
      http: http.post('/increment'),                                        // @endpoint({ post })
    }),
  },
});

export const CounterImpl = Counter.implement({
  init: ({ id }) => ({ name: id.name, value: 0 }),  // class fields → init() state
  methods: {
    increment() { this.value += 1; return this.value; },  // `this` is the state
  },
});
```

Register the agent by importing its module from `src/main.ts` (`import './counter-agent.js';`) — there is no exported class for the runtime to find; `defineAgent`/`.implement` register at module load.

## Annotations → method metadata + HTTP

- `@description('...')` → `method({ description: '...' })`; agent-level `@description` → `defineAgent({ description })`.
- `@prompt('...')` → `method({ promptHint: '...' })`; agent-level → `defineAgent({ promptHint })`.
- `@readonly()` → `method({ readOnly: true })`; `@readonly({ cache, usesPrincipal })` → `method({ readOnly: { cache: 'no-cache' | 'until-write' | { ttlNanos } } })`; drop `usesPrincipal`, because the cache is always kept per caller.
- `@endpoint({ post: '/x' })` → `method({ http: http.post('/x') })`, with a mount declared via `defineAgent({ http: http.mount('/prefix/{idVar}', { cors, auth }) })`.
- `@agent({ mount, cors })` → `defineAgent({ http: http.mount(mount, { cors }) })`.

Verbs: `http.get/head/post/put/del/patch/options/connect/trace`, plus `http.custom(verb, path)`. Query binds via inline `?k={var}`; headers via `{ headers: { 'X-Name': 'param' } }`.

## Result<T,E> return → s.result(ok, err)

OLD `async m(): Promise<Result<T, E>>` returning `Result.ok`/`Result.err` becomes a typed `returns`:

```ts
divide: method({ input: { a: z.number(), b: z.number() }, returns: s.result(z.number(), z.string()) }),
// handler:
divide({ a, b }) { return b === 0 ? Result.err('div by zero') : Result.ok(a / b); }
```

The failure travels as a value inside the success payload (same semantics as the decorator SDK). `ok(...)` / `err(...)` are `Result.ok(...)` / `Result.err(...)`.

## Config<T> / Secret<T> constructor params → config record

OLD passed `Config<AgentConfig>` (with nested `Secret<T>` fields) as a constructor parameter. NEW declares a `config` record on `defineAgent`; wrap any secret field (at any depth) in `s.secret(inner)`:

```ts
export const ConfigAgent = defineAgent({
  name: 'ConfigAgent',
  id: { name: z.string() },
  config: {
    greeting: z.string(),                  // local  → this.config.greeting : string (read fresh)
    apiKey: s.secret(z.string()),          // secret → this.config.apiKey : Secret<string>
    nested: z.object({ a: z.string(), c: s.secret(z.object({ d: z.string() })) }),
  },
  methods: { keyTail: method({ input: {}, returns: z.string() }) },
});

export const ConfigAgentImpl = ConfigAgent.implement({
  init: () => ({}),
  methods: {
    async keyTail() { return (await this.config.apiKey.get()).slice(-4); },   // Secret<T>.get() reveals fresh
  },
});
```

Local fields read their decoded value directly off `this.config`; secret fields are lazy log-safe `Secret<T>` handles — call `.get()` at the point of use, never log them. Only object schemas are flattened into nested config fields; unions/arrays/maps are read whole.

## save/loadSnapshot overrides → snapshotting option

OLD overrode `saveSnapshot()` / `loadSnapshot()` on the `BaseAgent` subclass. NEW is declarative on `defineAgent`:

```ts
// Typed, scoped: only the declared fields of `this` are serialized.
snapshotting: { state: z.object({ count: z.number() }), policy: { everyNInvocations: 5 } },
```

Policy: `'disabled'` (default) | `'default'` | `{ everyNInvocations: n }` | `{ periodicSeconds: n }`. An enabled policy without `state` needs a `snapshot: { save, load }` block on `.implement(...)`; without the block, the registration of the agent fails.

For fully custom bytes, supply a `snapshot` block on `.implement(...)` — `this` is the state:

```ts
Def.implement({
  init: () => ({ /* ... */ }),
  methods: { /* ... */ },
  snapshot: {
    save() { return new Uint8Array(/* serialize this */); },
    load(bytes) { /* restore this from bytes */ },
  },
});
```

Use method syntax for custom snapshot callbacks when they access state; arrow functions do not bind
the implementation's state as `this`.

## Current Replacements and Known Deltas

Use the current forms below and verify them against the SDK source rather than reconstructing the
removed decorator surface.

**Current forms:**
- **`readOnly` cache policies.** `@readonly({ cache: 'no-cache' | 'until-write' | { ttl } })` → `method({ readOnly: { cache: 'no-cache' | 'until-write' | { ttlNanos: <bigint> } } })`. Bare `readOnly: true` uses the `until-write` policy (the base default). The cache is always kept per caller, so there is no principal switch.
- **Config-on-RPC (`getWithConfig`).** Only a create takes overrides:
  `Agent.getWithConfig(id, overrides)` → `await Def.client.create(id, { keyed: true, config })`
  for the keyed agent of `id`, which rejects with `conflict` when that agent exists, or
  `await Def.client.create(id, { config })` for a new agent without a key. `upsert(id)` and
  `getById(agentId)` take no overrides. Secret overrides are rejected because secrets remain
  host-provisioned.
- **Cancelable / abortable RPC.** Pass `{ signal }` to an awaited client method, for example
  `await client.run(input, { signal })`; aborting withdraws a not-yet-started invocation on a
  best-effort basis. `await client.run.trigger(input)` and `await client.run.schedule(at, input)`
  resolve to an `Invocation` handle once the target accepted the invocation; its `.cancel()`
  withdraws it before it starts, and `Invocation.get(id, Def.methods.run)` rebuilds it from a
  stored ID. There are no `.abortable`, `.scheduleCancelable` or cancellation-token APIs.
- **The caller comes from the invocation context.** Every method handler receives the invocation context as its second argument, and `init` receives it as `ctx`: `ctx.caller.original` is the principal that started the call chain, and `ctx.caller.immediate` made this call. A `Principal` or `Caller` is a live value: it cannot be a method input, a result or part of a value type. To keep an identity as data, store `ctx.caller.original.ref`, a `PrincipalRef`, declared with `s.principalRef()`; compare with `equals`. The default snapshot cannot save a `PrincipalRef` value yet, so with it keep `ref.toString()` in a string field and parse it back with `PrincipalRef.parse` when you use it.

**Known remaining deltas (verify against `src/` before assuming this list is exhaustive):**
- **Custom snapshot is a bare `Uint8Array`.** No `{ data, mimeType }` return, no `application/json` vs `multipart/mixed` selection, and no automatic SQLite multipart part. `save` returns bytes, `load` takes bytes.
- **No mount-level header→id binding.** The mount only binds path `{var}` names to id fields; there is no header-to-id mapping on the mount (an endpoint-level `{ headers }` binding on a method DOES work).

If a decorator feature you need has no current equivalent, stop and flag it rather than inventing an API name — verify against `src/` and `src/host/` first.

## Migration checklist

1. Delete decorator imports and any `@golemcloud/golem-ts-typegen` usage.
2. Remove `experimentalDecorators` / `emitDecoratorMetadata` from `tsconfig.json`.
3. Convert each `@agent` class to `defineAgent({...})` + `.implement({...})`; constructor params → `id`; class fields → `init()` state.
4. Convert method signatures to `method({ input, returns })` with Standard Schema; `@description`/`@prompt`/`@readonly`/`@endpoint` → method options + `http.mount`.
5. Convert `Result<T,E>` returns to `s.result(ok, err)`.
6. Convert `Config`/`Secret` constructor params to a `config` record (`s.secret(...)` for secrets).
7. Convert `save/loadSnapshot` overrides to `snapshotting` (or `.implement({ snapshot })`).
8. Ensure every agent module is imported from `src/main.ts`.
9. Remove the old decorator/base/typegen dependencies and all compatibility wrappers.
10. Build the local SDK bundle and agent template, then point the application build at those local
    packages before verifying:

```shell
cd /path/to/golem/sdks/ts
npx pnpm install
npx pnpm run build
npx pnpm run build-agent-template
cd /path/to/migrated-application
GOLEM_TS_PACKAGES_PATH=/path/to/golem/sdks/ts/packages golem build --yes
```
