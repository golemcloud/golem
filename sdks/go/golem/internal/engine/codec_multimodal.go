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
	"encoding/json"
	"fmt"
	"reflect"
	"slices"

	core "github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/core/values"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// The standard multimodal value is a list of parts marked with the
// standard-multimodal role; the task update is a variant of a progress and an
// artifact case marked with the task-update role. These are the shapes the
// host defines in golem-schema's multimodal module, and every SDK emits them.

const (
	textPartCase   = 0
	binaryPartCase = 1
	dataPartCase   = 2
	inlineCase     = 0
	urlCase        = 1
	progressCase   = 0
	artifactCase   = 1
)

var jsonRef = core.NewRef(core.SchemaGraph{Root: core.SchemaType{Body: core.JsonType{}}})

// standardContent recognises the standard multimodal value, the task update and
// the WebSocket message.
func (d *Engine) standardContent(c *Codec) bool {
	switch c.Typ {
	case reflect.TypeFor[values.Multimodal]():
		compileStandardMultimodal(c)
		return true
	case reflect.TypeFor[values.TaskUpdate]():
		d.compileTaskUpdate(c)
		return true
	case reflect.TypeFor[values.WebSocketMessage]():
		compileWebSocketMessage(c)
		return true
	}
	return false
}

func field(name string, body int32) types.NamedFieldType {
	return types.NamedFieldType{Name: name, Body: body, Metadata: emptyMetadata()}
}

func someCase(name string, payload int32) types.VariantCaseType {
	return types.VariantCaseType{Name: name, Payload: witTypes.Some(payload), Metadata: emptyMetadata()}
}

// partRecord is the record of one part kind: its own first field, then the
// annotations every part carries.
func partRecord(g *GraphBuilder, name string, first int32) int32 {
	str := func() int32 { return g.Push(types.MakeSchemaTypeBodyStringType()) }
	return g.Push(types.MakeSchemaTypeBodyRecordType([]types.NamedFieldType{
		field(name, first),
		field("media-type", g.Push(types.MakeSchemaTypeBodyOptionType(str()))),
		field("filename", g.Push(types.MakeSchemaTypeBodyOptionType(str()))),
		field("metadata", g.Push(types.MakeSchemaTypeBodyOptionType(g.Push(types.MakeSchemaTypeBodyMapType(types.MapSpec{
			Key:   str(),
			Value: g.Push(types.MakeSchemaTypeBodyJsonType()),
		}))))),
	}))
}

func partBody(g *GraphBuilder) types.SchemaTypeBody {
	content := g.Push(types.MakeSchemaTypeBodyVariantType([]types.VariantCaseType{
		someCase("inline", g.Push(types.MakeSchemaTypeBodyBinaryType(types.BinaryRestrictions{
			MimeTypes: witTypes.None[[]string](),
			MinBytes:  witTypes.None[uint32](),
			MaxBytes:  witTypes.None[uint32](),
		}))),
		someCase("url", g.Push(types.MakeSchemaTypeBodyUrlType(types.UrlRestrictions{
			AllowedSchemes: witTypes.None[[]string](),
			AllowedHosts:   witTypes.None[[]string](),
		}))),
	}))
	return types.MakeSchemaTypeBodyVariantType([]types.VariantCaseType{
		someCase("text", partRecord(g, "text", g.Push(types.MakeSchemaTypeBodyStringType()))),
		someCase("binary", partRecord(g, "content", content)),
		someCase("data", partRecord(g, "data", g.Push(types.MakeSchemaTypeBodyJsonType()))),
	})
}

func compileStandardMultimodal(c *Codec) {
	c.Metadata = roleMetadata(types.MakeRoleStandardMultimodal())
	c.Body = func(g *GraphBuilder) types.SchemaTypeBody {
		part := g.Push(partBody(g))
		return types.MakeSchemaTypeBodyListType(part)
	}
	c.Encode = func(b *ValBuilder, v reflect.Value) int32 {
		return encodeMultimodal(b, v.Interface().(values.Multimodal))
	}
	c.Decode = func(d *Decoder, dst reflect.Value, idx int32) error {
		parts, err := decodeMultimodal(d, idx)
		if err != nil {
			return err
		}
		dst.Set(reflect.ValueOf(parts))
		return nil
	}
}

