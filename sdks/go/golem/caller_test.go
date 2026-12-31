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
	"encoding/json"
	"os"
	"reflect"
	"strings"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

type textFormVectors struct {
	RoundTrip []struct {
		Name    string `json:"name"`
		Issuer  string `json:"issuer"`
		Subject string `json:"subject"`
		Text    string `json:"text"`
	} `json:"roundTrip"`
	Reject []struct {
		Name string `json:"name"`
		Text string `json:"text"`
	} `json:"reject"`
}

func loadVectors(t *testing.T) textFormVectors {
	t.Helper()
	raw, err := os.ReadFile("../../../test-data/caller-identity/text-form-v1.json")
	if err != nil {
		t.Fatal(err)
	}
	var v textFormVectors
	if err := json.Unmarshal(raw, &v); err != nil {
		t.Fatal(err)
	}
	return v
}

func TestPrincipalRefTextFormMatchesTheSharedVectors(t *testing.T) {
	v := loadVectors(t)
	if len(v.RoundTrip) == 0 || len(v.Reject) == 0 {
		t.Fatal("no vectors")
	}
	for _, c := range v.RoundTrip {
		ref := PrincipalRef{Issuer: c.Issuer, Subject: c.Subject}
		if got := ref.String(); got != c.Text {
			t.Errorf("%s: printed %q, want %q", c.Name, got, c.Text)
		}
		parsed, err := ParsePrincipalRef(c.Text)
		if err != nil || parsed != ref {
			t.Errorf("%s: parsed %+v, %v", c.Name, parsed, err)
		}
	}
	for _, c := range v.Reject {
		if _, err := ParsePrincipalRef(c.Text); err == nil {
			t.Errorf("%s: %q parsed", c.Name, c.Text)
		}
	}
}

func TestPrincipalRefEqualsIsByteEquality(t *testing.T) {
	base := PrincipalRef{Issuer: "https://login.example/", Subject: "Subject-1"}
	if !base.Equals(PrincipalRef{Issuer: "https://login.example/", Subject: "Subject-1"}) {
		t.Error("equal references differ")
	}
	for _, other := range []PrincipalRef{
		{Issuer: "https://login.example", Subject: "Subject-1"},
		{Issuer: "https://login.example/", Subject: "subject-1"},
		{Issuer: "https://login.example/", Subject: "Subject-1 "},
	} {
		if base.Equals(other) {
			t.Errorf("%+v equals the base", other)
		}
	}
}

func pair(subject string) common.PrincipalRef {
	return common.PrincipalRef{Issuer: "https://login.example", Subject: subject}
}

func witUser(subject, claims string) common.Principal {
	return common.MakePrincipalUser(common.UserPrincipal{
		Pair: pair(subject), Claims: claims,
		AuthenticatedAt: types.Datetime{Seconds: 1_700_000_000, Nanoseconds: 5},
	})
}

func witAgent() common.Principal {
	return common.MakePrincipalAgent(common.AgentPrincipal{
		Pair:          pair("agent:2/3"),
		AgentId:       types.AgentId{Uuid: types.Uuid{LowBits: 3}},
		AgentType:     "Relay",
		EnvironmentId: types.EnvironmentId{},
	})
}

func TestCallerReadsBothRolesTokensAndPrintsWithoutClaims(t *testing.T) {
	c := callerFromWit(common.Caller{
		Original:  witUser("u-1", `{"role":"admin","note":"secret"}`),
		Immediate: witAgent(),
		Tokens: []common.TokenProvenance{
			{Id: types.Uuid{HighBits: 9, LowBits: 7}, Maker: witTypes.Some(pair("account:1"))},
			{Id: types.Uuid{HighBits: 10, LowBits: 7}, Maker: witTypes.None[common.PrincipalRef]()},
		},
	})
	if c.Original.Kind() != KindUser || c.Immediate.Kind() != KindAgent || len(c.Tokens) != 2 {
		t.Fatalf("caller %+v", c)
	}
	if m, ok := c.Tokens[0].Maker.Get(); !ok || m.Subject != "account:1" || c.Tokens[1].Maker.IsSome() {
		t.Errorf("token makers %+v", c.Tokens)
	}
	user := c.Original.(UserPrincipal)
	if user.Claims != `{"role":"admin","note":"secret"}` || user.AuthenticatedAt.Unix() != 1_700_000_000 {
		t.Errorf("user %+v", user)
	}
	text := c.Original.String()
	if text != `user ("https://login.example","u-1")` || strings.Contains(text, "secret") {
		t.Errorf("user prints as %q", text)
	}
	if got := c.Immediate.(AgentPrincipal); got.AgentType != "Relay" || got.AgentID != AgentIDFromUUID(UUID{15: 3}) {
		t.Errorf("agent %+v", got)
	}
	if AnonymousCaller().Original.String() != "anonymous" {
		t.Error("anonymous does not print as anonymous")
	}
}

