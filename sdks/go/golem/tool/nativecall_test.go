package tool

import (
	"sync/atomic"
	"testing"

	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

func TestNativeCallStartsBeforeWaitAndDetachDoesNotCancel(t *testing.T) {
	entered, settle, finished := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var cancelled atomic.Int32
	call := nativeCall(func() toolOutcome {
		close(entered)
		<-settle
		defer close(finished)
		return toolOutcome{result: witTypes.None[types.TypedSchemaValue]()}
	}, func() { cancelled.Add(1) }, nil, nil)
	<-entered
	call.drop()
	call.drop()
	if cancelled.Load() != 0 {
		t.Fatal("detach cancelled native execution")
	}
	close(settle)
	<-finished
}

func TestNativeCallCancelSettlesWaitAndTerminalCacheIsImmutable(t *testing.T) {
	entered, settle := make(chan struct{}), make(chan struct{})
	call := guardCancel(nativeCall(func() toolOutcome {
		close(entered)
		<-settle
		e := types.MakeRpcErrorCancelled("cancelled")
		return toolOutcome{err: &e}
	}, func() { close(settle) }, nil, nil))
	i := newInvocation(call, func(c toolCall) (int, error) {
		_, err := c.wait()
		return 0, toolCallErrorFromWit("native", nil, *err)
	})
	<-entered
	i.Cancel()
	_, first := i.Wait()
	i.Detach()
	i.Cancel()
	_, second := i.Wait()
	if first == nil || second != first {
		t.Fatalf("terminal cache changed: %v -> %v", first, second)
	}
}

func TestNativeCallPanicHasExactlyOneOwner(t *testing.T) {
	for _, order := range []string{"panic-before-detach", "detach-before-panic", "wait-observed"} {
		t.Run(order, func(t *testing.T) {
			previous := link.TrapPanic
			t.Cleanup(func() { link.TrapPanic = previous })
			reports := make(chan any, 2)
			release := make(chan struct{})
			failure := &struct{ message string }{"native execution failed"}
			var call toolCall
			link.TrapPanic = func(region string, value any) {
				if region != "detached tool invocation" {
					t.Errorf("panic region %q", region)
				}
				// Reporting must not hold the execution mutex.
				call.drop()
				reports <- value
			}
			var done <-chan struct{}
			call, done = nativeCallExecution(func() toolOutcome {
				<-release
				panic(failure)
			}, func() {}, nil, nil)
			if order == "detach-before-panic" {
				call.drop()
			}
			close(release)
			<-done
			if order == "wait-observed" {
				inv := newInvocation(call, func(raw toolCall) (int, error) {
					raw.wait()
					return 0, nil
				})
				for range 2 {
					func() {
						defer func() {
							if got := recover(); got != failure {
								t.Errorf("observed panic %v, want %v", got, failure)
							}
						}()
						_, _ = inv.Wait()
					}()
				}
				inv.Detach()
			} else {
				call.drop()
				if got := <-reports; got != failure {
					t.Errorf("reported panic %v, want %v", got, failure)
				}
			}
			call.drop()
			select {
			case got := <-reports:
				t.Fatalf("panic reported more than once or after observation: %v", got)
			default:
			}
		})
	}
}
