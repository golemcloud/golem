# Golem Application Development Guide (MoonBit)

## Overview

This is a **Golem Application** — a distributed computing project targeting WebAssembly (WASM). Components are compiled to WASM using the MoonBit compiler and executed on the Golem platform, which provides durable execution, persistent state, and agent-to-agent communication.

Key concepts:
- **Component**: A WASM module compiled from MoonBit, defining one or more agent types
- **Agent type**: A struct annotated with `#derive.agent`, defining the agent's API via its public methods
- **Agent (worker)**: A running instance of an agent type, identified by constructor parameters, with persistent state

## Agent Fundamentals

- Every agent has an opaque **agent ID** (a UUID that Golem issues). An agent reached through `upsert` is the **keyed** agent of its constructor parameter values — two upserts with the same parameters reach the same agent; `create` without `keyed` makes a new agent with a new ID
- Agents are **durable by default** — their state persists across invocations, failures, and restarts
- Invocations **overlap cooperatively by default**. Another invocation can access shared state while a method waits. Use `#derive.agent(serial)` for serial admission or `@actors.Mutex` to protect shared state across waits
- Agents can **spawn other agents** and communicate with them via **RPC** (see Agent-to-Agent Communication)
- An agent is created implicitly on first invocation — no separate creation step needed

## Project Structure

```
golem.yaml                        # Root application manifest
moon.mod                          # Module name, imports and preferred_target = "wasm"
../moon.work                      # Local SDK, tools and example module directories
moon.pkg                          # Root package config
golem_moonbit_examples/           # Component package (each becomes a WASM component)
  moon.pkg                        # Package config (imports, foreign_library, link exports)
  counter.mbt                     # Counter agent definition
  task_manager.mbt                # TaskManager agent + custom types
  multimodal_agent.mbt            # VisionAgent with multimodal input
  rpc_example.mbt                 # RPC agent-to-agent example
  golem_reexports.mbt             # Generated — re-exports WASM entry points from SDK
  golem_agents.mbt                # Generated — agent registration and RawAgent dispatch
  golem_derive.mbt                # Generated — serialization impls for custom types
  golem_clients.mbt               # Generated — RPC client stubs for all agents
wit/                              # WIT definitions (shared with SDK)
golem-temp/                       # Build artifacts (gitignored)
```

## Prerequisites

- MoonBit toolchain (`moon`): https://docs.moonbitlang.com
- Golem CLI (`golem`) version 1.5.x: https://github.com/golemcloud/golem/releases
- `wasm-tools`: https://github.com/bytecodealliance/wasm-tools

## Building

```shell
golem build -L                   # Build with the local (debug) preset
golem build -E cloud             # Build with the cloud (release) preset
golem build -L -P release        # Build with an explicit preset override
```

The build pipeline runs codegen (`reexports` + `agents`), then `moon build --target wasm`, then `wasm-tools component embed` and `component new`, then generates and composes the agent wrapper. Output goes to `golem-temp/`.

Do NOT run `moon build` directly — always use `golem build` which orchestrates the full pipeline including code generation and WASM component linking.

## Deploying and Running

```shell
golem server run                 # Start local Golem server (in a separate terminal)
golem deploy -L -Y               # Deploy all components to local server
golem deploy -L --reset -Y       # Deploy and delete all previously created agents
golem deploy -L -P release -Y   # Deploy with release preset to local
```

**WARNING**: `golem server run --clean` deletes all existing state (agents, data, deployed components). Never run it without explicitly asking the user for confirmation first.

After starting the server, components must be deployed with `golem deploy` before agents can be invoked. When iterating on code changes, use `golem deploy --reset` to delete all previously created agents — without this, existing agent instances continue running with the old component version. This is by design: Golem updates do not break existing running instances.

The `-Y` flag auto-confirms prompts. The `-L` flag selects the `local` environment defined in `golem.yaml`.

## Name Mapping

All MoonBit identifiers are used **as-is** (matching the source code) when used externally in CLI commands, Rib scripts, REPL, and agent IDs:

- **Agent type names**: `Counter` → `Counter`, `TaskManager` → `TaskManager` (PascalCase)
- **Method names**: `get_value` → `get_value`, `add_task` → `add_task` (snake_case)
- **Record field names**: `field_name` → `field_name`
- **Enum/variant case names**: `High` → `High`, `Low` → `Low` (PascalCase)

