---
name: golem-wait-for-external-input-go
description: "Waiting for external input using Golem promises in a Go Golem project. Use when the user asks about promises, waiting for external events, human-in-the-loop workflows, pausing an actor (agent) until an external signal, or suspending execution until data arrives from outside in a Go Golem project."
---

# Waiting for External Input with Golem Promises (Go)

## Overview

A **Golem promise** lets an actor suspend its execution until an external event completes it. The actor creates a promise, hands the promise ID to an external system (another actor, a webhook, a UI, an HTTP API call), and then awaits the result. Creation does not suspend the actor. A durable actor awaiting a pending promise can suspend after the suspension policy delay, freeing guest execution resources while persisted state and other resources remain. The wait survives restarts via oplog replay.

In Go a promise is a typed handle `golem.Promise[T]`: the completion payload is decoded as `T` via JSON (or passed through unchanged when `T` is `[]byte`).

## Steps

1. **Create a promise** inside a handler with `golem.NewPromise[T]()`.
2. **Persist its ID** (`p.ID()`) in the actor's state, and/or hand it to the outside world so someone can complete it later.
3. **Await it** with `golem.PromiseByID[T](id).MustAwait()` (or `p.MustAwait()` in the same invocation) — a durable invocation can suspend after the suspension policy delay.
4. **Complete it** from another actor with `golem.CompletePromise(id, value)`, or from off-platform via the worker REST endpoint / a minted `WebhookURL()`.

## API (from `promise.go`)

| Function / Method | Signature | Description |
|-------------------|-----------|-------------|
| `golem.NewPromise[T]` | `func NewPromise[T any]() *Promise[T]` | Create a fresh promise owned by the current actor |
| `golem.PromiseByID[T]` | `func PromiseByID[T any](id PromiseID) *Promise[T]` | Rebuild a handle from a stored `PromiseID` |
| `(*Promise[T]).ID` | `func (p *Promise[T]) ID() PromiseID` | The durable identity to persist or hand out |
| `(*Promise[T]).Await` | `func (p *Promise[T]) Await() (T, error)` | Durably block until completed; returns the payload as `T`, or an error if it does not decode as `T` |
| `(*Promise[T]).MustAwait` | `func (p *Promise[T]) MustAwait() T` | `Await` that panics if the payload does not decode |
| `(*Promise[T]).AwaitContext` | `func (p *Promise[T]) AwaitContext(ctx context.Context) (T, error)` | `Await` that gives up with `ctx.Err()` when the context ends first |
| `(*Promise[T]).WebhookURL` | `func (p *Promise[T]) WebhookURL() string` | Mint an external URL whose POST body completes the promise |
| `golem.CompletePromise[T]` | `func CompletePromise[T any](id PromiseID, value T) bool` | Complete a promise from another actor; returns `false` if already completed |

The error from `Await` reports only a payload that does not decode as `T`: the bytes come from whoever completed the promise, so a mismatch is theirs. `MustAwait` panics instead, and the panic traps the component, as in Rust. Only the actor that created the promise may `Await` it — awaiting from another actor traps in the host.

`p.AwaitContext(ctx)` gives up when the context ends — a deadline from `context.WithTimeout` or a cancellation — and returns `ctx.Err()`; a payload that does not decode is returned as an error too. Giving up only stops that wait: the promise can still be completed, and a later `Await` returns its value.

## `PromiseID` structure

`golem.PromiseID` is JSON-marshalable and carries exactly what the REST complete endpoint needs:

```go
type PromiseID struct {
    AgentID     golem.AgentID // the actor that created the promise: its actor ID, a UUID (the ":agent_id" path segment)
    Fingerprint golem.UUID    // the actor incarnation that created the promise ("fingerprint", as the UUID string)
    OplogIndex  uint64        // disambiguates promises from the same incarnation ("oplogIdx")
}
```

A deleted and re-created actor keeps its `AgentID` but gets a new `Fingerprint`, so a promise ID of the deleted incarnation no longer completes anything. `id.String()` renders `<agent-id>/<fingerprint>/<oplog-idx>`, the form Golem displays a promise ID in.

## Full example: human-in-the-loop approval

### Definition (`agents/approval/approval.go`)

