// Package impl is the IMPLEMENTATION of the walker agent.
package impl

import (
	"fmt"
	"strings"
	"sync"
	"time"

	"agent-sdk-go/agents/walker"

	"github.com/golemcloud/golem/sdks/go/golem"
)

type state struct{ finished []string }

// steps waits count times, adds the number of each step to a running sum and
// returns a line for each step.
func steps(name string, wait time.Duration, count int) []string {
	var log []string
	sum := 0
	for step := 1; step <= count; step++ {
		time.Sleep(wait)
		sum += step
		log = append(log, fmt.Sprintf("%s-%d:%d", name, step, sum))
	}
	return log
}

func walk(ctx *golem.Context[state], in walker.Tag) string {
	var slow, quick []string
	var workers sync.WaitGroup
	workers.Go(func() { slow = steps(in.Tag+"-slow", 1000*time.Millisecond, 3) })
	workers.Go(func() { quick = steps(in.Tag+"-quick", 700*time.Millisecond, 4) })
	workers.Wait()
	result := strings.Join(append(slow, quick...), " ")
	ctx.State.finished = append(ctx.State.finished, result)
	return result
}

var agent = walker.Agent.Implement(func(walker.Id) *state { return &state{} })

func init() {
	agent.Handle(walker.Walk, walk)
	agent.Handle(walker.Finished, func(ctx *golem.Context[state], _ golem.Unit) []string {
		return ctx.State.finished
	})
}
