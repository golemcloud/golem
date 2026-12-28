# TypeScript tool streaming integration components

This application owns the TypeScript provider/caller pair used by the tool streaming integration
suite.

Build and copy both artifacts from this directory with:

```shell
GOLEM_TS_PACKAGES_PATH="$(cd ../../sdks/ts/packages && pwd)" ../../target/debug/golem-cli --preset release build --yes --skip-check --force-build
GOLEM_TS_PACKAGES_PATH="$(cd ../../sdks/ts/packages && pwd)" ../../target/debug/golem-cli --preset release exec copy
```

When the workspace target directory is redirected, resolve `golem-cli` through the workspace Cargo
metadata instead of assuming `../../target`.

<!-- golem-managed:guide:ts:start -->
<!-- Golem manages this section. Do not edit manually. -->

# Skills

This project includes coding-agent skills in `.agents/skills/`. Load a skill when the task matches its description.

**Activation cues for `golem.yaml` edits**: whenever a task involves editing `golem.yaml`, load `golem-edit-manifest` for the manifest schema, and also load the section-specific skill — `golem-add-env-vars` for `env`/`envDefaults`/`secretDefaults` changes, `golem-add-initial-files` for `files:` blocks, `golem-profiles-and-environments` for `presets`/environment-scoped sections, `golem-manage-plugins` for `plugins:` entries, `golem-configure-api-domain` for `httpApi`, and `golem-configure-mcp-server` for `mcp`.

