---
name: golem-add-secret-ts
description: "Adding secrets to TypeScript Golem actors (agents). Use when the user asks to add secrets, store API keys, manage sensitive config values, or use Secret<T> in TypeScript actors."
---

# Adding Secrets to TypeScript Golem Actors

## Overview

Secrets are sensitive configuration values (API keys, passwords, tokens) stored per-environment. In the TypeScript SDK a secret is just a config field marked with the `s.secret(...)` schema marker. The config value carries an opaque, log-safe `Secret<T>` handle; the plaintext is revealed only when actor code calls `.get()`.

## Declaring Secrets in the Config Record

Wrap a sensitive field's schema with `s.secret(inner)` in the actor's `config` record. Secret markers work at any depth — including a whole nested object:

```typescript
import { z } from 'zod';
import { defineAgent, method, s } from '@golemcloud/golem-ts-sdk';

export const MyAgent = defineAgent({
    name: 'MyAgent',
    id: { name: z.string() },
    config: {
        // A plain local field, read fresh on each access.
        greeting: z.string(),
        // A top-level secret → `this.config.apiKey` is a `Secret<string>` handle.
        apiKey: s.secret(z.string()),
        // A nested object; its `.password` sub-field is a nested secret.
        db: z.object({
            host: z.string(),
            port: z.number(),
            password: s.secret(z.string()),
        }),
    },
    methods: {
        connect: method({ input: {}, returns: z.string() }),
    },
});
```

`this.config` is statically typed from the record: `greeting` is a `string`, `apiKey` is a `Secret<string>`, and `db.password` is a `Secret<string>` (a secret wrapping a whole object would surface as `Secret<{...}>`).

## Using Secrets in Actor Code

Await `.get()` on a `Secret<T>` field to explicitly reveal the current plaintext; `.get()` returns a `Promise<T>`:

```typescript
export const MyAgentImpl = MyAgent.implement({
    init: () => ({}),
    methods: {
        async connect() {
            const key = await this.config.apiKey.get();     // string
            const pwd = await this.config.db.password.get(); // string
            return `Connecting to ${this.config.db.host}:${this.config.db.port}`;
        },
    },
});
```

`Secret` handles are log-safe: `JSON.stringify` / logging the whole config object throws rather than leaking the plaintext. Call `.get()` only where you actually need the value.

## Verifying Webhook Signatures

Use `verifyMac` to check an HMAC signature, such as a webhook's. Golem compares the signature in constant time, and the key never enters the actor: the actor needs the `hold` permission on the secret, but not `reveal`. It supports `"hmac-sha1"` and `"hmac-sha256"`. This example checks a GitHub webhook with a secret config field named `webhookKey`:

```typescript
// `X-Hub-Signature-256` of a GitHub webhook, such as `sha256=757107ea...`
const valid = await this.config.webhookKey.verifyMac({
  algorithm: 'hmac-sha256',
  message: body,
  signature: header.replace(/^sha256=/, ''),
  encoding: 'hex',
});
```

A text signature needs its `encoding`, `"hex"` or `"base64"`; a `Uint8Array` signature is the raw MAC. The result is `false` for a signature that does not match, does not decode, or is truncated.

The key is the current value of the secret. A string secret is used as its UTF-8 bytes, including any prefix such as Stripe's `whsec_`, and an `s.bytes()` secret as its raw bytes. An empty key, or a key of another type, is an error. Pass the exact message that the sender signed, such as the unparsed request body, and remove any prefix such as `sha256=` from the signature.

## Managing Secrets via CLI

```shell
# Create secrets (--type uses language-native type names)
golem secret create apiKey --type string --value "sk-abc123"
golem secret create db.password --type string --value "s3cret"

# Without a value option the value is prompted for (hidden input); or pipe it in
printenv DB_PASSWORD | golem secret create db.password --type string --value-stdin

# Create, or update the value if the secret already exists
golem secret create apiKey --type string --value "sk-abc123" --update-existing

# List, update, clear, and delete (delete asks for confirmation; --yes skips it)
golem secret list
golem secret update apiKey --value "new-value"
golem secret update apiKey --unset
golem secret delete apiKey
```

> **Note:** For `update` and `delete`, you can also use `--id <uuid>` instead of the positional path.

## Secret Defaults in golem.yaml

Use secret defaults in `golem.yaml` only for development. Defaults apply to the
named environment, even production if configured there. Never commit real credentials:

```yaml
secretDefaults:
  local:
    apiKey: "dev-key-123"
    db:
      password: "dev-password"
```

## Key Points

- Mark a config field secret with `s.secret(inner)` — no separate declaration; the field becomes a `Secret<T>` on `this.config`.
- `Secret<T>` values are **not** revealed eagerly — call `.get()` to read the current plaintext (it re-reads the live value each call).
- `Secret` handles refuse serialization, so a stray log of `this.config` cannot leak a secret.
- Secret values are stored **per-environment**, not per-actor-instance.
- Secrets are **not** stored in the `config` section of `golem.yaml` — use `secretDefaults` for dev environments only.
- Deployment rejects a missing required secret unless a matching default initializes it. An existing secret without a value can still fail at actor startup.
- The `--type` flag accepts TypeScript type names: `string`, `s32`, `boolean`, `string[]` (if parsing as TypeScript fails, the other supported languages' type syntax is tried).
- If the actor also needs non-secret typed config guidance, use `golem-add-config-ts` alongside this skill.
