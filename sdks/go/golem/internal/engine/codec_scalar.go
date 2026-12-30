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

package engine

import (
	"fmt"
	"github.com/golemcloud/golem/sdks/go/core/values"
	"reflect"

	types "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_core_types"
	witTypes "github.com/golemcloud/golem/sdks/go/golem/internal/wittypes"
)

// scalar fills in a codec for a type that occupies a single node on both sides.
// Decoding checks the tag first: the generated accessors panic on mismatch, and
// malformed input must produce an error, not a panic.
func scalar(
	c *Codec,
	body types.SchemaTypeBody,
	tag uint8,
	enc func(*ValBuilder, reflect.Value) int32,
	set func(reflect.Value, types.SchemaValueNode),
) {
	c.Body = func(*GraphBuilder) types.SchemaTypeBody { return body }
	c.Encode = enc
	c.Decode = func(d *Decoder, dst reflect.Value, idx int32) error {
		n, err := d.Node(idx)
		if err != nil {
			return err
		}
		if n.Tag() != tag {
			return fmt.Errorf("cannot decode value node (tag %d) into %s", n.Tag(), c.Typ)
		}
		set(dst, n)
		return nil
	}
}

// optionOps abstracts the two Go spellings of an optional value, so *T and
// Option[T] share one codec and therefore produce identical schemas.
type optionOps struct {
	// get reports whether the value is present, and if so yields the inner value.
	get func(v reflect.Value) (reflect.Value, bool)
	// setNone clears dst.
	setNone func(dst reflect.Value)
	// setSome prepares dst to hold a value and returns the slot to decode into.
	setSome func(dst reflect.Value) reflect.Value
}

func pointerOps(t reflect.Type) optionOps {
	return optionOps{
		get: func(v reflect.Value) (reflect.Value, bool) {
			if v.IsNil() {
				return reflect.Value{}, false
			}
			return v.Elem(), true
		},
		setNone: func(dst reflect.Value) { dst.Set(reflect.Zero(t)) },
		setSome: func(dst reflect.Value) reflect.Value {
			p := reflect.New(t.Elem())
			dst.Set(p)
			return p.Elem()
		},
	}
}

func compileOption(c *Codec, inner *Codec, ops optionOps) {
	c.Body = func(g *GraphBuilder) types.SchemaTypeBody {
		return types.MakeSchemaTypeBodyOptionType(g.Node(inner))
	}
	c.Encode = func(b *ValBuilder, v reflect.Value) int32 {
		if in, some := ops.get(v); some {
			idx := inner.Encode(b, in)
			return b.Push(types.MakeSchemaValueNodeOptionValue(witTypes.Some(idx)))
		}
		return b.Push(types.MakeSchemaValueNodeOptionValue(witTypes.None[int32]()))
	}
	c.Decode = func(d *Decoder, dst reflect.Value, idx int32) error {
		n, err := d.Node(idx)
		if err != nil {
			return err
		}
		if n.Tag() != types.SchemaValueNodeOptionValue {
			return fmt.Errorf("cannot decode value node (tag %d) into %s", n.Tag(), c.Typ)
		}
		opt := n.OptionValue()
		if opt.IsNone() {
			ops.setNone(dst)
			return nil
		}
		return inner.Decode(d, ops.setSome(dst), opt.Some())
	}
}

// optionValueOps drives Option[T] through the same codec as *T, so the two
// spellings produce identical schemas and are interchangeable.
func optionValueOps() optionOps {
	return optionOps{
		get: func(v reflect.Value) (reflect.Value, bool) {
			elem, some, _ := values.OptionGet(v.Interface())
			return elem, some
		},
		setNone: func(dst reflect.Value) {
			values.OptionSetNone(dst.Addr().Interface())
		},
		setSome: func(dst reflect.Value) reflect.Value {
			elem, _ := values.OptionSetSome(dst.Addr().Interface())
			return elem
		},
	}
}