| Skill | Description |
|-------|-------------|
| `golem-cloud-account-setup` | Setting up a Golem Cloud account — authentication, cloud profiles, API tokens, and first cloud deployment |
| `golem-new-project` | Creating a new Golem application project with `golem new` |
| `golem-add-component` | Adding a new component or agent templates to an existing application |
| `golem-edit-manifest` | Editing the Golem Application Manifest (golem.yaml) |
| `golem-build` | Building a Golem application with `golem build` |
| `golem-troubleshoot-build` | Troubleshooting Golem build failures and manifest (golem.yaml) configuration |
| `golem-deploy` | Deploying a Golem application with `golem deploy` |
| `golem-local-dev-server` | Starting, configuring, and debugging the local Golem development server with `golem server` |
| `golem-rollback` | Rolling back a Golem deployment to a previous revision or version |
| `golem-redeploy-agents` | Redeploying existing agents by deleting and recreating them |
| `golem-add-agent-ts` | Adding a new TypeScript agent type with `defineAgent` / `.implement` |
| `golem-add-npm-package` | Adding an npm package dependency to a TypeScript Golem project |
| `golem-configure-durability-ts` | Choosing between durable and ephemeral agents |
| `golem-stateless-agent-ts` | Creating ephemeral (stateless) agents with a fresh instance per invocation |
| `golem-annotate-agent-ts` | Adding `description` / `promptHint` annotations to agents and methods |
| `golem-mark-read-only-ts` | Marking methods `readOnly` for a side-effect-free guarantee and result caching |
| `golem-add-config-ts` | Adding typed configuration to a TypeScript agent |
| `golem-add-secret-ts` | Adding secrets (`s.secret`, `Secret<T>`) to TypeScript agents |
| `golem-call-another-agent-ts` | Calling another agent and awaiting the result over RPC through a definition client |
| `golem-agent-reflection` | Choosing reflection levels and identity lookup behavior |
| `golem-agent-reflection-ts` | Discovering and calling agents through runtime reflection |
| `golem-call-from-external-ts` | Calling agents from external Node.js apps using generated bridge SDKs |
| `golem-fire-and-forget-ts` | Triggering an agent invocation without waiting for the result (`.trigger`) |
| `golem-parallel-workers-ts` | Fan out work to multiple parallel agents and collect results |
| `golem-schedule-future-call-ts` | Scheduling a future agent invocation (`.schedule`) |
| `golem-recurring-task-ts` | Recurring (cron-like) tasks via self-scheduling |
| `golem-wait-for-external-input-ts` | Waiting for external input using Golem promises (human-in-the-loop) |
| `golem-add-webhook-ts` | Creating and awaiting webhooks for webhook-driven external APIs |
| `golem-multi-instance-agent-ts` | Creating multiple agents with the same constructor parameters as agents without a key |
| `golem-add-transactions-ts` | Saga-pattern transactions with compensation |
| `golem-add-http-endpoint-ts` | Exposing an agent over HTTP with mount paths and endpoints |
| `golem-http-params-ts` | Mapping path, query, header, and body parameters for HTTP endpoints |
| `golem-add-http-auth-ts` | Enabling authentication on HTTP endpoints |
| `golem-add-cors-ts` | Configuring CORS allowed origins for HTTP endpoints |
| `golem-configure-api-domain` | Configuring HTTP API domain deployments and security schemes in golem.yaml |
| `golem-configure-mcp-server` | Configuring MCP (Model Context Protocol) server deployments in golem.yaml |
| `golem-manage-plugins` | Managing Golem plugins via golem.yaml or CLI |
| `golem-custom-snapshot-ts` | Enabling snapshotting and custom snapshot save/load functions |
| `golem-retry-policies-ts` | Configuring semantic retry policies |
| `golem-quota-ts` | Adding resource quotas (rate limiting, capacity, concurrency) |
| `golem-permission-card-ts` | Managing permission cards: wallet, derive, inspect, revoke, install, and scope cards on RPC calls |
| `golem-add-postgres-ts` | Connecting to PostgreSQL with `golem:rdbms/postgres` |
| `golem-add-mysql-ts` | Connecting to MySQL with `golem:rdbms/mysql` |
| `golem-add-ignite-ts` | Connecting to Apache Ignite 2 with `golem:rdbms/ignite2` |
| `golem-add-llm-ts` | Adding LLM and AI capabilities using golem-ai libraries |
| `golem-make-http-request-ts` | Making outgoing HTTP requests from agent code with `fetch` |
| `golem-file-io-ts` | Reading and writing files from agent code |
| `golem-logging-ts` | Adding logging to a TypeScript agent (`console.log` / `wasi:logging`) |
| `golem-enable-otlp-ts` | Enabling the OpenTelemetry (OTLP) plugin for a TypeScript agent |
| `golem-profiles-and-environments` | CLI profiles, app environments, and component presets |
| `golem-add-env-vars` | Defining environment variables for agents in golem.yaml and via CLI |
| `golem-add-initial-files` | Adding initial files to agent filesystems via golem.yaml |
| `golem-create-agent-instance-ts` | Creating a new agent instance with `golem agent create` or `golem agent upsert` |
| `golem-invoke-agent-ts` | Invoking a Golem agent method from the CLI |
| `golem-trigger-agent-ts` | Triggering a fire-and-forget invocation from the CLI |
| `golem-schedule-agent-ts` | Scheduling a future invocation from the CLI |
| `golem-interactive-repl-ts` | Using the Golem REPL for interactive testing and scripting |
| `golem-view-agent-logs` | Viewing agent logs and output via streaming |
| `golem-view-agent-files` | Listing files in an agent's virtual filesystem |
| `golem-list-and-filter-agents` | Listing and querying agents with filters |
| `golem-get-agent-metadata` | Checking agent metadata and status |
| `golem-debug-agent-history` | Querying the operation log |
| `golem-undo-agent-state` | Reverting agent state by undoing operations |
| `golem-resume-agent` | Resuming a Golem agent |
| `golem-test-crash-recovery` | Simulating a crash on an agent for testing crash recovery |
| `golem-integration-test-setup` | Setting up a dedicated Golem environment for integration testing |
| `golem-cancel-queued-invocation` | Canceling a pending (queued) invocation on an agent |
| `golem-delete-agent` | Deleting an agent instance |

# Golem Application Development Guide (TypeScript)

## Overview

This is a **Golem Application** — a distributed computing project. TypeScript components are bundled and executed on the Golem platform, which provides durable execution, persistent state, and agent-to-agent communication.

Key concepts:
- **Component**: A deployable unit built from your TypeScript sources, defining one or more agent types
- **Agent type**: Declared with `defineAgent({ ... })` and given behaviour with `.implement({ ... })` from `@golemcloud/golem-ts-sdk`
- **Agent (worker)**: A running instance of an agent type, identified by its agent ID (a UUID), with persistent state

