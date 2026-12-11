// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package tool

import (
	"errors"
	"fmt"
	"io"
	"sync"

	streams "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_streams"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// Tool byte streams.
//
// A command reads standard input from the io.Reader field it binds with
// [CommandSpec.Stdin], and an output command writes through
// [OutputContext.Stdout] and [OutputContext.Stderr], ordinary
// io.Writers — p3 makes the underlying host calls blocking, so there is no
// callback or future to thread through.
//
// The wire protocol has explicit terminals the author does not have to
// remember: a handler that succeeds finishes its output streams, and one that
// returns a named error finishes them too. An ordinary panic fails them best
// effort and traps the component. Call [Output.Fail] to end one with a
// specific cause instead.

// absentStdin explains a standard input the host did not supply.
const absentStdin = "golem: this command was invoked without a stdin stream"

// ErrOutputDrained is what reading a tool call's output fails with when
// [Invocation.Wait] already drained it, because it was not taken before.
var ErrOutputDrained = errors.New("golem: the output was drained by Wait before it was taken")

// OutputFailure is a recoverable failure carried by a byte stream. Clean end of
// input is not a failure: it arrives as io.EOF.
type OutputFailure struct{ wit streams.ByteStreamFailure }

// OutputCancelled reports that the transfer was cancelled before completion.
func OutputCancelled() OutputFailure {
	return OutputFailure{streams.MakeByteStreamFailureCancelled()}
}

// OutputAbandoned reports that the producer went away without finishing.
func OutputAbandoned() OutputFailure {
	return OutputFailure{streams.MakeByteStreamFailureAbandoned()}
}

// OutputResourceExhausted reports that a quota or buffer was exceeded.
func OutputResourceExhausted() OutputFailure {
	return OutputFailure{streams.MakeByteStreamFailureResourceExhausted()}
}

// OutputFailed reports a source failure with a human-readable reason.
func OutputFailed(reason string) OutputFailure {
	return OutputFailure{streams.MakeByteStreamFailureFailed(reason)}
}

func (f OutputFailure) String() string {
	switch f.wit.Tag() {
	case streams.ByteStreamFailureCancelled:
		return "cancelled"
	case streams.ByteStreamFailureAbandoned:
		return "abandoned"
	case streams.ByteStreamFailureResourceExhausted:
		return "resource exhausted"
	case streams.ByteStreamFailureFailed:
		return "failed: " + f.wit.Failed()
	}
	return "unknown stream failure"
}

// OutputError reports a stream failure that arrived as a value rather than as
// the end of the stream. Distinguish it from io.EOF with errors.As.
type OutputError struct{ Failure OutputFailure }

func (e *OutputError) Error() string { return "golem: stream " + e.Failure.String() }

// byteStreamSource is the reading half of a tool stdin stream. The WIT reader
// satisfies it; the narrow interface keeps the end-of-stream and failure
// handling testable without a host.
type byteStreamSource interface {
	Read(dst []witTypes.Result[[]uint8, streams.ByteStreamFailure]) uint32
	WriterDropped() bool
}

// byteStreamSink is the writing half of a tool stdout stream, with the three
// operations the WIT resource offers.
type byteStreamSink interface {
	Write(bytes []uint8) witTypes.Result[witTypes.Unit, streams.StreamWriteError]
	Finish() witTypes.Result[witTypes.Unit, streams.StreamWriteError]
	Fail(reason streams.ByteStreamFailure) witTypes.Result[witTypes.Unit, streams.StreamWriteError]
	// release drops the writer once its terminal is selected; dropping it
	// earlier would select abandoned.
	release()
}

// byteReader is a byte stream read as an ordinary io.Reader: a command's
// standard input, or the standard output of a tool it called.
type byteReader struct {
	mu     sync.Mutex
	readMu sync.Mutex
	src    byteStreamSource
	// name says which stream this is in a failure message.
	name string
	// absent explains why there is no stream, so a Read says so rather than
	// dereferencing nil.
	absent string
	// pending holds the remainder of a chunk that did not fit the caller's
	// buffer, since the wire delivers whole chunks.
	pending []byte
	done    bool
	// consumed records that reading began, after which the stream can no
	// longer be handed on whole.
	consumed bool
	// release drops the underlying stream, when it is a host resource. It is
	// cleared once called, or when the stream is handed on whole, so the
	// stream is dropped exactly once.
	release func()
	// reading is set while a read waits on the host; a close meanwhile is
	// deferred to its end, since a stream cannot be dropped mid-read.
	reading, closing bool
	// emptyChunk records that the producer broke the protocol with an empty
	// chunk.
	emptyChunk bool
}

// close releases the stream, read or not. Releasing twice is a no-op.
func (r *byteReader) close() {
	if r == nil {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	r.closeLocked()
}

// closeAfterHandler is deferred at invocation boundaries. Implicit stdin
// release is best effort and cannot replace a handler outcome or panic.
func (r *byteReader) closeAfterHandler() {
	original := recover()
	func() {
		defer func() { _ = recover() }()
		r.close()
	}()
	if original != nil {
		panic(original)
	}
}

func (r *byteReader) closeLocked() {
	r.done = true
	r.pending = nil
	if r.reading {
		r.closing = true
		return
	}
	if release := r.release; release != nil {
		r.release = nil
		release()
	}
}

// Close permanently stops delivery and returns without interrupting an active
// native read. Its physical resource is released when that read settles.
func (r *byteReader) Close() error {
	r.close()
	return nil
}

// emptyChunkError reports a producer that sent an empty chunk, which the
// stream protocol forbids since it would be indistinguishable from no data.
type emptyChunkError struct{ stream string }

func (e *emptyChunkError) Error() string { return e.stream + " yielded an empty chunk" }

// present reports whether the host supplied the stream.
func (r *byteReader) present() bool {
	if r == nil {
		return false
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.absent == ""
}

func (r *byteReader) hasEmptyChunk() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.emptyChunk
}

// Read fills p from the stream. It returns io.EOF at clean end of input, and a
// [OutputError] when the producer reports a failure.
// handedOnStdin is why a standard input that went whole to an earlier call has
// nothing left to read.
const handedOnStdin = "standard input was already passed to an earlier call"

// handOn marks the stream as handed on whole to another call: it is no longer
// this reader's to drop, and a later read fails with an error instead of
// reaching the moved stream.
func (r *byteReader) handOn() {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.handOnLocked()
}

func (r *byteReader) handOnLocked() {
	r.consumed = true
	r.release = nil
	r.absent = handedOnStdin
}

func (r *byteReader) Read(p []byte) (int, error) {
	r.readMu.Lock()
	defer r.readMu.Unlock()
	r.mu.Lock()
	defer r.mu.Unlock()
	r.consumed = true
	if r.absent != "" {
		return 0, errors.New(r.absent)
	}
	if len(p) == 0 {
		return 0, nil
	}
	if len(r.pending) > 0 {
		n := copy(p, r.pending)
		r.pending = r.pending[n:]
		return n, nil
	}
	if r.done {
		return 0, io.EOF
	}
	// One item at a time: an item is either a whole chunk or a failure, and a
	// failure must be reported before anything after it is consumed.
	items := make([]witTypes.Result[[]uint8, streams.ByteStreamFailure], 1)
	for {
		r.reading = true
		count := func() uint32 {
			r.mu.Unlock()
			defer func() {
				original := recover()
				r.mu.Lock()
				r.reading = false
				if original != nil {
					if r.closing {
						func() {
							defer func() { _ = recover() }()
							r.closeLocked()
						}()
					}
					panic(original)
				}
			}()
			return r.src.Read(items)
		}()
		if r.closing {
			r.closeLocked()
			return 0, io.EOF
		}
		if count == 0 {
			if r.src.WriterDropped() {
				r.closeLocked()
				return 0, io.EOF
			}
			continue
		}
		item := items[0]
		if item.Tag() == witTypes.ResultErr {
			r.closeLocked()
			return 0, &OutputError{Failure: OutputFailure{item.Err()}}
		}
		chunk := item.Ok()
		if len(chunk) == 0 {
			r.emptyChunk = true
			r.closeLocked()
			return 0, &emptyChunkError{stream: r.streamName()}
		}
		n := copy(p, chunk)
		r.pending = append(r.pending[:0], chunk[n:]...)
		return n, nil
	}
}

func (r *byteReader) streamName() string {
	if r.name == "" {
		return "stream"
	}
	return r.name
}

// Output is a command's standard output or standard error, written as an
// ordinary io.Writer.
//
// The stream is finished for returned outcomes, including invalid results,
// and failed best effort when the handler panics, so nothing has
// to be closed by hand. [Output.Fail] ends it with a
// specific cause instead; the first terminal wins and later ones are ignored.
//
// An optional output the caller did not ask for discards what is written to it;
// [Output.Attached] tells the two apart. Writing to an output the command
// does not declare is an error.
type Output struct {
	// A terminal and physical release wait for an active write to settle.
	mu   sync.Mutex
	name string
	// sink is the host's writer, nil when the caller did not attach the stream.
	sink byteStreamSink
	// undeclared explains why the command has no such output, so a Write says
	// so instead of discarding silently.
	undeclared string
	// terminal records that finish or fail already ran, since the wire accepts
	// exactly one and the SDK also selects one automatically.
	terminal bool
}

// newToolOutput is a declared output, attached when sink is not nil.
func newToolOutput(name string, sink byteStreamSink) *Output {
	return &Output{name: name, sink: sink}
}

// Attached reports whether the caller receives what is written; an optional
// output the caller did not ask for discards it.
func (w *Output) Attached() bool { return w.sink != nil }

// Write sends bytes to the stream.
func (w *Output) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.undeclared != "" {
		return 0, errors.New(w.undeclared)
	}
	if w.terminal {
		return 0, &outputClosedError{fmt.Sprintf("golem: %s is already finished", w.name)}
	}
	if len(p) == 0 || w.sink == nil {
		return len(p), nil
	}
	if res := w.sink.Write(p); res.Tag() == witTypes.ResultErr {
		return 0, writeError(w.name, res.Err())
	}
	return len(p), nil
}

// Fail ends the stream with the given cause instead of finishing it cleanly.
func (w *Output) Fail(cause OutputFailure) error {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.undeclared != "" {
		return errors.New(w.undeclared)
	}
	if w.terminal {
		return nil
	}
	w.terminal = true
	if w.sink == nil {
		return nil
	}
	defer w.sink.release()
	if res := w.sink.Fail(cause.wit); res.Tag() == witTypes.ResultErr {
		return writeError(w.name, res.Err())
	}
	return nil
}

// finish selects the clean terminal, unless one was already selected. A
// stream the host supplied for an undeclared output is finished empty.
func (w *Output) finish() error {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.terminal {
		return nil
	}
	w.terminal = true
	if w.sink == nil {
		return nil
	}
	defer w.sink.release()
	if res := w.sink.Finish(); res.Tag() == witTypes.ResultErr {
		return writeError(w.name, res.Err())
	}
	return nil
}

// fail is Fail for the SDK's own use, which also ends a stream the host
// supplied for an undeclared output.
func (w *Output) fail(cause OutputFailure) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.terminal {
		return
	}
	w.terminal = true
	if w.sink != nil {
		defer w.sink.release()
		w.sink.Fail(cause.wit)
	}
}

type outputClosedError struct{ message string }

func (e *outputClosedError) Error() string { return e.message }

func writeError(name string, e streams.StreamWriteError) error {
	switch e.Tag() {
	case streams.StreamWriteErrorConcurrentOperation:
		return fmt.Errorf("golem: concurrent operation on the %s stream", name)
	case streams.StreamWriteErrorClosed:
		cause := e.Closed()
		switch cause.Tag() {
		case streams.ByteStreamCloseCauseFinished:
			return &outputClosedError{fmt.Sprintf("golem: %s stream is already finished", name)}
		case streams.ByteStreamCloseCauseConsumerCancelled:
			return &outputClosedError{fmt.Sprintf("golem: the consumer cancelled the %s stream", name)}
		case streams.ByteStreamCloseCauseFailed:
			return &OutputError{Failure: OutputFailure{cause.Failed()}}
		}
	}
	return fmt.Errorf("golem: %s stream write failed", name)
}
