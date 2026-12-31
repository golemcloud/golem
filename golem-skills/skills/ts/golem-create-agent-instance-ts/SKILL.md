---
name: golem-create-agent-instance-ts
description: "Creating a new TypeScript Golem actor (agent) instance with golem actor create or golem actor upsert. Use when asked to create, instantiate, or pre-create an actor without invoking a method."
---

# Creating a Golem Actor Instance with `golem actor create`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor create <AGENT_TYPE>(<PARAMETERS>) [--keyed] [OPTIONS]
golem actor upsert <AGENT_TYPE>(<PARAMETERS>)
```

`golem actor create` **creates a new actor instance** without invoking any method on it. The actor is initialized with its constructor parameters and starts in an idle state, ready to receive invocations. The command prints the new actor's **actor ID** (a UUID that Golem issues) and fingerprint. If the actor's component has not been deployed yet and the CLI is run from an application directory, it will automatically build and deploy the component first.

- Without `--keyed`, each call creates a **new actor without a key**, even when another actor has the same constructor parameters. Only its actor ID reaches it later.
- With `--keyed`, it creates the **keyed actor** of the constructor parameters, which `AgentTypeName(params)` addresses later. It fails when that keyed actor already exists.

`golem actor upsert` gets the keyed actor of the constructor parameters, and creates it when it does not exist. It takes no environment variables or configuration.

Unlike `golem actor invoke`, which implicitly creates the keyed actor on first call, `golem actor create` explicitly pre-creates the actor — useful when you need to set environment variables or configuration at creation time.

## Actor Addresses

`AgentTypeName(params)` is the actor's **key**: it addresses the keyed actor of the actor type and its constructor parameters:

```
AgentTypeName(param1, param2, ...)
```

`AgentTypeName[<agent-id>]` and a bare `<agent-id>` address an actor by its actor ID. Every form can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Keyed actor |
| `AgentTypeName[<agent-id>]` or `<agent-id>` | Actor by its ID |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

For actors with no constructor parameters, use empty parentheses: `AgentTypeName()`.

## Examples

### Create an actor with no constructor parameters

```shell
golem actor create 'MyAgent()'
```

### Create the keyed actor of constructor parameters

```shell
golem actor create --keyed 'ChatRoom("general")'
```

### Get or create the keyed actor

```shell
golem actor upsert 'ChatRoom("general")'
```

### Create an actor with environment variables

```shell
golem actor create 'MyAgent("user-123")' --env API_KEY=sk-abc123 --env LOG_LEVEL=debug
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
| `--keyed` | Create the keyed actor of the constructor parameters; fails when it already exists |
| `-i, --idempotency-key <KEY>` | Idempotency key of the create; a create retried with the same key returns the actor of the first create |
| `-e, --env <ENV=VAL>` | Environment variables visible to the actor (can be repeated) |
| `-c, --config <PATH=VALUE>` | Configuration entries for the actor, using dot-separated paths (can be repeated). Only configuration declared by the actor can be provided. If not provided, the default from the manifest (`agents.*.config`) is used. |

## Auto-Deploy

If the actor's component has not been deployed yet and the CLI is run from an application directory, `golem actor create` will automatically build and deploy the component before creating the actor.

## Value Syntax

The constructor parameters use **TypeScript syntax**:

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

## When to Use `golem actor create` vs `golem actor invoke`

- Use `golem actor create` when you need to **pre-create** an actor with specific environment variables or configuration before any invocation.
- Use `golem actor invoke` when you want to call a method — addressed by its key, the actor is created automatically on first invocation if it doesn't exist.
- Invoke an actor created with `golem actor create --keyed` later by its key, `AgentTypeName(params)`. Invoke an actor created without `--keyed` by the actor ID that `create` printed: `golem actor invoke 'AgentTypeName[<agent-id>]' ...`.
