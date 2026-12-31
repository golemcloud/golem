---
name: golem-invoke-agent-go
description: "Invoking a Go Golem actor (agent) method from the CLI and waiting for its result. Use when the user asks to call, invoke, or run a method on a deployed actor in a Go Golem project."
---

# Invoking a Go Golem Actor with `golem actor invoke`

## Overview

`golem actor invoke` calls a method on a deployed actor and **waits for the result**. An actor addressed by its key is created automatically on first invocation if it does not exist yet. Standard output, error, and log streams from the actor are streamed live to the terminal by default.

Both `golem` and `golem-cli` can be used — every command below works with either binary.

## Steps

1. **Identify the actor** by its key — type name and constructor parameters (`CounterAgent("my-counter")`) — or by its actor ID (`CounterAgent[<agent-id>]`).
2. **Pick the method** to call (the WIT name, e.g. `increment`, `add`, `value`).
3. **Run `golem actor invoke`** with the actor's key (or actor ID), method name, and any arguments.
4. **Read the result** — text by default, or `--format json` / `--format yaml` for machine output.

## Usage

```shell
golem actor invoke <AGENT_ADDRESS> <FUNCTION_NAME> [ARGUMENTS...]
```

## Encoding Parameters

Pass one shell argument per exported field of the method's input struct, in declaration order. Do not pass a JSON object wrapping all fields. A struct-valued field is one argument.

Keep the order of the input struct's fields. Awaited, triggered, and scheduled invocations share the same CLI argument parser.

| Method | CLI method and arguments |
|--------|--------------------------|
| `Method[PromptIn, golem.Unit]("prompt")` with `type PromptIn struct{ Text string }` | `prompt '"hello"'` |
| `Method[SubmitIn, golem.Unit]("submit")` with `type SubmitIn struct{ Request Request }` and `type Request struct{ Text string }` | `submit '{text: "hello"}'` |
| `Method[ProcessOrderIn, golem.Unit]("processOrder")` with `type ProcessOrderIn struct{ OrderID string; Quantity uint32 }` | `processOrder '"order-456"' 42` |
| `Method[golem.Unit, []string]("history")` | `history` |

For a method whose input is `golem.Unit` or has no user-supplied fields, omit arguments; `history '{}'` supplies an extra argument. Quote each Go literal as one shell argument. For a string field, if Go literal parsing fails, the CLI uses the argument as raw text. Passing `'{"text": "hello"}'` to `prompt` therefore passes that entire JSON text as the string; it does not extract `text`.

Custom HTTP endpoints use a different rule: structured JSON bodies contain the named body fields, even for one field. The `submit` method above needs `{"request": {"text": "hello"}}` over HTTP when `Request` is a body field. Path/query/header fields are not body fields; unstructured text and binary fields use raw bodies. Load `golem-http-params-go` for HTTP mapping.

`--format json` selects output formatting, not input encoding. Triggered and scheduled CLI invocations use the same positional arguments.

## Actor Address Format

The address names the actor in one of two ways:

```
AgentTypeName(param1, param2, ...)   # a key: the keyed actor of these constructor parameters
AgentTypeName[<agent-id>]            # an actor ID: the UUID that Golem issued for the actor
<agent-id>                           # the bare actor ID
```

A key addresses the keyed actor of the constructor parameters, and the invocation creates it if it does not exist yet. An actor created without a key (`golem actor create` without `--keyed`) is reachable only by its actor ID.

For a Go actor, the constructor parameters are the fields of its `ID` struct in declaration order. `CounterAgent`'s `ID` is `struct{ Name string }`, so its key is `CounterAgent("my-counter")`. For an actor whose `ID` has no fields (a singleton), use empty parentheses: `AgentTypeName()`.

The address can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Key without a prefix |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

## Examples

### Invoke a method with no parameters

```shell
golem actor invoke 'CounterAgent("my-counter")' increment
```

### Invoke a method with an argument

`add` takes one parameter (the `By` field of `AddIn`), passed positionally:

```shell
golem actor invoke 'CounterAgent("my-counter")' add 5
```

### Read the current value

```shell
golem actor invoke 'CounterAgent("my-counter")' value
```

### Invoke in a specific environment

```shell
golem actor invoke 'staging/CounterAgent("my-counter")' value
```

### Invoke an actor by its actor ID

```shell
golem actor invoke 'CounterAgent[<agent-id>]' value
```

### Invoke with an explicit idempotency key

```shell
golem actor invoke -i my-unique-key 'CounterAgent("my-counter")' increment
```

## Output

Text output renders return values in Go syntax, as in the value syntax below. Methods returning `golem.Unit` or no value print `void` in text mode.

For machine-readable output, use `--format json` or `--format yaml`. A single return value includes `result` plus `resultJson`; multiple return values include `result` plus `resultsJson`; methods returning no value omit result fields.

## Available Options

| Option | Description |
|--------|-------------|
| `-t, --trigger` | Only trigger the invocation without waiting for the result (fire-and-forget) |
| `-i, --idempotency-key <KEY>` | Set a specific idempotency key; use `"-"` for auto-generated |
| `--no-stream` | Disable live streaming of actor stdout/stderr/log |
| `--schedule-at <DATETIME>` | Schedule the invocation at a specific time (requires `--trigger`; ISO 8601 format) |
| `--expected-fingerprint <UUID>` | Fail, and run nothing, unless the actor is the incarnation with this fingerprint |

## Value Syntax

Key parameters and method arguments use Go syntax, read against the actor's schema:

- Strings `"my-counter"`, runes `'x'`, integers `5`, floats `2.5`, booleans `true` / `false`.
- Each exported field of a Go input struct is one positional parameter, named in lowerCamelCase with each initialism as one word (`AmountCents` → `amountCents`, `UserID` → `userId`, `APIKey` → `apiKey`).
- Structs, lists and tuples are composite literals without their type, with field names as published: `{zone: "a", level: 2}`, `{"x", "y"}`.
- Maps: `{ "k" => 1 }`. Options (pointer fields): the value itself, or `nil`. Results: `Ok(v)` / `Err(e)`.
- Enum constants and variant cases by their published name: `closed`, `card{number: "1"}`, `amount(42)`.
- Rich values as constructors: `Uuid("…")`, `Datetime("2026-01-01T00:00:00Z")`, `Duration("PT30S")` (or `30 * time.Second`).

For example: `golem actor invoke 'ShelfAgent({zone: "a", level: 2}, closed, {"x"})' describe '"fragile"' '{ "k" => 2 }'`.

## Key Constraints

- `golem actor invoke` **blocks** until the actor returns; use `--trigger` for fire-and-forget.
- Every invocation uses an idempotency key (auto-generated if not supplied), guaranteeing at-most-once execution even if the CLI retries.
- If the component is not deployed yet and the CLI runs from an application directory, the command auto-builds and deploys it before invoking.
- The key's constructor arguments must match the fields of the Go `ID` struct in order.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-trigger-agent-go` | Fire-and-forget invocation from the CLI (`--trigger`) |
| `golem-schedule-agent-go` | Schedule a future invocation from the CLI |
| `golem-create-agent-instance-go` | Pre-create an actor instance (`golem actor create`) |
| `golem-add-agent-go` | Define the actor and its methods |
