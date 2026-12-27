package reflection

import (
	"io"
	"strings"
	"time"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

func reflectedToolInvocation[O any](ops link.InvocationOps, name string, path []string, result *link.ToolResultDecoder, decode func(witTypes.Option[types.TypedSchemaValue]) (O, error)) *golem.Invocation[O] {
	path = append([]string(nil), path...)
	return golem.NewToolInvocation(ops, strings.Join(path, "."), result, decode, func(e types.RpcError) error { return link.ToolCallError(name, path, e) })
}

// Trigger accepts independent tool work, with optional stdin. Outputs are discarded.
func (c *ToolClient) Trigger(path []string, args map[string]any, stdin io.Reader) (*golem.Invocation[any], error) {
	return c.admit(path, args, stdin, nil)
}

// Schedule accepts tool work without stdin, no earlier than at.
func (c *ToolClient) Schedule(at time.Time, path []string, args map[string]any) (*golem.Invocation[any], error) {
	return c.admit(path, args, nil, &at)
}

func (c *ToolClient) admit(path []string, args map[string]any, stdin io.Reader, at *time.Time) (*golem.Invocation[any], error) {
	cmd, err := c.command(path)
	if err != nil {
		return nil, err
	}
	input, err := cmd.pack(args)
	if err != nil {
		return nil, err
	}
	if body := cmd.node().Body.Some(); body.Stdin.IsSome() && body.Stdin.Some().Required && stdin == nil && at == nil {
		return nil, &tool.CallError{Tool: c.tool.Name(), CommandPath: path, Kind: tool.CallInvalidInput, Message: "the command requires standard input"}
	}
	ops, err := link.AdmitToolCall(c.tool.Name(), path, input, stdin, at)
	if err != nil {
		return nil, err
	}
	return reflectedToolInvocation(ops, c.tool.Name(), path, c.expectedResult(cmd), cmd.resultDecoder(c.tool.Name(), path)), nil
}

// Invocation reconstructs observation using the discovered command's decoder.
func (c *ToolClient) Invocation(path []string, id golem.InvocationID) (*golem.Invocation[any], error) {
	cmd, err := c.command(path)
	if err != nil {
		return nil, err
	}
	return reflectedToolInvocation(golem.InvocationOpsForID(id), c.tool.Name(), path, c.expectedResult(cmd), cmd.resultDecoder(c.tool.Name(), path)), nil
}

// expectedResult is the declared result of cmd, which its handles share.
func (c *ToolClient) expectedResult(cmd Command) *link.ToolResultDecoder {
	c.resultsMu.Lock()
	defer c.resultsMu.Unlock()
	result, found := c.results[cmd.index]
	if !found {
		result = link.NewToolResultDecoder(func() witTypes.Option[types.SchemaGraph] {
			declared := cmd.node().Body.Some().Result
			if declared.IsNone() {
				return witTypes.None[types.SchemaGraph]()
			}
			graph := cmd.witGraph
			graph.Root = declared.Some().Type
			return witTypes.Some(graph)
		})
		c.results[cmd.index] = result
	}
	return result
}

func (c Command) resultDecoder(name string, path []string) func(witTypes.Option[types.TypedSchemaValue]) (any, error) {
	output := c.Output()
	path = append([]string(nil), path...)
	return func(res witTypes.Option[types.TypedSchemaValue]) (any, error) {
		ref, declared := output.Get()
		if res.IsNone() {
			if declared {
				return nil, &tool.CallError{Tool: name, CommandPath: path, Kind: tool.CallInvalidResult, Message: "the command returned nothing but declares a result"}
			}
			return nil, nil
		}
		return witschema.DecodeOwned(res.Some().Value, func() (any, error) {
			if !declared {
				return nil, &tool.CallError{Tool: name, CommandPath: path, Kind: tool.CallInvalidResult, Message: "the command returned a value but declares none"}
			}
			v, err := witschema.ValueToCore(res.Some().Value)
			if err == nil {
				var unpacked any
				unpacked, err = ref.UnpackJSON(v)
				if err == nil {
					return unpacked, nil
				}
			}
			return nil, &tool.CallError{Tool: name, CommandPath: path, Kind: tool.CallInvalidResult, Message: err.Error()}
		})
	}
}

func dynamicToolResult(res witTypes.Option[types.TypedSchemaValue]) (golem.Option[golem.TypedValue], error) {
	if res.IsNone() {
		return golem.None[golem.TypedValue](), nil
	}
	return golem.Some(link.TypedValue(res.Some()).(golem.TypedValue)), nil
}

// Trigger accepts independent tool work with an already-packed input.
func (c *DynamicToolClient) Trigger(path []string, input golem.TypedValue, stdin io.Reader) (*golem.Invocation[golem.Option[golem.TypedValue]], error) {
	return c.admit(path, input, stdin, nil)
}

// Schedule accepts independent tool work without stdin.
func (c *DynamicToolClient) Schedule(at time.Time, path []string, input golem.TypedValue) (*golem.Invocation[golem.Option[golem.TypedValue]], error) {
	return c.admit(path, input, nil, &at)
}

func (c *DynamicToolClient) admit(path []string, input golem.TypedValue, stdin io.Reader, at *time.Time) (*golem.Invocation[golem.Option[golem.TypedValue]], error) {
	wire := link.TypedValueWit(input)
	if err := engine.CheckCardsPresent(wire.Value); err != nil {
		return nil, err
	}
	ops, err := link.AdmitToolCall(c.toolName, path, wire, stdin, at)
	if err != nil {
		return nil, err
	}
	engine.MarkCardsSent(wire.Value.ValueNodes)
	return reflectedToolInvocation(ops, c.toolName, path, nil, dynamicToolResult), nil
}

// Invocation reconstructs observation without admitting more work.
func (c *DynamicToolClient) Invocation(path []string, id golem.InvocationID) *golem.Invocation[golem.Option[golem.TypedValue]] {
	return reflectedToolInvocation(golem.InvocationOpsForID(id), c.toolName, path, nil, dynamicToolResult)
}
