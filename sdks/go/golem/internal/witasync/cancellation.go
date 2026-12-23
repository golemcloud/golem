package witasync

import "sync"

// SubtaskStatus preserves whether the callee took ownership of lowered arguments.
type SubtaskStatus uint32

const (
	SubtaskReturned        SubtaskStatus = 2
	SubtaskStartCancelled  SubtaskStatus = 3
	SubtaskReturnCancelled SubtaskStatus = 4
)

// Returned releases arguments only if cancellation prevented the callee from
// starting. Once started, the callee owns them, even when it is cancelled.
// Only a returned subtask has initialized its return area.
func (s SubtaskStatus) Returned(releaseUnstarted func()) bool {
	switch s {
	case SubtaskReturned:
		return true
	case SubtaskStartCancelled:
		releaseUnstarted()
		return false
	case SubtaskReturnCancelled:
		return false
	default:
		panic("golem: nonterminal native subtask status")
	}
}

// Cancellation owns the right to cancel one native import. Its zero value is
// ready to use. A token must not be shared by different imports.
type Cancellation struct {
	mu                  sync.Mutex
	requested, finished bool
	cancel              func()
}

// Cancel settles a registered subtask synchronously. Before registration it
// records the request; after completion it does nothing. The scheduler's cancel
// action must not call back into this token.
func (c *Cancellation) Cancel() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.finished {
		return
	}
	c.requested = true
	if c.cancel != nil {
		c.cancel()
		c.cancel = nil
		c.finished = true
	}
}

func (c *Cancellation) bind(cancel func()) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.finished {
		panic("golem: native cancellation token reused")
	}
	if c.requested {
		cancel()
		c.finished = true
	} else {
		c.cancel = cancel
	}
}

func (c *Cancellation) complete() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.finished = true
	c.cancel = nil
}

// CallCancelled reports cancellation of a native call. InputsConsumed is false
// only when the call never started and its lowered inputs remain caller-owned.
type CallCancelled struct {
	Cause          error
	InputsConsumed bool
}

func (e *CallCancelled) Error() string { return e.Cause.Error() }
func (e *CallCancelled) Unwrap() error { return e.Cause }
