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
	"fmt"
	"os"
	"reflect"
	"strings"
	"testing"

	core "github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
)

type staticSettings struct {
	Label string
	Count uint32
}

type staticChoice interface{ staticChoice() }
type staticText struct{ Value string }
type staticOther struct{ Value string }

func (staticText) staticChoice()  {}
func (staticOther) staticChoice() {}

type staticNode struct {
	DisplayName string
	Next        *staticNode
}

type staticReference struct {
	Settings staticSettings                 `golemDefault:"{\"label\":\"code-default\",\"count\":31}"`
	Choice   staticChoice                   `golemDefault:"\"selected:value\""`
	Slots    Tuple3[*int32, *int32, string] `golemDefault:"[null,7,\"retained\"]"`
	Omitted  *string
}

// Consume the hand-authored corpus, not an expectation generated from Go's
// codecs. Host layer resolution is tested by the host; here its resolved values
// cross the canonical/WIT/native boundary that the guest reads.
func TestStaticConfigCorpus(t *testing.T) {
	raw, err := os.ReadFile("../../../test-data/config-conformance/v1.json")
	if err != nil {
		t.Fatal(err)
	}
	var corpus struct {
		Schemas map[string]struct {
			Declarations []struct {
				Path         []string
				DefaultValue *string `json:"default_value"`
			}
		}
		StaticCases []struct {
			ID       string
			Schema   string
			Expected map[string]json.RawMessage
			Error    string
		}
	}
	if err := json.Unmarshal(raw, &corpus); err != nil {
		t.Fatal(err)
	}
	withDefs(t, func(d *definitions) {
		defineUnionInto[staticChoice](d,
			WrappedBranch[staticText]("Text", ByPrefix("selected:")),
			WrappedBranch[staticOther]("Other", ByPrefix("other:")),
		)
		cfgConfiguredAgent[staticReference](d)
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatal(errs)
		}
		at := out[0]
		graph, err := witschema.GraphToCore(at.Schema)
		if err != nil {
			t.Fatal(err)
		}
		want := corpus.Schemas["reference"].Declarations
		if len(at.Config) != len(want) {
			t.Fatalf("declarations = %d, want %d", len(at.Config), len(want))
		}
		for i, decl := range at.Config {
			if !reflect.DeepEqual(decl.Path, want[i].Path) {
				t.Fatalf("path = %v, want %v", decl.Path, want[i].Path)
			}
			if decl.DefaultValue.IsSome() != (want[i].DefaultValue != nil) {
				t.Fatalf("%v: default presence differs", decl.Path)
			}
			if want[i].DefaultValue != nil {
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
				assertConfigJSON(t, json, []byte(*want[i].DefaultValue))
			}
		}
		for _, tc := range corpus.StaticCases {
			if tc.Schema != "reference" || tc.Error != "" {
				continue
			}
			t.Run(tc.ID, func(t *testing.T) {
				got, err := materializeConfig[staticReference](d, func(lf configLeaf) (reflect.Value, error) {
					for _, decl := range at.Config {
						if !pathsEqual(decl.Path, lf.path) {
							continue
						}
						ref, err := graph.Ref(decl.ValueType)
						if err != nil {
							return reflect.Value{}, err
						}
						v, err := ref.PackJSONBytes(tc.Expected[lf.path[0]])
						if err != nil {
							return reflect.Value{}, err
						}
						tree, err := witschema.ValueToWit(v)
						if err != nil {
							return reflect.Value{}, err
						}
						dst := reflect.New(lf.typ).Elem()
						dec := engine.Decoder{Nodes: tree.ValueNodes}
						err = d.Compile(lf.typ).Decode(&dec, dst, tree.Root)
						return dst, err
					}
					return reflect.Value{}, fmt.Errorf("missing declaration %v", lf.path)
				})
				if err != nil {
					t.Fatal(err)
				}
				// Assert native union identity and optional positions independently
				// before re-encoding through the ordinary creation-override path.
				if tc.ID == "static/positional-absence-and-branch" {
					if got.Choice != (staticOther{"other:changed"}) || got.Slots.A == nil || *got.Slots.A != 11 || got.Slots.B != nil || got.Slots.C != "third" {
						t.Fatalf("branch or tuple positions lost: choice %T %+v, slots %+v", got.Choice, got.Choice, got.Slots)
					}
				} else if got.Choice != (staticText{"selected:value"}) || got.Slots.A != nil || got.Slots.B == nil || *got.Slots.B != 7 || got.Slots.C != "retained" {
					t.Fatalf("default branch or tuple positions lost: %+v", got)
				}
				entries, err := encodeConfigOverrides(d, got)
				if err != nil {
					t.Fatal(err)
				}
				for i, entry := range entries {
					ref, _ := graph.Ref(at.Config[i].ValueType)
					value, err := witschema.ValueToCore(entry.Value.Value)
					if err != nil {
						t.Fatal(err)
					}
					encoded, err := ref.UnpackJSONBytes(value)
					if err != nil {
						t.Fatal(err)
					}
					assertConfigJSON(t, encoded, tc.Expected[entry.Path[0]])
				}
			})
		}
	})
}

