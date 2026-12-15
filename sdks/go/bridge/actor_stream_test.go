//go:build go1.24

package bridge_test

import (
	"testing"

	"github.com/golemcloud/golem/sdks/go/bridge"
)

func TestActorStreamTypeIdentity(t *testing.T) {
	writer, stream := bridge.NewActorStream[string]()
	actorWriter := assignedTo[*bridge.ActorStreamWriter[string]](writer)
	actorStream := assignedTo[bridge.ActorStream[string]](stream)
	if assignedTo[*bridge.AgentStreamWriter[string]](actorWriter) != writer {
		t.Fatal("actor writer alias wrapped the agent writer")
	}
	if assignedTo[bridge.AgentStream[string]](actorStream) != stream {
		t.Fatal("actor stream alias wrapped the agent stream")
	}
}
