// Package walker is the DEFINITION of the agent whose invocation waits for
// timers with state in local variables, for the tests of runtime images that are
// taken while invocations run. Behaviour lives in walker/impl.
package walker

import "github.com/golemcloud/golem/sdks/go/golem"

type Id struct{ Name string }

type Tag struct{ Tag string }

var Agent = golem.DefineAgent[Id](golem.Spec{
	Name:        "InFlightWalker",
	Description: "Waits for timers in two goroutines",
	Mode:        golem.Durable,
	Snapshot:    golem.SnapshotDefault.WithKind(golem.SnapshotRuntimeImage),
})

var (
	Walk     = Agent.Method[Tag, string]("walk", golem.Description("Run two goroutines whose timers have different lengths"))
	Finished = Agent.Method[golem.Unit, []string]("finished", golem.Description("Return the results of walk so far"))
)
