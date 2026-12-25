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
	"encoding/json"
	"errors"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"io"
	"os"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	coreHTTP "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_http"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	toolCommon "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_common"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// The vcs tool below exercises every surface: globals on two levels, a group,
// positionals with defaults, a tail, scalar, optional, list and map options,
// bool and count flags, constraints, standard input and output, declared
// errors and the caller.

type VcsGlobals struct {
	Dir     string
	Verbose uint32
}

type RemoteGlobals struct{ Timeout int32 }

// CommitArgs lists its fields out of canonical order on purpose: the record the
// host sends is ordered by kind, not by the struct.
type CommitArgs struct {
	Amend bool
	VcsGlobals
	Tags    map[string]string
	Message string
	Paths   []string
	Author  golem.Option[string]
	Branch  string
	Include []string
	Signoff bool
}

type CommitResult struct {
	Summary string
	Files   int32
}

type PushArgs struct {
	VcsGlobals
	RemoteGlobals
	Name  string
	Force bool
	In    io.Reader
}

type Rejected struct{ Reason string }

// Vcs is the vcs tool's identity type.
type Vcs struct{}

type vcsTool struct {
	tool       *Definition[Vcs]
	commit     *Command[Vcs, CommitArgs, CommitResult]
	push       *OutputCommand[Vcs, PushArgs, int32]
	errNothing *ErrorCase[golem.Unit, Vcs]
	errReject  *ErrorCase[Rejected, Vcs]
	seen       *CommitArgs
	seenCaller golem.Caller
}

func declareVcs(r *toolRegistry, d *definitions) *vcsTool {
	v := &vcsTool{}
	v.tool = defineToolInto[Vcs](r, d, "vcs", Spec{Version: "1.2.0", Summary: "A tiny version control tool", RequiresFilesystem: true}, false)
	v.tool.Globals[VcsGlobals](func(g *VcsGlobals, s *GlobalsSpec) {
		s.Option(&g.Dir).Short('C').Default(".").Doc("working directory")
		s.CountFlag(&g.Verbose).Short('v').Max(3).Env("VCS_VERBOSE")
	})
	v.errNothing = DefineToolError[golem.Unit](v.tool, "nothing-to-commit", ErrorSpec{Kind: RuntimeError, ExitCode: 1})
	v.errReject = DefineToolError[Rejected](v.tool, "rejected", ErrorSpec{Kind: RuntimeError, ExitCode: 3})

	v.commit = v.tool.Command[CommitArgs, CommitResult]("commit", func(a *CommitArgs, s *CommandSpec) {
		s.Doc("Record changes")
		s.PromptHint("Use to record changes, not to publish them.")
		s.Aliases("ci")
		amend := s.Flag(&a.Amend).Env("VCS_AMEND")
		message := s.Option(&a.Message).Short('m')
		s.Tail(&a.Paths).ValueName("PATH")
		branch := s.Positional(&a.Branch).Default("main")
		author := s.Option(&a.Author).Env("VCS_AUTHOR")
		include := s.List(&a.Include).Delimited(',').Env("VCS_INCLUDE")
		s.Map(&a.Tags).LastKeyWins().Env("VCS_TAGS")
		s.Flag(&a.Signoff).Negatable().Default(true)
		s.Formatter("text", "plain text")
		s.Formatter("json", "")
		s.DefaultFormatter("json")
		s.Raises(v.errNothing)
		s.Idempotent()
		s.RequiresAny(message, include)
		s.Implies(amend, author)
		s.Forbids(branch.ValueIs("release"), amend, s.Present(&a.Verbose))
		s.Mutex(s.ValueIs(&a.Author, golem.Some("bot")), s.ValueIs(&a.Dir, "/"))
	})
	_ = v.commit.Handle(func(ctx *Context, a CommitArgs) (CommitResult, error) {
		v.seen = &a
		v.seenCaller = ctx.Caller()
		if len(a.Paths) == 0 && !a.Amend {
			return CommitResult{}, v.errNothing.New(golem.Unit{})
		}
		return CommitResult{Summary: ctx.Tool() + " " + strings.Join(ctx.CommandPath(), " ") + ": " + a.Message, Files: int32(len(a.Paths))}, nil
	})

	remote := v.tool.Group("remote").Doc("Manage remotes").Aliases("r")
	remote.Globals[RemoteGlobals](func(g *RemoteGlobals, s *GlobalsSpec) {
		s.Option(&g.Timeout).Default(30)
	})
	v.push = remote.OutputCommand[PushArgs, int32]("push", func(a *PushArgs, s *CommandSpec) {
		s.PromptHint("Use to publish changes to a remote.")
		s.Positional(&a.Name)
		s.Flag(&a.Force).Short('f')
		s.Stdin(&a.In).Optional().Mime("text/plain")
		s.Stdout().Doc("the pushed bytes, upper-cased").Mime("text/plain")
		s.Stderr().Doc("progress")
		s.Raises(v.errReject)
	})
	_ = v.push.Handle(func(ctx *OutputContext, a PushArgs) (int32, error) {
		switch a.Name {
		case "forbidden":
			return 0, v.errReject.New(Rejected{Reason: "protected remote"})
		case "undeclared":
			return 0, v.errNothing.New(golem.Unit{})
		case "plain":
			return 0, errors.New("disk full")
		case "panic":
			panic("handler gave up")
		case "half":
			// The standard output fails while the command itself succeeds.
			_, _ = io.WriteString(ctx.Stderr(), "kept")
			_ = ctx.Stdout().Fail(OutputFailed("remote hung up"))
			return 7, nil
		}
		if a.In == nil {
			return 0, nil
		}
		data, err := io.ReadAll(a.In)
		if err != nil {
			return 0, err
		}
		if _, err := io.WriteString(ctx.Stderr(), "pushing "+a.Name); err != nil {
			return 0, err
		}
		n, err := ctx.Stdout().Write([]byte(strings.ToUpper(string(data))))
		return int32(n) + a.Timeout, err
	})
	return v
}

// readerSource adapts an io.Reader to the stream a host hands a command.
type readerSource struct {
	r    io.Reader
	done bool
}

func (s *readerSource) Read(dst []streamItem) uint32 {
	if s.done {
		return 0
	}
	buf := make([]byte, 3)
	n, err := s.r.Read(buf)
	if err != nil {
		s.done = true
	}
	if n > 0 {
		dst[0] = chunk(string(buf[:n]))
		return 1
	}
	return 0
}

func (s *readerSource) WriterDropped() bool { return s.done }

