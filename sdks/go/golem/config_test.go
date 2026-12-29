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
	"fmt"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"reflect"
	"strings"
	"testing"

	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	secrets "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_secrets_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// Config/secret declaration and the pure read core are unit-tested here; the
// actual get-config-value/reveal host calls are wasm-only and covered by the
// integration layers (see the go-sdk-testing-strategy notes).

type cfgId struct{ Name string }
type cfgState struct{}

// demoDBConfig / demoAppConfig is a config struct with a nested struct and a
// secret field, exercising flattening at every position.
type demoDBConfig struct {
	Url      string
	Password Secret[string]
}
type demoAppConfig struct {
	Greeting string
	Db       demoDBConfig `golemConfig:"nested"`
}

// cfgConfiguredAgent registers the "Cfg" agent's definition (with config type Cfg
// attached — declaration flattens the config surface, what these tests exercise)
// and a trivial implementation so discover() sees a complete agent.
func cfgConfiguredAgent[Cfg any](d *definitions) *AgentDefinition[cfgId, Cfg] {
	def := defineAgentInto[cfgId, Cfg](d, Spec{Name: "Cfg"})
	impl := implementInto[cfgId, cfgState, Cfg](d, def, simpleNewState[cfgId, cfgState](func(cfgId) *cfgState { return &cfgState{} }), false)
	impl.Handle(def.Method[Unit, Unit]("ping"), func(*Context[cfgState], Unit) Unit { return Unit{} })
	return def
}

// TestConfigDeclarationsInMetadata — DefineConfiguredAgent flattens the agent's
// config struct into the agent-type metadata: local fields as local declarations,
// the secret field carrying a secret(inner) value type.
func TestConfigDeclarationsInMetadata(t *testing.T) {
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[demoAppConfig](d)

		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatalf("unexpected definition errors: %v", errs)
		}
		at := out[0]

		want := map[string]common.AgentConfigSource{
			"greeting":    common.AgentConfigSourceLocal,
			"db/url":      common.AgentConfigSourceLocal,
			"db/password": common.AgentConfigSourceSecret,
		}
		if len(at.Config) != len(want) {
			t.Fatalf("want %d config declarations, got %d: %+v", len(want), len(at.Config), at.Config)
		}
		for _, dcl := range at.Config {
			key := strings.Join(dcl.Path, "/")
			src, ok := want[key]
			if !ok {
				t.Errorf("unexpected config path %q", key)
				continue
			}
			if dcl.Source != src {
				t.Errorf("%s: source = %d, want %d", key, dcl.Source, src)
			}
			body := at.Schema.TypeNodes[dcl.ValueType].Body
			if src == common.AgentConfigSourceSecret && body.Tag() != types.SchemaTypeBodySecretType {
				t.Errorf("%s: value type tag = %d, want secret(%d)", key, body.Tag(), types.SchemaTypeBodySecretType)
			}
			if key == "greeting" && body.Tag() != types.SchemaTypeBodyStringType {
				t.Errorf("greeting: value type tag = %d, want string(%d)", body.Tag(), types.SchemaTypeBodyStringType)
			}
		}
	})
}

func TestConfigDefaultsInMetadata(t *testing.T) {
	type cfg struct {
		Unset    *string
		Null     *string `golemDefault:"null"`
		Greeting string  `golemDefault:"\"hello\""`
		Password Secret[string]
	}
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[cfg](d)
		want := map[string]witTypes.Option[string]{
			"unset":    witTypes.None[string](),
			"null":     witTypes.Some("null"),
			"greeting": witTypes.Some(`"hello"`),
			"password": witTypes.None[string](),
		}
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatalf("unexpected definition errors: %v", errs)
		}
		if len(out[0].Config) != len(want) {
			t.Fatalf("want %d config declarations, got %d", len(want), len(out[0].Config))
		}
		graph, err := witschema.GraphToCore(out[0].Schema)
		if err != nil {
			t.Fatal(err)
		}
		for _, decl := range out[0].Config {
			key := strings.Join(decl.Path, "/")
			expected, ok := want[key]
			if !ok || decl.DefaultValue.IsSome() != expected.IsSome() {
				t.Errorf("%s: default = %v, want %v", key, decl.DefaultValue, expected)
			}
			if expected.IsSome() && decl.DefaultValue.IsSome() {
				value, err := witschema.ValueToCore(decl.DefaultValue.Some())
				if err != nil {
					t.Fatal(err)
				}
				ref, err := graph.Ref(decl.ValueType)
				if err != nil {
					t.Fatal(err)
				}
				json, err := ref.UnpackJSONBytes(value)
				if err != nil {
					t.Fatal(err)
				}
				assertConfigJSON(t, json, []byte(expected.Some()))
			}
		}
	})
}

