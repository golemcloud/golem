package cancellation

import "github.com/golemcloud/golem/sdks/go/golem"

type ID struct{ Name string }
type WaitInput struct{ Outcome string }
type TargetInput struct{ Target string }
type CallInput struct {
	Target string
	Kind   string
}
type InputCancellationInput struct {
	Target string
	Local  bool
}
type ResourceInput struct {
	Card   golem.PolymorphicPermissionCard
	First  golem.AgentStream[uint32]
	Second golem.AgentStream[uint32]
	Wait   bool
}

var Agent = golem.DefineAgent[ID](golem.Spec{Name: "GoCancellation", Mode: golem.Durable})

var (
	Normal            = Agent.Method[golem.Unit, string]("normal")
	Wait              = Agent.Method[WaitInput, string]("wait")
	Unrequested       = Agent.Method[golem.Unit, string]("unrequested")
	Call              = Agent.Method[CallInput, string]("call")
	Produce           = Agent.Method[golem.Unit, golem.AgentStream[uint32]]("produce")
	Read              = Agent.Method[TargetInput, string]("read")
	Ownership         = Agent.Method[golem.Unit, string]("ownership")
	Resources         = Agent.Method[ResourceInput, string]("resources")
	InputCancellation = Agent.Method[InputCancellationInput, string]("input-cancellation")
	Background        = Agent.Method[TargetInput, int64]("background")
	ChildPanic        = Agent.Method[golem.Unit, string]("child-panic")
)
