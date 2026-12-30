package tool

import (
	"errors"
	"io"
	"reflect"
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
	typed := toolOutput(witTypes.Some(stringTree("typed")))
	result := typed
	admitToolCall = func(name string, path []string, _ types.TypedSchemaValue, stdin io.Reader, at *time.Time) (link.InvocationOps, error) {
		if name != "accepted" || stdin != nil {
			t.Fatalf("admission %s, %v", name, stdin)
		}
		command, scheduled = path[0], at
		return link.InvocationOps{
			ID:    types.InvocationId{Owner: types.MakeInvocationOwnerTool(name)},
			Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] { return result },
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
		result = witTypes.Err[types.InvocationOutput](types.MakeRpcErrorDenied("denied"))
		if _, err := i.AwaitResult(); err == nil {
			t.Fatal("tool error lost")
		} else {
			var ce *CallError
			if !errors.As(err, &ce) || ce.Kind != CallDenied {
				t.Fatalf("error %T %v", err, err)
			}
		}
		result = typed
	}
	if command != "streamed" || scheduled == nil || !scheduled.Equal(when) {
		t.Fatal("schedule arguments lost")
	}
}

func TestAcceptedToolDecodesEverySharedRPCError(t *testing.T) {
	def := defineToolInto[Gate](newToolRegistry(), newDefinitions(), "accepted-errors", Spec{}, true)
	command := def.Command[golem.Unit, golem.Unit]("plain", nil)
	declared := &ErrorCase[string, struct{}]{info: &toolErrorInfo{tool: "accepted-errors", name: "locked", payload: reflect.TypeFor[string]()}}
	for _, tc := range []struct {
		wire types.RpcError
		kind CallErrorKind
	}{
		{types.MakeRpcErrorProtocolError("protocol"), CallProtocolError},
		{types.MakeRpcErrorDenied("denied"), CallDenied},
		{types.MakeRpcErrorNotFound("not found"), CallUnknownTool},
		{types.MakeRpcErrorRemoteInternalError("internal"), CallInternalError},
		{types.MakeRpcErrorRemoteAgentError(types.MakeAgentErrorInvalidInput("agent input")), CallRemoteAgentError},
		{types.MakeRpcErrorRemoteToolError(types.MakeToolErrorCustomError(types.CustomToolError{Name: "locked", Payload: witOf(golem.EncodeTypedValue("payload"))})), CallDeclaredError},
		{types.MakeRpcErrorConflict("conflict"), CallConflict},
		{types.MakeRpcErrorCancelled("cancelled"), CallCancelled},
		{types.MakeRpcErrorResourceExhausted("quota"), CallResourceExhausted},
		{types.MakeRpcErrorReentrantCall("self"), CallReentrantCall},
	} {
		t.Run(tc.kind.String(), func(t *testing.T) {
			inv := accepted[golem.Unit](command.ce, "accepted-errors", link.InvocationOps{
				ID: types.InvocationId{Owner: types.MakeInvocationOwnerTool("accepted-errors")},
				Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] {
					return witTypes.Err[types.InvocationOutput](tc.wire)
				},
				Status: func() witTypes.Result[host.InvocationStatus, types.RpcError] {
					return witTypes.Err[host.InvocationStatus](tc.wire)
				},
				Cancel: func() witTypes.Result[bool, types.RpcError] { return witTypes.Err[bool](tc.wire) },
			})
			for _, observe := range []func() error{
				func() error { _, err := inv.AwaitResult(); return err },
				func() error { _, err := inv.Status(); return err },
				func() error { _, err := inv.Cancel(); return err },
			} {
				err := observe()
				var ce *CallError
				if !errors.As(err, &ce) || ce.Kind != tc.kind {
					t.Fatalf("shared error became %T %v, want %v", err, err, tc.kind)
				}
				if tc.kind == CallDeclaredError {
					if payload, ok := declared.Match(err); !ok || payload != "payload" {
						t.Fatalf("declared error lost its typed payload: %q, %v", payload, ok)
					}
				}
				if tc.kind == CallRemoteAgentError {
					var ae *golem.AgentError
					if !errors.As(err, &ae) || ae.Kind != golem.AgentInvalidInput {
						t.Fatalf("agent error lost its cause: %v", err)
					}
				}
			}
		})
	}
}

