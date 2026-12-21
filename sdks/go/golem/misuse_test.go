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
	"strings"
	"testing"
	"time"
)

// withDefs runs fn against a fresh, fully isolated definition set. Because
// registration and discovery are both explicit over a *definitions, isolation is
// just a new instance — no global swapping, no guard, and safe to parallelize.
func withDefs(t *testing.T, fn func(d *definitions)) {
	t.Helper()
	fn(newDefinitions())
}

// mustDefErr asserts that discovering d surfaces at least one definition error
// mentioning want (registration- or derivation-phase).
func mustDefErr(t *testing.T, d *definitions, want string) {
	t.Helper()
	_, errs := d.discover()
	for _, e := range errs {
		if strings.Contains(e.Error(), want) {
			return
		}
	}
	t.Fatalf("expected a definition error mentioning %q; got %v", want, errs)
}

// noDefErrs asserts d discovers cleanly.
func noDefErrs(t *testing.T, d *definitions) {
	t.Helper()
	if _, errs := d.discover(); len(errs) != 0 {
		t.Fatalf("expected no definition errors, got %v", errs)
	}
}

// --- repeated / overwriting settings ---------------------------------------

func TestMisuseRepeatedDescription(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		m := def.Method[Unit, Unit]("m", Description("a"), Description("b"))
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(m, func(*Context[St], Unit) Unit { return Unit{} })
		mustDefErr(t, d, "Description set 2 times")
	})
}

func TestMisuseRepeatedEndpointAuth(t *testing.T) {
	e := agent("A", &Mount{Path: "/a/{id}"}, fields("id"),
		method("m", nil, POST("/x", EndpointAuth(true), EndpointAuth(false))))
	_, _, errs := buildHTTP(e)
	if !containsDefErr(errs, "EndpointAuth set 2 times") {
		t.Fatalf("errs = %v", errs)
	}
}

// --- distinct-identity requirements ----------------------------------------

func TestMisuseSharedIdType(t *testing.T) {
	type SharedID struct{ Name string }
	withDefs(t, func(d *definitions) {
		defineAgentInto[SharedID, NoConfig](d, Spec{Name: "A1"})
		defineAgentInto[SharedID, NoConfig](d, Spec{Name: "A2"})
		mustDefErr(t, d, "already used by agent")
	})
}

func TestMisuseDuplicateAgentName(t *testing.T) {
	type Id1 struct{ A string }
	type Id2 struct{ B string }
	withDefs(t, func(d *definitions) {
		defineAgentInto[Id1, NoConfig](d, Spec{Name: "Dup"})
		defineAgentInto[Id2, NoConfig](d, Spec{Name: "Dup"})
		mustDefErr(t, d, "already defined")
	})
}

func TestMisuseNonStructId(t *testing.T) {
	withDefs(t, func(d *definitions) {
		defineAgentInto[int, NoConfig](d, Spec{Name: "A"})
		mustDefErr(t, d, "must be a struct")
	})
}

func TestMisuseNilInit(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		implementInto[Id, St, NoConfig](d, def, nil, true)
		mustDefErr(t, d, "non-nil init")
	})
}

func TestMisuseNilHandler(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(def.Method[Unit, Unit]("m"), (func(*Context[St], Unit) Unit)(nil))
		mustDefErr(t, d, "non-nil handler")
	})
}

// --- method-level misuse ----------------------------------------------------

// TestMisuseNonStructMethodInput — a method's parameters are the fields of In,
// so a bare type such as a stream would silently publish no parameters.
func TestMisuseNonStructMethodInput(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(def.Method[AgentStream[string], int64]("count"), func(*Context[St], AgentStream[string]) int64 { return 0 })
		mustDefErr(t, d, "wrap it in a struct field")
	})
}

func TestMisuseEmptyMethodName(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(def.Method[Unit, Unit](""), func(*Context[St], Unit) Unit { return Unit{} })
		mustDefErr(t, d, "non-empty method name")
	})
}

func TestMisuseDuplicateMethod(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		m := def.Method[Unit, Unit]("m")
		h := func(*Context[St], Unit) Unit { return Unit{} }
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(m, h)
		impl.Handle(m, h)
		mustDefErr(t, d, "already implemented")
	})
}

// --- incomplete agents (discover guard) -------------------------------------

