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
	"reflect"
	"strings"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

type standardContent struct {
	Message Multimodal
	Update  TaskUpdate
}

func TestStandardMultimodalRoundTripsEveryPartKind(t *testing.T) {
	message := Multimodal{
		TextPart{Text: "hello"},
		TextPart{Text: "# Title", PartAnnotations: PartAnnotations{MediaType: "text/markdown", Filename: "a.md"}},
		BinaryPart{Data: []byte{0, 255, 7}, PartAnnotations: PartAnnotations{MediaType: "image/png"}},
		BinaryPart{URL: "https://example.com/r.pdf", PartAnnotations: PartAnnotations{MediaType: "application/pdf"}},
		DataPart{Data: json.RawMessage(`{"pages":3}`)},
		TextPart{Text: "empty metadata", PartAnnotations: PartAnnotations{Metadata: map[string]json.RawMessage{}}},
		DataPart{Data: json.RawMessage(`null`), PartAnnotations: PartAnnotations{Metadata: map[string]json.RawMessage{
			"source": json.RawMessage(`"a2a"`), "score": json.RawMessage(`0.5`),
		}}},
	}
	for _, update := range []TaskUpdate{
		ProgressUpdate{Parts: Multimodal{TextPart{Text: "step 1"}}},
		ArtifactUpdate{ID: "a", Parts: Multimodal{TextPart{Text: "x"}}},
		ArtifactUpdate{ID: "b", Parts: Multimodal{DataPart{Data: json.RawMessage(`1`)}}, Append: true},
		ArtifactUpdate{ID: "c", Parts: Multimodal{}, Last: true},
		ArtifactUpdate{ID: "d", Parts: Multimodal{BinaryPart{URL: "https://y"}}, Append: true, Last: true},
	} {
		assertRoundTrip(t, "standard content", standardContent{Message: message, Update: update})
	}
}

func TestPointerPartsEncodeAsTheirValues(t *testing.T) {
	in := standardContent{
		Message: Multimodal{&TextPart{Text: "hi"}, &BinaryPart{URL: "https://x"}, &DataPart{Data: json.RawMessage(`2`)}},
		Update:  &ArtifactUpdate{ID: "a", Parts: Multimodal{&TextPart{Text: "x"}}, Last: true},
	}
	want := standardContent{
		Message: Multimodal{TextPart{Text: "hi"}, BinaryPart{URL: "https://x"}, DataPart{Data: json.RawMessage(`2`)}},
		Update:  ArtifactUpdate{ID: "a", Parts: Multimodal{TextPart{Text: "x"}}, Last: true},
	}
	if got := roundTrip(t, in); !reflect.DeepEqual(got, want) {
		t.Errorf("round trip of pointer parts\n got: %#v\nwant: %#v", got, want)
	}
}

// The shapes are the ones the host defines for the standard-multimodal and
// task-update roles.
func TestStandardMultimodalPublishesTheHostShape(t *testing.T) {
	g := engine.GraphBuilder{E: defs.Engine}
	root := g.Node(defs.Compile(reflect.TypeFor[standardContent]()))
	graph := g.Build()
	fields := graph.TypeNodes[root].Body.RecordType()

	message := graph.TypeNodes[fields[0].Body]
	if message.Metadata.Role.Some().Tag() != types.RoleStandardMultimodal {
		t.Fatalf("message role %+v", message.Metadata)
	}
	parts := graph.TypeNodes[message.Body.ListType()].Body.VariantType()
	var names []string
	for _, c := range parts {
		record := graph.TypeNodes[c.Payload.Some()].Body.RecordType()
		var fieldNames []string
		for _, f := range record {
			fieldNames = append(fieldNames, f.Name)
		}
		names = append(names, c.Name+"("+strings.Join(fieldNames, ",")+")")
	}
	want := "text(text,media-type,filename,metadata) binary(content,media-type,filename,metadata) data(data,media-type,filename,metadata)"
	if got := strings.Join(names, " "); got != want {
		t.Fatalf("parts %s, want %s", got, want)
	}

	update := graph.TypeNodes[fields[1].Body]
	if update.Metadata.Role.Some().Tag() != types.RoleTaskUpdate {
		t.Fatalf("update role %+v", update.Metadata)
	}
	cases := update.Body.VariantType()
	if cases[0].Name != "progress" || cases[1].Name != "artifact" ||
		graph.TypeNodes[cases[0].Payload.Some()].Metadata.Role.Some().Tag() != types.RoleStandardMultimodal {
		t.Fatalf("update cases %+v", cases)
	}
	var artifact []string
	for _, f := range graph.TypeNodes[cases[1].Payload.Some()].Body.RecordType() {
		artifact = append(artifact, f.Name)
	}
	if strings.Join(artifact, ",") != "id,parts,append,last" {
		t.Fatalf("artifact fields %v", artifact)
	}
}

func TestA2AHandlerIsPublishedAndChecked(t *testing.T) {
	type noID struct{}
	type st struct{}
	type message struct{ Message Multimodal }
	type twoInputs struct {
		Message Multimodal
		Extra   string
	}
	echo := func(_ *Context[st], in message) Multimodal { return in.Message }
	withDefs(t, func(d *definitions) {
		define := func(name, handler string) (*AgentDefinition[noID, NoConfig], *AgentImpl[noID, st, NoConfig]) {
			def := defineAgentInto[noID, NoConfig](d, Spec{Name: name, A2A: &A2AHandler{
				Handler: handler, Accepts: []string{"text/plain"},
				Skills: []A2ASkill{{ID: "echo", Name: "Echo", Tags: []string{"test"}}},
			}})
			return def, implementInto[noID, st, NoConfig](d, def, simpleNewState[noID, st](func(noID) *st { return &st{} }), false)
		}
		okDef, ok := define("A2aOk", "on-message")
		ok.Handle(okDef.Method[message, Multimodal]("on-message"), echo)
		missingDef, missing := define("A2aMissing", "absent")
		missing.Handle(missingDef.Method[message, Multimodal]("on-message"), echo)
		wrongDef, wrong := define("A2aWrong", "on-message")
		wrong.Handle(wrongDef.Method[twoInputs, Multimodal]("on-message"),
			func(_ *Context[st], in twoInputs) Multimodal { return in.Message })

		published, errs := d.discover()
		// The three agents share an ID type, which is its own error.
		var details []string
		for _, e := range errs {
			if strings.Contains(e.Error(), "A2A") {
				details = append(details, e.Error())
			}
		}
		joined := strings.Join(details, "\n")
		if len(details) != 2 ||
			!strings.Contains(joined, `declares A2A handler "absent", but it has no method with that name`) ||
			!strings.Contains(joined, `A2A handler "on-message" must take exactly one golem.Multimodal parameter`) {
			t.Fatalf("errors:\n%s", joined)
		}
		for _, at := range published {
			if at.TypeName != "A2aOk" {
				continue
			}
			a2a := at.A2a.Some()
			if a2a.Handler != "on-message" || a2a.Accepts[0] != "text/plain" || len(a2a.Produces) != 0 ||
				a2a.Skills[0].Id != "echo" || a2a.Skills[0].Description.IsSome() {
				t.Fatalf("a2a %+v", a2a)
			}
			return
		}
		t.Fatal("A2aOk was not published")
	})
}
