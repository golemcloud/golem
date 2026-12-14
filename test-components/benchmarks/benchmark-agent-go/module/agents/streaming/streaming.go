package streaming

import "github.com/golemcloud/golem/sdks/go/golem"

type ID struct{ Name string }
type TargetID struct{ Name string }
type CallerID struct{ Name string }
type StreamInput struct {
	Length uint32
	Domain uint32
}
type GatedInput struct {
	Length uint32
	Domain uint32
	Gate   golem.PromiseID
}
type SiblingsInput struct {
	Length    uint32
	LeftGate  golem.PromiseID
	RightGate golem.PromiseID
}
type ChunkInput struct {
	ChunkCount uint32
	ChunkSize  uint32
}
type Report struct {
	FirstChunkNanos uint64
	TotalNanos      uint64
	ChunksRead      uint32
}
type NestedItem struct {
	Label  string
	Values golem.AgentStream[uint32]
}

var ToolCaller = golem.DefineAgent[ID](golem.Spec{Name: "ToolStreamingCaller"})
var ToolProducer = ToolCaller.Method[ChunkInput, Report]("benchmark_producer")
var Target = golem.DefineAgent[TargetID](golem.Spec{Name: "StreamingRpcTarget"})
var Output = Target.Method[StreamInput, golem.AgentStream[uint32]]("benchmark_output")
var GatedOutput = Target.Method[GatedInput, golem.AgentStream[uint32]]("benchmark_gated_output")
var Siblings = Target.Method[SiblingsInput, golem.Tuple2[golem.AgentStream[uint32], golem.AgentStream[uint32]]]("benchmark_gated_siblings")
var Nested = Target.Method[SiblingsInput, golem.Tuple2[golem.AgentStream[NestedItem], golem.AgentStream[NestedItem]]]("benchmark_gated_nested_siblings")
var Chunks = Target.Method[ChunkInput, golem.AgentStream[[]byte]]("produce_binary_chunks")
var CreateGate = Target.Method[golem.Unit, golem.PromiseID]("create_output_gate")
var Ping = Target.Method[golem.Unit, uint64]("ping")
var Increment = Target.Method[golem.Unit, uint64]("increment")
var Caller = golem.DefineAgent[CallerID](golem.Spec{Name: "StreamingRpcCaller"})
var Producer = Caller.Method[ChunkInput, Report]("benchmark_producer")
var ScalarCall = Caller.Method[golem.Unit, uint64]("call_stream_free")
