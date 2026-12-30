# Golem SDK for MoonBit — Agent Guide

## Project Overview

This project builds a **Golem SDK for the MoonBit programming language**. Golem is a platform for
building durable, fault-tolerant applications using WebAssembly components. The SDK's purpose is to
let MoonBit developers write Golem agents without dealing with WIT (WebAssembly Interface Types)
directly.

The SDK targets the **new agent schema model**: `golem:core/types@2.0.0` and `golem:agent@2.0.0`.
No live API, code path, or generated stub uses the old value/type carriers (`WitValue`/`WitType`/
`WitNode`/`DataValue`/`DataSchema`/`ElementValue`/`ElementSchema`) — including internals and the
hand-maintained generated stubs. (This document mentions those names only to state that they are
gone.)

### Reference SDKs

The design is modeled after the existing Rust and TypeScript SDKs in
[golemcloud/golem](https://github.com/golemcloud/golem) (`sdks/rust` and `sdks/ts`). These SDKs
share a layered architecture:

1. **WIT bindings layer** — generated code implementing the `golem:agent/guest` WIT world exports
   (`initialize`, `invoke`, `discover-agent-types`, `get-definition`) and
   `golem:api/save-snapshot` / `golem:api/load-snapshot`.
2. **Registry layer** — a global agent registry where agent types are registered at startup;
   the WIT exports delegate to the registry to find and invoke agents.
3. **Serialization layer** — traits that convert between user types and the schema model. In Rust
   this is `IntoValue` / `FromValueAndType`; in MoonBit it is `IntoSchema` / `FromSchema` over the
   recursive `SchemaType` / `SchemaValue` model. In TypeScript, a build-time `typegen` tool
   statically analyzes source to produce schema metadata.
4. **User-facing layer** — proc-macro attributes (`#[agent]`) in Rust, an `@agent()` decorator +
   `BaseAgent` class in TypeScript, or `#derive.agent` annotations + a code-generation tool in
   MoonBit. Users never see WIT.
5. **Durability layer** — a wrapper that checks if execution is in live or replay mode, persisting
   or replaying side-effect results via the oplog.

## Repository Structure

```
sdks/moonbit/
├── AGENTS.md                          # This file
├── release.sh                         # Release/dev mode toggle script
├── moon.work                          # Local SDK, tools and example module directories
├── golem_sdk/                         # The SDK library (published as golemcloud/golem_sdk)
│   ├── moon.mod                       # Module: golemcloud/golem_sdk (preferred_target = "wasm")
│   ├── moon.pkg                       # Root package
│   ├── README.mbt.md                  # User-facing readme (also the published readme)
│   ├── scripts/
│   │   └── regen-bindings.sh          # Regenerates WIT bindings with the pinned Golem fork
│   ├── wit/                           # WIT definitions
│   │   ├── main.wit                   # The `agent-guest` world definition (core/types@2.0.0)
│   │   ├── deps.toml / deps.lock      # WIT dependency sources
│   │   └── deps/                      # Vendored WIT dependencies (golem-core-v2, golem-agent@2.0.0, …)
│   ├── async-core/                     # wit-bindgen's component-model async runtime
│   ├── interface/                     # WIT-generated MoonBit types and host-import bindings
│   │   └── golem/
│   │       ├── core/types/            # The schema model WIT types (golem:core/types@2.0.0)
│   │       ├── agent/common/          # AgentType, Caller, Principal, HTTP details, etc.
│   │       ├── agent/host/            # Host import: get_all_agent_types
│   │       ├── api/                   # host, context, oplog, retry bindings
│   │       ├── durability/durability/ # Durability host imports
│   │       ├── quota/                 # Quota-token host bindings
│   │       ├── permissions/           # golem:permissions host bindings (raw; use @permissions)
│   │       ├── rdbms/                 # RDBMS (Postgres, MySQL, …) bindings
│   │       └── websocket/             # WebSocket client bindings
│   │   └── wasi/                      # WASI bindings (blobstore, clocks, io, keyvalue, …)
│   ├── gen/                           # WIT-generated WASM export glue code
│   │   ├── ffi.mbt                    # mbt_ffi_cabi_realloc, return_area, malloc/free/ptr helpers
│   │   └── interface/golem/
│   │       ├── agent/guest/stub.mbt          # SDK impl of initialize/invoke/get_definition/discover
│   │       ├── api/save-snapshot/stub.mbt     # Snapshot save dispatch
│   │       └── api/load-snapshot/stub.mbt     # Snapshot load dispatch
│   ├── world/                         # WIT-generated world-level bindings
│   ├── schema_model/                  # The recursive schema model + WIT conversions
│   │   ├── model.mbt                  # SchemaType/SchemaTypeBody, SchemaValue, SchemaGraph, SchemaTypeDef
│   │   ├── builder.mbt                # SchemaBuilder (register/reserve/ref_/commit/build_graph)
│   │   ├── wit.mbt                    # to/from golem:core/types@2.0.0 (GraphEncoder/GraphDecoder, merge)
│   │   ├── validation.mbt            # Structural validation (validate_graph -> [SchemaError])
│   │   ├── errors.mbt                # SchemaError / SchemaModelError
│   │   ├── roundtrip_test.mbt
│   │   └── validation_test.mbt
│   ├── schema/                        # Serialization traits + primitive/compound impls
│   │   ├── schema.mbt                 # IntoSchema / FromSchema traits, TypeTag, helpers
│   │   ├── primitives.mbt            # Impls for String, Bool, Int, Int16, UInt16, UInt, Int64, UInt64, Float, Double, Byte, Char, Unit
│   │   ├── compounds.mbt             # Impls for Option[T], Array[T], Result[T,E], Map[K,V], Bytes
│   │   ├── tuples.mbt                # Impls for tuples (arity 2–8)
│   │   ├── records.mbt              # record/enum/variant helpers used by generated code
│   │   ├── rich_types.mbt           # Path, Url, Text[S], Duration, Quantity[U], Uuid
│   │   ├── datetime.mbt             # Datetime (RFC 3339 parse/print)
│   │   ├── unstructured.mbt         # UnstructuredText[L] / UnstructuredBinary[M] (role-marked inline/url variants)
│   │   ├── schema_test.mbt
│   │   └── records_test.mbt
│   ├── multimodal/                    # Schema-native multimodal support
│   │   ├── multimodal.mbt            # Multimodal[T] + MultimodalModality trait + IntoSchema/FromSchema
│   │   └── multimodal_test.mbt
│   ├── agents/                        # Agent registry + dispatch runtime
│   │   ├── agents.mbt                # AgentState, RegisteredAgent, RawAgent/Snapshottable traits, register_agent
│   │   ├── agent_type.mbt            # AgentTypeDef/Method/Constructor/Config defs -> @common.AgentType
│   │   ├── dispatch.mbt              # encode/decode invocation input/output via @schema
│   │   └── legacy_principal.mbt      # validates and drops the 1.6 snapshot principal
│   ├── caller/                        # Caller, Principal, PrincipalRef, TokenProvenance, InvocationContext
│   ├── config/                        # Code-first configuration (Config[T], Secret[T])
│   ├── errors/                        # AgentError construction/decoding helpers
│   ├── rpc/                           # Agent-to-agent RPC client helpers (AgentClient)
│   ├── context/                       # Span-based tracing / invocation context
│   ├── logging/                       # Structured logging (named loggers, level filtering)
│   ├── http/                          # HTTP types re-exported from WIT
│   ├── webhook/                       # Webhook helper (create/await incoming POST via promise)
│   ├── websocket/                     # Outbound WebSocket client with a reconstruction policy
│   ├── api/                           # Golem host API re-exports (agents, idempotency, …)
│   ├── quota/                         # Quota-token helpers
│   ├── permissions/                   # Typed permission-card API (@permissions)
│   ├── internal/                      # SDK-internal packages (not importable outside golem_sdk)
│   │   ├── permission_card/           # Take-once card holders and the held-handle registry
│   │   └── scope_card/                # Raw scope-card borrowing for the RPC clients
│   ├── filesystem/                    # Filesystem helpers
│   └── ffi/                           # Shared FFI helpers
├── golem_sdk_tools/                   # Code generation CLI (local moon run or published moonx)
│   ├── moon.mod                       # Module: golemcloud/golem_sdk_tools (imports: moonbitlang/x, /parser, /lexer)
│   ├── lib/                           # Library package
│   │   ├── mbti.mbt                   # Parser for .mbt source files (extracts pub fn signatures)
│   │   ├── reexports.mbt             # AST construction: generates reexport wrapper functions
│   │   ├── agents.mbt                # Agent source parser: #derive.agent structs, constructors, methods
│   │   ├── agents_emit.mbt           # Agent code emitter: registration, RawAgent impls (AST)
│   │   ├── value_types.mbt           # #derive.golem_schema parser (records, enums, variants)
│   │   ├── value_types_emit.mbt      # IntoSchema/FromSchema impl emitter
│   │   ├── multimodal_emit.mbt       # MultimodalModality impl emitter
│   │   ├── config_emit.mbt           # Config declaration emitter
│   │   ├── clients_emit.mbt          # RPC client stub emitter
│   │   ├── http_validation.mbt       # HTTP mount/endpoint validation (InvocationContext rules, path vars)
│   │   ├── ast_helpers.mbt           # AST construction helpers
│   │   ├── pkg.mbt                   # moon.pkg parser/updater (link section, imports)
│   │   └── *_test.mbt                # Tests for parsing, emission, validation
│   └── cmd/
│       └── main.mbt                   # `reexports` and `agents` subcommands
└── golem_sdk_example1/                # Example consumer project (also the user template)
    ├── moon.mod                       # Module: golemcloud/golem_sdk_example1 (SDK resolved through moon.work)
    ├── golem.yaml                     # Golem application manifest with the codegen+build pipeline
    ├── README.mbt.md
    ├── wit/                           # Example world (core/types@2.0.0, agent/guest@2.0.0)
    └── golem_moonbit_examples/        # The component package (8 example agents)
        ├── moon.pkg                   # foreign_library, WASM export link config (auto-managed by tools)
        ├── counter.mbt               # Counter (state and snapshotting; no fn main)
        ├── task_manager.mbt          # TaskManager + Priority/TaskInfo (#derive.golem_schema)
        ├── config_agent.mbt          # ConfiguredAgent + #derive.config + @config.Secret
        ├── http_agent.mbt            # WeatherAgent (HTTP mount + endpoints)
        ├── multimodal_agent.mbt      # VisionAgent + TextOrImage (#derive.multimodal)
        ├── audit_agent.mbt           # AuditLog (constructor InvocationContext injection)
        ├── rpc_example.mbt           # RpcExampleAgent (calls generated client stubs)
        ├── webhook_agent.mbt         # WebhookAgent (@logging + @webhook)
        ├── golem_reexports.mbt       # Generated — re-exports WASM entry points from SDK gen package
        ├── golem_agents.mbt          # Generated — agent registration, RawAgent dispatch, init block
        ├── golem_derive.mbt          # Generated — IntoSchema/FromSchema (+ multimodal) impls
        └── golem_clients.mbt         # Generated — RPC client stubs
```

## Key Concepts

### WIT Bindgen

All code under `async-core/`, `interface/`, `world/`, and `gen/` (except the
hand-maintained `moon.pkg`, `stub.mbt`, test, and `stream_transfer.mbt` files) is generated on demand
by `wit-bindgen moonbit` and is not tracked by Git. Do NOT edit generated files. Install the
generator from the pinned revision of Golem's `wit-bindgen-golem-2.0` fork branch:

```sh
cd golem_sdk
./scripts/install-wit-bindgen.sh
```

The branch builds on released wit-bindgen 0.63.0's MoonBit component-model async runtime
and Golem's additional outline-lift, named-memory-lowering, export-disambiguation, and deterministic
emission changes, 64 KiB component byte-stream batching, and shared export ABI lifting and lowering
for types used across exported interfaces.
The SDK requires these Golem-specific generator changes, not the stock release.
The installer pins a Git revision of that branch, including MoonBit-specific generator fixes.
Use MoonBit 1.0.0-rc1 or newer. Current-task cancellation is a signal that bypasses
ordinary `catch` clauses; put resource cleanup in `defer` or `errdefer`. A waiter
observes another task's cancellation as the ordinary `TaskCancelled` error.
`protect_from_cancel` shields cleanup but does not deliver pending cancellation
when it returns; use `check_cancellation` after a shield when normal execution resumes.

`CARGO_INSTALL_ROOT` can isolate the installation;
add its `bin` directory to `PATH` for installation and regeneration.

```sh
cd golem_sdk
./scripts/regen-bindings.sh
```

The script (`scripts/regen-bindings.sh`):
1. Refuses to run unless the generator version matches the Golem fork build recorded by
   `scripts/install-wit-bindgen.sh` from the pinned fork revision.
2. Generates both `wasm` and `wasm-gc` bindings against the P3 WIT, then merges them with `scripts/merge-backend-bindings.py`. Equal files are shared; differing GC implementations use `_gc.mbt` files selected by package target rules. Async exports remain async.
3. Fixes an `s8`/`s16` double sign-extension bug (the generated code does a signed
   load *and* subtracts `0x100`/`0x10000`; the spurious subtraction is stripped).
4. Removes an emitted `moon.pkg.json` only where a sibling hand-maintained `moon.pkg` owns the
   package metadata.
5. Asserts the s8/s16 fix took effect.

CI and release workflows run `scripts/check-generated-bindings.sh`, which regenerates twice and
requires byte-identical output before compiling, testing, or publishing. Published mooncakes include
the generated source even though it is ignored by Git: `golem_sdk/.moonignore` deliberately replaces
`.gitignore` for `moon package` and `moon publish`.

The regeneration script preserves hand-maintained `stub.mbt` files under `gen/interface/`.
These implement guest exports with empty/error defaults. Generated `golem_exports.mbt`
installs handlers only for categories found in source: `agent-exports` (including snapshots),
`tool-exports`, and `tool-middleware-exports`. Keep full runtime imports out of the stubs so
whole-program DCE can remove absent categories. Empty/error handlers must still release incoming
capabilities, stdin, stdout, and underlying-tool resources.

### The Agent Registry Pattern

The core pattern (in `agents/agents.mbt`):

1. A global `AgentState` holds a registry of `RegisteredAgent`s and a single current
   `AgentInstance?`.
2. Each agent type calls `register_agent(...)` during the generated `fn init {}` to register itself.
3. When the host calls `initialize(agent_type, input)`, the SDK looks up the registered agent by
   name, calls its `construct` function with the decoded constructor input + the `InvocationContext`, and stores
   the resulting `AgentInstance`.
4. When the host calls `invoke(method_name, input)`, the SDK delegates to the instance's
   `RawAgent::invoke`.
5. `discover_agent_types()` returns all registered agent types.
6. `get_definition()` returns the current instance's type.

The guest exports take no caller. The export entry points (`agent-exports`, `tool-exports`,
`tool-middleware-exports`) build a lazy `InvocationContext` that reads `caller()` from
`golem:agent/invocation-context` only when the code asks for it, and pass it to `construct`,
`RawAgent::invoke`, tool invokers, and middleware invocations. A method or constructor reads it with
an `InvocationContext` parameter and `ctx.caller()`; `Principal`, `Caller` and `TokenProvenance` are
live values and are refused in any signature or value type. Store `ctx.caller().original.principal_ref()`
(a `PrincipalRef`) when an identity must be kept as data.

### The RawAgent Trait

```moonbit
pub(open) trait RawAgent {
  async fn invoke(
    Self,
    method_name : String,
    input : @types.SchemaValueTree,
    context : InvocationContext,
  ) -> Result[@types.SchemaValueTree?, @types.AgentError]
}
```

This is the low-level interface every agent implements. It is async so generated dispatch can await
P3 futures, streams, promises, HTTP, and agent RPC without polling. The result is `Ok(None)` for
`Unit`/no-return methods and `Ok(Some(tree))` otherwise (the guest stub does NOT normalize
`Some(empty-tuple)` to `None` — the generated dispatcher has the method-schema context and decides).
The `agents` code-generation tool auto-generates `RawAgent` impls with method dispatch, constructor
deserialization, and result serialization. Optional snapshot support is via the `Snapshottable`
trait.

### The Schema Model (`schema_model`)

The `schema_model` package is the SDK's recursive, in-memory representation of the new
`golem:core/types@2.0.0` model. It replaces the old WitValue/WitType node-tree carriers entirely.

| Type | Purpose |
|---|---|
| `SchemaType { body, metadata }` | A type node; `body` is a `SchemaTypeBody` |
| `SchemaTypeBody` | The type variants: primitives, `Record`, `Variant`, `Enum`, `Flags`, `Tuple`, `List`, `FixedList`, `Map`, `Option`, `Result`, `Text`, `Binary`, `Path`, `Url`, `Datetime`, `Duration`, `Quantity`, `Union`, `Secret`, `QuotaToken`, `Future`, `Stream`, and `Ref(id)` |
| `SchemaValue` | The runtime value variants, mirroring the type variants |
| `SchemaGraph { defs, root }` | A type plus its named definitions (`SchemaTypeDef { id, name, body }`); supports recursion via `Ref(id)` |
| `TypedSchemaValue { graph, value }` | A self-describing value (graph + value) |
| `SchemaBuilder` | Registers named type defs (with `reserve`/`commit` so recursive/self-referential types close to `Ref(id)`); `build_graph` finalizes a `SchemaGraph` |

WIT conversion (`wit.mbt`): `schema_graph_to_wit` / `schema_graph_from_wit`,
`schema_value_to_wit` / `schema_value_from_wit`, `typed_schema_value_to_wit` / `…_from_wit`, and
`merge_agent_graphs` (the equivalent of the Rust `conversion.rs` merge). The wire types come from
`interface/golem/core/types` (`@types.SchemaGraph`, `@types.SchemaValueTree`,
`@types.TypedSchemaValue`, etc.). Structural validation lives in `validation.mbt`
(`validate_graph -> Array[SchemaError]`).

### Serialization Traits (`schema`)

The `schema` package is the SDK's equivalent of the Rust SDK's `IntoValue` / `FromValueAndType`:

```moonbit
pub(open) trait IntoSchema {
  type_id() -> String
  register_in(@schema_model.SchemaBuilder) -> @schema_model.SchemaType
  to_value(Self) -> @schema_model.SchemaValue
}

pub(open) trait FromSchema {
  from_value(@schema_model.SchemaValue) -> Self raise FromSchemaError
}
```

- `type_id()` defaults to the package-qualified MoonBit type name (bare name at module root); a
  `named` override is reserved for intentional cross-SDK identity. Exact cross-SDK string identity is
  *not* required.
- Implemented for: `Unit`, `String`, `Bool`, `Int` (S32), `Int16` (S16), `UInt16` (U16), `UInt`
  (U32), `Int64` (S64), `UInt64` (U64), `Float` (F32), `Double` (F64), `Byte` (U8), `Char`, `Bytes`,
  `Option[T]`, `Array[T]` (a `list`; there is no fixed-list type, because MoonBit types cannot carry
  the length; generated bridges map `fixed-list` to `FixedArray[T]`),
  `Result[T, E]`, `Map[K, V]`, and tuples of arity 2–8; the rich types `Path`, `Url`, `Text[S]`,
  `Duration`, `Quantity[U]`, `Uuid`, and `Datetime`; and `UnstructuredText[L]` /
  `UnstructuredBinary[M]` (see below).
- `Uuid` is the SDK's UUID type, used by every user-facing API (agent IDs, idempotency keys,
  permission holders). It has `parse` (hyphenated, case-insensitive), `Show` (lowercase
  hyphenated), `Eq`/`Compare`/`Hash`, `random` (version 4 from `wasi:random/random`, which Golem
  records durably), and `from_wit`/`to_wit`. The raw `@types.Uuid` record appears only at WIT
  boundaries and in `@model.SchemaValue::Uuid`.