func assertConfigJSON(t *testing.T, actual, expected []byte) {
	t.Helper()
	var a, b any
	if err := json.Unmarshal(actual, &a); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(expected, &b); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(a, b) {
		t.Fatalf("JSON = %s, want %s", actual, expected)
	}
}

func TestStaticConfigRecursiveDefault(t *testing.T) {
	type config struct {
		Tree     staticNode `golemDefault:"{\"displayName\":\"outer\",\"next\":{\"displayName\":\"inner\",\"next\":null}}"`
		APIKey   string     `golemDefault:"\"public-label\""`
		MaxChars uint32     `golemDefault:"19"`
	}
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[config](d)
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatal(errs)
		}
		at := out[0]
		if len(at.Config) != 3 || !reflect.DeepEqual(at.Config[0].Path, []string{"tree"}) ||
			!reflect.DeepEqual(at.Config[1].Path, []string{"apiKey"}) || !reflect.DeepEqual(at.Config[2].Path, []string{"maxChars"}) {
			t.Fatalf("records or canonical names changed: %+v", at.Config)
		}
		tree := at.Config[0].DefaultValue.Some()
		got, err := decodeConfigValue[staticNode](d, []string{"tree"}, tree)
		if err != nil {
			t.Fatal(err)
		}
		want := staticNode{"outer", &staticNode{"inner", nil}}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("recursive value = %+v, want %+v", got, want)
		}
	})
}

func TestStaticConfigDoesNotFallbackAtRead(t *testing.T) {
	type config struct {
		Enabled  bool     `golemDefault:"true"`
		Names    []string `golemDefault:"[\"from-code\"]"`
		Label    string   `golemDefault:"\"from-code\""`
		Optional *string  `golemDefault:"\"from-code\""`
	}
	got, err := materializeConfig[config](newDefinitions(), func(lf configLeaf) (reflect.Value, error) {
		return reflect.Zero(lf.typ), nil
	})
	if err != nil || got.Enabled || len(got.Names) != 0 || got.Label != "" || got.Optional != nil {
		t.Fatalf("host's explicit empty values were replaced: %+v, %v", got, err)
	}
	_, err = materializeConfig[config](newDefinitions(), func(lf configLeaf) (reflect.Value, error) {
		return reflect.Value{}, fmt.Errorf("host rejected supplied value")
	})
	if err == nil || !strings.Contains(err.Error(), "host rejected supplied value") {
		t.Fatalf("host error replaced by code default: %v", err)
	}
}

