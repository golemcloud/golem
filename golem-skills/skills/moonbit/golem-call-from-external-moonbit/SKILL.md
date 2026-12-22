---
name: golem-call-from-external-moonbit
description: "Calling Golem actors (agents) from external MoonBit applications using generated bridge SDKs. Use when the user wants to invoke actors from outside the Golem platform, from a standalone MoonBit CLI or native application."
---

# Calling Actors from External MoonBit Applications

## Overview

Golem can generate typed MoonBit client libraries (bridge SDKs) for calling actors from any external MoonBit application — a CLI tool, a background job, or any native MoonBit program. The generated client communicates with the Golem server's REST API and provides a fully typed interface matching the actor's methods.

The bridge target language is independent of the actor's source language, so this works for actors written in any language, including MoonBit.

## Step 1: Enable Bridge Generation

Add a `bridge` section to `golem.yaml`:

```yaml
bridge:
  moonbit:
    external:
      agents: "*"                       # Generate for all actors
      # Or list specific actors:
      # agents:
      #   - MyAgent
      #   - my-app:billing
      outputDir: ./bridge-sdk/moonbit   # Optional custom output directory
```

The `agents` field accepts `"*"` (all actors), or a list of actor type names or component names (`namespace:name`).

## Step 2: Generate the Bridge SDK

The recommended approach is to declare the bridge in `golem.yaml` (as shown above) and let `golem build` produce the SDK as part of the normal build:

```shell
golem build --yes
```

This produces a MoonBit module per actor type (e.g., `my-agent-client/`) under
`bridge-sdk/moonbit/` (or `golem-temp/bridge-sdk/moonbit/` when `outputDir` is omitted). Re-running
`golem build` after actor changes keeps the generated client in sync automatically.

Avoid invoking `golem generate-bridge` manually — it exists as a low-level escape hatch, but the manifest-driven flow above is the supported way to keep bridges configured, reproducible, and up to date.

## Step 3: Add the Generated Module to a Workspace

The generated `my-agent-client/` directory is a self-contained module with a `moon.mod` manifest.
Do not edit the generated manifest. The external application also uses `moon.mod`.

Create the external application in `external-client/`. Add `external-client/moon.work` with both
modules to resolve the generated client locally:

```moonbit
members = [
  ".",
  "../bridge-sdk/moonbit/my-agent-client",
]
```

Then import the generated module and `moonbitlang/async` in the application's `moon.mod`, using the
exact generated name/version and the async version declared by the bridge's `moon.mod`:

```moonbit
name = "my-org/external-client"
preferred_target = "native"

import {
  "my-agent-client@0.0.1",
  "moonbitlang/async@0.22.11",
}
```

The workspace resolves `my-agent-client` locally. Run `moon check --target native` from
`external-client`; current MoonBit commands fetch registry dependencies automatically, so do not
use the old project-dependency meaning of `moon install`.

## Step 4: Use the Generated Client

Import the generated `client` package, the bundled `runtime` package, and `moonbitlang/async` in your `moon.pkg`. The `moonbitlang/async` import is required by MoonBit to use an `async fn main` entry point, even if you never reference `@async` directly:

```moonbit
import {
  "moonbitlang/async" @async,
  "my-agent-client/client" @client,
  "my-agent-client/runtime" @runtime,
}
```

Then call the actor. The generated `create`, `get_by_id`, `agent_id` and methods are `async` and run on the `moonbitlang/async` event loop; `upsert` returns the client at once:

```moonbit
async fn main {
  // Configure the Golem server connection
  @client.MyAgent::configure(@runtime.Local, "my-app", "local")

  // The keyed actor of the constructor parameters; the first call creates it when it is missing
  let agent = @client.MyAgent::upsert("my-instance")

  // Call methods — fully typed parameters and return values
  let result = agent.do_something("input")
  println(result)
}
```

Build and run the native binary:

```shell
moon build --target native
moon run --target native src/main
```

## Server Configuration

`@runtime.GolemServer` has three variants:

```moonbit
// Local development server (http://localhost:9881)
@runtime.Local

// Golem Cloud
@runtime.Cloud("your-api-token")

// Custom deployment
@runtime.Custom("https://my-golem.example.com", "your-token")
```

`configure(server, appName, envName)` sets the connection shared by every generated client in the module.

### Reconnect window of streaming calls

A streaming call reconnects with a growing delay (50 ms up to 3 s) while the server accepts neither its start nor a resume; HTTP 429 and 5xx on the upgrade and retryable rejections are retried too. The optional `reconnect` argument of `configure` bounds the time without progress: `@runtime.Within(milliseconds)` (the default is `@runtime.default_reconnect_policy`, 5 minutes) or `@runtime.Unlimited`. Past the window the call raises `@runtime.Unreachable(endpoint~, window_ms~, last_cause~)`, a case of `@runtime.BridgeError`. Cancelling the task that runs the call stops it earlier.

```moonbit
@client.MyAgent::configure(@runtime.Local, "my-app", "local", reconnect=@runtime.Within(30000))
```

## Creating Actors and Addressing Them by ID

