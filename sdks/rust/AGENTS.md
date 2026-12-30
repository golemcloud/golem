# Golem Rust SDK

## Overview

This directory contains the Rust SDK for building Golem components:
- `golem-rust` - Runtime API wrappers including the transaction API, durability, agentic framework, and value type conversions
- `golem-rust-macro` is a root-workspace dependency containing the procedural macros

## Building

```shell
cargo build              # Build all crates
cargo build -p golem-rust        # Build runtime crate
```

## Testing

Tests use [test-r](https://test-r.vigoo.dev).

**Important:** Each test file must enable test-r:
- In `lib.rs`: `#[cfg(test)] test_r::enable!();`
- In test files: `test_r::enable!();` at the top, then `use test_r::test;`

```shell
cargo test               # Run all tests
cargo test -p golem-rust # Test specific crate
cargo test -p golem-rust -- --nocapture  # Debug with output
```

Some tests require specific features:
```shell
cargo test -p golem-rust --features export_golem_agentic  # Agent tests
```

## Crate Structure

### golem-rust

| Module | Purpose |
|--------|---------|
| `bindings` | WIT-generated bindings via `wit_bindgen::generate!` |
| `transaction` | Transaction API for durable execution |
| `durability` | Durability helpers (requires `durability` feature) |
| `schema` | Re-exported `golem-schema` schema/value types and conversion traits (`IntoSchema`, `FromSchema`) |
| `agentic` | Agent framework (requires `export_golem_agentic` feature) |
| `json` | JSON serialization helpers (requires `json` feature) |

### golem-rust-macro (root workspace)

| Macro | Purpose |
|-------|---------|
| `#[derive(IntoSchema)]` | Derive schema/value encoding for structs/enums (re-exported from `golem-schema`) |
| `#[derive(FromSchema)]` | Derive schema/value decoding for structs/enums (re-exported from `golem-schema`) |
| `#[agent_definition]` | Define an agent trait with metadata |
| `#[agent_implementation]` | Implement an agent trait |
| `#[agent_client]` | Define a method-only or full caller-owned typed client |
| `#[derive(AllowedLanguages)]` | Define allowed languages for unstructured text |
| `#[derive(AllowedMimeTypes)]` | Define allowed MIME types for binary data |

## Feature Flags

| Feature | Description |
|---------|-------------|
| `default` | Enables `durability`, `json`, `macro` |
| `durability` | Durability helpers |
| `json` | JSON serialization via serde |
| `macro` | Re-exports `golem-rust-macro` |
| `export_golem_agentic` | Full agentic framework support |
| `export_load_snapshot` | Snapshot loading support |
| `export_save_snapshot` | Snapshot saving support |

| `jiff` | Jiff civil type and signed duration conversions; `jiff::Timestamp` support is always enabled |
| `uuid` | UUID type conversions (always enabled) |
| `url` | URL type conversions |
| `bytes` | Bytes type conversions |
| `bigdecimal` | BigDecimal type conversions |
| `rust_decimal` | Decimal type conversions |

## Code Style

- Follow Rust idioms and existing code conventions
- Check affected crates with `cargo fmt -p <crate> -- --check` and
  `cargo clippy -p <crate> --all-targets -- -Dwarnings`
- Use workspace-wide SDK formatting and clippy only for cross-crate changes
- Do not add unnecessary comments
- Use existing patterns from neighboring code

## WIT Dependencies

WIT files are synced from the parent repository. **Do not manually edit** files in `golem-rust/wit/deps/`.

To update WIT dependencies, run from the **repository root**:
```shell
cargo make wit
```

## Adding New Type Conversions

When adding schema/value support for new types, add it to `golem-schema` using
`IntoSchema` / `FromSchema`, then enable the corresponding `golem-schema`
feature from `golem-rust` if the type is backed by an optional dependency.

## Agent Definition Pattern

```rust
use golem_rust::{agent_definition, agent_implementation};

#[agent_definition]
trait MyAgent {
    fn new(init: String) -> Self;
    fn do_something(&self, input: String) -> String;
}

struct MyAgentImpl { /* fields */ }

#[agent_implementation]
impl MyAgent for MyAgentImpl {
    fn new(init: String) -> Self { /* ... */ }
    fn do_something(&self, input: String) -> String { /* ... */ }
}
```

Every implementation of an `#[agent_definition]` trait must be annotated with
`#[agent_implementation]`, including test or mock implementations. If the
attribute is forgotten, the compiler reports a missing hidden trait item named
`agent_implementation_annotation`; add `#[agent_implementation]` to the impl.

- Agents are concurrent by default. Methods take `&self` and share one agent value across overlapping invocations. Keep changing state in `Cell`, `RefCell` or an async mutex. Release `RefCell` borrows before `.await`; enable Clippy's `await_holding_refcell_ref` lint.
- Use `#[agent_definition(serial = true)]` when invocations must not overlap. Serial methods may take `&mut self`; the macro implements `ExclusiveAgent`, which `ResolvedAgent::exclusive` adapts to `BaseAgent`.
- `spawn_local` work may outlive the method's result. Spawned futures must be `'static` and retain the invocation that spawned them.

## Integration with Main Repository

This SDK is part of the main Golem repository but is **not built by `cargo make build`**. When changes affect platform integration, run the worker executor tests that exercise the changed SDK behavior:

```shell
# From repository root
cargo test -p golem-worker-executor-tests --test integration -- <affected-test> --report-time
```

Use a worker executor test group or `cargo make worker-executor-tests` only for broad SDK runtime, durability, value-conversion, or agent framework changes whose platform consumers cannot be isolated. SDK-only implementation, test, or documentation changes do not require root workspace checks.

## Testing Local SDK Changes

When using compiled `golem` or `golem-cli` binaries, newly generated Golem applications use **fixed SDK versions from crates.io** by default.

To test local SDK changes, set the `GOLEM_RUST_PATH` environment variable:

```shell
export GOLEM_RUST_PATH=/path/to/golem/sdks/rust/golem-rust
golem-cli app new my-test-app      # Will use local SDK
```

This is useful for:
- Running CLI integration tests with local SDK modifications
- Manually creating test applications to verify SDK changes
- Debugging SDK issues in real component scenarios
