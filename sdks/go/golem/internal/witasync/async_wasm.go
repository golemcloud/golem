//go:build wasip1

// Package witasync owns the component's async scheduler. Derived from
// github.com/golemcloud/go-pkg v0.2.3-golem.2 (aae837286f6a90a81404b621f4bd4795dc697a94),
// wit/async/async.go, licensed under Apache-2.0. Local changes add native import
// cancellation and weak future observation without exposing the scheduler's
// waitable handles.
package witasync

import (
	"context"
	"fmt"
	"runtime"
	"slices"
	"unsafe"

	witRuntime "go.bytecodealliance.org/pkg/wit/runtime"
)

// Note: These constants have specific values defined by the canonical ABI, so we use explicit values instead of iota.

const (
	EVENT_NONE         uint32 = 0
	EVENT_SUBTASK      uint32 = 1
	EVENT_STREAM_READ  uint32 = 2
	EVENT_STREAM_WRITE uint32 = 3
	EVENT_FUTURE_READ  uint32 = 4
	EVENT_FUTURE_WRITE uint32 = 5
)

const (
	STATUS_STARTING         uint32 = 0
	STATUS_STARTED          uint32 = 1
	STATUS_RETURNED         uint32 = 2
	STATUS_START_CANCELLED  uint32 = 3
	STATUS_RETURN_CANCELLED uint32 = 4
)

const (
	CALLBACK_CODE_EXIT  uint32 = 0
	CALLBACK_CODE_YIELD uint32 = 1
	CALLBACK_CODE_WAIT  uint32 = 2
)

const (
	RETURN_CODE_BLOCKED   uint32 = 0xFFFFFFFF
	RETURN_CODE_COMPLETED uint32 = 0
	RETURN_CODE_DROPPED   uint32 = 1
	RETURN_CODE_CANCELLED uint32 = 2
)

type unit struct{}

type taskState struct {
	channel      chan unit
	waitableSet  uint32
	owner        unsafe.Pointer
	wakeReader   uint32
	wakeWriter   uint32
	wakeReading  bool
	wakeSignaled bool
	// A missing-result recheck is not a source of guest progress.
	checkingResult bool
	deferredResult bool
	customRoot     int32
	// waiters are the goroutines and the clock waits that wait on a waitable,
	// by the waitable's handle. The host numbers the handles of a component
	// instance from 1 and reuses freed numbers, so the slice is only as long as
	// the most handles alive at once. A slice, not a map: a map draws from the
	// program's random state when it is created, iterated or emptied.
	waiters []waiter
	// pending counts the goroutines among waiters.
	pending  int
	yielding chan unit
	pinner   runtime.Pinner
	// waits are the host clock waits armed so that the host resumes the task
	// when a Go timer is due, in the order of their domains in the runtime's
	// domain list, so that armTimer walks them together with the domains. A
	// wait that has completed stays until the next walk drops it.
	waits []*clockWait
	// spare is the slice the next walk builds waits in.
	spare []*clockWait
	// closed records that the task exited, after which a weak observation
	// cannot start.
	closed bool
	// Before the result, preserve missing-result detection unless a goroutine
	// explicitly waits for cancellation. After it, parked goroutines keep
	// their task available for a later guest wakeup.
	done     bool
	keepWeak bool
}

var state *taskState = nil
var tasks []*taskState

// CurrentTaskOwner captures the component task whose host context is active.
// The predicate permits a host read only while that same task is active.
func CurrentTaskOwner() func() bool {
	owner := state
	return func() bool { return owner != nil && owner == state && !owner.closed }
}

func Run(closure func()) uint32 {
	state = &taskState{
		channel:    make(chan unit),
		customRoot: -1,
	}
	state.pinner.Pin(state)
	state.owner = wasiTaskNew(unsafe.Pointer(state), signalTask)
	tasks = append(tasks, state)

	defer func() {
		state = nil
	}()

	task := state
	wasiTaskEnter(task.owner)
	wasiTaskSet(task.owner)
	go func() {
		closure()
		task.done = true
	}()
	wasiTaskSet(nil)

	return callback(EVENT_NONE, 0, 0)
}