// loopback routes typed calls to r's dispatcher instead of the host, so a
// native test runs the whole path: defaults, encoding, the host's canonical
// record, decoding and the result. It records the calls it sees.
func loopback(t *testing.T, r *toolRegistry, d *definitions, caller golem.Caller) *[]types.TypedSchemaValue {
	t.Helper()
	var calls []types.TypedSchemaValue
	prev := startToolCall
	t.Cleanup(func() { startToolCall = prev })
	startToolCall = func(tool string, path []string, input types.TypedSchemaValue, stdin io.Reader, streams Streams) (toolCall, error) {
		calls = append(calls, input)
		e, ok := r.get(tool)
		if !ok {
			return toolCall{}, toolCallErrorFromWit(tool, path, types.MakeRpcErrorNotFound(tool))
		}
		return localCall(d, e, path, input, stdin, streams, caller), nil
	}
	return &calls
}

type testInvocationContext struct {
	golem.InvocationContext
	caller golem.Caller
}

func (c testInvocationContext) Caller() golem.Caller { return c.caller }

// localCall runs a command of a local tool the way the host would for a
// caller, and hands back what the caller sees.
func localCall(
	d *definitions, e *toolEntry, path []string, input types.TypedSchemaValue,
	stdin io.Reader, streams Streams, caller golem.Caller,
) toolCall {
	in := &byteReader{absent: absentStdin}
	if stdin != nil {
		in = &byteReader{src: &readerSource{r: stdin}}
	}
	stdout, stderr := &fakeSink{}, &fakeSink{}
	var outs hostOutputs
	if streams.Stdout {
		outs.stdout = stdout
	}
	if streams.Stderr {
		outs.stderr = stderr
	}
	res := d.invokeCommand(e, path, input, in, outs, &testInvocationContext{caller: caller})

	replay := func(requested bool, sink *fakeSink) *byteReader {
		if !requested {
			return nil
		}
		items := []streamItem{}
		if len(sink.written) > 0 {
			items = append(items, chunk(string(sink.written)))
		}
		if sink.failed != nil {
			items = append(items, failure(*sink.failed))
		}
		return &byteReader{src: &fakeSource{items: items}}
	}
	return toolCall{
		stdout: replay(streams.Stdout, stdout),
		stderr: replay(streams.Stderr, stderr),
		wait: func() (witTypes.Option[types.TypedSchemaValue], *types.RpcError) {
			if res.Tag() == witTypes.ResultErr {
				e := types.MakeRpcErrorRemoteToolError(res.Err())
				return witTypes.None[types.TypedSchemaValue](), &e
			}
			return res.Ok().Result, nil
		},
		cancel: func() {},
	}
}

func newVcs(t *testing.T) (*vcsTool, *toolRegistry, *definitions) {
	t.Helper()
	r, d := newToolRegistry(), newDefinitions()
	v := declareVcs(r, d)
	if _, ok := r.discover(d); !ok {
		t.Fatalf("tool discovery failed: %s", engine.AllErrors(d.Errs))
	}
	return v, r, d
}

func names[T any](items []T, name func(T) string) []string {
	out := make([]string, 0, len(items))
	for _, it := range items {
		out = append(out, name(it))
	}
	return out
}

func optionNames(os []toolCommon.OptionSpec) []string {
	return names(os, func(o toolCommon.OptionSpec) string { return o.Long })
}

func flagNames(fs []toolCommon.FlagSpec) []string {
	return names(fs, func(f toolCommon.FlagSpec) string { return f.Long })
}

func TestHTTPReportDescriptorMatchesSharedFixture(t *testing.T) {
	type Report struct{}
	type ID struct{ ID string }
	r, d := newToolRegistry(), newDefinitions()
	report := defineToolInto[Report](r, d, "report", Spec{HTTP: &golem.Mount{Path: "/reports"}}, true)
	report.Command[golem.Unit, golem.Unit]("generate", func(_ *golem.Unit, s *CommandSpec) { s.HTTP(golem.POST("/generate")) })
	report.Command[ID, golem.Unit]("status", func(a *ID, s *CommandSpec) { s.Positional(&a.ID); s.HTTP(golem.GET("/status/{id}")) })
	admin := report.Group("admin", golem.HTTP(golem.Prefix("/admin")))
	admin.Command[ID, golem.Unit]("purge", func(a *ID, s *CommandSpec) { s.Positional(&a.ID); s.HTTP(golem.DELETE("/purge/{id}")) })
	wire, ok := d.buildTool(report.entry)
	if !ok {
		t.Fatal(engine.AllErrors(d.Errs))
	}
	path := func(segments []coreHTTP.PathSegment) string {
		parts := make([]string, len(segments))
		for i, segment := range segments {
			switch segment.Tag() {
			case coreHTTP.PathSegmentLiteral:
				parts[i] = segment.Literal()
			case coreHTTP.PathSegmentPathVariable:
				parts[i] = "{" + segment.PathVariable().VariableName + "}"
			case coreHTTP.PathSegmentRemainingPathVariable:
				parts[i] = "{+" + segment.RemainingPathVariable().VariableName + "}"
			}
		}
		return "/" + strings.Join(parts, "/")
	}
	commands := []map[string]any{}
	var walk func(int32, string)
	walk = func(index int32, parent string) {
		node := wire.Commands.Nodes[index]
		name := node.Name
		if parent != "" {
			name = parent + "." + name
		}
		declaration := node.Http.Some()
		if declaration.Tag() == toolCommon.CommandHttpPrefix {
			commands = append(commands, map[string]any{"command": name, "prefix": path(declaration.Prefix().PathSuffix)})
		} else {
			endpoint := declaration.Endpoint()
			method := map[uint8]string{coreHTTP.HttpMethodPost: "POST", coreHTTP.HttpMethodGet: "GET", coreHTTP.HttpMethodDelete: "DELETE"}[endpoint.HttpMethod.Tag()]
			commands = append(commands, map[string]any{"command": name, "method": method, "suffix": path(endpoint.PathSuffix)})
		}
		for _, child := range node.Subcommands {
			walk(child, name)
		}
	}
	for _, child := range wire.Commands.Nodes[0].Subcommands {
		walk(child, "")
	}
	got := map[string]any{"mount": path(wire.HttpMount.Some().PathPrefix), "commands": commands}
	data, err := os.ReadFile("../../../../test-data/tool-http-report.json")
	if err != nil {
		t.Fatal(err)
	}
	var expected any
	if err := json.Unmarshal(data, &expected); err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(got)
	if err != nil {
		t.Fatal(err)
	}
	var actual any
	if err := json.Unmarshal(encoded, &actual); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(actual, expected) {
		t.Fatalf("HTTP report: %s; want %s", encoded, data)
	}
}

