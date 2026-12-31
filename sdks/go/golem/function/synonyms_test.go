package function_test

import (
	"errors"
	"reflect"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/durablestreams"
	"github.com/golemcloud/golem/sdks/go/golem/function"
	"github.com/golemcloud/golem/sdks/go/golem/oplog"
	"github.com/golemcloud/golem/sdks/go/golem/reflection"
	"github.com/golemcloud/golem/sdks/go/golem/retry"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

type counterID struct{ Name string }
type counterState struct{ Value int32 }
type commandArgs struct{ Value int32 }
type functionMarker struct{}

var counter = golem.DefineActor[counterID](golem.Spec{Name: "synonym-counter"})
var counterMethod = counter.Method[golem.Unit, int32]("read")
var counterImpl = counter.Implement(func(counterID) *counterState { return &counterState{} })
var _ = counterImpl.Handle(counterMethod, func(ctx *golem.Context[counterState], _ golem.Unit) int32 {
	return ctx.State.Value
})

var definition = function.DefineFunction[functionMarker]("synonym-function", tool.Spec{})
var command = definition.Command[commandArgs, int32]("echo", func(a *commandArgs, s *function.CommandSpec) {
	s.Positional(&a.Value)
})
var declared = function.DefineFunctionError[string](definition, "rejected", tool.ErrorSpec{Kind: function.UsageError})
var _ = command.Handle(func(_ *tool.Context, a commandArgs) (int32, error) { return a.Value, nil })
var middleware = definition.Middleware[golem.Unit]("synonym-middleware", function.MiddlewareSpec{})
var _ = middleware.Handle(command, func(_ *function.MiddlewareContext[golem.Unit], a commandArgs) (int32, error) {
	return a.Value, nil
})
var universal = function.DefineUniversalFunctionMiddleware[golem.Unit]("synonym-universal", tool.MiddlewareSpec{})
var _ = universal.Handle(func(_ *tool.UniversalMiddlewareContext[golem.Unit]) (golem.Option[golem.TypedValue], error) {
	return golem.None[golem.TypedValue](), nil
})

// assignedTo checks assignability without allowing an explicit type conversion.
func assignedTo[T any](value T) T { return value }

func TestMixedAuthoringKeepsOriginalTypesAndRegistration(t *testing.T) {
	oldActor := assignedTo[*golem.AgentDefinition[counterID, golem.NoConfig]](counter)
	newActor := assignedTo[*golem.ActorDefinition[counterID, golem.NoConfig]](oldActor)
	if newActor != counter || newActor.Name() != "synonym-counter" {
		t.Fatal("actor alias changed the definition")
	}
	oldDefinition := assignedTo[*tool.Definition[functionMarker]](definition)
	newDefinition := assignedTo[*function.Definition[functionMarker]](oldDefinition)
	oldCommand := assignedTo[*tool.Command[functionMarker, commandArgs, int32]](command)
	newCommand := assignedTo[*function.Command[functionMarker, commandArgs, int32]](oldCommand)
	if newDefinition != definition || newCommand != command || middleware.Name() != "synonym-middleware" {
		t.Fatal("function alias changed a definition or command")
	}
	if errs := golem.DefinitionErrors(); len(errs) != 0 {
		t.Fatalf("mixed registrations are invalid: %v", errs)
	}
	if universal.Name() != "synonym-universal" {
		t.Fatal("middleware name changed")
	}
}

func TestMixedErrorsKeepIdentity(t *testing.T) {
	if function.ErrResultDetached != tool.ErrResultDetached || function.ErrOutputDrained != tool.ErrOutputDrained {
		t.Fatal("function facade copied a sentinel")
	}
	oldCase := assignedTo[*tool.ErrorCase[string, functionMarker]](declared)
	if payload, ok := oldCase.Match(declared.New("payload")); !ok || payload != "payload" {
		t.Fatalf("mixed error case lost identity: %q %v", payload, ok)
	}
	var oldError *tool.CallError
	if !errors.As(function.InvalidInput("invalid %s", "value"), &oldError) || oldError.Kind != tool.CallInvalidInput {
		t.Fatal("function error is not a tool error")
	}
	var newError *function.CallError
	if !errors.As(tool.ConstraintViolation("constraint"), &newError) || newError.Kind != function.CallConstraintViolation {
		t.Fatal("tool error is not a function error")
	}
	if function.CallUnknownFunction != tool.CallUnknownTool || golem.ActorInvalidActorID != golem.AgentInvalidAgentID {
		t.Fatal("error kind changed")
	}
	var actorError *golem.ActorError
	if !errors.As(&golem.AgentError{Kind: golem.AgentInvalidInput}, &actorError) || actorError.Kind != golem.ActorInvalidInput {
		t.Fatal("actor error lost identity")
	}
}

func TestMixedStreamsAndNeutralFacade(t *testing.T) {
	writer, stream := golem.NewActorStream[int32]()
	oldWriter := assignedTo[*golem.AgentStreamWriter[int32]](writer)
	oldStream := assignedTo[golem.AgentStream[int32]](stream)
	if err := oldWriter.Write(7); err != nil {
		t.Fatal(err)
	}
	oldWriter.Close()
	if got, err := oldStream.Collect(); err != nil || !reflect.DeepEqual(got, []int32{7}) {
		t.Fatalf("stream values = %v, error = %v", got, err)
	}
	if reflect.TypeFor[function.MapArg[string, int32]]() != reflect.TypeFor[tool.MapArg[string, int32]]() ||
		reflect.TypeFor[function.Ref]() != reflect.TypeFor[tool.Ref]() {
		t.Fatal("neutral facade types changed")
	}
	oldOutput := assignedTo[tool.OutputFailure](function.OutputFailed("reason"))
	if oldOutput.String() != tool.OutputFailed("reason").String() {
		t.Fatal("output failure changed")
	}
	var reader *durablestreams.Reader[int32]
	_ = assignedTo[func() golem.ActorStream[int32]](reader.ActorStream)
	if retry.TargetActorType != retry.TargetAgentType || oplog.ActorInvocationStarted != oplog.AgentInvocationStarted {
		t.Fatal("host constants changed")
	}
}

func TestMixedReflectionAndClientIdentity(t *testing.T) {
	_ = assignedTo[func(golem.Client[counterID]) (golem.AgentID, error)](golem.Client[counterID].ActorID)
	_ = assignedTo[func(golem.Client[counterID]) golem.AgentID](golem.Client[counterID].MustActorID)
	_ = assignedTo[func(*reflection.AgentClient) (golem.AgentID, error)]((*reflection.ActorClient).ActorID)
	_ = assignedTo[func(*reflection.DynamicAgentClient) golem.AgentID]((*reflection.DynamicActorClient).ActorID)
	var old reflection.AgentClient
	actor := assignedTo[*reflection.ActorClient](&old)
	if actor.ActorType().Name() != old.AgentType().Name() {
		t.Fatal("reflected type changed")
	}
	var oldFunction reflection.ToolClient
	newFunction := assignedTo[*reflection.FunctionClient](&oldFunction)
	if newFunction.Function().Name() != oldFunction.Tool().Name() {
		t.Fatal("reflected function changed")
	}
	dynamic := assignedTo[*reflection.DynamicToolClient](reflection.BindFunction("unchanged-name"))
	if dynamic.FunctionName() != dynamic.ToolName() || dynamic.FunctionName() != "unchanged-name" {
		t.Fatal("dynamic function identity changed")
	}
}