- `AgentId` is the SDK's agent ID: an opaque UUID that Golem issues. Its text form (`Show`,
  `to_string`, `parse`) is the UUID; it has `from_uuid`/`uuid` and `from_wit`/`to_wit`. Clients
  return it from `agent_id()`, invocation metadata carries it, and `@api` agent operations take it.
  It carries no agent type and no constructor parameters, so the SDK never derives an ID offline.
- `Datetime` is the SDK's point in time (seconds since the Unix epoch plus nanoseconds, UTC year
  `0000..9999`). It has `new`, `parse` (RFC 3339 with any offset, converted to UTC), `Show`
  (canonical UTC `Z` form with up to nine fraction digits), `Eq`/`Compare`/`Hash`, and
  `from_wit`/`to_wit`. The raw `@types.Datetime` record appears only at WIT boundaries and in
  `@model.SchemaValue::Datetime`.

**Helpers** (in `schema.mbt`):
- `type_tag[T]() -> TypeTag[T]` — a zero-sized handle to ask for a type's schema without a value
- `schema_graph_of_tag(TypeTag[T])` / `into_schema_graph(TypeTag[T])` — build a `SchemaGraph` for `T`
- `register_in_with(SchemaBuilder, TypeTag[T])` — register `T` into a shared builder
- `to_value_as[T](v)` / `from_value_as[T](SchemaValue)` — typed (de)serialization
- `try_into_typed_schema_value[T](v)` — produce a self-describing `TypedSchemaValue`
- `record_field`, `expect_record`, `expect_variant`, `expect_enum`, `check_case_index`,
  `value_kind`, … — building blocks used by generated `golem_derive.mbt`
