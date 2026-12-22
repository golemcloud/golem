---
name: golem-create-agent-instance-moonbit
description: "Pre-creating MoonBit Golem actor (agent) instances via CLI. Use when asked to create or initialize an actor instance without invoking any method."
---

# Creating a Golem Actor Instance with `golem actor new`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor new <AGENT_ID> [OPTIONS]
```

This **creates a new actor instance** without invoking any method on it. The actor is initialized with its constructor parameters and starts in an idle state, ready to receive invocations. If the actor's component has not been deployed yet and the CLI is run from an application directory, it will automatically build and deploy the component first.

Unlike `golem actor invoke`, which implicitly creates the actor on first call, `golem actor new` explicitly pre-creates the actor — useful when you need to set environment variables or configuration at creation time.

## Actor ID Format

The actor ID identifies the actor type and its constructor parameters:

```
AgentTypeName(param1, param2, ...)
```

The actor ID can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Standalone actor name |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

For actors with no constructor parameters, use empty parentheses: `AgentTypeName()`.

## MoonBit-Specific Notes

- Actor type names use `PascalCase` — the struct name from the MoonBit source
- Constructor parameters match the `fn AgentName::new(...)` signature

## Examples

### Create an actor with no constructor parameters

```shell
golem actor new 'MyAgent()'
```

### Create an actor with constructor parameters

```shell
golem actor new 'ChatRoom("general")'
```

### Create an actor with environment variables

```shell
golem actor new 'MyAgent("user-123")' --env API_KEY=sk-abc123 --env LOG_LEVEL=debug
```

### Create an actor with configuration

```shell
golem actor new 'MyAgent()' --config max_retries=5 --config timeout_seconds=30
```

### Create an actor in a specific environment

```shell
golem actor new 'staging/MyAgent("user-123")'
```

### Combine environment variables and configuration

```shell
golem actor new 'OrderProcessor("us-east")' \
  --env DATABASE_URL=postgres://... \
  --config batch_size=100 \
  --config retry_policy.max_attempts=3
```

## Available Options

| Option | Description |
|--------|-------------|
| `-e, --env <ENV=VAL>` | Environment variables visible to the actor (can be repeated) |
| `-c, --config <PATH=VALUE>` | Configuration entries for the actor, using dot-separated paths (can be repeated). Only configuration declared by the actor can be provided. If not provided, the default from the manifest (`agents.*.config`) is used. |

## Auto-Deploy

If the actor's component has not been deployed yet and the CLI is run from an application directory, `golem actor new` will automatically build and deploy the component before creating the actor.

## Value Syntax

The actor ID parameters use **MoonBit syntax**:

- Field names use `snake_case`
- Options: `Some(value)` / `None`
- Records: `MyRecord::{ field_one: 1, field_two: "hello" }`
- Enums/Variants: `MyEnum::VariantName` or `MyEnum::VariantName(value)`
- Tuples: `(1, "hello")`
- Results: `Ok(value)` / `Err(value)`

```shell
golem actor new 'UserManager(MyConfig::{ region: "us-east", max_connections: Some(10) })'
```

## When to Use `golem actor new` vs `golem actor invoke`

- Use `golem actor new` when you need to **pre-create** an actor with specific environment variables or configuration before any invocation.
- Use `golem actor invoke` when you want to call a method — the actor is created automatically on first invocation if it doesn't exist.
- An actor created with `golem actor new` can be invoked later with `golem actor invoke` using the same actor ID.
