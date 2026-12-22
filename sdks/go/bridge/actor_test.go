package bridge_test

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/bridge"
	"github.com/golemcloud/golem/sdks/go/core/schema"
)

// assignedTo checks assignability without allowing an explicit type conversion.
func assignedTo[T any](value T) T { return value }

func TestActorAndAgentShareIdentityAndWire(t *testing.T) {
	var requests []string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			t.Error(err)
		}
		requests = append(requests, r.URL.Path+"\n"+string(body))
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"agentId":{"componentId":"component","agentId":"AgentUserName(\"name\")"}}`)
	}))
	defer server.Close()
	configuration := bridge.Configuration{Server: bridge.Custom(server.URL, "test-token"), AppName: "app", EnvName: "env"}
	option := assignedTo[bridge.ActorOption](bridge.WithConfiguration(configuration))
	parameters := schema.RecordValue{Fields: []schema.SchemaValue{schema.StringValue{Value: "name"}}}
	actor, err := bridge.NewActor("AgentUserName", parameters, option)
	if err != nil {
		t.Fatal(err)
	}
	agent, err := bridge.NewAgent("AgentUserName", parameters, option)
	if err != nil {
		t.Fatal(err)
	}
	old := assignedTo[*bridge.Agent](actor)
	newActor := assignedTo[*bridge.Actor](old)
	if newActor != actor {
		t.Fatal("actor alias wrapped the agent")
	}
	var actorID bridge.ActorID
	actorID, err = actor.Create(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	agentID, err := agent.Create(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if actorID != agentID || actorID.AgentID != `AgentUserName("name")` {
		t.Fatalf("identity changed: %#v %#v", actorID, agentID)
	}
	if len(requests) != 2 || requests[0] != requests[1] {
		t.Fatalf("actor request differs from agent request: %v", requests)
	}
	if cached, ok := newActor.ID(); !ok || cached != actorID {
		t.Fatal("aliases did not share cached identity")
	}
}

func TestMixedActorStreams(t *testing.T) {
	writer, actorStream := bridge.NewActorStream[string]()
	oldWriter := assignedTo[*bridge.AgentStreamWriter[string]](writer)
	agentStream := assignedTo[bridge.AgentStream[string]](actorStream)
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
