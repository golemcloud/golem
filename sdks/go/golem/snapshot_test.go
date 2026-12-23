// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package golem

import (
	"errors"
	"reflect"
	"strings"
	"testing"
	"time"

	loadExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_api_load_snapshot"
	saveExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_api_save_snapshot"
	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	host "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_host"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

// snapCustomState — A state that controls its own serialization — the only way to capture
// unexported fields.
type snapCustomState struct{ count int64 }

func (s *snapCustomState) Save() ([]byte, error) { return []byte{byte(s.count)}, nil }
func (s *snapCustomState) Load(b []byte) error   { s.count = int64(b[0]); return nil }

// restore splits a saved snapshot the way load-snapshot does and loads its
// state into dst.
func restore(t *testing.T, dst any, snap host.Snapshot) {
	t.Helper()
	state, err := splitSnapshot(snap)
	if err != nil {
		t.Fatalf("split: %v", err)
	}
	if err := loadState(dst, state); err != nil {
		t.Fatalf("load: %v", err)
	}
}

func TestSnapshotViaSnapshotter(t *testing.T) {
	src := &snapCustomState{count: 42}
	snap, err := saveState(src)
	if err != nil {
		t.Fatalf("save: %v", err)
	}
	if snap.MimeType != snapshotRawMIME {
		t.Errorf("MIME = %q, want %q", snap.MimeType, snapshotRawMIME)
	}
	dst := &snapCustomState{}
	restore(t, dst, snap)
	if dst.count != 42 {
		t.Errorf("round trip lost the count: got %d", dst.count)
	}
}

func TestSnapshotReflectiveDefaultCoversExportedFields(t *testing.T) {
	type State struct {
		Total  int64
		Region string
	}
	src := &State{Total: 7, Region: "eu"}
	snap, err := saveState(src)
	if err != nil {
		t.Fatalf("save: %v", err)
	}
	if snap.MimeType != snapshotJSONMIME {
		t.Errorf("MIME = %q, want %q", snap.MimeType, snapshotJSONMIME)
	}
	dst := &State{}
	restore(t, dst, snap)
	if *dst != *src {
		t.Errorf("round trip = %+v, want %+v", *dst, *src)
	}
}

func TestSnapshotReflectiveDefaultSavesPrincipalRefAsRecord(t *testing.T) {
	type State struct {
		Creator   PrincipalRef
		Approvers []PrincipalRef
	}
	creator := PrincipalRef{Issuer: "https://login.example/", Subject: "Subject-1"}
	approver := PrincipalRef{Issuer: "https://other.example/", Subject: "Subject-2"}
	snap, err := saveState(&State{Creator: creator, Approvers: []PrincipalRef{approver}})
	if err != nil {
		t.Fatalf("save: %v", err)
	}
	state, err := splitSnapshot(snap)
	if err != nil {
		t.Fatalf("split: %v", err)
	}
	want := `{"Creator":{"issuer":"https://login.example/","subject":"Subject-1"},` +
		`"Approvers":[{"issuer":"https://other.example/","subject":"Subject-2"}]}`
	if string(state.Payload) != want {
		t.Errorf("saved state = %s, want %s", state.Payload, want)
	}
	dst := &State{}
	restore(t, dst, snap)
	if !dst.Creator.Equals(creator) || len(dst.Approvers) != 1 || !dst.Approvers[0].Equals(approver) {
		t.Errorf("round trip = %+v", *dst)
	}
	for _, other := range []PrincipalRef{
		{Issuer: "https://login.example", Subject: "Subject-1"},
		{Issuer: "https://login.example/", Subject: "subject-1"},
	} {
		if dst.Creator.Equals(other) {
			t.Errorf("restored %v equals %v", dst.Creator, other)
		}
	}
}

// TestSnapshotReflectiveDefaultDropsUnexportedFields — The documented caveat: without a Snapshotter, unexported fields are invisible
// to reflection and are NOT captured.
func TestSnapshotReflectiveDefaultDropsUnexportedFields(t *testing.T) {
	src := &struct{ count int64 }{count: 99}
	snap, err := saveState(src)
	if err != nil {
		t.Fatalf("save: %v", err)
	}
	state, err := splitSnapshot(snap)
	if err != nil {
		t.Fatalf("split: %v", err)
	}
	if string(state.Payload) != "{}" {
		t.Errorf("expected empty JSON for all-unexported state, got %q", state.Payload)
	}
}

func TestSnapshotPolicyMapsToWit(t *testing.T) {
	cases := []struct {
		name    string
		policy  SnapshotPolicy
		enabled bool
		cfgTag  uint8
		amount  uint64
		// kind is the snapshot kind in the agent type; the state has no hooks, so an
		// undeclared kind is a runtime image.
		kind *common.SnapshotKind
	}{
		{"disabled", SnapshotDisabled, false, 0, 0, nil},
		{"default", SnapshotDefault, true, common.SnapshottingConfigDefault, 0, ptr(common.SnapshotKindRuntimeImage)},
		{"periodic", SnapshotPeriodic(2 * time.Second), true, common.SnapshottingConfigPeriodic, uint64(2 * time.Second), ptr(common.SnapshotKindRuntimeImage)},
		{"everyN", SnapshotEveryN(5), true, common.SnapshottingConfigEveryNInvocation, 5, ptr(common.SnapshotKindRuntimeImage)},
		{"periodic runtime image", SnapshotPeriodic(3 * time.Second).WithKind(SnapshotRuntimeImage), true, common.SnapshottingConfigPeriodic, uint64(3 * time.Second), ptr(common.SnapshotKindRuntimeImage)},
		{"everyN application", SnapshotEveryN(7).WithKind(SnapshotApplication), true, common.SnapshottingConfigEveryNInvocation, 7, ptr(common.SnapshotKindApplication)},
		{"everyN application without hooks", SnapshotEveryN(4).WithKind(SnapshotApplication), true, common.SnapshottingConfigEveryNInvocation, 4, ptr(common.SnapshotKindApplication)},
		{"default kind reset", SnapshotDefault.WithKind(SnapshotApplication).WithKind(SnapshotKindFromState), true, common.SnapshottingConfigDefault, 0, ptr(common.SnapshotKindRuntimeImage)},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			type Id struct{ Name string }
			type St struct{}
			withDefs(t, func(d *definitions) {
				def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Snapshot: c.policy})
				impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
				impl.Handle(def.Method[Unit, Unit]("m"), func(*Context[St], Unit) Unit { return Unit{} })
				types, errs := d.discover()
				if len(errs) != 0 {
					t.Fatalf("errs: %v", errs)
				}
				s := types[0].Snapshotting
				if !c.enabled {
					if s.Tag() != common.SnapshottingDisabled {
						t.Fatalf("want disabled, got tag %d", s.Tag())
					}
					return
				}
				if s.Tag() != common.SnapshottingEnabled {
					t.Fatalf("want enabled, got tag %d", s.Tag())
				}
				enabled := s.Enabled()
				switch {
				case c.kind == nil && enabled.Kind.IsSome():
					t.Errorf("kind = %v, want none", enabled.Kind.Some())
				case c.kind != nil && enabled.Kind.IsNone():
					t.Errorf("kind = none, want %v", *c.kind)
				case c.kind != nil && enabled.Kind.Some() != *c.kind:
					t.Errorf("kind = %v, want %v", enabled.Kind.Some(), *c.kind)
				}
				cfg := enabled.Trigger
				if cfg.Tag() != c.cfgTag {
					t.Fatalf("config tag = %d, want %d", cfg.Tag(), c.cfgTag)
				}
				switch c.cfgTag {
				case common.SnapshottingConfigPeriodic:
					if cfg.Periodic() != c.amount {
						t.Errorf("periodic = %d, want %d", cfg.Periodic(), c.amount)
					}
				case common.SnapshottingConfigEveryNInvocation:
					if uint64(cfg.EveryNInvocation()) != c.amount {
						t.Errorf("everyN = %d, want %d", cfg.EveryNInvocation(), c.amount)
					}
				}
			})
		})
	}
}

