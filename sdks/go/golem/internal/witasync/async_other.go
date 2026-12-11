//go:build !wasip1

package witasync

const (
	RETURN_CODE_COMPLETED uint32 = 0
	RETURN_CODE_DROPPED   uint32 = 1
)

func FutureOrStreamWait(uint32, int32) (uint32, uint32) {
	panic("golem: stream host calls require WebAssembly")
}
func SubtaskWait(uint32) { panic("golem: async host calls require WebAssembly") }
func SubtaskWaitCancelable(uint32, *Cancellation) SubtaskStatus {
	panic("golem: async host calls require WebAssembly")
}
func Run(func()) uint32                      { panic("golem: async exports require WebAssembly") }
func Callback(uint32, uint32, uint32) uint32 { panic("golem: async exports require WebAssembly") }