func TestHTTPOptionsSurviveAuthoringToWire(t *testing.T) {
	type Options struct{}
	type Args struct{ Format, Token string }
	r, d := newToolRegistry(), newDefinitions()
	tool := defineToolInto[Options](r, d, "options", Spec{HTTP: &golem.Mount{Path: "/options"}}, true)
	tool.Command[Args, golem.Unit]("run", func(a *Args, s *CommandSpec) {
		s.Positional(&a.Format)
		s.Positional(&a.Token)
		s.HTTP(golem.POST("/run?format={format}", golem.Header("X-Token", "token"),
			golem.RouteID("custom"), golem.ResponseHeaders(golem.FileResponseHeader{Name: "X-Result", Value: "ready"}),
			golem.WithRouteMode(golem.RouteDurableStreams), golem.DurableStreams(golem.StreamRoute{
				Slots: []golem.StreamSlot{
					{Input: "stdin", Name: "upload", ContentType: "text/plain"},
					{Output: "stdout", Name: "download", ContentType: "text/csv"},
				}, MaxReadersPerStream: 7, MaxAppendsPerSecond: 11,
			})))
	})
	wire, ok := d.buildTool(tool.entry)
	if !ok {
		t.Fatal(engine.AllErrors(d.Errs))
	}
	ep := wire.Commands.Nodes[1].Http.Some().Endpoint()
	if ep.RouteId.Some() != "custom" || ep.Mode.Some() != coreHTTP.HttpRouteModeDurableStreams {
		t.Fatalf("endpoint identity/mode: %+v", ep)
	}
	if !reflect.DeepEqual(ep.QueryVars, []coreHTTP.QueryVariable{{QueryParamName: "format", VariableName: "format"}}) ||
		!reflect.DeepEqual(ep.HeaderVars, []coreHTTP.HeaderVariable{{HeaderName: "X-Token", VariableName: "token"}}) ||
		!reflect.DeepEqual(ep.ResponseHeaders, []coreHTTP.FileResponseHeader{{Name: "X-Result", Value: "ready"}}) {
		t.Fatalf("endpoint bindings/headers: %+v", ep)
	}
	streams := ep.DurableStreams.Some()
	if len(streams.Slots) != 2 || streams.Slots[0].Source.Input() != "stdin" || streams.Slots[1].Source.Output() != "stdout" ||
		streams.Slots[0].Name.Some() != "upload" || streams.Slots[1].Name.Some() != "download" ||
		streams.Slots[0].ContentType.Some() != "text/plain" || streams.Slots[1].ContentType.Some() != "text/csv" ||
		streams.Load.Some().MaxConcurrentReadersPerStream.Some() != 7 || streams.Load.Some().MaxAppendRequestsPerSecondPerStream.Some() != 11 {
		t.Fatalf("Durable Streams options: %+v", streams)
	}
}

func TestReadOnlyCacheTTLReachesTheWire(t *testing.T) {
	type Cached struct{}
	r, d := newToolRegistry(), newDefinitions()
	tool := defineToolInto[Cached](r, d, "cached", Spec{}, true)
	tool.Command[golem.Unit, string]("rates", func(_ *golem.Unit, s *CommandSpec) { s.ReadOnly(golem.CacheFor(30 * time.Second)) })
	tool.Command[golem.Unit, string]("catalog", func(_ *golem.Unit, s *CommandSpec) { s.ReadOnly() })
	wire, ok := d.buildTool(tool.entry)
	if !ok {
		t.Fatal(engine.AllErrors(d.Errs))
	}
	if n := wire.Commands.Nodes; n[1].Name != "rates" || n[2].Name != "catalog" {
		t.Fatalf("command nodes: %s %s", n[1].Name, n[2].Name)
	}
	rates := wire.Commands.Nodes[1].Body.Some().Annotations.Some()
	if !rates.ReadOnly || rates.CacheTtlNanos.IsNone() || rates.CacheTtlNanos.Some() != uint64(30*time.Second) {
		t.Errorf("rates annotations: %+v", rates)
	}
	catalog := wire.Commands.Nodes[2].Body.Some().Annotations.Some()
	if !catalog.ReadOnly || catalog.CacheTtlNanos.IsSome() {
		t.Errorf("catalog annotations: %+v", catalog)
	}
}

