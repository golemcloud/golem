---
name: golem-add-secret-go
description: "Adding typed secrets to a Go Golem actor (agent) with golem.Secret[T]. Use when the user needs API keys, passwords, or tokens that must not be checked into source control in a Go Golem project."
---

# Adding Secrets to a Go Actor

## Overview

Secrets are sensitive configuration values (API keys, passwords, tokens) read at runtime through `golem.Secret[T]`. A secret uses the **same config mechanism as regular typed config** — it is just a field whose type is `golem.Secret[T]` inside the actor's config struct (see `golem-add-config-go`). The config value carries an opaque secret handle; the plaintext is revealed only when your code calls `.Get()` or `.MustGet()`.

Manage secrets per environment via the CLI. Use `secretDefaults` in `golem.yaml` only for development placeholders; never commit real credentials.

## Steps

1. **Add a `golem.Secret[T]` field** to the actor's config struct.
2. **Define / implement** the actor as a configured actor (`DefineConfiguredAgent` + `ImplementConfigured`).
3. **Reveal** the value at runtime with `.MustGet()`, or `.Get()` to handle a read failure.
4. **Provide values** via `secretDefaults` (local) or the CLI (per environment).

## Declaring a Secret Field

A field of type `golem.Secret[T]` declares a secret. Use `golemConfig:"nested"` on a struct field to group separate config and secret declarations under its path:

```go
// Package client is the DEFINITION of an API-client actor.
package client

import "github.com/golemcloud/golem/sdks/go/golem"

type ID struct{ Name string }

type Config struct {
	Endpoint string
	APIKey   golem.Secret[string] // a secret leaf
	DB       DBConfig `golemConfig:"nested"`
}

type DBConfig struct {
	Host     string
	Password golem.Secret[string] // secret at path db.password
}

var Agent = golem.DefineConfiguredAgent[ID, Config](golem.Spec{
	Name:        "ClientAgent",
	Description: "Calls an external API using a secret key",
})

var Connect = Agent.Method[golem.Unit, string]("connect", golem.Description("Describe the connection using secret values"))
```

This declares `endpoint`, `apiKey`, `db.host`, and `db.password`. Without the `golemConfig:"nested"` tag, `DB` would be one static record at `db`; the SDK rejects it because static data cannot contain a Secret. Secret fields cannot use `golemDefault`; code defaults supply static data only. Secret declaration paths and their value schemas use the same config-only lowerCamelCase projection as regular config (see `golem-add-config-go`).

## Reading a Secret at Runtime

Read the config, then call `.MustGet()` on the config-backed secret field to reveal the current plaintext. The first `ctx.Config(...)` call materializes static fields and lazy secret handles without fetching the secrets; later calls reuse that config on the running instance. Each `.Get()` or `.MustGet()` on a config-backed secret resolves a fresh handle and reveals it, so live reads observe rotation; retry/replay uses the recorded revision. A received RPC handle instead stays pinned to its transferred revision. `.Get()` returns `(T, error)` instead, for a secret that may be unavailable:

```go
// Package impl is the IMPLEMENTATION of the API-client actor.
package impl

import (
	"fmt"

	"myapp/agents/client"

	"github.com/golemcloud/golem/sdks/go/golem"
)

type state struct{}

var agent = client.Agent.ImplementConfigured(func(_ *golem.InitContext[client.ID, state, client.Config]) *state { return &state{} })

func init() {
	agent.Handle(client.Connect, func(ctx *golem.Context[state], _ golem.Unit) string {
		cfg := ctx.Config(client.Agent)

		apiKey := cfg.APIKey.MustGet()      // reveals the current plaintext
		dbPass := cfg.DB.Password.MustGet() // secret in an explicit nested config group

		return fmt.Sprintf("connecting to %s (key len=%d, db host=%s, pw len=%d)",
			cfg.Endpoint, len(apiKey), cfg.DB.Host, len(dbPass))
	})
}
```

A `golem.Secret[T]` cannot be constructed from a plaintext: it comes from the actor's config, or from another actor. Its `String()`/`GoString()` render as `golem.Secret(redacted)`, so it stays out of logs formatted with `%v`/`%s`.

## Verifying Webhook Signatures

