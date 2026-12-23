---
name: golem-create-agent-instance-moonbit
description: "Pre-creating MoonBit Golem actor (agent) instances via CLI. Use when asked to create or initialize an actor instance without invoking any method."
---

# Creating a Golem Actor Instance with `golem actor create`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor create <AGENT_KEY> [--keyed] [OPTIONS]
golem actor upsert <AGENT_KEY>
```

`golem actor create` **creates a new actor instance** without invoking any method on it. The actor is initialized with its constructor parameters and starts in an idle state, ready to receive invocations. The command prints the new actor's actor ID, a UUID that Golem issues. If the actor's component has not been deployed yet and the CLI is run from an application directory, it will automatically build and deploy the component first.

- Without `--keyed`, each call creates a **new actor without a key**, with a new actor ID. Such an actor is reachable only by its ID: `AgentTypeName[<agent-id>]` or the bare `<agent-id>`.
- With `--keyed`, it creates the **keyed actor** of the constructor parameters: the actor that the key `AgentTypeName(params)` addresses. It fails when that keyed actor already exists.

`golem actor upsert` gets the keyed actor of the constructor parameters and creates it when it does not exist. It takes no environment variables or configuration.

`golem actor invoke` with a key also creates the keyed actor on first call. Use `golem actor create` when you need to set environment variables or configuration at creation time, or when you want an actor without a key.

## Actor Key Format

Both commands take a key: the actor type and its constructor parameters:

```
AgentTypeName(param1, param2, ...)
```

The key can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Key without a prefix |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

For actors with no constructor parameters, use empty parentheses: `AgentTypeName()`.

## MoonBit-Specific Notes

- Actor type names use `PascalCase` — the struct name from the MoonBit source
- Constructor parameters match the `fn AgentName::new(...)` signature

## Examples

### Create an actor without a key

```shell
golem actor create 'MyAgent()'
# Invoke it by the actor ID that the command prints
golem actor invoke 'MyAgent[<agent-id>]' <FUNCTION_NAME>
```

### Create the keyed actor

```shell
golem actor create --keyed 'ChatRoom("general")'
# Invoke it by its key
golem actor invoke 'ChatRoom("general")' <FUNCTION_NAME>
```

### Get or create the keyed actor

```shell
golem actor upsert 'ChatRoom("general")'
```

### Retry a create safely

```shell
# The same idempotency key returns the actor of the first create
golem actor create -i create-42 'MyAgent()'
```

### Create an actor with environment variables

```shell
golem actor create 'MyAgent("user-123")' --env API_KEY=sk-abc123 --env LOG_LEVEL=debug
```

### Create an actor with configuration

```shell
golem actor create 'MyAgent()' --config max_retries=5 --config timeout_seconds=30
```

### Create an actor in a specific environment

```shell
golem actor create 'staging/MyAgent("user-123")'
```

### Combine environment variables and configuration

```shell
golem actor create 'OrderProcessor("us-east")' \
  --env DATABASE_URL=postgres://... \
  --config batch_size=100 \
  --config retry_policy.max_attempts=3
```

## Available Options

The options of `golem actor create` (`golem actor upsert` takes none):

| Option | Description |
|--------|-------------|
| `--keyed` | Create the keyed actor of the constructor parameters; fail when it already exists |
| `-i, --idempotency-key <KEY>` | Idempotency key of the create; a create retried with the same key returns the actor of the first create |
| `-e, --env <ENV=VAL>` | Environment variables visible to the actor (can be repeated) |
| `-c, --config <PATH=VALUE>` | Configuration entries for the actor, using dot-separated paths (can be repeated). Only configuration declared by the actor can be provided. If not provided, the default from the manifest (`agents.*.config`) is used. |

## Auto-Deploy

If the actor's component has not been deployed yet and the CLI is run from an application directory, `golem actor create` and `golem actor upsert` will automatically build and deploy the component before creating the actor.

## Value Syntax

The key parameters use **MoonBit syntax**:

- Field names use `snake_case`
- Options: `Some(value)` / `None`
- Records: `MyRecord::{ field_one: 1, field_two: "hello" }`
- Enums/Variants: `MyEnum::VariantName` or `MyEnum::VariantName(value)`
- Tuples: `(1, "hello")`
- Results: `Ok(value)` / `Err(value)`

```shell
golem actor create 'UserManager(MyConfig::{ region: "us-east", max_connections: Some(10) })'
```

## When to Use `golem actor create` vs `golem actor invoke`

- Use `golem actor create` when you need to **pre-create** an actor with specific environment variables or configuration before any invocation, or when you need an actor without a key.
- Use `golem actor invoke` with a key when you want to call a method — the keyed actor is created automatically on first invocation if it doesn't exist.
- A keyed actor can be invoked later by its key. An actor without a key can be invoked only by the actor ID that `golem actor create` prints.
