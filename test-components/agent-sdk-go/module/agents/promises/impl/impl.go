// Package impl is the IMPLEMENTATION of the promise agent. Create mints a
// promise and keeps the handle in state, returning its oplog index so an external
// completer (the executor's complete-promise API, or another agent) can address
// it; Await suspends the worker until that promise is completed.
package impl

import (
	"fmt"
	"sync"

	"agent-sdk-go/agents/promises"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/logging"
)

// state keeps the created promises by oplog index, so Await can pick the one the
// caller names without having to rebuild a PromiseID from parts.
type state struct {
	created map[uint64]*golem.Promise[string]
	mu      sync.Mutex
	value   int64
}

var agent = promises.Agent.Implement(func(promises.Id) *state {
	return &state{created: map[uint64]*golem.Promise[string]{}}
})

func init() {
	agent.Handle(promises.LockedAdd, func(ctx *golem.Context[state], in promises.LockedAddIn) promises.LockedAddOut {
		contended := !ctx.State.mu.TryLock()
		if contended {
			logging.Log(logging.Info, "mutex", "contended")
			ctx.State.mu.Lock()
		}
		defer ctx.State.mu.Unlock()
		before := ctx.State.value
		peer := promises.Agent.Upsert(promises.Id{Name: in.Target})
		promises.Await.MustCall(ctx, peer, promises.OplogIdxIn{OplogIdx: in.OplogIdx})
		ctx.State.value = before + in.Amount
		return promises.LockedAddOut{Contended: contended, Value: ctx.State.value}
	})
	agent.Handle(promises.Create, func(ctx *golem.Context[state], _ golem.Unit) int64 {
		p := golem.NewPromise[string]()
		id := p.ID()
		ctx.State.created[id.OplogIndex] = p
		return int64(id.OplogIndex)
	})
	agent.Handle(promises.Await, func(ctx *golem.Context[state], in promises.OplogIdxIn) string {
		p := ctx.State.created[uint64(in.OplogIdx)]
		if p == nil {
			panic(fmt.Errorf("no promise created with oplog index %d", in.OplogIdx))
		}
		return p.MustAwait() // suspends until completed
	})
	agent.Handle(promises.Complete, func(ctx *golem.Context[state], in promises.CompleteIn) bool {
		p := ctx.State.created[uint64(in.OplogIdx)]
		if p == nil {
			panic(fmt.Errorf("no promise created with oplog index %d", in.OplogIdx))
		}
		return golem.CompletePromise(p.ID(), in.Value)
	})
	agent.Handle(promises.QuotaOverlap, func(ctx *golem.Context[state], in promises.QuotaOverlapIn) bool {
		p := ctx.State.created[uint64(in.OplogIdx)]
		if p == nil {
			panic(fmt.Errorf("no promise created with oplog index %d", in.OplogIdx))
		}
		token := golem.NewQuotaToken(in.Resource, 1)
		held := golem.Must(token.Reserve(1))
		reserved := make(chan *golem.Reservation, 1)
		go func() {
			reserved <- golem.Must(token.Reserve(1))
		}()
		p.MustAwait()
		held.Commit(0)
		(<-reserved).Commit(1)
		return true
	})
}
