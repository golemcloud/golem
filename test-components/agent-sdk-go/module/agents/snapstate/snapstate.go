// Package snapstate is the DEFINITION of the agent exercising the SDK's custom
// snapshot support (golem.Snapshotter). Behaviour lives in snapstate/impl.
package snapstate

import "github.com/golemcloud/golem/sdks/go/golem"

type Id struct{ Name string }

var Agent = golem.DefineAgent[Id](golem.Spec{
	Name:        "SnapAgent",
	Description: "Exercises the Go SDK custom snapshot (Snapshotter)",
	Mode:        golem.Durable,
	Snapshot:    golem.SnapshotEveryN(2),
})

var (
	Bump   = Agent.Method[golem.Unit, int64]("bump", golem.Description("Increase the counter and return it"))
	Value  = Agent.Method[golem.Unit, int64]("value", golem.Description("Return the current counter"))
	Origin = Agent.Method[golem.Unit, string]("origin", golem.Description("Return how the running state was built"))
)

// ImageAgent is the same agent with runtime image periodic snapshots. Its
// origin shows whether a restore ran the restore hook.
// ImageId is its identity; each agent needs its own Id type.
type ImageId struct{ Name string }

var ImageAgent = golem.DefineAgent[ImageId](golem.Spec{
	Name:        "ImageSnapAgent",
	Description: "Exercises the Go SDK custom snapshot hooks with runtime image snapshots",
	Mode:        golem.Durable,
	Snapshot:    golem.SnapshotEveryN(2).WithKind(golem.SnapshotRuntimeImage),
})

var (
	ImageBump   = ImageAgent.Method[golem.Unit, int64]("bump", golem.Description("Increase the counter and return it"))
	ImageValue  = ImageAgent.Method[golem.Unit, int64]("value", golem.Description("Return the current counter"))
	ImageOrigin = ImageAgent.Method[golem.Unit, string]("origin", golem.Description("Return how the running state was built"))
)
