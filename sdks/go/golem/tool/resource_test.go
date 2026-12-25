package tool

import (
	"errors"
	"strings"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	toolCommon "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_common"
)

// ResourceMetadata exposes the same outputs and errors with distinct resource
// selections, plus an ordinary command and a namespace with no declaration.
func ResourceMetadata(t *testing.T) Metadata {
	t.Helper()
	r, d := newToolRegistry(), newDefinitions()
	def := defineToolInto[Files](r, d, "resources", Spec{}, false)
	missing := DefineToolError[golem.Unit](def, "not-found", ErrorSpec{Kind: RuntimeError})
	offline := DefineToolError[golem.Unit](def, "offline", ErrorSpec{Kind: RuntimeError})
	for _, payload := range []string{"result", "stdout", "stderr", ""} {
		name := payload
		if name == "" {
			name = "ordinary"
		}
		_ = def.OutputCommand[golem.Unit, string](name, func(_ *golem.Unit, s *CommandSpec) {
			if payload != "" {
				s.Resource(ResourceReadSpec{Payload: payload, NotFound: "not-found"})
			}
			s.Stdout()
			s.Stderr()
			s.Raises(missing, offline)
		}).Handle(func(_ *OutputContext, _ golem.Unit) (string, error) { return "structured", nil })
	}
	def.Group("namespace")
	return metadataOf(t, r, d, "resources")
}

func TestResourceLowering(t *testing.T) {
	meta := ResourceMetadata(t)
	for _, node := range meta.wit.Commands.Nodes {
		if node.Body.IsNone() {
			continue
		}
		body := node.Body.Some()
		if node.Name == "ordinary" {
			if body.ResourceRead.IsSome() {
				t.Fatal("an ordinary command gained a resource declaration")
			}
			continue
		}
		r := body.ResourceRead.Some()
		if node.Name == "result" {
			if r.Payload.Tag() != toolCommon.ResourcePayloadResult {
				t.Fatal("structured result lowered as a stream")
			}
		} else if r.Payload.Tag() != toolCommon.ResourcePayloadStream || r.Payload.Stream() != node.Name {
			t.Fatalf("%s lost its stream selection", node.Name)
		}
		if r.NotFound.SomeOr("") != "not-found" || len(body.Errors) != 2 {
			t.Fatal("resource selection changed the declared errors")
		}
		if body.Result.IsNone() || body.Stdout.IsNone() || body.Stderr.IsNone() || body.Annotations.IsSome() {
			t.Fatal("resource selection changed outputs or implied annotations")
		}
	}
}

func TestResourceWithoutNotFound(t *testing.T) {
	wit, _, _ := buildToolFor(t, func(r *toolRegistry, d *definitions) {
		def := defineToolInto[Files](r, d, "read", Spec{}, false)
		_ = def.Body[golem.Unit, string](func(_ *golem.Unit, s *CommandSpec) {
			s.Resource(ResourceReadSpec{Payload: "result"})
		}).Handle(func(_ *Context, _ golem.Unit) (string, error) { return "structured", nil })
	})
	r := wit.Commands.Nodes[0].Body.Some().ResourceRead
	if r.IsNone() || r.Some().NotFound.IsSome() {
		t.Fatal("omitted NotFound did not remain absent")
	}
}

func TestResourceDuplicateDeclaration(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	def := defineToolInto[Files](r, d, "read", Spec{}, false)
	_ = def.Body[golem.Unit, string](func(_ *golem.Unit, s *CommandSpec) {
		s.Resource(ResourceReadSpec{Payload: "result"})
		s.Resource(ResourceReadSpec{Payload: "result"})
	}).Handle(func(_ *Context, _ golem.Unit) (string, error) { return "structured", nil })
	if _, ok := r.discover(d); ok || !strings.Contains(engine.AllErrors(d.Errs), "declares Resource more than once") {
		t.Fatalf("duplicate resource declaration was not rejected: %s", engine.AllErrors(d.Errs))
	}
}