- `FromSchemaError` — `ShapeMismatch` / `OutOfRange` / `UnknownUnionTag` / `Custom`

### Multimodal (`multimodal`)

Multimodal input/output is schema-native — there is no resurrected `DataValue`/`ElementValue`:

```moonbit
pub(all) struct Multimodal[T] { items : Array[T] }

pub(open) trait MultimodalModality {
  multimodal_type_id() -> String
  multimodal_cases(@schema_model.SchemaBuilder) -> Array[@schema_model.VariantCaseType]
  to_modality_value(Self) -> (UInt, @schema_model.SchemaValue)
  from_modality_value(UInt, @schema_model.SchemaValue) -> Self raise @schema.FromSchemaError
}
```

`Multimodal[T]` implements `IntoSchema`/`FromSchema` when `T : MultimodalModality`. The schema is
`List(Variant(...))` where the list root's `metadata.role = @types.Role::Multimodal`; the value is a
list of `Variant(case_idx, Some(payload))`. Nesting a multimodal type inside
`Option`/`Array`/`Result`/`Tuple`/derived fields is rejected by the code generator
(`value_types.mbt` / `http_validation.mbt`).

The same package holds the **standard multimodal value** `@multimodal.Standard` (an array of
`Part`s: `Text`, `Binary` with `Inline(Bytes)` or `Url` content, and `Data(Json)`, each with
`PartAnnotations` for the optional media type, filename and metadata) and `@multimodal.TaskUpdate`
(`Progress` or `Artifact(id~, parts~, append~, last~)`). Their schema types are
`@model.standard_multimodal_type()` and `@model.task_update_type()`, which match the host's
`golem_schema::schema::multimodal`; `validate_graph` accepts the `standard-multimodal` and
`task-update` roles only on a type with that shape, and reports them on a field, a case or a union
branch as `MisplacedRole`. Unlike `Multimodal[T]`, both may be nested, for example in a stream.