## Testing Agents

### Using `golem agent invoke`

Invoke agent methods directly from the CLI. Use `golem component get -L <component>` to see available agent types and their method signatures with expected parameter types.

```shell
# View component's agent types and methods:
golem component get -L 'golem:moonbit-examples'

# Method name format: golem:agent-guest/<AgentType>.{method_name}
# Agent type names are PascalCase, method names are snake_case

# Counter agent — increment, then get value:
golem agent invoke -L 'Counter("my-counter")' \
  'golem:agent-guest/Counter.{increment}'
golem agent invoke -L 'Counter("my-counter")' \
  'golem:agent-guest/Counter.{get_value}'

# Counter — decrement:
golem agent invoke -L 'Counter("my-counter")' \
  'golem:agent-guest/Counter.{decrement}'

# TaskManager — add a task (record argument, positional fields):
golem agent invoke -L 'TaskManager()' \
  'golem:agent-guest/TaskManager.{add_task}' \
  '("my task",v2,s("a description"))'

# TaskManager — get all tasks:
golem agent invoke -L 'TaskManager()' \
  'golem:agent-guest/TaskManager.{get_tasks}'

# TaskManager — filter by priority (enum argument):
golem agent invoke -L 'TaskManager()' \
  'golem:agent-guest/TaskManager.{get_by_priority}' 'v2'

# Fire-and-forget (enqueue without waiting for result):
golem agent invoke -L --enqueue 'Counter("my-counter")' \
  'golem:agent-guest/Counter.{increment}'

# With idempotency key:
golem agent invoke -L --idempotency-key 'unique-key-123' \
  'Counter("my-counter")' 'golem:agent-guest/Counter.{increment}'
```

**Note**: Methods returning `Unit` (void) will show `error: Agent result is not a single return value` — this is a cosmetic CLI display issue; the invocation itself succeeds.

### Using the REPL

```shell
golem repl -L                    # Interactive Rib scripting REPL
```

In the REPL, use source-code names:
```rib
let agent = Counter("my-counter")
agent.increment()
agent.get_value()
```

## Value Encoding for CLI Arguments

Arguments passed to `golem agent invoke` use a **compact positional encoding**. Use `golem component get -L <component>` to see the TypeScript-like type signatures and then encode values as follows:

### Encoding Rules

| Type | Encoding | Example |
|---|---|---|
| `string` | Double-quoted | `"hello world"` |
| `bool` | `true` / `false` | `true` |
| Numbers (`u8`, `u32`, `s32`, etc.) | Literal | `42`, `-7` |
| `list<T>` (`Array[T]`) | Square brackets | `[1, 2, 3]` |
| `option<T>` (Some) | `s(value)` | `s("hello")`, `s(42)` |
| `option<T>` (None) | `n` | `n` |
| `enum` (unit variants) | `v<index>` (0-based) | `v0`, `v1`, `v2` |
| `record` (struct) | `(field1,field2,...)` positional | `("my task",v2,s("desc"))` |
| `variant` (enum with data) | TBD | |

**Enum index mapping**: Enum cases are indexed in declaration order starting from 0. For `enum Priority { Low, Medium, High }`: `v0` = Low, `v1` = Medium, `v2` = High.

**Records are positional**: Fields are encoded in declaration order without names. For `struct TaskInfo { title: String, priority: Priority, description: String? }`: `("my task",v2,s("description"))`.

**Output format**: Results are displayed in TypeScript-like syntax (e.g., `{ title: "my task", priority: "High", description: "a description" }` for records, `undefined` for None).

## Defining Agents

Agents are defined using `#derive.agent` on a struct. The struct holds the agent's state, a `::new` constructor creates instances, and public methods define the API:

```moonbit
/// Counter agent in MoonBit
#derive.agent
struct Counter {
  name : String
  mut value : UInt64
}

/// Creates a new counter with the given name
fn Counter::new(name : String) -> Counter {
  { name, value: 0 }
}

/// Increments the counter
pub fn Counter::increment(self : Self) -> Unit {
  self.value += 1
}

/// Returns the current value of the counter
pub fn Counter::get_value(self : Self) -> UInt64 {
  self.value
}
```

