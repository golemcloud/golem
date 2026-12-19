---
name: golem-create-agent-instance-effect
description: "Pre-creating Effect-based Golem actor (agent) instances with golem actor new. Use when asked to create, instantiate, or initialize an actor without invoking a method."
---

# Creating an Effect Golem Actor Instance with `golem actor new`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor new <AGENT_ID> [OPTIONS]
```

This **creates a new actor instance** without invoking any method on it. The actor is initialized
with its actor id fields and starts idle, ready to receive invocations. If the actor's
component has not been deployed and the CLI is run from an application directory, the command
automatically builds and deploys the component first.

Unlike `golem actor invoke`, which implicitly creates an actor on its first call, `golem actor new`
explicitly pre-creates it. Use this when environment variables or typed configuration must be
supplied before any invocation.

The Effect SDK has no ordinary programmatic create-actor helper. Do not replace this command with a
typed RPC client or `newPhantom`; those APIs serve different purposes.

## Actor ID Format

The actor ID identifies the actor type and its actor id fields:

```
AgentTypeName(param1, param2, ...)
```

For an Effect actor declared with `defineAgent`, use the exact `name` string as `AgentTypeName` and
pass values in the declaration order of `id`. Do not infer the type name from the
exported TypeScript constant, filename, or description, and do not append an `Agent` suffix unless
it is present in `name`.

For example, this declaration is addressed as `Counter("c1")`, not `CounterAgent("c1")`:

```typescript
export const Counter = defineAgent({
  name: "Counter",
  id: { name: Schema.String },
  // ...
});
```

Before creating an instance, inspect the actor's `defineAgent` declaration or discover deployed
constructors with `golem actor-type list` and `golem actor-type get <AGENT_TYPE>`. If the CLI reports
that a type is not found, use the exact name from its list of available deployed constructors.

The actor ID can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Standalone actor name |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

For actors with no actor id fields, use empty parentheses: `AgentTypeName()`.

## Examples

### Create an actor with no actor id fields

```shell
golem actor new 'MyAgent()'
```

### Create an actor with actor id fields

```shell
golem actor new 'Counter("c1")'
```

### Create an actor with environment variables

```shell
golem actor new 'MyAgent("user-123")' --env API_KEY=[REDACTED:api-key] --env LOG_LEVEL=debug
```

### Create an actor with configuration

```shell
golem actor new 'MyAgent()' --config maxRetries=5 --config timeoutSeconds=30
```

### Create an actor in a specific environment

```shell
golem actor new 'staging/MyAgent("user-123")'
```

### Combine environment variables and configuration

```shell
golem actor new 'OrderProcessor("us-east")' \
  --env DATABASE_URL=postgres://... \
  --config batchSize=100 \
  --config retryPolicy.maxAttempts=3
```

## Available Options

| Option | Description |
|--------|-------------|
| `-e, --env <ENV=VAL>` | Environment variables visible to the actor (can be repeated) |
| `-c, --config <PATH=VALUE>` | Typed configuration entries using dot-separated paths (can be repeated). Only configuration declared by the actor can be provided. If omitted, defaults come from `agents.*.config` in the manifest. |

## Auto-Deploy

When run from an application directory, `golem actor new` automatically builds and deploys an
actor component that has not been deployed yet.

## Verify Creation Without Invoking a Method

Use `golem actor get` with the same actor ID to verify that the pre-created instance exists:

```shell
golem actor get 'Counter("c1")'
```

A successful metadata lookup verifies existence without calling an actor method. Do not require a
particular textual entry from `golem actor oplog`: pre-creation does not guarantee that the CLI's
rendered oplog contains a `create` line.

## Effect CLI Value Syntax

Effect components are reported as TypeScript source, so constructor values use **TypeScript
syntax**, even though the actor implementation uses Effect Schema:

- Field names use `camelCase`
- Options: raw value or `undefined`
- Records: `{ fieldOne: 1, fieldTwo: "hello" }`
- Enums: `"variant-name"`
- Variants: `{ tag: "variant-name", value: 42 }`
- Tuples: `[1, "hello"]`
- Results: `{ ok: value }` / `{ error: value }`

```shell
golem actor new 'UserManager({ region: "us-east", maxConnections: 10 })'
```

These are CLI expressions, not in-process Effect values. Do not put `Option.some(...)`,
`Result.succeed(...)`, or an Effect Schema tagged-union object into the shell command.

Quote actor IDs containing parentheses, strings, objects, or spaces so the shell passes the entire
ID as one argument.

## When to Use `golem actor new` vs `golem actor invoke`

- Use `golem actor new` to **pre-create** an actor with specific environment variables or
  configuration before any invocation.
- Use `golem actor invoke` to call a method; a durable actor is created automatically on first
  invocation if it does not exist.
- Invoke a pre-created actor later with the same actor ID.