`#derive.a2a(handler="on_message", accepts("text/plain"), produces(...), skill(id="...",
name="...", description="...", tags(...), examples(...)))` on an agent struct publishes the agent
type's `a2a` details. Code generation fails when the handler is not a method or does not take
exactly one `@multimodal.Standard` parameter; the host checks the rest of the handler's shape at
deploy time.

### Unstructured text and binary (`schema/unstructured.mbt`)

```moonbit
pub(all) enum UnstructuredText[L] {
  Inline(text~ : String, language~ : String?)
  Url(String)
}

pub(all) enum UnstructuredBinary[M] {
  Inline(bytes~ : Bytes, mime_type~ : String?)
  Url(String)
}

pub(open) trait AllowedLanguages { languages() -> Array[String] }
pub(open) trait AllowedMimeTypes { mime_types() -> Array[String] }
```

These are the MoonBit equivalents of Rust's `UnstructuredText<LC>` / `UnstructuredBinary<MT>` and
TS's `s.unstructuredText(...)` / `s.unstructuredBinary(...)`. The wire contract is shared with the
other SDKs and the host (`golem-schema/src/schema/unstructured.rs`):

- Schema: `variant { inline: text, url: url }` with `metadata.role = unstructured-text`, and
  `variant { inline: binary, url: url }` with `metadata.role = unstructured-binary`. The `inline`
  case has index 0 and the `url` case has index 1. The wrapper is always emitted inline (never as a
  named `Ref` definition), because the host detects it from the node's own role.
