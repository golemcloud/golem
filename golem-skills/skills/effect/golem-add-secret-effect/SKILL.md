---
name: golem-add-secret-effect
description: "Adding secrets to Effect-based Golem actors (agents). Use when an @golemcloud/effect-golem actor needs API keys, passwords, tokens, or other sensitive typed configuration without exposing plaintext in Effect values or logs."
---

# Adding Secrets to an Effect Golem Actor

Effect actors declare secrets as redacted fields in a `defineConfig` service. The host supplies a
secret field on demand as an Effect `Redacted.Redacted<T>` value. Keep that wrapper intact through
Effect composition and logging, and call `Redacted.value(...)` only at the immediate boundary that
must consume the plaintext.

## Steps

1. Create a config service class with `defineConfig(name, fields)`.
2. Mark each sensitive field with `Schema.Redacted(innerSchema)`.
3. Attach the config class to `defineAgent` with `config: MyAgentConfig`.
4. Yield the config service inside the method handler.
5. Evaluate a regular field directly; evaluate a secret field's `.get` Effect.
6. Keep the resulting `Redacted.Redacted<T>` wrapped until the narrowest possible use site.
7. Provision production values with `golem secret`; use `secretDefaults` only for development.

## Actor with Regular and Secret Config

```typescript
import { Effect, Redacted, Schema } from "effect";
import { defineAgent, defineConfig, method } from "@golemcloud/effect-golem";

export class SecureAgentConfig extends defineConfig("SecureAgent.Config", {
  label: Schema.String,
  apiKey: Schema.Redacted(Schema.String),
}) {}

const Info = Schema.Struct({
  label: Schema.String,
  apiKeyPrefix: Schema.String,
});

export const SecureAgent = defineAgent({
  name: "SecureAgent",
  mode: "durable",
  config: SecureAgentConfig,
  id: {
    name: Schema.String,
  },
  methods: {
    getInfo: method({
      input: {},
      success: Info,
    }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    getInfo: () =>
      Effect.gen(function* () {
        const config = yield* SecureAgentConfig;
        const label = yield* config.label;
        const apiKey = yield* config.apiKey.get;

        return {
          label,
          // Reveal only long enough to derive the non-secret result.
          apiKeyPrefix: Redacted.value(apiKey).slice(0, 4),
        };
      }).pipe(Effect.orDie),
  }),
});
```

Config and secret reads can fail with `ConfigError`. The success-only handler uses `Effect.orDie`
for unexpected infrastructure failures. To expose a recoverable error, declare an `error` schema
and map the failure to that domain type. Defects fail the invocation; they do not guarantee retry.

Register the implementation from the component entry point:

```typescript
// src/main.ts
import "./secure-agent.js";
```

The config service has different access shapes for regular and secret leaves:

```typescript
const readConfig = Effect.gen(function* () {
  const config = yield* SecureAgentConfig;

  const label = yield* config.label; // string
  const apiKey = yield* config.apiKey.get; // Redacted.Redacted<string>
  return { label, apiKey };
});
```

`.get` is an Effect property, not a method: write `yield* config.apiKey.get`, not
`config.apiKey.get()`.

## Nested and Structured Secrets

A `Schema.Struct` inside `defineConfig` creates nested paths. Mark only the sensitive leaves when
the surrounding values are ordinary config:

```typescript
export class ServiceConfig extends defineConfig("Service.Config", {
  database: Schema.Struct({
    host: Schema.String,
    password: Schema.Redacted(Schema.String),
  }),
}) {}

const readDatabaseConfig = Effect.gen(function* () {
  const config = yield* ServiceConfig;
  const host = yield* config.database.host;
  const password = yield* config.database.password.get;
  return { host, password };
});
```

This produces the regular path `database.host` and secret path `database.password`. To make an
entire object one secret value instead, wrap its struct:

```typescript
credentials: Schema.Redacted(
  Schema.Struct({
    username: Schema.String,
    password: Schema.String,
  }),
),
```

That produces one secret path named `credentials` whose `.get` Effect yields a redacted object.

## Preserve Redaction

`Schema.Redacted` is both the secret declaration marker and the guest-side protection around the
decoded value. Ordinary inspection, string conversion, JSON conversion, and logging render the
wrapper as redacted. That protection ends as soon as `Redacted.value(secret)` returns plaintext.

- Keep secret variables typed as `Redacted.Redacted<T>` while composing Effects.
- Reveal directly at the external API or minimal transformation that needs plaintext.
- Never put revealed plaintext in log messages, log annotations, errors, snapshots, `Ref` state,
  method results, or long-lived implementation closures.