// A result that does not fit the command's declaration is a protocol error,
// for an accepted invocation and for an awaited call.
func TestToolResultThatDoesNotFitTheDeclarationIsAProtocolError(t *testing.T) {
	def := defineToolInto[Gate](newToolRegistry(), newDefinitions(), "misfit", Spec{}, true)
	unit := def.Command[golem.Unit, golem.Unit]("unit", nil)
	text := def.Command[golem.Unit, string]("text", nil)
	value := witTypes.Some(stringTree("value"))
	number := witTypes.Some(types.SchemaValueTree{ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeS32Value(7)}})
	none := witTypes.None[types.SchemaValueTree]()
	previous := startToolCall
	t.Cleanup(func() { startToolCall = previous })
	for name, tc := range map[string]struct {
		result witTypes.Option[types.SchemaValueTree]
		await  func(link.InvocationOps) error
		call   func() error
	}{
		"unexpected value": {
			value,
			func(ops link.InvocationOps) error {
				_, err := accepted[golem.Unit](unit.ce, "misfit", ops).AwaitResult()
				return err
			},
			func() error { _, err := unit.Call(nil); return err },
		},
		"missing value": {
			none,
			func(ops link.InvocationOps) error {
				_, err := accepted[string](text.ce, "misfit", ops).AwaitResult()
				return err
			},
			func() error { _, err := text.Call(nil); return err },
		},
		"value of another type": {
			number,
			func(ops link.InvocationOps) error {
				_, err := accepted[string](text.ce, "misfit", ops).AwaitResult()
				return err
			},
			func() error { _, err := text.Call(nil); return err },
		},
	} {
		t.Run(name, func(t *testing.T) {
			ops := func(output witTypes.Result[types.InvocationOutput, types.RpcError]) link.InvocationOps {
				return link.InvocationOps{
					ID:    types.InvocationId{Owner: types.MakeInvocationOwnerTool("misfit")},
					Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] { return output },
				}
			}
			startToolCall = func(string, []string, types.TypedSchemaValue, io.Reader, Streams) (toolCall, error) {
				return toolCall{wait: func() (toolResult, *types.RpcError) { return toolResult{value: tc.result}, nil }}, nil
			}
			agent := witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputAgent(value))
			for route, err := range map[string]error{
				"accepted": tc.await(ops(toolOutput(tc.result))), "called": tc.call(), "agent output": tc.await(ops(agent)),
			} {
				var ce *CallError
				if !errors.As(err, &ce) || ce.Kind != CallProtocolError {
					t.Errorf("%s: got %T %v, want a protocol error", route, err, err)
				}
			}
		})
	}
}

func stringTree(s string) types.SchemaValueTree {
	return types.SchemaValueTree{ValueNodes: []types.SchemaValueNode{types.MakeSchemaValueNodeStringValue(s)}}
}

func toolOutput(value witTypes.Option[types.SchemaValueTree]) witTypes.Result[types.InvocationOutput, types.RpcError] {
	return witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputTool(value))
}

func TestAcceptedToolDeclaredErrorTransfersACardPayload(t *testing.T) {
	def := defineToolInto[Keys](newToolRegistry(), newDefinitions(), "accepted-cards", Spec{}, true)
	command := def.Command[golem.Unit, golem.Unit]("get", nil)
	declared := &ErrorCase[CardPayload, struct{}]{info: &toolErrorInfo{tool: "accepted-cards", name: "locked", payload: reflect.TypeFor[CardPayload]()}}
	awaits := 0
	inv := accepted[golem.Unit](command.ce, "accepted-cards", link.InvocationOps{
		ID: types.InvocationId{Owner: types.MakeInvocationOwnerTool("accepted-cards")},
		Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] {
			awaits++
			payload := hostValue(t, func(card func() golem.PermissionCard) CardPayload { return CardPayload{Card: card()} })
			return witTypes.Err[types.InvocationOutput](types.MakeRpcErrorRemoteToolError(types.MakeToolErrorCustomError(types.CustomToolError{Name: "locked", Payload: witOf(payload)})))
		},
	})
	for range 2 {
		_, err := inv.AwaitResult()
		first, ok := declared.Match(err)
		if !ok {
			t.Fatalf("accepted error lost its card: %v", err)
		}
		if again, ok := declared.Match(err); !ok || again != first {
			t.Fatal("repeated Match did not keep the decoded card")
		}
		if !held(first.Card) {
			t.Fatal("accepted error released the delivered card")
		}
	}
	if awaits != 2 {
		t.Fatalf("accepted handle cached its result: host called %d times", awaits)
	}
}
