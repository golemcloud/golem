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
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/core/values"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
)

func TestWebSocketMessageRoundTripsWithItsKind(t *testing.T) {
	for _, message := range []WebSocketMessage{
		values.TextMessage("hello"),
		values.TextMessage(""),
		values.BinaryMessage([]byte{0, 159, 255}),
		values.BinaryMessage([]byte{}),
		values.BinaryMessage([]byte("valid utf-8")),
	} {
		assertRoundTrip(t, "WebSocket message", message)
	}
}

func TestWebSocketMessagePublishesItsRole(t *testing.T) {
	g := engine.GraphBuilder{E: defs.Engine}
	root := g.Node(defs.Compile(reflect.TypeFor[WebSocketMessage]()))
	graph := g.Build()
	message := graph.TypeNodes[root]
	if role := message.Metadata.Role.Some().Other(); role != "web-socket-message" {
		t.Fatalf("role %q", role)
	}
	cases := message.Body.VariantType()
	if len(cases) != 2 || cases[0].Name != "text" || cases[1].Name != "binary" {
		t.Fatalf("cases %+v", cases)
	}
}