func Callback(event0, event1, event2 uint32) uint32 {
	state = (*taskState)(contextGet())
	contextSet(nil)

	return callback(event0, event1, event2)
}

//go:linkname wasiOnIdle runtime.wasiOnIdle
func wasiOnIdle(callback func() bool)

func callback(event0, event1, event2 uint32) uint32 {
	wasiTaskEnter(state.owner)
	defer wasiTaskEnter(nil)
	if event0 == EVENT_STREAM_READ && event1 == state.wakeReader {
		waitableJoin(state.wakeReader, 0)
		state.wakeReading = false
		state.wakeSignaled = false
		state.checkingResult = false
		event0 = EVENT_NONE
	} else if state.wakeReading {
		waitableJoin(state.wakeReader, 0)
		wakeStreamCancelRead(state.wakeReader)
		state.wakeReading = false
		state.wakeSignaled = false
		state.checkingResult = false
	}
	yielding := state.yielding
	if state.yielding != nil {
		state.yielding = nil
		yielding <- unit{}
	}

	// Tell the Go scheduler to write to `state.channel` only after all
	// goroutines have either blocked or exited.  This allows us to reliably
	// delay returning control to the host until there's truly nothing more
	// we can do in the guest.
	//
	// Note that this function is _not_ currently part of upstream Go; it
	// requires [this
	// patch](https://github.com/dicej/go/commit/40fc123d5bce6448fc4e4601fd33bad4250b36a5)
	wasiOnIdle(func() bool {
		state.channel <- unit{}
		return true
	})
	defer wasiOnIdle(func() bool {
		return false
	})

	for {
		switch event0 {
		case EVENT_NONE:

		case EVENT_SUBTASK:
			switch event2 {
			case STATUS_STARTING:
				panic(fmt.Sprintf("unexpected subtask status: %v", event2))

			case STATUS_STARTED:

			case STATUS_RETURNED:
				if c := state.waiters[event1].cancel; c != nil {
					c.complete()
				}
				waitableJoin(event1, 0)
				subtaskDrop(event1)
				w := state.take(event1)
				if w.wait != nil {
					// The Go timers it stood for are due; the scheduler runs
					// them before waking this goroutine again.
					w.wait.subtask = 0
					wasiAdvanceTime(w.wait.dom, w.wait.due)
					break
				}
				w.channel <- event2

			default:
				panic("todo")
			}

		case EVENT_STREAM_READ, EVENT_STREAM_WRITE, EVENT_FUTURE_READ, EVENT_FUTURE_WRITE:
			waitableJoin(event1, 0)
			w := state.take(event1)
			if w.weak != nil {
				wasiTaskSet(state.owner)
				w.weak.finish(event2, true)
				wasiTaskSet(nil)
			} else {
				w.channel <- event2
			}

		default:
			panic("todo")
		}

		// Block this goroutine until the scheduler wakes us up.
		(<-state.channel)

		if state.yielding != nil {
			contextSet(unsafe.Pointer(state))
			if state.pending == 0 && !state.hasWeak() {
				return CALLBACK_CODE_YIELD
			} else {
				if state.waitableSet == 0 {
					panic("unreachable")
				}
				event0, event1, event2 = func() (uint32, uint32, uint32) {
					pinner := runtime.Pinner{}
					defer pinner.Unpin()
					buffer := witRuntime.Allocate(&pinner, 8, 4)
					event0 := waitableSetPoll(state.waitableSet, buffer)
					return event0,
						unsafe.Slice((*uint32)(buffer), 2)[0],
						unsafe.Slice((*uint32)(buffer), 2)[1]
				}()
				if event0 == EVENT_NONE {
					return CALLBACK_CODE_YIELD
				}
			}
		} else {
			// A callback timer can be the task's only remaining work after
			// its handler returns; no goroutine exists until the timer fires.
			timer := armTimer()
			if timer == timerDue {
				// The timer is already due: give the host a turn, then let
				// the scheduler run it.
				contextSet(unsafe.Pointer(state))
				return CALLBACK_CODE_YIELD
			}
			missingResult := !state.done && timer == timerNone && (!state.keepWeak || !state.hasWeak())
			// A sibling may remove this task's last timer after it parks.
			state.deferredResult = !state.done && guestCanProgress()
			missingResult = missingResult && !state.deferredResult
			if state.pending == 0 && ((wasiTaskLive(state.owner) == 0 && timer == timerNone) || missingResult) {
				state.closed = true
				state.closeWeak()
				cancelTimers()
				if state.wakeReader != 0 {
					wakeStreamDropReadable(state.wakeReader)
					wakeStreamDropWritable(state.wakeWriter)
				}
				wasiTaskClose(state.owner)
				for i, task := range tasks {
					if task == state {
						tasks = slices.Delete(tasks, i, i+1)
						break
					}
				}
				state.pinner.Unpin()
				if state.waitableSet != 0 {
					waitableSetDrop(state.waitableSet)
				}
				recheckMissingResults()
				return CALLBACK_CODE_EXIT
			}
			state.armWakeup()
			recheckMissingResults()
			contextSet(unsafe.Pointer(state))
			return CALLBACK_CODE_WAIT | (state.waitableSet << 4)
		}
	}
}

