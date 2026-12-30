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

package tool

import (
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	toolExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_tool_guest"
	mwExports "github.com/golemcloud/golem/sdks/go/golem/internal/exports/export_golem_tool_tool_middleware_guest"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	toolCommon "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_common"
	underlying "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_underlying"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
	"io"
)

// The exports. The golem package answers them for a component that never
// imports this package; importing it installs the registry below in their
// place.

// tools holds the registered tool definitions, keyed by the tool's name (its
// root command name). It is filled at registration time, before the component
// is invoked, so it needs no locking for the same reason the agent definitions
// do not.
type toolRegistry struct {
	order  []string
	byName map[string]*toolEntry
	// remote holds the tools declared only to be called, so a name is not
	// declared twice across both kinds.
	remote map[string]*toolEntry
	// Middleware is registered alongside tools: a component may export both.
	middlewareOrder   []string
	middlewaresByName map[string]*middlewareEntry
}

func newToolRegistry() *toolRegistry {
	return &toolRegistry{
		byName:            map[string]*toolEntry{},
		remote:            map[string]*toolEntry{},
		middlewaresByName: map[string]*middlewareEntry{},
	}
}

// discoverMiddlewares derives every registered middleware's metadata.
func (r *toolRegistry) discoverMiddlewares(d *definitions) ([]toolCommon.ToolMiddleware, bool) {
	out := make([]toolCommon.ToolMiddleware, 0, len(r.middlewareOrder))
	ok := true
	for _, name := range r.middlewareOrder {
		m, built := d.buildToolMiddleware(r.middlewaresByName[name])
		if !built {
			ok = false
		}
		out = append(out, m)
	}
	return out, ok
}

func (r *toolRegistry) getMiddleware(name string) (*middlewareEntry, bool) {
	e, ok := r.middlewaresByName[name]
	return e, ok
}

// toolDefs is the process-wide tool registry, mirroring defs for agents.
var toolDefs = newToolRegistry()

// discover derives every registered tool's metadata, collecting problems on d
// the same way agent discovery does. It reads the registry without mutating it,
// so it is idempotent.
func (r *toolRegistry) discover(d *definitions) ([]toolCommon.Tool, bool) {
	out := make([]toolCommon.Tool, 0, len(r.order))
	ok := true
	for _, name := range r.order {
		tool, built := d.buildTool(r.byName[name])
		if !built {
			ok = false
		}
		out = append(out, tool)
	}
	return out, ok
}

func (r *toolRegistry) get(name string) (*toolEntry, bool) {
	e, ok := r.byName[name]
	return e, ok
}

