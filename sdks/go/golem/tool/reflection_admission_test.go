package tool_test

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
	"github.com/golemcloud/golem/sdks/go/golem/reflection"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

func TestReflectedAndDynamicToolAdmissionAndReconstruction(t *testing.T) {
	client := reflection.ToolOf(tool.FilesMetadata(t)).Bind()
	dynamic := reflection.BindTool("files")
	path := []string{"index", "add"}
	args := map[string]any{"path": "/file", "force": false, "retries": 1}
	input := golem.EncodeTypedValue(addArgs{Path: "/file", Retries: 1})
	when := time.Unix(123, 456)
	oldAdmit, oldGet := link.AdmitToolCall, link.GetInvocationOps
	t.Cleanup(func() { link.AdmitToolCall, link.GetInvocationOps = oldAdmit, oldGet })
	for _, owner := range []types.InvocationOwner{
		types.MakeInvocationOwnerTool("files"), types.MakeInvocationOwnerAgent(types.AgentId{}),
	} {
		id := types.InvocationId{Owner: owner}
		admissions, reconstructions := 0, 0
		var scheduled *time.Time
		output := witTypes.Ok[witTypes.Option[types.TypedSchemaValue], types.RpcError](witTypes.Some(witOf(golem.EncodeTypedValue("/result"))))
		var expected []*link.ToolResultDecoder
		ops := link.InvocationOps{
			ID: id,
			AwaitTool: func(d *link.ToolResultDecoder) witTypes.Result[witTypes.Option[types.SchemaValueTree], types.RpcError] {
				expected = append(expected, d)
				if output.IsErr() {
					return witTypes.Err[witTypes.Option[types.SchemaValueTree]](output.Err())
				}
				return witTypes.Ok[witTypes.Option[types.SchemaValueTree], types.RpcError](witTypes.Some(output.Ok().Some().Value))
			},
			Status: func() witTypes.Result[host.InvocationStatus, types.RpcError] {
				return witTypes.Ok[host.InvocationStatus, types.RpcError](host.InvocationStatusCompleted)
			},
			Cancel: func() witTypes.Result[bool, types.RpcError] { return witTypes.Ok[bool, types.RpcError](false) },
			Await: func() witTypes.Result[types.InvocationOutput, types.RpcError] {
				if output.IsErr() {
					return witTypes.Err[types.InvocationOutput](output.Err())
				}
				return witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputTool(output.Ok()))
			},
		}
		link.AdmitToolCall = func(name string, gotPath []string, _ types.TypedSchemaValue, stdin io.Reader, at *time.Time) (link.InvocationOps, error) {
			if name != "files" || !reflect.DeepEqual(gotPath, path) || stdin != nil {
				t.Fatalf("admission %q %v %v", name, gotPath, stdin)
			}
			admissions++
			scheduled = at
			return ops, nil
		}
		link.GetInvocationOps = func(got types.InvocationId) link.InvocationOps {
			if !reflect.DeepEqual(got, id) {
				t.Fatalf("reconstructed ID %v, want %v", got, id)
			}
			reconstructions++
			return ops
		}
		handle, err := client.Trigger(path, args, nil)
		if err != nil {
			t.Fatal(err)
		}
		if got, err := handle.AwaitResult(); got != "/result" || err != nil {
			t.Fatalf("reflected result %v, %v", got, err)
		}
		rebuilt, err := client.Invocation(path, handle.ID())
		if err != nil {
			t.Fatal(err)
		}
		if got, err := rebuilt.AwaitResult(); got != "/result" || err != nil {
			t.Fatalf("rebuilt result %v, %v", got, err)
		}
		if status, err := rebuilt.Status(); status != golem.InvocationCompleted || err != nil {
			t.Fatalf("status %v, %v", status, err)
		}
		if cancelled, err := rebuilt.Cancel(); cancelled || err != nil {
			t.Fatalf("cancel %v, %v", cancelled, err)
		}
		if _, err := client.Schedule(when, path, args); err != nil || scheduled == nil || !scheduled.Equal(when) {
			t.Fatalf("schedule %v, %v", scheduled, err)
		}
		dh, err := dynamic.Schedule(when, path, input)
		if err != nil {
			t.Fatal(err)
		}
		if value, err := dynamic.Invocation(path, dh.ID()).AwaitResult(); err != nil {
			t.Fatal(err)
		} else if decoded, err := golem.DecodeTypedValue[string](value.Unwrap()); decoded != "/result" || err != nil {
			t.Fatalf("dynamic result %v, %v", decoded, err)
		}
		if _, err := dynamic.Trigger(path, input, nil); err != nil {
			t.Fatal(err)
		}
		if admissions != 4 || reconstructions != 2 {
			t.Fatalf("admissions %d, reconstructions %d", admissions, reconstructions)
		}
		output = witTypes.Err[witTypes.Option[types.TypedSchemaValue]](types.MakeRpcErrorRemoteToolError(types.MakeToolErrorCustomError(types.CustomToolError{Name: "not-found", Payload: witOf(golem.EncodeTypedValue("missing"))})))
		for _, await := range []func() error{
			func() error { _, err := rebuilt.AwaitResult(); return err },
			func() error { _, err := dh.AwaitResult(); return err },
		} {
			var ce *tool.CallError
			if err := await(); !errors.As(err, &ce) || ce.Kind != tool.CallDeclaredError || ce.ErrorName != "not-found" {
				t.Fatalf("custom error %v", err)
			}
			if payload, err := golem.DecodeTypedValue[string](ce.Payload()); payload != "missing" || err != nil {
				t.Fatalf("error payload %q, %v", payload, err)
			}
		}
		output = witTypes.Ok[witTypes.Option[types.TypedSchemaValue], types.RpcError](witTypes.Some(witOf(golem.EncodeTypedValue(int32(7)))))
		var ce *tool.CallError
		if _, err := rebuilt.AwaitResult(); !errors.As(err, &ce) || ce.Kind != tool.CallInvalidResult {
			t.Fatalf("invalid result %v", err)
		}
		if len(expected) != 4 {
			t.Fatalf("%d awaits named their declared result, want the four reflected ones", len(expected))
		}
		for _, d := range expected {
			graph := d.Expected().Some()
			if tag := graph.TypeNodes[graph.Root].Body.Tag(); d != expected[0] || tag != types.SchemaTypeBodyStringType {
				t.Fatalf("a reflected await names %p of type tag %d", d, tag)
			}
		}
	}
}
