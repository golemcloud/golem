package reflection

import (
	"io"
	"slices"
	"strings"
	"time"

	core "github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

func reflectedToolInvocation[O any](ops link.InvocationOps, name string, path []string, decode func(witTypes.Option[types.SchemaValueTree]) (O, error)) *golem.Invocation[O] {
	path = slices.Clone(path)
	return golem.NewToolInvocation(ops, strings.Join(path, "."), decode, func(e types.RpcError) error { return link.ToolCallError(name, path, e) })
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
	return reflectedToolInvocation(ops, c.tool.Name(), path, cmd.resultDecoder(c.tool.Name(), path)), nil
}

// Invocation reconstructs observation using the discovered command's decoder.
func (c *ToolClient) Invocation(path []string, id golem.InvocationID) (*golem.Invocation[any], error) {
	cmd, err := c.command(path)
	if err != nil {
		return nil, err
	}
	return reflectedToolInvocation(golem.InvocationOpsForID(id), c.tool.Name(), path, cmd.resultDecoder(c.tool.Name(), path)), nil
}

// resultDecoder reads a result against the discovered command, and gives the
// capabilities of a value it refuses back to the host.
func (c Command) resultDecoder(name string, path []string) func(witTypes.Option[types.SchemaValueTree]) (any, error) {
	output := c.Output()
	return func(res witTypes.Option[types.SchemaValueTree]) (any, error) {
		out, declared := output.Get()
		if res.IsNone() {
			if declared {
				return nil, toolProtocolError(name, path, "the command returned nothing but declares a result")
			}
			return nil, nil
		}
		return witschema.DecodeOwned(res.Some(), func() (any, error) {
			if !declared {
				return nil, toolProtocolError(name, path, "the command returned a value but declares none")
			}
			value, err := witschema.ValueToCore(res.Some())
			if err == nil {
				var unpacked any
				unpacked, err = out.UnpackJSON(value)
				if err == nil {
					return unpacked, nil
				}
			}
			return nil, toolProtocolError(name, path, "the command returned an undecodable value: "+err.Error())
		})
	}
}

// toolProtocolError is a result the call cannot read, reported as typed calls
// report it.
func toolProtocolError(name string, path []string, message string) error {
	return &tool.CallError{Tool: name, CommandPath: slices.Clone(path), Kind: tool.CallProtocolError, Message: message}
}

// dynamicToolResult reads a command's result into the schema model.
func dynamicToolResult(name string, path []string) func(witTypes.Option[types.SchemaValueTree]) (golem.Option[core.SchemaValue], error) {
	return func(res witTypes.Option[types.SchemaValueTree]) (golem.Option[core.SchemaValue], error) {
		if res.IsNone() {
			return golem.None[core.SchemaValue](), nil
		}
		return witschema.DecodeOwned(res.Some(), func() (golem.Option[core.SchemaValue], error) {
			value, err := witschema.ValueToCore(res.Some())
			if err != nil {
				return golem.None[core.SchemaValue](), toolProtocolError(name, path, "the command returned an unreadable result: "+err.Error())
			}
			return golem.Some(value), nil
		})
	}
}

// Trigger accepts independent tool work with an already-packed input.
// The invocation's result is a bare value, as for [DynamicToolClient.Call].
func (c *DynamicToolClient) Trigger(path []string, input golem.TypedValue, stdin io.Reader) (*golem.Invocation[golem.Option[core.SchemaValue]], error) {
	return c.admit(path, input, stdin, nil)
}

// Schedule accepts independent tool work without stdin. The
// invocation's result is a bare value, as for [DynamicToolClient.Call].
func (c *DynamicToolClient) Schedule(at time.Time, path []string, input golem.TypedValue) (*golem.Invocation[golem.Option[core.SchemaValue]], error) {
	return c.admit(path, input, nil, &at)
}

func (c *DynamicToolClient) admit(path []string, input golem.TypedValue, stdin io.Reader, at *time.Time) (*golem.Invocation[golem.Option[core.SchemaValue]], error) {
	wire := link.TypedValueWit(input)
	if err := engine.CheckCardsPresent(wire.Value); err != nil {
		return nil, err
	}
	ops, err := link.AdmitToolCall(c.toolName, path, wire, stdin, at)
	if err != nil {
		return nil, err
	}
	engine.MarkCardsSent(wire.Value.ValueNodes)
	return reflectedToolInvocation(ops, c.toolName, path, dynamicToolResult(c.toolName, path)), nil
}

// Invocation reconstructs observation without admitting more
// work. Its result is a bare value, as for [DynamicToolClient.Call].
func (c *DynamicToolClient) Invocation(path []string, id golem.InvocationID) *golem.Invocation[golem.Option[core.SchemaValue]] {
	return reflectedToolInvocation(golem.InvocationOpsForID(id), c.toolName, path, dynamicToolResult(c.toolName, path))
}
