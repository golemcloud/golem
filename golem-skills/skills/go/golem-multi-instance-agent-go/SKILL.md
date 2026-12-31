---
name: golem-multi-instance-agent-go
description: "Addressing multiple instances of a Go actor (agent) by key or actor ID. Use when the user wants many instances of an actor (one per user/tenant/session), a composite key, actors without a key, or ephemeral instances in a Go Golem project."
---

# Multiple Instances of a Go Actor

## Overview

An actor *type* has many *instances*. Each instance has an **actor ID**, a `golem.AgentID` (a UUID) that Golem issues when it creates the actor. An instance can also have a **key**: its constructor parameters, the **`ID`** struct. `Agent.Upsert(id)` returns a client for the keyed actor of that `ID` — **two `Upsert`s with the same id address the same actor**, created implicitly on first use. `Agent.Create(id)` creates a new actor with a new actor ID and no key; such an actor is reachable only by its actor ID, with `Agent.GetByID(agentID)`. Neither changes `Spec.Mode`, which defaults to durable.

## Key: single or composite

The `ID` struct's fields are the key — use several fields for a composite key:

```go
package session

import "github.com/golemcloud/golem/sdks/go/golem"

// One session instance per (user, device).
type ID struct {
	User   string
	Device string
}

var Agent = golem.DefineAgent[ID](golem.Spec{Name: "SessionAgent", Description: "Per-user, per-device session"})

var Touch = Agent.Method[golem.Unit, int64]("touch", golem.Description("Record activity, return hit count"))
```

## Addressing a specific instance

```go
// Keyed instance for this (user, device) — the same id always maps to the same actor.
c := session.Agent.Upsert(session.ID{User: "alice", Device: "laptop"})
hits := session.Touch.MustCall(ctx, c, golem.Unit{})
```

Iterate ids to address many instances:

```go
for _, u := range users {
    c := session.Agent.Upsert(session.ID{User: u, Device: "web"})
    session.Touch.MustTrigger(c, golem.Unit{}) // fan out
}
```

## Actors without a key

`Create(id, opts...)` creates a **new actor with a new actor ID and no key** each time it is called, and returns a client once its constructor has finished. The constructor still receives `id`. Save the actor ID (`Client.AgentID()`) to reach the same actor again later with `GetByID`:

```go
c, err := session.Agent.Create(session.ID{User: "alice", Device: "kiosk"})
if err != nil {
	return err
}
session.Touch.MustCall(ctx, c, golem.Unit{})

// To reach the SAME actor again later, save and reuse its actor ID:
agentID := c.MustAgentID()
c2, err := session.Agent.GetByID(agentID) // never creates; an unknown ID is golem.RemoteNotFound
if err != nil {
	return err
}
_ = c2
```

`Create` takes `golem.CreateOpt`s: `golem.Keyed()` creates the keyed actor of `id` instead (the one `Upsert` reaches) and fails with a `*golem.RemoteCallError` of kind `golem.RemoteConflict` when it exists; `golem.WithEnv(name, value)` adds an environment variable; `Agent.WithConfig(cfg)` overrides configuration (see `golem-add-config-go`). `MustCreate` and `MustGetByID` panic instead of returning the error. `Agent.LookupID(id)` returns the actor ID of the keyed actor of `id`, or `None` when it does not exist, without creating it.

## Ephemeral mode

Ephemeral types set `Mode: golem.Ephemeral`. They are addressed with `Upsert` only: each invocation through the client runs on a new one-shot instance, so a client can be reused for independent invocations. `Create` and `GetByID` refuse an ephemeral type.

## Key Constraints

- The `ID` fields are the key: the same key addresses the same keyed actor. An actor created with `Create` (without `golem.Keyed()`) has no key and is reachable only by its actor ID.
- The actor ID is an opaque UUID: the actor type and constructor parameters cannot be read out of it.
- Instances are **durable by default**. Set `Spec.Mode` separately for ephemeral execution; do not treat an ephemeral invocation's actor ID as a reusable identity.
- Over HTTP, each `ID` field must appear as a `{var}` in the mount path so a URL selects the instance (see `golem-add-http-endpoint-go`).

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-add-agent-go` | Define the actor type and its `ID` |
| `golem-call-another-agent-go` | Call a specific instance from another actor |
| `golem-add-http-endpoint-go` | Select an instance from a request URL |
