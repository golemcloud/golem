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
	"context"
	"errors"
	"fmt"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"reflect"
	"strings"
	"testing"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	toolCommon "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_common"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

type NotFoundPayload struct{ Name string }

type LookupArgs struct{ Name string }

// declareLookup registers a command with two declared failures: one carrying a
// payload and one carrying none.
type Lookup struct{}

func declareLookup(r *toolRegistry, d *definitions) (*Command[Lookup, LookupArgs, string], *ErrorCase[NotFoundPayload, Lookup]) {
	def := defineToolInto[Lookup](r, d, "lookup", Spec{Version: "1.0.0"}, false)
	notFound := DefineToolError[NotFoundPayload](def, "not-found", ErrorSpec{
		Kind: UsageError, ExitCode: 2, Summary: "no such name",
	})
	offline := DefineToolError[golem.Unit](def, "offline", ErrorSpec{
		Kind: RuntimeError, ExitCode: 69, Summary: "the directory is unreachable",
	})
	unlisted := DefineToolError[golem.Unit](def, "unlisted", ErrorSpec{Kind: RuntimeError})

	cmd := def.Body[LookupArgs, string](func(a *LookupArgs, s *CommandSpec) {
		s.Positional(&a.Name)
		s.Raises(notFound, offline)
	})
	_ = cmd.Handle(func(_ *Context, in LookupArgs) (string, error) {
		switch in.Name {
		case "missing":
			return "", notFound.New(NotFoundPayload(in))
		case "offline":
			return "", offline.New(golem.Unit{})
		case "unlisted":
			return "", unlisted.New(golem.Unit{})
		case "raised-by-panic":
			panic(offline.New(golem.Unit{}))
		case "boom":
			panic("something went wrong")
		case "cancelled":
			return "", fmt.Errorf("stopped: %w", context.Canceled)
		}
		return "found " + in.Name, nil
	})
	return cmd, notFound
}

// buildToolFor registers a tool on an isolated definition set and derives its
// metadata, so each test sees only its own declarations.
func buildToolFor(t *testing.T, declare func(r *toolRegistry, d *definitions)) (toolCommon.Tool, *toolRegistry, *definitions) {
	t.Helper()
	r, d := newToolRegistry(), newDefinitions()
	declare(r, d)
	tools, ok := r.discover(d)
	if !ok {
		t.Fatalf("tool discovery failed: %s", engine.AllErrors(d.Errs))
	}
	if len(tools) != 1 {
		t.Fatalf("discovered %d tools, want 1", len(tools))
	}
	return tools[0], r, d
}

// encodeArgs renders arguments the way a typed caller sends them.
func encodeArgs[A any](t *testing.T, ce *commandEntry, fill func(*A)) types.TypedSchemaValue {
	t.Helper()
	l, ok := ce.resolve()
	if !ok {
		t.Fatalf("command %s is not well-defined: %s", ce.label(), engine.AllErrors(ce.node.entry.d.Errs))
	}
	args := reflect.New(ce.argsType).Elem()
	args.Set(l.defaults)
	fill(args.Addr().Interface().(*A))
	input, _ := l.encode(ce.node.entry.d, args)
	return input
}

// TestDeclaredErrorsAreInTheCommandContract — the failures are published with
// the command, so a caller can branch on them without parsing a message.
func TestDeclaredErrorsAreInTheCommandContract(t *testing.T) {
	tool, _, _ := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })
	body := tool.Commands.Nodes[0].Body.Some()

	if len(body.Errors) != 2 {
		t.Fatalf("command publishes %d errors, want 2", len(body.Errors))
	}
	byName := map[string]toolCommon.ErrorCase{}
	for _, e := range body.Errors {
		byName[e.Name] = e
	}

	notFound := byName["not-found"]
	if notFound.Kind != uint8(UsageError) || notFound.ExitCode != 2 {
		t.Errorf("not-found is kind %d exit %d, want usage/2", notFound.Kind, notFound.ExitCode)
	}
	if notFound.Payload.IsNone() {
		t.Fatal("not-found lost its payload type")
	}
	if tag := tool.Schema.TypeNodes[notFound.Payload.Some()].Body.Tag(); tag != types.SchemaTypeBodyRecordType {
		t.Errorf("not-found payload tag %d, want record", tag)
	}

	// A Unit payload means the case carries nothing, not a record with no fields.
	if !byName["offline"].Payload.IsNone() {
		t.Error("offline gained a payload it never declared")
	}
	// Declaring an error case does not publish it; only Raises does.
	if _, listed := byName["unlisted"]; listed {
		t.Error("an error case the command never listed reached its contract")
	}
}

