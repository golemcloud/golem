package bridge

import "github.com/golemcloud/golem/sdks/go/core/schema"

type Actor = Agent
type ActorOption = AgentOption
type ActorID = AgentID
type ActorStream[T any] = AgentStream[T]
type ActorStreamWriter[T any] = AgentStreamWriter[T]

// NewActor is the actor spelling of [NewAgent].
func NewActor(typeName string, parameters schema.SchemaValue, opts ...ActorOption) (*Actor, error) {
	return NewAgent(typeName, parameters, opts...)
}

// NewActorStream is the actor spelling of [NewAgentStream].
func NewActorStream[T any]() (*ActorStreamWriter[T], ActorStream[T]) {
	return NewAgentStream[T]()
}
