---
name: golem-create-agent-instance-effect
description: "Pre-creating Effect-based Golem actor (agent) instances with golem actor create or golem actor upsert. Use when asked to create, instantiate, or initialize an actor without invoking a method."
---

# Creating an Effect Golem Actor Instance with `golem actor create`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor create <AGENT_TYPE>(<PARAMETERS>) [--keyed] [OPTIONS]
golem actor upsert <AGENT_TYPE>(<PARAMETERS>)
```

`golem actor create` **creates a new actor instance** without invoking any method on it. The actor
is initialized with its actor id fields and starts idle, ready to receive invocations. The command
prints the new actor's actor ID (a UUID that Golem issues) and fingerprint. If the actor's
component has not been deployed and the CLI is run from an application directory, the command
automatically builds and deploys the component first.

- Without `--keyed`, each call creates a new actor without a key, even when another actor has the
  same actor id fields. Only its actor ID reaches it later.
- With `--keyed`, it creates the keyed actor of the actor id fields, which `AgentTypeName(params)`
  addresses later. It fails when that keyed actor already exists.

`golem actor upsert` gets the keyed actor of the actor id fields, and creates it when it does not
exist. It takes no environment variables or configuration.

Unlike `golem actor invoke`, which implicitly creates the keyed actor on its first call,
`golem actor create` explicitly pre-creates it. Use this when environment variables or typed
configuration must be supplied before any invocation.

Inside a component, the programmatic equivalent is the typed client's `create(input, { keyed,
config, env })`; see `golem-multi-instance-agent-effect`.

## Actor Addresses

`AgentTypeName(params)` is the actor's key: it addresses the keyed actor of the actor type and its
actor id fields:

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

`AgentTypeName[<agent-id>]` and a bare `<agent-id>` address an actor by its actor ID. Every form
can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Keyed actor |
| `AgentTypeName[<agent-id>]` or `<agent-id>` | Actor by its ID |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

For actors with no actor id fields, use empty parentheses: `AgentTypeName()`.

## Examples

### Create an actor with no actor id fields

```shell
golem actor create 'MyAgent()'
```

### Create the keyed actor of actor id fields

```shell
golem actor create --keyed 'Counter("c1")'
```

### Get or create the keyed actor

```shell
golem actor upsert 'Counter("c1")'
```

### Create an actor with environment variables

```shell
golem actor create 'MyAgent("user-123")' --env API_KEY=[REDACTED:api-key] --env LOG_LEVEL=debug
```

### Create an actor with configuration

```shell
golem actor create 'MyAgent()' --config maxRetries=5 --config timeoutSeconds=30
```

### Create an actor in a specific environment

```shell
golem actor create 'staging/MyAgent("user-123")'
```

### Combine environment variables and configuration

```shell
golem actor create 'OrderProcessor("us-east")' \
  --env DATABASE_URL=postgres://... \
  --config batchSize=100 \
  --config retryPolicy.maxAttempts=3
```

## Available Options

| Option | Description |
|--------|-------------|
| `--keyed` | Create the keyed actor of the actor id fields; fails when it already exists |
| `-i, --idempotency-key <KEY>` | Idempotency key of the create; a create retried with the same key returns the actor of the first create |
| `-e, --env <ENV=VAL>` | Environment variables visible to the actor (can be repeated) |
| `-c, --config <PATH=VALUE>` | Typed configuration entries using dot-separated paths (can be repeated). Only configuration declared by the actor can be provided. If omitted, defaults come from `agents.*.config` in the manifest. |

## Auto-Deploy

When run from an application directory, `golem actor create` automatically builds and deploys an
actor component that has not been deployed yet.

## Verify Creation Without Invoking a Method

Use `golem actor get` with the key of a keyed actor, or with the actor ID that `create` printed,
to verify that the pre-created instance exists:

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
golem actor create 'UserManager({ region: "us-east", maxConnections: 10 })'
```

These are CLI expressions, not in-process Effect values. Do not put `Option.some(...)`,
`Result.succeed(...)`, or an Effect Schema tagged-union object into the shell command.

Quote actor addresses containing parentheses, strings, objects, or spaces so the shell passes the entire
ID as one argument.

## When to Use `golem actor create` vs `golem actor invoke`

- Use `golem actor create` to **pre-create** an actor with specific environment variables or
  configuration before any invocation.
- Use `golem actor invoke` to call a method; addressed by its key, a durable actor is created
  automatically on first invocation if it does not exist.
- Invoke an actor created with `--keyed` later by its key, `AgentTypeName(params)`. Invoke an actor
  created without `--keyed` by the actor ID that `create` printed:
  `golem actor invoke 'AgentTypeName[<agent-id>]' ...`.
