---
name: golem-create-agent-instance-go
description: "Creating a new Go Golem actor (agent) instance with golem actor new. Use when the user asks to create, instantiate, or pre-create an actor without invoking a method in a Go Golem project."
---

# Creating a Go Golem Actor Instance with `golem actor new`

## Overview

`golem actor new` **creates a new actor instance** without invoking any method on it. The actor is initialized with its constructor parameters and starts in an idle state, ready to receive invocations.

Unlike `golem actor invoke` — which implicitly creates the actor on first call — `golem actor new` explicitly pre-creates it, which is useful when you need to set environment variables or configuration at creation time.

Both `golem` and `golem-cli` can be used — every command below works with either binary.

## Steps

1. **Identify the actor** by its type name and constructor parameters (`CounterAgent("my-counter")`).
2. **Choose any creation-time settings** — `--env`, `--config` — if needed.
3. **Run `golem actor new`** to pre-create the instance.
4. **Invoke it later** with `golem actor invoke` using the same actor ID.

## Usage

```shell
golem actor new <AGENT_ID> [OPTIONS]
```

## Actor ID Format

The actor ID identifies the actor type and its constructor parameters:

```
AgentTypeName(param1, param2, ...)
```

For a Go actor, the constructor parameters are the fields of its `ID` struct in declaration order. `CounterAgent`'s `ID` is `struct{ Name string }`, so its ID is `CounterAgent("my-counter")`. For an actor whose `ID` has no fields (a singleton), use empty parentheses: `AgentTypeName()`.

The actor ID can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Standalone actor name |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

## Examples

### Create an actor with constructor parameters

```shell
golem actor new 'CounterAgent("my-counter")'
```

### Create a singleton actor (no constructor parameters)

```shell
golem actor new 'CounterAgent()'
```

### Create an actor with environment variables

```shell
golem actor new 'CounterAgent("my-counter")' --env API_KEY=sk-abc123 --env LOG_LEVEL=debug
```

### Create an actor with configuration

```shell
golem actor new 'CounterAgent("my-counter")' --config max_retries=5 --config timeout_seconds=30
```

### Create an actor in a specific environment

```shell
golem actor new 'staging/CounterAgent("my-counter")'
```

### Combine environment variables and configuration

```shell
golem actor new 'CounterAgent("my-counter")' \
  --env DATABASE_URL=postgres://... \
  --config batch_size=100 \
  --config retry_policy.max_attempts=3
```

## Available Options

| Option | Description |
|--------|-------------|
| `-e, --env <ENV=VAL>` | Environment variables visible to the actor (can be repeated) |
| `-c, --config <PATH=VALUE>` | Configuration entries for the actor, using dot-separated paths (can be repeated). Only configuration declared by the actor can be provided. If not provided, the default from the manifest (`agents.*.config`) is used. |

## When to Use `golem actor new` vs `golem actor invoke`

- Use `golem actor new` when you need to **pre-create** an actor with specific environment variables or configuration before any invocation.
- Use `golem actor invoke` when you want to call a method — the actor is created automatically on first invocation if it doesn't exist.
- An actor created with `golem actor new` can be invoked later with `golem actor invoke` using the same actor ID.

## Value Syntax

Actor ID parameters use Go syntax, read against the actor's schema:

- Strings `"my-counter"`, runes `'x'`, integers `5`, floats `2.5`, booleans `true` / `false`.
- Each exported field of a Go input struct is one positional parameter, named in lowerCamelCase with each initialism as one word (`AmountCents` → `amountCents`, `UserID` → `userId`, `APIKey` → `apiKey`).
- Structs, lists and tuples are composite literals without their type, with field names as published: `{zone: "a", level: 2}`, `{"x", "y"}`.
- Maps: `{ "k" => 1 }`. Options (pointer fields): the value itself, or `nil`. Results: `Ok(v)` / `Err(e)`.
- Enum constants and variant cases by their published name: `closed`, `card{number: "1"}`, `amount(42)`.
- Rich values as constructors: `Uuid("…")`, `Datetime("2026-01-01T00:00:00Z")`, `Duration("PT30S")` (or `30 * time.Second`).

For example: `golem actor invoke 'ShelfAgent({zone: "a", level: 2}, closed, {"x"})' describe '"fragile"' '{ "k" => 2 }'`.

## Key Constraints

- The constructor arguments must match the fields of the Go `ID` struct in order.
- If the component is not deployed yet and the CLI runs from an application directory, `golem actor new` auto-builds and deploys it before creating the actor.
- Only configuration declared by the actor can be provided via `-c`.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-invoke-agent-go` | Invoke a method on the actor (creates it if absent) |
| `golem-trigger-agent-go` | Fire-and-forget invocation from the CLI |
| `golem-add-agent-go` | Define the actor, its `ID`, and its methods |
| `golem-multi-instance-agent-go` | Address many instances of an actor by ID |
