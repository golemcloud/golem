---
name: golem-recurring-task-go
description: "Recurring / scheduled work in a Go actor (agent). Use when the user wants a periodic task, a cron-like loop, a self-rescheduling actor, or to schedule a future invocation (of itself or another actor) in a Go Golem project."
---

# Recurring & Scheduled Tasks in Go

## Overview

A recurring task is a method that **reschedules itself**: it does its work, then schedules the next run. Scheduling uses `Method.Schedule(client, at, in)`, which arranges an invocation at a future time and returns a `*golem.Invocation[Out]` handle once the target accepted it (and an error if it was not accepted; `MustSchedule` panics instead). The handle's `Cancel()` withdraws the invocation until it starts.

To message itself an actor needs a client for its **own** instance. `Agent.MustGetByID(ctx.AgentID())` returns one: `ctx.AgentID()` is the running instance's actor ID, read from the host on each call, so it is also right after a snapshot restore or a fork.

## Steps

1. **Build the self client** from `ctx.AgentID()` inside each handler with `Agent.MustGetByID` (or `GetByID`, which returns the error).
2. **Add a tick method** that does the work and then `Schedule`s itself for the next run.
3. **Start the loop** — a `Start` method (or an external trigger) schedules the first tick.

## Example

Definition (`agents/poller/poller.go`):

```go
package poller

import "github.com/golemcloud/golem/sdks/go/golem"

type ID struct{ Name string }

var Agent = golem.DefineAgent[ID](golem.Spec{Name: "PollerAgent", Description: "Periodic poller"})

var (
	Start = Agent.Method[golem.Unit, golem.Unit]("start", golem.Description("Begin the recurring loop"))
	Tick  = Agent.Method[golem.Unit, golem.Unit]("tick", golem.Description("One iteration; reschedules itself"))
)
```

Implementation (`agents/poller/impl/impl.go`):

```go
package impl

import (
	"time"

	"myapp/agents/poller"

	"github.com/golemcloud/golem/sdks/go/golem"
)

const interval = time.Minute

type state struct{}

var agent = poller.Agent.Implement(func(poller.ID) *state { return &state{} })

func init() {
	agent.Handle(poller.Start, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		self := poller.Agent.MustGetByID(ctx.AgentID())
		poller.Tick.MustSchedule(self, time.Now().Add(interval), golem.Unit{})
		return golem.Unit{}
	})

	agent.Handle(poller.Tick, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		// ... do the periodic work ...

		// schedule the next iteration
		self := poller.Agent.MustGetByID(ctx.AgentID())
		poller.Tick.MustSchedule(self, time.Now().Add(interval), golem.Unit{})
		return golem.Unit{}
	})
}
```

Kick off the loop by invoking `start` once (from the CLI, an HTTP endpoint, or another actor).

This minimal recipe requires one `start` call per actor identity; call `tick` only
through the scheduled chain. Repeating either call creates another chain.
Executor restarts recover the existing chain: do not call `start` again after a
restart. The example has no stop or application-level restart method. To add
cancellation, store the pending tick's `ID()` in state, cancel it with
`poller.Tick.Invocation(id).Cancel()`, and use a state flag in `tick` so a tick
that was not withdrawn exits without doing work or scheduling another tick.

## Scheduling vs immediate self-messaging

- `Schedule(client, at, in) (*Invocation[Out], error)` — run at a future `time.Time`. Keep `inv.ID()` in state to cancel it in a later invocation: `poller.Tick.Invocation(id).Cancel()` returns `true` when it withdrew the tick, `false` when it already finished. `MustSchedule` panics instead of returning the error.
- `Trigger(client, in)` / `MustTrigger(client, in)` — enqueue immediately, no delay (use it to advance a state machine to the next step now).
- **Never self-`Call`** — a synchronous call into the same instance fails with a `reentrant-call` RPC error (one instance processes one invocation at a time). Self-messaging must use `Trigger` or `Schedule`; prefer `Schedule` for a loop, because a trigger chain stays in the call tree of the call that started it, so a serial actor above the loop refuses an awaited call from any step with `reentrant-call`, while a scheduled invocation starts a new call tree.

## Key Constraints

- Build the self client from `ctx.AgentID()`, not from an `ID` kept in state: a snapshot restore does not run the constructor, so state set only there is empty after a restore.
- The reschedule must live in the tick handler itself (a package-level descriptor referencing its own handler in an `init()` is fine; there is no var-initialization cycle because the handler is registered in `init`, not in a `var` initializer).
- Compute the next time with `time.Now().Add(interval)`; the scheduled time is recorded durably.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-fire-and-forget-go` | Enqueue an immediate invocation (`Trigger`) |
| `golem-call-another-agent-go` | Await a result from another actor |
| `golem-add-agent-go` | Define the actor |
