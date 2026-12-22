package golem

import (
	"errors"
	"reflect"
	"slices"
	"testing"

	apiHost "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_host"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

func TestActorManagementPreservesPagingAndForking(t *testing.T) {
	failure := errors.New("page failed")
	host := &fakeHost{
		pages:   [][]apiHost.AgentMetadata{{{AgentId: types.AgentId{Uuid: types.Uuid{LowBits: 1}}, Status: uint8(AgentStatusIdle)}}},
		pageErr: failure,
	}
	withFakeHost(t, host)
	var got []ActorMetadata
	var pageErr error
	for metadata, err := range GetActors("Counter", GetActorsOptions{}) {
		if err != nil {
			pageErr = err
			break
		}
		got = append(got, metadata)
	}
	if len(got) != 1 || got[0].AgentID != AgentIDFromUUID(UUID{15: 1}) || pageErr != failure ||
		!host.closed || host.typeName != "Counter" {
		t.Fatalf("paging changed: %v, %v, closed=%v, type=%q", got, pageErr, host.closed, host.typeName)
	}
	agentFork := MustForkAgent(AgentIDFromUUID(UUID{15: 1}), 9)
	actorFork := MustForkActor(AgentIDFromUUID(UUID{15: 1}), 9)
	if agentFork != actorFork || !slices.Equal(host.forkedOff, []uint64{9, 9}) {
		t.Fatalf("forking changed identity or cut-off: %v %v %v", agentFork, actorFork, host.forkedOff)
	}
}

func TestActorFiltersPreserveHostRepresentation(t *testing.T) {
	old := AgentKeyFilter(StringFilterEqual, "name").And(AgentStatusFilter(FilterEqual, AgentStatusIdle))
	newFilter := ActorKeyFilter(StringFilterEqual, "name").And(ActorStatusFilter(FilterEqual, ActorStatusIdle))
	if !reflect.DeepEqual(old.toWit(), newFilter.toWit()) {
		t.Fatal("actor filter changed the host representation")
	}
}
