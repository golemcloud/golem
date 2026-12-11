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

package engine

import (
	"fmt"
	"reflect"
	"slices"
	"strings"
	"unicode"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
)

// ConfigName follows heck's lowerCamelCase word boundaries. Digits retain the
// last cased character's mode, and punctuation separates words. Ordinary method
// schemas continue to use SchemaName, including its initialism plural rule.
func ConfigName(s string) string {
	lower := func(r rune) bool { return unicode.IsLower(r) || unicode.Is(unicode.Other_Lowercase, r) }
	upper := func(r rune) bool { return unicode.IsUpper(r) || unicode.Is(unicode.Other_Uppercase, r) }
	var out strings.Builder
	write := func(word []rune) {
		for i, r := range word {
			if i == 0 && out.Len() > 0 {
				if expanded, ok := configUpperExpansions[r]; ok {
					out.WriteString(expanded)
				} else {
					out.WriteRune(unicode.ToUpper(r))
				}
			} else if r == 'İ' {
				out.WriteString("i\u0307")
			} else if r == 'Σ' && i == len(word)-1 {
				out.WriteRune('ς')
			} else {
				out.WriteRune(unicode.ToLower(r))
			}
		}
	}
	for _, part := range strings.FieldsFunc(s, func(r rune) bool {
		return !unicode.IsLetter(r) && !unicode.IsNumber(r) && !unicode.Is(unicode.Other_Alphabetic, r)
	}) {
		word := []rune(part)
		start, mode := 0, 0
		for i, r := range word {
			if i+1 == len(word) {
				write(word[start:])
				break
			}
			nextMode := mode
			if lower(r) {
				nextMode = 1
			} else if upper(r) {
				nextMode = 2
			}
			if nextMode == 1 && upper(word[i+1]) {
				write(word[start : i+1])
				start, mode = i+1, 0
			} else if mode == 2 && upper(r) && lower(word[i+1]) {
				write(word[start:i])
				start, mode = i, 0
			} else {
				mode = nextMode
			}
		}
	}
	return out.String()
}