Use `.VerifyMac()` or `.MustVerifyMac()` to check an HMAC signature, such as a webhook's. Golem compares the signature in constant time, and the key never enters the actor: the actor needs the `hold` permission on the secret, but not `reveal`. It supports `golem.HmacSHA1` and `golem.HmacSHA256`. This example checks a GitHub webhook with a secret config field named `WebhookKey`:

```go
// X-Hub-Signature-256 of a GitHub webhook, such as "sha256=757107ea..."
signature := golem.HexSignature(strings.TrimPrefix(header, "sha256="))
valid := cfg.WebhookKey.MustVerifyMac(golem.HmacSHA256, body, signature)
```

Use `golem.HexSignature`, `golem.Base64Signature` or `golem.RawSignature` for the form of the signature. The result is `false` for a signature that does not match, does not decode, or is truncated.

The key is the current value of the secret. A `string` secret is used as its UTF-8 bytes, including any prefix such as Stripe's `whsec_`, and a `[]byte` secret as its raw bytes. An empty key, or a key of another type, is an error, which `.VerifyMac()` returns and `.MustVerifyMac()` panics with. Pass the exact message that the sender signed, such as the unparsed request body, and remove any prefix such as `sha256=` from the signature.

## Passing a Secret to Another Actor

A `golem.Secret[T]` can be a field of a method's input or its result. It travels as a secret handle, never as plaintext, and the receiver reveals it with `.Get()` / `.MustGet()`:

```go
var Share = Agent.Method[golem.Unit, golem.Secret[string]]("share")

agent.Handle(Share, func(ctx *golem.Context[state], _ golem.Unit) golem.Secret[string] {
	return ctx.Config(Agent).APIKey
})

// in another actor
key := client.Share.MustCall(ctx, client.Agent.Upsert(client.ID{Name: "keeper"}), golem.Unit{}).MustGet()
```

A config secret can be sent again; a secret you received moves when you send it on, and the copy that was sent is unusable afterwards (`golem.ErrSecretMoved`). External clients cannot carry secrets.

A transferred handle is pinned to one secret revision. Repeated `.Get()` calls on that received handle do not observe rotation. To give a recipient the rotated value, send a newly resolved handle from the config-backed secret; the recipient must use the new handle.

## Secret Defaults in `golem.yaml` (development only recommended)

For local development, set placeholder defaults under `secretDefaults.<environment>`. Keys are **camelCase** and follow the declared paths. The explicit `golemConfig:"nested"` group above declares `db.password`, represented by a nested YAML map below; ordinary struct fields do not flatten implicitly. The CLI selects defaults by environment name, with no production exclusion. Keep defaults development-only and never commit real credentials:

```yaml
secretDefaults:
  local:
    apiKey: "dev-key-123"
    db:
      password: "dev-password"
```

## Managing Secrets via CLI (per environment)

Outside local defaults, secrets are environment-scoped — each deployment environment has its own values, set through the platform CLI (paths use the same camelCase as the config keys):

```shell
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

## Key Constraints

- A secret is a **config field** of type `golem.Secret[T]` — the actor must be a configured actor (`DefineConfiguredAgent` / `ImplementConfigured`); see `golem-add-config-go`.
- Only **`.Get()`** / **`.MustGet()`** reveal the plaintext. Config-backed live reads resolve fresh handles and observe rotation without restarting the actor; retry/replay uses the recorded revision. Received handles stay pinned to their transferred revision and require a new handle to observe rotation.
- Use the CLI for production secret values. `secretDefaults` applies by environment name, even in production; restrict it to development placeholders and never commit real credentials.
- Deployment rejects a missing required secret unless a matching default initializes it. An existing secret without a value can still fail at actor startup. Read a secret from within an invocation only — `.Get()` calls the host. It returns an error when the secret is unavailable, its version is gone, or it was moved; `.MustGet()` panics instead, which traps the component (fails the actor), as in Rust.
- Over RPC, secret fields are always platform-provisioned; a definition's `WithConfig` overrides only **local** config, never secrets.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-add-config-go` | The non-secret typed-config mechanism secrets build on |
| `golem-add-agent-go` | Define the base actor the config attaches to |
| `golem-call-another-agent-go` | Understand why secrets are not overridable over RPC |
