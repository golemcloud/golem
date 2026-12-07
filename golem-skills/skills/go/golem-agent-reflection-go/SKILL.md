---
name: golem-agent-reflection-go
description: "Calling Golem actors (agents) from Go without sharing their Go definition — caller-defined method-only and full actor clients, discovered (reflected) clients with canonical JSON, and fully dynamic invocation with packed values. Use when actor types or methods are selected at runtime, many actor types share a method shape, schemas must be inspected or rendered as JSON Schema, or an actor must be reached by its actor ID in a Go Golem project."
---

# Calling Actors with Runtime Reflection (Go)

Normal RPC through the callee's definition package or a generated guest client (see `golem-call-another-agent-go`) is the baseline. Reflection adds three more levels, which compose through actor IDs:

| Level | Use it when | Go |
|---|---|---|
| Caller-defined, method-only | Many actor types share a method shape; you have an actor ID | `golem.DefineAgentClient[Shape]()` + `Method[In, Out]`, `GetByID(id)` |
| Caller-defined, full | You own Go types for one target type, without its definition | `golem.DefineFullAgentClient[Id](name, spec)` + `Method[In, Out]` |
| Discovered | The type or method is chosen at runtime and should be validated | `reflection.DiscoverAgentType` → `Upsert` / `Create` / `GetByID` → `Call` |
| Fully dynamic | Values are already packed; no schema authority kept | `reflection.GetByID(id)` → `Call` |

Every level uses the same verbs: `Call` waits for the result, `Trigger` does not, `Schedule` runs it later. Discovered and dynamic clients live in the `reflection` package (`github.com/golemcloud/golem/sdks/go/golem/reflection`).

## Method-Only Clients

A method-only client declares methods and nothing else, so it calls any existing actor that has them, whatever its type:

```go
type Pingable struct{} // the shape's identity type

var (
	Pinger = golem.DefineAgentClient[Pingable]()
	Ping   = Pinger.Method[golem.Unit, string]("ping")
)

func pingAll(ctx context.Context, ids []golem.AgentID) {
	for _, id := range ids {
		c, err := Pinger.GetByID(id)
		if err != nil {
			continue
		}
		reply, err := Ping.Call(ctx, c, golem.Unit{})
		fmt.Println(id, reply, err)
	}
}
```

`GetByID` addresses the existing actor with the ID, of the type the ID names, and checks nothing else about the target, which the client does not describe; an unknown ID is a `*golem.RemoteCallError` of kind `golem.RemoteNotFound`, and a method mismatch is reported by the host or when the result is decoded. It never creates the actor.

## Full Clients

A full client also declares the target type's name, constructor and lifecycle, so it creates and addresses instances like the actor's own definition:

```go
type CounterID struct{ Name string }
type AddIn struct{ By int64 }

var (
	Counter = golem.DefineFullAgentClient[CounterID]("CounterAgent", golem.AgentClientSpec{})
	Add     = Counter.Method[AddIn, int64]("add")
)

c, err := Counter.Upsert(CounterID{Name: "main"}) // the keyed actor; an error when the target is not deployed
total, err := Add.Call(ctx, c, AddIn{By: 5})

fresh, err := Counter.Create(CounterID{Name: "main"}) // a new actor with a new actor ID and no key
agentID, err := fresh.AgentID()
c, err = Counter.GetByID(agentID) // the existing actor; RemoteNotFound for an unknown ID or another type
found, err := Counter.LookupID(CounterID{Name: "main"}) // golem.Option[golem.AgentID] of the keyed actor, without creating it
```

- `Upsert`, `Create`, `GetByID` and `LookupID` work the same on an actor's own definition (`DefineAgent`), except that there `Upsert` panics instead of returning an error: the target is in the same component, so a failure is a programming mistake. `MustUpsert` (full clients), `MustCreate` and `MustGetByID` panic on a failure.
- `Create` takes `golem.CreateOpt`s: `golem.Keyed()` creates the keyed actor instead and fails with kind `golem.RemoteConflict` when it exists, and `golem.WithEnv(name, value)` adds an environment variable.
- `golem.AgentClientSpec{Mode: golem.Ephemeral}` declares an ephemeral target: it is addressed with `Upsert` only, each invocation runs on a new one-shot instance, and `Create` and `GetByID` are refused.
- `golem.DefineConfiguredFullAgentClient[Id, Cfg]` declares the target's configuration type, so `Create(id, client.WithConfig(cfg))` passes typed creation-time overrides, checked at compile time against `Cfg`.

Generated guest clients are built on full clients.

## Discover and Inspect

```go
for _, t := range reflection.DiscoverAgentTypes() {
	fmt.Println(t.Name(), t.Mode(), t.SourceLanguage())
	for _, m := range t.Methods() {
		fmt.Println("  ", m.Name(), m.Description(), m.ReadOnly())
	}
}

counter, found := reflection.DiscoverAgentType("CounterAgent")
if !found {
	panic("CounterAgent is not deployed in this environment")
}
add, known := counter.Method("add")
if !known {
	panic("CounterAgent has no method add")
}
input := add.Input()                              // a schema.Ref of the parameter record
fmt.Println(golem.Must(input.ToJSONSchema(true))) // e.g. for an LLM
if output, hasOutput := add.Output().Get(); hasOutput {
	fmt.Println(golem.Must(output.ToJSONSchema(true)))
}
```