type ExitProbe struct{}

type ExitProbeArgs struct{}

// TestAnErrorCaseWithoutAnExitCodeExitsWithOne — exit code 0 means success, so
// an ErrorSpec that leaves ExitCode out publishes 1; a code that is set stays.
func TestAnErrorCaseWithoutAnExitCodeExitsWithOne(t *testing.T) {
	tool, _, _ := buildToolFor(t, func(r *toolRegistry, d *definitions) {
		def := defineToolInto[ExitProbe](r, d, "exit-probe", Spec{Version: "1.0.0"}, false)
		unset := DefineToolError[golem.Unit](def, "unset", ErrorSpec{Kind: RuntimeError})
		usage := DefineToolError[golem.Unit](def, "usage", ErrorSpec{Kind: UsageError, ExitCode: 2})
		cmd := def.Body[ExitProbeArgs, string](func(_ *ExitProbeArgs, s *CommandSpec) {
			s.Raises(unset, usage)
		})
		_ = cmd.Handle(func(_ *Context, _ ExitProbeArgs) (string, error) { return "", unset.New(golem.Unit{}) })
	})

	exitCodes := map[string]uint8{}
	for _, e := range tool.Commands.Nodes[0].Body.Some().Errors {
		exitCodes[e.Name] = e.ExitCode
	}
	if want := map[string]uint8{"unset": 1, "usage": 2}; !reflect.DeepEqual(exitCodes, want) {
		t.Errorf("published exit codes %v, want %v", exitCodes, want)
	}
}

// invokeLookup runs the lookup command the way the host would.
func invokeLookup(t *testing.T, d *definitions, r *toolRegistry, name string) witTypes.Result[toolCommon.InvocationResult, types.ToolError] {
	t.Helper()
	e, _ := r.get("lookup")
	input := encodeArgs(t, e.root.body, func(a *LookupArgs) { a.Name = name })
	return d.invokeCommand(e, nil, input, nil, hostOutputs{}, nil)
}

func TestDeclaredErrorTravelsAsCustomErrorWithItsPayload(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })

	got := invokeLookup(t, d, r, "missing")
	if got.Tag() != witTypes.ResultErr {
		t.Fatal("raising a declared error produced a successful invocation")
	}
	err := got.Err()
	if err.Tag() != types.ToolErrorCustomError {
		t.Fatalf("error tag %d, want custom-error", err.Tag())
	}
	custom := err.CustomError()
	if custom.Name != "not-found" {
		t.Errorf("error name %q, want not-found", custom.Name)
	}
	payload, perr := typedValue(custom.Payload).JSON()
	if perr != nil {
		t.Fatalf("payload is not readable: %v", perr)
	}
	obj, ok := payload.(map[string]any)
	if !ok || obj["name"] != "missing" {
		t.Errorf("payload is %v, want the raised record", payload)
	}
}

func TestToolCancellationKeepsItsWireKind(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })
	got := invokeLookup(t, d, r, "cancelled")
	if !got.IsErr() || got.Err().Tag() != types.ToolErrorCancelled {
		t.Fatal("context cancellation did not produce tool-error.cancelled")
	}
	remote := toolCallErrorFromWit("lookup", nil, types.MakeRpcErrorRemoteToolError(got.Err()))
	if remote.Kind != CallCancelled {
		t.Fatalf("tool cancellation was classified as %v", remote.Kind)
	}
}