func TestConfigNonStructReported(t *testing.T) {
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[int](d)
		mustDefErr(t, d, "must be a struct")
	})
}

// TestMisuseDuplicateConfigPath — the same path must not be recorded twice on one
// agent. (Not reachable from a single config struct — field names are unique — so
// the defensive check in recordConfigOn is exercised directly.)
func TestMisuseDuplicateConfigPath(t *testing.T) {
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[NoConfig](d)
		e := d.agents["Cfg"]
		recordConfigOn(d, e, "Cfg", common.AgentConfigSourceLocal, []string{"k"}, reflect.TypeFor[string]())
		recordConfigOn(d, e, "Cfg", common.AgentConfigSourceLocal, []string{"k"}, reflect.TypeFor[string]())
		mustDefErr(t, d, "declared more than once")
	})
}

// TestConfigDecodeLocalValue — decodeConfigValue decodes a get-config-value result
// tree through the value type's codec — the pure half of a local read.
func TestConfigDecodeLocalValue(t *testing.T) {
	d := newDefinitions()
	tree := types.SchemaValueTree{
		ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue("hi")},
		Root:       0,
	}
	got, err := decodeConfigValue[string](d, []string{"greeting"}, tree)
	if err != nil {
		t.Fatalf("decode: %v", err)
	}
	if got != "hi" {
		t.Fatalf("decoded %q, want %q", got, "hi")
	}
}

// TestExtractSecretHandle — extractSecretHandle pulls the secret handle out of a
// get-config-value result, and rejects a tree that is not a secret value — the
// pure half of a secret read.
func TestExtractSecretHandle(t *testing.T) {
	// A real *Secret can only be built by the host (its constructor pulls in a
	// wasmimport), so use a nil handle: this still exercises the tag dispatch and
	// that the handle at the tree root is returned. The revealed round trip is a
	// host concern, covered by integration.
	var handle *types.Secret
	tree := types.SchemaValueTree{
		ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeSecretValue(handle)},
		Root:       0,
	}
	got, err := extractSecretHandle([]string{"api"}, tree)
	if err != nil {
		t.Fatalf("extract: %v", err)
	}
	if got != handle {
		t.Fatalf("extracted a different handle")
	}

	notSecret := types.SchemaValueTree{
		ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue("nope")},
		Root:       0,
	}
	if _, err := extractSecretHandle([]string{"api"}, notSecret); err == nil {
		t.Fatal("expected an error extracting a non-secret value")
	}
}

// TestMaterializeConfig — materializeConfig assembles the struct from per-leaf
// reads — the pure half of AgentConfig.Get, tested with a fake reader (the real
// reader hits the host).
func TestMaterializeConfig(t *testing.T) {
	got, err := materializeConfig[demoAppConfig](newDefinitions(), func(lf configLeaf) (reflect.Value, error) {
		switch strings.Join(lf.path, "/") {
		case "greeting":
			return reflect.ValueOf("hello"), nil
		case "db/url":
			return reflect.ValueOf("db://x"), nil
		case "db/password":
			// A config secret is a handle backed by a live-read closure, not a value.
			return reflect.ValueOf(Secret[string]{read: func() (string, error) { return "s3cr3t", nil }}), nil
		default:
			return reflect.Value{}, fmt.Errorf("unexpected leaf %v", lf.path)
		}
	})
	if err != nil {
		t.Fatalf("materialize: %v", err)
	}
	if got.Greeting != "hello" {
		t.Errorf("Greeting = %q", got.Greeting)
	}
	if got.Db.Url != "db://x" {
		t.Errorf("Db.Url = %q", got.Db.Url)
	}
	if pw, err := got.Db.Password.Get(); err != nil || pw != "s3cr3t" {
		t.Errorf("Db.Password.Get() = %q", pw)
	}
}

func TestConfigCacheHit(t *testing.T) {
	prev := active
	defer func() { active = prev }()

	active = nil
	if _, ok := cachedAgentConfig[demoAppConfig](); ok {
		t.Fatal("miss expected with no active instance")
	}
	active = &instance{}
	if _, ok := cachedAgentConfig[demoAppConfig](); ok {
		t.Fatal("miss expected before the first materialize")
	}

	active.config = demoAppConfig{Greeting: "cached", Db: demoDBConfig{Url: "db://x"}}
	got, ok := cachedAgentConfig[demoAppConfig]()
	if !ok || got.Greeting != "cached" || got.Db.Url != "db://x" {
		t.Fatalf("cached config = %+v, hit = %v", got, ok)
	}
	active = &instance{}
	if _, ok := cachedAgentConfig[demoAppConfig](); ok {
		t.Fatal("new instance must not inherit the previous config")
	}
}