func guestCanProgress() bool {
	for _, task := range tasks {
		// A real wake can precede both the runnable goroutine and the first
		// clock wait. A recheck wake cannot satisfy a guest-channel receive.
		if (task.wakeSignaled && !task.checkingResult) || task.pending != 0 || wasiTaskRunnable(task.owner) || (!task.done && task.keepWeak && task.hasWeak()) {
			return true
		}
		// Retained host waits may outlive stopped timers. Only a current
		// runtime deadline can still unblock guest code.
		for i := 0; ; i++ {
			dom, _, due, ok := wasiIdleWait(i)
			if !ok {
				break
			}
			if due != 0 && wasiTaskOwnsDomain(task.owner, dom) {
				return true
			}
		}
	}
	return false
}

func recheckMissingResults() {
	if guestCanProgress() {
		return
	}
	for _, task := range tasks {
		if task.deferredResult {
			task.deferredResult = false
			signalTask(unsafe.Pointer(task))
			task.checkingResult = true
		}
	}
}

const (
	timerNone = iota
	timerArmed
	timerDue
)

// A waiter waits on one waitable: a goroutine, through its channel, or a clock
// wait.
type waiter struct {
	channel chan uint32
	wait    *clockWait
	cancel  *Cancellation
	weak    *weakWait
}

// A weakWait observes a payload-free future without keeping its task alive.
type weakWait struct {
	cancel   func() uint32
	complete func(uint32, bool)
}

func (w *weakWait) finish(code uint32, delivered bool) {
	own := wasiGetContext()
	wasiInstallContext(nil)
	defer wasiInstallContext(own)
	w.complete(code, delivered)
}

func (w *weakWait) close() {
	own := wasiGetContext()
	wasiInstallContext(nil)
	defer wasiInstallContext(own)
	w.complete(w.cancel(), false)
}

func (s *taskState) hasWeak() bool {
	for _, w := range s.waiters {
		if w.weak != nil {
			return true
		}
	}
	return false
}

func (s *taskState) closeWeak() {
	for handle, w := range s.waiters {
		if w.weak != nil {
			waitableJoin(uint32(handle), 0)
			s.take(uint32(handle))
			w.weak.close()
		}
	}
}

// WeakOwner identifies an export that created a weak future at its root.
type WeakOwner struct {
	task *taskState
}

func CurrentWeakOwner() WeakOwner {
	if wasiGetContext() != nil {
		return WeakOwner{}
	}
	return WeakOwner{state}
}

// KeepAlive permits an unfinished export to wait for a cancellation signal
// rather than fail because its handler did not produce a result.
func (o WeakOwner) KeepAlive() {
	if o.task != nil {
		o.task.keepWeak = true
	}
}