// TestUndeclaredSnapshotKindFollowsTheStateHooks — without a declared kind, a
// state with snapshot hooks takes application snapshots; a declared kind wins.
func TestUndeclaredSnapshotKindFollowsTheStateHooks(t *testing.T) {
	type Id struct{ Name string }
	kindOf := func(t *testing.T, policy SnapshotPolicy, define func(*definitions, *AgentDefinition[Id, NoConfig])) common.SnapshotKind {
		var kind common.SnapshotKind
		withDefs(t, func(d *definitions) {
			def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Snapshot: policy})
			define(d, def)
			types, errs := d.discover()
			if len(errs) != 0 {
				t.Fatalf("errs: %v", errs)
			}
			kind = types[0].Snapshotting.Enabled().Kind.Some()
		})
		return kind
	}
	snapshotter := func(d *definitions, def *AgentDefinition[Id, NoConfig]) {
		impl := implementInto[Id, snapCustomState, NoConfig](d, def, simpleNewState[Id, snapCustomState](func(Id) *snapCustomState { return &snapCustomState{} }), false)
		impl.Handle(def.Method[Unit, Unit]("m"), func(*Context[snapCustomState], Unit) Unit { return Unit{} })
	}
	multipart := func(d *definitions, def *AgentDefinition[Id, NoConfig]) {
		impl := implementInto[Id, multipartIndex, NoConfig](d, def, simpleNewState[Id, multipartIndex](func(Id) *multipartIndex { return &multipartIndex{} }), false)
		impl.Handle(def.Method[Unit, Unit]("m"), func(*Context[multipartIndex], Unit) Unit { return Unit{} })
	}
	if got := kindOf(t, SnapshotEveryN(2), snapshotter); got != common.SnapshotKindApplication {
		t.Errorf("Snapshotter state: kind = %v, want application", got)
	}
	if got := kindOf(t, SnapshotDefault, multipart); got != common.SnapshotKindApplication {
		t.Errorf("MultipartSnapshotter state: kind = %v, want application", got)
	}
	if got := kindOf(t, SnapshotEveryN(2).WithKind(SnapshotRuntimeImage), snapshotter); got != common.SnapshotKindRuntimeImage {
		t.Errorf("declared runtime image with a Snapshotter state: kind = %v, want runtime image", got)
	}
}

