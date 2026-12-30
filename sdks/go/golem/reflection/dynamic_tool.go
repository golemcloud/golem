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

package reflection

import (
	"io"

	core "github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

// DynamicToolClient invokes a tool by name and command path, with values the
// caller packed itself. A result is the bare schema value, without its schema:
// discover the tool with [DiscoverTool] and read the value with the Output of
// its [Command].
type DynamicToolClient struct {
	toolName string
}

// ToolName returns the tool this client is bound to.
func (c *DynamicToolClient) ToolName() string { return c.toolName }

// Call runs a command with an already-packed input and returns the bare value
// of its result, none for a command that produces nothing. Interpreting the
// value takes the discovered tool; see [DynamicToolClient].
func (c *DynamicToolClient) Call(path []string, input golem.TypedValue) (golem.Option[core.SchemaValue], error) {
	inv, err := c.Start(path, input, nil, tool.Streams{})
	if err != nil {
		return golem.None[core.SchemaValue](), err
	}
	return inv.Wait()
}

// Start starts a command with an already-packed input and the given standard
// input, which may be nil, requesting the outputs streams selects. The host
// refuses a request that does not match what the command declares. The result
// is a bare value, as for [DynamicToolClient.Call].
//
// A permission card in input moves to the host when the call starts: sending
// the same value again fails with [golem.ErrPermissionCardTaken].
func (c *DynamicToolClient) Start(path []string, input golem.TypedValue, stdin io.Reader, streams tool.Streams) (*tool.Invocation[golem.Option[core.SchemaValue]], error) {
	wire := link.TypedValueWit(input)
	if err := engine.CheckCardsPresent(wire.Value); err != nil {
		return nil, err
	}
	decode := dynamicToolResult(c.toolName, path)
	inv, err := link.StartToolCall(c.toolName, path, wire, stdin, streams, true,
		func(res witTypes.Option[types.SchemaValueTree]) (any, error) { return decode(res) })
	if err != nil {
		return nil, err
	}
	// The host took the input's cards: the same value cannot be sent again.
	engine.MarkCardsSent(wire.Value.ValueNodes)
	return inv.(*tool.Invocation[golem.Option[core.SchemaValue]]), nil
}

// Bind connects to the discovered tool. Nothing is checked until a call: the
// tool is looked up by name when a command is invoked.
func (r Tool) Bind() *ToolClient {
	return &ToolClient{tool: r}
}

// BindTool binds a tool by name without retaining its metadata. Nothing is
// checked until a call; it panics on an empty name.
func BindTool(toolName string) *DynamicToolClient {
	if toolName == "" {
		panic("golem: BindTool requires a tool name")
	}
	return &DynamicToolClient{toolName: toolName}
}