func (d *Engine) compileTaskUpdate(c *Codec) {
	multimodal := d.Compile(reflect.TypeFor[values.Multimodal]())
	c.Metadata = roleMetadata(types.MakeRoleTaskUpdate())
	c.Body = func(g *GraphBuilder) types.SchemaTypeBody {
		progress := g.Node(multimodal)
		artifact := g.Push(types.MakeSchemaTypeBodyRecordType([]types.NamedFieldType{
			field("id", g.Push(types.MakeSchemaTypeBodyStringType())),
			field("parts", g.Node(multimodal)),
			field("append", g.Push(types.MakeSchemaTypeBodyBoolType())),
			field("last", g.Push(types.MakeSchemaTypeBodyBoolType())),
		}))
		return types.MakeSchemaTypeBodyVariantType([]types.VariantCaseType{
			someCase("progress", progress),
			someCase("artifact", artifact),
		})
	}
	c.Encode = func(b *ValBuilder, v reflect.Value) int32 {
		switch u := pointee(v.Interface()).(type) {
		case values.ProgressUpdate:
			return pushVariant(b, progressCase, encodeMultimodal(b, u.Parts))
		case values.ArtifactUpdate:
			id := b.Push(types.MakeSchemaValueNodeStringValue(validUTF8("artifact id", u.ID)))
			parts := encodeMultimodal(b, u.Parts)
			appendFlag := b.Push(types.MakeSchemaValueNodeBoolValue(u.Append))
			last := b.Push(types.MakeSchemaValueNodeBoolValue(u.Last))
			return pushVariant(b, artifactCase, b.Push(types.MakeSchemaValueNodeRecordValue([]int32{id, parts, appendFlag, last})))
		default:
			panic(&EncodeError{Msg: fmt.Sprintf("%v is not a golem.ProgressUpdate or a golem.ArtifactUpdate", v.Interface())})
		}
	}
	c.Decode = func(d *Decoder, dst reflect.Value, idx int32) error {
		which, payload, err := variantPayload(d, idx)
		if err != nil {
			return err
		}
		switch which {
		case progressCase:
			parts, err := decodeMultimodal(d, payload)
			if err != nil {
				return err
			}
			dst.Set(reflect.ValueOf(values.ProgressUpdate{Parts: parts}))
		case artifactCase:
			fields, err := recordFields(d, payload, 4)
			if err != nil {
				return err
			}
			id, err := nodeOf(d, fields[0], types.SchemaValueNodeStringValue)
			if err != nil {
				return err
			}
			parts, err := decodeMultimodal(d, fields[1])
			if err != nil {
				return err
			}
			appendFlag, err := nodeOf(d, fields[2], types.SchemaValueNodeBoolValue)
			if err != nil {
				return err
			}
			last, err := nodeOf(d, fields[3], types.SchemaValueNodeBoolValue)
			if err != nil {
				return err
			}
			dst.Set(reflect.ValueOf(values.ArtifactUpdate{
				ID: id.StringValue(), Parts: parts, Append: appendFlag.BoolValue(), Last: last.BoolValue(),
			}))
		default:
			return fmt.Errorf("task update: unknown case %d", which)
		}
		return nil
	}
}

func optionalString(b *ValBuilder, s string) int32 {
	if s == "" {
		return b.Push(types.MakeSchemaValueNodeOptionValue(witTypes.None[int32]()))
	}
	return b.Push(types.MakeSchemaValueNodeOptionValue(witTypes.Some(b.Push(types.MakeSchemaValueNodeStringValue(validUTF8("part annotation", s))))))
}