// Unicode full uppercase mappings that expand one rune. unicode.ToUpper only
// implements simple mappings; heck uses full mappings when capitalizing a word.
var configUpperExpansions = map[rune]string{
	'ß': "SS", 'ŉ': "ʼN", 'ǰ': "J\u030c", 'ΐ': "Ι\u0308\u0301",
	'ΰ': "Υ\u0308\u0301", 'և': "ԵՒ", 'ẖ': "H\u0331", 'ẗ': "T\u0308",
	'ẘ': "W\u030a", 'ẙ': "Y\u030a", 'ẚ': "Aʾ", 'ὐ': "Υ\u0313",
	'ὒ': "Υ\u0313\u0300", 'ὔ': "Υ\u0313\u0301", 'ὖ': "Υ\u0313\u0342", 'ᾀ': "ἈΙ",
	'ᾁ': "ἉΙ", 'ᾂ': "ἊΙ", 'ᾃ': "ἋΙ", 'ᾄ': "ἌΙ",
	'ᾅ': "ἍΙ", 'ᾆ': "ἎΙ", 'ᾇ': "ἏΙ", 'ᾈ': "ἈΙ",
	'ᾉ': "ἉΙ", 'ᾊ': "ἊΙ", 'ᾋ': "ἋΙ", 'ᾌ': "ἌΙ",
	'ᾍ': "ἍΙ", 'ᾎ': "ἎΙ", 'ᾏ': "ἏΙ", 'ᾐ': "ἨΙ",
	'ᾑ': "ἩΙ", 'ᾒ': "ἪΙ", 'ᾓ': "ἫΙ", 'ᾔ': "ἬΙ",
	'ᾕ': "ἭΙ", 'ᾖ': "ἮΙ", 'ᾗ': "ἯΙ", 'ᾘ': "ἨΙ",
	'ᾙ': "ἩΙ", 'ᾚ': "ἪΙ", 'ᾛ': "ἫΙ", 'ᾜ': "ἬΙ",
	'ᾝ': "ἭΙ", 'ᾞ': "ἮΙ", 'ᾟ': "ἯΙ", 'ᾠ': "ὨΙ",
	'ᾡ': "ὩΙ", 'ᾢ': "ὪΙ", 'ᾣ': "ὫΙ", 'ᾤ': "ὬΙ",
	'ᾥ': "ὭΙ", 'ᾦ': "ὮΙ", 'ᾧ': "ὯΙ", 'ᾨ': "ὨΙ",
	'ᾩ': "ὩΙ", 'ᾪ': "ὪΙ", 'ᾫ': "ὫΙ", 'ᾬ': "ὬΙ",
	'ᾭ': "ὭΙ", 'ᾮ': "ὮΙ", 'ᾯ': "ὯΙ", 'ᾲ': "ᾺΙ",
	'ᾳ': "ΑΙ", 'ᾴ': "ΆΙ", 'ᾶ': "Α\u0342", 'ᾷ': "Α\u0342Ι",
	'ᾼ': "ΑΙ", 'ῂ': "ῊΙ", 'ῃ': "ΗΙ", 'ῄ': "ΉΙ",
	'ῆ': "Η\u0342", 'ῇ': "Η\u0342Ι", 'ῌ': "ΗΙ", 'ῒ': "Ι\u0308\u0300",
	'ΐ': "Ι\u0308\u0301", 'ῖ': "Ι\u0342", 'ῗ': "Ι\u0308\u0342", 'ῢ': "Υ\u0308\u0300",
	'ΰ': "Υ\u0308\u0301", 'ῤ': "Ρ\u0313", 'ῦ': "Υ\u0342", 'ῧ': "Υ\u0308\u0342",
	'ῲ': "ῺΙ", 'ῳ': "ΩΙ", 'ῴ': "ΏΙ", 'ῶ': "Ω\u0342",
	'ῷ': "Ω\u0342Ι", 'ῼ': "ΩΙ", 'ﬀ': "FF", 'ﬁ': "FI",
	'ﬂ': "FL", 'ﬃ': "FFI", 'ﬄ': "FFL", 'ﬅ': "ST",
	'ﬆ': "ST", 'ﬓ': "ՄՆ", 'ﬔ': "ՄԵ", 'ﬕ': "ՄԻ",
	'ﬖ': "ՎՆ", 'ﬗ': "ՄԽ",
}

// ConfigNode adds a config-only view without changing the codec or the ordinary
// nodes of the same Go type. Value trees remain positional in both views.
func (g *GraphBuilder) ConfigNode(c *Codec, r *Restriction) int32 {
	previous := g.config
	g.config = true
	defer func() { g.config = previous }()
	return g.RestrictedNode(c, r)
}

func (d *Engine) ConfigGraphForType(typ reflect.Type) types.SchemaGraph {
	g := GraphBuilder{E: d}
	root := g.ConfigNode(d.Compile(typ), nil)
	graph := g.Build()
	graph.Root = root
	return graph
}

func (g *GraphBuilder) recordOrigin(idx int32, c *Codec) {
	if !g.config {
		return
	}
	if g.origins == nil {
		g.origins = map[int32]*Codec{}
	}
	g.origins[idx] = c
}

func (g *GraphBuilder) configError(typ reflect.Type, err error) {
	if g.Invalids == nil {
		g.Invalids = map[reflect.Type]string{}
	}
	g.Invalids[typ] = fmt.Sprintf("config %s: %v", typ, err)
}

