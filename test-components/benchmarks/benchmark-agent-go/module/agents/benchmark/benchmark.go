package benchmark

import "github.com/golemcloud/golem/sdks/go/golem"

type ID struct{ Name string }
type EphemeralID struct{ Name string }
type RPCID struct{ Name string }
type EchoIn struct{ Message string }
type LargeInputIn struct{ Input []uint8 }
type CPUIn struct{ Length float64 }
type OplogIn struct {
	Length uint32
	Commit bool
}
type SleepIn struct{ Millis uint64 }

var Agent = golem.DefineAgent[ID](golem.Spec{Name: "GoBenchmarkAgent", HTTP: &golem.Mount{Path: "/go/{name}"}})
var Echo = Agent.Method[EchoIn, string]("echo", golem.HTTP(golem.POST("/echo/{message}")))
var Large = Agent.Method[LargeInputIn, uint32]("large_input", golem.HTTP(golem.POST("/large-input")))
var CPU = Agent.Method[CPUIn, uint32]("cpu_intensive", golem.HTTP(golem.POST("/cpu-intensive")))
var Oplog = Agent.Method[OplogIn, uint32]("oplog_heavy")
var Sleep = Agent.Method[SleepIn, bool]("sleep")

var Ephemeral = golem.DefineAgent[EphemeralID](golem.Spec{Name: "GoEphemeralBenchmarkAgent", Mode: golem.Ephemeral})
var EphemeralOplog = Ephemeral.Method[OplogIn, uint32]("oplog_heavy")
var RPC = golem.DefineAgent[RPCID](golem.Spec{Name: "GoRpcBenchmarkAgent"})
var RPCEcho = RPC.Method[EchoIn, string]("echo")
var RPCLarge = RPC.Method[LargeInputIn, uint32]("large_input")
var RPCCPU = RPC.Method[CPUIn, uint32]("cpu_intensive")
var RPCOplog = RPC.Method[OplogIn, uint32]("oplog_heavy")