A durable actor's client also has `create`, `get_by_id` and `agent_id`. `create` creates an actor and returns after its constructor has finished: without `keyed=true` each call makes a new actor with a new actor ID and no key, so you can have many actor instances that share the same constructor parameters; with `keyed=true` it creates the keyed actor, and fails when that actor already exists. `env` adds environment variables to the ones the manifest defines:

```moonbit
let agent = @client.MyAgent::create("my-instance", env=[("MODE", "test")])

// Save the actor ID (a UUID) to reach the same actor again later
let id : @runtime.AgentId = agent.agent_id()
let same = @client.MyAgent::get_by_id(id)

// Read an actor ID back from its text form
let restored = @client.MyAgent::get_by_id(@runtime.AgentId::parse(id.to_string()))
```

`get_by_id` never creates the actor: an unknown ID, or the ID of an actor of another type, fails with not-found. An ephemeral actor's client has only `upsert`; every call runs on a new one-shot instance.

## Triggering and Scheduling

In addition to the awaiting call, each method has fire-and-forget and scheduled variants:

```moonbit
// Fire-and-forget: enqueue the invocation without waiting for a result
agent.trigger_do_something("input")

// Schedule the invocation for a future time: the RFC 3339 timestamp comes
// first, followed by the method parameters
agent.schedule_do_something("2026-01-01T00:00:00Z", "input")
```

## Overriding Configuration

If the actor declares locally overridable configuration, the generated
`create` takes one optional labelled argument per declared config value, named
`config_<path>`; omit it to leave the value at its default. `upsert` takes no
overrides: an actor it creates gets its provisioned configuration.

```moonbit
// Create the keyed actor with an overridden config value `greeting`
let agent = @client.MyAgent::create("my-instance", keyed=true, config_greeting="override-value")
```

These labelled arguments are only generated when the actor declares overridable
(non-secret) configuration.

## Multimodal Methods

When a method takes or returns multimodal input (a sequence of mixed-modality
items, such as text and images), the parameter or return type is an
`Array[Multimodal<N>]`, where `Multimodal<N>` is a generated enum with one case
per modality:

```moonbit
let reply = agent.analyze([
  Multimodal0::Text("describe this"),
  Multimodal0::Image(@runtime.BinaryUrl("https://example.com/cat.png")),
])
```

## Unstructured Text and Binary

Schema values explicitly role-marked as unstructured text or unstructured binary map to the ergonomic
`@runtime.UnstructuredText` and `@runtime.UnstructuredBinary` wrappers, each of
which is either inline content or a URL reference:

```moonbit
// Inline text with an optional BCP-47 language code, or a URL
@runtime.TextInline("hello", Some("en"))
@runtime.TextUrl("https://example.com/note.txt")

// Inline bytes with an optional MIME type, or a URL
@runtime.BinaryInline(bytes, Some("image/png"))
@runtime.BinaryUrl("https://example.com/cat.png")
```

These wrappers do not represent arbitrary bare text or binary schema values. Bare binary maps to
`@runtime.AgentBinary { bytes, mime_type }`, the same shape as `@schema.AgentBinary` in the MoonBit
SDK. When a role-marked
value restricts the allowed language codes or MIME types, the generated
client validates returned values against the allowed set and raises a
`@runtime.BridgeError` on a disallowed code.

## Text and Quantity

Bare text maps to `@runtime.Text[S]` and a quantity maps to `@runtime.Quantity[U]`, the same
shapes as `@schema.Text[S]` and `@schema.Quantity[U]` in the MoonBit SDK. The generated client
declares the marker types: one `UnitXxx` per quantity unit (for example `UnitKg`) and one
`TextSpec<N>` per set of text restrictions.

```moonbit
let weight : @runtime.Quantity[UnitKg] = @runtime.Quantity::new(1500L, 3, "kg")
let caption : @runtime.Text[TextSpec0] = @runtime.Text::new("hello", language="en")
```

`Quantity::new` raises a `@runtime.BridgeError` when the unit is not one the schema allows. The
client checks text restrictions and quantity units and bounds against the schema when it sends
and receives a value.

## Generated Module Layout

Each actor type gets its own `moon` module directory containing:

- `moon.mod` — module metadata, depending on `moonbitlang/async`
- `runtime/` — the bundled runtime package (`<agent-client>/runtime`): HTTP transport, the schema-native value model, codecs, and configuration
- `client/client.mbt` — the generated, fully typed client package (`<agent-client>/client`): the actor handle, its constructors and method wrappers, and the generated MoonBit types and codecs for all custom parameter and return types

## Key Points

- Bridge generation runs during `golem build` — actors must be built first so their type information is available
- The generated code is fully typed — method parameters and return types map to MoonBit types, and all custom types (records, variants, enums, flags, unions, multimodal, unstructured text/binary) are generated as corresponding MoonBit types
- The client targets `native` and uses `moonbitlang/async` for HTTP communication; all constructors and methods are `async`
- The generated module is self-contained: it bundles its runtime and only depends on `moonbitlang/async` and the MoonBit core library
- Keep application metadata in `moon.mod`; leave the generated bridge's `moon.mod` unchanged
- Resolve the generated module through `moon.work`, then run `moon check --target native`
