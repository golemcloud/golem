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

	exports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_api_oplog_processor"
	wit "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_oplog_processor"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
)

func TestOplogProcessorInstallationConfig(t *testing.T) {
	type Limits struct {
		BatchLimit uint32
		Labels     []string
	}
	type Labels struct {
		Unset *string
		Null  *string `golemDefault:"null"`
	}
	const limitsDefault = `{"batchLimit":7,"labels":["audit"]}`
	type Config struct {
		CallbackURL string
		Limits      Limits `golemDefault:"{\"batchLimit\":7,\"labels\":[\"audit\"]}"`
		Labels      Labels `golemConfig:"nested"`
	}
	d := newDefinitions()
	config, err := oplogProcessorConfigSchema(d, reflect.TypeFor[Config]())
	if err != nil {
		t.Fatal(err)
	}
	graph, err := witschema.GraphToCore(config.Schema)
	if err != nil {
		t.Fatal(err)
	}
	want := []struct{ path, defaultJSON string }{
		{"callbackUrl", ""},
		{"limits", limitsDefault},
		{"labels.unset", ""},
		{"labels.null", "null"},
	}
	if len(config.Fields) != len(want) {
		t.Fatalf("fields = %v, want %d fields", config.Fields, len(want))
	}
	for i, field := range config.Fields {
		if name := strings.Join(field.Path, "."); name != want[i].path {
			t.Fatalf("path = %q, want %q", name, want[i].path)
		}
		ref, err := graph.Ref(field.ValueType)
		if err != nil {
			t.Fatal(err)
		}
		if field.DefaultValue.IsSome() != (want[i].defaultJSON != "") {
			t.Fatalf("%s: unexpected default presence", want[i].path)
		}
		if field.DefaultValue.IsSome() {
			value, err := witschema.ValueToCore(field.DefaultValue.Some())
			if err != nil {
				t.Fatal(err)
			}
			json, err := ref.UnpackJSONBytes(value)
			if err != nil {
				t.Fatal(err)
			}
			assertConfigJSON(t, json, []byte(want[i].defaultJSON))
		}
	}
}

func TestOplogProcessorConfigRejectsSecretAndInvalidDefault(t *testing.T) {
	for _, tc := range []struct {
		typ reflect.Type
		msg string
	}{
		{reflect.TypeFor[struct{ Key Secret[string] }](), "must be static"},
		{reflect.TypeFor[struct {
			BatchLimit uint32 `golemDefault:"-1"`
		}](), "invalid code default"},
	} {
		_, err := oplogProcessorConfigSchema(newDefinitions(), tc.typ)
		if err == nil || !strings.Contains(err.Error(), tc.msg) {
			t.Errorf("%s: got %v, want %q", tc.typ, err, tc.msg)
		}
	}
}

func TestOplogProcessorDispatch(t *testing.T) {
	previous := exports.Exports
	t.Cleanup(func() { exports.Exports = previous })
	account := Must(ParseUUID("ba0f2409-d0c7-48ed-9fda-710fa1bc9260"))
	id := AgentIDFromUUID(Must(ParseUUID("2f23e6cb-2e5c-4bd0-870b-b4b8c16735d8")))
	RegisterOplogProcessor(func(ctx OplogProcessorContext[NoConfig]) error {
		if ctx.AccountID != account || ctx.AgentID != id || ctx.FirstEntryIndex != 42 ||
			len(ctx.Entries) != 2 || ctx.Metadata.ComponentRevision != 7 {
			t.Fatalf("unexpected callback input: %+v", ctx)
		}
		return errors.New("fixture failure")
	})
	if config := exports.DescribeInstallationConfig(); len(config.Fields) != 0 {
		t.Fatalf("NoConfig has declared fields: %v", config.Fields)
	}
	result := exports.Process(wit.AccountInfo{AccountId: types.AccountId{Uuid: uuidToWit(account)}},
		agentIDToWit(id), wit.AgentMetadata{ComponentRevision: 7}, 42, make([]wit.OplogEntry, 2))
	if !result.IsErr() || result.Err() != "fixture failure" {
		t.Fatalf("unexpected callback result: %v", result)
	}
}
