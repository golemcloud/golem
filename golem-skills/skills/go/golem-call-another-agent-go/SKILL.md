---
name: golem-call-another-agent-go
description: "Calling one Go actor (agent) from another via typed RPC. Use when the user asks to invoke, call, or communicate with another actor, do actor-to-actor RPC, or await a result from another actor in a Go Golem project."
---

# Calling Another Actor (RPC) in Go

## Overview

Actors talk to each other through the callee's **definition** package. You get a typed client from `Agent.Upsert(id)` and call a method descriptor on it. The caller imports only the callee's **definition** package (its `ID`, its method descriptors) — never its `impl` — so the two implementations never form a Go import cycle.

Calls are durable: results are recorded in the oplog and replayed after a restart rather than re-issued.

## Steps

1. **Import the callee's definition package** (e.g. `myapp/agents/ledger`).
2. **Get a client** for a specific instance: `ledger.Agent.Upsert(ledger.ID{Region: "eu"})` addresses the keyed actor of these constructor parameters, and creates it when it does not exist.
3. **Call a method descriptor** on the client: `ledger.Record.MustCall(ctx, client, ledger.RecordIn{Amount: 10})`, where `ctx` is the handler's `*golem.Context`, or `Call` to get `(Out, error)` back.
4. If the method returns a `golem.Result`, unwrap it (`.MustOk()` or inspect it).

## Synchronous call

```go
package impl

import (
	"myapp/agents/ledger"
	"myapp/agents/rpccaller"

	"github.com/golemcloud/golem/sdks/go/golem"
)

type state struct{}

var agent = rpccaller.Agent.Implement(func(rpccaller.ID) *state { return &state{} })

func init() {
	agent.Handle(rpccaller.Call, func(ctx *golem.Context[state], in rpccaller.CallIn) int64 {
		// Get a client for the keyed ledger actor of this region.
		c := ledger.Agent.Upsert(ledger.ID{Region: in.Region})
		// MustCall returns the method's Out; here Out is a golem.Result, unwrapped with MustOk.
		return ledger.Record.MustCall(ctx, c, ledger.RecordIn{Amount: in.Amount}).MustOk()
	})
}
```

`Call` and `MustCall` await the callee's result. A concurrent actor can admit a synchronous self-call while the calling invocation waits. With `Serial: true`, a callback blocked by an active ancestor fails with `reentrant-call`. Use `Trigger` or `Schedule` when the caller should continue without waiting (see `golem-recurring-task-go`).

### Plain vs Result returns

`MustCall` returns the method's declared output type **directly**. Only unwrap when that type is a `golem.Result` — don't append `.MustOk()` to a plain return:

```go
// greeter.Hello returns a plain string → use it directly
greeting := greeter.Hello.MustCall(ctx, c, greeter.HelloIn{Name: "alice"})

// ledger.Record returns golem.Result[int64, string] → unwrap
total := ledger.Record.MustCall(ctx, c, ledger.RecordIn{Amount: 10}).MustOk()
```

## Handling a failed call

`Call` returns `(Out, error)`. The error is a `*golem.RemoteCallError` when the callee failed, could not be reached after the runtime's retries, or returned a value that does not decode as `Out`, and when the input does not encode as the callee's parameters (a `golem.RemoteProtocolError`, returned before anything is sent). Its `Kind` classifies the failure, and a remote custom error stays reachable through `errors.As`:

```go
total, err := ledger.Record.Call(ctx, c, ledger.RecordIn{Amount: 10})
if err != nil {
	var remote *golem.RemoteCallError
	if errors.As(err, &remote) && remote.Kind == golem.RemoteNotFound {
		return "the ledger is not deployed"
	}
	panic(err)
}
```

`MustCall` panics with the same error instead. A panic in a method traps the component, as in Rust: the calling invocation fails without retry.

## Concurrent calls

An awaited call is one blocking `Call`. To have several in flight at once, make each in its own goroutine; a goroutine blocked in `Call` yields while the others proceed:

```go
totals := make([]int64, len(in.Regions))
var wg sync.WaitGroup
for i, region := range in.Regions {
    wg.Go(func() {
        c := ledger.Agent.Upsert(ledger.ID{Region: region})
        totals[i] = ledger.Record.MustCall(ctx, c, ledger.RecordIn{Amount: in.Amount}).MustOk()
    })
}
wg.Wait()
```

A call cannot be withdrawn by abandoning its goroutine. Cancelling the `ctx` passed to `Call` drops the call and sends a cancel request to its target; the handler's `ctx` is cancelled when the running invocation receives a cancel request. To start work now and collect it later, `Trigger` it and keep the `*golem.Invocation[Out]` handle:

```go
inv := ledger.Record.MustTrigger(c, ledger.RecordIn{Amount: in.Amount}) // returns once accepted
// ... other work ...
total := golem.Must(inv.AwaitResult()).MustOk() // AwaitResult() returns (Out, error)
```

See `golem-fire-and-forget-go` for the handle's `Status`, `Cancel` and `Method.Invocation(id)`.

## Unwrapping a `golem.Result`

When a method's output is `golem.Result[Ok, Err]`:

```go
res := ledger.Record.MustCall(ctx, c, in) // golem.Result[int64, string]
switch {
case res.IsErr():
    // handle the domain error value
    msg := res.Err()
    _ = msg
default:
    total := res.Ok()
    _ = total
}

// Or fail loud (panic on Err, which fails the calling actor):
total := ledger.Record.MustCall(ctx, c, in).MustOk()
```

