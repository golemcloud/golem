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

package golem

import (
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// These three constructors are the only places a generated stream resource is
// bound to the stream interfaces. Binding one materializes its Drop method,
// which is a host call, so doing it in a shared file would drag
// //go:wasmimport symbols into a native link that has no bodies for them.

func newStreamPair() (treeSink, treeSource) {
	w, r := types.MakeStreamSchemaValueTree()
	fw, fr := types.MakeFutureOptionResultUnitStreamError()
	sink, src := sinkOf(w), sourceOf(r)
	sink.drop = func() { w.Drop(); fw.Drop() }
	sink.finish = func(err error) {
		w.Drop()
		outcome := witTypes.Ok[witTypes.Unit, types.StreamError](witTypes.Unit{})
		if err != nil {
			outcome = witTypes.Err[witTypes.Unit, types.StreamError](streamFailure(err))
		}
		fw.Write(witTypes.Some(outcome))
	}
	src.future = fr
	src.outcome = func() error {
		outcome := fr.Read()
		if outcome.IsNone() {
			return &StreamError{Kind: StreamAbandoned}
		}
		if outcome.Some().IsErr() {
			return streamErrorFromWire(outcome.Some().Err())
		}
		return nil
	}
	src.drop = func() { r.Drop(); fr.Drop() }
	return sink, src
}

// sourceOf and sinkOf bind a host endpoint to the function-struct the stream
// logic uses. They are the only places a generated stream endpoint is touched.
func sourceOf(r *witTypes.StreamReader[types.SchemaValueTree]) treeSource {
	return treeSource{
		read:          r.Read,
		writerDropped: r.WriterDropped,
		drop:          r.Drop,
		reader:        r,
	}
}

func sinkOf(w *witTypes.StreamWriter[types.SchemaValueTree]) treeSink {
	return treeSink{
		write:         w.Write,
		readerDropped: w.ReaderDropped,
		drop:          w.Drop,
	}
}

// streamSourceFromNode keeps an unread stream in its opaque host wrapper.
// Reading unwraps it; forwarding or retrying an unconsumed send moves the
// original wrapper without registering a second producer.
func streamSourceFromNode(n types.SchemaValueNode) (treeSource, bool) {
	var src treeSource
	unwrap := func() treeSource {
		if src.reader == nil {
			r, outcome := types.SchemaValueStreamUnwrap(n.StreamValue())
			src = sourceOf(r)
			src.outcome = func() error {
				result := outcome.Read()
				if result.IsErr() {
					return streamErrorFromWire(result.Err())
				}
				return nil
			}
			src.drop = func() { r.Drop(); outcome.Drop() }
		}
		return src
	}
	return treeSource{
		read:          func(dst []types.SchemaValueTree) uint32 { return unwrap().read(dst) },
		writerDropped: func() bool { return unwrap().writerDropped() },
		outcome:       func() error { return unwrap().outcome() },
		drop: func() {
			if src.reader == nil {
				n.StreamValue().Drop()
			} else {
				src.drop()
			}
		},
		reader: &n,
	}, true
}

// streamNodeFrom turns a reading endpoint back into a value node for transfer.
// Only an endpoint that came from the host can go back to it.
func streamNodeFrom(src treeSource) (types.SchemaValueNode, bool) {
	if n, ok := src.reader.(*types.SchemaValueNode); ok {
		return *n, true
	}
	r, ok := src.reader.(*witTypes.StreamReader[types.SchemaValueTree])
	if !ok {
		return types.SchemaValueNode{}, false
	}
	outcome := src.future.(*witTypes.FutureReader[witTypes.Option[types.StreamOutcome]])
	wrapped := types.SchemaValueStreamWrap(r, outcome)
	return types.MakeSchemaValueNodeStreamValue(wrapped), true
}

// streamTypeBody builds the stream type node for an item type.
func streamTypeBody(item int32) types.SchemaTypeBody {
	return types.MakeSchemaTypeBodyStreamType(witTypes.Some(item))
}