func (g *GraphBuilder) configBody(c *Codec, body types.SchemaTypeBody) types.SchemaTypeBody {
	if !g.config {
		return body
	}
	seen := map[string]string{}
	name := func(raw string) string {
		canonical := ConfigName(raw)
		if canonical == "" {
			g.configError(c.Typ, fmt.Errorf("name %q is empty after normalization", raw))
		} else if first, ok := seen[canonical]; ok {
			g.configError(c.Typ, fmt.Errorf("names %q and %q have the same config name %q", first, raw, canonical))
		}
		seen[canonical] = raw
		return canonical
	}
	switch body.Tag() {
	case types.SchemaTypeBodyRecordType:
		fields := slices.Clone(body.RecordType())
		var raw []string
		if c.record {
			for i := range c.Typ.NumField() {
				if f := c.Typ.Field(i); f.IsExported() {
					raw = append(raw, f.Name)
				}
			}
		}
		for i := range fields {
			n := fields[i].Name
			if len(raw) == len(fields) {
				n = raw[i]
			}
			fields[i].Name = name(n)
		}
		return types.MakeSchemaTypeBodyRecordType(fields)
	case types.SchemaTypeBodyEnumType:
		cases := slices.Clone(body.EnumType())
		for i := range cases {
			cases[i] = name(cases[i])
		}
		return types.MakeSchemaTypeBodyEnumType(cases)
	case types.SchemaTypeBodyVariantType:
		cases := slices.Clone(body.VariantType())
		for i := range cases {
			cases[i].Name = name(cases[i].Name)
		}
		return types.MakeSchemaTypeBodyVariantType(cases)
	}
	return body
}

