---
name: golem-add-agent-rust
description: "Adding a new Rust actor (agent) to a Golem component. Use when the user asks to create, add, or define a new actor type, implement an actor trait, or add actor methods in a Rust Golem project."
---

# Adding a New Actor to a Rust Golem Component

## Overview

An **actor** is a durable, stateful unit of computation in Golem. Each actor type is defined as a trait annotated with `#[agent_definition]` and implemented on a struct annotated with `#[agent_implementation]`.

## Steps

1. **Create the actor module** — add a new file `src/<agent_name>.rs`
2. **Define the actor trait** — annotate with `#[agent_definition]`
3. **Implement the actor** — annotate with `#[agent_implementation]`
4. **Re-export from `lib.rs`** — add `mod <agent_name>;` and `pub use <agent_name>::*;`
5. **Build** — run `golem build` to verify

## Actor Definition

```rust
use golem_rust::{agent_definition, agent_implementation};
use std::cell::Cell;

#[agent_definition]
pub trait MyAgent {
    // Constructor parameters form the actor's key.
    // Addressed by its key, the same parameters reach the same actor.
    fn new(name: String) -> Self;

    // Actor methods — can be sync or async
    fn get_count(&self) -> u32;
    fn increment(&self) -> u32;
    async fn fetch_data(&self, url: String) -> String;
}

struct MyAgentImpl {
    name: String,
    count: Cell<u32>,
}

#[agent_implementation]
impl MyAgent for MyAgentImpl {
    fn new(name: String) -> Self {
        Self { name, count: Cell::new(0) }
    }

    fn get_count(&self) -> u32 {
        self.count.get()
    }

    fn increment(&self) -> u32 {
        self.count.set(self.count.get() + 1);
        self.count.get()
    }

    async fn fetch_data(&self, url: String) -> String {
        // Use golem_rust::http for WASI HTTP p3 requests
        todo!()
    }
}
```

## Custom Types

All parameter and return types must support the schema and wire traits. For custom types, derive `Schema`, which supplies `IntoSchema`, `FromSchema`, `IntoWire`, `FromWire`, and `WireSchema`:

```rust
use golem_rust::Schema;
use serde::{Serialize, Deserialize};

#[derive(Clone, Schema, Serialize, Deserialize)]
pub struct MyData {
    pub field1: String,
    pub field2: u32,
}
```

## Returning Failures

Actor methods should distinguish between **domain errors** (expected failure outcomes) and **uncaught errors**:

- **Panics** fail the invocation without retry. They do not repeat completed effects.
- **Domain errors** that the caller should observe as a normal failure result must be expressed in the method's return type using `Result<T, E>`. The error type `E` must derive `Schema` like any other custom type.

```rust
use golem_rust::{agent_definition, agent_implementation, Schema};
use serde::{Serialize, Deserialize};

#[derive(Clone, Debug, Schema, Serialize, Deserialize)]
pub enum WithdrawError {
    InsufficientFunds { available: u64 },
    AccountClosed,
}

#[agent_definition(serial = true)]
pub trait Wallet {
    fn new(owner: String) -> Self;

    fn withdraw(&mut self, amount: u64) -> Result<u64, WithdrawError>;
}

struct WalletImpl {
    owner: String,
    balance: u64,
    closed: bool,
}

#[agent_implementation]
impl Wallet for WalletImpl {
    fn new(owner: String) -> Self {
        Self { owner, balance: 0, closed: false }
    }

    fn withdraw(&mut self, amount: u64) -> Result<u64, WithdrawError> {
        if self.closed {
            return Err(WithdrawError::AccountClosed);
        }
        if amount > self.balance {
            return Err(WithdrawError::InsufficientFunds { available: self.balance });
        }
        self.balance -= amount;
        Ok(self.balance)
    }
}
```

Returning `Err(WithdrawError::...)` completes the invocation successfully — the caller receives the error as a value. The `?` operator propagates an error through the method's return type; it does not panic. Panicking with `unwrap()`, `expect()`, or `panic!()` instead fails the invocation without retry.

## Key Constraints

- All actor method parameters are passed by value (no references)
- All custom types need the `Schema` derive
- Constructor parameters form the actor's key — `MyAgent("name")` and `MyAgentClient::upsert(...)` with the same parameters reach the same keyed actor. Every actor also has an actor ID, a UUID that Golem issues
- Keyed actors are created implicitly on first invocation — no separate creation step; `golem actor create` without `--keyed` and the client's `create` without `keyed` make actors without a key (see `golem-multi-instance-agent-rust`)
- Invocations overlap by default on one thread. Use `&self` with `Cell`, `RefCell` or an async mutex for changing state. Release `RefCell` borrows before `.await`; enable Clippy's `await_holding_refcell_ref` lint under `[lints.clippy]` in `Cargo.toml`.
- Use `#[agent_definition(serial = true)]` to admit one invocation at a time and allow `&mut self`. Webhook deliveries still run while a serial method waits.
- `golem_rust::agentic::spawn_local` starts `'static` work that may outlive the method result and retains the invocation that spawned it.
- **Never use `block_on`** — all actor methods run in an async context. Use `async` methods and `.await` instead of blocking on futures
