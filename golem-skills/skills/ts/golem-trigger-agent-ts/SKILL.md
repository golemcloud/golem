---
name: golem-trigger-agent-ts
description: "Triggering a fire-and-forget invocation on a TypeScript Golem actor (agent). Use when asked to trigger, enqueue, or fire-and-forget an actor method invocation using golem actor invoke --trigger."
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

## Examples

### Trigger a method with no wait

```shell
golem actor invoke --trigger 'MyAgent()' startBackgroundJob '"job-123"'
```

### Trigger in a specific environment

```shell
golem actor invoke --trigger 'staging/MyAgent("user-123")' sendNotification '"Your order is ready"'
```

### Trigger with an explicit idempotency key

```shell
golem actor invoke --trigger -i 'job-run-2024-01-15' 'BatchProcessor()' runDailyReport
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

Pass one native argument per user-supplied `input` field in declaration order, not one JSON object wrapping the input map. Skip host-injected `Principal` fields; do not supply a principal value or placeholder. No-input methods take no arguments, not `'{}'`. `--format json` controls output only. Load `golem-invoke-agent-ts` for the string fallback and HTTP body rules; awaited, triggered, and scheduled invocations share the same CLI argument parser.

The actor ID parameters and method arguments use **TypeScript syntax**:

- Field names use `camelCase`
- Options: raw value or `undefined`
- Records: `{ fieldOne: 1, fieldTwo: "hello" }`
- Variants: `{ tag: "variant-name", value: 42 }`
- Tuples: `[1, "hello"]`

This example assumes `input: { request: z.object({ to: z.string(), subject: z.string(), body: z.string() }) }`. The unquoted fields belong to the single `request` value, not to the input map:

```shell
golem actor invoke --trigger 'MyAgent("user-123")' sendEmail '{ to: "alice@example.com", subject: "Hello", body: "World" }'
```