// TestLoadWithoutReadableAgentTypeNamesTheCardGrant — a snapshot load on an
// instance that cannot read GOLEM_AGENT_TYPE fails with an error that names the
// card grant the agent needs.
// The kind chooses only what periodic snapshots hold. A runtime image agent
// type, declared or resolved from a state without hooks, still saves for a
// manual snapshot-based update: the JSON of its exported fields, or its
// Snapshotter bytes, which load back into a fresh state.
func TestRuntimeImageAgentStillSavesForManualUpdates(t *testing.T) {
	type plain struct{ Count int }
	prevActive := active
	t.Cleanup(func() { active = prevActive })
	for name, inst := range map[string]*instance{
		"declared runtime image, JSON": {
			def:   &agentEntry{name: "Image", snapshot: SnapshotDefault.WithKind(SnapshotRuntimeImage)},
			state: &plain{Count: 7},
		},
		"undeclared kind, JSON": {
			def:   &agentEntry{name: "FromState", snapshot: SnapshotDefault},
			state: &plain{Count: 7},
		},
		"declared runtime image, Snapshotter": {
			def:   &agentEntry{name: "Hooks", snapshot: SnapshotDefault.WithKind(SnapshotRuntimeImage)},
			state: &snapCustomState{count: 5},
		},
	} {
		if kind := inst.def.snapshotPolicy().kind; kind != SnapshotRuntimeImage {
			t.Fatalf("%s: kind = %v, want runtime image", name, kind)
		}
		active = inst
		saved := saveExports.Exports.Save()
		if saved.IsErr() {
			t.Fatalf("%s: save declined: %s", name, saved.Err())
		}
		parts, err := splitSnapshot(saved.Ok())
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		switch want := inst.state.(type) {
		case *plain:
			restored := &plain{}
			if err := loadState(restored, parts); err != nil || *restored != *want {
				t.Fatalf("%s: restored %+v (%v), want %+v", name, *restored, err, *want)
			}
		case *snapCustomState:
			// The count is private, so only the Snapshotter hooks carry it.
			restored := &snapCustomState{}
			if err := loadState(restored, parts); err != nil || restored.count != want.count {
				t.Fatalf("%s: restored count %d (%v), want %d", name, restored.count, err, want.count)
			}
		default:
			t.Fatalf("%s: unexpected state %T", name, want)
		}
	}
}