func init() {
	link.DiscoverTools = func() {
		toolDefs.discover(defs)
		toolDefs.discoverMiddlewares(defs)
	}
	link.StartToolCall = func(
		name string, path []string, input types.TypedSchemaValue, stdin io.Reader, streams any, dynamic bool,
		finish func(witTypes.Option[types.TypedSchemaValue]) (any, error),
	) (any, error) {
		call, err := startToolCall(name, path, input, stdin, streams.(Streams))
		if err != nil {
			return nil, err
		}
		done := func(c toolCall) (any, error) {
			res, rpcErr := c.wait()
			if rpcErr != nil {
				return nil, toolCallErrorFromWit(name, path, *rpcErr)
			}
			if res.IsNone() {
				return finish(res)
			}
			return witschema.DecodeOwned(res.Some().Value, func() (any, error) {
				return finish(res)
			})
		}
		if dynamic {
			return newInvocation(call, func(c toolCall) (golem.Option[golem.TypedValue], error) {
				out, err := done(c)
				if err != nil {
					return golem.None[golem.TypedValue](), err
				}
				return out.(golem.Option[golem.TypedValue]), nil
			}), nil
		}
		return newInvocation(call, done), nil
	}
	link.ToolMetadata = func(m any) (string, toolCommon.Tool) { return m.(Metadata).name, m.(Metadata).wit }

	toolExports.Exports.DiscoverTools = func() witTypes.Result[[]toolCommon.Tool, types.ToolError] {
		tools, ok := toolDefs.discover(defs)
		if !ok {
			return witTypes.Err[[]toolCommon.Tool](toolDefinitionError(defs))
		}
		return witTypes.Ok[[]toolCommon.Tool, types.ToolError](tools)
	}

	toolExports.Exports.GetTool = func(name string) witTypes.Result[toolCommon.Tool, types.ToolError] {
		e, ok := toolDefs.get(name)
		if !ok {
			return witTypes.Err[toolCommon.Tool](types.MakeToolErrorInvalidToolName(name))
		}
		tool, built := defs.buildTool(e)
		if !built {
			return witTypes.Err[toolCommon.Tool](toolDefinitionError(defs))
		}
		return witTypes.Ok[toolCommon.Tool, types.ToolError](tool)
	}

	toolExports.Exports.Invoke = func(
		toolName string,
		commandPath []string,
		input types.TypedSchemaValue,
		stdin toolExports.Stdin,
		stdout toolExports.Stdout,
		stderr toolExports.Stderr,
	) witTypes.Result[toolCommon.InvocationResult, types.ToolError] {
		// The input's cards are this component's: the ones no decode took or
		// call sent go back to the host however the invocation ends.
		defer engine.ReleaseCardsIn(input.Value.ValueNodes, link.ReleaseCard)
		e, ok := toolDefs.get(toolName)
		if !ok {
			return witTypes.Err[toolCommon.InvocationResult](types.MakeToolErrorInvalidToolName(toolName))
		}
		caller, end := currentCaller()
		defer end(false)
		result := defs.invokeCommand(e, commandPath, input, newToolStdin(stdin),
			hostOutputs{stdout: hostOutput(stdout), stderr: hostOutput(toolExports.Stderr(stderr))},
			caller)
		end(returnsStream(result))
		return result
	}

	mwExports.Exports.DiscoverToolMiddlewares = func() witTypes.Result[[]toolCommon.ToolMiddleware, types.ToolError] {
		found, ok := toolDefs.discoverMiddlewares(defs)
		if !ok {
			return witTypes.Err[[]toolCommon.ToolMiddleware](toolDefinitionError(defs))
		}
		return witTypes.Ok[[]toolCommon.ToolMiddleware, types.ToolError](found)
	}

	mwExports.Exports.GetToolMiddleware = func(name string) witTypes.Result[toolCommon.ToolMiddleware, types.ToolError] {
		e, ok := toolDefs.getMiddleware(name)
		if !ok {
			return witTypes.Err[toolCommon.ToolMiddleware](types.MakeToolErrorInvalidToolName(name))
		}
		m, built := defs.buildToolMiddleware(e)
		if !built {
			return witTypes.Err[toolCommon.ToolMiddleware](toolDefinitionError(defs))
		}
		return witTypes.Ok[toolCommon.ToolMiddleware, types.ToolError](m)
	}

	mwExports.Exports.InvokeToolMiddleware = func(
		middlewareName string,
		toolName string,
		toolMetadata toolCommon.Tool,
		parameters types.TypedSchemaValue,
		commandPath []string,
		input types.TypedSchemaValue,
		stdin mwExports.Stdin,
		stdout mwExports.Stdout,
		stderr mwExports.Stderr,
		wrapped *underlying.UnderlyingTool,
	) witTypes.Result[toolCommon.InvocationResult, types.ToolError] {
		// The input's cards are this component's: the ones no decode took or
		// call sent go back to the host however the invocation ends.
		defer engine.ReleaseCardsIn(input.Value.ValueNodes, link.ReleaseCard)
		caller, end := currentCaller()
		defer end(false)
		result := defs.invokeMiddleware(middlewareName, &middlewareInvocation{
			toolName:    toolName,
			tool:        toolMetadata,
			parameters:  typedValue(parameters),
			commandPath: commandPath,
			input:       input,
			stdin:       newToolStdin(toolExports.Stdin(stdin)),
			stdout:      newToolOutput("stdout", hostOutput(toolExports.Stdout(stdout))),
			stderr:      newToolOutput("stderr", hostOutput(toolExports.Stderr(stderr))),
			caller:      caller,
			under:       newUnderlyingLayer(wrapped),
		})
		end(returnsStream(result))
		return result
	}
}

// returnsStream reports whether a tool result returns a stream: a value that
// holds one, or a standard output stream. Its producer runs after the call.
func returnsStream(result witTypes.Result[toolCommon.InvocationResult, types.ToolError]) bool {
	if !result.IsOk() {
		return false
	}
	ok := result.Ok()
	if ok.Stdout.IsSome() || ok.Stderr.IsSome() {
		return true
	}
	return ok.Result.IsSome() && engine.HoldsStream(ok.Result.Some().Value.ValueNodes)
}

// Context is the per-invocation context handed to a command handler. The
// arguments and standard input arrive in the argument struct; the context says
// which command is running and who called it.
type Context struct {
	invocationContext
	tool string
	path []string
}

// Caller says who caused the running invocation. The host is asked on the first
// call, and the answer is kept for the rest of the invocation.
func (c *Context) Caller() golem.Caller {
	if c.invocationContext == nil {
		return golem.AnonymousCaller()
	}
	return c.invocationContext.Caller()
}

// Tool returns the name of the tool being invoked.
func (c *Context) Tool() string { return c.tool }

// CommandPath returns the path of the command being invoked, from the tool's
// root; empty means the root command's own body.
func (c *Context) CommandPath() []string { return append([]string(nil), c.path...) }

// OutputContext is the context handed to a command declared with
// OutputCommand, which also carries its outputs.
type OutputContext struct {
	Context
	stdout, stderr *Output
}

// Stdout returns the command's standard output. The stream is finished when
// the handler succeeds and failed when it returns an error or panics.
func (c *OutputContext) Stdout() *Output { return c.stdout }

// Stderr returns the command's standard error, finished and failed like
// Stdout. Bytes on it do not mean the command failed.
func (c *OutputContext) Stderr() *Output { return c.stderr }

// toolDefinitionError reports a broken tool declaration. The WIT has no variant
// for "this component's own metadata is wrong"; invalid-result is the closest,
// and is what the TypeScript SDK uses for the same case. custom-error would not
// do: its name field is the tool's own declared error case, and a definition
// failure is not one of those.
func toolDefinitionError(d *definitions) types.ToolError {
	return types.MakeToolErrorInvalidResult("tool definition errors:\n" + engine.AllErrors(d.Errs))
}
