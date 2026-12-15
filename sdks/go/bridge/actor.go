package bridge

import "github.com/golemcloud/golem/sdks/go/core/schema"

type Actor = Agent
type ActorOption = AgentOption
type ActorID = AgentID

// NewActor is the actor spelling of [NewAgent].
func NewActor(typeName string, parameters schema.SchemaValue, opts ...ActorOption) (*Actor, error) {
	return NewAgent(typeName, parameters, opts...)
}

// NewActorStream is the actor spelling of [NewAgentStream].
// It returns the original stream types so it is also available on Go 1.23.
func NewActorStream[T any]() (*AgentStreamWriter[T], AgentStream[T]) {
	return NewAgentStream[T]()
}
