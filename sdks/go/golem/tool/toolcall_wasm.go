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

//go:build wasip1

package tool

import (
	"io"
	"slices"
	"time"

	"github.com/golemcloud/golem/sdks/go/golem/internal/link"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	toolHost "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_tool_host"
	clock "github.com/golemcloud/golem/sdks/go/golem/internal/wit/wasi_clocks_0_3_0_system_clock"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witasync"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// startToolCallHost invokes through the host's tool RPC resource. It awaits
// through the asynchronous import, for the same reason [MethodDef.Call] does:
// it is the form a suspended caller is resumed into, and it lets the stdin pump
// run while the call is in flight.
func startToolCallHost(
	tool string, path []string, input types.TypedSchemaValue, stdin io.Reader, streams Streams,
) (toolCall, error) {
	created := toolHost.ToolRpcCreate(tool)
	if created.Tag() == witTypes.ResultErr {
		return toolCall{}, toolCallErrorFromWit(tool, path, created.Err())
	}
	rpc := created.Ok()

	stdinArg := witTypes.None[*toolHost.ToolStdin]()
	if stdin != nil {
		writer, handle, closed := toolHost.CreateStdin()
		stdinArg = witTypes.Some(handle)
		go pumpStdin(stdin, hostStdin{writer}, func() { closed.Wait() }, closed.Drop)
	}
	stdoutArg, stdout := requestOutput("stdout", streams.Stdout)
	stderrArg, stderr := requestOutput("stderr", streams.Stderr)

	var cancellation witasync.Cancellation
	path = slices.Clone(path)
	// Dynamic callers mark their original card nodes sent after Start returns.
	// Retain the pool until this goroutine lowers the native import arguments.
	input.Value.ValueNodes = slices.Clone(input.Value.ValueNodes)
	return nativeCall(func() toolOutcome {
		defer rpc.Drop()
		res, returned := rpc.InvokeAndAwaitCancelable(&cancellation, path, input, stdinArg, stdoutArg, stderrArg)
		if !returned {
			e := types.MakeRpcErrorCancelled("cancelled")
			return toolOutcome{err: &e}
		}
		if res.Tag() == witTypes.ResultErr {
			e := res.Err()
			return toolOutcome{err: &e}
		}
		return toolOutcome{result: toolResult{value: res.Ok()}}
	}, cancellation.Cancel, stdout, stderr), nil
}

// requestOutput creates the target and reader of an output the call requests.
func requestOutput(name string, requested bool) (witTypes.Option[*toolHost.ToolOutput], *byteReader) {
	if !requested {
		return witTypes.None[*toolHost.ToolOutput](), nil
	}
	handle, reader := toolHost.CreateOutput()
	return witTypes.Some(handle), &byteReader{src: reader, name: name, release: reader.Drop}
}

// hostStdin is the host's standard input writer of a call.
type hostStdin struct{ w *toolHost.ToolStdinWriter }

func (h hostStdin) write(p []byte) bool {
	return h.w.Write(p).Tag() != witTypes.ResultErr
}

func (h hostStdin) finish()              { h.w.Finish() }
func (h hostStdin) fail(f OutputFailure) { h.w.Fail(f.wit) }
func (h hostStdin) release()             { h.w.Drop() }

func admitToolCallHost(tool string, path []string, input types.TypedSchemaValue, stdin io.Reader, at *time.Time) (link.InvocationOps, error) {
	created := toolHost.ToolRpcCreate(tool)
	if created.IsErr() {
		return link.InvocationOps{}, toolCallErrorFromWit(tool, path, created.Err())
	}
	rpc := created.Ok()
	defer rpc.Drop()
	if at != nil {
		res := rpc.Schedule(clock.Instant{Seconds: at.Unix(), Nanoseconds: uint32(at.Nanosecond())}, slices.Clone(path), input)
		if res.IsErr() {
			return link.InvocationOps{}, toolCallErrorFromWit(tool, path, res.Err())
		}
		return link.HostInvocationOps(res.Ok()), nil
	}
	stdinArg := witTypes.None[*toolHost.ToolStdin]()
	if stdin != nil {
		writer, handle, closed := toolHost.CreateStdin()
		stdinArg = witTypes.Some(handle)
		go pumpStdin(stdin, hostStdin{writer}, func() { closed.Wait() }, closed.Drop)
	}
	res := rpc.Trigger(slices.Clone(path), input, stdinArg)
	if res.IsErr() {
		return link.InvocationOps{}, toolCallErrorFromWit(tool, path, res.Err())
	}
	return link.HostInvocationOps(res.Ok()), nil
}
