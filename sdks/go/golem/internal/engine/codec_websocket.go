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

	"github.com/golemcloud/golem/sdks/go/core/values"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// The WebSocket message is the variant text(string) | binary(binary) marked
// with this role, as golem-schema's websocket_message module defines it.
const webSocketMessageRole = "web-socket-message"

const (
	textMessageCase   = 0
	binaryMessageCase = 1
)

func compileWebSocketMessage(c *Codec) {
	c.Metadata = roleMetadata(types.MakeRoleOther(webSocketMessageRole))
	c.Body = func(g *GraphBuilder) types.SchemaTypeBody {
		return types.MakeSchemaTypeBodyVariantType([]types.VariantCaseType{
			someCase("text", g.Push(types.MakeSchemaTypeBodyStringType())),
			someCase("binary", g.Push(types.MakeSchemaTypeBodyBinaryType(types.BinaryRestrictions{
				MimeTypes: witTypes.None[[]string](),
				MinBytes:  witTypes.None[uint32](),
				MaxBytes:  witTypes.None[uint32](),
			}))),
		})
	}
	c.Encode = func(b *ValBuilder, v reflect.Value) int32 {
		m := v.Interface().(values.WebSocketMessage)
		if m.IsText() {
			return pushVariant(b, textMessageCase, b.Push(types.MakeSchemaValueNodeStringValue(validUTF8("WebSocket text message", m.Text()))))
		}
		return pushVariant(b, binaryMessageCase, b.Push(types.MakeSchemaValueNodeBinaryValue(types.BinaryValuePayload{
			Bytes:    append([]uint8(nil), m.Bytes()...),
			MimeType: witTypes.None[string](),
		})))
	}
	c.Decode = func(d *Decoder, dst reflect.Value, idx int32) error {
		n, err := d.Node(idx)
		if err != nil {
			return err
		}
		if n.Tag() != types.SchemaValueNodeVariantValue || n.VariantValue().Payload.IsNone() {
			return fmt.Errorf("WebSocket message: unexpected value node (tag %d)", n.Tag())
		}
		message := n.VariantValue()
		payload, err := d.Node(message.Payload.Some())
		if err != nil {
			return err
		}
		switch {
		case message.Case == textMessageCase && payload.Tag() == types.SchemaValueNodeStringValue:
			dst.Set(reflect.ValueOf(values.TextMessage(payload.StringValue())))
		case message.Case == binaryMessageCase && payload.Tag() == types.SchemaValueNodeBinaryValue:
			dst.Set(reflect.ValueOf(values.BinaryMessage(append([]byte{}, payload.BinaryValue().Bytes...))))
		default:
			return fmt.Errorf("WebSocket message: case %d with value tag %d", message.Case, payload.Tag())
		}
		return nil
	}
}