- Restrictions are type-level, following the `Text[S]` / `Quantity[U]` pattern: the phantom type
  argument implements `AllowedLanguages` / `AllowedMimeTypes`, and a non-empty list becomes the
  `languages` / `mime-types` restriction of the inline case. `AnyLanguage` / `AnyMimeType` produce
  no restriction. There are no `#derive.text_languages` / `#derive.mime_types` annotations.
- Decoding (`FromWire` and `FromSchema`) accepts only the wrapper variant, rejects a bare
  text/binary value, and rejects an inline language or MIME type outside a non-empty restriction
  list. The host wraps a raw HTTP body in the `inline` case before it reaches the agent. The
  constructors (`::inline`, `::url`, and the enum cases) do not validate.
- `Eq` and `Debug` are implemented without constraints on the phantom argument.

They are ordinary `IntoSchema` / `FromSchema` / `WireSchema` / `IntoWire` / `FromWire` types, so the
code generator needs no special case: they parse as `Parameterized("@schema.UnstructuredText", …)`
and work as parameters and return types, including nested in `T?` and `Result[T, E]` (for example
`Result[@schema.UnstructuredBinary[M]?, E]`), in agent dispatch and generated RPC clients. Unlike
`Multimodal`, nesting is allowed. The host renders such a return value of an HTTP endpoint as a raw
response body (`None` → 404, `Err` → 500 JSON). `WeatherAgent::get_report` in the example uses this
shape.

### Code Generation (`golem_sdk_tools`)

The `golem_sdk_tools` CLI automates the boilerplate that connects user agent definitions to the
runtime. It parses `.mbt` source with `moonbitlang/parser`, constructs AST nodes, and emits MoonBit
source via `moonbitlang/parser/fmt`. Two subcommands:

#### `reexports` subcommand

```sh
cd golem_sdk_tools
moon run cmd -- reexports <sdk-path> <target-dir>
# e.g.: moon run cmd -- reexports ../golem_sdk ../golem_sdk_example1/golem_moonbit_examples
```