Component packages use `pkgtype(kind: "foreign_library")` without `fn main`. Multiple agents can coexist in the same package — each gets registered in the generated `fn init` block, which runs at instantiation through the Wasm start section.

### Ephemeral Agents

By default agents are durable (state persists indefinitely). For stateless per-invocation agents, pass `"ephemeral"` to the annotation:

```moonbit
#derive.agent("ephemeral")
struct StatelessAgent {
  // ...
}
```

### Custom Types

All parameter and return types must have serialization impls. For custom types, use `#derive.golem_schema`:

```moonbit
/// Priority level for tasks
#derive.golem_schema
pub(all) enum Priority {
  Low
  Medium
  High
} derive(Eq)

/// Information about a task
#derive.golem_schema
pub(all) struct TaskInfo {
  title : String
  priority : Priority
  description : String?
}
```

`#derive.golem_schema` supports:
- **Structs** (records) — all fields serialized by name
- **Simple enums** (all-unit variants) — serialized as WIT enums
- **Variant enums** (with payloads) — serialized as WIT variants

### Method Annotations

```moonbit
#derive.agent
struct MyAgent {
  // ...
}

fn MyAgent::new() -> MyAgent { ... }

/// Description appears in the agent's metadata
#derive.prompt_hint("Increment the counter by one")
pub fn MyAgent::increment(self : Self) -> UInt64 {
  // ...
}
```

Available annotations:
- `#derive.prompt_hint("...")` — adds a prompt hint to the method's agent definition
- Doc comments (`///`) on structs, constructors, and methods are extracted as descriptions

### Multimodal Types

For agents that accept mixed-modality input (text, images, etc.), use `#derive.multimodal`:

```moonbit
#derive.multimodal
pub(all) enum TextOrImage {
  Text(String)
  Image(Bytes)
}

#derive.agent
struct VisionAgent {
  mut count : UInt64
}

fn VisionAgent::new() -> VisionAgent { { count: 0 } }

/// Analyze multimodal input
pub fn VisionAgent::analyze(
  self : Self,
  input : @multimodal.Multimodal[TextOrImage],
) -> String {
  // Process mixed text and image items via input.items
}
```

A multimodal value is encoded in the new schema model as a `list<variant>` whose
list node carries `role = multimodal`. `@multimodal.Multimodal[T]` is an ordinary
schema type — it may be a direct method parameter or return type (mixed with
other regular parameters), but it cannot be nested inside `Option`/`Array`/
`Result`/tuples or inside a `#derive.golem_schema` payload.

### Logging and Tracing

Use the SDK's `@logging` and `@context` packages:

```moonbit
let logger : @logging.Logger = @logging.with_name("my-agent")

pub fn MyAgent::do_work(self : Self) -> Unit {
  logger.info("Starting work")
  @context.with_span(
    "my_agent.do_work",
    attributes=[("key", "value")],
    fn(_span) {
      logger.debug("Inside span")
      // ... actual work ...
    },
  )
}
```

Logs are visible via `golem agent stream`.

## Agent-to-Agent Communication (RPC)

The `agents` code generation tool auto-generates a `<AgentName>Client` struct for calling agents remotely. Each method gets these variants:

- `method(args)` — async call that awaits the result
- `trigger_method(args)` — async; returns an `@rpc.Invocation[T]` handle once the target has accepted the invocation, without waiting for it to run
- `schedule_method(scheduled_at, args)` — async; schedules the invocation and returns its handle, which can `cancel()` it until it starts
- `get_method_invocation(id)` — rebuilds the handle from the ID that `trigger_method` or `schedule_method` returned

The handle's ID only locates the invocation: only the caller that started it, or a manager, may observe or cancel it. Dropping a handle only detaches; `cancel()` on a running invocation records a cancel request, which its code observes.

