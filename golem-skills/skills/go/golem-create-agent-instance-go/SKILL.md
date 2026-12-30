---
name: golem-create-agent-instance-go
description: "Creating a new Go Golem actor (agent) instance with golem actor create or golem actor upsert. Use when the user asks to create, instantiate, or pre-create an actor without invoking a method in a Go Golem project."
---

# Creating a Go Golem Actor Instance with `golem actor create`

## Overview

`golem actor create` **creates a new actor instance** without invoking any method on it. The actor is initialized with its constructor parameters and starts in an idle state, ready to receive invocations. The command prints the new actor's actor ID, a UUID that Golem issues.

- Without `--keyed`, each call creates a **new actor without a key**, with a new actor ID. Such an actor is reachable only by its ID: `CounterAgent[<agent-id>]` or the bare `<agent-id>`.
- With `--keyed`, it creates the **keyed actor** of the constructor parameters: the actor that the key `CounterAgent("my-counter")` addresses. It fails when that keyed actor already exists.

`golem actor upsert` gets the keyed actor of the constructor parameters and creates it when it does not exist. It takes no environment variables or configuration.

`golem actor invoke` with a key also creates the keyed actor on first call. Use `golem actor create` when you need to set environment variables or configuration at creation time, or when you want an actor without a key.

Both `golem` and `golem-cli` can be used — every command below works with either binary.

## Steps

1. **Identify the actor** by its type name and constructor parameters (`CounterAgent("my-counter")`).
2. **Choose keyed or not** — `--keyed` — and any creation-time settings — `--env`, `--config` — if needed.
3. **Run `golem actor create`** to pre-create the instance (or `golem actor upsert` for the keyed actor without settings).
4. **Invoke it later** with `golem actor invoke`: by its key for a keyed actor, or by the printed actor ID (`'CounterAgent[<agent-id>]'`) for an actor without a key.

## Usage

```shell
golem actor create <AGENT_KEY> [--keyed] [OPTIONS]
golem actor upsert <AGENT_KEY>
```

## Actor Key Format

Both commands take a key: the actor type and its constructor parameters:

```
AgentTypeName(param1, param2, ...)
```

For a Go actor, the constructor parameters are the fields of its `ID` struct in declaration order. `CounterAgent`'s `ID` is `struct{ Name string }`, so its key is `CounterAgent("my-counter")`. For an actor whose `ID` has no fields (a singleton), use empty parentheses: `AgentTypeName()`.

The key can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Key without a prefix |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

## Examples

### Create an actor without a key

```shell
golem actor create 'CounterAgent("my-counter")'
# Invoke it by the actor ID that the command prints
golem actor invoke 'CounterAgent[<agent-id>]' increment
```

### Create the keyed actor

```shell
golem actor create --keyed 'CounterAgent("my-counter")'
# Invoke it by its key
golem actor invoke 'CounterAgent("my-counter")' increment
```

### Get or create the keyed actor

```shell
golem actor upsert 'CounterAgent("my-counter")'
```

### Create a singleton actor (no constructor parameters)

```shell
golem actor create --keyed 'CounterAgent()'
```

### Retry a create safely

```shell
# The same idempotency key returns the actor of the first create
golem actor create -i create-42 'CounterAgent("my-counter")'
```

### Create an actor with environment variables

```shell
golem actor create 'CounterAgent("my-counter")' --env API_KEY=sk-abc123 --env LOG_LEVEL=debug
```

### Create an actor with configuration

```shell
golem actor create 'CounterAgent("my-counter")' --config max_retries=5 --config timeout_seconds=30
```

### Create an actor in a specific environment

```shell
golem actor create 'staging/CounterAgent("my-counter")'
```

### Combine environment variables and configuration

```shell
golem actor create --keyed 'CounterAgent("my-counter")' \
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

## When to Use `golem actor create` vs `golem actor invoke`

- Use `golem actor create` when you need to **pre-create** an actor with specific environment variables or configuration before any invocation, or when you need an actor without a key.
- Use `golem actor invoke` with a key when you want to call a method — the keyed actor is created automatically on first invocation if it doesn't exist.
- A keyed actor can be invoked later by its key. An actor without a key can be invoked only by the actor ID that `golem actor create` prints.

## Value Syntax

Key parameters use Go syntax, read against the actor's schema:

- Strings `"my-counter"`, runes `'x'`, integers `5`, floats `2.5`, booleans `true` / `false`.
- Each exported field of a Go input struct is one positional parameter, named in lowerCamelCase with each initialism as one word (`AmountCents` → `amountCents`, `UserID` → `userId`, `APIKey` → `apiKey`).
- Structs, lists and tuples are composite literals without their type, with field names as published: `{zone: "a", level: 2}`, `{"x", "y"}`.
- Maps: `{ "k" => 1 }`. Options (pointer fields): the value itself, or `nil`. Results: `Ok(v)` / `Err(e)`.
- Enum constants and variant cases by their published name: `closed`, `card{number: "1"}`, `amount(42)`.
- Rich values as constructors: `Uuid("…")`, `Datetime("2026-01-01T00:00:00Z")`, `Duration("PT30S")` (or `30 * time.Second`).

For example: `golem actor invoke 'ShelfAgent({zone: "a", level: 2}, closed, {"x"})' describe '"fragile"' '{ "k" => 2 }'`.

## Key Constraints

- The constructor arguments must match the fields of the Go `ID` struct in order.
- If the component is not deployed yet and the CLI runs from an application directory, `golem actor create` and `golem actor upsert` auto-build and deploy it before creating the actor.
- `golem actor create` without `--keyed` creates a new actor on each call; repeat it with the same idempotency key (`-i`) to retry safely.
- Only configuration declared by the actor can be provided via `-c`.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-invoke-agent-go` | Invoke a method on the actor (creates it if absent) |
| `golem-trigger-agent-go` | Fire-and-forget invocation from the CLI |
| `golem-add-agent-go` | Define the actor, its `ID`, and its methods |
| `golem-multi-instance-agent-go` | Address many instances of an actor by ID |
