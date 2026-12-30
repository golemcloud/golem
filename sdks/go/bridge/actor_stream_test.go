//go:build go1.24

package bridge

import "testing"

func TestActorStreamTypeIdentity(t *testing.T) {
	writer, stream := NewActorStream[string]()
	actorWriter := assignedTo[*ActorStreamWriter[string]](writer)
	actorStream := assignedTo[ActorStream[string]](stream)
	if assignedTo[*AgentStreamWriter[string]](actorWriter) != writer {
		t.Fatal("actor writer alias wrapped the agent writer")
	}
	if assignedTo[AgentStream[string]](actorStream) != stream {
		t.Fatal("actor stream alias wrapped the agent stream")
	}
}