// ObserveWeak starts an observation only at its creating export's root.
// cancel synchronously ends native buffer access; complete releases storage.
// A terminal consumed by cancellation is not delivered to the observer.
func ObserveWeak(owner WeakOwner, start func() (uint32, int32), cancel func() uint32, complete func(uint32, bool)) {
	if owner.task == nil || owner.task != state || owner.task.closed || wasiGetContext() != nil {
		panic("weak future observation requires its creating export root")
	}
	s := owner.task
	w := &weakWait{cancel, complete}
	code, handle := start()
	if code != RETURN_CODE_BLOCKED {
		w.finish(code, true)
		return
	}
	if s.waitableSet == 0 {
		s.waitableSet = waitableSetNew()
	}
	waitableJoin(uint32(handle), s.waitableSet)
	s.await(uint32(handle), waiter{weak: w})
}

func (s *taskState) await(handle uint32, w waiter) {
	if n := int(handle) + 1; n > len(s.waiters) {
		s.waiters = slices.Grow(s.waiters, n-len(s.waiters))[:n]
	}
	s.waiters[handle] = w
	if w.channel != nil {
		s.pending++
	}
}

func (s *taskState) take(handle uint32) waiter {
	var w waiter
	if int(handle) < len(s.waiters) {
		w = s.waiters[handle]
		s.waiters[handle] = waiter{}
	}
	switch {
	case w.channel != nil:
		s.pending--
	case w.wait == nil && w.weak == nil:
		panic(fmt.Sprintf("nothing waits on waitable %v", handle))
	}
	return w
}

// clockWait is a host clock wait armed for the timers of one runtime domain.
type clockWait struct {
	// subtask is 0 once the wait has completed or been cancelled.
	subtask uint32
	due     int64
	dom     unsafe.Pointer
}

// A waitWalk carries the clock waits over to the next walk of the runtime's
// domains, dropping the waits that have completed. The runtime appends a new
// domain to its list and removes a closed one without reordering the rest, and
// a program cancels the waits of a domain before it closes it, so the waits of
// each domain come right after the waits of the domains before it.
type waitWalk struct {
	in  []*clockWait
	k   int
	out []*clockWait
}

func (s *taskState) walkWaits() waitWalk {
	return waitWalk{in: s.waits, out: s.spare[:0]}
}

// domain carries over the waits of dom, the next domain in the runtime's list,
// and reports whether one of them ends by due.
func (w *waitWalk) domain(dom unsafe.Pointer, due int64) (armed bool) {
	for ; w.k < len(w.in) && w.in[w.k].dom == dom; w.k++ {
		c := w.in[w.k]
		if c.subtask == 0 {
			continue
		}
		w.out = append(w.out, c)
		if c.due <= due {
			armed = true
		}
	}
	return armed
}

// add records a wait armed for the domain last passed to domain.
func (w *waitWalk) add(c *clockWait) {
	w.out = append(w.out, c)
}

func (s *taskState) endWalk(w waitWalk) {
	// Waits left over belong to domains closed without CancelClockWaits. They
	// stay until they complete, and until then each domain after them arms one
	// more wait than it needs.
	for _, c := range w.in[w.k:] {
		if c.subtask != 0 {
			w.out = append(w.out, c)
		}
	}
	clear(w.in)
	s.waits, s.spare = w.out, w.in[:0]
}

//go:linkname wasiIdleWait runtime.wasiIdleWait
func wasiIdleWait(i int) (dom, ctx unsafe.Pointer, due int64, ok bool)

//go:linkname wasiInstallContext runtime.wasiInstallContext
func wasiInstallContext(ctx unsafe.Pointer)

//go:linkname wasiGetContext runtime.wasiGetContext
func wasiGetContext() unsafe.Pointer

//go:linkname wasiAdvanceTime runtime.wasiAdvanceTime
func wasiAdvanceTime(dom unsafe.Pointer, t int64)

