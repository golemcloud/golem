package golem

import (
	"errors"
	apiHost "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_host"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"reflect"
	"testing"
)

func TestActorManagementPreservesPagingAndResolution(t *testing.T) {
	failure := errors.New("page failed")
	host := &fakeHost{
		pages:   [][]apiHost.AgentMetadata{{{AgentId: types.AgentId{AgentId: "unchanged"}, Status: uint8(AgentStatusIdle)}}},
		pageErr: failure,
	}
	withFakeHost(t, host)
	var got []ActorMetadata
	var pageErr error
	for metadata, err := range GetActors(UUID{}, GetAgentsOptions{}) {
		if err != nil {
			pageErr = err
			break
		}
		got = append(got, metadata)
	}
	if len(got) != 1 || got[0].AgentID.AgentID != "unchanged" || pageErr != failure || !host.closed {
		t.Fatalf("paging changed: %v, %v, closed=%v", got, pageErr, host.closed)
	}
	oldID, oldOK := ResolveAgentID("component", "unchanged")
	newID, newOK := ResolveActorID("component", "unchanged")
	strictID, strictOK := ResolveActorIDStrict("component", "unchanged")
	if oldID != newID || newID != strictID || !oldOK || !newOK || !strictOK ||
		!reflect.DeepEqual(host.strict, []bool{false, false, true}) {
		t.Fatal("resolution changed identity or strictness")
	}
}

func TestActorFiltersPreserveHostRepresentation(t *testing.T) {
	old := AgentNameFilter(StringFilterEqual, "name").And(AgentStatusFilter(FilterEqual, AgentStatusIdle))
	newFilter := ActorNameFilter(StringFilterEqual, "name").And(ActorStatusFilter(FilterEqual, ActorStatusIdle))
	if !reflect.DeepEqual(old.toWit(), newFilter.toWit()) {
		t.Fatal("actor filter changed the host representation")
	}
}