func TestMisuseUnimplementedOrMethodless(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		defineAgentInto[Id, NoConfig](d, Spec{Name: "A"}) // defined, never implemented
		mustDefErr(t, d, "never implemented")
	})
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "B"})
		implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false) // no Handle
		mustDefErr(t, d, "has no methods")
	})
}

// --- HTTP route collisions --------------------------------------------------

func TestMisuseDuplicateRoute(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	type In struct{ X string }
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A", HTTP: &Mount{Path: "/a/{name}"}})
		m1 := def.Method[In, Unit]("m1", HTTP(GET("/dup/{x}")))
		m2 := def.Method[In, Unit]("m2", HTTP(GET("/dup/{x}")))
		h := func(*Context[St], In) Unit { return Unit{} }
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(m1, h)
		impl.Handle(m2, h)
		mustDefErr(t, d, "collides")
	})
}

// --- variant case type ------------------------------------------------------

type dupTypeVar interface{ dtv() }
type dupTypeImpl struct{}

func (dupTypeImpl) dtv() {}

func TestMisuseDuplicateCaseType(t *testing.T) {
	withDefs(t, func(d *definitions) {
		defineVariantInto[dupTypeVar](d, Case[dupTypeImpl]("a"), Case[dupTypeImpl]("b"))
		mustDefErr(t, d, "case type")
	})
}

func TestMisuseRepeatedPromptHint(t *testing.T) {
	type Id struct{ Name string }
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		m := def.Method[Unit, Unit]("m", PromptHint("a"), PromptHint("b"))
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(m, func(*Context[St], Unit) Unit { return Unit{} })
		mustDefErr(t, d, "PromptHint set 2 times")
	})
}

// Two fields that map to one schema name (UserID and UserId both become userId)
// would publish a record with a duplicate field.
func TestMisuseFieldsWithOneSchemaName(t *testing.T) {
	type Id struct{ Name string }
	type In struct {
		UserID string
		UserId string //nolint:revive // the clash under test
	}
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A"})
		m := def.Method[In, Unit]("m")
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(m, func(*Context[St], In) Unit { return Unit{} })
		mustDefErr(t, d, `fields UserID and UserId have the same schema name "userId"`)
	})
}

// A snapshot interval of zero or less would wrap to an interval of about 584
// years on the wire.
func TestMisuseNonPositiveSnapshotInterval(t *testing.T) {
	type Id struct{ Name string }
	withDefs(t, func(d *definitions) {
		defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Snapshot: SnapshotPeriodic(-time.Second)})
		mustDefErr(t, d, "SnapshotPeriodic(-1s): the interval must be positive")
	})
}

// A snapshot kind needs an enabled policy, so a kind on SnapshotDisabled is a
// definition error.
func TestMisuseSnapshotKindWithoutSnapshotting(t *testing.T) {
	type Id struct{ Name string }
	withDefs(t, func(d *definitions) {
		defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Snapshot: SnapshotDisabled.WithKind(SnapshotRuntimeImage)})
		mustDefErr(t, d, "SnapshotDisabled.WithKind: a snapshot kind needs an enabled snapshot policy")
	})
}

// A snapshot kind outside the declared constants is a definition error.
func TestMisuseUnknownSnapshotKind(t *testing.T) {
	type Id struct{ Name string }
	withDefs(t, func(d *definitions) {
		defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Snapshot: SnapshotDefault.WithKind(SnapshotKind(99))})
		mustDefErr(t, d, "WithKind(99): unknown snapshot kind")
	})
}

// An ephemeral agent takes no snapshots, so a snapshot policy on one is a
// definition error.
func TestMisuseEphemeralWithSnapshotting(t *testing.T) {
	type Id struct{ Name string }
	for _, p := range []SnapshotPolicy{SnapshotDefault, SnapshotPeriodic(time.Second), SnapshotEveryN(5)} {
		withDefs(t, func(d *definitions) {
			defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Mode: Ephemeral, Snapshot: p})
			mustDefErr(t, d, "agent is ephemeral and declares snapshotting")
		})
	}
	type St struct{}
	withDefs(t, func(d *definitions) {
		def := defineAgentInto[Id, NoConfig](d, Spec{Name: "A", Mode: Ephemeral})
		m := def.Method[Unit, Unit]("m")
		impl := implementInto[Id, St, NoConfig](d, def, simpleNewState[Id, St](func(Id) *St { return &St{} }), false)
		impl.Handle(m, func(*Context[St], Unit) Unit { return Unit{} })
		noDefErrs(t, d)
	})
}
