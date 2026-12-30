//go:build !wasip1

package witasync

import "context"

const (
	RETURN_CODE_COMPLETED uint32 = 0
	RETURN_CODE_DROPPED   uint32 = 1
	RETURN_CODE_CANCELLED uint32 = 2

	STATUS_RETURNED        uint32 = 2
	STATUS_START_CANCELLED uint32 = 3
)

// Native execution has no component-task host context.
func CurrentTaskOwner() func() bool { return func() bool { return false } }

func FutureOrStreamWait(uint32, int32) (uint32, uint32) {
	panic("golem: stream host calls require WebAssembly")
}
func SubtaskWait(uint32) { panic("golem: async host calls require WebAssembly") }
func SubtaskWaitCancelable(uint32, *Cancellation) SubtaskStatus {
	panic("golem: async host calls require WebAssembly")
}
func Run(func()) uint32                      { panic("golem: async exports require WebAssembly") }
func Callback(uint32, uint32, uint32) uint32 { panic("golem: async exports require WebAssembly") }
func SubtaskWaitContext(context.Context, uint32) (uint32, error) {
	panic("golem: async host calls require WebAssembly")
}

// WeakOwner identifies an export that created a weak future at its root.
type WeakOwner struct{}

func CurrentWeakOwner() WeakOwner { return WeakOwner{} }
func (WeakOwner) KeepAlive()      {}
func ObserveWeak(WeakOwner, func() (uint32, int32), func() uint32, func(uint32, bool)) {
	panic("golem: weak future observation requires WebAssembly")
}
