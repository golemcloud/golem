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

package golem

import (
	"fmt"
	"reflect"

	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
)

// streamish lets the deriver recognise an AgentStream without knowing its item
// type, resolved once against the zero value like the other SDK composites.
type streamish interface {
	streamElem() reflect.Type
	streamTake() (treeSource, error)
	streamRestore(*types.SchemaValueNode)
}

func (s AgentStream[T]) streamElem() reflect.Type { return reflect.TypeFor[T]() }

// streamTake hands the reading endpoint on. It is the affine move: the stream
// is unusable afterwards, through this copy or any other, because they share
// the state.
func (s AgentStream[T]) streamTake() (treeSource, error) {
	if s.st == nil {
		return treeSource{}, errStreamClosed
	}
	switch {
	case s.st.taken:
		return treeSource{}, errStreamTransferred
	case s.st.closed:
		return treeSource{}, errStreamClosed
	case s.st.started:
		// The items already read cannot be put back, so the receiver would get
		// a different stream from the one it was promised.
		return treeSource{}, errStreamPartiallyRead
	}
	s.st.taken = true
	return s.st.src, nil
}

func (s AgentStream[T]) streamRestore(node *types.SchemaValueNode) {
	if node != nil {
		src, ok := streamSourceFromNode(*node)
		if !ok {
			panic("golem: cannot restore a transferred stream")
		}
		s.st.src = src
	}
	s.st.taken = false
}

// compileStream lowers AgentStream[T] to the WIT stream type.
func compileStream(c *engine.Codec, inner *engine.Codec) {
	c.Body = func(g *engine.GraphBuilder) types.SchemaTypeBody {
		// Always typed: Go has no way to spell an untyped stream, and an
		// untyped one could not supply an item codec anyway.
		return streamTypeBody(g.Node(inner))
	}

	c.Encode = func(b *engine.ValBuilder, v reflect.Value) int32 {
		stream := v.Interface().(streamish)
		src, err := stream.streamTake()
		if err != nil {
			panic(&engine.EncodeError{Msg: err.Error()})
		}
		var wrapped *types.SchemaValueNode
		b.Moved(func() { stream.streamRestore(wrapped) })
		node, ok := streamNodeFrom(src)
		if !ok {
			panic(&engine.EncodeError{Msg: "a stream can only be transferred from inside a component"})
		}
		wrapped = &node
		return b.Push(node)
	}

	c.Decode = func(d *engine.Decoder, dst reflect.Value, idx int32) error {
		n, err := d.Node(idx)
		if err != nil {
			return err
		}
		if n.Tag() != types.SchemaValueNodeStreamValue {
			return fmt.Errorf("cannot decode value node (tag %d) into %s", n.Tag(), c.Typ)
		}
		// The endpoint is taken now but not read: forwarding a stream that was
		// never read must stay a pure move, with no items pumped through here.
		src, ok := streamSourceFromNode(n)
		if !ok {
			return fmt.Errorf("golem: a stream can only be received inside a component")
		}
		fresh := reflect.New(c.Typ)
		fresh.Interface().(streamReceiver).streamReceive(src)
		dst.Set(fresh.Elem())
		return nil
	}
}

// streamReceiver initialises a zero AgentStream with a received endpoint. Its
// state is unexported, and reflection cannot set an unexported field, so the
// decoder goes through this method on a pointer to a fresh value instead.
type streamReceiver interface {
	streamReceive(src treeSource)
}

func (s *AgentStream[T]) streamReceive(src treeSource) {
	s.st = &streamState{src: src}
	s.codec = defaultStreamCodec[T]()
}
