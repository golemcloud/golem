---
name: golem-multi-instance-agent-rust
description: "Using phantom actors (agents) in Rust to create multiple actor instances with the same constructor parameters. Use when the user needs multiple distinct actors sharing constructor values, or asks about phantom actors, phantom IDs, getPhantom/newPhantom, or multi-instance actors in Rust."
---

# Phantom Actors in Rust

Phantom actors allow creating **multiple distinct actor instances** that share the same constructor parameters. Normally, an actor is uniquely identified by its constructor parameter values — calling `get` with the same parameters always returns the same actor. Phantom actors add an extra **phantom ID** (a UUID) to the identity, so you can have many independent instances with identical parameters.

The persistent identity and reconnect behavior below applies to durable actors only. For an
ephemeral type, a client is a logical proxy: each invocation gets an idempotency-key-derived
phantom execution identity. A completed execution is terminal, not a reusable stateful instance.

## Actor ID Format

A phantom actor's ID appends the phantom UUID in square brackets:

```
agent-type(param1, param2)[a09f61a8-677a-40ea-9ebe-437a0df51749]
```

A non-phantom actor ID has no bracket suffix:

```
agent-type(param1, param2)
```

## Creating and Addressing Phantom Actors (RPC)

The `#[agent_definition]` macro generates a `<AgentName>Client` with three constructor methods:

| Method | Description |
|--------|-------------|
| `get(params...)` | Get or create a **non-phantom** actor identified solely by its parameters |
| `new_phantom(params...)` | Create a **new phantom** actor with a freshly generated random UUID |
| `get_phantom(uuid, params...)` | Get or create a phantom actor with a **specific** UUID |

### Example

```rust
use golem_rust::{agent_definition, agent_implementation};

#[agent_definition]
pub trait Counter {
    fn new(name: String) -> Self;
    fn increment(&mut self) -> u32;
    fn get_value(&self) -> u32;
}

// --- In another actor, using the generated CounterClient: ---

// Non-phantom: always the same actor for the same name
let counter = CounterClient::get("shared".to_string());

// New phantom: creates a brand new independent instance
let phantom1 = CounterClient::new_phantom("shared".to_string());
let phantom2 = CounterClient::new_phantom("shared".to_string());
// phantom1 and phantom2 are different actors, both with name="shared"

// Retrieve the phantom ID to reconnect later
let id: golem_rust::Uuid = phantom1.phantom_id().unwrap();

// Reconnect to an existing phantom by its UUID
let same_as_phantom1 = CounterClient::get_phantom(id, "shared".to_string());
```

### WithConfig Variants

If the constructor injects `#[agent_config] config: Config<MyAgentConfig>`, additional methods
accept a `MyAgentConfigRpc` override record after the identity arguments (one record per injected
config parameter), not flattened config fields:

- `get_with_config(params..., config_overrides)`
- `new_phantom_with_config(params..., config_overrides)`
- `get_phantom_with_config(uuid, params..., config_overrides)`

For example, `MyAgentClient::get_with_config(name, MyAgentConfigRpc { foo: Some(42), ..Default::default() })`.
These are definition-derived guest clients; external bridge client configuration signatures differ.

## Querying the Phantom ID from Inside an Actor

An actor can check its own phantom ID using the `BaseAgent` trait:

```rust
use golem_rust::agentic::BaseAgent;

fn some_method(&self) -> Option<golem_rust::Uuid> {
    self.phantom_id()  // Returns Some(uuid) if this is a phantom actor, None otherwise
}
```

## HTTP-Mounted Phantom Actors

When an actor is mounted as an HTTP endpoint, you can set `phantom_agent = true` to make every incoming HTTP request create a **new phantom instance** automatically:

```rust
use golem_rust::{agent_definition, endpoint};

#[agent_definition(mount = "/api", phantom_agent = true)]
pub trait RequestHandler {
    fn new() -> Self;
    #[endpoint(post = "/handle")]
    fn handle(&self, input: String) -> String;
}
```

Each HTTP request will be handled by a fresh actor instance with its own phantom ID, even though all instances share the same (empty) constructor parameters.

## Key Points

- Phantom instances of durable types are **fully durable** — they persist just like regular durable actors.
- The phantom ID is a standard UUID (v4 by default when using `new_phantom`).
- `new_phantom` generates the UUID internally via `golem_rust::Uuid::new_v4()`.
- For durable types, `get_phantom` is idempotent: calling it with the same UUID and parameters returns the same actor.
- Phantom and non-phantom actors with the same constructor parameters are **different actors** — they do not share state.
