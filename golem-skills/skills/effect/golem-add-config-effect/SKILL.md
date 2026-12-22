---
name: golem-add-config-effect
description: "Adding typed configuration to an Effect-based Golem actor (agent). Use when an @golemcloud/effect-golem actor needs settings or parameters supplied through golem.yaml, the CLI, or RPC overrides."
---

# Adding Typed Configuration to an Effect Golem Actor

Effect actors model configuration as an Effect service created by `defineConfig`. Each field is
declared with Effect Schema, and the service is attached to the actor definition with the
`config` property. The runtime supplies the service to the constructor Effect and every method
handler.

## Steps

1. Define nested configuration records with `Schema.Struct`.
2. Create a config service class with `defineConfig(name, fields)`.
3. Attach the class to `defineAgent` as `config: MyAgentConfig`.
4. Keep durable identity in `id`; config is not a actor id field.
5. Yield the config service and its field Effects inside method handlers.
6. Set values in `golem.yaml`, at actor creation, or through typed RPC overrides.

## Actor with Typed Config

```typescript
import { Effect, Schema } from "effect";
import {
  defineAgent,
  defineConfig,
  method,
  WitTypes,
} from "@golemcloud/effect-golem";

const ServerConfig = Schema.Struct({
  host: Schema.String,
  port: WitTypes.Int32,
});

export class MyAgentConfig extends defineConfig("MyAgent.Config", {
  appName: Schema.String,
  maxRetries: WitTypes.Int32,
  server: ServerConfig,
}) {}

const Settings = Schema.Struct({
  appName: Schema.String,
  maxRetries: WitTypes.Int32,
  serverHost: Schema.String,
  serverPort: WitTypes.Int32,
});

export const MyAgent = defineAgent({
  name: "MyAgent",
  mode: "durable",
  config: MyAgentConfig,
  id: {
    name: Schema.String,
  },
  methods: {
    getSettings: method({
      input: {},
      success: Settings,
    }),
  },
}).implement({
  init: ({ name }) => Effect.succeed(name),
  methods: (name) => ({
    getSettings: () =>
      Effect.gen(function* () {
        const config = yield* MyAgentConfig;
        const appName = yield* config.appName;
        const maxRetries = yield* config.maxRetries;
        const serverHost = yield* config.server.host;
        const serverPort = yield* config.server.port;

        return { appName, maxRetries, serverHost, serverPort };
      }).pipe(Effect.annotateLogs({ agentName: name }), Effect.orDie),
  }),
});
```

Config reads can fail with `ConfigError`. This success-only method converts unexpected config
failures to defects with `Effect.orDie`; this fails the invocation, not a guaranteed retry.
For recoverable failures, declare a method `error` schema and map the failure to that domain type.

Import the implementation module from the component entry point so the top-level
`.implement({ init, methods })` call registers it:

```typescript
// src/main.ts
import "./my-agent.js";
```

## How Config Reaches the Implementation

`init` receives only the decoded `id` record. There is no positional `Config<T>` input: the complete
example above retains `name` as state and yields `MyAgentConfig` from the handler Effect. Do not
invent a config argument; yield the config service from an Effect.

Prefer yielding the service inside a handler when methods should observe configuration changes.
Non-secret leaves, including `Config.static` values, cache their first read within the service. The dispatcher supplies a fresh service on the next invocation. A retained service retains its cached values. Reads of `Config.static` values still require the matching actor owner context, including after a cache hit. Secret reads are not cached.

## One Whole Static Value and a Code Default

Wrap a schema in `Config.static` when its record is one value rather than a namespace of config paths:

```typescript
import { Schema } from "effect";
import { Config, defineConfig, WitTypes } from "@golemcloud/effect-golem";

export class ClientConfig extends defineConfig("Client.Config", {
  tuning: Config.static(Schema.Struct({ maxRetries: WitTypes.Int32 }), {
    defaultValue: { maxRetries: 3 },
  }),
}) {}
```

Read the whole record with `const tuning = yield* config.tuning`. Set it in YAML as `tuning: { maxRetries: 5 }` or with `--config 'tuning={"maxRetries":5}'`. Its fields are not independent config paths. The host uses the portable code default only when deployment and creation values do not supply the value; reads never fall back to it. Omit the options to declare no default.

Use schema-valid data without capabilities, transformations or nonliteral constructor defaults. Literal constructor defaults, including `Schema.TaggedStruct` tags, are permitted but never executed or exported as code defaults. Supplied values must still contain their required tags. Use the shared type-mapping guide for canonical Enum, Variant and Union JSON/YAML; SDK-native tagged objects are not their canonical Variant representation.

## Providing Config Values

Set defaults under the actor in `golem.yaml`:

```yaml
agents:
  MyAgent:
    config:
      appName: "My Application"
      maxRetries: 3
      server:
        host: "localhost"
        port: 8080
```

Override values when creating an individual actor. Dot-separated keys address nested fields:

```shell
golem actor create --keyed 'MyAgent("agent-1")' \
  --config 'appName="CLI Application"' \
  --config maxRetries=5 \
  --config 'server.host="example.com"' \
  --config server.port=8443
```

For an RPC-created remote actor, use the typed `config` option of `create`. Overrides are
recursively partial, apply when `create` creates the remote actor, and cannot override secret
fields. `upsert` takes no overrides:

```typescript
const program = Effect.gen(function* () {
  const remote = yield* MyAgent.client.create(
    { name: "agent-2" },
    {
      keyed: true,
      config: {
        appName: "RPC Application",
        server: { host: "rpc.example.com" },
      },
    },
  );

  return remote;
});
```

## Schema and Loading Rules

- Use `Schema.String`, `Schema.Boolean`, and `Schema.Array(...)` for ordinary values.
- Use `WitTypes.Int32` for a WIT `s32`; plain `Schema.Number` maps to `f64`.
- A `Schema.Struct` directly inside `defineConfig` becomes nested config paths such as
  `server.host`; access each leaf as an Effect such as `yield* config.server.host`.
- Use `Schema.Option(inner)` for an optional config leaf. Evaluating it yields an Effect
  `Option.Option<T>` rather than trapping when the key is absent.
- Config field names, Enum/Variant case names and Union discriminator fields project to lowerCamelCase in exported schemas, examples, defaults and creation values. Native service properties and ordinary method schemas retain their names. Canonical collisions fail; catalog paths remain exact.
- Config source precedence is `componentTemplates` → `components` → `agents`, with presets
  resolved within each template, component, and actor layer. Actor-creation or RPC overrides take
  precedence over manifest defaults.
- Let the actor's `config` supply the service. Use the config service's `.layer` only within the current actor owner context.
- Do not use `Config<T>` from `@golemcloud/golem-ts-sdk` or implement handlers as plain `async` functions.
- Run `golem build` after changing the schemas or actor definition.