// TestSecretGetIsLive — Secret.Get re-reads on every call (so a rotated secret is
// observed, not a cached snapshot), and a zero-value Secret panics with a clear
// message rather than a cryptic nil-closure dereference.
func TestSecretGetIsLive(t *testing.T) {
	n := 0
	s := Secret[string]{read: func() (string, error) { n++; return fmt.Sprintf("v%d", n), nil }}
	if a := s.MustGet(); a != "v1" {
		t.Fatalf("first Get = %q, want v1", a)
	}
	if b, err := s.Get(); err != nil || b != "v2" {
		t.Fatalf("second Get = %q, want v2 (Get must re-read, not cache)", b)
	}
	func() {
		defer func() {
			if recover() == nil {
				t.Fatal("zero-value Secret.Get should panic")
			}
		}()
		var zero Secret[string]
		_, _ = zero.Get()
	}()
}

// TestWithConfigEncodesLocalsSkipsSecrets — WithConfig encodes each local leaf of
// the config value as an override (validated against the target's declarations)
// and skips the platform-provisioned secret leaf.
func TestWithConfigEncodesLocalsSkipsSecrets(t *testing.T) {
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[demoAppConfig](d)
		noDefErrs(t, d)

		var o createOpts
		withConfig(demoAppConfig{
			Greeting: "hi",
			Db:       demoDBConfig{Url: "db://prod"},
		})(&o)

		got, err := buildAgentConfig(d, d.agents["Cfg"], o.configs)
		if err != nil {
			t.Fatalf("buildAgentConfig: %v", err)
		}
		// greeting + db/url; db/password (secret) is skipped.
		if len(got) != 2 {
			t.Fatalf("want 2 overrides, got %d: %+v", len(got), got)
		}
		byPath := map[string]types.TypedSchemaValue{}
		for _, tv := range got {
			byPath[strings.Join(tv.Path, "/")] = tv.Value
		}
		if _, ok := byPath["db/password"]; ok {
			t.Error("secret leaf should not be sent as an override")
		}
		val, err := decodeConfigValue[string](d, []string{"greeting"}, byPath["greeting"].Value)
		if err != nil {
			t.Fatalf("decode greeting override: %v", err)
		}
		if val != "hi" {
			t.Fatalf("greeting override = %q, want %q", val, "hi")
		}
	})
}

// TestWithConfigEntriesSendsOnlyTheGivenPaths — entries carry their own paths,
// whatever the field names; a client declared without its target's config
// leaves checking them to the target.
func TestWithConfigEntriesSendsOnlyTheGivenPaths(t *testing.T) {
	withDefs(t, func(d *definitions) {
		defineFullAgentClientInto[RemoteCounterID, NoConfig](d, "CounterAgent", AgentClientSpec{})
		var o createOpts
		WithConfigEntries(ConfigEntryOf([]string{"limits", "max-items"}, uint16(7)))(&o)
		got, err := buildAgentConfig(d, d.agents["CounterAgent"], o.configs)
		if err != nil {
			t.Fatalf("buildAgentConfig: %v", err)
		}
		if len(got) != 1 || strings.Join(got[0].Path, "/") != "limits/max-items" {
			t.Fatalf("overrides = %+v", got)
		}
		val, err := decodeConfigValue[uint16](d, got[0].Path, got[0].Value.Value)
		if err != nil || val != 7 {
			t.Fatalf("override decoded as %v, %v", val, err)
		}
	})
}

// TestWithConfigUndeclaredRejected — Overriding config against an agent that
// declares none is rejected client-side (no key matches). Encodes demoAppConfig
// overrides directly and validates them against a no-config agent's entry.
func TestWithConfigUndeclaredRejected(t *testing.T) {
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[NoConfig](d) // agent "Cfg" declares no config
		var o createOpts
		o.configs = append(o.configs, func(dd *definitions) ([]common.TypedAgentConfigValue, error) {
			return encodeConfigOverrides(dd, demoAppConfig{Greeting: "x"})
		})
		if _, err := buildAgentConfig(d, d.agents["Cfg"], o.configs); err == nil {
			t.Fatal("expected an error overriding an undeclared config key")
		}
	})
}

