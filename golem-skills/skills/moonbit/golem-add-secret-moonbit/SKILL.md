---
name: golem-add-secret-moonbit
description: "Adding secrets to MoonBit Golem actors (agents). Use when the user asks to add secret values, API keys, or sensitive configuration to a MoonBit actor."
---

# Adding Secrets to a MoonBit Actor

## Overview

Secrets are sensitive configuration values (API keys, passwords, tokens) stored per-environment and accessed at runtime via `@config.Secret[T]` from the Golem MoonBit SDK. The config record retains a secret path, not plaintext or a pinned capability. Each `.get()` loads a fresh opaque secret handle and reveals it. Regular static config remains the constructor-materialized value. Manage secrets via the CLI. Use `secretDefaults` in `golem.yaml` only for development placeholders; never commit real credentials.

## Declaring Secrets in a Config Struct

Use `@config.Secret[T]` for secret fields inside a `#derive.config` struct:

```moonbit
#derive.config
pub(all) struct MyAgentConfig {
  name : String
  api_key : @config.Secret[String]
  db : DbConfig
}

#derive.config
pub(all) struct DbConfig {
  host : String
  port : UInt
  password : @config.Secret[String]
}
```

## Wiring Secrets Into The Actor Constructor

Secrets use the same typed config mechanism as regular actor config. Receive the config via `@config.Config[T]` in the constructor:

```moonbit
#derive.config
pub(all) struct MyAgentConfig {
  api_key : @config.Secret[String]
}

#derive.agent
struct MyAgent {
  config : @config.Config[MyAgentConfig]
}

fn MyAgent::new(config : @config.Config[MyAgentConfig]) -> MyAgent {
  { config, }
}

pub async fn MyAgent::connect(self : Self) -> String {
  let _api_key = self.config.value.api_key.get()
  // Pass the credential only to the private provider adapter, never to a response or log.
  "Credential available"
}
```

- The `@config.Config[T]` parameter in the constructor is detected automatically by the SDK tooling to embed config and secret declarations into the component metadata.

## Reading Secrets at Runtime

Call `.get()` on a `Secret[T]` to explicitly reveal the value. `Secret::get` is an `async fn`, so call it from an `async fn`; it raises `@types.AgentError`, which the async caller propagates or catches. Import `"golemcloud/golem_sdk/interface/golem/core/types" @types` and `"golemcloud/golem_sdk/config" @config` in `moon.pkg`. Secrets are lazily loaded, so a fresh `.get()` call can observe updated values after the update is visible:

```moonbit
pub async fn MyAgent::connect(self : Self) -> String {
  let config = self.config.value
  let _api_key = config.api_key.get()
  let _db_password = config.db.password.get()
  "Credentials available"
}
```

## Verifying Webhook Signatures

Use `verify_mac` to check an HMAC signature, such as a webhook's. Golem compares the signature in constant time, and the key never enters the actor: the actor needs the `hold` permission on the secret, but not `reveal`. It supports `HMAC_SHA1` and `HMAC_SHA256`. This example checks a GitHub webhook with a secret config field named `webhook_key`:

```moonbit
// `X-Hub-Signature-256` of a GitHub webhook, such as `sha256=757107ea...`,
// with the `sha256=` prefix already removed
let valid = self.config.value.webhook_key.verify_mac(
  HMAC_SHA256,
  body,
  Hex(signature),
)
```

Use `Hex`, `Base64` or `Raw` for the form of the signature. The result is `false` for a signature that does not match, does not decode, or is truncated.

The key is the current value of the secret. A `String` secret is used as its UTF-8 bytes, including any prefix such as Stripe's `whsec_`, and a `Bytes` secret as its raw bytes. An empty key, or a key of another type, is an error. Pass the exact message that the sender signed, such as the unparsed request body, and remove any prefix such as `sha256=` from the signature.

## Managing Secrets via CLI

Secrets are environment-scoped — each deployment environment has its own set of secret values.

```shell
# Create secrets in the current environment
golem secret create apiKey --type String --value "sk-abc123"
golem secret create db.password --type String --value "s3cret"

# Without a value option the value is prompted for (hidden input); or pipe it in
printenv DB_PASSWORD | golem secret create db.password --type String --value-stdin

# Create, or update the value if the secret already exists
golem secret create apiKey --type String --value "sk-abc123" --update-existing

# List all secrets
golem secret list

# Update a secret value
golem secret update apiKey --value "new-value"

# Remove a secret value
golem secret update apiKey --unset

# Delete a secret (asks for confirmation; --yes skips it)
golem secret delete apiKey
```

> **Note:** For `update` and `delete`, you can also use `--id <uuid>` instead of the positional path.

## Secret Defaults in golem.yaml

For local development convenience, set placeholder defaults under `secretDefaults.<environment>`. The CLI selects defaults by environment name, with no production exclusion. Keep defaults development-only and never commit real credentials. Use the CLI for production secret values:

```yaml
secretDefaults:
  local:
    apiKey: "dev-key-123"
    db:
      password: "dev-password"
```

## Key Points

- Secrets use the same `@config.Config[T]` constructor injection mechanism as regular typed config
- If the actor also needs non-secret typed config guidance, use `golem-add-config-moonbit` alongside this skill
- Use the exact generated secret path in the CLI and manifest. The MoonBit SDK generates lowerCamelCase paths by default (`api_key` becomes `apiKey`, and `httpURL` becomes `httpUrl`). Explicit `#derive.config(name="...")` aliases remain exact path segments. The platform does not recase secret paths.
- The `--type` argument accepts type names using the project's language syntax (e.g., `String`, `UInt`, `Bool`); if parsing as MoonBit fails, the other supported languages' type syntax is tried
- Secrets are stored **per-environment**, not per-actor-instance
- Deployment rejects a missing required secret unless a matching default initializes it. An existing secret without a value can still fail at actor startup.
- Secrets are revealed on `.get()`, and each reveal pins the resolved secret revision for deterministic retries and replay
- Fresh `.get()` calls can observe runtime updates without restarting the actor
- `.get()` is async and raises `@types.AgentError` — call it from an `async fn`, and propagate or catch the error without logging the credential
- **Never edit generated files** — `golem_reexports.mbt`, `golem_agents.mbt`, and `golem_derive.mbt` are auto-generated by `golem build`
