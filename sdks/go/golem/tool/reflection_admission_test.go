package tool_test

import (
	"errors"
	"io"
	"reflect"
	"testing"
	"time"

	core "github.com/golemcloud/golem/sdks/go/core/schema"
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
		toolOutput := func(value witTypes.Option[types.SchemaValueTree]) witTypes.Result[types.InvocationOutput, types.RpcError] {
			return witTypes.Ok[types.InvocationOutput, types.RpcError](types.MakeInvocationOutputTool(value))
		}
		output := toolOutput(witTypes.Some(witOf(golem.EncodeTypedValue("/result")).Value))
		ops := link.InvocationOps{
			ID: id,
			Status: func() witTypes.Result[host.InvocationStatus, types.RpcError] {
				return witTypes.Ok[host.InvocationStatus, types.RpcError](host.InvocationStatusCompleted)
			},
			Cancel: func() witTypes.Result[bool, types.RpcError] { return witTypes.Ok[bool, types.RpcError](false) },
			Await:  func() witTypes.Result[types.InvocationOutput, types.RpcError] { return output },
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
		} else if value.Unwrap() != core.SchemaValue(core.StringValue{Value: "/result"}) {
			t.Fatalf("dynamic result %v", value)
		}
		if _, err := dynamic.Trigger(path, input, nil); err != nil {
			t.Fatal(err)
		}
		if admissions != 4 || reconstructions != 2 {
			t.Fatalf("admissions %d, reconstructions %d", admissions, reconstructions)
		}
		output = witTypes.Err[types.InvocationOutput](types.MakeRpcErrorRemoteToolError(types.MakeToolErrorCustomError(types.CustomToolError{Name: "not-found", Payload: witOf(golem.EncodeTypedValue("missing"))})))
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
		for name, misfit := range map[string]witTypes.Option[types.SchemaValueTree]{
			"a value of another type": witTypes.Some(witOf(golem.EncodeTypedValue(int32(7))).Value),
			"a missing value":         witTypes.None[types.SchemaValueTree](),
		} {
			output = toolOutput(misfit)
			var ce *tool.CallError
			if _, err := rebuilt.AwaitResult(); !errors.As(err, &ce) || ce.Kind != tool.CallProtocolError {
				t.Fatalf("%s gave %v, want a protocol error", name, err)
			}
		}
	}
}
