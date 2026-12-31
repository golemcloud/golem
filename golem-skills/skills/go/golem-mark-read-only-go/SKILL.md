---
name: golem-mark-read-only-go
description: "Marking Go actor (agent) methods as read-only for a side-effect-free guarantee and result caching. Use when the user wants a cacheable query method, a method that must not do remote side effects, or HTTP GET endpoints backed by a read-only method in a Go Golem project."
---

# Marking Actor Methods as Read-Only (Go)

## Overview

A **read-only** method is one you promise is a pure read of the actor's
already-loaded state. Golem enforces the most important part of the contract: the
runtime **traps outgoing HTTP and actor RPC** from a read-only method. In
exchange, Golem **caches the result** per the chosen cache policy.

You mark a method read-only by passing the `golem.ReadOnly(...)` option to
`Agent.Method` in the **definition** package — it is a `golem.MethodOpt`,
just like `golem.Description(...)` and `golem.HTTP(...)`.

## Steps

1. **Add `golem.ReadOnly()`** as an option on the method descriptor in the def package.
2. **(Optional) choose a cache policy** — pass `golem.NoCache()`, `golem.CacheUntilWrite()`, or `golem.CacheFor(ttl)`.
3. **Keep the handler pure** — no outgoing HTTP, no RPC, no mutation of durable state.
4. **Build** — run `golem build`.

## Usage

```go
// Package counter is the DEFINITION.
package counter

import "github.com/golemcloud/golem/sdks/go/golem"

type ID struct{ Name string }

var Agent = golem.DefineAgent[ID](golem.Spec{Name: "CounterAgent"})

var (
	// Read-write: mutates shared state.
	Increment = Agent.Method[golem.Unit, int64]("increment")

	// Read-only: pure read over already-loaded state (default cache policy).
	Value = Agent.Method[golem.Unit, int64]("value", golem.ReadOnly())
)
```

The implementation is unchanged — a read-only method is an ordinary handler that
happens not to perform side effects:

```go
func init() {
	agent.Handle(counter.Increment, func(ctx *golem.Context[state], _ golem.Unit) int64 {
		ctx.State.count++
		return ctx.State.count
	})
	agent.Handle(counter.Value, func(ctx *golem.Context[state], _ golem.Unit) int64 {
		return ctx.State.count // pure read
	})
}
```

## Cache Policy

Pass at most one `golem.CachePolicy` to `golem.ReadOnly(...)`. The default (no
argument) is `CacheUntilWrite`.

| Policy | Call | Behavior |
|---|---|---|
| Until write (default) | `golem.ReadOnly()` or `golem.ReadOnly(golem.CacheUntilWrite())` | Cached until a mutating (non-read-only) invocation of the actor successfully completes |
| TTL | `golem.ReadOnly(golem.CacheFor(30 * time.Second))` | Cached at most for the given duration; a successful mutating invocation invalidates it sooner |
| No cache | `golem.ReadOnly(golem.NoCache())` | Runs every time; still side-effect-free, never cached |

```go
import "time"

var (
	// Cached until the next write.
	GetCatalog = Agent.Method[golem.Unit, Catalog]("catalog", golem.ReadOnly())

	// Cached for at most a minute; a successful mutating invocation invalidates it.
	GetRates = Agent.Method[golem.Unit, Rates]("rates", golem.ReadOnly(golem.CacheFor(time.Minute)))

	// Never cached, but still trapped against remote side effects.
	Compute = Agent.Method[ComputeIn, int64]("compute", golem.ReadOnly(golem.NoCache()))
)
```

`golem.CacheFor` requires a **positive** ttl — `golem.CacheFor(0)` (or a negative
duration) is a definition error; use `golem.NoCache()` to disable caching.

## What the Runtime Enforces (and what it doesn't)

A read-only method must be a pure function of the actor's already-loaded state and
its inputs.

| Allowed | Trapped by the runtime | Not checked — your responsibility |
|---|---|---|
| Reading `ctx.State` fields | Outgoing HTTP requests | Mutating `ctx.State` in memory |
| Computation over inputs | RPC calls to other actors | Reading the clock / current time |
| Returning derived values | | Randomness |
| | | Reading environment variables |

- **Outgoing HTTP and actor RPC trap** with a read-only violation before they run.
  A read-only method therefore cannot call another actor — do read-only RPC
  fan-out from a regular method instead (see `golem-call-another-agent-go`).
- **In-memory mutation, clocks, randomness, and env reads are NOT detected.** They
  do not trap, but they break the cache contract (a cached, stale, or
  non-deterministic value). Keeping the method pure is up to you. If you need any
  of them, use a regular (non-read-only) method.

## Common Pitfalls

- **Read-only on an `Ephemeral` actor is a definition error** — ephemeral actors
  have no shared state to read. Remove `golem.ReadOnly()` or make the actor
  durable (see `golem-configure-durability-go`).
- **Setting `golem.ReadOnly()` twice on one method is a definition error**, as is
  passing **more than one** cache policy — both are reported at discovery.
- **`golem.NoCache()` does not relax the contract** — it only disables caching;
  outgoing HTTP and RPC still trap and the same purity rules apply.

## HTTP endpoints

Read-only methods are the natural fit for HTTP `GET`/`HEAD` endpoints. Combine
`golem.ReadOnly(...)` with `golem.HTTP(golem.GET(...))` on the same method (see
`golem-add-http-endpoint-go`):

```go
var GetCatalog = Agent.Method[golem.Unit, Catalog]("catalog", golem.ReadOnly(), golem.HTTP(golem.GET("/catalog")))
```

## Caching per caller

Read-only results are cached per `(method, input, caller, permissions)`: each caller gets its own
entry, and anonymous calls share one only when their whole caller record is the same
(for example, no token). There is no option for this. A read-only
handler reads its caller with `ctx.Caller()`, like any other handler:

```go
var Balance = Agent.Method[golem.Unit, int64]("balance", golem.ReadOnly(golem.CacheFor(time.Minute)))

agent.Handle(Balance, func(ctx *golem.Context[state], _ golem.Unit) int64 {
	ref, ok := ctx.Caller().Original.Ref()
	if !ok {
		return 0 // anonymous
	}
	return ctx.State.balances[ref]
})
```

## Key Constraints

- `golem.ReadOnly(...)` is a per-method option in the **definition** package; an
  actor freely mixes read-only and regular methods.
- Cache policy is only expressible via `golem.ReadOnly(...)`; a regular method
  cannot carry one.
- Read-only is only valid on **Durable** actors.
- Pass **at most one** cache policy; the default is `golem.CacheUntilWrite()`.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-configure-durability-go` | Read-only requires a durable actor; configure durability/snapshots |
| `golem-add-http-endpoint-go` | Expose a read-only method as a cacheable GET/HEAD endpoint |
| `golem-call-another-agent-go` | Read-only methods cannot RPC; fan out from a regular method |
| `golem-add-agent-go` | Define the actor and its methods |