func TestToolMetadataDescribesTheCommandTree(t *testing.T) {
	t.Run("independent prompt hints", func(t *testing.T) {
		nodes := PromptHintsMetadata(t).wit.Commands.Nodes
		for _, tc := range []struct {
			index int
			want  string
			set   bool
		}{{0, "Use the parent only.", true}, {1, "", false}, {2, "", true}, {4, "  Use the child.\nKeep this text.  ", true}} {
			hint := nodes[tc.index].Body.Some().PromptHint
			if hint.IsSome() != tc.set || tc.set && hint.Some() != tc.want {
				t.Errorf("%s hint: %+v, want (%q, %v)", nodes[tc.index].Name, hint, tc.want, tc.set)
			}
		}
		if nodes[3].Body.IsSome() {
			t.Error("bodyless group gained a body")
		}
	})
	for _, typ := range []reflect.Type{reflect.TypeFor[*PositionalArg[string]](), reflect.TypeFor[*TailArg[string]]()} {
		if _, exists := typ.MethodByName("Env"); exists {
			t.Errorf("%s must not support Env", typ)
		}
	}
	_, r, d := newVcs(t)
	e, _ := r.get("vcs")
	tool, _ := d.buildTool(e)
	nodes := tool.Commands.Nodes

	if !tool.RequiresFilesystem {
		t.Error("the tool lost RequiresFilesystem")
	}
	root := nodes[0]
	if root.Name != "vcs" || root.Doc.Summary != "A tiny version control tool" || root.Body.IsSome() {
		t.Errorf("root node: %+v", root)
	}
	if got := optionNames(root.Globals.Options); !slices.Equal(got, []string{"dir"}) {
		t.Errorf("root global options %v", got)
	}
	if got := flagNames(root.Globals.Flags); !slices.Equal(got, []string{"verbose"}) {
		t.Errorf("root global flags %v", got)
	}
	if verbose := root.Globals.Flags[0].Shape; verbose.Tag() != toolCommon.FlagShapeCountFlag || verbose.CountFlag().Some() != 3 {
		t.Errorf("verbose is not a count flag capped at 3")
	}
	if env := root.Globals.Flags[0].EnvVar; env.IsNone() || env.Some() != "VCS_VERBOSE" {
		t.Errorf("verbose env: %+v", env)
	}
	if dir := root.Globals.Options[0]; dir.Required || dir.Default.IsNone() || dir.Short.Some() != 'C' {
		t.Errorf("dir: %+v", dir)
	}
	subs := names(root.Subcommands, func(i int32) string { return nodes[i].Name })
	if !slices.Equal(subs, []string{"commit", "remote"}) {
		t.Fatalf("subcommands %v", subs)
	}

	commit := nodes[root.Subcommands[0]]
	if commit.Doc.Summary != "Record changes" || !slices.Equal(commit.Aliases, []string{"ci"}) {
		t.Errorf("commit node: %+v", commit)
	}
	body := commit.Body.Some()
	if body.PromptHint.IsNone() || body.PromptHint.Some() != "Use to record changes, not to publish them." {
		t.Errorf("commit prompt hint: %+v", body.PromptHint)
	}
	fixed := body.Positionals.Fixed
	if len(fixed) != 1 || fixed[0].Name != "branch" || fixed[0].Required || fixed[0].Default.IsNone() {
		t.Errorf("positionals: %+v", fixed)
	}
	if tail := body.Positionals.Tail; tail.IsNone() || tail.Some().Name != "paths" || tail.Some().ValueName.Some() != "PATH" {
		t.Errorf("tail: %+v", tail)
	}
	if got := optionNames(body.Options); !slices.Equal(got, []string{"message", "author", "include", "tags"}) {
		t.Errorf("options %v", got)
	}
	message, author, include, tags := body.Options[0], body.Options[1], body.Options[2], body.Options[3]
	for i, want := range []string{"", "VCS_AUTHOR", "VCS_INCLUDE", "VCS_TAGS"} {
		env := body.Options[i].EnvVar
		if want == "" && env.IsSome() || want != "" && (env.IsNone() || env.Some() != want) {
			t.Errorf("option %s env: %+v, want %q", body.Options[i].Long, env, want)
		}
	}
	if !message.Required || message.Shape.Tag() != toolCommon.OptionShapeScalar {
		t.Errorf("message: %+v", message)
	}
	if author.Required || author.EnvVar.Some() != "VCS_AUTHOR" || author.Default.IsSome() {
		t.Errorf("author: %+v", author)
	}
	if include.Shape.Tag() != toolCommon.OptionShapeRepeatableList ||
		include.Shape.RepeatableList().Repetition.Tag() != toolCommon.RepetitionDelimited {
		t.Errorf("include is not a delimited list")
	}
	if tags.Shape.Tag() != toolCommon.OptionShapeRepeatableMap ||
		tags.Shape.RepeatableMap().DuplicateKeyPolicy != toolCommon.DuplicateKeyPolicyLastWins {
		t.Errorf("tags is not a last-wins map")
	}
	if got := flagNames(body.Flags); !slices.Equal(got, []string{"amend", "signoff"}) {
		t.Errorf("flags %v", got)
	}
	if env := body.Flags[0].EnvVar; env.IsNone() || env.Some() != "VCS_AMEND" {
		t.Errorf("amend env: %+v", env)
	}
	if body.Flags[1].EnvVar.IsSome() {
		t.Error("signoff gained an undeclared env")
	}
	if signoff := body.Flags[1].Shape.BoolFlag(); !signoff.Default || !signoff.Negatable {
		t.Errorf("signoff: %+v", signoff)
	}
	res := body.Result.Some()
	if got := names(res.Formatters, func(f toolCommon.Formatter) string { return f.Name }); !slices.Equal(got, []string{"text", "json"}) ||
		res.DefaultFormatter != "json" {
		t.Errorf("formatters %v default %s", got, res.DefaultFormatter)
	}
	if body.Annotations.IsNone() || !body.Annotations.Some().Idempotent {
		t.Error("commit is not annotated idempotent")
	}
	if len(body.Errors) != 1 || body.Errors[0].Name != "nothing-to-commit" || body.Errors[0].Payload.IsSome() {
		t.Errorf("errors: %+v", body.Errors)
	}

	cs := body.Constraints
	if len(cs) != 4 {
		t.Fatalf("%d constraints, want 4", len(cs))
	}
	if cs[0].Tag() != toolCommon.ConstraintRequiresAny || refNames(cs[0].RequiresAny()) != "message include" {
		t.Errorf("requires-any: %s", refNames(cs[0].RequiresAny()))
	}
	if imp := cs[1].Implies(); refNames(imp.Lhs) != "amend" || refNames(imp.Rhs) != "author" {
		t.Errorf("implies: %s -> %s", refNames(imp.Lhs), refNames(imp.Rhs))
	}
	if fb := cs[2].Forbids(); refNames(fb.Lhs) != "branch=" || refNames(fb.Rhs) != "amend verbose" {
		t.Errorf("forbids: %s / %s", refNames(fb.Lhs), refNames(fb.Rhs))
	}
	groups := cs[3].MutexGroups()
	if len(groups) != 2 || refNames(groups[0].Refs) != "author=" || refNames(groups[1].Refs) != "dir=" {
		t.Errorf("mutex groups: %+v", groups)
	}

	remote := nodes[root.Subcommands[1]]
	if remote.Body.IsSome() || !slices.Equal(remote.Aliases, []string{"r"}) ||
		!slices.Equal(optionNames(remote.Globals.Options), []string{"timeout"}) {
		t.Errorf("remote node: %+v", remote)
	}
	push := nodes[remote.Subcommands[0]].Body.Some()
	if push.PromptHint.IsNone() || push.PromptHint.Some() != "Use to publish changes to a remote." {
		t.Errorf("push prompt hint: %+v", push.PromptHint)
	}
	if push.Stdout.IsNone() || push.Stdout.Some().Doc.Summary != "the pushed bytes, upper-cased" {
		t.Errorf("push stdout: %+v", push.Stdout)
	}
	if push.Stdin.IsNone() || push.Stdin.Some().Required || !slices.Equal(push.Stdin.Some().Mime, []string{"text/plain"}) {
		t.Errorf("push stdin: %+v", push.Stdin)
	}
}

func refNames(refs []toolCommon.Ref) string {
	out := make([]string, 0, len(refs))
	for _, r := range refs {
		if r.Tag() == toolCommon.RefPresent {
			out = append(out, r.Present())
		} else {
			out = append(out, r.ValueIs().Name+"=")
		}
	}
	return strings.Join(out, " ")
}

// TestToolCallRoundTripsInCanonicalOrder — the struct's field order differs
// from the canonical record's, which is the order the host sends; defaults
// travel for what fill leaves alone.
func TestToolCallRoundTripsInCanonicalOrder(t *testing.T) {
	v, r, d := newVcs(t)
	agent := golem.AgentPrincipal{AgentID: golem.AgentIDFromUUID(golem.UUID{15: 3})}
	loopback(t, r, d, golem.Caller{Original: agent, Immediate: agent})

	res, err := v.commit.Call(func(a *CommitArgs) {
		a.Message = "fix the build"
		a.Paths = []string{"a.go", "b.go"}
		a.Tags = map[string]string{"k": "v"}
		a.Include = []string{"x"}
		a.Verbose = 2
	})
	if err != nil {
		t.Fatal(err)
	}
	if res.Summary != "vcs commit: fix the build" || res.Files != 2 {
		t.Errorf("result %+v", res)
	}
	seen := v.seen
	if seen.Branch != "main" || seen.Dir != "." || !seen.Signoff || seen.Amend || seen.Verbose != 2 {
		t.Errorf("defaults did not arrive: %+v", seen)
	}
	if !slices.Equal(seen.Paths, []string{"a.go", "b.go"}) || seen.Tags["k"] != "v" ||
		!slices.Equal(seen.Include, []string{"x"}) || seen.Author.IsSome() {
		t.Errorf("arguments did not arrive: %+v", seen)
	}
	if p, ok := v.seenCaller.Immediate.(golem.AgentPrincipal); !ok || p.AgentID != golem.AgentIDFromUUID(golem.UUID{15: 3}) {
		t.Errorf("caller %+v", v.seenCaller)
	}
}

