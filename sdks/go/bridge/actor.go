package bridge

import "context"

type Actor = Agent
type ActorOption = AgentOption
type ActorID = AgentID

// ActorID is the actor spelling of [Agent.AgentID].
func (a *Agent) ActorID(ctx context.Context) (ActorID, error) {
	return a.AgentID(ctx)
}

// NewActorStream is the actor spelling of [NewAgentStream].
// It returns the original stream types so it is also available on Go 1.23.
func NewActorStream[T any]() (*AgentStreamWriter[T], AgentStream[T]) {
	return NewAgentStream[T]()
}