```moonbit
// Awaited call — use an async method and scoped_upsert for automatic cleanup
pub async fn call_counter() -> UInt64 {
  CounterClient::scoped_upsert("my-counter", async fn(counter) {
    counter.increment()
    counter.increment()
    counter.get_value()
  })
}

// Fire-and-forget: drop the handle without waiting
pub async fn bump_counter() -> Unit {
  let counter = CounterClient::upsert("my-counter")
  defer counter.drop()
  counter.trigger_increment().drop()
}

// Manual lifecycle management in an async function
pub async fn read_counter() -> UInt64 {
  let counter = CounterClient::upsert("my-counter")
  defer counter.drop()
  counter.increment()
  counter.get_value()
}

// Create a new agent without a key (one more instance with the same
// constructor parameters), and later reconnect to it by its ID
pub async fn create_counter() -> @schema.AgentId {
  let counter = CounterClient::create("my-counter", env=[("MODE", "test")])
  defer counter.drop()
  let id = counter.agent_id()
  let same = CounterClient::get_by_id(id)
  defer same.drop()
  id
}

// Keyed create fails with `@types.RpcError::Conflict` when the keyed
// agent already exists
pub async fn create_keyed_counter() -> Unit {
  let counter = CounterClient::create("my-counter", keyed=true) catch {
    @types.RpcError::Conflict(_) => return
    error => raise error
  }
  counter.drop()
}
```

Avoid RPC cycles (A calls B calls A) — use `trigger_` to break deadlocks.
Awaited calls use P3 component-model futures and suspend the current task instead of polling a P2
`Pollable`.

## Durability Features

Golem provides **automatic durable execution** — all agents are durable by default without any special code. State is persisted via an oplog (operation log) and agents survive failures, restarts, and updates transparently.

Custom durability is an advanced library-author feature, not an application tuning control. When a
library must represent raw host effects as one durable operation, use `@api.durable` or
`@api.durable_async`. The SDK evaluates the body only for a live invocation, persists its typed
response, and returns that response without evaluating the body during replay. If the body remains
unfinished, recovery retries the whole custom operation, so repeated attempts must be safe through
the correct operation type, an external idempotency key, or a transaction.

**Custom durability scopes follow the task that runs the body.** Both combinators support nested
calls, and `durable_async` bodies may run concurrently with other tasks of the same invocation:
while a body waits, sibling tasks, their ordinary host calls, and other custom operations with the
same name and request are not attributed to it. A task spawned inside a body, including a stream or
future producer, runs in that body's scope. Join every task spawned in a body before it returns,
for example with a `@async_core.with_task_group` opened inside the body. A task spawned in a body
that is still running when the body returns is cancelled, and the combinator raises
`@api.DurabilityError::TaskOutlivedScope`; `@api.durable` runs a synchronous body, so any task it
spawns gives this error. On success, `durable_async` waits for the stream and future producers its
body started. When the body fails or is cancelled, the combinator cancels the tasks and producers
of the scope and propagates the error at once. A producer that does not end at cancellation, such
as a future producer that waits for a value the body never supplied, keeps the scope open until it
ends; an agent invocation that returns while a scope is still open fails. Agent invocations
overlap by default. Use `#derive.agent(serial)` for serial admission or an await-safe mutex
to protect shared state across waits.

## Environments and Build Presets

The `golem.yaml` defines two environments:

- **local** — uses `golem server run` on localhost, selects the `debug` build preset
- **cloud** — uses Golem Cloud, selects the `release` build preset

Both presets run the same build pipeline but differ in `moon build` optimization level. You can override the preset with `-P <preset>`.

## Application Manifest (golem.yaml)

The root `golem.yaml` defines:
- `app`: application name
- `environments`: server and preset mappings for local/cloud
- `componentTemplates`: build pipeline templates (codegen → moon build → wasm-tools)
- `components`: maps component names to templates

The build pipeline for each component:
1. Run `reexports` codegen (generates `golem_reexports.mbt`, updates `moon.pkg` link section)
2. Run `agents` codegen (generates `golem_agents.mbt`, `golem_derive.mbt`, `golem_clients.mbt`)
3. `moon build --target wasm`
4. `wasm-tools component embed` (adds WIT type info, with `--encoding utf16`)
5. `wasm-tools component new` (creates Component Model WASM)

The agent wrapper generation and composition is handled automatically by the Golem CLI.

## Debugging

```shell
golem agent get -L '<agent-id>'          # Check agent state
golem agent stream -L '<agent-id>'       # Stream live logs
golem agent oplog -L '<agent-id>'        # View operation log
golem agent invoke -L '<agent-id>' 'method' args   # Invoke method directly
```

## Key Constraints