func TestStaticConfigRejectsInvalidDeclarations(t *testing.T) {
	check := func(t *testing.T, register func(*definitions), want string) {
		t.Helper()
		withDefs(t, func(d *definitions) {
			register(d)
			_, errs := d.discover()
			if !strings.Contains(fmt.Sprint(errs), want) {
				t.Fatalf("errors = %v, want %q", errs, want)
			}
		})
	}
	t.Run("wrong type", func(t *testing.T) {
		check(t, func(d *definitions) {
			cfgConfiguredAgent[struct {
				Count uint32 `golemDefault:"\"not-a-number\""`
			}](d)
		}, "invalid code default")
	})
	t.Run("restriction", func(t *testing.T) {
		check(t, func(d *definitions) {
			cfgConfiguredAgent[struct {
				Count uint32 `golem:"max=10" golemDefault:"11"`
			}](d)
		}, "invalid code default")
	})
	t.Run("secret default", func(t *testing.T) {
		check(t, func(d *definitions) {
			cfgConfiguredAgent[struct {
				Token Secret[string] `golemDefault:"\"secret\""`
			}](d)
		}, "cannot declare code defaults")
	})
	t.Run("nested secret", func(t *testing.T) {
		check(t, func(d *definitions) {
			cfgConfiguredAgent[struct{ Payload *[]Secret[string] }](d)
		}, "static data cannot contain Secret")
	})
	t.Run("nested flags", func(t *testing.T) {
		type flags struct{ Enabled bool }
		check(t, func(d *definitions) {
			defineFlagsInto[flags](d)
			cfgConfiguredAgent[struct {
				Settings flags `golemConfig:"nested"`
			}](d)
		}, "nested config must have a record schema")
	})
	t.Run("empty nested record", func(t *testing.T) {
		check(t, func(d *definitions) {
			cfgConfiguredAgent[struct {
				Settings struct{} `golemConfig:"nested"`
			}](d)
		}, "nested config must declare at least one field")
	})
	t.Run("hidden declarations", func(t *testing.T) {
		type inner struct {
			Limit uint32 `golemDefault:"7"`
		}
		type grouped struct {
			Inner inner `golemConfig:"nested"`
		}
		for _, register := range []func(*definitions){
			func(d *definitions) { cfgConfiguredAgent[struct{ Data inner }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data *inner }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data []inner }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data map[string]inner }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data Option[inner] }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data Result[string, inner] }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data Tuple2[string, inner] }](d) },
			func(d *definitions) { cfgConfiguredAgent[struct{ Data grouped }](d) },
		} {
			check(t, register, "use a whole-record default or golemConfig:\"nested\"")
		}
	})
	t.Run("hidden interface declarations", func(t *testing.T) {
		for _, agentFirst := range []bool{false, true} {
			for _, variant := range []bool{false, true} {
				t.Run(fmt.Sprintf("agent-first=%t/variant=%t", agentFirst, variant), func(t *testing.T) {
					check(t, func(d *definitions) {
						agent := func() {
							if variant {
								cfgConfiguredAgent[struct{ Data configExampleCase }](d)
							} else {
								cfgConfiguredAgent[struct{ Data configExampleUnion }](d)
							}
						}
						if agentFirst {
							agent()
						}
						if variant {
							defineVariantInto[configExampleCase](d, Case[configTaggedPayload]("tagged"))
						} else {
							defineUnionInto[configExampleUnion](d, Branch[configTaggedPayload]("tagged", ByFieldPresent("limit")))
						}
						if !agentFirst {
							agent()
						}
					}, "use a whole-record default or golemConfig:\"nested\"")
				})
			}
		}
	})
	t.Run("valid declarations", func(t *testing.T) {
		withDefs(t, func(d *definitions) {
			cfgConfiguredAgent[NoConfig](d)
			noDefErrs(t, d)
		})
		withDefs(t, func(d *definitions) {
			cfgConfiguredAgent[struct {
				Data struct {
					Limit uint32 `golem:"max=9"`
				} `golemDefault:"{\"limit\":7}"`
			}](d)
			_, errs := d.discover()
			if len(errs) != 0 {
				t.Fatal(errs)
			}
		})
	})
}

type configSpelling uint8

type configSpellingRecord struct {
	XML2HTTP string
	UserIDs  string
	Mode     configSpelling
}

