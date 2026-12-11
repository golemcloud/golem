package tool

import (
	"sync"

	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// nativeCall owns execution independently of the result observer. Detaching
// never ends execution; the last unclaimed payload is released when it arrives.
func nativeCall(run func() toolOutcome, cancel func(), stdout, stderr *byteReader) toolCall {
	call, _ := nativeCallExecution(run, cancel, stdout, stderr)
	return call
}

// The completion signal closes after execution and any detached panic reporting.
func nativeCallExecution(run func() toolOutcome, cancel func(), stdout, stderr *byteReader) (toolCall, <-chan struct{}) {
	var mu sync.Mutex
	done := make(chan struct{})
	var outcome toolOutcome
	var panicked any
	settled, detached, claimed := false, false, false
	go func() {
		defer close(done)
		defer func() {
			r := recover()
			mu.Lock()
			panicked = r
			settled = true
			dispose := detached && !claimed
			if dispose {
				claimed = true
				panicked = nil
			}
			mu.Unlock()
			if dispose {
				outcome.dispose()
			}
			if dispose && r != nil {
				link.TrapPanic("detached tool invocation", r)
			}
		}()
		outcome = run()
	}()
	return toolCall{
		stdout: stdout, stderr: stderr,
		wait: func() (witTypes.Option[types.TypedSchemaValue], *types.ToolRpcError) {
			<-done
			mu.Lock()
			defer mu.Unlock()
			if detached || claimed {
				panic("golem: native result already released")
			}
			claimed = true
			if panicked != nil {
				r := panicked
				panicked = nil
				panic(r)
			}
			return outcome.result, outcome.err
		},
		cancel: cancel,
		drop: func() {
			mu.Lock()
			if detached {
				mu.Unlock()
				return
			}
			detached = true
			dispose := settled && !claimed
			var unclaimedPanic any
			if dispose {
				claimed = true
				unclaimedPanic, panicked = panicked, nil
			}
			mu.Unlock()
			if dispose {
				outcome.dispose()
			}
			if unclaimedPanic != nil {
				link.TrapPanic("detached tool invocation", unclaimedPanic)
			}
		},
	}, done
}
