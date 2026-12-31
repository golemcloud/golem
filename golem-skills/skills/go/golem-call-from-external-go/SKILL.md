---
name: golem-call-from-external-go
description: "Invoking Golem actors (agents) from outside the platform in Go — a generated, typed Go bridge client, the CLI, HTTP endpoints, or the worker REST API. Use when the user wants to call, invoke, or drive actors from outside Golem: a Go CLI, a server, a script, curl, or any external application, in a Go Golem project."
---

# Calling Go Actors from Outside Golem

## Overview

Actors are reached from outside the platform in four ways:

1. **A generated Go bridge client** — a typed Go module per actor type, calling the Golem REST API. The usual choice for a Go program.
2. **The `golem` CLI** — `golem actor invoke` calls a method and waits for the result.
3. **HTTP endpoints** — if the actor declares an HTTP mount, any HTTP client calls its methods over plain HTTP.
4. **The worker REST API** — invoke methods and complete promises directly over HTTP against the Golem server.

The bridge client's language is independent of the actor's, so a Go program can call actors written in any language.

Throughout, the example is a `CounterAgent` whose constructor takes a `name` string, with methods `increment` (returns a count), `add`, and `value`.

## Approach 1: a generated Go bridge client

### Step 1: enable bridge generation

Add a `bridge` section to `golem.yaml`:

```yaml
bridge:
  go:
    external:
      agents: "*"                   # Generate for all actors
      # Or list specific actors:
      # agents:
      #   - CounterAgent
      #   - my-app:billing
      outputDir: ./bridge-sdk/go    # Optional custom output directory
```

`golem build --yes` then writes one Go module per actor type — e.g. `counter-agent-client/` — into the output directory (default `golem-temp/bridge-sdk/go/`), and keeps it in sync as actors change. Prefer this over running `golem generate-bridge` by hand.

### Step 2: require the generated module

Each client is its own module, named `golem.local/bridge/<client-dir>`. That path can never resolve on a module proxy, so the consuming program points a `replace` at the generated directory:

```
require golem.local/bridge/counter-agent-client v0.0.0

replace golem.local/bridge/counter-agent-client => ../golem-temp/bridge-sdk/go/counter-agent-client
```

Then `go mod tidy`. The client depends only on `github.com/golemcloud/golem/sdks/go/bridge` (the REST runtime) and `github.com/golemcloud/golem/sdks/go/core` (the shared value types) — **not** on the guest SDK, so it builds as an ordinary native Go program.

### Step 3: call the actor

```go
import (
    "context"
    "fmt"
    "time"

    "github.com/golemcloud/golem/sdks/go/bridge"
    counter "golem.local/bridge/counter-agent-client"
)

func run(ctx context.Context) error {
    // Once per process: which server, app and environment to talk to.
    if err := bridge.Configure(bridge.Configuration{
        Server:  bridge.Local(), // or bridge.Cloud(token), bridge.Custom(url, token)
        AppName: "my-app",
        EnvName: "local",
    }); err != nil {
        return err
    }

    // The id struct holds the constructor arguments: the key of the keyed actor.
    c, err := counter.UpsertCounterAgent(counter.CounterAgentID{Name: "my-counter"})
    if err != nil {
        return err
    }

    n, err := c.Increment(ctx) // awaits the result
    if err != nil {
        return err
    }
    fmt.Println("count:", n)

    // Fire-and-forget, or scheduled for later: both return a bridge.Receipt.
    if _, err := c.TriggerAdd(ctx, 5); err != nil {
        return err
    }
    _, err = c.ScheduleAdd(ctx, time.Now().Add(time.Hour), 5)
    return err
}
```

Every method has three forms — `M(ctx, …)`, `TriggerM(ctx, …)` and `ScheduleM(ctx, when, …)` — and every call returns an `error`: an argument the callee's schema does not accept (checked before anything is sent), a transport failure, an error status (`*bridge.Error`, carrying the status and body) and a result that does not decode are all reported, never panicked.

The client has three constructors:

- `UpsertCounterAgent(id, opts...)` addresses the keyed actor of the constructor arguments; the server creates it on the first call when it is missing. It does not contact the server itself.
- `CreateCounterAgent(ctx, id, opts...)` creates an actor and returns once its constructor has finished. Without `bridge.Keyed()` the new actor has a new actor ID and no key; with it, it creates the keyed actor and fails with an error that matches `bridge.ErrConflict` when that actor exists.
- `GetCounterAgentByID(ctx, agentID, opts...)` addresses an existing actor by its `bridge.AgentID` (a UUID). It never creates the actor: an unknown ID, or the ID of an actor of another type, is an error that matches `bridge.ErrNotFound`.

`c.AgentID(ctx)` returns the actor ID of the client's actor; for a client of `Upsert<Agent>` it asks the server the first time, which creates the actor when it is missing. Save it to reach an actor without a key again later with `Get<Agent>ByID`.

The constructors take options; `Upsert<Agent>` and `Get<Agent>ByID` accept only `bridge.WithConfiguration`:

| Option | Effect |
|--------|--------|
| `bridge.WithConfiguration(cfg)` | Use this server/app/env instead of the one set with `bridge.Configure` |
| `bridge.Keyed()` | `Create<Agent>` only: create the keyed actor of the constructor arguments |
| `bridge.WithEnv(name, value)` | `Create<Agent>` only: add an environment variable to the new actor |
| `With<Agent>Config(<Agent>Config{…})` | `Create<Agent>` only: override actor configuration, typed: generated when the actor declares local configuration, one `values.Option` field per config path (`["limits", "max-items"]` → `LimitsMaxItems`); only set fields are sent |
| `bridge.WithConfig(bridge.ConfigEntry{Path: []string{"retries"}, Value: 3})` | `Create<Agent>` only: override actor configuration by path; values are plain JSON |

An **ephemeral** actor is addressed with `Upsert<Agent>(id, opts...)` only: it has no `Create<Agent>`, `Get<Agent>ByID` or `AgentID`. Every call runs in a new one-shot instance, and an awaited call returns `bridge.InvocationResult[T]` (`Value`, plus the `AgentID` and `IdempotencyKey` of the instance that ran) — or a `bridge.Receipt` for a method without a result.

### Generated types

Parameter and return types are generated in the client package, using the same Go spelling a Go actor would: records are structs, enums are `uint32` constants (`StatusInTransit`), flags are structs of `bool`, and variants and unions are sealed interfaces with one struct per case (`EventNote{Value: "hi"}`; a case without a payload is an empty struct). Options, results and tuples are `values.Option[T]`, `values.Result[T, E]` and `values.Tuple1[A]`, `values.Tuple2[A, B]`… from `github.com/golemcloud/golem/sdks/go/core/values`, and an option whose value contains the same option again (`next: option<Node>` inside `Node`) is a pointer, `*Node`; a named tuple, list or option of the actor is an alias of that type (`type Pair = values.Tuple2[string, bool]`); `text`, `char`, `binary`, `path`, `url` and `uuid` are `values.Text`, `values.Char`, `values.Binary`, `values.Path`, `values.URL`, `values.UUID`; datetimes and durations are `time.Time` and `time.Duration`.

Unstructured and multimodal content uses the shared content types: `values.UnstructuredText[L]`, `values.UnstructuredBinary[M]` (with generated language and media-type markers such as `LanguagesEnDe`, or `values.AnyLanguage` / `values.AnyMimeType`), `values.MultimodalOf[values.Modality]` for a list of text and binary items, and `values.MultimodalOf[T]` for a custom set of modalities. A quantity is `values.Quantity[U]`, where `U` is a generated unit marker named after the base unit (`values.Quantity[UnitKg]`). An empty `Unit` sends the base unit.

### Streaming methods

A method that takes or returns a stream spells each stream `bridge.AgentStream[T]` and runs over an invocation session, a WebSocket the bridge manages. It has only the awaited form, `M(ctx, …)`, which returns once the result arrives. Streams in the result keep reading from the session after that:

```go
// Send a stream: known values, a producer goroutine, or a writer you feed.
out, err := c.Transform(ctx, bridge.StreamOf[uint32](1, 2, 3))
if err != nil {
    return err
}
for v, err := range out.All(ctx) { // or out.Next(ctx), out.Collect(ctx)
    if err != nil {
        return err // *bridge.StreamError (producer failed), *bridge.StreamCancelled
    }
    fmt.Println(v)
}

upload := bridge.ProduceStream(func(w *bridge.AgentStreamWriter[[]byte]) error {
    return w.WriteAll(chunks...) // a returned error is the actor's "source unavailable"
})
_, err = c.Upload(ctx, upload)
```

- A stream is read once. Passing it to a method gives it away; reading it afterwards fails with `bridge.ErrStreamConsumed`.
- `Close()` a returned stream you stop reading early. The actor then knows nobody is listening, and the session can finish.
- Cancelling `ctx` before the result arrives cancels the call and the streams it sent.
- If the connection drops, the session reconnects and resumes on its own: unacknowledged input is resent, and output continues after the last item you read.
- A rejected call or a failed invocation is a `*bridge.SessionError` with the protocol's error code.
- While the server accepts neither the start nor a resume, the session keeps reconnecting with a growing delay (50 ms up to 3 s) for `Configuration.ReconnectWindow` (default `bridge.DefaultReconnectWindow`, 5 minutes; `bridge.NoReconnectLimit` keeps trying until `ctx` ends). HTTP 429 and 5xx on the upgrade and retryable rejections are retried too. Past the window the call fails with `*bridge.UnreachableError`, which names the endpoint and the window and wraps the last cause.

## Approach 2: the CLI

`golem actor invoke` calls a method on a deployed actor and blocks for the result. An actor addressed by its key is created automatically on first invocation. Both `golem` and `golem-cli` work for every command.

```shell
golem actor invoke <AGENT_ADDRESS> <FUNCTION_NAME> [ARGUMENTS...]
```

### Actor address format

A key is the actor type name plus its constructor parameters, in declaration order (for a Go actor, the fields of its `ID` struct):

```
AgentTypeName(param1, param2, ...)
```

`CounterAgent` takes one `name`, so its key is `CounterAgent("my-counter")`. A singleton (`type ID struct{}`) uses empty parentheses: `CounterAgent()`. An actor can also be addressed by its actor ID, a UUID: `CounterAgent[<agent-id>]` or the bare `<agent-id>`; an actor created without a key is reachable only this way. Addresses may be prefixed with `env/`, `app/env/`, or `account/app/env/`.

### Examples

```shell
# No-parameter method
golem actor invoke 'CounterAgent("my-counter")' increment

# add takes one parameter (the By field of AddIn), passed positionally
golem actor invoke 'CounterAgent("my-counter")' add 5

# Read the current value
golem actor invoke 'CounterAgent("my-counter")' value

# In a specific environment
golem actor invoke 'staging/CounterAgent("my-counter")' value

# By actor ID
golem actor invoke 'CounterAgent[<agent-id>]' value

# With an explicit idempotency key
golem actor invoke -i my-unique-key 'CounterAgent("my-counter")' increment

# Machine-readable output
golem actor invoke --format json 'CounterAgent("my-counter")' value
```

### CLI options

| Option | Description |
|--------|-------------|
| `-t, --trigger` | Only trigger the invocation without waiting (fire-and-forget) |
| `-i, --idempotency-key <KEY>` | Set a specific idempotency key; use `"-"` for auto-generated |
| `--no-stream` | Disable live streaming of actor stdout/stderr/log |
| `--schedule-at <DATETIME>` | Schedule the invocation (requires `--trigger`; ISO 8601) |
| `--format json` / `--format yaml` | Machine-readable output |