func TestStaticConfigCanonicalNames(t *testing.T) {
	type group struct {
		UserIDs configSpellingRecord `golemDefault:"{\"xml2http\":\"XML2HTTP\",\"userIDs\":\"UserIDs\",\"mode\":\"http2Server\"}"`
	}
	type config struct {
		XML2HTTP group `golemConfig:"nested"`
	}
	withDefs(t, func(d *definitions) {
		d.DefineEnum(reflect.TypeFor[configSpelling](), []string{"HTTP2Server", "ready_now"})
		cfgConfiguredAgent[config](d)
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatal(errs)
		}
		decl := out[0].Config[0]
		if !reflect.DeepEqual(decl.Path, []string{"xml2http", "userIDs"}) {
			t.Fatalf("config path = %v", decl.Path)
		}
		got, err := decodeConfigValue[configSpellingRecord](d, decl.Path, decl.DefaultValue.Some())
		if err != nil || got != (configSpellingRecord{"XML2HTTP", "UserIDs", 0}) {
			t.Fatalf("default = %+v, %v", got, err)
		}
		entries, err := encodeConfigOverrides(d, config{XML2HTTP: group{got}})
		if err != nil {
			t.Fatal(err)
		}
		graph, err := witschema.GraphToCore(entries[0].Value.Graph)
		if err != nil {
			t.Fatal(err)
		}
		value, err := witschema.ValueToCore(entries[0].Value.Value)
		if err != nil {
			t.Fatal(err)
		}
		ref, _ := graph.Ref(entries[0].Value.Graph.Root)
		encoded, err := ref.UnpackJSONBytes(value)
		if err != nil {
			t.Fatal(err)
		}
		assertConfigJSON(t, encoded, []byte(`{"xml2http":"XML2HTTP","userIDs":"UserIDs","mode":"http2Server"}`))
	})
	withDefs(t, func(d *definitions) {
		// These are distinct config names even though the ordinary Go schema
		// plural rule would map both fields to userIds.
		cfgConfiguredAgent[struct {
			UserIDs string
			UserIds string
			Data    struct{ UserIDs, UserIds string } `golemDefault:"{\"userIDs\":\"first\",\"userIds\":\"second\"}"`
		}](d)
		_, errs := d.discover()
		if len(errs) != 0 {
			t.Fatal(errs)
		}
	})
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[NoConfig](d)
		e := d.agents["Cfg"]
		e.methods["ordinary"] = &methodEntry{
			name:     "ordinary",
			outCodec: d.Compile(reflect.TypeFor[struct{ UserIDs, UserIds string }]()),
		}
		e.order = append(e.order, "ordinary")
		_, errs := d.discover()
		if !strings.Contains(fmt.Sprint(errs), "same schema name") {
			t.Fatalf("ordinary method must still reject colliding names: %v", errs)
		}
	})
}

func TestStaticConfigCanonicalCollisions(t *testing.T) {
	for _, tc := range []struct {
		name     string
		register func(*definitions)
	}{
		{"declaration", func(d *definitions) {
			cfgConfiguredAgent[struct{ XML2HTTP, Xml2http string }](d)
		}},
		{"group", func(d *definitions) {
			cfgConfiguredAgent[struct {
				XML2HTTP struct{ First string }  `golemConfig:"nested"`
				Xml2http struct{ Second string } `golemConfig:"nested"`
			}](d)
		}},
		{"record", func(d *definitions) {
			cfgConfiguredAgent[struct {
				Data []struct{ XML2HTTP, Xml2http string }
			}](d)
		}},
		{"enum", func(d *definitions) {
			d.DefineEnum(reflect.TypeFor[configSpelling](), []string{"HTTP2Server", "http2_server"})
			cfgConfiguredAgent[struct{ Data configSpelling }](d)
		}},
		{"variant", func(d *definitions) {
			defineVariantInto[staticChoice](d, Case[staticText]("HTTP2Server"), Case[staticOther]("http2_server"))
			cfgConfiguredAgent[struct{ Data staticChoice }](d)
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			withDefs(t, func(d *definitions) {
				tc.register(d)
				_, errs := d.discover()
				if !strings.Contains(fmt.Sprint(errs), "config") || !strings.Contains(fmt.Sprint(errs), "same") {
					t.Fatalf("expected a config name collision, got %v", errs)
				}
			})
		})
	}
}