`Input()` returns a `schema.Ref` for the parameter record. `Output()` returns a `golem.Option[schema.Ref]`: `golem.None[schema.Ref]()` when there is no result. Use `Get()` and check its boolean before accessing the result schema. A `schema.Ref` from `github.com/golemcloud/golem/sdks/go/core/schema` packs and unpacks canonical JSON and renders JSON Schema. `Constructor().Input()` describes the constructor the same way. A discovery miss (not deployed, not visible to the caller) reports `false`. A snapshot never refreshes itself; discover again when a newer deployment matters.

## Call a Discovered Actor

```go
client, err := counter.Upsert(map[string]any{"name": "main"})
if err != nil {
	panic(err)
}
total, invocation, err := client.Call(ctx, "add", map[string]any{"by": "5"}) // s64 is a string
if err != nil {
	var rce *golem.RemoteCallError
	if errors.As(err, &rce) {
		fmt.Println(rce.Kind, rce.Message)
	}
	panic(err)
}
fmt.Println(golem.Must(client.AgentID()), total, invocation.InvocationID)
```

- `Upsert` takes the constructor arguments by name and addresses the keyed actor, which the host creates if it does not exist. `Create(ctorArgs, opts...)` creates a new actor with a new actor ID and no key (`reflection.Keyed()` creates the keyed actor instead, and fails with kind `golem.RemoteConflict` when it exists; `reflection.WithEnv(name, value)` adds an environment variable). `GetByID(agentID)` addresses an existing actor of this type and never creates it. `LookupID(ctorArgs)` returns the actor ID of the keyed actor, or `None`, without creating it. `client.AgentID()` returns `(golem.AgentID, error)`.
- `reflection.WithConfigJSON(path, value)` overrides one declared configuration value at creation, as canonical JSON (`reflection.WithConfigValue(path, schema.SchemaValue)` takes a schema-model value); only `Create` accepts it. Undeclared paths, secrets and invalid values are refused before anything is sent.
- `Call` also returns the invocation's `golem.InvocationMetadata`. `AgentID` names the actor that ran the invocation — for an ephemeral actor, the only record of which instance ran — and `InvocationID` is a `golem.InvocationID`, whose `String()` is `<agent-id>.<uuid>`; `golem.ParseInvocationID` reads that form back. An awaited call cannot be withdrawn by abandoning it.
- `Trigger(method, args)` and `Schedule(at, method, args)` return a `*golem.Invocation[any]` once the target has durably accepted the invocation. Its `ID()` identifies the invocation, `Status()` reads its state, `AwaitResult()` returns the result as canonical JSON, as `Call` does, and `Cancel()` withdraws it while it has not started (`false` once it finished; while it runs, `Cancel()` records a cancel request that its code observes). Only the caller that started the invocation, or a manager, may use the handle. Neither carries a scope card.
- Missing, unexpected or invalid arguments fail with `*schema.ValidationError`, listing every problem, before anything is sent.
- Remote failures are `*golem.RemoteCallError`; for a remote actor error, its `Cause` is a `*golem.AgentError`.

## Actor IDs

A `golem.AgentID` is an opaque UUID that Golem issues; its text form (`String()`, and JSON) is the UUID. The actor's constructor parameters cannot be read out of it: address an actor by its constructor parameters with `Upsert`, and by its actor ID with `GetByID`.

```go
agentID := golem.AgentIDFromUUID(golem.Must(golem.ParseUUID(text))) // or json.Unmarshal into a golem.AgentID

t, found := reflection.DiscoverAgentTypeByID(agentID) // the type behind an existing actor
client := golem.Must(t.GetByID(agentID))
other := golem.Must(t.LookupID(map[string]any{"name": "other"})) // golem.Option[golem.AgentID]
```

Lookup by ID never creates the actor. Actor IDs are scoped to the caller's environment.

## Fully Dynamic

A dynamic client sends values the caller packed itself and validates nothing. Keep a discovered snapshot beside it for validation:

```go
t, _ := reflection.DiscoverAgentType(agentType)
m, _ := t.Method(method)
input := golem.Must(m.Input().PackJSON(args))

client := golem.Must(reflection.GetByID(agentID))
out, _, err := client.Call(ctx, method, input)
if err != nil {
	panic(err)
}
if v, has := out.Get(); has {
	if result, declared := m.Output().Get(); declared {
		fmt.Println(golem.Must(result.UnpackJSON(v)))
	}
}
```

A dynamic client also has `Trigger` and `Schedule`, which return a `*golem.Invocation[golem.Option[schema.SchemaValue]]`. `reflection.GetByID` reaches an existing actor only; to create one or reach a keyed actor by its constructor parameters, use a discovered client's `Upsert` or `Create`.

## Canonical JSON

- Integers up to 32 bits are JSON numbers; `s64`, `u64`, duration nanoseconds and quantity mantissas are base-10 strings (`"5"`). A duration is `{"nanoseconds": "…"}`.
- An absent option is `null`; a result is `{"ok": …}` or `{"err": …}`; a variant case is its name, or `{name: payload}`; a map is `[[k, v], …]`; flags are an array of names; binary is unpadded base64url.
- Streams, futures and other capabilities cannot be packed as JSON; call such methods through a typed client.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-agent-reflection` | Choosing between client approaches, identity rules |
| `golem-call-another-agent-go` | Typed RPC through definitions and guest clients |
| `golem-call-tool-go` | Calling functions the same ways |
| `golem-multi-instance-agent-go` | Keys, actor IDs and actors without a key |
