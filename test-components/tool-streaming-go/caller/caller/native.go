package caller

import (
	"errors"
	"fmt"
	"io"
	"time"

	"github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/reflection"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

// NativeConfig is separate from the matrix agent so ordinary matrix calls do
// not require a configured secret.
type NativeConfig struct{ Secret golem.Secret[string] }

type NativeID struct{ Name string }
type NativeCancelStreamInput struct{ AfterStart bool }
type NativeDetachOwnedInput struct{ Fail bool }

var NativeCaller = golem.DefineConfiguredAgent[NativeID, NativeConfig](golem.Spec{Name: "GoToolNativeLifecycleCaller"})

var (
	NativeCancelStream      = NativeCaller.Method[NativeCancelStreamInput, string]("native_cancel_stream")
	NativeCancelOwned       = NativeCaller.Method[golem.Unit, string]("native_cancel_owned")
	NativeDetachOwned       = NativeCaller.Method[NativeDetachOwnedInput, string]("native_detach_owned")
	NativeConcurrentStreams = NativeCaller.Method[golem.Unit, string]("native_concurrent_streams")
	NativeAcceptedHandles   = NativeCaller.Method[golem.Unit, []string]("native_accepted_handles")
	NativeAcceptedRebuild   = NativeCaller.Method[NativeAcceptedIDs, []string]("native_accepted_rebuild")
)

type NativeAcceptedIDs struct {
	TriggeredID     string
	ScheduledID     string
	DeclaredErrorID string
}

type nativeRunInput struct{ Mode string }
type nativeEchoInput struct {
	Value golem.Secret[string]
	Fail  bool
}
type nativeStringInput struct{ Value string }

// nativeText is the text of a dynamic result, which has no schema.
func nativeText(result golem.Option[schema.SchemaValue]) string {
	return result.Unwrap().(schema.StringValue).Value
}

func nativeControl() string {
	result := golem.Must(reflection.BindTool("streaming").Call([]string{"no-stream"}, golem.EncodeTypedValue(nativeStringInput{Value: "control"})))
	if text := nativeText(result); text != "no-stream:control" {
		panic(fmt.Sprintf("control result %q", text))
	}
	return "control"
}

func nativeAcceptedText(handle *golem.Invocation[golem.Option[schema.SchemaValue]], want string) string {
	for range 2 {
		value := golem.Must(handle.AwaitResult())
		if text := nativeText(value); text != want {
			panic(fmt.Sprintf("accepted result %q, want %q", text, want))
		}
	}
	return want
}

type nativeMatrixRejection struct {
	Field     string
	Reason    string
	Retryable bool
}

func nativeMatrixClient() *reflection.ToolClient {
	metadata, found := reflection.DiscoverTool("matrix-core")
	if !found {
		panic("matrix-core tool was not bound")
	}
	return metadata.Bind()
}

func nativeAcceptedRejection(handle *golem.Invocation[any]) string {
	for range 2 {
		_, err := handle.AwaitResult()
		var failure *tool.CallError
		if !errors.As(err, &failure) || failure.Kind != tool.CallDeclaredError || failure.ErrorName != "rejected" {
			panic(fmt.Sprintf("accepted declared error: %v", err))
		}
		payload := golem.Must(golem.DecodeTypedValue[nativeMatrixRejection](failure.Payload()))
		if payload != (nativeMatrixRejection{Field: "request.source", Reason: "unsupported source", Retryable: false}) {
			panic(fmt.Sprintf("accepted rejection payload: %+v", payload))
		}
	}
	return "rejected|request.source|unsupported source|false"
}

func nativeRebuildAccepted(ids NativeAcceptedIDs) []string {
	client := reflection.BindTool("streaming")
	triggered := golem.Must(golem.ParseInvocationID(ids.TriggeredID))
	scheduled := golem.Must(golem.ParseInvocationID(ids.ScheduledID))
	failed := golem.Must(golem.ParseInvocationID(ids.DeclaredErrorID))
	for _, id := range []golem.InvocationID{triggered, scheduled, failed} {
		if rebuilt := golem.Must(golem.ParseInvocationID(id.String())); rebuilt != id {
			panic("accepted invocation ID round trip changed")
		}
	}
	return []string{
		nativeAcceptedText(client.Invocation([]string{"no-stream"}, triggered), "no-stream:accepted"),
		nativeAcceptedText(client.Invocation([]string{"no-stream"}, scheduled), "no-stream:scheduled-accepted"),
		nativeAcceptedRejection(golem.Must(nativeMatrixClient().Invocation([]string{"artifact", "inspect"}, failed))),
	}
}

func requireCancelled(err error) {
	var failure *tool.CallError
	if !errors.As(err, &failure) || failure.Kind != tool.CallCancelled {
		panic(fmt.Sprintf("expected native cancellation, got %v", err))
	}
}

func readNativeMarker(reader io.Reader) {
	marker := make([]byte, len("marker:"))
	if _, err := io.ReadFull(reader, marker); err != nil || string(marker) != "marker:" {
		panic(fmt.Sprintf("native start checkpoint %q, %v", marker, err))
	}
}

func init() {
	impl := NativeCaller.Implement(func(NativeID) *state { return &state{} })
	impl.Handle(NativeCancelStream, func(_ *golem.Context[state], in NativeCancelStreamInput) string {
		reader, writer := io.Pipe()
		defer reader.Close()
		defer writer.Close()
		inv := golem.Must(reflection.BindTool("streaming").Start([]string{"run"}, golem.EncodeTypedValue(nativeRunInput{Mode: "cancelled-echo"}), reader, tool.Streams{Stdout: true}))
		if in.AfterStart {
			stdout := inv.Stdout()
			defer stdout.Close()
			readNativeMarker(stdout)
		}
		inv.Cancel()
		_, err := inv.Wait()
		requireCancelled(err)
		inv.Detach()
		inv.Cancel()
		_, cached := inv.Wait()
		if cached != err {
			panic("cancellation cache changed")
		}
		return "cancelled:" + nativeControl()
	})
	impl.Handle(NativeCancelOwned, func(ctx *golem.Context[state], _ golem.Unit) string {
		secret := ctx.Config(NativeCaller).Secret
		inv := golem.Must(reflection.BindTool("streaming").Start([]string{"echo-secret"}, golem.EncodeTypedValue(nativeEchoInput{Value: secret}), nil, tool.Streams{}))
		// Cancel before yielding to the execution goroutine. The canonical ABI
		// can still return synchronously; that completion must win unchanged.
		inv.Cancel()
		_, err := inv.Wait()
		outcome := "completed"
		if err != nil {
			requireCancelled(err)
			outcome = "cancelled"
		}
		inv.Detach()
		_, cached := inv.Wait()
		if cached != err {
			panic("owned cancellation cache changed")
		}
		return outcome + ":" + nativeControl()
	})
	impl.Handle(NativeDetachOwned, func(ctx *golem.Context[state], in NativeDetachOwnedInput) string {
		secret := ctx.Config(NativeCaller).Secret
		inv := golem.Must(reflection.BindTool("streaming").Start([]string{"echo-secret"}, golem.EncodeTypedValue(nativeEchoInput{Value: secret, Fail: in.Fail}), nil, tool.Streams{}))
		// Delivery is detached before execution can publish its resource-bearing
		// success or custom error. The native import must still execute.
		inv.Detach()
		if _, err := inv.Wait(); !errors.Is(err, tool.ErrResultDetached) {
			panic(fmt.Sprintf("detach: %v", err))
		}
		return "detached:" + nativeControl()
	})
	impl.Handle(NativeConcurrentStreams, func(_ *golem.Context[state], _ golem.Unit) string {
		client := reflection.BindTool("streaming")
		reader, writer := io.Pipe()
		defer reader.Close()
		defer writer.Close()
		cancelled := golem.Must(client.Start([]string{"run"}, golem.EncodeTypedValue(nativeRunInput{Mode: "cancelled-echo"}), reader, tool.Streams{Stdout: true}))
		stdout := cancelled.Stdout()
		defer stdout.Close()
		readNativeMarker(stdout)
		// The Rust provider's nested mode invokes another streaming tool and
		// forwards its output while awaiting its result.
		siblingIn, siblingWriter := io.Pipe()
		defer siblingIn.Close()
		defer siblingWriter.Close()
		sibling := golem.Must(client.Start([]string{"run"}, golem.EncodeTypedValue(nativeRunInput{Mode: "nested"}), siblingIn, tool.Streams{Stdout: true}))
		siblingOut := sibling.Stdout()
		defer siblingOut.Close()
		readNativeMarker(siblingOut)
		cancelled.Cancel()
		_, err := cancelled.Wait()
		requireCancelled(err)
		// Keep the sibling's stdin open until cancellation has settled, so
		// successful output proves that the sibling remained live.
		golem.Must(io.WriteString(siblingWriter, "sibling"))
		golem.Must0(siblingWriter.Close())
		remaining := golem.Must(io.ReadAll(siblingOut))
		golem.Must(sibling.Wait())
		if string(remaining) != "sibling" {
			panic(fmt.Sprintf("sibling output %q", remaining))
		}
		return "cancelled|marker:sibling|" + nativeControl()
	})
	impl.Handle(NativeAcceptedHandles, func(_ *golem.Context[state], _ golem.Unit) []string {
		client := reflection.BindTool("streaming")
		handle := golem.Must(client.Trigger([]string{"no-stream"}, golem.EncodeTypedValue(nativeStringInput{Value: "accepted"}), nil))
		id := golem.Must(golem.ParseInvocationID(handle.ID().String()))
		scheduled := golem.Must(client.Schedule(time.Now().Add(time.Hour), []string{"no-stream"}, golem.EncodeTypedValue(nativeStringInput{Value: "must-not-run"})))
		scheduledID := golem.Must(golem.ParseInvocationID(scheduled.ID().String()))
		rebuilt := client.Invocation([]string{"no-stream"}, scheduledID)
		if !golem.Must(rebuilt.Cancel()) {
			panic("scheduled invocation was not cancelled")
		}
		_, err := rebuilt.AwaitResult()
		requireCancelled(err)
		executed := golem.Must(client.Schedule(time.Now().Add(25*time.Millisecond), []string{"no-stream"}, golem.EncodeTypedValue(nativeStringInput{Value: "scheduled-accepted"})))
		executedID := golem.Must(golem.ParseInvocationID(executed.ID().String()))
		failed := golem.Must(nativeMatrixClient().Trigger([]string{"artifact", "inspect"}, map[string]any{
			"request": map[string]any{
				"source": "reject.me", "dimensions": map[string]any{"width": 13, "height": 5},
				"labels": []any{"unused", "error"},
			},
			"multiplier": "2",
		}, nil))
		failedID := golem.Must(golem.ParseInvocationID(failed.ID().String()))
		ids := []golem.InvocationID{id, scheduledID, executedID, failedID}
		out := make([]string, len(ids))
		for index, accepted := range ids {
			out[index] = accepted.String()
			if golem.Must(golem.ParseInvocationID(out[index])) != accepted {
				panic("accepted invocation ID round trip changed")
			}
		}
		// These calls share this serial agent's queue. Observe their results
		// from a later invocation, after this method releases the queue.
		return out
	})
	impl.Handle(NativeAcceptedRebuild, func(_ *golem.Context[state], ids NativeAcceptedIDs) []string {
		return nativeRebuildAccepted(ids)
	})
}