// TestToolCallInputIsTheCanonicalRecord — the input the SDK sends is a record
// whose fields are exactly the canonical input model reflection derives from
// the published metadata, so the host accepts it; and reflection's own packing
// decodes the same way.
func TestToolCallInputIsTheCanonicalRecord(t *testing.T) {
	v, r, d := newVcs(t)
	calls := loopback(t, r, d, golem.AnonymousCaller())
	if _, err := v.commit.Call(func(a *CommitArgs) { a.Message = "m"; a.Amend = true }); err != nil {
		t.Fatal(err)
	}
	sent := (*calls)[0]
	rootBody := sent.Graph.TypeNodes[sent.Graph.Root].Body
	if rootBody.Tag() != types.SchemaTypeBodyRecordType {
		t.Fatalf("input graph root is not a record")
	}
	sentNames := names(rootBody.RecordType(), func(f types.NamedFieldType) string { return f.Name })
	want := []string{"dir", "verbose", "branch", "paths", "message", "author", "include", "tags", "amend", "signoff"}
	if !slices.Equal(sentNames, want) {
		t.Errorf("sent fields %v, want %v", sentNames, want)
	}
}

func TestToolCallReportsDeclaredErrors(t *testing.T) {
	v, r, d := newVcs(t)
	loopback(t, r, d, golem.AnonymousCaller())

	_, err := v.commit.Call(func(a *CommitArgs) { a.Message = "nothing" })
	var ce *CallError
	if !errors.As(err, &ce) || ce.Kind != CallDeclaredError || ce.ErrorName != "nothing-to-commit" {
		t.Fatalf("got %v", err)
	}
	if _, ok := v.errNothing.Match(err); !ok {
		t.Error("the case does not match its own error")
	}
	if _, ok := v.errReject.Match(err); ok {
		t.Error("another case matches")
	}

	inv, err := v.push.Call(func(a *PushArgs) { a.Name = "forbidden" })
	if err != nil {
		t.Fatal(err)
	}
	_, err = inv.Wait()
	if rej, ok := v.errReject.Match(err); !ok || rej.Reason != "protected remote" {
		t.Errorf("match gave %+v, %v for %v", rej, ok, err)
	}
	if !strings.Contains(err.Error(), "remote push") {
		t.Errorf("error does not name the command: %v", err)
	}
}

func TestToolHandlerUndeclaredErrorsAreInvalidResultsAndUnexpectedFailuresTrap(t *testing.T) {
	v, r, d := newVcs(t)
	loopback(t, r, d, golem.AnonymousCaller())
	for name, want := range map[string]string{
		"undeclared": `undeclared error "nothing-to-commit"`,
	} {
		inv, err := v.push.Call(func(a *PushArgs) { a.Name = name })
		if err != nil {
			t.Fatal(err)
		}
		_, err = inv.Wait()
		var ce *CallError
		if !errors.As(err, &ce) || ce.Kind != CallInvalidResult || !strings.Contains(ce.Message, want) {
			t.Errorf("%s: got %v, want an invalid result mentioning %q", name, err, want)
		}
	}
	for _, name := range []string{"plain", "panic"} {
		func() {
			defer func() {
				if recover() == nil {
					t.Errorf("%s did not panic", name)
				}
			}()
			_, _ = v.push.Call(func(a *PushArgs) { a.Name = name })
		}()
	}
}

func TestOutputCommandStreamsItsOutputs(t *testing.T) {
	v, r, d := newVcs(t)
	loopback(t, r, d, golem.AnonymousCaller())

	inv, err := v.push.Call(func(a *PushArgs) {
		a.Name = "origin"
		a.In = strings.NewReader("hello world")
	})
	if err != nil {
		t.Fatal(err)
	}
	got := inv.Collect()
	if got.Err != nil || got.StdoutErr != nil || got.StderrErr != nil {
		t.Fatalf("collected %v, %v, %v", got.Err, got.StdoutErr, got.StderrErr)
	}
	if string(got.Stdout) != "HELLO WORLD" || string(got.Stderr) != "pushing origin" || got.Result != 11+30 {
		t.Errorf("got %q, %q and %d", got.Stdout, got.Stderr, got.Result)
	}

}

// TestCollectKeepsEachOutcome — a failed output does not hide the result or the
// other output, and a failed result does not hide what the outputs carried.
func TestCollectKeepsEachOutcome(t *testing.T) {
	v, r, d := newVcs(t)
	loopback(t, r, d, golem.AnonymousCaller())

	inv, err := v.push.Call(func(a *PushArgs) { a.Name = "half" })
	if err != nil {
		t.Fatal(err)
	}
	got := inv.Collect()
	var se *OutputError
	if got.Err != nil || got.Result != 7 {
		t.Errorf("result %d, %v", got.Result, got.Err)
	}
	if !errors.As(got.StdoutErr, &se) || se.Failure.String() != "failed: remote hung up" {
		t.Errorf("stdout failure %v", got.StdoutErr)
	}
	if got.StderrErr != nil || string(got.Stderr) != "kept" {
		t.Errorf("stderr %q, %v", got.Stderr, got.StderrErr)
	}

}

func TestWaitDrainsTheOutputsNotTaken(t *testing.T) {
	v, r, d := newVcs(t)
	loopback(t, r, d, golem.AnonymousCaller())

	inv, err := v.push.Call(func(a *PushArgs) { a.Name = "origin"; a.In = strings.NewReader("abc") })
	if err != nil {
		t.Fatal(err)
	}
	stderr := inv.Stderr()
	n, err := inv.Wait()
	if err != nil || n != 3+30 {
		t.Fatalf("wait gave %d, %v", n, err)
	}
	if data, err := io.ReadAll(stderr); err != nil || string(data) != "pushing origin" {
		t.Errorf("the taken stderr read %q, %v", data, err)
	}
	if _, err := io.ReadAll(inv.Stdout()); !errors.Is(err, ErrOutputDrained) {
		t.Errorf("stdout taken after Wait read %v", err)
	}
	if got := inv.Collect(); !errors.Is(got.StdoutErr, ErrOutputDrained) || got.Err != nil {
		t.Errorf("collecting after Wait gave %v, %v", got.StdoutErr, got.Err)
	}
}

