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

	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"

	common "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_common"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// namedFields turns a parameter list into WIT named-fields, adding each
// parameter's type to the shared graph.
func namedFields(g *engine.GraphBuilder, fs []engine.Field) []common.NamedField {
	out := make([]common.NamedField, 0, len(fs))
	for _, f := range fs {
		out = append(out, common.NamedField{
			Name:   f.Name,
			Source: common.MakeFieldSourceUserSupplied(),
			Schema: g.RestrictedNode(f.Codec, f.Restrict),
		})
	}
	return out
}

// buildAgentType derives the full agent-type metadata reported by
// get-definition / discover-agent-types. The second result is the set of types
// referenced by this agent that could not be compiled, keyed by type — empty for
// a well-formed agent; finalize turns them into attributed definition errors.
func (d *definitions) buildAgentType(e *agentEntry) (common.AgentType, map[reflect.Type]string) {
	g := engine.GraphBuilder{E: d.Engine}

	ctorFields := namedFields(&g, e.idFields)
	methods := make([]common.AgentMethod, 0, len(e.order))
	for _, name := range e.order {
		m := e.methods[name]
		in := namedFields(&g, m.inFields)
		out := common.MakeOutputSchemaUnit()
		if m.outCodec != nil {
			out = common.MakeOutputSchemaSingle(g.Node(m.outCodec))
		}
		readOnly := witTypes.None[common.ReadOnlyConfig]()
		if m.readOnly != nil {
			readOnly = witTypes.Some(common.ReadOnlyConfig{
				CachePolicy: m.readOnly.policy.toWit(),
			})
		}
		methods = append(methods, common.AgentMethod{
			Name:         m.name,
			Description:  m.desc,
			InputSchema:  common.MakeInputSchemaParameters(in),
			OutputSchema: out,
			PromptHint:   someIfSet(m.hint),
			ReadOnly:     readOnly,
		})
	}

	// Compute config declarations before g.build(): each adds its value type to
	// the shared graph, and ValueType indexes into the built schema.
	configDecls := d.buildConfigDecls(&g, e.configs)

	at := common.AgentType{
		TypeName:       e.name,
		Kind:           e.kind(),
		Description:    e.desc,
		SourceLanguage: "go",
		Schema:         g.Build(),
		Constructor: common.AgentConstructor{
			Name:        witTypes.None[string](),
			Description: e.desc,
			PromptHint:  someIfSet(e.hint),
			InputSchema: common.MakeInputSchemaParameters(ctorFields),
		},
		Methods:      methods,
		Mode:         e.mode,
		Serial:       e.serial,
		HttpMount:    witTypes.None[common.HttpMountDetails](),
		Snapshotting: e.snapshotPolicy().toWit(),
		Config:       configDecls,
		A2a:          e.a2aDetails(),
	}
	return at, g.Invalids
}

// kind is the agent type kind an entry publishes.
func (e *agentEntry) kind() common.AgentTypeKind {
	if e.router != nil {
		return common.AgentTypeKindHttpRouter
	}
	return common.AgentTypeKindRegular
}

// a2aDetails is the published A2A handler declaration of an entry.
func (e *agentEntry) a2aDetails() witTypes.Option[common.A2aDetails] {
	if e.a2a == nil {
		return witTypes.None[common.A2aDetails]()
	}
	skills := make([]common.A2aSkill, 0, len(e.a2a.Skills))
	for _, s := range e.a2a.Skills {
		skills = append(skills, common.A2aSkill{
			Id:          s.ID,
			Name:        s.Name,
			Description: someIfSet(s.Description),
			Tags:        append([]string{}, s.Tags...),
			Examples:    append([]string{}, s.Examples...),
		})
	}
	return witTypes.Some(common.A2aDetails{
		Handler:  e.a2a.Handler,
		Accepts:  append([]string{}, e.a2a.Accepts...),
		Produces: append([]string{}, e.a2a.Produces...),
		Skills:   skills,
	})
}

// a2aProblem explains what the SDK sees wrong with an entry's A2A handler, or
// returns "". The host checks the rest of the handler's shape at deploy time.
func (e *agentEntry) a2aProblem() string {
	if e.a2a == nil {
		return ""
	}
	m, ok := e.methods[e.a2a.Handler]
	if !ok {
		return fmt.Sprintf("declares A2A handler %q, but it has no method with that name", e.a2a.Handler)
	}
	if len(m.inFields) != 1 || m.inFields[0].Typ != reflect.TypeFor[values.Multimodal]() {
		return fmt.Sprintf("A2A handler %q must take exactly one golem.Multimodal parameter", e.a2a.Handler)
	}
	return ""
}
