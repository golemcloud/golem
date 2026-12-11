package witasync

import (
	"sync"
	"sync/atomic"
	"testing"
)

func TestCancellationBeforeAndAfterRegistration(t *testing.T) {
	for _, early := range []bool{true, false} {
		var c Cancellation
		var n int
		if early {
			c.Cancel()
		}
		c.bind(func() { n++ })
		c.Cancel()
		c.Cancel()
		c.complete()
		c.Cancel()
		if n != 1 {
			t.Fatalf("cancel actions = %d", n)
		}
	}
}

func TestCompletionAndCancellationRace(t *testing.T) {
	for range 1000 {
		var c Cancellation
		var n atomic.Int32
		c.bind(func() { n.Add(1) })
		var wg sync.WaitGroup
		wg.Add(2)
		go func() { defer wg.Done(); c.Cancel() }()
		go func() { defer wg.Done(); c.complete() }()
		wg.Wait()
		before := n.Load()
		c.Cancel()
		if n.Load() != before || before > 1 {
			t.Fatal("terminal cancellation changed")
		}
	}
}

func TestTerminalStatusReleasesOnlyUnstartedOwnedArguments(t *testing.T) {
	for _, status := range []SubtaskStatus{SubtaskReturned, SubtaskStartCancelled, SubtaskReturnCancelled} {
		// Lowering emptied the original wrappers. Only captured ownership can
		// release their handles when the callee did not take the parameters.
		wrappers := []int{11, 12, 13, 14, 15, 16, 17}
		captured := append([]int(nil), wrappers...)
		clear(wrappers)
		var released []int
		returned := status.Returned(func() { released = append(released, captured...) })
		if returned != (status == SubtaskReturned) {
			t.Fatalf("return area validity for %v", status)
		}
		if status == SubtaskStartCancelled {
			if len(released) != len(captured) {
				t.Fatal("unstarted arguments leaked")
			}
		} else if len(released) != 0 {
			t.Fatal("callee-owned arguments double disposed")
		}
	}
}
