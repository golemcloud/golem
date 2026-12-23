package impl

import (
	"crypto/rand"
	"encoding/binary"
	"time"

	b "benchmark-agent-go/agents/benchmark"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/durability"
)

type state struct{ name string }

func cpuIntensive(length uint32) uint32 {
	n := int(length)
	a, b, c := make([][]uint32, n), make([][]uint32, n), make([][]uint32, n)
	for i := range n {
		a[i], b[i], c[i] = make([]uint32, n), make([]uint32, n), make([]uint32, n)
		for j := range n {
			a[i][j], b[i][j] = 1, 2
		}
	}
	for i := range n {
		for j := range n {
			var sum uint32
			for k := range n {
				sum += a[i][k] * b[k][j]
			}
			c[i][j] = sum
		}
	}
	var result uint32
	for i := range n {
		for j := range n {
			result ^= c[i][j]
		}
	}
	return result
}

func oplogHeavy(in b.OplogIn) uint32 {
	var result uint32
	for range in.Length {
		var bytes [4]byte
		if _, err := rand.Read(bytes[:]); err != nil {
			panic(err)
		}
		result ^= binary.LittleEndian.Uint32(bytes[:])
		if in.Commit {
			durability.OplogCommit(1)
		}
	}
	return result
}

func init() {
	impl := b.Agent.Implement(func(id b.ID) *state { return &state{name: id.Name} })
	impl.Handle(b.Echo, func(_ *golem.Context[state], in b.EchoIn) string { return in.Message })
	impl.Handle(b.Large, func(_ *golem.Context[state], in b.LargeInputIn) uint32 { return uint32(len(in.Input)) })
	impl.Handle(b.CPU, func(_ *golem.Context[state], in b.CPUIn) uint32 { return cpuIntensive(uint32(in.Length)) })
	impl.Handle(b.Oplog, func(_ *golem.Context[state], in b.OplogIn) uint32 { return oplogHeavy(in) })
	impl.Handle(b.Sleep, func(_ *golem.Context[state], in b.SleepIn) bool {
		time.Sleep(time.Duration(in.Millis) * time.Millisecond)
		return true
	})
	e := b.Ephemeral.Implement(func(id b.EphemeralID) *state { return &state{name: id.Name} })
	e.Handle(b.EphemeralOplog, func(_ *golem.Context[state], in b.OplogIn) uint32 { return oplogHeavy(in) })
	r := b.RPC.Implement(func(id b.RPCID) *state { return &state{name: id.Name} })
	r.Handle(b.RPCEcho, func(ctx *golem.Context[state], in b.EchoIn) string {
		return b.Echo.MustCall(ctx, b.Agent.Upsert(b.ID{Name: ctx.State.name}), in)
	})
	r.Handle(b.RPCLarge, func(ctx *golem.Context[state], in b.LargeInputIn) uint32 {
		return b.Large.MustCall(ctx, b.Agent.Upsert(b.ID{Name: ctx.State.name}), in)
	})
	r.Handle(b.RPCCPU, func(ctx *golem.Context[state], in b.CPUIn) uint32 {
		return b.CPU.MustCall(ctx, b.Agent.Upsert(b.ID{Name: ctx.State.name}), in)
	})
	r.Handle(b.RPCOplog, func(ctx *golem.Context[state], in b.OplogIn) uint32 {
		return b.Oplog.MustCall(ctx, b.Agent.Upsert(b.ID{Name: ctx.State.name}), in)
	})
}