```go
// Package approval is the DEFINITION of the human-in-the-loop approval actor.
package approval

import "github.com/golemcloud/golem/sdks/go/golem"

// Verdict is the promise payload, typed as JSON by golem.Promise.
type Verdict struct {
    Approved bool
    Reason   string
}

type ID struct{ Queue string }

var Agent = golem.DefineAgent[ID](golem.Spec{
    Name:        "ApprovalAgent",
    Description: "Human-in-the-loop approvals via durable promises",
})

var (
    // Request opens the promise and returns its id for an external completer.
    Request = Agent.Method[golem.Unit, golem.PromiseID]("request", golem.Description("Open an approval request, returning the promise id to complete"))
    // Await durably blocks until the open request is completed.
    Await = Agent.Method[golem.Unit, Verdict]("await", golem.Description("Durably block until the open request is completed"))
)
```

### Implementation (`agents/approval/impl/impl.go`)

```go
// Package impl is the IMPLEMENTATION of the approval actor. Await durably
// SUSPENDS the invocation until the promise is completed.
package impl

import (
    "myapp/agents/approval"

    "github.com/golemcloud/golem/sdks/go/golem"
)

// state remembers the open promise across invocations.
type state struct {
    pending golem.PromiseID
    open    bool
}

var agent = approval.Agent.Implement(func(approval.ID) *state { return &state{} })

func init() {
    agent.Handle(approval.Request, func(ctx *golem.Context[state], _ golem.Unit) golem.PromiseID {
        p := golem.NewPromise[approval.Verdict]()
        ctx.State.pending = p.ID() // persist so a later invocation can Await it
        ctx.State.open = true
        return p.ID()
    })

    agent.Handle(approval.Await, func(ctx *golem.Context[state], _ golem.Unit) approval.Verdict {
        if !ctx.State.open {
            panic("no open approval request — call request first")
        }
        // Rebuild the handle from the stored id and durably suspend until completion.
        return golem.PromiseByID[approval.Verdict](ctx.State.pending).MustAwait()
    })
}
```

## Completing from another actor

```go
// From any actor — actor-to-actor completion:
ok := golem.CompletePromise(pendingID, approval.Verdict{Approved: true, Reason: "looks good"})
_ = ok // false means it was already completed (idempotency signal)
```

## Completing from outside Golem (REST)

Hand the `PromiseID` fields (actor ID, fingerprint and oplog index) to the external system; it POSTs to the worker-service complete endpoint of the actor's environment:

```shell
curl -X POST \
  "$GOLEM_URL/v1/runtime/envs/$ENVIRONMENT_ID/agents/$AGENT_ID/complete" \
  -H 'Content-Type: application/json' \
  -d '{"oplogIdx": <oplog_index>, "fingerprint": "<fingerprint>", "data": [<bytes>]}'
```

`$AGENT_ID` is `id.AgentID.String()`. All three body fields are required; `fingerprint` is `id.Fingerprint.String()`.

The `data` bytes become the payload `Await` decodes as `T` (JSON when `T` is a struct).

## Webhook-style callback

When the actor type is HTTP-API-deployed (its `Spec.HTTP` is set and it is declared in the manifest's `httpApi` deployment), mint a URL whose POST body completes the promise:

```go
p := golem.NewPromise[Event]()
url := p.WebhookURL() // hand this to an off-platform system; its POST body completes the promise
ctx.State.pending = p.ID()
// later, in another invocation:
event := golem.PromiseByID[Event](ctx.State.pending).MustAwait()
```

`WebhookURL` is fail-loud: it traps if the actor is not HTTP-API-deployed.

## Key Constraints

- The promise payload is typed as `T` via JSON. Use `golem.Promise[[]byte]` as an escape hatch to carry raw, non-JSON bytes through unchanged.
- Only the **creating** actor may `Await` a promise; awaiting from a different actor traps.
- Persist `p.ID()` in the actor's state if the promise is created in one invocation and awaited in another. Actors admit concurrent invocations by default, so ensure the promise exists before starting the invocation that awaits it.
- `Await` returns an error only for a payload that does not decode as `T`; the wait itself is durable and is not retried by the caller.
- `CompletePromise` returns `false` if the promise was already completed; treat it as the idempotency signal, not a failure.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-call-another-agent-go` | An actor completes another actor's promise via RPC |
| `golem-parallel-workers-go` | Fan out work and collect results via promises |
| `golem-add-http-endpoint-go` | Expose the actor over HTTP so `WebhookURL` works |
| `golem-add-agent-go` | Define the actor that creates the promise |
