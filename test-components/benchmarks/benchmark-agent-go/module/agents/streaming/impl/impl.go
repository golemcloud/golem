package impl

import (
	s "benchmark-agent-go/agents/streaming"
	"fmt"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
	"io"
	"time"
)

type streamState struct {
	name   string
	scalar uint64
}

type toolShape struct{}
type toolSummary struct {
	ChunksRead   uint32
	BytesRead    uint64
	OutputClosed bool
}

var streamingTool = tool.DefineToolClient[toolShape]("streaming")
var toolProduce = streamingTool.OutputCommand[s.ChunkInput, toolSummary]("produce", func(in *s.ChunkInput, spec *tool.CommandSpec) {
	spec.Positional(&in.ChunkCount).Name("chunk-count")
	spec.Positional(&in.ChunkSize).Name("chunk-size")
	spec.Stdout().Required()
})

func output(length, domain uint32, gate *golem.PromiseID) golem.AgentStream[uint32] {
	return golem.ProduceStream(func(w *golem.AgentStreamWriter[uint32]) error {
		prefix := min(length, min(uint32(8), max(uint32(1), length/4)))
		for i := uint32(0); i < length; i++ {
			if gate != nil && i == prefix {
				golem.PromiseByID[[]byte](*gate).MustAwait()
			}
			if err := w.Write(domain + i*3); err != nil {
				return err
			}
		}
		return nil
	})
}

func init() {
	toolImpl := s.ToolCaller.Implement(func(id s.ID) *streamState { return &streamState{name: id.Name} })
	toolImpl.Handle(s.ToolProducer, func(_ *golem.Context[streamState], in s.ChunkInput) s.Report {
		if in.ChunkCount == 0 || in.ChunkSize == 0 {
			panic("chunk dimensions must be positive")
		}
		started := time.Now()
		invocation, err := toolProduce.Call(func(args *s.ChunkInput) { *args = in })
		if err != nil {
			panic(err)
		}
		defer invocation.Cancel()
		stdout := invocation.Stdout()
		defer stdout.Close()
		bytes := make([]byte, in.ChunkSize)
		var first uint64
		for i := uint32(0); i < in.ChunkCount; i++ {
			if _, err := io.ReadFull(stdout, bytes); err != nil {
				panic(err)
			}
			if i == 0 {
				first = uint64(time.Since(started).Nanoseconds())
			}
			for _, b := range bytes {
				if b != byte(i%251) {
					panic("incorrect tool byte")
				}
			}
		}
		var extra [1]byte
		if n, err := stdout.Read(extra[:]); n != 0 || err != io.EOF {
			panic("incorrect tool length")
		}
		summary, err := invocation.Wait()
		if err != nil {
			panic(err)
		}
		if summary.ChunksRead != in.ChunkCount || summary.BytesRead != uint64(in.ChunkCount)*uint64(in.ChunkSize) || summary.OutputClosed {
			panic("incorrect tool summary")
		}
		return s.Report{FirstChunkNanos: first, TotalNanos: uint64(time.Since(started).Nanoseconds()), ChunksRead: in.ChunkCount}
	})
	target := s.Target.Implement(func(id s.TargetID) *streamState { return &streamState{name: id.Name} })
	target.Handle(s.Output, func(_ *golem.Context[streamState], in s.StreamInput) golem.AgentStream[uint32] {
		return output(in.Length, in.Domain, nil)
	})
	target.Handle(s.GatedOutput, func(_ *golem.Context[streamState], in s.GatedInput) golem.AgentStream[uint32] {
		return output(in.Length, in.Domain, &in.Gate)
	})
	target.Handle(s.Siblings, func(_ *golem.Context[streamState], in s.SiblingsInput) golem.Tuple2[golem.AgentStream[uint32], golem.AgentStream[uint32]] {
		return golem.Tuple2[golem.AgentStream[uint32], golem.AgentStream[uint32]]{A: output(in.Length, 1000, &in.LeftGate), B: output(in.Length+3, 100000, &in.RightGate)}
	})
	target.Handle(s.Nested, func(_ *golem.Context[streamState], in s.SiblingsInput) golem.Tuple2[golem.AgentStream[s.NestedItem], golem.AgentStream[s.NestedItem]] {
		return golem.Tuple2[golem.AgentStream[s.NestedItem], golem.AgentStream[s.NestedItem]]{
			A: golem.StreamOf(s.NestedItem{Label: "left", Values: output(in.Length, 1000, &in.LeftGate)}),
			B: golem.StreamOf(s.NestedItem{Label: "right", Values: output(in.Length+3, 100000, &in.RightGate)}),
		}
	})
	target.Handle(s.Chunks, func(_ *golem.Context[streamState], in s.ChunkInput) golem.AgentStream[[]byte] {
		return golem.ProduceStream(func(w *golem.AgentStreamWriter[[]byte]) error {
			for i := uint32(0); i < in.ChunkCount; i++ {
				bytes := make([]byte, in.ChunkSize)
				for j := range bytes {
					bytes[j] = byte(i % 251)
				}
				if err := w.Write(bytes); err != nil {
					return err
				}
			}
			return nil
		})
	})
	target.Handle(s.CreateGate, func(_ *golem.Context[streamState], _ golem.Unit) golem.PromiseID {
		return golem.NewPromise[[]byte]().ID()
	})
	target.Handle(s.Ping, func(_ *golem.Context[streamState], _ golem.Unit) uint64 { return 42 })
	target.Handle(s.Increment, func(ctx *golem.Context[streamState], _ golem.Unit) uint64 {
		ctx.State.scalar++
		return ctx.State.scalar
	})
	caller := s.Caller.Implement(func(id s.CallerID) *streamState { return &streamState{name: id.Name} })
	caller.Handle(s.ScalarCall, func(ctx *golem.Context[streamState], _ golem.Unit) uint64 {
		return s.Increment.MustCall(ctx, s.Target.Upsert(s.TargetID{Name: ctx.State.name}), golem.Unit{})
	})
	caller.Handle(s.Producer, func(ctx *golem.Context[streamState], in s.ChunkInput) s.Report {
		if in.ChunkCount == 0 {
			panic("chunk count must be positive")
		}
		started := time.Now()
		stream := s.Chunks.MustCall(ctx, s.Target.Upsert(s.TargetID{Name: ctx.State.name}), in)
		defer stream.Close()
		var first uint64
		var count uint32
		for chunk, err := range stream.All() {
			if err != nil {
				panic(err)
			}
			if count == 0 {
				first = uint64(time.Since(started).Nanoseconds())
			}
			if len(chunk) != int(in.ChunkSize) {
				panic("incorrect chunk size")
			}
			for _, b := range chunk {
				if b != byte(count%251) {
					panic(fmt.Sprintf("incorrect chunk %d", count))
				}
			}
			count++
		}
		if count != in.ChunkCount {
			panic("incorrect chunk count")
		}
		return s.Report{FirstChunkNanos: first, TotalNanos: uint64(time.Since(started).Nanoseconds()), ChunksRead: count}
	})
}