func TestSecretErrorToGo(t *testing.T) {
	cases := []struct {
		name string
		in   secrets.SecretError
		want string
	}{
		{"unavailable", secrets.MakeSecretErrorUnavailable("source down"), "unavailable"},
		{"internal", secrets.MakeSecretErrorInternal("boom"), "internal error"},
		{"hold", secrets.MakeSecretErrorEgressAuth(secrets.MakeEgressAuthErrorHoldDenied()), "hold-denied"},
		{"owner", secrets.MakeSecretErrorEgressAuth(secrets.MakeEgressAuthErrorUnsupportedOwner()), "unsupported-owner"},
	}
	for _, c := range cases {
		got := secretErrorToGo([]string{"api", "key"}, c.in).Error()
		if !strings.Contains(got, c.want) {
			t.Errorf("%s: %q does not contain %q", c.name, got, c.want)
		}
		if !strings.Contains(got, "api") {
			t.Errorf("%s: error should name the path: %q", c.name, got)
		}
	}
	received := secretErrorToGo(nil, secrets.MakeSecretErrorUnavailable("source down")).Error()
	if received != "golem/secret: unavailable: source down" {
		t.Errorf("a received secret has no path to name: %q", received)
	}
}

type SecretIn struct{ Key Secret[string] }

// TestASecretTravelsAsAHandle — a Secret field of a method's input is sent as a
// secret handle, never as plaintext, and one without a source is refused.
func TestASecretTravelsAsAHandle(t *testing.T) {
	h := &types.Secret{}
	held := h
	in := SecretIn{Key: Secret[string]{take: func() (*types.Secret, func(), error) {
		if held == nil {
			return nil, nil, ErrSecretMoved
		}
		moved := held
		held = nil
		return moved, func() { held = moved }, nil
	}}}
	func() {
		defer func() {
			if recover() == nil {
				t.Error("the same received secret was sent twice")
			}
		}()
		EncodeTypedValue(struct{ First, Second Secret[string] }{in.Key, in.Key})
	}()
	if held != h {
		t.Fatal("a failed encode consumed the secret")
	}
	c := defs.Compile(reflect.TypeFor[SecretIn]())
	tree := engine.EncodeWith(c, reflect.ValueOf(in))
	var found bool
	for _, n := range tree.ValueNodes {
		if n.Tag() == types.SchemaValueNodeSecretValue && n.SecretValue() == h {
			found = true
		}
	}
	if !found {
		t.Fatal("the secret was not sent as its handle")
	}
	out := reflect.New(reflect.TypeFor[SecretIn]()).Elem()
	d := engine.Decoder{Nodes: tree.ValueNodes}
	if err := c.Decode(&d, out, tree.Root); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if out.Interface().(SecretIn).Key.take == nil {
		t.Error("the received secret has no handle")
	}

	func() {
		defer func() {
			if r := recover(); r == nil {
				t.Error("a secret without a source was sent")
			}
		}()
		engine.EncodeWith(c, reflect.ValueOf(SecretIn{}))
	}()
}

type restrictedConfig struct {
	Retries uint32 `golem:"max=5"`
	Label   string
}

// TestConfigFieldsTakeRestrictionTags — a config field's golem tag restricts
// its declared value type, as it does a parameter's.
func TestConfigFieldsTakeRestrictionTags(t *testing.T) {
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[restrictedConfig](d)
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatalf("unexpected definition errors: %v", errs)
		}
		for _, dcl := range out[0].Config {
			if strings.Join(dcl.Path, "/") != "retries" {
				continue
			}
			rs := out[0].Schema.TypeNodes[dcl.ValueType].Body.U32Type()
			if rs.IsNone() || rs.Some().Max.Some().Unsigned() != 5 {
				t.Fatalf("retries is not bounded: %+v", rs)
			}
			return
		}
		t.Fatal("no retries declaration")
	})
}

// Reading the config through another agent's definition is refused.
func TestConfigThroughAnotherAgentsDefinitionIsRefused(t *testing.T) {
	running := &instance{def: &agentEntry{name: "Shop"}}
	if err := checkConfigDefinition(running, "Shop"); err != nil {
		t.Fatalf("own definition refused: %v", err)
	}
	err := checkConfigDefinition(running, "Billing")
	if err == nil || !strings.Contains(err.Error(), "ctx.Config(Billing) inside agent Shop") {
		t.Fatalf("another agent's definition gave %v", err)
	}
}
