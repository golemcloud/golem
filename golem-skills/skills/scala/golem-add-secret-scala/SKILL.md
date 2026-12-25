---
name: golem-add-secret-scala
description: "Adding secrets to Scala Golem actors (agents). Use when the user asks to add secret values, API keys, passwords, or sensitive configuration to a Scala Golem actor."
---

# Adding Secrets to a Scala Golem Actor

## Overview

**Secrets** are sensitive configuration values (API keys, passwords, tokens) stored per-environment and accessed via `Secret[T]` from `golem.config`. They are declared inside config case classes alongside regular config fields, but the config value carries an opaque secret handle; plaintext is revealed only when actor code calls `.get`.

## Declaring Secrets

Wrap sensitive fields with `Secret[T]` in your config case class. `Secret[T]` has an implicit `Schema` derivation, so `Schema.derived` works automatically on parent case classes:

```scala
import golem.config.Secret
import zio.blocks.schema.Schema

final case class DbConfig(
  host: String,
  port: Int,
  password: Secret[String],
)

object DbConfig {
  implicit val schema: Schema[DbConfig] = Schema.derived
}

final case class MyAppConfig(
  appName: String,
  apiKey: Secret[String],
  db: DbConfig,
)

object MyAppConfig {
  implicit val schema: Schema[MyAppConfig] = Schema.derived
}
```

## Reading Secrets

`Secret[T]` is lazy — `.get` explicitly reveals the current value and returns a `Future[T]`:

```scala
import golem.runtime.annotations.agentImplementation
import golem.config.Config
import golem.concurrent.Implicits.global

import scala.concurrent.Future

@agentImplementation()
final class MyAgentImpl(input: String, config: Config[MyAppConfig]) extends MyAgent {
  override def connect(): Future[String] = {
    val cfg = config.value
    for {
      key <- cfg.apiKey.get
      pwd <- cfg.db.password.get
    } yield s"Connected to ${cfg.db.host}:${cfg.db.port}"
  }
}
```

## Verifying Webhook Signatures

Use `verifyMac` to check an HMAC signature, such as a webhook's. Golem compares the signature in constant time, and the key never enters the actor: the actor needs the `hold` permission on the secret, but not `reveal`. It supports `MacAlgorithm.HmacSha1` and `MacAlgorithm.HmacSha256`. This example checks a GitHub webhook with a secret config field named `webhookKey`:

```scala
import golem.config.{MacAlgorithm, MacSignature}

// `X-Hub-Signature-256` of a GitHub webhook, such as `sha256=757107ea...`
val valid: Future[Boolean] =
  config.value.webhookKey.verifyMac(
    MacAlgorithm.HmacSha256,
    body,
    MacSignature.Hex(header.stripPrefix("sha256="))
  )
```

Use `MacSignature.Hex`, `MacSignature.Base64` or `MacSignature.Raw` for the form of the signature. The result is `false` for a signature that does not match, does not decode, or is truncated.

The key is the current value of the secret. A `String` secret is used as its UTF-8 bytes, including any prefix such as Stripe's `whsec_`, and an `Array[Byte]` secret as its raw bytes. An empty key, or a key of another type, is an error. Pass the exact message that the sender signed, such as the unparsed request body, and remove any prefix such as `sha256=` from the signature.

## Managing Secrets via CLI

Secret paths use camelCase, matching Scala field names:

```shell
golem secret create apiKey --type String --value "sk-abc123"
golem secret create db.password --type String --value "s3cret"
printenv DB_PASSWORD | golem secret create db.password --type String --value-stdin
golem secret create apiKey --type String --value "sk-abc123" --update-existing
golem secret list
golem secret update apiKey --value "new-value"
golem secret update apiKey --unset
golem secret delete apiKey
```

> **Note:** Without a value option, `create` and `update` prompt for the value (hidden input). `--update-existing` updates the value of an existing secret instead of failing. `delete` asks for confirmation (`--yes` skips it). For `update` and `delete`, you can also use `--id <uuid>` instead of the positional path.

## Secret Defaults in golem.yaml

Use `secretDefaults` for local development only — manage production secrets via CLI:

```yaml
secretDefaults:
  local:
    apiKey: "dev-key-123"
    db:
      password: "dev-password"
```

## Key Constraints

- `Secret[T]` is lazy — `.get` reveals the actual value as a `Future[T]`
- Each reveal pins the resolved secret revision for deterministic retries and replay; fresh `.get` calls can observe runtime updates
- Secret values are stored per-environment, not per-actor-instance
- The `Secret[T]` companion provides an implicit `Schema` so `Schema.derived` works on parent case classes
- Deployment rejects a missing required secret unless a matching default initializes it. An existing secret without a value can still fail at actor startup.
- Secret paths use camelCase (matching Scala field names)
- The `--type` argument accepts Scala type names: `String`, `Int`, `Boolean`, `List[String]`, `Option[Int]` (if parsing as Scala fails, the other supported languages' type syntax is tried)
- Use `secretDefaults` in `golem.yaml` only for development; manage production secrets via CLI
- If the actor also needs non-secret typed config guidance, use `golem-add-config-scala` alongside this skill
