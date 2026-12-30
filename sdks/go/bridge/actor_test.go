package bridge

import (
	"context"
	"reflect"
	"testing"
)

// assignedTo checks assignability without allowing an explicit type conversion.
func assignedTo[T any](value T) T { return value }

func TestActorAndAgentShareIdentityAndWire(t *testing.T) {
	r := newRecorder(t)
	option := assignedTo[ActorOption](WithConfiguration(r.configuration()))
	actor, err := Upsert("greeter", aliceParams, option)
	if err != nil {
		t.Fatal(err)
	}
	newActor := assignedTo[*Actor](actor)
	if assignedTo[*Agent](newActor) != actor {
		t.Fatal("actor alias wrapped the agent")
	}
	var actorID ActorID
	actorID, err = newActor.ActorID(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	agentID, err := actor.AgentID(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if actorID != agentID || actorID != testAgentIDValue(t) {
		t.Fatalf("identity changed: %v %v", actorID, agentID)
	}
	if len(r.paths) != 1 || r.paths[0] != greeterPath+"/agents/upsert" {
		t.Fatalf("aliases did not share the cached identity: %v", r.paths)
	}
}

func TestMixedActorStreams(t *testing.T) {
	writer, actorStream := NewActorStream[string]()
	oldWriter := assignedTo[*AgentStreamWriter[string]](writer)
	agentStream := assignedTo[AgentStream[string]](actorStream)
	if err := oldWriter.Write("value"); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	got, err := agentStream.Collect(context.Background())
	if err != nil || !reflect.DeepEqual(got, []string{"value"}) {
		t.Fatalf("stream values = %v, error = %v", got, err)
	}
}