func TestPrincipalEqualsIsIdentityAndAnonymousEqualsNothing(t *testing.T) {
	a := principalFromWit(witUser("u-1", "{}"))
	same := principalFromWit(witUser("u-1", `{"iat":2}`))
	other := principalFromWit(witUser("u-2", "{}"))
	nobody := principalFromWit(common.MakePrincipalAnonymous())
	if !a.Equals(same) || a.Equals(other) || !a.EqualsRef(PrincipalRef{Issuer: "https://login.example", Subject: "u-1"}) {
		t.Error("identity comparison is wrong")
	}
	if nobody.Equals(nobody) || nobody.Equals(a) || a.Equals(nobody) || nobody.EqualsRef(PrincipalRef{}) {
		t.Error("anonymous equals something")
	}
}

type liveIn struct{ Who Principal }
type liveCallerIn struct{ C Caller }
type liveTokenIn struct{ T []TokenProvenance }
type refIn struct {
	Who PrincipalRef
	All []PrincipalRef
}
type liveID struct{ Name string }
type liveState struct{}

func TestLiveValuesAreRefusedInEveryPosition(t *testing.T) {
	d := newDefinitions()
	for name, typ := range map[string]reflect.Type{
		"principal": reflect.TypeFor[Principal](), "caller": reflect.TypeFor[Caller](),
		"token provenance": reflect.TypeFor[TokenProvenance](), "concrete principal": reflect.TypeFor[UserPrincipal](),
	} {
		if msg := d.Compile(typ).Invalid; !strings.Contains(msg, "Principal and Caller cannot appear in a method, constructor or tool signature") {
			t.Errorf("%s: message %q", name, msg)
		}
	}
	// Reached through a field of a method's input, a list or a result.
	for name, in := range map[string]func(*definitions, *AgentDefinition[liveID, NoConfig]){
		"input field": func(d *definitions, def *AgentDefinition[liveID, NoConfig]) {
			implementInto[liveID, liveState, NoConfig](d, def, simpleNewState[liveID, liveState](func(liveID) *liveState { return &liveState{} }), false).
				Handle(def.Method[liveIn, Unit]("m"), func(*Context[liveState], liveIn) Unit { return Unit{} })
		},
		"input list": func(d *definitions, def *AgentDefinition[liveID, NoConfig]) {
			implementInto[liveID, liveState, NoConfig](d, def, simpleNewState[liveID, liveState](func(liveID) *liveState { return &liveState{} }), false).
				Handle(def.Method[liveTokenIn, Unit]("m"), func(*Context[liveState], liveTokenIn) Unit { return Unit{} })
		},
		"result": func(d *definitions, def *AgentDefinition[liveID, NoConfig]) {
			implementInto[liveID, liveState, NoConfig](d, def, simpleNewState[liveID, liveState](func(liveID) *liveState { return &liveState{} }), false).
				Handle(def.Method[Unit, liveCallerIn]("m"), func(*Context[liveState], Unit) liveCallerIn { return liveCallerIn{} })
		},
	} {
		t.Run(name, func(t *testing.T) {
			withDefs(t, func(d *definitions) {
				in(d, defineAgentInto[liveID, NoConfig](d, Spec{Name: "Live"}))
				mustDefErr(t, d, "Principal and Caller cannot appear in a method, constructor or tool signature")
			})
		})
	}
}

func TestPrincipalRefTravelsAsTheNamedRecord(t *testing.T) {
	d := newDefinitions()
	if got := d.TypeID(reflect.TypeFor[PrincipalRef]()); got != "principal-ref" {
		t.Errorf("type id %q", got)
	}
	if msg := d.Compile(reflect.TypeFor[refIn]()).Invalid; msg != "" {
		t.Errorf("a PrincipalRef is plain data, got %q", msg)
	}
}

func TestAContextReadsItsCallerLazily(t *testing.T) {
	reads := 0
	prev := currentCaller
	currentCaller = func() common.Caller {
		reads++
		return common.Caller{Original: witUser("u-1", "{}"), Immediate: witAgent()}
	}
	t.Cleanup(func() { currentCaller = prev })
	read, _ := lazyCaller(func() bool { return true })
	ctx := &Context[liveState]{InvocationContext: &InvocationContext{caller: read}}
	if reads != 0 {
		t.Fatal("the host was read before the caller was used")
	}
	if ctx.Caller().Original.Kind() != KindUser || ctx.Caller().Immediate.Kind() != KindAgent || reads != 1 {
		t.Errorf("reads %d", reads)
	}
	if (&Context[liveState]{}).Caller().Original.Kind() != KindAnonymous {
		t.Error("a context without an invocation is not anonymous")
	}
}

