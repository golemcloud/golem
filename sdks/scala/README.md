# ZIO-Golem

[![Scala 3](https://img.shields.io/badge/scala-3.3.x-red.svg)](https://www.scala-lang.org/)
[![Scala.js](https://img.shields.io/badge/scala.js-1.22.x-blue.svg)](https://www.scala-js.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

**A minimal, type-safe Scala SDK for building Golem agents.**

ZIO-Golem brings the ergonomics of Scala to the Golem platform, enabling you to define agents as simple traits and
automatically derive all the serialization, RPC bindings, and metadata generation at compile time via Scala 3 macros.

## Features

- **Trait-based agent definitions** - Define your agent's interface as a Scala trait with annotated methods
- **Automatic schema derivation** - Derives schemas for component-model serialization
- **Macro-powered autowiring** - Compile-time generation of RPC handlers, WIT types, and metadata
- **Tool middleware** - Transparent, adapter, and universal middleware with typed wrapped-tool calls
- **Tool reflection** - Discover caller-visible tools and invoke commands with their deployed schemas
- **Transaction helpers** - Both fallible and infallible transaction patterns with automatic rollback
- **Snapshot integration** - Simple hooks for state persistence across component instances
- **[Static config](docs/config.md)** - Typed field access and validated code defaults shared by sbt and Mill

## Metadata permissions

`HostApi.getSelfMetadata()` returns a `Future` and requires view permission on the
running agent. Snapshot loading and the `BaseAgent` identity getters (`agentId` and
`agentType`) read the `GOLEM_AGENT_ID` and `GOLEM_AGENT_TYPE` environment variables
instead, so they require the permission card to allow
`env(?agent) @ ?agent : read : GOLEM_AGENT_ID` and `GOLEM_AGENT_TYPE`, not self-view.
Ordinary agent initialization does not read self metadata unless application code
calls a metadata operation. `HostApi.getAgentMetadata(agentId)` returns a `Future`
and requires view permission on the target agent.

If metadata access is denied, check the effective permission card and the
`initialCard` upper bound. The effective card must grant the required view permission;
it cannot exceed that upper bound. The returned `Future` fails with the original host
exception, without replacing its tagged payload or retrying with broader permissions.

**Self-view is not identity-only.** Metadata returns the stored environment and
configuration without the per-key WASI environment or configuration filters.
Granting view permission can expose those values even when filtered WASI access
does not expose them. Do not grant self-view only to enable identity getters without
considering this broader access.

## Runtime tool reflection

`golem.reflection.Reflection.getToolType(name)` and `getAllToolTypes()` return `Future`s that
discover tools visible to the calling component. `ToolType.command(path)` resolves aliases to a canonical command path and
returns the selected arguments, input schema, result schema, and declared errors in an `Either`.
Use `ToolCommand.invokeJson` for canonical JSON or `invokeValue` for schema-native values. Both
validate inputs before opening RPC and check declared results after invocation.

`startValue` and `startJson` return pending invocations with independent stdout, stderr, result,
`collect`, and `cancel`. Use them when a command requires either caller-readable output. `collect`
drains both outputs concurrently while awaiting the result. `triggerValue` and `triggerJson`
reject commands with required stdout or stderr.
`DynamicToolClient` accepts a caller-packed `TypedSchemaValue` and a command path when no
descriptor is available; it does not infer or validate a deployed schema. Its result is the bare
`SchemaValue`, or `None` for a command that declares no result; discover the tool type to interpret
it with `ToolCommand.result`. Reflected and dynamic calls return recoverable `ToolError` values,
including malformed remote output.

## Quick Start

### Prerequisites

1. **`golem-cli`** installed and on your `PATH` (see the official Golem Cloud docs for installation).

2. **sbt** installed

3. A reachable Golem router/executor (local or cloud, depending on your `GOLEM_CLI_FLAGS`)

### Define Your Agent

Create a trait describing your agent's interface:

```scala
import golem.runtime.annotations.{DurabilityMode, agentDefinition, description}
import golem.BaseAgent
import zio.blocks.schema.Schema

import scala.concurrent.Future

// Define your data types
final case class Name(value: String)

object Name {
  implicit val schema: Schema[Name] = Schema.derived
}

// Note on custom types:
// - The SDK requires a `zio.blocks.schema.Schema[T]` for any input/output types used in agent methods.
// - From it the SDK derives the `golem.schema.IntoSchema[T]` / `golem.schema.FromSchema[T]` instances automatically.
// - If you see a compile error about a missing IntoSchema/FromSchema, derive a `Schema[T]`:
//   `final case class MyType(...) derives Schema`

// Define your agent trait (typeName is optional; when omitted, it is derived from the trait name)
@agentDefinition(mode = DurabilityMode.Durable)
@description("A simple name-processing agent")
trait NameAgent extends BaseAgent {

  @description("Reverse the provided name")
  def reverse(input: Name): Future[Name]
}
```

### Implement and Register

```scala
import golem.runtime.annotations.agentImplementation
import golem.runtime.autowire._

@agentImplementation()
final class NameAgentImpl() extends NameAgent {
  override def reverse(input: Name): Future[Name] =
    Future.successful(input.copy(value = input.value.reverse))
}

object NameAgentModule {
  // Type name is derived from @agentDefinition(...) on the trait:
  val definition: AgentDefinition[NameAgent] =
    AgentImplementation.registerClass[NameAgent, NameAgentImpl]
}
```

### Connect as a Client

The sbt and Mill plugins generate a `<Agent>Client` object for every agent definition. From another
agent, get a client of a remote agent:

```scala
import golem.AgentId
import golem.concurrent.Implicits.global
import scala.concurrent.Future

// The keyed agent of the constructor parameters. The host creates it when it is missing.
// Fails with `AgentRpcException` when the host rejects the client.
val counter: Future[CounterAgentRemote] = CounterAgentClient.upsert("shard-id")

// A new agent. Without `keyed`, the agent has no key and gets a new ID. With `keyed = true`, it
// is the keyed agent, and an existing one fails with `AgentRpcError.Conflict`. Config
// overrides are optional named parameters, and `env` is added to the manifest environment.
val created: Future[CounterAgentRemote] = CounterAgentClient.create("shard-id", env = Map("MODE" -> "test"))

// The existing agent with the given ID. Never creates the agent; an unknown ID fails with
// `AgentRpcException` with `AgentRpcError.NotFound`.
def byId(id: AgentId): Future[CounterAgentRemote] = CounterAgentClient.getById(id)

// The host-assigned ID of the agent behind a client.
val id: Future[AgentId] = counter.flatMap(_.agentId())
```

`AgentId` is a UUID. It does not hold the agent type or the constructor parameters, so the SDK
cannot compute it offline: ask a client for it, or read it from agent metadata. Ephemeral agents
only have `upsert`; every invocation runs on a new one-shot instance.

### Remote invocation variants (await/trigger/schedule)

All agent methods support three invocation styles. Use the `trigger` / `scheduleAt` members of a
client method:

```scala
import golem.Datetime
import golem.concurrent.Implicits.global
import scala.concurrent.Future

val agent: Future[CounterAgentRemote] = CounterAgentClient.upsert("shard-id")

// Await (normal method call)
agent.flatMap(_.increment())

// Fire-and-forget trigger
agent.flatMap(_.increment.trigger())

// Schedule (run 5 seconds later)
agent.flatMap(_.increment.scheduleAt(Datetime.afterSeconds(5)))
```

Notes:

- `trigger` and `scheduleAt` return `Future[Invocation[Out]]`: the handle of the accepted invocation.

### Custom data types (Schemas)

If you use custom Scala types as **constructor inputs** (via `class Id(...)`) or **method parameters/return values**,
the SDK must be able to derive a `zio.blocks.schema.Schema[T]` for them.

From that `Schema[T]` the SDK derives the `golem.schema.IntoSchema[T]` / `golem.schema.FromSchema[T]` instances it
needs to cross the `golem:core/types@2.0.0` value boundary -- you only need to derive/provide the `Schema[T]`.

For example (Scala 3):

```scala
import zio.blocks.schema.Schema

final case class State(value: Int) derives Schema
```

## Project structure (public vs. internal)

| Module   | Public? | Description |
|----------|---------|-------------|
| `model`  | yes     | Types + schemas + annotations + agent metadata |
| `core`   | yes     | Runtime client/server helpers (RPC, host API, transactions, snapshot helpers) |
| `macros` | yes     | Compile-time derivation (analogous to Rust's `golem-rust-macro`) |
| `test-agents` | no | Agent definitions + implementations for integration tests |

## Documentation

- **[Getting started](example/README.md)** - Minimal end-to-end project setup (Scala.js + golem-cli)
- **[Snapshot helpers](docs/snapshot.md)** - State persistence helpers
- **[Transaction helpers](docs/transactions.md)** - Infallible and fallible transaction patterns
- **[Retry policies](docs/retry.md)** - Host-managed policies and local `Future` retries
- **[Result helpers](docs/result.md)** - WIT-friendly `Result` type for error handling
- **[Unstructured text and binary](docs/unstructured.md)** - `UnstructuredText` / `UnstructuredBinary` values and raw HTTP bodies
- **[Tool middleware](docs/tool-middleware.md)** - Transparent, adapter, and universal middleware authoring
- **[Supported versions](docs/supported-versions.md)** - Compatibility matrix

## Building

```bash
# Compile all modules
sbt compile

# Run tests
sbt test

# Build Scala.js bundle for test agents
sbt zioGolemTestAgents/fastLinkJS
```

## Key Concepts

### Agent Modes

Agents can operate in different modes:

- **`Durable`** - State persists across invocations (default)
- **`Ephemeral`** - Fresh instance per invocation

### Schemas

ZIO-Golem maps Scala types to WIT (WebAssembly Interface Types) through
`zio.blocks.schema.Schema` derivation. Provide (or derive) a `Schema[T]` for any type used as a
constructor input, method parameter, or return value, and the SDK derives the
`golem.schema.IntoSchema[T]` / `golem.schema.FromSchema[T]` instances needed to cross the
`golem:core/types@2.0.0` value boundary. Standard WIT component-model shapes (records, variants,
enums, lists, options, results, primitives, etc.) are supported out of the box. Free-form content
uses `golem.schema.UnstructuredText[L]` / `golem.schema.UnstructuredBinary[M]`; see
[Unstructured text and binary](docs/unstructured.md).

### Annotations

Decorate your traits and methods with metadata:

```scala
import golem.runtime.annotations.DurabilityMode

@description("Human-readable description")
@prompt("LLM prompt for AI-driven invocation")
@agentDefinition(mode = DurabilityMode.Ephemeral) // or DurabilityMode.Durable
trait MyAgent {
...
}
```

### Caller identity

A constructor or method reads who is calling from a `golem.InvocationContext` parameter. The SDK supplies
it; it is not part of the input schema, and callers do not pass it.

```scala
import golem.{InvocationContext, Principal}

override def whoAmI(context: InvocationContext): Future[String] =
  Future.successful(context.caller.original match {
    case user: Principal.User => user.subject
    case other                => other.kind.toString
  })
```

`context.caller.original` is the principal that started the call chain (for example the signed-in user), and `context.caller.immediate` is the principal that made this call. A `Principal` or `Caller` is a live value: it cannot appear in a method, constructor or tool signature or inside a value type, and the build fails with a message that points to `ctx.caller`. To keep an identity as data, store `context.caller.original.ref` (an `Option[PrincipalRef]`), a `PrincipalRef`: an issuer and a subject that grant nothing by themselves. Compare it with `isSameAs`. `PrincipalRef.parse` reads the text form `("<issuer>","<subject>")`.

## Running on Golem

The sbt/Mill plugins are **build adapters**: they generate the Scala.js bundle and write the default base guest runtime to `.generated/`. **`golem-cli` is the driver** for build/deploy/invoke/repl.

Both plugins ship the `fullLinkJS` output, so the same sources give the same bundle with sbt and with Mill. A component holds one JavaScript module: when the linker emits more than one module (for example because the code uses `js.dynamicImport`), `golemBuildComponent` fails and names the modules.

```bash
cd <your-app-dir>
golem-cli build --yes
golem-cli deploy --yes
golem-cli repl org:component
```

See `golem/example/` for a standalone example or `golem/test-agents/` for the monorepo setup.

### Base guest runtimes

The SDK embeds `agent_guest.wasm` in both build plugins and writes it to `.generated/` when Scala.js is compiled or linked. The `scala` component template uses this world for ordinary, standalone-middleware, and combined components. User projects do not manage this file directly. See [Tool middleware](docs/tool-middleware.md) for authoring examples.

An oplog processor uses a separate guest runtime. Set `golemOplogProcessor := true` in sbt or `override def golemOplogProcessor = true` in Mill, and use `.generated/oplog_processor_guest.wasm` instead of `.generated/agent_guest.wasm` in the manifest's JavaScript build step. The processor component does not export agents or tools. Compile with `-experimental` and export `OplogProcessor.guest[Installation](process)` with `@JSExportTopLevel("oplogProcessor")`. Provide `Schema[Installation]` for the static config fields. The handler receives an `OplogProcessor.Batch` and a `Config[Installation]`. Read `config.value` inside the handler to read the current installation's values, and return `Future[Either[String, Unit]]` to report the delivery result.

To regenerate when upgrading Golem/WIT versions:

```bash
./scripts/generate-agent-guest-wasm.sh
```

## Host API surface (Scala.js)

The Scala SDK exposes host APIs in two layers:

1) **Typed Scala wrapper**: `golem.HostApi` (idiomatic Scala helpers over `golem:api/host@1.5.0`).
2) **Raw host modules** (forward-compatible, mirrors JS/WIT surface):
   - `golem.host.OplogApi`, `golem.host.ContextApi`, `golem.host.DurabilityApi`

For external Durable Streams, `golem.streams.DurableStreams` provides JSON and
byte readers as ordinary `AgentStream` values and serialized idempotent writers.
See [External Durable Streams](docs/durable-streams.md) for retries, secret
authentication, cancellation and producer/fork semantics.

Example:

```scala
import golem.HostApi

// ... do work ...
HostApi.oplogCommit(1) // Future[Unit]: completes once the oplog reaches one replica
```

## Permission card derivation

`PermissionsApi.deriveFromWallet` and both persistent card types' `derive` methods
return `Future[Either[PermissionError, PersistentCard]]`. Match `PersistentCard.Concrete(card)`
for a `PermissionCard`, or `PersistentCard.Template(card)` for a
`PolymorphicPermissionCard`. The host selects the case. The SDK never infers the
kind from request strings and does not call `inspect` to discover it.

The result provides the common card operations directly: `id`, `parents`,
`expiresAt`, `inspect`, `derive`, `revoke`, `install`, `isPresent`, and `release`.
Every card operation except `isPresent` and `release` is an asynchronous host call
and returns a `Future`, as do `PermissionsApi.wallet()`, `walletVersion()`,
`deriveFromWallet` and `deriveScope`. A card cannot move while `id`, `parents`,
`expiresAt`, `inspect`, `derive` or `deriveScope` borrows it: `release`, `revoke`,
`install` and sending it throw until the `Future` completes. `revoke` and `install`
move the card when they are called, also when the host returns an error.
It can also be a parent of `deriveScope`. Its schema codecs preserve the sum and
the owned payload. Sending, installing, revoking, or releasing the payload also
moves the result; wrapping it does not duplicate authority.

Slots in persistent bounds name the eventual installed holder, not the caller
that derives the card. Attenuation must hold for every possible slot binding.
A template parent is evaluated in the caller's scope before attenuation.
Slot tool owners do not use caller metadata aliases. `deriveScope` remains
concrete: slot-bearing bounds fail with `PermissionError.InvalidPattern`.

## Dependencies

- **`zio-blocks-schema`** - Derivation of data types and WIT-compatible codecs
- **[Scala.js](https://www.scala-js.org/)** - Scala to JavaScript compilation

## Contributing

Contributions are welcome! Please ensure your changes:

1. Compile without warnings
2. Pass existing tests
3. Include ScalaDoc for new public APIs
4. Follow the existing code style

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

Built for the [Golem Cloud](https://golem.cloud/) platform. Special thanks to the ZIO ecosystem for the powerful schema
derivation capabilities.