// TestClosingAnOutputKeepsTheCallAndTheOtherOutput — closing a taken output
// stops reading it, without cancelling the call or its other output.
func TestClosingAnOutputKeepsTheCallAndTheOtherOutput(t *testing.T) {
	v, r, d := newVcs(t)
	loopback(t, r, d, golem.AnonymousCaller())

	inv, err := v.push.Call(func(a *PushArgs) { a.Name = "origin"; a.In = strings.NewReader("abc") })
	if err != nil {
		t.Fatal(err)
	}
	stdout, stderr := inv.Stdout(), inv.Stderr()
	first := make([]byte, 1)
	if n, err := stdout.Read(first); n != 1 || err != nil || first[0] != 'A' {
		t.Fatalf("first stdout byte %q, %v", first[:n], err)
	}
	if err := stdout.Close(); err != nil {
		t.Fatal(err)
	}
	if data, err := io.ReadAll(stdout); err != nil || len(data) != 0 {
		t.Errorf("a closed stdout read %q, %v", data, err)
	}
	if data, err := io.ReadAll(stderr); err != nil || string(data) != "pushing origin" {
		t.Errorf("stderr read %q, %v", data, err)
	}
	if n, err := inv.Wait(); err != nil || n != 3+30 {
		t.Errorf("wait gave %d, %v", n, err)
	}
}

type Echo struct{}

type EchoArgs struct{ Text string }

func TestOutputsFollowTheirDeclarations(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	tool := defineToolInto[Echo](r, d, "echo", Spec{}, false)
	var attached, undeclared error
	echo := tool.OutputCommand[EchoArgs, golem.Unit]("say", func(a *EchoArgs, s *CommandSpec) {
		s.Positional(&a.Text)
		s.Stdout().Required()
		s.Stderr()
	})
	_ = echo.Handle(func(ctx *OutputContext, a EchoArgs) (golem.Unit, error) {
		if !ctx.Stderr().Attached() {
			attached = errors.New("stderr not attached")
		}
		if _, err := io.WriteString(ctx.Stderr(), "note"); err != nil {
			return golem.Unit{}, err
		}
		_, err := io.WriteString(ctx.Stdout(), a.Text)
		return golem.Unit{}, err
	})
	plain := tool.Command[EchoArgs, golem.Unit]("quiet", func(a *EchoArgs, s *CommandSpec) { s.Positional(&a.Text) })
	_ = plain.Handle(func(*Context, EchoArgs) (golem.Unit, error) { return golem.Unit{}, nil })
	if _, ok := r.discover(d); !ok {
		t.Fatalf("discovery failed: %s", engine.AllErrors(d.Errs))
	}
	e, _ := r.get("echo")
	input := encodeArgs(t, echo.ce, func(a *EchoArgs) { a.Text = "hi" })

	out := &fakeSink{}
	if res := d.invokeCommand(e, []string{"say"}, input, nil, hostOutputs{stdout: out}, nil); res.IsErr() {
		t.Fatalf("an optional stderr left out failed the call: %+v", res.Err())
	}
	if string(out.written) != "hi" || !out.finished || attached == nil {
		t.Errorf("stdout %q finished=%v; an unattached stderr reported attached", out.written, out.finished)
	}

	res := d.invokeCommand(e, []string{"say"}, input, nil, hostOutputs{stderr: &fakeSink{}}, nil)
	if res.IsOk() || !strings.Contains(res.Err().InvalidInput(), "requires its stdout") {
		t.Errorf("a required stdout left out gave %+v", res)
	}

	ctx := &OutputContext{}
	ctx.stdout, ctx.stderr, _ = plain.ce.outputsFor(hostOutputs{})
	if _, undeclared = ctx.Stdout().Write([]byte("x")); undeclared == nil || !strings.Contains(undeclared.Error(), "declares no stdout") {
		t.Errorf("writing an undeclared stdout gave %v", undeclared)
	}
}

type CatArgs struct{ In io.Reader }

type Cat struct{}

func TestRequiredStdinIsRefusedBeforeSending(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	tool := defineToolInto[Cat](r, d, "cat", Spec{}, false)
	cat := tool.Body[CatArgs, string](func(a *CatArgs, s *CommandSpec) { s.Stdin(&a.In) })
	_ = cat.Handle(func(_ *Context, a CatArgs) (string, error) {
		data, err := io.ReadAll(a.In)
		return string(data), err
	})
	calls := loopback(t, r, d, golem.AnonymousCaller())

	_, err := cat.Call(nil)
	var ce *CallError
	if !errors.As(err, &ce) || ce.Kind != CallInvalidInput || len(*calls) != 0 {
		t.Errorf("got %v after %d calls", err, len(*calls))
	}
	got, err := cat.Call(func(a *CatArgs) { a.In = strings.NewReader("meow") })
	if err != nil || got != "meow" {
		t.Errorf("got %q, %v", got, err)
	}

	e, _ := r.get("cat")
	res := d.invokeCommand(e, nil, (*calls)[0], &byteReader{absent: absentStdin}, hostOutputs{}, nil)
	if res.IsOk() || res.Err().Tag() != types.ToolErrorInvalidInput {
		t.Errorf("a host invocation without the required stdin was accepted")
	}
}

func TestToolInvocationRejectsUnknownCommandsAndMalformedInput(t *testing.T) {
	_, r, d := newVcs(t)
	e, _ := r.get("vcs")
	none := hostOutputs{}

	res := d.invokeCommand(e, []string{"nope"}, types.TypedSchemaValue{}, nil, none, nil)
	if res.IsOk() || res.Err().Tag() != types.ToolErrorInvalidCommandPath {
		t.Error("an unknown command was accepted")
	}
	res = d.invokeCommand(e, []string{"remote"}, types.TypedSchemaValue{}, nil, none, nil)
	if res.IsOk() || res.Err().Tag() != types.ToolErrorInvalidCommandPath {
		t.Error("a group without a body was invoked")
	}
	short := golem.EncodeTypedValue(struct{ Message string }{"m"})
	res = d.invokeCommand(e, []string{"commit"}, witOf(short), nil, none, nil)
	if res.IsOk() || res.Err().Tag() != types.ToolErrorInvalidInput {
		t.Error("a record with the wrong field count was accepted")
	}
}

type (
	Tst       struct{}
	Other     struct{}
	Elsewhere struct{}
)

type BadArgs struct {
	Name   string
	Other  string
	Opt    golem.Option[string]
	Pos    golem.Option[string]
	Req    string
	Tail1  []string
	Tail2  []string
	Global VcsGlobals
}

type SingleArgs struct{ Name string }

type LiveFieldArgs struct{ Who golem.Principal }

type LiveBoundArgs struct{ Who golem.Caller }

type LiveListArgs struct{ Who []golem.Principal }

type LiveOptionArgs struct {
	Who golem.Option[golem.TokenProvenance]
}

type EmbedArgs struct {
	VcsGlobals
	Name string
}

// liveValueRefusal is the start of the shared message that refuses a principal or a caller in a
// tool signature.
const liveValueRefusal = "Principal and Caller cannot appear in a method, constructor or tool signature"

