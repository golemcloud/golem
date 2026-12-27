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

package link

import (
	"sync"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// ToolResultDecoder is the result that a client expects of one tool command.
// All handles of the command share it, so its schema crosses the component
// boundary once, when a handle first awaits a result.
type ToolResultDecoder struct {
	// Expected returns the declared result, none for a command that declares
	// none.
	Expected func() witTypes.Option[types.SchemaGraph]

	// resource holds the host's decoder, once a handle needed it. Its type is
	// any so that a native link does not reach the generated resource.
	once     sync.Once //nolint:unused // used by the wasip1 build
	resource any       //nolint:unused // used by the wasip1 build
}

// NewToolResultDecoder is the decoder of the result that expected builds, on
// first use.
func NewToolResultDecoder(expected func() witTypes.Option[types.SchemaGraph]) *ToolResultDecoder {
	return &ToolResultDecoder{Expected: sync.OnceValue(expected)}
}

// Typed gives a value that the host accepted for d its declared schema back.
// It returns false for a value of a command that declares no result.
func (d *ToolResultDecoder) Typed(value witTypes.Option[types.SchemaValueTree]) (witTypes.Option[types.TypedSchemaValue], bool) {
	if value.IsNone() {
		return witTypes.None[types.TypedSchemaValue](), true
	}
	expected := d.Expected()
	if expected.IsNone() {
		return witTypes.None[types.TypedSchemaValue](), false
	}
	return witTypes.Some(types.TypedSchemaValue{Graph: expected.Some(), Value: value.Some()}), true
}