func jsonNode(b *ValBuilder, what string, raw json.RawMessage) int32 {
	text := string(raw)
	if err := jsonRef.Validate(core.JsonValue{Value: text}); err != nil {
		panic(&EncodeError{Msg: fmt.Sprintf("%s: %v", what, err)})
	}
	return b.Push(types.MakeSchemaValueNodeJsonValue(text))
}

func encodeMultimodal(b *ValBuilder, parts values.Multimodal) int32 {
	idxs := make([]int32, 0, len(parts))
	for _, part := range parts {
		idxs = append(idxs, encodePart(b, part))
	}
	return b.Push(types.MakeSchemaValueNodeListValue(idxs))
}

func encodePart(b *ValBuilder, part values.Part) int32 {
	var which uint32
	var first int32
	switch p := pointee(part).(type) {
	case values.TextPart:
		which, first = textPartCase, b.Push(types.MakeSchemaValueNodeStringValue(validUTF8("text part", p.Text)))
	case values.BinaryPart:
		which = binaryPartCase
		if p.URL != "" {
			first = pushVariant(b, urlCase, b.Push(types.MakeSchemaValueNodeUrlValue(p.URL)))
		} else {
			first = pushVariant(b, inlineCase, b.Push(types.MakeSchemaValueNodeBinaryValue(types.BinaryValuePayload{
				Bytes:    append([]uint8(nil), p.Data...),
				MimeType: witTypes.None[string](),
			})))
		}
	case values.DataPart:
		which, first = dataPartCase, jsonNode(b, "data part", p.Data)
	default:
		panic(&EncodeError{Msg: fmt.Sprintf("%v is not a golem.TextPart, golem.BinaryPart or golem.DataPart", part)})
	}
	a := part.Annotations()
	metadata := b.Push(types.MakeSchemaValueNodeOptionValue(witTypes.None[int32]()))
	if a.Metadata != nil {
		keys := make([]string, 0, len(a.Metadata))
		for k := range a.Metadata {
			keys = append(keys, k)
		}
		// Encoding is deterministic: these trees are compared on replay.
		slices.Sort(keys)
		entries := make([]types.MapEntry, 0, len(keys))
		for _, k := range keys {
			key := b.Push(types.MakeSchemaValueNodeStringValue(validUTF8("metadata key", k)))
			entries = append(entries, types.MapEntry{Key: key, Value: jsonNode(b, "metadata "+k, a.Metadata[k])})
		}
		metadata = b.Push(types.MakeSchemaValueNodeOptionValue(witTypes.Some(b.Push(types.MakeSchemaValueNodeMapValue(entries)))))
	}
	record := b.Push(types.MakeSchemaValueNodeRecordValue([]int32{
		first, optionalString(b, a.MediaType), optionalString(b, a.Filename), metadata,
	}))
	return pushVariant(b, which, record)
}

func nodeOf(d *Decoder, idx int32, tag uint8) (types.SchemaValueNode, error) {
	n, err := d.Node(idx)
	if err != nil {
		return n, err
	}
	if n.Tag() != tag {
		return n, fmt.Errorf("standard multimodal: unexpected value node (tag %d, want %d)", n.Tag(), tag)
	}
	return n, nil
}

func variantPayload(d *Decoder, idx int32) (uint32, int32, error) {
	n, err := nodeOf(d, idx, types.SchemaValueNodeVariantValue)
	if err != nil {
		return 0, 0, err
	}
	v := n.VariantValue()
	if v.Payload.IsNone() {
		return 0, 0, fmt.Errorf("standard multimodal: case %d carries no payload", v.Case)
	}
	return v.Case, v.Payload.Some(), nil
}

func recordFields(d *Decoder, idx int32, count int) ([]int32, error) {
	n, err := nodeOf(d, idx, types.SchemaValueNodeRecordValue)
	if err != nil {
		return nil, err
	}
	fields := n.RecordValue()
	if len(fields) != count {
		return nil, fmt.Errorf("standard multimodal: record has %d fields, want %d", len(fields), count)
	}
	return fields, nil
}

