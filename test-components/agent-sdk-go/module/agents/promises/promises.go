// Package promises is the DEFINITION of the agent exercising the SDK's promise
// wrapper (golem.NewPromise / Await / CompletePromise). Behaviour lives in
// promises/impl.
package promises

import "github.com/golemcloud/golem/sdks/go/golem"

type Id struct{ Name string }

type OplogIdxIn struct{ OplogIdx int64 }

type CompleteIn struct {
	OplogIdx int64
	Value    string
}

type QuotaOverlapIn struct {
	OplogIdx int64
	Resource string
}

type LockedAddIn struct {
	Target   string
	OplogIdx int64
	Amount   int64
}

type LockedAddOut struct {
	Contended bool
	Value     int64
}

var Agent = golem.DefineAgent[Id](golem.Spec{
	Name: "PromiseAgent", Description: "Exercises the Go SDK promise wrapper", Mode: golem.Durable,
})

var (
	// Create makes a promise and returns its oplog index — the part of the
	// PromiseID a completer needs alongside this agent's own id.
	Create = Agent.Method[golem.Unit, int64]("create", golem.Description("Create a promise and return its oplog index"))
	// Await suspends until the promise is completed and returns its payload.
	Await = Agent.Method[OplogIdxIn, string]("await", golem.Description("Await the promise with the given oplog index"))
	// Complete completes a promise from inside the agent (the agent-to-agent path),
	// reporting whether this call was the one that completed it.
	Complete     = Agent.Method[CompleteIn, bool]("complete", golem.Description("Complete the promise with the given oplog index"))
	QuotaOverlap = Agent.Method[QuotaOverlapIn, bool]("quota-overlap", golem.Description("A waiting quota reserve yields to a sibling goroutine that refunds capacity"))
	LockedAdd    = Agent.Method[LockedAddIn, LockedAddOut]("locked-add")
)
