//go:build wasip1

package witasync

import "unsafe"

//go:linkname wasiTaskNew runtime.wasiTaskNew
func wasiTaskNew(ctx unsafe.Pointer, wake func(unsafe.Pointer)) unsafe.Pointer

//go:linkname wasiTaskSet runtime.wasiTaskSet
func wasiTaskSet(task unsafe.Pointer)

//go:linkname wasiTaskEnter runtime.wasiTaskEnter
func wasiTaskEnter(task unsafe.Pointer)

//go:linkname wasiTaskLive runtime.wasiTaskLive
func wasiTaskLive(task unsafe.Pointer) int

//go:linkname wasiTaskRunnable runtime.wasiTaskRunnable
func wasiTaskRunnable(task unsafe.Pointer) bool

//go:linkname wasiTaskOwnsDomain runtime.wasiTaskOwnsDomain
func wasiTaskOwnsDomain(task, dom unsafe.Pointer) bool

//go:linkname wasiTaskClose runtime.wasiTaskClose
func wasiTaskClose(task unsafe.Pointer)

// CustomContextRoot holds the custom-durability snapshot of the current
// component task's unscoped goroutines. Other tasks have independent roots.
func CustomContextRoot() *int32 { return &state.customRoot }

func (s *taskState) armWakeup() {
	if s.wakeReader == 0 {
		pair := wakeStreamNew()
		s.wakeReader, s.wakeWriter = uint32(pair), uint32(pair>>32)
	}
	if s.waitableSet == 0 {
		s.waitableSet = waitableSetNew()
	}
	if wakeStreamRead(s.wakeReader, 0, 1) != RETURN_CODE_BLOCKED {
		panic("golem: task wakeup read did not block")
	}
	waitableJoin(s.wakeReader, s.waitableSet)
	s.wakeReading = true
}

// The runtime calls signalTask on the system stack before a foreign goroutine can run.
// The stream transfers a unit, so it needs no guest buffer or allocation.
//
//go:nosplit
func signalTask(ctx unsafe.Pointer) {
	s := (*taskState)(ctx)
	s.checkingResult = false
	if s.wakeReading && !s.wakeSignaled {
		if wakeStreamWrite(s.wakeWriter, 0, 1) != 16 {
			panic("golem: task wakeup write did not complete")
		}
		s.wakeSignaled = true
	}
}

//go:wasmimport $root [stream-new-unit]
//go:noescape
func wakeStreamNew() uint64

//go:wasmimport $root [async-lower][stream-read-unit]
//go:noescape
func wakeStreamRead(handle, ptr, count uint32) uint32

//go:wasmimport $root [async-lower][stream-write-unit]
//go:noescape
func wakeStreamWrite(handle, ptr, count uint32) uint32

//go:wasmimport $root [stream-cancel-read-unit]
//go:noescape
func wakeStreamCancelRead(handle uint32) uint32

//go:wasmimport $root [stream-drop-readable-unit]
//go:noescape
func wakeStreamDropReadable(handle uint32)

//go:wasmimport $root [stream-drop-writable-unit]
//go:noescape
func wakeStreamDropWritable(handle uint32)