func TestLoadWithoutReadableAgentTypeNamesTheCardGrant(t *testing.T) {
	prevEnv, prevActive := selfEnv, active
	selfEnv = func(string) string { return "" }
	active = nil
	t.Cleanup(func() { selfEnv, active = prevEnv, prevActive })

	res := loadExports.Load(host.Snapshot{MimeType: "application/json"}, params())
	want := "GOLEM_AGENT_TYPE is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE"
	if !res.IsErr() || res.Err() != want {
		t.Fatalf("load = %+v, want the error %q", res, want)
	}
}

type restoreID struct{ Name string }

type rState struct {
	Count    int64
	greeting string // runtime-only: rebuilt by the restore hook
}

// TestRestoreSkipsTheConstructor — a restore loads into a zero state and runs
// the OnRestore hook; the constructor, whose effects are already in the
// history the snapshot replaces, does not run.
func TestRestoreSkipsTheConstructor(t *testing.T) {
	prev := selfEnv
	selfEnv = func(string) string { return "00000007-0000-8000-8000-000000000004" }
	t.Cleanup(func() { selfEnv = prev })
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[restoreID, NoConfig](d, Spec{Name: "R"})
		constructed := 0
		impl := implementInto[restoreID, rState, NoConfig](d, def, simpleNewState[restoreID, rState](func(restoreID) *rState {
			constructed++
			return &rState{Count: 100}
		}), false)
		impl.OnRestore(func(ic *InitContext[restoreID, rState, NoConfig], s *rState) error {
			s.greeting = "hello " + ic.ID().Name + " from " + ic.AgentID().String()
			return nil
		})
		impl.Handle(def.Method[Unit, int64]("count"), func(ctx *Context[rState], _ Unit) int64 { return ctx.State.Count })
		noDefErrs(t, d)

		snap, err := saveState(&rState{Count: 7, greeting: "lost"})
		if err != nil {
			t.Fatal(err)
		}
		state, err := splitSnapshot(snap)
		if err != nil {
			t.Fatal(err)
		}
		e := d.agents["R"]
		idVal := reflect.ValueOf(restoreID{Name: "ada"})
		got, err := restoreState(e, idVal, nil, state)
		if err != nil {
			t.Fatal(err)
		}
		s := got.(*rState)
		if constructed != 0 {
			t.Errorf("the constructor ran %d times on restore", constructed)
		}
		if s.Count != 7 || s.greeting != "hello ada from 00000007-0000-8000-8000-000000000004" {
			t.Errorf("restored state = %+v", *s)
		}
	})
}

// TestLoadSnapshotRestoresWithTheHostsConstructorParameters — the load-snapshot
// export decodes the constructor parameters the host passes, as initialize
// does, and the restore hook reads them through InitContext.ID; the snapshot
// itself does not carry them.
func TestLoadSnapshotRestoresWithTheHostsConstructorParameters(t *testing.T) {
	prevEnv, prevDefs, prevActive := selfEnv, defs, active
	t.Cleanup(func() { selfEnv, defs, active = prevEnv, prevDefs, prevActive })
	selfEnv = func(name string) string {
		switch name {
		case agentTypeEnvVar:
			return "R"
		case agentIDEnvVar:
			return "00000007-0000-8000-8000-000000000004"
		}
		return ""
	}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[restoreID, NoConfig](d, Spec{Name: "R"})
		constructed := 0
		impl := implementInto[restoreID, rState, NoConfig](d, def, simpleNewState[restoreID, rState](func(restoreID) *rState {
			constructed++
			return &rState{}
		}), false)
		impl.OnRestore(func(ic *InitContext[restoreID, rState, NoConfig], s *rState) error {
			s.greeting = "hello " + ic.ID().Name
			return nil
		})
		impl.Handle(def.Method[Unit, int64]("count"), func(ctx *Context[rState], _ Unit) int64 { return ctx.State.Count })
		noDefErrs(t, d)
		defs, active = d, nil

		snap, err := saveState(&rState{Count: 7, greeting: "hello ada"})
		if err != nil {
			t.Fatal(err)
		}
		res := loadExports.Load(snap, params(types.MakeSchemaValueNodeStringValue("grace")))
		if res.IsErr() {
			t.Fatalf("load: %s", res.Err())
		}
		if constructed != 0 {
			t.Errorf("the constructor ran %d times on load", constructed)
		}
		s := active.state.(*rState)
		if s.Count != 7 || s.greeting != "hello grace" {
			t.Errorf("restored state = %+v", *s)
		}
		active = nil
		if res := loadExports.Load(snap, params(types.MakeSchemaValueNodeS32Value(3))); res.IsOk() {
			t.Error("load accepted constructor parameters that do not match the agent's constructor")
		}
		if active != nil {
			t.Error("a failed load left an active instance")
		}
	})
}

