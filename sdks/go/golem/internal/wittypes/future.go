// Derived from github.com/golemcloud/go-pkg v0.2.3-golem.2
// (aae837286f6a90a81404b621f4bd4795dc697a94), wit/types/future.go,
// licensed under Apache-2.0. Uses the SDK's single async scheduler, and adds weak
// observation of payload-free futures from the v0.2.4 cancellation fork.
package wittypes

import (
	"runtime"
	"unsafe"

	witAsync "github.com/golemcloud/golem/sdks/go/golem/internal/witasync"
	witRuntime "go.bytecodealliance.org/pkg/wit/runtime"
)

type FutureVtable[T any] struct {
	Size         uint32
	Align        uint32
	Read         func(handle int32, item unsafe.Pointer) uint32
	Write        func(handle int32, item unsafe.Pointer) uint32
	CancelRead   func(handle int32) uint32
	CancelWrite  func(handle int32) uint32
	DropReadable func(handle int32)
	DropWritable func(handle int32)
	Lift         func(src unsafe.Pointer) T
	Lower        func(pinner *runtime.Pinner, value T, dst unsafe.Pointer) func()
}

type FutureReader[T any] struct {
	vtable *FutureVtable[T]
	handle *witRuntime.Handle
	owner  witAsync.WeakOwner
}

// Blocks until the future completes and returns its value.
//
// # Panic
//
// Read will panic if multiple concurrent or sequential reads are attempted on the same future.
func (self *FutureReader[T]) Read() T {
	handle := self.handle.Take()
	defer self.vtable.DropReadable(handle)

	pinner := runtime.Pinner{}
	defer pinner.Unpin()

	buffer := witRuntime.Allocate(&pinner, uintptr(self.vtable.Size), uintptr(self.vtable.Align))

	code, _ := witAsync.FutureOrStreamWait(self.vtable.Read(handle, buffer), handle)

	switch code {
	case witAsync.RETURN_CODE_COMPLETED:
		if self.vtable.Lift == nil {
			return unsafe.Slice((*T)(buffer), 1)[0]
		} else {
			return self.vtable.Lift(buffer)
		}

	case witAsync.RETURN_CODE_DROPPED:
		panic("unreachable")

	default:
		panic("todo: handle cancellation")
	}
}

// ObserveWeak delivers a payload-free future while its creating export is live.
// Quiescent cleanup synchronously cancels the read without notifying the guest.
// Futures with payloads require result disposal and cannot be observed weakly.
func (self *FutureReader[T]) ObserveWeak(notify func(T)) {
	if self.vtable.CancelRead == nil {
		panic("future binding has no cancel-read intrinsic")
	}
	if self.vtable.Size != 0 {
		panic("weak observation requires a payload-free future")
	}
	var handle int32
	var pinner runtime.Pinner
	witAsync.ObserveWeak(self.owner,
		func() (uint32, int32) {
			handle = self.handle.Take()
			buffer := witRuntime.Allocate(&pinner, 0, uintptr(self.vtable.Align))
			return self.vtable.Read(handle, buffer), handle
		},
		func() uint32 { return self.vtable.CancelRead(handle) },
		func(code uint32, delivered bool) {
			defer pinner.Unpin()
			defer self.vtable.DropReadable(handle)
			switch code & 0xF {
			case witAsync.RETURN_CODE_COMPLETED:
				if delivered {
					var unit T
					notify(unit)
				}
			case witAsync.RETURN_CODE_CANCELLED:
			default:
				panic("unexpected weak future result")
			}
		})
}

// KeepAlive makes a pending weak observation keep the export alive until the
// export's closure returns. Call it before a goroutine waits for the outcome of
// the observation; otherwise the export exits when nothing else can resume it.
func (self *FutureReader[T]) KeepAlive() {
	self.owner.KeepAlive()
}

// Notify the host that the FutureReader is no longer being used.
func (self *FutureReader[T]) Drop() {
	handle := self.handle.TakeOrNil()
	if handle != 0 {
		self.vtable.DropReadable(handle)
	}
}

func (self *FutureReader[T]) TakeHandle() int32 {
	return self.handle.Take()
}

func (self *FutureReader[T]) SetHandle(handle int32) {
	self.handle.Set(handle)
}

func MakeFutureReader[T any](vtable *FutureVtable[T], handleValue int32) *FutureReader[T] {
	handle := witRuntime.MakeHandle(handleValue)
	value := &FutureReader[T]{vtable, handle, witAsync.CurrentWeakOwner()}
	runtime.AddCleanup(value, func(_ int) {
		handleValue := handle.TakeOrNil()
		if handleValue != 0 {
			vtable.DropReadable(handleValue)
		}
	}, 0)
	return value
}

type FutureWriter[T any] struct {
	vtable *FutureVtable[T]
	handle *witRuntime.Handle
}

// Writes data to a future.
//
// # Panic
//
// Write will panic if multiple concurrent or sequential writes are attempted on the same future.
func (self *FutureWriter[T]) Write(item T) bool {
	handle := self.handle.Take()
	defer self.vtable.DropWritable(handle)

	pinner := runtime.Pinner{}
	defer pinner.Unpin()

	var lifter func()
	var buffer unsafe.Pointer
	if self.vtable.Lower == nil {
		buffer = unsafe.Pointer(unsafe.SliceData([]T{item}))
		pinner.Pin(buffer)
	} else {
		buffer = witRuntime.Allocate(&pinner, uintptr(self.vtable.Size), uintptr(self.vtable.Align))
		lifter = self.vtable.Lower(&pinner, item, buffer)
	}

	code, _ := witAsync.FutureOrStreamWait(self.vtable.Write(handle, buffer), handle)

	switch code {
	case witAsync.RETURN_CODE_COMPLETED:
		return true

	case witAsync.RETURN_CODE_DROPPED:
		if lifter != nil {
			lifter()
		}
		return false

	default:
		panic("todo: handle cancellation")
	}
}

// Notify the host that the FutureWriter is no longer being used.
func (self *FutureWriter[T]) Drop() {
	handle := self.handle.TakeOrNil()
	if handle != 0 {
		self.vtable.DropWritable(handle)
	}
}

func MakeFutureWriter[T any](vtable *FutureVtable[T], handleValue int32) *FutureWriter[T] {
	handle := witRuntime.MakeHandle(handleValue)
	value := &FutureWriter[T]{vtable, handle}
	runtime.AddCleanup(value, func(_ int) {
		handleValue := handle.TakeOrNil()
		if handleValue != 0 {
			vtable.DropWritable(handleValue)
		}
	}, 0)
	return value
}