// armTimer makes sure the host resumes the task when the runtime's next timer
// is due, by waiting on a host clock wait that ends then. Go timers are not
// waitables, so without one a task whose goroutines wait on a timer would be
// left suspended, or would exit without producing its result.
//
// The runtime keeps a clock per domain, and a domain's timers fire against its
// own clock. Each domain with a pending timer gets its own wait, armed in the
// domain's host context, until the due time of its next timer, so no clock is
// read here and the wait belongs to the part of the program whose timer it is.
func armTimer() int {
	result := timerNone
	own := wasiGetContext()
	walk := state.walkWaits()
	defer func() { state.endWalk(walk) }()
	for i := 0; ; i++ {
		dom, ctx, due, ok := wasiIdleWait(i)
		if !ok {
			break
		}
		if !wasiTaskOwnsDomain(state.owner, dom) {
			continue
		}
		armed := walk.domain(dom, due)
		if due == 0 {
			continue
		}
		if armed {
			if result == timerNone {
				result = timerArmed
			}
			continue
		}
		wasiInstallContext(ctx)
		status := uint32(monotonicWaitUntil(due))
		wasiInstallContext(own)
		subtask := status >> 4
		switch status & 0xF {
		case STATUS_STARTING, STATUS_STARTED:
			if state.waitableSet == 0 {
				state.waitableSet = waitableSetNew()
			}
			waitableJoin(subtask, state.waitableSet)
			w := &clockWait{subtask, due, dom}
			state.await(subtask, waiter{wait: w})
			walk.add(w)
			if result == timerNone {
				result = timerArmed
			}
		case STATUS_RETURNED:
			wasiAdvanceTime(dom, due)
			result = timerDue
		default:
			panic(fmt.Sprintf("unexpected subtask status: %v", status&0xF))
		}
	}
	return result
}

// cancelTimers ends the clock waits still pending when the task exits.
func cancelTimers() {
	for _, w := range state.waits {
		if w.subtask != 0 {
			cancelWait(w.subtask)
		}
	}
	state.waits = nil
}

func cancelWait(subtask uint32) {
	waitableJoin(subtask, 0)
	subtaskCancel(subtask)
	subtaskDrop(subtask)
}

// CancelClockWaits ends the clock waits armed for the runtime domain dom. A
// program calls it when it closes a domain whose timers it has stopped, while
// the host context the waits were armed in is still valid.
func CancelClockWaits(dom unsafe.Pointer) {
	if state == nil {
		return
	}
	kept := state.waits[:0]
	for _, w := range state.waits {
		switch {
		case w.subtask == 0:
		case w.dom == dom:
			state.take(w.subtask)
			cancelWait(w.subtask)
		default:
			kept = append(kept, w)
		}
	}
	clear(state.waits[len(kept):])
	state.waits = kept
}

func SubtaskWait(status uint32) {
	if SubtaskWaitCancelable(status, nil) != SubtaskReturned {
		panic("golem: unexpected import cancellation")
	}
}

// SubtaskWaitCancelable keeps the import's memory alive until either the host
// returns or synchronous subtask cancellation reaches a terminal status.
// The status distinguishes caller-owned arguments from arguments the callee took.
func SubtaskWaitCancelable(status uint32, c *Cancellation) SubtaskStatus {
	subtask := status >> 4
	status = status & 0xF

	switch status {
	case STATUS_STARTING, STATUS_STARTED:
		task := state
		if state.waitableSet == 0 {
			state.waitableSet = waitableSetNew()
		}
		waitableJoin(subtask, state.waitableSet)
		channel := make(chan uint32, 1)
		state.await(subtask, waiter{channel: channel, cancel: c})
		if c != nil {
			c.bind(func() {
				waitableJoin(subtask, 0)
				w := task.take(subtask)
				terminal := subtaskCancel(subtask)
				subtaskDrop(subtask)
				w.channel <- terminal
			})
		}
		terminal := <-channel
		switch terminal {
		case STATUS_RETURNED, STATUS_START_CANCELLED, STATUS_RETURN_CANCELLED:
			return SubtaskStatus(terminal)
		default:
			panic(fmt.Sprintf("unexpected cancelled subtask status: %v", terminal))
		}

	case STATUS_RETURNED:
		if c != nil {
			c.complete()
		}
		return SubtaskReturned

	default:
		panic(fmt.Sprintf("unexpected subtask status: %v", status))
	}
}