func TestStaticConfigCanonicalInvalidExample(t *testing.T) {
	withDefs(t, func(d *definitions) {
		d.DefineEnum(reflect.TypeFor[configSpelling](), []string{"HTTP2Server", "ready_now"})
		codec := d.Compile(reflect.TypeFor[configSpellingRecord]())
		codec.Metadata = &types.MetadataEnvelope{Examples: []string{`{"xml2Http":"raw","userIds":"raw","mode":"missing"}`}}
		cfgConfiguredAgent[struct{ Data configSpellingRecord }](d)
		_, errs := d.discover()
		if !strings.Contains(fmt.Sprint(errs), "config") || !strings.Contains(fmt.Sprint(errs), "example 0") {
			t.Fatalf("invalid example must report a discovery error, got %v", errs)
		}
	})
}

func TestStaticConfigCanonicalGuideValues(t *testing.T) {
	type tax struct{ RatePct int64 }
	withDefs(t, func(d *definitions) {
		cfgConfiguredAgent[struct {
			Tax    tax              `golemDefault:"{\"ratePct\":\"20\"}"`
			Limits map[string]int64 `golemDefault:"[[\"maxItems\",\"100\"]]"`
		}](d)
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatal(errs)
		}
		decl := out[0].Config[0]
		taxValue, err := decodeConfigValue[tax](d, decl.Path, decl.DefaultValue.Some())
		if err != nil || taxValue.RatePct != 20 {
			t.Fatalf("guide tax = %v, %v", taxValue, err)
		}
		decl = out[0].Config[1]
		limits, err := decodeConfigValue[map[string]int64](d, decl.Path, decl.DefaultValue.Some())
		if err != nil || !reflect.DeepEqual(limits, map[string]int64{"maxItems": 100}) {
			t.Fatalf("guide limits = %v, %v", limits, err)
		}
	})
}

func TestStaticConfigCanonicalExamples(t *testing.T) {
	type config struct {
		Data []map[string]configSpellingRecord
	}
	withDefs(t, func(d *definitions) {
		d.DefineEnum(reflect.TypeFor[configSpelling](), []string{"HTTP2Server", "ready_now"})
		codec := d.Compile(reflect.TypeFor[configSpellingRecord]())
		original := `{"xml2Http":"UserIDs","userIds":"XML2HTTP","mode":"HTTP2Server"}`
		codec.Metadata = &types.MetadataEnvelope{Examples: []string{original}}
		body := codec.Body
		codec.Body = func(g *engine.GraphBuilder) types.SchemaTypeBody {
			fields := body(g).RecordType()
			fields[2].Metadata.Examples = []string{`"HTTP2Server"`}
			return types.MakeSchemaTypeBodyRecordType(fields)
		}
		root := d.Compile(reflect.TypeFor[[]map[string]configSpellingRecord]())
		root.Metadata = &types.MetadataEnvelope{Examples: []string{`[[["XML2HTTP",` + original + `]]]`}}
		cfgConfiguredAgent[config](d)
		e := d.agents["Cfg"]
		e.methods["nativeXML2HTTP"] = &methodEntry{name: "nativeXML2HTTP", outCodec: codec}
		e.order = append(e.order, "nativeXML2HTTP")
		out, errs := d.discover()
		if len(errs) != 0 {
			t.Fatal(errs)
		}
		at := out[0]
		graph, err := witschema.GraphToCore(at.Schema)
		if err != nil {
			t.Fatal(err)
		}
		ref, _ := graph.Ref(at.Config[0].ValueType)
		want := `[[["XML2HTTP",{"xml2http":"UserIDs","userIDs":"XML2HTTP","mode":"http2Server"}]]]`
		assertConfigJSON(t, []byte(at.Schema.TypeNodes[at.Config[0].ValueType].Metadata.Examples[0]), []byte(want))
		if _, err := ref.PackJSONBytes([]byte(want)); err != nil {
			t.Fatal(err)
		}
		assertConfigExamples(t, at.Schema, at.Config[0].ValueType)
		for _, method := range at.Methods {
			if method.Name == "nativeXML2HTTP" {
				ordinaryRef, _ := graph.Ref(method.OutputSchema.Single())
				if _, err := ordinaryRef.PackJSONBytes([]byte(original)); err != nil {
					t.Fatalf("method schema changed: %v", err)
				}
			}
		}
		foundNested := false
		for _, node := range at.Schema.TypeNodes {
			if node.Body.Tag() == types.SchemaTypeBodyRecordType {
				fields := node.Body.RecordType()
				if len(fields) == 3 && fields[0].Name == "xml2http" {
					foundNested = true
					assertConfigJSON(t, []byte(node.Metadata.Examples[0]), []byte(`{"xml2http":"UserIDs","userIDs":"XML2HTTP","mode":"http2Server"}`))
					assertConfigJSON(t, []byte(fields[2].Metadata.Examples[0]), []byte(`"http2Server"`))
				}
			}
		}
		if !foundNested {
			t.Fatal("nested config examples are missing")
		}
		if codec.Metadata.Examples[0] != original {
			t.Fatal("config export changed the original annotation")
		}
		ordinary, err := witschema.GraphToCore(d.GraphForType(codec.Typ))
		if err != nil {
			t.Fatal(err)
		}
		ordinaryRef, _ := ordinary.Ref(d.GraphForType(codec.Typ).Root)
		if _, err := ordinaryRef.PackJSONBytes([]byte(original)); err != nil {
			t.Fatalf("ordinary schema names changed: %v", err)
		}
	})
}

