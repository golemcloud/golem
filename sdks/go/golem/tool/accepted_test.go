package tool

import (
	"errors"
	"io"
	"testing"
	"time"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	host "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_agent_host"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

func TestAcceptedToolUsesInvocationAndTypedDecoder(t *testing.T) {
	def := defineToolInto[Gate](newToolRegistry(), newDefinitions(), "accepted", Spec{}, true)
	plain := def.Command[golem.Unit, string]("plain", nil)
	streamed := def.OutputCommand[golem.Unit, string]("streamed", func(_ *golem.Unit, s *CommandSpec) { s.Stdout() })
	previous := admitToolCall
	t.Cleanup(func() { admitToolCall = previous })
	when := time.Unix(123, 456)
	var scheduled *time.Time
	var command string
	result := witTypes.Ok[witTypes.Option[types.TypedSchemaValue], types.ToolRpcError](witTypes.Some(types.TypedSchemaValue{Value: types.SchemaValueTree{ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue("typed")}}}))
	admitToolCall = func(name string, path []string, _ types.TypedSchemaValue, stdin io.Reader, at *time.Time) (link.InvocationOps, error) {
		if name != "accepted" || stdin != nil {
			t.Fatalf("admission %s, %v", name, stdin)
		}
		command, scheduled = path[0], at
		return link.InvocationOps{
			ID: types.InvocationId{Owner: types.MakeInvocationOwnerTool(name)},
			Await: func() witTypes.Result[types.InvocationOutput, host.RpcError] {
				return witTypes.Ok[types.InvocationOutput, host.RpcError](types.MakeInvocationOutputTool(result))
			},
		}, nil
	}
	for _, start := range []func() (*golem.Invocation[string], error){
		func() (*golem.Invocation[string], error) { return plain.Trigger(nil) },
		func() (*golem.Invocation[string], error) { return streamed.Schedule(when, nil) },
	} {
		i, err := start()
		if err != nil {
			t.Fatal(err)
		}
		if i.ID().ToolName != "accepted" {
			t.Fatal("lost standalone owner")
		}
		if value, err := i.AwaitResult(); value != "typed" || err != nil {
			t.Fatalf("result %q, %v", value, err)
		}
		result = witTypes.Err[witTypes.Option[types.TypedSchemaValue]](types.MakeToolRpcErrorDenied("denied"))
		if _, err := i.AwaitResult(); err == nil {
			t.Fatal("tool error lost")
		} else {
			var ce *CallError
			if !errors.As(err, &ce) || ce.Kind != CallDenied {
				t.Fatalf("error %T %v", err, err)
			}
		}
		result = witTypes.Ok[witTypes.Option[types.TypedSchemaValue], types.ToolRpcError](witTypes.Some(types.TypedSchemaValue{Value: types.SchemaValueTree{ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue("typed")}}}))
	}
	if command != "streamed" || scheduled == nil || !scheduled.Equal(when) {
		t.Fatal("schedule arguments lost")
	}
}
