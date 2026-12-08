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
	"reflect"

	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	exports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_api_oplog_processor"
	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	oplog "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_oplog"
	wit "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_oplog_processor"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "go.bytecodealliance.org/pkg/wit/types"
)

// OplogProcessorEntry is an entry delivered to a processor. Unlike the public
// entries returned by the oplog package, these are not enriched by the host.
type OplogProcessorEntry = wit.OplogEntry

// OplogProcessorEntryAgentInvocationFinished identifies a completed invocation.
const OplogProcessorEntryAgentInvocationFinished = oplog.OplogEntryAgentInvocationFinished

// OplogProcessorAgentMetadata is the source agent metadata captured with a batch.
type OplogProcessorAgentMetadata = wit.AgentMetadata

// OplogProcessorContext holds one batch of entries from a source agent.
// Entries are ordered, starting at FirstEntryIndex.
type OplogProcessorContext[Cfg any] struct {
	AccountID       UUID
	AgentID         AgentID
	Metadata        OplogProcessorAgentMetadata
	FirstEntryIndex uint64
	Entries         []OplogProcessorEntry
}

// Config reads typed values for this installation from the host. Call it only
// during the processor callback. Defaults are resolved by the host, not the SDK.
func (c OplogProcessorContext[Cfg]) Config() (Cfg, error) {
	return materializeConfig[Cfg](defs, func(lf configLeaf) (reflect.Value, error) {
		return readConfigLeaf(defs, lf)
	})
}

// RegisterOplogProcessor registers the component's one oplog processor. Call it
// during package initialization. Cfg is a config struct with static fields, or
// [NoConfig]. The same fields are published in the installation schema and read
// through [OplogProcessorContext.Config]. A returned error fails the batch.
// Build the component with the golem_oplog_processor Go build tag and select
// the golem:agent-guest/oplog-processor-guest WIT world in componentize-go.
func RegisterOplogProcessor[Cfg any](process func(OplogProcessorContext[Cfg]) error) {
	if process == nil || exports.Exports.Process != nil {
		panic("golem: register exactly one non-nil oplog processor")
	}
	exports.Exports.DescribeInstallationConfig = func() wit.InstallationConfigSchema {
		return Must(oplogProcessorConfigSchema(defs, reflect.TypeFor[Cfg]()))
	}
	exports.Exports.Process = func(account wit.AccountInfo, id wit.AgentId, metadata wit.AgentMetadata, first wit.OplogIndex, entries []wit.OplogEntry) witTypes.Result[witTypes.Unit, string] {
		err := process(OplogProcessorContext[Cfg]{
			AccountID:       uuidFromWit(account.AccountId.Uuid),
			AgentID:         agentIDFromWit(id),
			Metadata:        metadata,
			FirstEntryIndex: first,
			Entries:         entries,
		})
		if err != nil {
			return witTypes.Err[witTypes.Unit](err.Error())
		}
		return witTypes.Ok[witTypes.Unit, string](witTypes.Unit{})
	}
}

func oplogProcessorConfigSchema(d *definitions, typ reflect.Type) (wit.InstallationConfigSchema, error) {
	leaves, err := configLeaves(d, typ)
	if err != nil {
		return wit.InstallationConfigSchema{}, err
	}
	decls := make([]configDecl, 0, len(leaves))
	for _, lf := range leaves {
		if lf.source != common.AgentConfigSourceLocal {
			return wit.InstallationConfigSchema{}, fmt.Errorf("config %v: processor installation fields must be static", lf.path)
		}
		r, err := configRestriction(d, lf)
		if err != nil {
			return wit.InstallationConfigSchema{}, err
		}
		decls = append(decls, configDecl{source: lf.source, path: lf.path, typ: lf.typ, restrict: r, defaultJSON: lf.defaultJSON})
	}
	g := engine.GraphBuilder{E: d.Engine, Nodes: []types.SchemaTypeNode{{Body: types.MakeSchemaTypeBodyRecordType(nil)}}}
	config := d.buildConfigDecls(&g, decls)
	for _, decl := range decls {
		if invalid, ok := g.Invalids[decl.typ]; ok {
			return wit.InstallationConfigSchema{}, fmt.Errorf("config %v: %s", decl.path, invalid)
		}
	}
	graph := g.Build()
	if err := d.prepareConfigMetadata(graph, config, decls); err != nil {
		return wit.InstallationConfigSchema{}, err
	}
	fields := make([]wit.InstallationConfigField, 0, len(config))
	for _, field := range config {
		fields = append(fields, wit.InstallationConfigField{
			Path: field.Path, ValueType: field.ValueType, DefaultValue: field.DefaultValue,
		})
	}
	return wit.InstallationConfigSchema{Schema: graph, Fields: fields}, nil
}