- Target is **WASM only** — no native system calls, threads, or platform-specific code
- String encoding is **UTF-16** (MoonBit's native format)
- All agent method parameters are passed by value
- All custom types need `#derive.golem_schema` (which generates `@schema.IntoSchema` / `@schema.FromSchema` impls)
- Do NOT manually edit generated files (`golem_reexports.mbt`, `golem_agents.mbt`, `golem_derive.mbt`, `golem_clients.mbt`)
- Do NOT manually edit files in `wit/` directories — they are managed by the SDK
- `golem-temp/` and `_build/` are gitignored build artifacts
- Component packages use `pkgtype(kind: "foreign_library")` and must not contain `fn main`
- Multiple agents can coexist in the same package

## Coding Convention

- MoonBit code is organized in block style, each block is separated by `///|`; the order of blocks is irrelevant
- Follow existing naming: `snake_case` for functions/values, `UpperCamelCase` for types/enums
- Keep deprecated blocks in a file called `deprecated.mbt`

## Tooling

- `moon fmt` — format code
- `moon check --target wasm` — type-check (must target WASM)
- `moon test` — run tests; use `moon test --update` to update snapshots
- `moon info` — regenerate `.mbti` interface files
- Run `moon fmt` for changed MoonBit source and `moon info` when public interfaces change
- Start with tests for the affected package or file; use all tests for broad or unclear impact

## Documentation

- Golem docs: https://learn.golem.cloud
- MoonBit docs: https://docs.moonbitlang.com
- App manifest reference: https://learn.golem.cloud/app-manifest

<!-- golem-managed:guide:moonbit:start -->
<!-- Golem manages this section. Do not edit manually. -->

# Skills

This project includes coding-agent skills in `.agents/skills/`. Load a skill when the task matches its description.

**Activation cues for `golem.yaml` edits**: whenever a task involves editing `golem.yaml`, load `golem-edit-manifest` for the manifest schema, and also load the section-specific skill — `golem-add-env-vars` for `env`/`envDefaults`/`secretDefaults` changes, `golem-add-initial-files` for `files:` blocks, `golem-profiles-and-environments` for `presets`/environment-scoped sections, `golem-manage-plugins` for `plugins:` entries, `golem-configure-api-domain` for `httpApi`, and `golem-configure-mcp-server` for `mcp`.

| Skill | Description |
|-------|-------------|
| `golem-cloud-account-setup` | Setting up a Golem Cloud account — authentication, cloud profiles, API tokens, and first cloud deployment |
| `golem-new-project` | Creating a new Golem application project with `golem new` |
| `golem-add-component` | Adding a new component or agent templates to an existing application |
| `golem-edit-manifest` | Editing the Golem Application Manifest (golem.yaml) — components, agents, templates, environments, httpApi, mcp, bridge SDKs, plugins, and more |
| `golem-build` | Building a Golem application with `golem build` |
| `golem-troubleshoot-build` | Troubleshooting Golem build failures and debugging manifest file (golem.yaml) configuration — diagnosing tool, dependency, env var, config, and manifest layer issues with `golem component manifest-trace` |
| `golem-deploy` | Deploying a Golem application with `golem deploy` |
| `golem-local-dev-server` | Starting, configuring, and debugging the local Golem development server with `golem server` — verbosity flags, useful tracing targets, and key log lines |
| `golem-rollback` | Rolling back a Golem deployment to a previous revision or version |
| `golem-redeploy-agents` | Redeploying existing agents by deleting and recreating them |
| `golem-create-agent-instance-moonbit` | Creating a new agent instance with `golem agent create` or `golem agent upsert` |
| `golem-invoke-agent-moonbit` | Invoking a Golem agent method from the CLI |
| `golem-trigger-agent-moonbit` | Triggering a fire-and-forget invocation on a Golem agent |
| `golem-schedule-agent-moonbit` | Scheduling a future invocation on a Golem agent |
| `golem-add-moonbit-package` | Adding a MoonBit mooncakes dependency to the project |
| `golem-add-postgres-moonbit` | Connecting to PostgreSQL with `golem:rdbms/postgres` from MoonBit agents |
| `golem-add-mysql-moonbit` | Connecting to MySQL with `golem:rdbms/mysql` from MoonBit agents |
| `golem-add-ignite-moonbit` | Connecting to Apache Ignite 2 with `golem:rdbms/ignite2` from MoonBit agents |
| `golem-add-agent-moonbit` | Adding a new agent type to a MoonBit Golem component |
| `golem-stateless-agent-moonbit` | Creating ephemeral (stateless) agents with a fresh instance per invocation |
| `golem-annotate-agent-moonbit` | Adding prompt and description annotations to agent methods |
| `golem-mark-read-only-moonbit` | Marking agent methods as read-only for a side-effect-free guarantee, result caching, and HTTP cache headers |
| `golem-configure-durability-moonbit` | Choosing between durable and ephemeral agents |
| `golem-call-another-agent-moonbit` | Calling another agent and awaiting the result (RPC) |
| `golem-call-from-external-moonbit` | Calling agents from external applications (no bridge generator yet — use the REST API or a TS/Rust bridge) |
| `golem-fire-and-forget-moonbit` | Triggering an agent invocation without waiting for the result |
| `golem-parallel-workers-moonbit` | Fan out work to multiple parallel agents and collect results |
| `golem-schedule-future-call-moonbit` | Scheduling a future agent invocation from within agent code |
| `golem-recurring-task-moonbit` | Implementing recurring (cron-like) tasks via self-scheduling — periodic polling, cleanup, heartbeats, backoff, and cancellation |
| `golem-wait-for-external-input-moonbit` | Waiting for external input using Golem promises (human-in-the-loop, webhooks, external events) |
| `golem-add-webhook-moonbit` | Creating and awaiting webhooks for integrating with webhook-driven external APIs |
| `golem-multi-instance-agent-moonbit` | Creating multiple agents with the same constructor parameters as agents without a key |
| `golem-add-transactions-moonbit` | Saga-pattern transactions with compensation |
| `golem-add-http-endpoint-moonbit` | Exposing an agent over HTTP with mount paths and endpoint annotations |
| `golem-http-params-moonbit` | Mapping path, query, header, and body parameters for HTTP endpoints |
| `golem-add-http-auth-moonbit` | Enabling authentication on HTTP endpoints |
| `golem-add-cors-moonbit` | Configuring CORS allowed origins for HTTP endpoints |
| `golem-configure-api-domain` | Configuring HTTP API domain deployments and security schemes in golem.yaml |
| `golem-configure-mcp-server` | Configuring MCP (Model Context Protocol) server deployments in golem.yaml |
| `golem-manage-plugins` | Managing Golem plugins — listing available plugins, installing and configuring plugins via golem.yaml or CLI, and understanding built-in plugins like the OTLP exporter |
| `golem-add-config-moonbit` | Adding typed configuration to a MoonBit Golem agent |
| `golem-add-secret-moonbit` | Adding secrets to MoonBit Golem agents |
| `golem-quota-moonbit` | Adding resource quotas (rate limiting, capacity, concurrency) to MoonBit Golem agents using QuotaToken and reservations |
| `golem-permission-card-moonbit` | Deriving, inspecting, revoking, and installing permission cards, and attaching scope cards to RPC calls |
| `golem-retry-policies-moonbit` | Configuring semantic retry policies — composable exponential/periodic/fibonacci backoff, predicates on error properties, scoped overrides with `with_named_policy!`, and live CLI management |
| `golem-profiles-and-environments` | Understanding CLI profiles, app environments, and component presets — switching between local/cloud, managing deployment targets, and activating per-environment configuration |
| `golem-add-env-vars` | Defining environment variables for agents in golem.yaml and via CLI |
| `golem-add-initial-files` | Adding initial files to agent filesystems via golem.yaml |
| `golem-file-io-moonbit` | Reading and writing files from agent code |
| `golem-add-llm-moonbit` | Adding LLM and AI capabilities by calling provider APIs with WASI HTTP |
| `golem-make-http-request-moonbit` | Making outgoing HTTP requests from agent code |
| `golem-logging-moonbit` | Adding logging to a MoonBit Golem agent using the `@logging` module and `wasi:logging` |
| `golem-enable-otlp-moonbit` | Enabling the OpenTelemetry (OTLP) plugin for a MoonBit agent — exporting traces, logs, and metrics to an OTLP collector, adding custom spans with the `@context` API |
| `golem-view-agent-logs` | Viewing agent logs and output via streaming |
| `golem-view-agent-files` | Listing files in an agent's virtual filesystem |
| `golem-list-and-filter-agents` | Listing and querying agents with filters |
| `golem-get-agent-metadata` | Checking agent metadata and status |
| `golem-debug-agent-history` | Querying the operation log |
| `golem-undo-agent-state` | Reverting agent state by undoing operations |
| `golem-resume-agent` | Resuming a Golem agent |
| `golem-test-crash-recovery` | Simulating a crash on an agent for testing crash recovery |
| `golem-integration-test-setup` | Setting up a dedicated Golem environment for integration testing — isolated local server, test environment in golem.yaml, dynamic port discovery, and non-interactive deploys |
| `golem-cancel-queued-invocation` | Canceling a pending (queued) invocation on an agent |
| `golem-delete-agent` | Deleting an agent instance |
| `golem-interactive-repl-moonbit` | Using the Golem REPL for interactive testing and scripting of agents |

# Golem Application Development Guide (MoonBit)

## Overview

This is a **Golem Application** — a distributed computing project targeting WebAssembly (WASM). Components are compiled to WASM using the MoonBit compiler and executed on the Golem platform, which provides durable execution, persistent state, and agent-to-agent communication.

Key concepts:
- **Component**: A WASM module compiled from MoonBit, defining one or more agent types
- **Agent type**: A struct annotated with `#derive.agent`, defining the agent's API via its public methods
- **Agent (worker)**: A running instance of an agent type, identified by its agent ID (a UUID), with persistent state

## Agent Fundamentals

- Every agent is identified by its **agent ID**. A keyed agent also has a **key**, the agent type and its constructor parameter values (`Type(params)`): there is at most one keyed agent per key, and `upsert` returns it. An agent created without a key is reachable only by its ID
- Agents are **durable by default** — their state persists across invocations, failures, and restarts
- Agent types admit concurrent invocations by default. Use `#derive.agent(serial)` or `#derive.agent(serial=true)` for serial admission. Protect shared state across awaits with `@agents.Mutex`: call `acquire()` and release it with `defer mutex.release()`
- Start invocation-owned background work with `ctx.spawn(async fn() { ... })`. It shares `ctx.signal()` and retains the caller after the result. The task may spawn children after the result while its component task is active. A call from another component task raises `SpawnError` before reading the caller or starting work. Ordinary callback errors fail the owning component task after cleanup; cancellation stays separate. New host calls after result return use the agent's own authority without the invocation's lent scope card or another invocation's scope card. Calls admitted before the result retain their admitted authority
- Agents can **spawn other agents** and communicate with them via **RPC** (see Agent-to-Agent Communication)
- A keyed agent is created implicitly by `upsert` or by the first invocation by key — no separate creation step needed
- Keep host futures and streams on the task that started them, including invocation-owned background tasks. Do not store unresolved host handles in agent state for another invocation to consume

## Durability & Automatic Retries

Golem **automatically retries** retryable host-operation failures using durable execution and the applicable retry policy. **Do not add manual retry loops, `match` + retry patterns, or backoff utilities around host operations** — let Golem apply the retry policy. The default retry policy applies when no user-defined policy matches.

Retryable failures in the following operations are handled transparently:

- **HTTP requests** to external services (via `wasi:http` and friends)
- **RPC calls** between agents
- **Database / storage calls** — `golem:rdbms/postgres`, `golem:rdbms/mysql`, `golem:rdbms/ignite2`, `wasi:blobstore`, `wasi:keyvalue`

A method that raises an `AgentError` fails only that invocation, without automatic retry or rollback. Earlier mutations remain, and a durable agent can run its next invocation. Constructor errors, aborts, panics and actual Wasm traps remain agent-fatal. Recovery replays completed outcomes and repairs only an eligible incomplete call at its own `Start`. MoonBit has no public saga helper. For domain compensation, implement ordinary guest control flow that compensates completed steps before appending fresh calls. Such an application loop has no SDK-provided attempt bound or backoff guarantee.

Only customize when the *strategy* needs to change (different backoff, give-up conditions, per-status-code policies). For that, see the `golem-retry-policies-moonbit` skill.

## Project Structure

```
golem.yaml                        # Root application manifest
moon.mod                          # Module definition (import, preferred_target = "wasm")
moon.work                         # Application and local dependency module directories
moon.pkg                          # Root package config
<component>/                      # Component package (each becomes a WASM component)
  moon.pkg                        # Package config (imports, foreign_library, link exports)
  counter.mbt                     # Agent definition
  golem_reexports.mbt             # Generated — re-exports WASM entry points from SDK
  golem_agents.mbt                # Generated — agent registration and RawAgent dispatch
  golem_derive.mbt                # Generated — serialization impls for custom types
  golem_clients.mbt               # Generated — RPC client stubs for all agents
golem-temp/                       # Build artifacts (gitignored)
```

## Prerequisites

- MoonBit toolchain (`moon`): https://docs.moonbitlang.com
- Golem CLI (`golem`) version 1.5.x: https://github.com/golemcloud/golem/releases
- `wasm-tools`: https://github.com/bytecodealliance/wasm-tools

## Name Mapping

All MoonBit identifiers are used **as-is** (matching the source code) when used externally in CLI commands, REPL, and agent keys:

- **Agent type names**: `CounterAgent` → `CounterAgent`, `TaskManager` → `TaskManager` (PascalCase)
- **Method names**: `get_value` → `get_value`, `add_task` → `add_task` (snake_case)
- **Record field names**: `field_name` → `field_name`
- **Enum/variant case names**: `High` → `High`, `Low` → `Low` (PascalCase)

## Key Constraints

- Target is **WASM only** — no native system calls, threads, or platform-specific code
- String encoding is **UTF-16** (MoonBit's native format)
- All agent method parameters are passed by value
- All custom types need `#derive.golem_schema` (which generates `HasElementSchema`, `FromExtractor`, `FromElementValue`, `ToElementValue` impls)
- Do NOT manually edit generated files (`golem_reexports.mbt`, `golem_agents.mbt`, `golem_derive.mbt`, `golem_clients.mbt`)
- Do NOT manually edit files in `wit/` directories — they are managed by the SDK
- `golem-temp/` and `_build/` are gitignored build artifacts
- Component packages use `pkgtype(kind: "foreign_library")` and must not contain `fn main`
- Generated `fn init` registration runs at instantiation through the Wasm start section; there is no `_start` export
- Multiple agents can coexist in the same package

## Coding Convention

- MoonBit code is organized in block style, each block is separated by `///|`; the order of blocks is irrelevant
- Follow existing naming: `snake_case` for functions/values, `UpperCamelCase` for types/enums
- Keep deprecated blocks in a file called `deprecated.mbt`

## Tooling

- `moon fmt` — format code
- `moon check --target wasm` — type-check (must target WASM)
- `moon test` — run tests; use `moon test --update` to update snapshots
- `moon info` — regenerate `.mbti` interface files
- Run `moon fmt` for changed MoonBit source and `moon info` when public interfaces change
- Start with tests for the affected package or file; use all tests for broad or unclear impact
- Add local modules, including generated bridges, to `moon.work`; declare their module imports in `moon.mod` and package imports in `moon.pkg`
- The application name sets the generated module name and workspace artifact directory under `_build/wasm/<profile>/build/<module-name>/`; component namespaces may differ
- Golem prepares dependency sources with `moon tree --package --target wasm`; do not use no-argument `moon install`
- Published code generation uses pinned `moonx golemcloud/golem_sdk_tools/cmd@<version> --`; that release needs a registry prebuilt Wasm asset. Local SDK overrides use the sibling tools checkout instead

## Running Golem CLI commands non-interactively

The `golem` CLI prompts for confirmation when it needs to apply changes such as syncing project skill files, updating dependency configurations, or recreating deployments. In non-interactive contexts (CI, scripts, coding agents) **always pass `--yes` (or `-y`) to mutating commands** so the CLI auto-confirms instead of aborting:

```shell
golem build --yes
golem deploy --yes
golem new --yes --template <LANGUAGE> <APPLICATION_PATH>
golem agent update --yes <AGENT>
```

If you see `This action requires confirmation, but the current shell is non-interactive.` (older CLI versions: `The current input device is not an interactive one, defaulting to "false"`) followed by `Failed to build application`, re-run the same command with `--yes`.

## Documentation

- Golem docs: https://learn.golem.cloud
- MoonBit docs: https://docs.moonbitlang.com
- App manifest reference: https://learn.golem.cloud/app-manifest
<!-- golem-managed:guide:moonbit:end -->