func TestResourceAmbiguousError(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	def := defineToolInto[Files](r, d, "read", Spec{}, false)
	missing := DefineToolError[golem.Unit](def, "missing", ErrorSpec{Kind: RuntimeError})
	_ = def.Body[golem.Unit, string](func(_ *golem.Unit, s *CommandSpec) {
		s.Resource(ResourceReadSpec{Payload: "result", NotFound: "missing"})
		s.Raises(missing, missing)
	}).Handle(func(_ *Context, _ golem.Unit) (string, error) { return "structured", nil })
	if _, ok := r.discover(d); ok || !strings.Contains(engine.AllErrors(d.Errs), "exactly once") {
		t.Fatalf("ambiguous not-found error was not rejected: %s", engine.AllErrors(d.Errs))
	}
}

func TestResourceInvalidReferences(t *testing.T) {
	for _, tc := range []struct {
		name string
		spec ResourceReadSpec
		want string
	}{
		{"missing result", ResourceReadSpec{Payload: "result"}, "requires a declared result"},
		{"missing stdout", ResourceReadSpec{Payload: "stdout"}, "requires a declared stdout"},
		{"missing stderr", ResourceReadSpec{Payload: "stderr"}, "requires a declared stderr"},
		{"unknown payload", ResourceReadSpec{Payload: "other"}, "must be result, stdout or stderr"},
		{"empty payload", ResourceReadSpec{}, "must be result, stdout or stderr"},
		{"unknown error", ResourceReadSpec{Payload: "result", NotFound: "missing"}, "must name a declared error"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r, d := newToolRegistry(), newDefinitions()
			def := defineToolInto[Files](r, d, "invalid", Spec{}, false)
			_ = def.Body[golem.Unit, golem.Unit](func(_ *golem.Unit, s *CommandSpec) {
				s.Resource(tc.spec)
			}).Handle(func(_ *Context, _ golem.Unit) (golem.Unit, error) { return golem.Unit{}, nil })
			if _, ok := r.discover(d); ok || !strings.Contains(engine.AllErrors(d.Errs), tc.want) {
				t.Fatalf("expected %q: %s", tc.want, engine.AllErrors(d.Errs))
			}
		})
	}
}

func TestResourceOrdinaryCallsKeepResultsAndErrors(t *testing.T) {
	r, d := newToolRegistry(), newDefinitions()
	def := defineToolInto[Files](r, d, "read", Spec{}, false)
	missing := DefineToolError[golem.Unit](def, "not-found", ErrorSpec{Kind: RuntimeError})
	offline := DefineToolError[golem.Unit](def, "offline", ErrorSpec{Kind: RuntimeError})
	cmd := def.Body[LookupArgs, string](func(a *LookupArgs, s *CommandSpec) {
		s.Positional(&a.Name)
		s.Resource(ResourceReadSpec{Payload: "result", NotFound: "not-found"})
		s.Raises(missing, offline)
	})
	_ = cmd.Handle(func(_ *Context, a LookupArgs) (string, error) {
		switch a.Name {
		case "missing":
			return "", missing.New(golem.Unit{})
		case "offline":
			return "", offline.New(golem.Unit{})
		default:
			return "structured", nil
		}
	})
	loopback(t, r, d, golem.AnonymousCaller())
	for _, tc := range []struct{ input, result, errorName string }{
		{"ok", "structured", ""}, {"missing", "", "not-found"}, {"offline", "", "offline"},
	} {
		got, err := cmd.Call(func(a *LookupArgs) { a.Name = tc.input })
		if tc.errorName == "" {
			if err != nil || got != tc.result {
				t.Fatalf("ordinary result = %q, %v", got, err)
			}
		} else {
			var ce *CallError
			if !errors.As(err, &ce) || ce.Kind != CallDeclaredError || ce.ErrorName != tc.errorName {
				t.Fatalf("ordinary %s error = %v", tc.errorName, err)
			}
		}
	}
}