Generates `golem_reexports.mbt` (re-exports the WASM entry points — `cabi_realloc`, `wasmExport*` —
from the SDK's `gen` package) and updates the target `moon.pkg`: it ensures the
`golemcloud/golem_sdk/gen` import (`@gen`) is present and rewrites the `link.wasm.exports` section.
(The target `moon.pkg` must use a multi-line `options(` block so the link section can be inserted.)

#### `agents` subcommand

```sh
cd golem_sdk_tools
moon run cmd -- agents <project-root> --component-dir <component-dir>
# e.g.: moon run cmd -- agents ../golem_sdk_example1 --component-dir golem_moonbit_examples
```

Generates, from source annotations:

1. **`golem_agents.mbt`** — `fn init {}` registration, `AgentTypeDef` definitions (schemas derived
   from method signatures via `@schema`), constructor decoding, and `impl RawAgent` with method
   dispatch. Parameter/result (de)serialization goes through `@schema` and the
   `@types.SchemaValueTree` carrier.
2. **`golem_derive.mbt`** — `IntoSchema` / `FromSchema` impls for `#derive.golem_schema` types, and
   `MultimodalModality` impls for `#derive.multimodal` enums.
3. **`golem_clients.mbt`** — RPC client stubs for agent-to-agent calls.
4. **`golem_exports.mbt`** — source-derived runtime hooks for the full agent/tool/middleware world.
   Both subcommands are required, including for empty and tool-only components. Generated imports
   are removed when a category disappears.

Oplog processors use `reexports <sdk-path> <target-dir> --oplog-processor` and embed the
`oplog-processor-guest` world instead of `agent-guest`. Use `agents` to generate `#derive.config`
and `#derive.golem_schema` implementations as usual. Register the handler in `fn init` with
`@processor.register`, passing the config type tag and an async function that takes a `Batch`.
Read the installation's values with `@config.load_config` inside the batch handler. Discovery
uses the type declarations and defaults only; there is no host config read at discovery time.
Installation config fields must be static, not `Secret` fields.

Each `<Name>Client` connects through async `upsert(params)` (the keyed agent, created when missing;
the only entry point of an ephemeral agent). A durable client also has async `get_by_id(agent_id)` (never
creates; an unknown or wrong-type ID raises `RpcError::NotFound`), async
`create(params, keyed?, config?, env?)` (a keyed create of an existing key raises
`RpcError::Conflict`; `config?` exists only when the agent has overridable config), async
`agent_id()`, `bind_self()` and the `scoped_upsert` / `scoped_get_by_id` / `scoped_create`
helpers. `upsert` takes no overrides, and no client copies the caller's environment.

Awaited RPC methods and scoped client helpers are generated as `async`. `trigger_<m>` and
`schedule_<m>` are `async` too: they wait until the target has durably accepted the invocation and
return an `@rpc.Invocation[T]` handle (`id`, `status`, `await_result`, `cancel`, `drop`), and
`get_<m>_invocation(id)` rebuilds a handle from its ID. The ID only locates the invocation; the
target authorizes every operation for the recorded starter or a manager. Dropping a handle only
detaches, `cancel` records a cancel request for a running invocation, which its code observes, and trigger
and schedule never attach a scope card and are not generated for stream-bearing methods. A remote
RPC failure raises the typed `@agentHost.RpcError`.

**Source annotations recognized:**
- `#derive.agent` on a struct — marks it as a Golem agent (`#derive.agent("ephemeral")` for
  ephemeral mode; default is durable).
- `#derive.golem_schema` on a struct or enum — generates `IntoSchema`/`FromSchema` impls.
- `#derive.multimodal` on an enum — generates a `MultimodalModality` impl.
- `#derive.config` — code-first configuration declarations.
- `#derive.prompt_hint("...")` on methods — adds a prompt hint.
- HTTP mount/endpoint annotations — drive the agent's HTTP mount + endpoint schema.
- Doc comments (`///`) on structs, constructors, and methods become descriptions.

There are **no** `#derive.text_languages` / `#derive.mime_types` annotations — unstructured
text/binary restrictions are type-level (see "Unstructured text and binary" above).

**Type parsing** (`agents.mbt`) recognizes `Simple(name)`, `Optional(T)`, `List(T)`,
`ResultType(T, E)`, `Tuple(elems)`, `@multimodal.Multimodal[T]`, and `Parameterized(name, params)`.
The emitters build `@syntax.Impl` AST nodes via `ast_helpers.mbt` and serialize them with
`@formatter`.

### User-Facing API

Users write agents with minimal boilerplate:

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

Custom data types used in method parameters/return types need `#derive.golem_schema`:

```moonbit
#derive.golem_schema
#derive(Eq)
pub(all) enum Priority {
  Low
  Medium
  High
}

#derive.golem_schema
pub(all) struct TaskInfo {
  title : String
  priority : Priority
  description : String?
}
```

Component packages use `pkgtype(kind: "foreign_library")` and must not contain `fn main`.
The compiler runs generated `fn init` registration through the Wasm start section at
instantiation. There is no `_start` export to call. This matches wit-bindgen's MoonBit
link target and avoids the executable target's Preview1 imports. Multiple agents can
coexist in one package; each is registered in the single generated `fn init {}`.

### Permission cards (`permissions`)

The `permissions` package is the typed API over `golem:permissions@0.1.0`. `PermissionCard`
(concrete) and `PolymorphicPermissionCard` (template) wrap an owned persistent card in
`@card.GuestPermissionCardHandle`, and `ScopeCard` wraps the handle of an invocation-local scope
card in `@card.ScopeCardHandle`. Both holders live in the internal package
`internal/permission_card`. MoonBit lets only packages of the `golemcloud/golem_sdk` module import
it, and calling a method of a type needs an import of the type's package. So code outside the SDK
can keep a holder that it receives (`SchemaValue::PermissionCard`, `ScopeCard::handle`), but cannot
create one, take or borrow its raw handle, or call any other operation on it.

- `wallet()` returns the closed enum `WalletCard` (`Concrete`, `Template`, `Scope`) from the WIT
  `wallet-card` variant. The enum is `pub`, so user code can match it but cannot build one. A
  `GuestPermissionCardHandle` records the kind of the typed card that shares it (`claim_kind`):
  host results and `FromWire` claim it at once, a holder lifted by `schema_value_from_wit` is
  claimed by its first typed decode, and `FromSchema` rejects a holder of the other kind. So a
  schema value never turns a held card into the other kind. A failed compound decode can leave the
  claim on the holder. A card encoded into a wire tree leaves its holder, so decoding that tree
  chooses the kind again, as for a received card. Both card types share the
  `SchemaValue::PermissionCard` value and wire node; only the schema's `polymorphic` flag differs.
- `revoke` and `install` take the handle out of the holder before the host call, because the host
  drops it even on failure. Using a moved card aborts.
- A failed invocation-input encode rolls back without taking permission cards: the wire path uses
  `@schema.rollback_wire_fields` (from `into_wire_record(_async)` and generated tool clients) and the
  schema-model path uses `SchemaValue::rollback_input_resources` (`@agents.encode_invocation_input`,
  the reflection transport, `@tool.ToolClient` and the reflected tool clients). Output payloads are
  not inputs: `into_wire_payload_record_async` (multi-field tool errors) drops the cards of a
  payload that fails to encode. Every other release, such as `@schema.release_wire` and
  `SchemaValue::release_resources`, drops cards. The sync `schema_value_to_wit` rejects a native
  stream before it moves any capability.
- `ScopeCard` is a separate type. `derive_scope` returns it, and `wallet()` returns the scope card
  lent to the current invocation as `WalletCard::Scope`. It has `id`, `parents` (root card ids),
  `expires_at` (the earliest root expiry), `inspect`, `drop` and `is_moved`, can be a
  `scope_parents` entry of `derive_scope`, and has no
  revoke, install, persistent derive, schema or wire support. A scope card is valid only during the
  invocation that derived or received it; after it the host retires the handle, so attaching it is denied and
  deriving from it is not permitted, while dropping it stays safe.
- Every `golem:permissions` import except `kernel-introspection` is `async func`, so every card
  operation except `drop` and `is_moved`, and `wallet()`, `wallet_version()`,
  `derive_from_wallet` and `derive_scope`, are `async` and raise `Error`: a refusal is a
  `PermissionError`. A card's holder counts the pending host calls that borrow its handle
  (`@card.with_borrowed`, `@card.with_borrowed_scope`); `derive_scope` borrows every parent before
  the host call. Moving or dropping a card meanwhile aborts the invocation. `revoke` and `install`
  take the handle when they are called. The fake host in `scripts/run-wasm-test.mjs` implements
  these imports with the `[async-lower]` ABI.
- `PermissionError` mirrors the WIT `permission-error`. `permissions/moon.pkg` turns the
  `partial_match` warning into an error, so a new WIT case breaks the build at the exhaustive
  conversion.
- `CardId` has only `Eq` and `Hash`; `Show`, `Debug` and `ToJson` print `CardId(<redacted>)`.
- Awaited RPC calls (`@rpc.AgentClient::invoke_and_await`, the reflection clients' awaited
  `invoke*` methods, and the generated typed and bridge clients) take `scope_card? : ScopeCard` and
  fall back to a client default set with `set_default_scope_card`. Generated clients call
  `@rpc.AgentClient::check_scope_card` and the reflection transport checks the scope card before
  they encode the input, so a dropped scope card aborts before any argument card moves. The raw
  handle is resolved again after the encode, which can suspend.
  `internal/scope_card` borrows the raw handle for the host call. Trigger and schedule calls never
  attach a scope card.
- The registry in `internal/permission_card` records the raw handle of every present holder.
  Decoding a wire tree (`FromWire`, `schema_value_from_wit`) rejects a permission-card node whose
  handle a holder already owns, and the drop paths for wire trees skip such handles. Host-call
  results use `@card.adopt`, which empties a stale holder of the same index.
- The generated raw `@types.PermissionCard` is a `pub(all)` wrapper around a resource index, so
  code that imports the raw interface packages can build one from an `Int` and put it in a raw
  wire tree. Decoding such a tree yields a card only when no held card owns the index; the host
  traps on an unknown handle, and a known one carries only authority that the agent already has
  through the raw bindings. Authority is always host-enforced: the worst case is aliasing a raw
  handle that no SDK card holds, never forged authority.
- Unit tests run against a fake `golem:permissions` host in `scripts/run-wasm-test.mjs`. Test
  binaries export no allocator, so a test hands guest-allocated buffers to the fake host with
  `golem:test#push-permission-host-buffer` before it calls a function that returns strings or
  lists.

### Durability

The raw durability system in `interface/golem/durability/durability/` opens a custom durable
invocation with a typed request. A live invocation returns an affine resource whose `finish` method
consumes it and persists the typed response; a completed invocation returns its persisted response
for replay. Dropping an unfinished live resource leaves the invocation incomplete so recovery
re-executes its whole body.

SDK and library code should normally use `@api.durable` or `@api.durable_async`. These combinators
own the live resource, run the body only for a live invocation, finish it after the body completes,
and decode the recorded response during replay.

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
admit concurrently by default. Use `#derive.agent(serial)` or `#derive.agent(serial=true)` for serial admission. Use `@agents.Mutex` to protect shared state across awaits. Start invocation-owned background work with `ctx.spawn`; it shares `ctx.signal()` and retains the caller after the result. When the result returns, new background host calls use the agent's own authority without the invocation's lent scope card or another invocation's scope card. Calls admitted before the result retain their admitted authority.

## Current State & What Works

- WIT bindings are generated in one pass against `golem:core/types@2.0.0` +
  `golem:agent@2.0.0` and the P3 WASI CLI, filesystem, clocks, and HTTP interfaces. The pinned Golem
  wit-bindgen fork emits genuine component-model async exports for initialize, invoke, snapshot
  save, and snapshot load.
- Promise, webhook, filesystem, HTTP, and RPC wrappers use P3 futures/streams and MoonBit async
  functions; active SDK code no longer imports `wasi:io/poll` or calls P2 stream `subscribe`.
- The agent registry + dispatch pattern is implemented over the new `SchemaValueTree` carrier.
- The schema model (`schema_model`) and serialization traits (`schema`) are complete: `IntoSchema` /
  `FromSchema` for all primitives and compounds (`Option`, `Array`, `Result`, `Map`, `Bytes`, tuples
  2–8), recursive/self-referential custom types, plus record/enum/variant helpers for generated code.
- Multimodal is schema-native (`multimodal` package: `Multimodal[T]` + `MultimodalModality`,
  `list<variant>` with `role = multimodal`).
- Unstructured text/binary is schema-native (`@schema.UnstructuredText[L]` /
  `@schema.UnstructuredBinary[M]`, role-marked `variant { inline, url }`).
- Code generation is complete: `reexports` (→ `golem_reexports.mbt` + `moon.pkg`) and `agents`
  (→ `golem_agents.mbt`, `golem_derive.mbt`, `golem_clients.mbt`).
- The example package `golem_sdk_example1/golem_moonbit_examples` (8 agents) builds and deploys
  end-to-end. Its async `WebhookAgent.wait_for_webhook` invocation suspends in the local executor
  while awaiting a promise, resumes after an external HTTP POST, and returns that POST body.
- Agent mode (durable/ephemeral), prompt hints, code-first config (`Config[T]`/`Secret[T]`), HTTP
  mounts, and agent-to-agent RPC are supported.
- **No legacy carriers anywhere** — `WitValue`/`WitType`/`WitNode`/`WitTypeNode`/`DataValue`/
  `DataSchema`/`ElementValue`/`ElementSchema` and the deleted `builder`/`extractor`/`agents/types`
  packages are gone from the SDK, the tools, the generated stubs, and the example.

## Build & Test Commands

```sh
# In golem_sdk/ (the library, WASM target):
moon check --target wasm          # Type-check
moon build --target wasm          # Build
./scripts/run-sdk-tests.sh         # Run tests with Golem host-import support
moon info && moon fmt             # Regenerate .mbti and format
./scripts/regen-bindings.sh        # Regenerate with the Golem wit-bindgen fork branch
./scripts/check-generated-bindings.sh # Regenerate twice and verify deterministic output

# In golem_sdk_tools/ (the codegen CLI, native target):
moon check
moon test
moon info && moon fmt
moon run cmd -- reexports <sdk-path> <target-dir>
moon run cmd -- agents <project-root> --component-dir <component-dir>

# In golem_sdk_example1/ (the example/template):
moon check --target wasm
moon build --target wasm --release --target-dir _build
# Component link (release):
wasm-tools component embed ../golem_sdk/wit \
  _build/wasm/release/build/golemcloud/golem_sdk_example1/golem_moonbit_examples/golem_moonbit_examples.wasm \
  --world agent-guest --encoding utf16 --output _build/wasm/release/golem_moonbit_examples.embed.wasm
wasm-tools component new \
  _build/wasm/release/golem_moonbit_examples.embed.wasm \
  --output _build/wasm/release/golem_moonbit_examples.agent.wasm
wasm-tools validate --features all _build/wasm/release/golem_moonbit_examples.agent.wasm
```

The example's `golem.yaml` drives the same pipeline (codegen → `moon build` → `wasm-tools`) under
`golem build`. The final component WASM is at
`golem_sdk_example1/_build/wasm/release/golem_moonbit_examples.agent.wasm`.

## Release Script

`sdks/moonbit/release.sh` toggles `golem_sdk_example1` between **development mode** (the local SDK
selected through `moon.work`, relative tool paths) and **release/template mode** (versioned
mooncakes imports; tools run through a pinned `moonx` package).

```sh
./release.sh 0.1.0              # same version for SDK and tools
./release.sh 0.1.0 0.2.0        # different versions for SDK and tools
./release.sh --dev             # revert to the local workspace SDK for in-repo development
```

Release mode rewrites the SDK import in the example's `moon.mod` and the tool/SDK paths in
`golem.yaml`. It changes tool commands to `moonx golemcloud/golem_sdk_tools/cmd@<version> --` and
uses standalone artifact paths for a copied example outside this workspace. It does not publish
anything. Both modules must be published to mooncakes.io, and the tools release must include the
prebuilt Wasm asset required by `moonx`. Do not add `bin-deps` or run no-argument `moon install`.

CLI-generated applications include their own `moon.work` and use workspace artifact paths. Keep
local SDK and bridge module directories in that workspace, with module imports in `moon.mod` and
package imports in `moon.pkg`. Golem prepares sources with `moon tree --package --target wasm`.

## Coding Conventions

- MoonBit blocks are separated by `///|` — order is irrelevant.
- `snake_case` for functions/values, `UpperCamelCase` for types/enums.
- Files generated by `wit-bindgen` are marked `// Generated by wit-bindgen ... DO NOT EDIT!`.
- Files generated by `golem_sdk_tools` are marked `// Generated by golem_sdk_tools — DO NOT EDIT!`.
- SDK stub files (`gen/interface/*/stub.mbt`) ARE maintained by hand despite living in `gen/`.
- The SDK supports `wasm` and `wasm-gc`; check affected packages on both targets. Keep `wasm` as the default.
- Prefer `inspect()` snapshot tests (`moon test --update`); use `assert_eq` for structural checks.
- Run `moon fmt` for changed MoonBit source and `moon info` when public interfaces change; review generated `.mbti` diffs.
- Run targeted `./scripts/run-sdk-tests.sh <package-or-file>` commands first. Use the script without
  arguments for module-wide tests; it supplies Golem host imports for generated WASM packages.

## Important Technical Notes

- The SDK targets `wasm` by default (`preferred_target = "wasm"` in `moon.mod`); `wasm-gc` is opt-in.
- String encoding is **UTF-16** (passed to `wasm-tools component embed --encoding utf16`).
- `wasm` uses the linear MoonBit runtime for canonical ABI buffers. `wasm-gc` uses `gen/cabi` for linear buffers and copies values to and from GC objects. Use `@gen.mbt_ffi_cabi_realloc` in handwritten ABI fixtures, not object addresses or private linear-runtime allocation functions.
- The `agents` package holds module-level mutable state (a singleton `AgentState`).
- WASM exports are linked via `moon.pkg` `link` config — auto-generated by the `reexports` tool.
- Generated files (`golem_reexports.mbt`, `golem_agents.mbt`, `golem_derive.mbt`, `golem_clients.mbt`)
  must not be edited by hand.
- Multiple agents can coexist in one package — all registered in the single generated `fn init {}`.

## Dependencies & Tools

- **wit-bindgen** — Golem's `wit-bindgen-golem-2.0` branch. It combines released 0.63.0's MoonBit
  component-model async support with Golem's outline-lift, named-memory-lowering, and export
  disambiguation changes, 64 KiB component byte-stream batching, shared cross-interface export ABI
  lifting and lowering, and
  deterministic bindings. Bindings are regenerated via
  `scripts/regen-bindings.sh`, which checks the expected release line and applies the s8/s16
  sign-extension fix in post-processing. Use `scripts/install-wit-bindgen.sh` to install
  the pinned Git revision.
- **wasm-tools** — `component embed` (adds WIT type info) and `component new` (creates the Component
  Model WASM).
- **moon** — MoonBit build tool.
- **moonbitlang/parser** (0.4.9) — source parsing, AST construction, and formatting for `golem_sdk_tools`.
- **moonbitlang/lexer** (0.4.5) — lexer primitives used by the parser integration.
- **moonbitlang/x** (0.5.1) — filesystem + env args for `golem_sdk_tools`.