type configExampleCase interface{ configExampleCase() }
type configExampleUnion interface{ configExampleUnion() }
type configExamplePayload struct{ XML2HTTP string }
type configExampleEmpty struct{}
type configPresencePayload struct {
	XML2HTTP string
	UserIDs  string
}
type configPresenceAlias struct{ UserIds string }
type configAbsenceAlias struct{ Xml2http string }
type configTaggedPayload struct {
	Limit uint32 `golemDefault:"7"`
}

func (configExamplePayload) configExampleCase()   {}
func (configExampleEmpty) configExampleCase()     {}
func (configExamplePayload) configExampleUnion()  {}
func (configExampleEmpty) configExampleUnion()    {}
func (configPresencePayload) configExampleUnion() {}
func (configPresenceAlias) configExampleUnion()   {}
func (configAbsenceAlias) configExampleUnion()    {}
func (configTaggedPayload) configExampleCase()    {}
func (configTaggedPayload) configExampleUnion()   {}

type configExampleNode struct {
	XML2HTTP string
	Next     *configExampleNode
}

func TestStaticConfigCanonicalNestedExamples(t *testing.T) {
	t.Run("union presence", func(t *testing.T) {
		for _, field := range []string{"xml2Http", "userIds"} {
			t.Run(field, func(t *testing.T) {
				withDefs(t, func(d *definitions) {
					defineUnionInto[configExampleUnion](d,
						Branch[configPresencePayload]("present", ByFieldPresent(field)),
						Branch[configExampleEmpty]("absent", ByFieldAbsent(field)),
					)
					codec := d.Compile(reflect.TypeFor[configExampleUnion]())
					codec.Metadata = &types.MetadataEnvelope{Examples: []string{`{"xml2Http":"raw","userIds":"kept"}`, `{}`}}
					cfgConfiguredAgent[struct {
						Data configExampleUnion `golemDefault:"{\"xml2http\":\"raw\",\"userIDs\":\"kept\"}"`
					}](d)
					out, errs := d.discover()
					if len(errs) != 0 {
						t.Fatal(errs)
					}
					graph, err := witschema.GraphToCore(out[0].Schema)
					if err != nil {
						t.Fatal(err)
					}
					ref, _ := graph.Ref(out[0].Config[0].ValueType)
					for input, tag := range map[string]string{`{"xml2http":"raw","userIDs":"kept"}`: "present", `{}`: "absent"} {
						value, err := ref.PackJSONBytes([]byte(input))
						if err != nil {
							t.Fatal(err)
						}
						if value.(core.UnionValue).Tag != tag {
							t.Fatalf("%s selected %s, want %s", input, value.(core.UnionValue).Tag, tag)
						}
					}
					assertConfigExamples(t, out[0].Schema, out[0].Config[0].ValueType)
				})
			})
		}
	})
	t.Run("ambiguous union field", func(t *testing.T) {
		withDefs(t, func(d *definitions) {
			defineUnionInto[configExampleUnion](d,
				Branch[configPresencePayload]("first", ByFieldEquals("userIds", "first")),
				Branch[configPresenceAlias]("second", ByFieldEquals("userIds", "second")),
			)
			cfgConfiguredAgent[struct{ Data configExampleUnion }](d)
			_, errs := d.discover()
			if !strings.Contains(fmt.Sprint(errs), "ambiguous config names") {
				t.Fatalf("expected an ambiguous config discriminator, got %v", errs)
			}
		})
	})
	t.Run("colliding absent union field", func(t *testing.T) {
		withDefs(t, func(d *definitions) {
			defineUnionInto[configExampleUnion](d,
				Branch[configExamplePayload]("present", ByFieldPresent("xml2Http")),
				Branch[configAbsenceAlias]("absent", ByFieldAbsent("xml2Http")),
			)
			cfgConfiguredAgent[struct{ Data configExampleUnion }](d)
			_, errs := d.discover()
			if !strings.Contains(fmt.Sprint(errs), `absent discriminator field "xml2http" is declared by its config branch`) {
				t.Fatalf("expected an unsatisfiable config discriminator to be rejected, got %v", errs)
			}
		})
	})
	for _, tc := range []struct {
		name              string
		typ               reflect.Type
		source, canonical string
	}{
		{"variant payload", reflect.TypeFor[configExampleCase](), `{"HTTP2Server":{"xml2Http":"HTTP2Server"}}`, `{"http2Server":{"xml2http":"HTTP2Server"}}`},
		{"variant unit", reflect.TypeFor[configExampleCase](), `"ready_now"`, `"readyNow"`},
		{"option", reflect.TypeFor[*configSpellingRecord](), `{"xml2Http":"raw","userIds":"raw","mode":"ready_now"}`, `{"xml2http":"raw","userIDs":"raw","mode":"readyNow"}`},
		{"tuple result", reflect.TypeFor[Tuple2[Result[configExampleCase, string], [1]configSpelling]](), `[{"ok":{"HTTP2Server":{"xml2Http":"raw"}}},["ready_now"]]`, `[{"ok":{"http2Server":{"xml2http":"raw"}}},["readyNow"]]`},
		{"ref", reflect.TypeFor[configExampleNode](), `{"xml2Http":"outer","next":{"xml2Http":"inner","next":null}}`, `{"xml2http":"outer","next":{"xml2http":"inner","next":null}}`},
		{"union field", reflect.TypeFor[configExampleUnion](), `{"xml2Http":"HTTP2Server"}`, `{"xml2http":"HTTP2Server"}`},
		{"JSON data", reflect.TypeFor[json.RawMessage](), `{"XML2HTTP":"ready_now"}`, `{"XML2HTTP":"ready_now"}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			withDefs(t, func(d *definitions) {
				d.DefineEnum(reflect.TypeFor[configSpelling](), []string{"HTTP2Server", "ready_now"})
				defineVariantInto[configExampleCase](d, Case[configExamplePayload]("HTTP2Server"), Case[configExampleEmpty]("ready_now"))
				defineUnionInto[configExampleUnion](d, Branch[configExamplePayload]("HTTP2Server", ByFieldEquals("xml2Http", "HTTP2Server")))
				codec := d.Compile(tc.typ)
				codec.Metadata = &types.MetadataEnvelope{Examples: []string{tc.source}}
				if tc.name == "variant payload" || tc.name == "union field" {
					body := codec.Body
					codec.Body = func(g *engine.GraphBuilder) types.SchemaTypeBody {
						node := body(g)
						if tc.name == "variant payload" {
							cases := node.VariantType()
							cases[0].Metadata.Examples = []string{`{"xml2Http":"HTTP2Server"}`}
							return types.MakeSchemaTypeBodyVariantType(cases)
						}
						union := node.UnionType()
						union.Branches[0].Metadata.Examples = []string{`{"xml2Http":"HTTP2Server"}`}
						return types.MakeSchemaTypeBodyUnionType(union)
					}
				}
				cfgConfiguredAgent[NoConfig](d)
				recordConfigOn(d, d.agents["Cfg"], "Cfg", common.AgentConfigSourceLocal, []string{"data"}, tc.typ)
				out, errs := d.discover()
				if len(errs) != 0 {
					t.Fatal(errs)
				}
				at := out[0]
				graph, err := witschema.GraphToCore(at.Schema)
				if err != nil {
					t.Fatal(err)
				}
				ref, _ := graph.Ref(at.Config[0].ValueType)
				typ, _ := graph.At(at.Config[0].ValueType)
				if r, ok := typ.Body.(core.RefType); ok {
					def, _ := graph.Graph.Def(r.Id)
					typ = def.Body
				}
				assertConfigJSON(t, []byte(typ.Metadata.Examples[0]), []byte(tc.canonical))
				switch body := typ.Body.(type) {
				case core.VariantType:
					if tc.name == "variant payload" {
						assertConfigJSON(t, []byte(body.Cases[0].Metadata.Examples[0]), []byte(`{"xml2http":"HTTP2Server"}`))
					}
				case core.UnionType:
					assertConfigJSON(t, []byte(body.Branches[0].Metadata.Examples[0]), []byte(`{"xml2http":"HTTP2Server"}`))
				}
				value, err := ref.PackJSONBytes([]byte(tc.canonical))
				if err != nil {
					t.Fatal(err)
				}
				if union, ok := value.(core.UnionValue); ok && union.Tag != "HTTP2Server" {
					t.Fatalf("union branch tag changed: %s", union.Tag)
				}
				wire, err := witschema.ValueToWit(value)
				if err != nil {
					t.Fatal(err)
				}
				decoded := reflect.New(tc.typ).Elem()
				decoder := engine.Decoder{Nodes: wire.ValueNodes}
				if err := codec.Decode(&decoder, decoded, wire.Root); err != nil {
					t.Fatal(err)
				}
				encoded, err := witschema.ValueToCore(engine.EncodeWith(codec, decoded))
				if err != nil {
					t.Fatal(err)
				}
				roundTrip, err := ref.UnpackJSONBytes(encoded)
				if err != nil {
					t.Fatal(err)
				}
				assertConfigJSON(t, roundTrip, []byte(tc.canonical))
				assertConfigExamples(t, at.Schema, at.Config[0].ValueType)
			})
		})
	}
}

func assertConfigExamples(t *testing.T, graph types.SchemaGraph, root int32) {
	t.Helper()
	converted, err := witschema.GraphToCore(graph)
	if err != nil {
		t.Fatal(err)
	}
	ref, _ := converted.Ref(root)
	js, err := ref.ToJSONSchemaBytes(false)
	if err != nil {
		t.Fatal(err)
	}
	var doc any
	if err := json.Unmarshal(js, &doc); err != nil {
		t.Fatal(err)
	}
	// Every projected node example must validate under that node. JSON Schema
	// renders those examples as JSON values, not the strings used for storage.
	for i, node := range graph.TypeNodes {
		for _, example := range node.Metadata.Examples {
			child, _ := converted.Ref(int32(i))
			if _, err := child.PackJSONBytes([]byte(example)); err != nil {
				t.Fatalf("node %d example %s: %v", i, example, err)
			}
		}
	}
	var rendered []any
	var check func(any)
	check = func(value any) {
		switch value := value.(type) {
		case map[string]any:
			if examples, ok := value["examples"].([]any); ok {
				rendered = append(rendered, examples...)
			}
			for _, child := range value {
				check(child)
			}
		case []any:
			for _, child := range value {
				check(child)
			}
		}
	}
	check(doc)
	typ, _ := converted.At(root)
	if r, ok := typ.Body.(core.RefType); ok {
		def, _ := converted.Graph.Def(r.Id)
		typ = def.Body
	}
	for _, example := range typ.Metadata.Examples {
		var expected any
		if err := json.Unmarshal([]byte(example), &expected); err != nil {
			t.Fatal(err)
		}
		found := false
		for _, actual := range rendered {
			found = found || reflect.DeepEqual(expected, actual)
		}
		if !found {
			t.Fatalf("JSON Schema did not render example as a JSON value: %s\n%s", example, js)
		}
	}
}