// TestRestoreHookErrorFailsTheRestore — an OnRestore error is the restore's.
func TestRestoreHookErrorFailsTheRestore(t *testing.T) {
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[restoreID, NoConfig](d, Spec{Name: "R"})
		impl := implementInto[restoreID, rState, NoConfig](d, def, simpleNewState[restoreID, rState](func(restoreID) *rState {
			return &rState{}
		}), false)
		impl.OnRestore(func(*InitContext[restoreID, rState, NoConfig], *rState) error {
			return errors.New("dependency gone")
		})
		snap, _ := saveState(&rState{})
		state, _ := splitSnapshot(snap)
		_, err := restoreState(d.agents["R"], reflect.ValueOf(restoreID{}), nil, state)
		if err == nil || !strings.Contains(err.Error(), "dependency gone") {
			t.Fatalf("err = %v", err)
		}
	})
}

func TestOnRestoreTwiceIsADefinitionError(t *testing.T) {
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[restoreID, NoConfig](d, Spec{Name: "R"})
		impl := implementInto[restoreID, rState, NoConfig](d, def, simpleNewState[restoreID, rState](func(restoreID) *rState {
			return &rState{}
		}), false)
		hook := func(*InitContext[restoreID, rState, NoConfig], *rState) error { return nil }
		impl.OnRestore(hook)
		impl.OnRestore(hook)
		mustDefErr(t, d, "OnRestore already registered")
	})
}

func TestSnapshotEnvelopeHasNoPrincipalAndEveryLegacyVersionStillLoads(t *testing.T) {
	type State struct{ Total int64 }
	snap, err := saveState(&State{Total: 7})
	if err != nil {
		t.Fatal(err)
	}
	if string(snap.Payload) != `{"version":2,"state":{"Total":7}}` {
		t.Errorf("JSON envelope %s", snap.Payload)
	}
	raw, err := saveState(&snapCustomState{count: 3})
	if err != nil {
		t.Fatal(err)
	}
	if raw.Payload[0] != 3 || len(raw.Payload) != 2 {
		t.Errorf("raw envelope %v", raw.Payload)
	}

	legacyJSON := host.Snapshot{Payload: []byte(`{"version":1,"principal":{"oidc":{"sub":"s","issuer":"i","claims":"{}"}},"state":{"Total":9}}`), MimeType: snapshotJSONMIME}
	state, err := splitSnapshot(legacyJSON)
	if err != nil || string(state.Payload) != `{"Total":9}` {
		t.Errorf("1.6 JSON: %v %s", err, state.Payload)
	}
	legacyRaw := host.Snapshot{Payload: append([]byte{2, 0, 0, 0, 2}, append([]byte("{}"), 5)...), MimeType: snapshotRawMIME}
	state, err = splitSnapshot(legacyRaw)
	if err != nil || len(state.Payload) != 1 || state.Payload[0] != 5 {
		t.Errorf("1.6 raw v2: %v %v", err, state.Payload)
	}
	// Binary version 1 (state only) was never written by this SDK.
	if _, err := splitSnapshot(host.Snapshot{Payload: []byte{1, 5}, MimeType: snapshotRawMIME}); err == nil {
		t.Error("binary v1 was accepted")
	}
	// A malformed 1.6 principal still fails the load.
	bad := host.Snapshot{Payload: []byte(`{"version":1,"principal":[1],"state":null}`), MimeType: snapshotJSONMIME}
	if _, err := splitSnapshot(bad); err == nil {
		t.Error("a malformed 1.6 principal was accepted")
	}
}

func ptr[T any](v T) *T { return &v }
