// Package caller is the Go caller of the tool streaming matrix: it invokes
// whichever SDK's matrix-core provider the deployment binds, through the
// generated guest tool client.
package caller

import (
	"errors"
	"fmt"
	"io"
	"time"

	matrixcore "golem.local/bridge/matrix-core-tool-guest-client"
	stdinprobe "golem.local/bridge/stdin-probe-tool-guest-client"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

type ID struct{ Name string }

var Caller = golem.DefineAgent[ID](golem.Spec{Name: "GoToolStreamingCaller"})

type Observation struct {
	Provider         string
	Command          string
	NormalizedSource string
	WeightedSize     int64
	LabelSummary     string
	Principal        string
	OwnerAgentId     string
	ErrorField       string
	ErrorReason      string
	ErrorRetryable   bool
}

var MatrixCoreObservation = Caller.Method[golem.Unit, Observation]("matrix_core_observation")
var AcceptedMatrixStart = Caller.Method[golem.Unit, []string]("accepted_matrix_start")
var AcceptedMatrixObserve = Caller.Method[AcceptedMatrixIDs, Observation]("accepted_matrix_observe")

type AcceptedMatrixIDs struct{ IDs []string }

// StdinReleased calls a command that returns without reading its stdin, with
// a pipe nobody writes as that stdin, and reports whether the call closed the
// pipe once the tool stopped consuming it.
var StdinReleased = Caller.Method[golem.Unit, bool]("stdin_released")

// watchedPipe is a stdin source that reports its Close.
type watchedPipe struct {
	*io.PipeReader
	closed chan struct{}
}

func (p watchedPipe) Close() error {
	close(p.closed)
	return p.PipeReader.Close()
}

type state struct{}

func fillMatrixSuccess(a *matrixcore.ArtifactInspectArgs) {
	a.Request = matrixcore.ArtifactInspectInRequest{
		Source:     "matrix.sample",
		Dimensions: matrixcore.Dimensions{Width: 3, Height: 5},
		Labels:     []string{"north", "east", "south"},
	}
	a.Multiplier = 7
}

func fillMatrixRejection(a *matrixcore.ArtifactInspectArgs) {
	a.Request = matrixcore.ArtifactInspectInRequest{
		Source:     "reject.me",
		Dimensions: matrixcore.Dimensions{Width: 13, Height: 5},
		Labels:     []string{"unused", "error"},
	}
	a.Multiplier = 2
}

func matrixObservation(success matrixcore.ArtifactInspectOut, rejected matrixcore.ArtifactInspectErrorsInRejected) Observation {
	return Observation{
		Provider:         success.Provider,
		Command:          success.Command,
		NormalizedSource: success.NormalizedSource,
		WeightedSize:     success.WeightedSize,
		LabelSummary:     success.LabelSummary,
		Principal:        success.Principal,
		OwnerAgentId:     success.OwnerAgentID,
		ErrorField:       rejected.Field,
		ErrorReason:      rejected.Reason,
		ErrorRetryable:   rejected.Retryable,
	}
}

func init() {
	impl := Caller.Implement(func(ID) *state { return &state{} })
	impl.Handle(StdinReleased, func(_ *golem.Context[state], _ golem.Unit) bool {
		r, w := io.Pipe()
		defer w.Close()
		src := watchedPipe{PipeReader: r, closed: make(chan struct{})}
		if _, err := stdinprobe.Ignore.Call(func(a *stdinprobe.IgnoreArgs) { a.Stdin = src }); err != nil {
			panic(fmt.Sprintf("stdin-probe ignore: %v", err))
		}
		select {
		case <-src.closed:
			return true
		case <-time.After(10 * time.Second):
			return false
		}
	})
	impl.Handle(MatrixCoreObservation, func(_ *golem.Context[state], _ golem.Unit) Observation {
		success, err := matrixcore.ArtifactInspect.Call(fillMatrixSuccess)
		if err != nil {
			panic(fmt.Sprintf("matrix-core inspect: %v", err))
		}
		_, err = matrixcore.ArtifactInspect.Call(fillMatrixRejection)
		rejected, ok := matrixcore.ErrRejected.Match(err)
		if !ok {
			panic(fmt.Sprintf("matrix-core reject.me gave %v", err))
		}
		return matrixObservation(success, rejected)
	})
	impl.Handle(AcceptedMatrixStart, func(_ *golem.Context[state], _ golem.Unit) []string {
		success := matrixcore.ArtifactInspect.MustTrigger(fillMatrixSuccess)
		rejected := matrixcore.ArtifactInspect.MustSchedule(time.Unix(0, 0), fillMatrixRejection)
		future := matrixcore.ArtifactInspect.MustSchedule(time.Unix(4102444800, 0), fillMatrixSuccess)
		if !golem.Must(future.Cancel()) {
			panic("future scheduled matrix invocation was not cancelled")
		}
		ids := []golem.InvocationID{success.ID(), rejected.ID(), future.ID()}
		out := make([]string, len(ids))
		for index, id := range ids {
			out[index] = id.String()
			if golem.Must(golem.ParseInvocationID(out[index])) != id {
				panic("accepted matrix invocation ID round trip changed")
			}
		}
		return out
	})
	impl.Handle(AcceptedMatrixObserve, func(_ *golem.Context[state], in AcceptedMatrixIDs) Observation {
		if len(in.IDs) != 3 {
			panic("expected success, declared-error and cancelled matrix invocation IDs")
		}
		handles := make([]*golem.Invocation[matrixcore.ArtifactInspectOut], 3)
		for index, text := range in.IDs {
			id := golem.Must(golem.ParseInvocationID(text))
			handles[index] = matrixcore.ArtifactInspect.Invocation(id)
			if handles[index].ID() != id || id.String() != text {
				panic("reconstructed matrix invocation ID changed")
			}
			for _, earlier := range in.IDs[:index] {
				if earlier == text {
					panic("accepted matrix invocation IDs must be distinct")
				}
			}
		}
		var observation Observation
		var cancelledTerminal string
		for attempt := range 2 {
			success := golem.Must(handles[0].AwaitResult())
			_, err := handles[1].AwaitResult()
			rejected, ok := matrixcore.ErrRejected.Match(err)
			if !ok {
				panic(fmt.Sprintf("accepted matrix reject.me gave %v", err))
			}
			current := matrixObservation(success, rejected)
			if attempt != 0 && current != observation {
				panic("completed matrix invocation result changed")
			}
			observation = current
			_, err = handles[2].AwaitResult()
			var remote *tool.CallError
			if !errors.As(err, &remote) || remote.Kind != tool.CallCancelled {
				panic(fmt.Sprintf("cancelled matrix invocation: %v", err))
			}
			if attempt != 0 && remote.Error() != cancelledTerminal {
				panic("cancelled matrix invocation result changed")
			}
			cancelledTerminal = remote.Error()
			for _, handle := range handles {
				if golem.Must(handle.Cancel()) {
					panic("terminal matrix invocation was cancelled again")
				}
			}
		}
		return observation
	})
}