func TestDeclaredErrorWithoutAPayload(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })

	got := invokeLookup(t, d, r, "offline")
	if got.Tag() != witTypes.ResultErr {
		t.Fatal("raising a declared error produced a successful invocation")
	}
	custom := got.Err().CustomError()
	if custom.Name != "offline" {
		t.Errorf("error name %q, want offline", custom.Name)
	}
	// The host checks a case without a payload against the empty tuple.
	root := custom.Payload.Graph.TypeNodes[custom.Payload.Graph.Root].Body
	value := custom.Payload.Value.ValueNodes[custom.Payload.Value.Root]
	if root.Tag() != types.SchemaTypeBodyTupleType || len(root.TupleType()) != 0 ||
		value.Tag() != types.SchemaValueNodeTupleValue || len(value.TupleValue()) != 0 {
		t.Errorf("a payload-less case carries %+v / %+v, want the empty tuple", root, value)
	}
}

// TestADeclaredErrorMayBePanicked — the typed abort still works from deep in
// a call stack.
func TestADeclaredErrorMayBePanicked(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })
	got := invokeLookup(t, d, r, "raised-by-panic")
	if got.Tag() != witTypes.ResultErr || got.Err().Tag() != types.ToolErrorCustomError ||
		got.Err().CustomError().Name != "offline" {
		t.Fatalf("got %+v", got)
	}
}

// TestMatchRecognisesTheHandlersOwnError — a handler's error is matched the
// same way as a caller's.
func TestMatchRecognisesTheHandlersOwnError(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	_, notFound := declareLookup(r, d)
	err := fmt.Errorf("wrapped: %w", notFound.New(NotFoundPayload{Name: "x"}))
	if p, ok := notFound.Match(err); !ok || p.Name != "x" {
		t.Errorf("Match gave %+v, %v", p, ok)
	}
	if _, ok := notFound.Match(errors.New("other")); ok {
		t.Error("an unrelated error matched")
	}
}

// TestRaisingAnUndeclaredErrorIsAnInvalidResult — the case exists, but this
// command never published it, so the caller was given a contract that does not
// mention it.
func TestRaisingAnUndeclaredErrorIsAnInvalidResult(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })

	got := invokeLookup(t, d, r, "unlisted")
	if got.Tag() != witTypes.ResultErr {
		t.Fatal("raising an undeclared error succeeded")
	}
	if tag := got.Err().Tag(); tag != types.ToolErrorInvalidResult {
		t.Fatalf("error tag %d, want invalid-result", tag)
	}
	if msg := got.Err().InvalidResult(); !strings.Contains(msg, "undeclared error") {
		t.Errorf("message does not explain the problem: %q", msg)
	}
}

func TestAnOrdinaryPanicEscapesTheToolDispatcher(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })
	defer func() {
		if got := recover(); got != "something went wrong" {
			t.Errorf("panic = %v", got)
		}
	}()
	invokeLookup(t, d, r, "boom")
}

func TestSuccessStillWorksAlongsideDeclaredErrors(t *testing.T) {
	_, r, d := buildToolFor(t, func(r *toolRegistry, d *definitions) { declareLookup(r, d) })

	got := invokeLookup(t, d, r, "ada")
	if got.Tag() != witTypes.ResultOk {
		t.Fatalf("invoke failed: %+v", got.Err())
	}
	typed := got.Ok().Result.Some()
	out, err := typedValue(typed).JSON()
	if err != nil || out != "found ada" {
		t.Errorf("result %v (%v), want found ada", out, err)
	}
}

func TestDuplicateErrorCaseIsADefinitionError(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	def := defineToolInto[Lookup](r, d, "dupe", Spec{}, false)
	DefineToolError[golem.Unit](def, "same", ErrorSpec{})
	DefineToolError[golem.Unit](def, "same", ErrorSpec{})
	mustDefErr(t, d, "error case already declared")
}

// TestUniversalContextCarriesTheToolMetadata — a universal middleware reads the
// wrapped tool's metadata through reflection.ToolOf.
func TestUniversalContextCarriesTheToolMetadata(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	declareLookup(r, d)
	tools, ok := r.discover(d)
	if !ok {
		t.Fatalf("tool discovery failed: %s", engine.AllErrors(d.Errs))
	}
	ctx := &UniversalMiddlewareContext[golem.Unit]{inv: &middlewareInvocation{toolName: "lookup", tool: tools[0]}}
	if md := ctx.Metadata(); md.name != "lookup" || md.wit.Version != "1.0.0" {
		t.Errorf("Metadata = %q %q", md.name, md.wit.Version)
	}
}