Method arguments use Go syntax, read against the actor's schema: strings quoted (`"my-counter"`), integers bare (`5`), booleans `true`/`false`, structs and lists as composite literals without their type (`{zone: "a", level: 2}`, `{"x", "y"}`), maps `{ "k" => 1 }`, options as the value or `nil`, results `Ok(v)`/`Err(e)`, enum and variant cases by name. Each exported field of a Go input struct is one positional parameter, named in lowerCamelCase with each initialism as one word (`AmountCents` → `amountCents`, `UserID` → `userId`, `APIKey` → `apiKey`); see `golem-invoke-agent-go` for the full syntax.

## Approach 3: HTTP endpoints

If the actor declares an HTTP mount, its methods are reachable over plain HTTP from any client. Declare the mount on the `Spec` and per-method routes with `golem.HTTP`:

```go
var Agent = golem.DefineAgent[ID](golem.Spec{
    Name: "CounterAgent",
    HTTP: &golem.Mount{Path: "/counters/{name}"}, // {name} binds the ID field
})

var Add = Agent.Method[AddIn, int64]("add", golem.HTTP(golem.POST("/add?by={by}")))
```

The actor must also be declared in the manifest's `httpApi` deployment. External clients then POST to the deployed route — from a Go program with the standard library:

```go
resp, err := http.Post(
    "https://my-golem.example.com/counters/my-counter/add?by=5",
    "application/json", nil,
)
```

See `golem-add-http-endpoint-go` for the full mount/route model.

## Approach 4: the actor REST API

Invoke methods (or complete promises) directly against the Golem server over HTTP — usable from any language, including external Go. Constructor and method parameters are records in the REST wire form (`{"kind": ..., "value": ...}`; 64-bit integers are strings):

```shell
# Invoke CounterAgent("my-counter").add(5) and await the result
curl -X POST "$GOLEM_URL/v1/runtime/envs/$ENVIRONMENT_ID/agent-types/CounterAgent/invoke" \
  -H "Authorization: Bearer $GOLEM_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{
    "parameters": {"kind": "record", "value": {"fields": [{"kind": "string", "value": "my-counter"}]}},
    "method": "add",
    "methodParameters": {"kind": "record", "value": {"fields": [{"kind": "s64", "value": "5"}]}},
    "mode": "await"
  }'

# Complete a promise an actor is awaiting (see golem-wait-for-external-input-go)
curl -X POST \
  "$GOLEM_URL/v1/runtime/envs/$ENVIRONMENT_ID/agents/$AGENT_ID/complete" \
  -H "Authorization: Bearer $GOLEM_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"oplogIdx": <oplog_index>, "fingerprint": "<fingerprint>", "data": [<bytes>]}'
```

The invoke body names the actor by exactly one of `parameters` (the key: the keyed actor is created when it is missing) or `agentId` (the actor ID, a UUID). `"mode": "schedule"` triggers the invocation without awaiting it. For promise completion, `$AGENT_ID` is the actor ID; a promise's `PromiseID` (`AgentID`, `Fingerprint`, `OplogIndex`) supplies the actor ID, the fingerprint of the actor incarnation that created the promise (as the UUID string) and the oplog index. All three body fields are required. The generated external Go client (Approach 1) builds these requests for you.

## Key Constraints

- `golem actor invoke` **blocks** until the actor returns; use `-t/--trigger` for fire-and-forget.
- Every invocation carries an idempotency key (auto-generated if not supplied), giving at-most-once execution even if the client retries.
- Constructor arguments in the key must match the Go `ID` struct fields in order.
- A generated Go client is its own module (`golem.local/bridge/<client-dir>`); the consuming `go.mod` needs the `require` and a `replace` pointing at the generated directory.
- A stream-bearing method has no `Trigger`/`Schedule` form: a trigger could not hand back a stream.
- HTTP-endpoint access requires both a `Spec.HTTP` mount and an `httpApi` deployment declaration.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-invoke-agent-go` | Full `golem actor invoke` reference and options |
| `golem-add-http-endpoint-go` | Expose the actor's methods over HTTP |
| `golem-wait-for-external-input-go` | Complete a promise from outside via REST |
| `golem-add-agent-go` | Define the actor being called |