// Packing through the source schema and rendering through the projected schema
// follows records and cases through every container and ref. Map keys and string
// data are not names, so they pass through unchanged.
func (g *GraphBuilder) projectConfigExamples(graph types.SchemaGraph) {
	if len(g.origins) == 0 || len(g.Invalids) != 0 {
		return
	}
	sources := map[*Codec]types.SchemaGraph{}
	sourceFor := func(codec *Codec) types.SchemaGraph {
		if source, ok := sources[codec]; ok {
			return source
		}
		source := g.E.GraphForType(codec.Typ)
		sources[codec] = source
		return source
	}
	bodyAt := func(graph types.SchemaGraph, idx int32) types.SchemaTypeBody {
		body := graph.TypeNodes[idx].Body
		for body.Tag() == types.SchemaTypeBodyRefType {
			body = graph.TypeNodes[graph.Defs[body.RefType()].Body].Body
		}
		return body
	}
	// An absent-field discriminator can name a field declared by another branch.
	// Resolve names by field position across the union, not by normalizing an
	// already-normalized ordinary name.
	for idx, codec := range g.origins {
		node := &graph.TypeNodes[idx]
		if node.Body.Tag() != types.SchemaTypeBodyUnionType {
			continue
		}
		native := sourceFor(codec)
		source := bodyAt(native, native.Root).UnionType()
		union := node.Body.UnionType()
		union.Branches = slices.Clone(union.Branches)
		rename := func(name string) string {
			var projected string
			for i, branch := range union.Branches {
				from := bodyAt(native, source.Branches[i].Body)
				to := bodyAt(graph, branch.Body)
				if from.Tag() != types.SchemaTypeBodyRecordType {
					continue
				}
				for j, field := range from.RecordType() {
					if field.Name == name {
						candidate := to.RecordType()[j].Name
						if projected != "" && projected != candidate {
							g.configError(codec.Typ, fmt.Errorf("discriminator field %q has ambiguous config names %q and %q", name, projected, candidate))
							return name
						}
						projected = candidate
					}
				}
			}
			if projected != "" {
				return projected
			}
			return name
		}
		for i := range union.Branches {
			branch := &union.Branches[i]
			switch branch.Discriminator.Tag() {
			case types.DiscriminatorRuleFieldEquals:
				field := branch.Discriminator.FieldEquals()
				field.FieldName = rename(field.FieldName)
				branch.Discriminator = types.MakeDiscriminatorRuleFieldEquals(field)
			case types.DiscriminatorRuleFieldAbsent:
				field := rename(branch.Discriminator.FieldAbsent())
				body := bodyAt(graph, branch.Body)
				if body.Tag() == types.SchemaTypeBodyRecordType {
					for _, declared := range body.RecordType() {
						if declared.Name == field {
							g.configError(codec.Typ, fmt.Errorf("absent discriminator field %q is declared by its config branch", field))
						}
					}
				}
				branch.Discriminator = types.MakeDiscriminatorRuleFieldAbsent(field)
			}
		}
		node.Body = types.MakeSchemaTypeBodyUnionType(union)
	}
	var converted *witschema.Converted
	for idx, codec := range g.origins {
		node := &graph.TypeNodes[idx]
		if !configHasExamples(*node) {
			continue
		}
		if converted == nil {
			c, err := witschema.GraphToCore(graph)
			if err != nil {
				g.configError(codec.Typ, err)
				return
			}
			converted = &c
		}
		native := sourceFor(codec)
		original, err := witschema.GraphToCore(native)
		if err != nil {
			g.configError(codec.Typ, err)
			continue
		}
		project := func(metadata types.MetadataEnvelope, source, target int32) (types.MetadataEnvelope, error) {
			if len(metadata.Examples) == 0 {
				return metadata, nil
			}
			from, err := original.Ref(source)
			if err != nil {
				return metadata, err
			}
			to, err := converted.Ref(target)
			if err != nil {
				return metadata, err
			}
			examples := make([]string, len(metadata.Examples))
			for i, example := range metadata.Examples {
				value, err := from.PackJSONBytes([]byte(example))
				if err != nil {
					return metadata, fmt.Errorf("example %d: %w", i, err)
				}
				encoded, err := to.UnpackJSONBytes(value)
				if err != nil {
					return metadata, err
				}
				if _, err := to.PackJSONBytes(encoded); err != nil {
					return metadata, fmt.Errorf("projected example %d: %w", i, err)
				}
				examples[i] = string(encoded)
			}
			metadata.Examples = examples
			return metadata, nil
		}
		node.Metadata, err = project(node.Metadata, native.Root, idx)
		if err != nil {
			g.configError(codec.Typ, err)
			continue
		}
		source := bodyAt(native, native.Root)
		switch node.Body.Tag() {
		case types.SchemaTypeBodyRecordType:
			fields := node.Body.RecordType()
			for i := range fields {
				fields[i].Metadata, err = project(fields[i].Metadata, source.RecordType()[i].Body, fields[i].Body)
				if err != nil {
					g.configError(codec.Typ, fmt.Errorf("field %s: %w", fields[i].Name, err))
				}
			}
		case types.SchemaTypeBodyVariantType:
			cases := node.Body.VariantType()
			for i := range cases {
				if cases[i].Payload.IsSome() {
					cases[i].Metadata, err = project(cases[i].Metadata, source.VariantType()[i].Payload.Some(), cases[i].Payload.Some())
					if err != nil {
						g.configError(codec.Typ, fmt.Errorf("case %s: %w", cases[i].Name, err))
					}
				}
			}
		case types.SchemaTypeBodyUnionType:
			// Branch tags and discriminator literals retain their native values.
			union := node.Body.UnionType()
			union.Branches = slices.Clone(union.Branches)
			for i := range union.Branches {
				branch := &union.Branches[i]
				branch.Metadata, err = project(branch.Metadata, source.UnionType().Branches[i].Body, branch.Body)
				if err != nil {
					g.configError(codec.Typ, fmt.Errorf("branch %s: %w", branch.Tag, err))
				}
			}
			node.Body = types.MakeSchemaTypeBodyUnionType(union)
		}
	}
}

func configHasExamples(node types.SchemaTypeNode) bool {
	if len(node.Metadata.Examples) != 0 {
		return true
	}
	switch node.Body.Tag() {
	case types.SchemaTypeBodyRecordType:
		for _, field := range node.Body.RecordType() {
			if len(field.Metadata.Examples) != 0 {
				return true
			}
		}
	case types.SchemaTypeBodyVariantType:
		for _, c := range node.Body.VariantType() {
			if len(c.Metadata.Examples) != 0 {
				return true
			}
		}
	case types.SchemaTypeBodyUnionType:
		for _, branch := range node.Body.UnionType().Branches {
			if len(branch.Metadata.Examples) != 0 {
				return true
			}
		}
	}
	return false
}