func TestToolDeclarationErrors(t *testing.T) {
	cases := map[string]struct {
		declare func(tool *Definition[Tst])
		want    string
	}{
		"bodyless group prompt hint": {func(tool *Definition[Tst]) {
			tool.Group("x", golem.HTTP(golem.Prefix("/x")), golem.PromptHint("Use x"))
		}, "a tool command group cannot declare PromptHint"},
		"bodyless group empty prompt hint": {func(tool *Definition[Tst]) {
			tool.Group("x", golem.HTTP(golem.Prefix("/x")), golem.PromptHint(""))
		}, "a tool command group cannot declare PromptHint"},
		"unbound field": {func(tool *Definition[Tst]) {
			c := tool.Command[SingleArgs, string]("x", nil)
			_ = c.Handle(func(*Context, SingleArgs) (string, error) { return "", nil })
		}, "field Name is not bound"},
		"live value in an unbound parameter": {func(tool *Definition[Tst]) {
			c := tool.Command[LiveFieldArgs, string]("x", nil)
			_ = c.Handle(func(*Context, LiveFieldArgs) (string, error) { return "", nil })
		}, liveValueRefusal},
		"live value in a bound parameter": {func(tool *Definition[Tst]) {
			c := tool.Command[LiveBoundArgs, string]("x", func(a *LiveBoundArgs, s *CommandSpec) {
				s.Positional(&a.Who)
			})
			_ = c.Handle(func(*Context, LiveBoundArgs) (string, error) { return "", nil })
		}, liveValueRefusal},
		"live value in a list parameter": {func(tool *Definition[Tst]) {
			c := tool.Command[LiveListArgs, string]("x", func(a *LiveListArgs, s *CommandSpec) {
				s.Tail(&a.Who)
			})
			_ = c.Handle(func(*Context, LiveListArgs) (string, error) { return "", nil })
		}, liveValueRefusal},
		"live value in an optional parameter": {func(tool *Definition[Tst]) {
			c := tool.Command[LiveOptionArgs, string]("x", func(a *LiveOptionArgs, s *CommandSpec) {
				s.Option(&a.Who)
			})
			_ = c.Handle(func(*Context, LiveOptionArgs) (string, error) { return "", nil })
		}, liveValueRefusal},
		"live value as the result": {func(tool *Definition[Tst]) {
			c := tool.Command[SingleArgs, golem.Caller]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
			})
			_ = c.Handle(func(*Context, SingleArgs) (golem.Caller, error) { return golem.AnonymousCaller(), nil })
		}, liveValueRefusal},
		"read-only with no cache": {func(tool *Definition[Tst]) {
			tool.Command[golem.Unit, string]("x", func(_ *golem.Unit, s *CommandSpec) { s.ReadOnly(golem.NoCache()) })
		}, "accepts only golem.CacheFor"},
		"read-only until write": {func(tool *Definition[Tst]) {
			tool.Command[golem.Unit, string]("x", func(_ *golem.Unit, s *CommandSpec) { s.ReadOnly(golem.CacheUntilWrite()) })
		}, "accepts only golem.CacheFor"},
		"read-only with two policies": {func(tool *Definition[Tst]) {
			tool.Command[golem.Unit, string]("x", func(_ *golem.Unit, s *CommandSpec) {
				s.ReadOnly(golem.CacheFor(time.Second), golem.CacheFor(time.Minute))
			})
		}, "at most one cache policy, got 2"},
		"read-only cache declared twice": {func(tool *Definition[Tst]) {
			tool.Command[golem.Unit, string]("x", func(_ *golem.Unit, s *CommandSpec) {
				s.ReadOnly(golem.CacheFor(time.Second))
				s.ReadOnly(golem.CacheFor(time.Minute))
			})
		}, "cache policy more than once"},
		"zero ttl": {func(tool *Definition[Tst]) {
			tool.Command[golem.Unit, string]("x", func(_ *golem.Unit, s *CommandSpec) { s.ReadOnly(golem.CacheFor(0)) })
		}, "requires a positive ttl, got 0s"},
		"negative ttl": {func(tool *Definition[Tst]) {
			tool.Command[golem.Unit, string]("x", func(_ *golem.Unit, s *CommandSpec) { s.ReadOnly(golem.CacheFor(-time.Second)) })
		}, "requires a positive ttl, got -1s"},
		"bound twice": {func(tool *Definition[Tst]) {
			tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Positional(&a.Name)
			})
		}, "field Name is bound twice"},
		"foreign pointer": {func(tool *Definition[Tst]) {
			var elsewhere string
			tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&elsewhere)
			})
		}, "does not address a field"},
		"optional with default": {func(tool *Definition[Tst]) {
			c := tool.Command[BadArgs, string]("x", func(a *BadArgs, s *CommandSpec) {
				s.Option(&a.Opt).Default(golem.Some("x"))
			})
			_ = c.Handle(func(*Context, BadArgs) (string, error) { return "", nil })
		}, "opt is optional (golem.Option) and cannot also have a default"},
		"required after optional": {func(tool *Definition[Tst]) {
			c := tool.Command[BadArgs, string]("x", func(a *BadArgs, s *CommandSpec) {
				s.Positional(&a.Pos)
				s.Positional(&a.Req)
			})
			_ = c.Handle(func(*Context, BadArgs) (string, error) { return "", nil })
		}, "the required positional req follows the optional positional pos"},
		"two tails": {func(tool *Definition[Tst]) {
			c := tool.Command[BadArgs, string]("x", func(a *BadArgs, s *CommandSpec) {
				s.Tail(&a.Tail1)
				s.Tail(&a.Tail2)
			})
			_ = c.Handle(func(*Context, BadArgs) (string, error) { return "", nil })
		}, "binds 2 tails"},
		"missing globals embedding": {func(tool *Definition[Tst]) {
			tool.Globals[VcsGlobals](func(g *VcsGlobals, s *GlobalsSpec) { s.Option(&g.Dir) })
			c := tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) { s.Option(&a.Name) })
			_ = c.Handle(func(*Context, SingleArgs) (string, error) { return "", nil })
		}, "must embed tool.VcsGlobals"},
		"global bound by the command": {func(tool *Definition[Tst]) {
			tool.Globals[VcsGlobals](func(g *VcsGlobals, s *GlobalsSpec) { s.Option(&g.Dir) })
			c := tool.Command[EmbedArgs, string]("x", func(a *EmbedArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Option(&a.Dir)
			})
			_ = c.Handle(func(*Context, EmbedArgs) (string, error) { return "", nil })
		}, "field Dir belongs to the embedded globals"},
		"formatters on a unit result": {func(tool *Definition[Tst]) {
			c := tool.Command[SingleArgs, golem.Unit]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Formatters("json")
			})
			_ = c.Handle(func(*Context, SingleArgs) (golem.Unit, error) { return golem.Unit{}, nil })
		}, "declares formatters but returns no result"},
		"undeclared default formatter": {func(tool *Definition[Tst]) {
			c := tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Formatters("json")
				s.DefaultFormatter("yaml")
			})
			_ = c.Handle(func(*Context, SingleArgs) (string, error) { return "", nil })
		}, `defaults to the formatter "yaml"`},
		"an output on a plain command": {func(tool *Definition[Tst]) {
			tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Stderr().Mime("text/plain")
			})
		}, "Stderr on a command without outputs; declare it with OutputCommand"},
		"an output command without outputs": {func(tool *Definition[Tst]) {
			tool.OutputCommand[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) { s.Option(&a.Name) })
		}, "an OutputCommand declares no output"},
		"an output declared twice": {func(tool *Definition[Tst]) {
			tool.OutputCommand[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Stdout()
				s.Stdout()
			})
		}, "Stdout is called twice"},
		"value-is on a flag": {func(tool *Definition[Tst]) {
			c := tool.Command[CommitArgs, string]("x", func(a *CommitArgs, s *CommandSpec) {
				s.Option(&a.Message)
				s.Option(&a.Author)
				s.Positional(&a.Branch)
				s.Tail(&a.Paths)
				s.List(&a.Include)
				s.Map(&a.Tags)
				s.Flag(&a.Signoff)
				s.RequiresAll(s.ValueIs(&a.Amend, true))
				s.Flag(&a.Amend)
			})
			_ = c.Handle(func(*Context, CommitArgs) (string, error) { return "", nil })
		}, "compares the flag amend with a value"},
		"no handler": {func(tool *Definition[Tst]) {
			tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) { s.Option(&a.Name) })
		}, "command x has no handler"},
		"duplicate command": {func(tool *Definition[Tst]) {
			tool.Group("x")
			tool.Group("x")
		}, "command already declared: x"},
		"foreign error case": {func(tool *Definition[Tst]) {
			other := defineToolInto[Other](tool.entry.r, tool.entry.d, "other", Spec{}, false)
			errOther := DefineToolError[golem.Unit](other, "boom", ErrorSpec{})
			c := tool.Command[SingleArgs, string]("x", func(a *SingleArgs, s *CommandSpec) {
				s.Option(&a.Name)
				s.Raises(errOther)
			})
			_ = c.Handle(func(*Context, SingleArgs) (string, error) { return "", nil })
		}, "raises boom, an error declared on the tool other"},
	}
	for name, tc := range cases {
		t.Run(name, func(t *testing.T) {
			r, d := newToolRegistry(), newDefinitions()
			tool := defineToolInto[Tst](r, d, "t", Spec{}, false)
			tc.declare(tool)
			if _, ok := r.discover(d); ok && len(d.Errs) == 0 {
				t.Fatalf("no definition error, want %q", tc.want)
			}
			if msg := engine.AllErrors(d.Errs); !strings.Contains(msg, tc.want) {
				t.Errorf("errors:\n%s\nwant one containing %q", msg, tc.want)
			}
		})
	}
}

