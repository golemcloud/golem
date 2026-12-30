// Package impl is the IMPLEMENTATION of the logging agent: one record per
// level, through slog, the standard log package, and the raw logging.Log.
package impl

import (
	"fmt"
	"iter"
	"log"
	"log/slog"
	"os"
	"time"

	"agent-sdk-go/agents/logger"

	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/logging"
)

type state struct {
	wake  chan struct{}
	done  chan []string
	timer *time.Timer
	gate  *golem.Promise[string]
}

var agent = logger.Agent.Implement(func(logger.Id) *state { return &state{} })

var packageTimer = func() *time.Timer {
	if os.Getenv("GOLEM_TEST_PACKAGE_TIMER") == "1" {
		return time.NewTimer(time.Second)
	}
	return nil
}()

func scopeCount() int {
	n := 0
	for _, card := range golem.Wallet() {
		if _, ok := card.Scope(); ok {
			n++
		}
		card.Release()
	}
	return n
}

func init() {
	agent.Handle(logger.Park, func(ctx *golem.Context[state], target logger.Id) string {
		ctx.State.wake = make(chan struct{})
		ctx.State.done = make(chan []string)
		entered := make(chan string)
		go func() {
			peer := logger.Agent.Upsert(target)
			logging.Log(logging.Info, "park-authority", fmt.Sprint(scopeCount()))
			entered <- logger.Who.MustCall(ctx, peer, golem.Unit{})
			<-ctx.State.wake
			logging.Log(logging.Info, "park-authority", fmt.Sprint(scopeCount()))
			callers := []string{logger.Who.MustCall(ctx, peer, golem.Unit{})}
			child := make(chan string)
			go func() { child <- logger.Who.MustCall(ctx, peer, golem.Unit{}) }()
			callers = append(callers, <-child)
			time.AfterFunc(time.Millisecond, func() { child <- logger.Who.MustCall(ctx, peer, golem.Unit{}) })
			callers = append(callers, <-child)
			next, stop := iter.Pull(func(yield func(string) bool) {
				yield(logger.Who.MustCall(ctx, peer, golem.Unit{}))
			})
			value, _ := next()
			stop()
			ctx.State.done <- append(callers, value)
		}()
		return <-entered
	})
	agent.Handle(logger.Wake, func(ctx *golem.Context[state], _ golem.Unit) []string {
		logging.Log(logging.Info, "wake-authority", fmt.Sprint(scopeCount()))
		close(ctx.State.wake)
		return <-ctx.State.done
	})
	agent.Handle(logger.Who, func(ctx *golem.Context[state], _ golem.Unit) string {
		return ctx.Caller().Original.String()
	})
	agent.Handle(logger.ParkTimer, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		ctx.State.wake = make(chan struct{})
		ctx.State.timer = time.NewTimer(time.Hour)
		go func() { <-ctx.State.wake }()
		return golem.Unit{}
	})
	agent.Handle(logger.WaitTimer, func(ctx *golem.Context[state], _ golem.Unit) bool {
		timer := ctx.State.timer
		// Wasm goroutines are cooperative: the handler blocks on the receive
		// before the child can reset the timer in the original task's heap.
		go func() { timer.Reset(0) }()
		when := <-timer.C
		close(ctx.State.wake)
		return !when.IsZero()
	})
	agent.Handle(logger.StartTimerCallback, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		ctx.State.done = make(chan []string, 1)
		time.AfterFunc(time.Millisecond, func() { ctx.State.done <- []string{"timer-fired"} })
		return golem.Unit{}
	})
	agent.Handle(logger.WaitTimerCallback, func(ctx *golem.Context[state], _ golem.Unit) []string {
		return <-ctx.State.done
	})
	agent.Handle(logger.WaitPackageTimer, func(_ *golem.Context[state], _ golem.Unit) bool {
		return !(<-packageTimer.C).IsZero()
	})
	agent.Handle(logger.ParkWithoutAck, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		ctx.State.wake = make(chan struct{})
		ctx.State.done = make(chan []string)
		go func() { <-ctx.State.wake }()
		return golem.Unit{}
	})
	agent.Handle(logger.WakeWithoutAck, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		close(ctx.State.wake)
		<-ctx.State.done
		return golem.Unit{}
	})
	agent.Handle(logger.CreateStopGate, func(ctx *golem.Context[state], _ golem.Unit) int64 {
		ctx.State.gate = golem.NewPromise[string]()
		return int64(ctx.State.gate.ID().OplogIndex)
	})
	agent.Handle(logger.StopTimerWithoutResult, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		done := make(chan struct{})
		timer := time.AfterFunc(time.Hour, func() { close(done) })
		// The external completer waits for the hour-long host wait to start
		// before releasing this independent host import.
		ctx.State.gate.MustAwait()
		if !timer.Stop() {
			panic("the callback timer fired before it was stopped")
		}
		<-done
		return golem.Unit{}
	})
	agent.Handle(logger.ParkTimerStopper, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		ctx.State.wake = make(chan struct{})
		go func() {
			<-ctx.State.wake
			ctx.State.gate.MustAwait()
			if !ctx.State.timer.Stop() {
				panic("the sibling timer fired before it was stopped")
			}
		}()
		return golem.Unit{}
	})
	agent.Handle(logger.WaitStoppedTimer, func(ctx *golem.Context[state], _ golem.Unit) golem.Unit {
		done := make(chan struct{})
		ctx.State.timer = time.AfterFunc(time.Hour, func() { close(done) })
		close(ctx.State.wake)
		<-done
		return golem.Unit{}
	})
	agent.Handle(logger.Emit, func(_ *golem.Context[state], in logger.EmitIn) golem.Unit {
		slog.Debug("debug " + in.Tag) // below the default Info level: not emitted
		slog.Info("info "+in.Tag, "n", 1)
		slog.Warn("warn " + in.Tag)
		slog.Error("error " + in.Tag)
		log.Print("stdlog " + in.Tag)
		logging.Log(logging.Trace, "raw", "trace "+in.Tag)
		logging.Log(logging.Critical, "raw", "critical "+in.Tag)
		return golem.Unit{}
	})
}
