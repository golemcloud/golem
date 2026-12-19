---
name: golem-trigger-agent-moonbit
description: "Triggering a fire-and-forget invocation of a MoonBit Golem actor (agent). Use when asked to trigger, fire, or enqueue a method call without waiting for the result."
---

# Triggering a Fire-and-Forget Actor Invocation

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor invoke --trigger <AGENT_ID> <FUNCTION_NAME> [ARGUMENTS...]
```

The `--trigger` (or `-t`) flag sends the invocation request to the actor and **returns immediately** without waiting for the result. The invocation is enqueued and executed asynchronously by the Golem runtime.

## When to Use Trigger

- When the caller does not need the return value
- When you want to start a long-running operation without blocking
- When enqueuing work for background processing
- When combined with `--schedule-at` for future execution

## MoonBit-Specific Notes

- Method names use `snake_case` — the same as written in the MoonBit source code
- Actor type names use `PascalCase` — the struct name from the MoonBit source

## Examples

### Trigger a method with no wait

```shell
golem actor invoke --trigger 'MyAgent()' start_background_job '"job-123"'
```

### Trigger in a specific environment

```shell
golem actor invoke --trigger 'staging/MyAgent("user-123")' send_notification '"Your order is ready"'
```

### Trigger with an explicit idempotency key

```shell
golem actor invoke --trigger -i 'job-run-2024-01-15' 'BatchProcessor()' run_daily_report
```

## Available Options

| Option | Description |
|--------|-------------|
| `-t, --trigger` | **Required.** Trigger the invocation without waiting |
| `-i, --idempotency-key <KEY>` | Set a specific idempotency key; use `"-"` for auto-generated |
| `--no-stream` | Disable live streaming of actor stdout/stderr/log |
| `--schedule-at <DATETIME>` | Schedule the invocation at a specific time (ISO 8601 format, e.g. `2026-03-15T10:30:00Z`) |

## Difference from Regular Invoke

| | `golem actor invoke` | `golem actor invoke --trigger` |
|---|---|---|
| Waits for result | Yes | No |
| Returns value | Yes | Only the idempotency key |
| Streams output | Yes (by default) | No |
| Use case | Synchronous calls | Fire-and-forget / background work |

## Idempotency

Triggered invocations also use idempotency keys. If the same idempotency key is used, the invocation will not be executed again.

## Auto-Deploy

If the actor's component has not been deployed yet and the CLI is run from an application directory, the command will automatically build and deploy the component before triggering.

## Value Syntax

Pass one native argument per user-supplied method parameter in signature order, excluding `self` and config parameters. Skip host-injected `Principal` fields; do not supply a principal value or placeholder. Do not wrap all parameters in a JSON object. No-parameter methods take no arguments, not `'{}'`. `--format json` controls output only. Load `golem-invoke-agent-moonbit` for the string fallback and the different HTTP body rules. Awaited, triggered, and scheduled invocations share the same CLI argument parser.

The actor ID parameters and method arguments use **MoonBit syntax**:

- Field names use `snake_case`
- Options: `Some(value)` / `None`
- Records: `MyRecord::{ field_one: 1, field_two: "hello" }`
- Enums/Variants: `MyEnum::VariantName(value)`
- Tuples: `(1, "hello")`

This example assumes `pub fn MyAgent::send_email(self : Self, request : EmailRequest) -> Unit`, where `EmailRequest` has `to`, `subject`, and `body` string fields. Pass the single request value, not a wrapper containing `request`:

```shell
golem actor invoke --trigger 'MyAgent("user-123")' send_email 'EmailRequest::{ to: "alice@example.com", subject: "Hello", body: "World" }'
```
