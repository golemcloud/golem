//go:build go1.24

package bridge

// ActorStream is the actor spelling of AgentStream, available on Go 1.24 and later.
type ActorStream[T any] = AgentStream[T]

// ActorStreamWriter is the actor spelling of AgentStreamWriter, available on Go 1.24 and later.
type ActorStreamWriter[T any] = AgentStreamWriter[T]