// SubtaskWaitContext joins a native subtask even when ctx is cancelled. The
// terminal status distinguishes cleanup of started calls from unconsumed inputs.
// Only a terminal consumed by ordinary delivery reports success.
// Cancellation returns CallCancelled, recording whether the host took inputs.
// ctx.Done must not yield while KeepAlive is suppressed for this strong wait.
func SubtaskWaitContext(ctx context.Context, status uint32) (uint32, error) {
	if status&0xF == STATUS_RETURNED {
		return STATUS_RETURNED, nil
	}
	if status&0xF != STATUS_STARTING && status&0xF != STATUS_STARTED {
		panic(fmt.Sprintf("unexpected subtask status: %v", status))
	}
	s := state
	if s == nil {
		panic("subtask wait requires an asynchronous export")
	}
	subtask := status >> 4
	if s.waitableSet == 0 {
		s.waitableSet = waitableSetNew()
	}
	waitableJoin(subtask, s.waitableSet)
	channel := make(chan uint32, 1)
	s.await(subtask, waiter{channel: channel})
	keepWeak := s.keepWeak
	done := ctx.Done()
	s.keepWeak = keepWeak
	select {
	case <-channel:
		return STATUS_RETURNED, nil
	case <-done:
		// The callback may already have removed this waiter and queued the
		// response. Do not cancel a completed or subsequently reused handle.
		if int(subtask) >= len(s.waiters) || s.waiters[subtask].channel != channel {
			<-channel
			return STATUS_RETURNED, nil
		}
		waitableJoin(subtask, 0)
		s.take(subtask)
		terminal := subtaskCancel(subtask)
		subtaskDrop(subtask)
		switch terminal {
		case STATUS_RETURNED, STATUS_START_CANCELLED, STATUS_RETURN_CANCELLED:
			return terminal, &CallCancelled{Cause: ctx.Err(), InputsConsumed: terminal != STATUS_START_CANCELLED}
		default:
			panic(fmt.Sprintf("unexpected cancelled subtask status: %v", terminal))
		}
	}
}

func FutureOrStreamWait(code uint32, handle int32) (uint32, uint32) {
	if code == RETURN_CODE_BLOCKED {
		if state.waitableSet == 0 {
			state.waitableSet = waitableSetNew()
		}
		waitableJoin(uint32(handle), state.waitableSet)
		channel := make(chan uint32)
		state.await(uint32(handle), waiter{channel: channel})
		code = (<-channel)
	}

	count := code >> 4
	code = code & 0xF

	return code, count
}

func Yield() {
	channel := make(chan unit)
	state.yielding = channel
	(<-channel)
}

//go:wasmimport $root [waitable-set-new]
//go:noescape
func waitableSetNew() uint32

//go:wasmimport $root [waitable-set-poll]
//go:noescape
func waitableSetPoll(waitableSet uint32, eventPayload unsafe.Pointer) uint32

//go:wasmimport $root [waitable-set-drop]
//go:noescape
func waitableSetDrop(waitableSet uint32)

//go:wasmimport $root [waitable-join]
//go:noescape
func waitableJoin(waitable, waitableSet uint32)

//go:wasmimport $root [context-get-0]
//go:noescape
func contextGet() unsafe.Pointer

//go:wasmimport $root [context-set-0]
//go:noescape
func contextSet(value unsafe.Pointer)

//go:wasmimport $root [subtask-drop]
//go:noescape
func subtaskDrop(subtask uint32)

//go:wasmimport $root [subtask-cancel]
//go:noescape
func subtaskCancel(subtask uint32) uint32

//go:wasmimport wasi:clocks/monotonic-clock@0.3.0 [async-lower]wait-until
//go:noescape
func monotonicWaitUntil(when int64) int32