- If a secret must be associated with a log event, retain the redacted wrapper; do not log
  `Redacted.value(secret)`.
- Returning a deliberately non-secret derivative, such as a four-character prefix, is safe only
  when the application explicitly requires that disclosure.

## Runtime Reads and Rotation

Yield the config service and evaluate the secret `.get` Effect inside the method handler when the
method should observe updates:

```typescript
const readCurrentPrefix = Effect.gen(function* () {
  const config = yield* SecureAgentConfig;
  const currentApiKey = yield* config.apiKey.get;
  return Redacted.value(currentApiKey).slice(0, 4);
});
```

The SDK does not cache secret `.get` Effects: each evaluation asks the host for the value. A fresh
config service is also supplied for each invocation. Do not reveal and capture a secret during
actor initialization if later invocations should be able to observe rotation. Actual propagation
and consistency of an external secret update remain host concerns.

## Verifying Webhook Signatures

Use `Secrets.verifyMac` to check an HMAC signature, such as a webhook's. Golem compares the
signature in constant time, and the key never enters the actor: the actor needs the `hold`
permission on the secret, but not `reveal`. It supports `"hmac-sha1"` and `"hmac-sha256"`. This
example checks a GitHub webhook with a secret config field named `webhookKey`:

```typescript
import { Effect } from "effect";
import { Secrets } from "@golemcloud/effect-golem";

// `X-Hub-Signature-256` of a GitHub webhook, such as `sha256=757107ea...`
const verifyWebhook = (header: string, body: string) =>
  Effect.gen(function* () {
    const config = yield* SecureAgentConfig;
    const key = yield* config.webhookKey.borrow;
    return yield* Secrets.verifyMac(key, {
      algorithm: "hmac-sha256",
      message: body,
      signature: header.replace(/^sha256=/, ""),
      encoding: "hex",
    });
  });
```

A text signature needs its `encoding`, `"hex"` or `"base64"`; a `Uint8Array` signature is the raw
MAC. The result is `false` for a signature that does not match, does not decode, or is truncated.

The key is the current value of the secret. A string secret is used as its UTF-8 bytes, including
any prefix such as Stripe's `whsec_`, and a `WitTypes.Uint8ArraySchema` secret as its raw bytes. An
empty key, or a key of another type, is an error. Pass the exact message that the sender signed,
such as the unparsed request body, and remove any prefix such as `sha256=` from the signature.

## Managing Secrets with the CLI

Effect components use TypeScript casing and value syntax. Config paths retain camelCase, and
`string` secret values can be passed as plain shell strings:

```shell
# Create secret values in the current environment
golem secret create apiKey --type string --value "sk-abc123"
golem secret create database.password --type string --value "s3cret"

# Without a value option the value is prompted for (hidden input); or pipe it in
printenv DB_PASSWORD | golem secret create database.password --type string --value-stdin

# Create, or update the value if the secret already exists
golem secret create apiKey --type string --value "sk-abc123" --update-existing

# List, update, clear, and delete (delete asks for confirmation; --yes skips it)
golem secret list
golem secret update apiKey --value "new-value"
golem secret update apiKey --unset
golem secret delete apiKey
```

For `update` and `delete`, `--id <uuid>` can be used instead of the positional path.

## Defaults in `golem.yaml`

Put ordinary defaults under the actor's `config`, but keep secret defaults in the environment's
`secretDefaults` map:

```yaml
agents:
  SecureAgent:
    config:
      label: "production"

secretDefaults:
  local:
    apiKey: "dev-key-123"
    database:
      password: "dev-password"
```

Use `secretDefaults` for local development only. Manage deployed secret values separately with
the CLI rather than checking them into the manifest.

## Key Constraints

- Pass the class returned by `defineConfig` to `defineAgent.config`. A raw schema record or a
  `Schema.Struct` is not a valid `config` value.
- Do not use `Config<T>` or `Secret<T>` from the plain TypeScript SDK; Effect actors use
  `defineConfig`, `Schema.Redacted`, and Effect `Redacted`.
- Config is not an `init` argument. Yield the config service in an Effect.
- Regular fields are field Effects; secret fields provide a `.get` Effect that yields a redacted
  value.
- Secret paths retain TypeScript camelCase and are scoped per environment, not per actor instance.
- Deployment rejects a missing required secret unless a matching default initializes it. An existing secret without a value can still fail at actor startup.
- Keep versions of `effect` and `@golemcloud/effect-golem` aligned with the generated project.
- If the actor also needs detailed non-secret config guidance, use `golem-add-config-effect`.
- Run `golem build` after changing config schemas or actor definitions.