The SDK is schema-driven: method inputs and return values are described with [Standard Schema](https://standardschema.dev/) values. **Zod** is used throughout these examples; **Valibot** and **ArkType** also work (any Standard Schema vendor). There are no classes and no decorators.

## Agent Fundamentals

- Every agent is identified by its **agent ID**. A keyed agent also has a **key**: the agent type and its `id` record values (the constructor parameters). There is at most one keyed agent per key, and `upsert` returns it. An agent created without a key is reachable only by its ID.
- Agents are **durable by default** — state persists across invocations, failures, and restarts.
- Invocations are processed **sequentially in a single thread** — no concurrency within a single agent, no locks needed.
- Agents can **spawn / call other agents** via **RPC** (see Calling Other Agents).
- A keyed agent is created implicitly by `upsert` or by the first invocation by key — no separate creation step needed.
- **Futures cannot outlive invocations** — every `Promise` started during an invocation must be `await`ed before the handler returns; do not store unresolved promises in state to poll them from a later invocation.

## Durability & Automatic Retries

Golem **automatically retries** retryable host-operation failures using durable execution and the applicable retry policy. **Do not add manual retry loops, `while` retry patterns, or backoff utilities around host operations** — let Golem apply the retry policy. The default retry policy applies when no user-defined policy matches.

Retryable failures in outgoing HTTP requests (`fetch`), RPC calls between agents, and database / storage calls (`golem:rdbms/*`, keyvalue, blobstore) are handled transparently. A method's thrown error or rejected promise fails only that invocation, without automatic retry or rollback. Earlier mutations remain, and a durable agent can run its next invocation. Constructor errors and actual Wasm traps remain agent-fatal. Sagas compensate caught failures in reverse order; partial rollback retains both failures. Recovery repairs eligible incomplete calls at their original `Start`. New saga attempts append history without rewinding; after complete rollback, infallible sagas use the bounded host policy and durable backoff. Exhaustion and policy errors retain the original failure.

Only customize when the *strategy* needs to change — see `golem-retry-policies-ts`.

## Project Structure

```
golem.yaml                     # Golem Application Manifest
package.json                   # npm dependencies (zod, etc.)
tsconfig.json                  # moduleResolution: "bundler"
src/
  main.ts                      # Entrypoint: imports each agent module for its side effects
  <agent-name>.ts              # Agent definition (defineAgent) + implementation (.implement)
golem-temp/                    # Build artifacts (gitignored)
```

`src/main.ts` must import every agent module for side effects (`import './counter-agent.js';`). `defineAgent` / `.implement` register the agent at module-load time, so importing the module is enough for discovery — nothing needs to be exported for the runtime.

## Prerequisites

- Node.js
- Golem CLI (`golem`): download from https://github.com/golemcloud/golem/releases

## Defining an Agent

`defineAgent(...)` declares the contract; `.implement(...)` supplies handlers whose `this` is bound to the state returned by `init`.

```typescript
import { z } from 'zod';
import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

export const Counter = defineAgent({
  name: 'Counter',                  // wire-level agent type name
  id: { name: z.string() },         // identity record → constructor parameters
  methods: {
    value: method({ input: {}, returns: z.number() }),
    add: method({ input: { by: z.number() }, returns: z.number() }),
    reset: method({ input: {}, returns: z.void() }),
  },
});

export const CounterImpl = Counter.implement({
  init: () => ({ count: 0 }),       // returns the initial state; `this` is bound to it
  methods: {
    value() { return this.count; },
    add({ by }) { this.count += by; return this.count; },
    reset() { this.count = 0; },
  },
});
```

## Methods

`method({ input, returns, readOnly?, description?, promptHint?, http? })`:

- `input` is a record of one Standard Schema per named parameter; the handler receives them as a single destructured object. An empty `input: {}` means a no-argument handler.
- `returns` is the success-value schema; use `z.void()` for no return value.
- `readOnly: true` marks a side-effect-free method (result caching, HTTP cache headers). It is **boolean only**.
- `description` / `promptHint` add discovery metadata for AI/LLM tooling.

## Schemas & the `s` markers

Standard Schema covers ordinary shapes (`z.string()`, `z.number()` = f64, `z.boolean()`, `z.object({...})`, `z.array(...)`, `z.enum([...])`). **TypeScript enums are not supported — use `z.enum([...])`.**

For WIT types Standard Schema cannot express on its own, import the vendor-neutral marker namespace `s`:

```typescript
import { s } from '@golemcloud/golem-ts-sdk';

s.u8() s.u16() s.u32() s.u64()   // sized integers (u64/s64/durations use bigint)
s.s8() s.s16() s.s32() s.s64() s.f32()
s.char() s.datetime() s.duration() s.url() s.bytes()   // s.bytes() ↔ Uint8Array
s.int32Array() s.float64Array() /* …other typed arrays… */
s.secret(z.string())             // a secret config field (see Config & Secrets)
s.result(okSchema, errSchema)    // a typed result<ok, err> return (see Typed Errors)
```

## State

State lives entirely in the object returned by `init()` and is read/written through `this` in the handlers — there are no class fields. `init` receives an `InitContext` (`{ id, config, caller }`); each handler receives the invocation context as its second argument (`ctx.caller` is who called), and `this` also carries SDK helpers `getId()` (the agent's `AgentId`) and `config`.

```typescript
export const HttpAgentImpl = HttpAgent.implement({
  init: ({ id }) => ({ name: id.name }),
  methods: { hello({ who }) { return `Hello, ${who}! (from ${this.name})`; } },
});
```

## Typed Errors

Return a WIT `result<ok, err>` by setting `returns: s.result(ok, err)`, and return `Result.ok(...)` / `Result.err(...)`. The failure travels as a value inside the success payload (the caller receives a decoded `Result`).

```typescript
import { defineAgent, method, s, Result } from '@golemcloud/golem-ts-sdk';

divide: method({ input: { a: z.number(), b: z.number() }, returns: s.result(z.number(), z.string()) }),
// handler:
divide({ a, b }) { return b === 0 ? Result.err('div by zero') : Result.ok(a / b); }
```

## HTTP

Declare an HTTP surface with `http.mount(...)` on `defineAgent` and per-method `http` endpoints. Mount `{var}` names bind to `id` fields; endpoint `{var}` names bind to method inputs — both are checked at compile time (template-literal typed).

```typescript
import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';

export const TaskAgent = defineAgent({
  name: 'TaskAgent',
  id: { name: z.string() },
  http: http.mount('/task-agents/{name}', { cors: ['*'] }),   // also: { auth: true }
  methods: {
    createTask: method({ input: { title: z.string() }, returns: Task, http: http.post('/tasks') }),
    getTasks:   method({ input: {}, returns: z.array(Task), http: http.get('/tasks') }),
    complete:   method({ input: { id: z.number() }, returns: Task.nullable(), http: http.post('/tasks/{id}/complete') }),
  },
});
```

Query binding uses the inline `?key={var}` template (e.g. `http.get('/hello?who={who}')`); header binding uses `{ headers: { 'X-Name': 'who' } }`. Verbs: `http.get/head/post/put/del/patch/options/connect/trace` and `http.custom(verb, path)`.

## Config & Secrets

Declare a single `config` record on `defineAgent`. Any field (at any depth) wrapped in `s.secret(inner)` is a secret; every other field is a plain local value. `this.config` is statically typed: local fields read their value fresh on each access, secret fields yield a lazy `Secret<T>` handle — `await secret.get()` reveals the plaintext. **Never log a secret; `await .get()` fresh at the point of use.**

```typescript
export const ConfigAgent = defineAgent({
  name: 'ConfigAgent',
  id: { name: z.string() },
  config: {
    greeting: z.string(),               // local → string
    apiKey: s.secret(z.string()),       // secret → Secret<string>
  },
  methods: {
    greet:   method({ input: { who: z.string() }, returns: z.string() }),
    keyTail: method({ input: {}, returns: z.string() }),
  },
});

export const ConfigAgentImpl = ConfigAgent.implement({
  init: () => ({}),
  methods: {
    greet({ who }) { return `${this.config.greeting}, ${who}!`; },
    async keyTail() { return (await this.config.apiKey.get()).slice(-4); },
  },
});
```

Config values are provisioned via `golem.yaml` (`env`/`envDefaults`/`secretDefaults`) and the CLI. See `golem-add-config-ts` and `golem-add-secret-ts`.

## Calling Other Agents (RPC)

Every agent definition exposes a `.client` factory. Use `await .upsert(id)` for the keyed agent of the constructor parameters (created when it is missing), `await .create(id, { keyed, config, env })` to create a new agent (without `keyed`, it has no key and a new agent ID; with `keyed`, an existing keyed agent rejects with a `conflict` error), or `await .getById(agentId)` to address an existing agent by its ID (an unknown ID rejects with `not-found`). `await client.agentId()` returns a durable client's agent ID. An ephemeral agent offers only `.upsert(id)`. `await client.m(input, { signal })` invokes; aborting `signal` drops the call, and the target withdraws it if it has not started. `await client.m.trigger(input)` starts the call without awaiting its result, and `await client.m.schedule(at, input)` enqueues it for later; both return an `Invocation` handle with `id`, `status()`, `awaitResult({ signal })`, and `cancel()`. Rebuild a handle from a stored ID with `Invocation.get(id, Counter.methods.add)`. The ID only locates the invocation: only its starter or a manager can observe or cancel it. Dropping the handle or aborting its await only detaches. `cancel()` withdraws a call that has not started, and records a cancel request for a running call, which its code observes. `trigger` and `schedule` reject methods with streams and never send a scope card.

```typescript
import { Counter } from './counter-agent.js';

const counter = await Counter.client.upsert({ name: 'c1' });
const next = await counter.add({ by: 5 });
const started = await counter.add.trigger({ by: 1 });
const total = await started.awaitResult();
```

## Snapshotting

Opt in with the `snapshotting` option on `defineAgent`. Give it `{ policy, state }` where `state` is a schema so **only the schema-declared fields** of `this` are serialized (typed + scoped):

```typescript
snapshotting: { state: z.object({ count: z.number() }), policy: { everyNInvocations: 5 } },
```

Policy is `'disabled'` (default) | `'default'` | `{ everyNInvocations: n }` | `{ periodicSeconds: n }`. An enabled policy without `state` needs a `snapshot: { save, load }` block on `.implement(...)` (`save` returns `Uint8Array`, `load` restores from it); without the block, the registration of the agent fails. With `state`, a `snapshot` block with both functions gives full control over the bytes. See `golem-custom-snapshot-ts`.

## Durability Primitives

Host helpers, importable from `@golemcloud/golem-ts-sdk`:

- `durable(spec, request, body)` — run a synchronous non-deterministic side effect once, persist its typed result, and replay (not re-run) it on recovery. Uses `FunctionType` for the commit/replay policy. `durableAsync(spec, request, body)` does the same for a body that awaits.
- Sagas — `compensable(run, compensate)` steps composed with `fallibleSaga(...)` / `infallibleSaga(...)` for transactional compensation.
- Promises (human-in-the-loop) — `createPromise()`, `await awaitPromise(id)`, `completePromise(id, bytes)`.

**Custom durable operations.** A `durable` body is synchronous; a body that returns a promise
throws a `TypeError`. `durableAsync` runs its body in its own scope: host calls after an `await`,
and in timers and callbacks that the body registers, belong to the operation, and concurrent
operations (for example in `Promise.all`) stay apart. An operation finishes only after the
operations that started inside it have settled. Await or join the work that the body starts:
detached work that runs after the operation finished belongs to the enclosing operation or to the
invocation, not to the finished operation.

## Available Libraries

- `@golemcloud/golem-ts-sdk` — the agent framework, schema markers, host helpers, typed keyvalue / blobstore / rdbms / websocket surfaces.
- `zod` (default), or `valibot` / `arktype` — Standard Schema vendors.
- Node built-ins where supported (e.g. `node:sqlite`'s `DatabaseSync` for an embedded DB).
- `fetch` for outgoing HTTP; `console.log` for logging (visible via `golem agent stream`).

## Key Constraints

- The TypeScript SDK has **no classes and no decorators**. `tsconfig.json` uses `"moduleResolution": "bundler"`.
- `z.number()` maps to WIT `f64`; use the `s.*` integer markers for sized ints, and `bigint` for 64-bit values.
- TypeScript enums are unsupported — use `z.enum([...])`.
- Every agent module must be imported from `src/main.ts`.
- `golem-temp/` is a gitignored build artifact — do not edit files there.

## Build, Deploy, and Invoke

```shell
golem build                                  # Bundle + build the component(s)
golem deploy                                 # Build and deploy
golem agent invoke <agent-id> <method> ...   # Invoke a method (see golem-invoke-agent-ts)
golem agent stream <agent-id>                # Stream an agent's logs
```

## Running Golem CLI commands non-interactively

The `golem` CLI prompts for confirmation before mutating changes. In non-interactive contexts (CI, scripts, coding agents) **always pass `--yes` (or `-y`)** to mutating commands:

```shell
golem build --yes
golem deploy --yes
golem new --yes --template ts <APPLICATION_PATH>
golem agent update --yes <AGENT>
```

If you see `This action requires confirmation, but the current shell is non-interactive.` followed by `Failed to build application`, re-run the same command with `--yes`.

## Documentation

- App manifest reference: https://learn.golem.cloud/app-manifest
- Full docs: https://learn.golem.cloud
- Standard Schema: https://standardschema.dev
<!-- golem-managed:guide:ts:end -->