func TestAContextRefusesAFirstReadAfterItsCallEnded(t *testing.T) {
	var current = "A"
	prev := currentCaller
	currentCaller = func() common.Caller {
		return common.Caller{Original: witUser(current, "{}"), Immediate: witAgent()}
	}
	t.Cleanup(func() { currentCaller = prev })
	subject := func(c Caller) string {
		ref, _ := c.Original.Ref()
		return ref.Subject
	}

	// A context read during its call gives that call's caller.
	read, end := lazyCaller(func() bool { return true })
	if got := subject(read()); got != "A" {
		t.Errorf("read during the call = %q", got)
	}
	// A context read during its call keeps the first value, even after the call.
	current = "B"
	end(false)
	if got := subject(read()); got != "A" {
		t.Errorf("read after the call = %q, want the first value", got)
	}

	// A context first read after its call ended refuses.
	late, lateEnd := lazyCaller(func() bool { return true })
	lateEnd(false)
	defer func() {
		if r := recover(); r == nil || !strings.Contains(r.(string), "belongs to a call that has ended") {
			t.Errorf("a first read after the call ended did not refuse: %v", r)
		}
	}()
	late()
}

func TestACallThatReturnsAStreamKeepsItsCallerForTheProducer(t *testing.T) {
	var current = "A"
	reads := 0
	prev := currentCaller
	currentCaller = func() common.Caller {
		reads++
		return common.Caller{Original: witUser(current, "{}"), Immediate: witAgent()}
	}
	t.Cleanup(func() { currentCaller = prev })

	// The call returned a stream and its producer had not read the caller yet: the end of
	// the call reads it, while the host still holds it, and the producer gets that value.
	read, end := lazyCaller(func() bool { return true })
	end(true)
	current = "B"
	ref, _ := read().Original.Ref()
	if ref.Subject != "A" || reads != 1 {
		t.Errorf("producer read %q after %d host reads, want A after 1", ref.Subject, reads)
	}

	// A call that returned no stream reads nothing at its end.
	_, plainEnd := lazyCaller(func() bool { return true })
	plainEnd(false)
	if reads != 1 {
		t.Errorf("the end of a call without a stream read the host")
	}
}

func TestCallerFirstReadRequiresItsComponentTask(t *testing.T) {
	reads := 0
	prev := currentCaller
	currentCaller = func() common.Caller {
		reads++
		return common.Caller{Original: witUser("Alice", "{}"), Immediate: witAgent()}
	}
	t.Cleanup(func() { currentCaller = prev })
	ownerActive := false
	read, _ := lazyCaller(func() bool { return ownerActive })
	ctx := &InvocationContext{caller: read}
	func() {
		defer func() {
			if r := recover(); r != "caller read requires this InvocationContext's component task" {
				t.Errorf("foreign first read did not refuse: %v", r)
			}
		}()
		ctx.Caller()
	}()
	if reads != 0 {
		t.Fatal("a foreign task read the host caller")
	}
	ownerActive = true
	ref, _ := ctx.Caller().Original.Ref()
	if ref.Subject != "Alice" || reads != 1 {
		t.Fatalf("owner read %q after %d host reads", ref.Subject, reads)
	}
	ownerActive = false
	ref, _ = ctx.Caller().Original.Ref()
	if ref.Subject != "Alice" || reads != 1 {
		t.Fatalf("cached caller changed to %q after %d reads", ref.Subject, reads)
	}
}

func TestAResultHoldsAStreamOnlyWithAStreamNode(t *testing.T) {
	plain := []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue("x")}
	if engine.HoldsStream(plain) {
		t.Error("a tree without a stream node holds a stream")
	}
	withStream := append(plain, types.MakeSchemaValueNodeStreamValue(nil))
	if !engine.HoldsStream(withStream) {
		t.Error("a tree with a stream node does not hold a stream")
	}
}

func TestOrdinarySerializationRefusesLiveValues(t *testing.T) {
	c := callerFromWit(common.Caller{
		Original:  witUser("bob", `{"role":"reader"}`),
		Immediate: witAgent(),
		Tokens:    []common.TokenProvenance{{}},
	})
	live := []any{
		c, &c, c.Original, c.Immediate, c.Tokens[0], &c.Tokens[0],
		AccountPrincipal{}, ToolPrincipal{}, AnonymousPrincipal{},
		map[string]any{"nested": []any{c}},
	}
	for _, v := range live {
		out, err := json.Marshal(v)
		if err == nil {
			t.Errorf("json.Marshal(%T) = %s, want a refusal", v, out)
			continue
		}
		if !strings.Contains(err.Error(), "live value") || !strings.Contains(err.Error(), "ctx.Caller().Original.Ref()") {
			t.Errorf("json.Marshal(%T) error = %v", v, err)
		}
	}
}

func TestAPrincipalRefStillSerializes(t *testing.T) {
	ref := PrincipalRef{Issuer: "https://login.example", Subject: "bob"}
	out, err := json.Marshal(ref)
	if err != nil {
		t.Fatalf("json.Marshal(PrincipalRef) failed: %v", err)
	}
	var back PrincipalRef
	if err := json.Unmarshal(out, &back); err != nil || back != ref {
		t.Errorf("round trip of %s gave %+v, %v", out, back, err)
	}
}