## Import-cycle rule (important)

- **impl packages never import each other.** All cross-actor references go through the callee's **definition** package, which imports only the SDK.
- This keeps the import graph a DAG no matter how cyclic the *call* graph is (A↔B mutual calls are fine as long as each impl imports the other's def, not its impl).

## Calling an actor in another component

The definition package only exists inside the component that defines the actor. To call an actor that lives in another component — in any language — use the guest client `golem build` generates for it.

Declare the dependency on the calling component in `golem.yaml`:

```yaml
components:
  example:caller:
    dir: caller
    templates: go
    dependencies:
      agents:
        - example:weather/WeatherAgent
```

`golem build` then generates `golem-temp/bridge-sdk/go/internal/weather-agent-guest-client`, a Go module named `golem.local/bridge/weather-agent-guest-client`. Point the calling component's `go.mod` at it:

```
require golem.local/bridge/weather-agent-guest-client v0.0.0

replace golem.local/bridge/weather-agent-guest-client => ../golem-temp/bridge-sdk/go/internal/weather-agent-guest-client
```

Import it and call through the typed client:

```go
import weather "golem.local/bridge/weather-agent-guest-client"

client, err := weather.UpsertWeatherAgent(weather.WeatherAgentID{City: "London"})
if err != nil {
	return err.Error() // the weather component is not deployed
}
forecast, err := client.Forecast(ctx, 3)              // (Out, error)
forecast = client.MustForecast(ctx, 3)                // panics on a failed call
inv := client.MustTriggerForecast(3)                  // *golem.Invocation[Out], once accepted
again := client.ForecastInvocation(inv.ID())          // rebuild a handle from its ID
```

- `Upsert<Agent>(id)` addresses the keyed actor of the constructor parameters and creates it when it does not exist. `Create<Agent>(id, opts...)` creates a new actor and `Get<Agent>ByID(agentID)` addresses an existing actor by its `golem.AgentID` (an unknown ID is a `*golem.RemoteCallError` of kind `golem.RemoteNotFound`). They return an error when the host cannot resolve the target, as the callee lives in another component that may not be deployed. `MustUpsert<Agent>`, `MustCreate<Agent>` and `MustGet<Agent>ByID` panic instead. An ephemeral callee has only the `Upsert<Agent>` forms.
- `client.AgentID()` returns the `golem.AgentID` of the client's actor, as `(golem.AgentID, error)`; `MustAgentID()` panics on a failure.
- Each method has the forms of a same-component `MethodDef`: `<M>` (`MethodDef.Call`, which takes `ctx`: `(Out, error)`, only `error` without output), `Trigger<M>`, `Schedule<M>(at, …)`, each with a `Must` form, and `<M>Invocation(id)`, which rebuilds the handle that `Trigger<M>` or `Schedule<M>` returned. A failed call returns the SDK's own `*golem.RemoteCallError`, exactly as a same-component call does. Methods that take or return a stream have no trigger or schedule form.
- The `.local` module path can never be fetched from a module proxy, so a missing `replace` fails the build rather than silently resolving something else.
- The client's types are the callee's, generated from its schema: records become structs, variants sealed interfaces with one type per case, enums integer constants with a `String()` method.
- Methods that take or return streams are included, with each stream spelled `golem.AgentStream[T]` (see `golem-streaming-agent-go`).
- `Create<Agent>` takes `golem.CreateOpt`s. Without `golem.Keyed()` it creates a new actor with a new actor ID and no key; with it, it creates the keyed actor of the constructor parameters and fails with a `*golem.RemoteCallError` of kind `golem.RemoteConflict` when that actor exists. `golem.WithEnv(name, value)` adds an environment variable. When the callee declares local configuration, the client also has a `<Agent>Config` struct, with one `values.Option` field per config path (`["limits", "max-items"]` → `LimitsMaxItems`), and a `With<Agent>Config` option. Only the fields you set are sent; the rest keep their provisioned values. `Upsert<Agent>` takes no options: an actor it creates gets its provisioned configuration.

```go
counter, err := counters.CreateCounterAgent(counters.CounterAgentID{Name: "fast"}, golem.Keyed(),
	counters.WithCounterAgentConfig(counters.CounterAgentConfig{Step: golem.Some[uint32](5)}))
```

## Key Constraints

- You call `Method.Call(ctx, client, in)` (not `client.Call(method, in)`): the method descriptor carries the input/output types. Same for `Trigger`, `Schedule` and the `Must` forms; only the awaited `Call` and `MustCall` take `ctx`.
- The client comes from the **definition** (`Def.Agent.Upsert(id)`); the constructor parameters are encoded from the `ID` type, so the caller does not need the callee locally registered.
- Don't keep a `*golem.Invocation` handle across invocations — store its `ID()` and rebuild it with `Method.Invocation(id)`.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-fire-and-forget-go` | Enqueue a call without awaiting a result (`Trigger`) |
| `golem-recurring-task-go` | An actor messages itself / schedules future work |
| `golem-multi-instance-agent-go` | Address a specific instance by key or actor ID, or create actors without a key |
| `golem-add-agent-go` | Define the actor being called |
| `golem-agent-reflection-go` | Call actors without their Go definition (runtime discovery, remote declarations, actor ids) |