func TestRemoteToolsAreDeclaredForCallingOnly(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	remote := defineToolInto[Elsewhere](r, d, "elsewhere", Spec{}, true)
	cmd := remote.Command[SingleArgs, string]("run", func(a *SingleArgs, s *CommandSpec) { s.Positional(&a.Name) })
	if tools, ok := r.discover(d); !ok || len(tools) != 0 {
		t.Errorf("a remote tool was exported: %d tools", len(tools))
	}
	if _, ok := d.buildTool(remote.entry); !ok {
		t.Errorf("a remote tool without handlers is not well-defined: %s", engine.AllErrors(d.Errs))
	}
	_ = cmd.Handle(func(*Context, SingleArgs) (string, error) { return "", nil })
	if msg := engine.AllErrors(d.Errs); !strings.Contains(msg, "belongs to a remote tool") {
		t.Errorf("handling a remote command was accepted: %s", msg)
	}
}

func TestKebabNames(t *testing.T) {
	for in, want := range map[string]string{
		"Name": "name", "GitDir": "git-dir", "URLPath": "url-path", "MaxCount": "max-count",
		"HTTP": "http", "Retry2Times": "retry2-times", "ID": "id",
	} {
		if got := kebab(in); got != want {
			t.Errorf("kebab(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestToolCallOutsideAComponentSaysSo(t *testing.T) {
	v, _, _ := newVcs(t)
	_, err := v.commit.Call(func(a *CommitArgs) { a.Message = "m" })
	if err == nil || !strings.Contains(err.Error(), "only available inside a component") {
		t.Errorf("got %v", err)
	}
}

// TestAHandlerRejectsItsInput — a handler's rejection reaches a typed caller
// with its kind and message.
func TestAHandlerRejectsItsInput(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	tool := defineToolInto[Echo](r, d, "echo", Spec{}, false)
	say := tool.Command[EchoArgs, string]("say", func(a *EchoArgs, s *CommandSpec) { s.Positional(&a.Text) })
	_ = say.Handle(func(_ *Context, a EchoArgs) (string, error) {
		if strings.TrimSpace(a.Text) == "" {
			return "", InvalidInput("nothing to say")
		}
		return a.Text, nil
	})
	loopback(t, r, d, golem.AnonymousCaller())

	_, err := say.Call(func(a *EchoArgs) { a.Text = " " })
	var ce *CallError
	if !errors.As(err, &ce) || ce.Kind != CallInvalidInput || ce.Message != "nothing to say" {
		t.Fatalf("a rejected call gave %v", err)
	}
	if got := InvalidInput("bad %d", 1).Error(); got != "golem: invalid input: bad 1" {
		t.Errorf("a bare rejection reads %q", got)
	}
}

type DefaultsArgs struct {
	Include []string
	Tags    map[string]string
}

// TestToolCallDefaultsAreCopiedPerCall — a fill callback that edits a map or
// slice default changes only its own call: the next call sends the declared
// defaults again.
func TestToolCallDefaultsAreCopiedPerCall(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	tool := defineToolInto[Vcs](r, d, "defaults", Spec{Version: "1.0.0", Summary: "defaults"}, false)
	var seen []DefaultsArgs
	cmd := tool.Command[DefaultsArgs, golem.Unit]("run", func(a *DefaultsArgs, s *CommandSpec) {
		s.List(&a.Include).Default([]string{"a", "b"})
		s.Map(&a.Tags).Default(map[string]string{"k": "v"})
	})
	_ = cmd.Handle(func(_ *Context, a DefaultsArgs) (golem.Unit, error) {
		seen = append(seen, a)
		return golem.Unit{}, nil
	})
	if _, ok := r.discover(d); !ok {
		t.Fatalf("tool discovery failed: %s", engine.AllErrors(d.Errs))
	}
	loopback(t, r, d, golem.AnonymousCaller())

	if _, err := cmd.Call(func(a *DefaultsArgs) {
		a.Include[0] = "changed"
		a.Tags["k"] = "changed"
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := cmd.Call(nil); err != nil {
		t.Fatal(err)
	}
	if got := seen[1]; !slices.Equal(got.Include, []string{"a", "b"}) || got.Tags["k"] != "v" {
		t.Errorf("the second call sent %+v", got)
	}
}