func optionalStringOf(d *Decoder, idx int32) (string, error) {
	n, err := nodeOf(d, idx, types.SchemaValueNodeOptionValue)
	if err != nil || n.OptionValue().IsNone() {
		return "", err
	}
	s, err := nodeOf(d, n.OptionValue().Some(), types.SchemaValueNodeStringValue)
	return s.StringValue(), err
}

func jsonOf(d *Decoder, idx int32) (json.RawMessage, error) {
	n, err := nodeOf(d, idx, types.SchemaValueNodeJsonValue)
	if err != nil {
		return nil, err
	}
	if err := jsonRef.Validate(core.JsonValue{Value: n.JsonValue()}); err != nil {
		return nil, err
	}
	return json.RawMessage(n.JsonValue()), nil
}

func decodeMultimodal(d *Decoder, idx int32) (values.Multimodal, error) {
	n, err := nodeOf(d, idx, types.SchemaValueNodeListValue)
	if err != nil {
		return nil, err
	}
	parts := make(values.Multimodal, 0, len(n.ListValue()))
	for i, child := range n.ListValue() {
		part, err := decodePart(d, child)
		if err != nil {
			return nil, fmt.Errorf("part %d: %w", i, err)
		}
		parts = append(parts, part)
	}
	return parts, nil
}

func decodePart(d *Decoder, idx int32) (values.Part, error) {
	which, payload, err := variantPayload(d, idx)
	if err != nil {
		return nil, err
	}
	fields, err := recordFields(d, payload, 4)
	if err != nil {
		return nil, err
	}
	var a values.PartAnnotations
	if a.MediaType, err = optionalStringOf(d, fields[1]); err != nil {
		return nil, err
	}
	if a.Filename, err = optionalStringOf(d, fields[2]); err != nil {
		return nil, err
	}
	metadata, err := nodeOf(d, fields[3], types.SchemaValueNodeOptionValue)
	if err != nil {
		return nil, err
	}
	if metadata.OptionValue().IsSome() {
		entries, err := nodeOf(d, metadata.OptionValue().Some(), types.SchemaValueNodeMapValue)
		if err != nil {
			return nil, err
		}
		a.Metadata = map[string]json.RawMessage{}
		for _, e := range entries.MapValue() {
			key, err := nodeOf(d, e.Key, types.SchemaValueNodeStringValue)
			if err != nil {
				return nil, err
			}
			if a.Metadata[key.StringValue()], err = jsonOf(d, e.Value); err != nil {
				return nil, err
			}
		}
	}
	switch which {
	case textPartCase:
		text, err := nodeOf(d, fields[0], types.SchemaValueNodeStringValue)
		return values.TextPart{Text: text.StringValue(), PartAnnotations: a}, err
	case binaryPartCase:
		content, payload, err := variantPayload(d, fields[0])
		if err != nil {
			return nil, err
		}
		if content == urlCase {
			url, err := nodeOf(d, payload, types.SchemaValueNodeUrlValue)
			return values.BinaryPart{URL: url.UrlValue(), PartAnnotations: a}, err
		}
		data, err := nodeOf(d, payload, types.SchemaValueNodeBinaryValue)
		if err != nil {
			return nil, err
		}
		return values.BinaryPart{Data: append([]byte{}, data.BinaryValue().Bytes...), PartAnnotations: a}, nil
	case dataPartCase:
		data, err := jsonOf(d, fields[0])
		return values.DataPart{Data: data, PartAnnotations: a}, err
	default:
		return nil, fmt.Errorf("standard multimodal: unknown part case %d", which)
	}
}

// pointee returns the value that a non-nil pointer points to, and any other
// value unchanged, so that a pointer to a part or task update encodes as the
// value itself.
func pointee(value any) any {
	if v := reflect.ValueOf(value); v.Kind() == reflect.Pointer && !v.IsNil() {
		return v.Elem().Interface()
	}
	return value
}
