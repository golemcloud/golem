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

package schema

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/golemcloud/golem/sdks/go/core/values"
)

// Canonical JSON.
//
// This is the one implementation in Go, and it follows the host exactly. The
// contract is written down in golem-skills/skills/common/golem-agent-reflection
// and implemented by golem-schema/src/schema/render/json_value.rs:
//
//   - integers through 32 bits are JSON numbers;
//   - s64, u64, duration nanoseconds and quantity mantissas are canonical
//     base-10 strings, because a JSON number cannot carry the full range;
//   - a duration is {"nanoseconds": "…"}, a quantity is
//     {"mantissa": "…", "scale": n, "unit": "…"};
//   - leading zeroes, a leading +, and -0 are all invalid;
//   - a variant case with no payload is its bare name, one with a payload is
//     {name: value};
//   - flags are the array of selected names;
//   - a map is [[k, v], …], since keys need not be strings;
//   - an absent option is null;
//   - a result is {"ok": …} or {"err": …};
//   - binary is base64url with no padding.
//
// Diverging from any of this is not a stylistic choice: an SDK that renders a
// wide integer as a number, or a duration as a string, produces JSON the host
// and the other SDKs read differently.

// UnpackJSON renders a value as canonical JSON, using ordinary Go values.
func (r Ref) UnpackJSON(v SchemaValue) (any, error) {
	return (&unpacker{ref: r}).render(r.typ, v, "")
}

type unpacker struct{ ref Ref }

func (u *unpacker) render(t SchemaType, v SchemaValue, path string) (any, error) {
	body, err := u.ref.At(t).body()
	if err != nil {
		return nil, err
	}

	switch b := body.(type) {
	case BoolType:
		n, err := expect[BoolValue](v, path, "bool")
		return n.Value, err
	case S8Type:
		n, err := expect[S8Value](v, path, "s8")
		return int64(n.Value), err
	case S16Type:
		n, err := expect[S16Value](v, path, "s16")
		return int64(n.Value), err
	case S32Type:
		n, err := expect[S32Value](v, path, "s32")
		return int64(n.Value), err
	case S64Type:
		// Wide integers travel as strings; see the contract above.
		n, err := expect[S64Value](v, path, "s64")
		if err != nil {
			return nil, err
		}
		return strconv.FormatInt(n.Value, 10), nil
	case U8Type:
		n, err := expect[U8Value](v, path, "u8")
		return uint64(n.Value), err
	case U16Type:
		n, err := expect[U16Value](v, path, "u16")
		return uint64(n.Value), err
	case U32Type:
		n, err := expect[U32Value](v, path, "u32")
		return uint64(n.Value), err
	case U64Type:
		n, err := expect[U64Value](v, path, "u64")
		if err != nil {
			return nil, err
		}
		return strconv.FormatUint(n.Value, 10), nil
	case F32Type:
		n, err := expect[F32Value](v, path, "f32")
		return float64(n.Value), err
	case F64Type:
		n, err := expect[F64Value](v, path, "f64")
		return n.Value, err
	case CharType:
		n, err := expect[CharValue](v, path, "char")
		return string(n.Value), err
	case StringType:
		n, err := expect[StringValue](v, path, "string")
		return utf8Rendered(n.Value, path, err)
	case JsonType:
		n, err := expect[JsonValue](v, path, "json")
		if err != nil {
			return nil, err
		}
		if err := checkJSON(n.Value, path); err != nil {
			return nil, err
		}
		return json.RawMessage(n.Value), nil
	case PathType:
		n, err := expect[PathValue](v, path, "path")
		return utf8Rendered(n.Value, path, err)
	case UrlType:
		n, err := expect[UrlValue](v, path, "url")
		return utf8Rendered(n.Value, path, err)

	case DatetimeType:
		n, err := expect[DatetimeValue](v, path, "datetime")
		if err != nil {
			return nil, err
		}
		return time.Unix(n.Seconds, int64(n.Nanoseconds)).UTC().Format(time.RFC3339Nano), nil
	case DurationType:
		n, err := expect[DurationValue](v, path, "duration")
		if err != nil {
			return nil, err
		}
		return map[string]any{"nanoseconds": strconv.FormatInt(n.Nanoseconds, 10)}, nil
	case UUIDType:
		n, err := expect[UUIDValue](v, path, "uuid")
		if err != nil {
			return nil, err
		}
		return n.Value.String(), nil
	case QuantityType:
		n, err := expect[QuantityValueNode](v, path, "quantity")
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"mantissa": strconv.FormatInt(n.Value.Mantissa, 10),
			"scale":    n.Value.Scale,
			"unit":     n.Value.Unit,
		}, nil
	case TextType:
		n, err := expect[TextValue](v, path, "text")
		if err != nil {
			return nil, err
		}
		if err := checkUTF8(n.Text, path); err != nil {
			return nil, err
		}
		out := map[string]any{"text": n.Text}
		if n.Language != nil {
			out["language"] = *n.Language
		}
		return out, nil
	case BinaryType:
		n, err := expect[BinaryValue](v, path, "binary")
		if err != nil {
			return nil, err
		}
		out := map[string]any{"bytes": base64.RawURLEncoding.EncodeToString(n.Bytes)}
		if n.MimeType != nil {
			out["mimeType"] = *n.MimeType
		}
		return out, nil

	case RecordType:
		n, err := expect[RecordValue](v, path, "record")
		if err != nil {
			return nil, err
		}
		if len(n.Fields) != len(b.Fields) {
			return nil, fmt.Errorf("%s: record has %d field(s), want %d",
				pathOrRoot(path), len(n.Fields), len(b.Fields))
		}
		out := make(map[string]any, len(b.Fields))
		for i, f := range b.Fields {
			rendered, err := u.render(f.Body, n.Fields[i], child(path, f.Name))
			if err != nil {
				return nil, err
			}
			out[f.Name] = rendered
		}
		return out, nil

	case VariantType:
		n, err := expect[VariantValue](v, path, "variant")
		if err != nil {
			return nil, err
		}
		if int(n.Case) >= len(b.Cases) {
			return nil, fmt.Errorf("%s: variant case %d is not declared", pathOrRoot(path), n.Case)
		}
		declared := b.Cases[n.Case]
		if n.Payload == nil {
			if declared.Payload != nil {
				return nil, fmt.Errorf("%s: variant case %q declares a payload but carries none",
					pathOrRoot(path), declared.Name)
			}
			// A payload-less case is just its name.
			return declared.Name, nil
		}
		if declared.Payload == nil {
			return nil, fmt.Errorf("%s: variant case %q carries a payload but declares none",
				pathOrRoot(path), declared.Name)
		}
		rendered, err := u.render(*declared.Payload, *n.Payload, child(path, declared.Name))
		if err != nil {
			return nil, err
		}
		return map[string]any{declared.Name: rendered}, nil

	case EnumType:
		n, err := expect[EnumValue](v, path, "enum")
		if err != nil {
			return nil, err
		}
		if int(n.Case) >= len(b.Cases) {
			return nil, fmt.Errorf("%s: enum case %d is not declared", pathOrRoot(path), n.Case)
		}
		return b.Cases[n.Case], nil

	case FlagsType:
		n, err := expect[FlagsValue](v, path, "flags")
		if err != nil {
			return nil, err
		}
		if len(n.Set) != len(b.Flags) {
			return nil, fmt.Errorf("%s: flags value has %d entries, want %d",
				pathOrRoot(path), len(n.Set), len(b.Flags))
		}
		out := make([]any, 0, len(b.Flags))
		for i, on := range n.Set {
			if on {
				out = append(out, b.Flags[i])
			}
		}
		return out, nil

	case TupleType:
		n, err := expect[TupleValue](v, path, "tuple")
		if err != nil {
			return nil, err
		}
		if len(n.Elements) != len(b.Elements) {
			return nil, fmt.Errorf("%s: tuple has %d element(s), want %d",
				pathOrRoot(path), len(n.Elements), len(b.Elements))
		}
		out := make([]any, 0, len(b.Elements))
		for i, elem := range b.Elements {
			rendered, err := u.render(elem, n.Elements[i], child(path, fmt.Sprintf("[%d]", i)))
			if err != nil {
				return nil, err
			}
			out = append(out, rendered)
		}
		return out, nil

	case ListType:
		n, err := expect[ListValue](v, path, "list")
		if err != nil {
			return nil, err
		}
		return u.renderItems(b.Element, n.Items, path)
	case FixedListType:
		n, err := expect[FixedListValue](v, path, "fixed list")
		if err != nil {
			return nil, err
		}
		if uint32(len(n.Items)) != b.Length {
			return nil, fmt.Errorf("%s: fixed list has %d item(s), want %d",
				pathOrRoot(path), len(n.Items), b.Length)
		}
		return u.renderItems(b.Element, n.Items, path)

	case MapType:
		// A map is a list of pairs: its keys are not necessarily strings.
		n, err := expect[MapValue](v, path, "map")
		if err != nil {
			return nil, err
		}
		out := make([]any, 0, len(n.Entries))
		for i, entry := range n.Entries {
			k, err := u.render(b.Key, entry.Key, child(path, fmt.Sprintf("[%d].key", i)))
			if err != nil {
				return nil, err
			}
			val, err := u.render(b.Value, entry.Value, child(path, fmt.Sprintf("[%d].value", i)))
			if err != nil {
				return nil, err
			}
			out = append(out, []any{k, val})
		}
		return out, nil

	case OptionType:
		n, err := expect[OptionValue](v, path, "option")
		if err != nil {
			return nil, err
		}
		if n.Value == nil {
			return nil, nil
		}
		return u.render(b.Inner, *n.Value, path)

	case ResultType:
		n, err := expect[ResultValue](v, path, "result")
		if err != nil {
			return nil, err
		}
		arm, declared := "ok", b.Ok
		if n.IsErr {
			arm, declared = "err", b.Err
		}
		switch {
		case declared == nil && n.Value != nil:
			return nil, fmt.Errorf("%s: result arm %q carries a payload but declares none", pathOrRoot(path), arm)
		case declared != nil && n.Value == nil:
			return nil, fmt.Errorf("%s: result arm %q declares a payload but carries none", pathOrRoot(path), arm)
		case declared == nil:
			return map[string]any{arm: nil}, nil
		}
		rendered, err := u.render(*declared, *n.Value, child(path, arm))
		if err != nil {
			return nil, err
		}
		return map[string]any{arm: rendered}, nil

	case UnionType:
		// A union is written as its branch body: the tag is recovered by the
		// branch's discriminator rule, not carried in the JSON.
		n, err := expect[UnionValue](v, path, "union")
		if err != nil {
			return nil, err
		}
		for _, branch := range b.Branches {
			if branch.Tag == n.Tag {
				return u.render(branch.Body, n.Body, child(path, n.Tag))
			}
		}
		return nil, fmt.Errorf("%s: union tag %q is not a declared branch", pathOrRoot(path), n.Tag)

	case SecretType, QuotaTokenType, PermissionCardType:
		// These are host-held handles. A caller sees an opaque reference, never
		// the material, so there is nothing to render.
		return nil, fmt.Errorf("%s: host-managed capabilities cannot be rendered as JSON", pathOrRoot(path))
	case StreamType, FutureType:
		return nil, fmt.Errorf("%s: streams and futures have no JSON representation", pathOrRoot(path))
	}
	return nil, fmt.Errorf("%s: unsupported schema type %T", pathOrRoot(path), body)
}

// utf8Rendered is a string rendered for canonical JSON, refused when it is not
// valid UTF-8: encoding/json would send it with U+FFFD in place of each invalid
// byte.
func utf8Rendered(s, path string, err error) (any, error) {
	if err != nil {
		return nil, err
	}
	if err := checkUTF8(s, path); err != nil {
		return nil, err
	}
	return s, nil
}

func (u *unpacker) renderItems(elem SchemaType, items []SchemaValue, path string) (any, error) {
	out := make([]any, 0, len(items))
	for i, item := range items {
		rendered, err := u.render(elem, item, child(path, fmt.Sprintf("[%d]", i)))
		if err != nil {
			return nil, err
		}
		out = append(out, rendered)
	}
	return out, nil
}

// expect narrows a value to the case its type calls for. A mismatch here means
// the value and the schema disagree, which is worth reporting precisely rather
// than rendering something plausible.
func expect[T SchemaValue](v SchemaValue, path, want string) (T, error) {
	typed, ok := v.(T)
	if !ok {
		var zero T
		return zero, fmt.Errorf("%s: expected a %s value, got %T", pathOrRoot(path), want, v)
	}
	return typed, nil
}

// child extends a path for an error message.
func child(path, seg string) string {
	if path == "" {
		return seg
	}
	if len(seg) > 0 && seg[0] == '[' {
		return path + seg
	}
	return path + "." + seg
}

// pathOrRoot names the position in an error message.
func pathOrRoot(path string) string {
	if path == "" {
		return "value"
	}
	return path
}

var canonicalSigned = regexp.MustCompile(`^-?(0|[1-9][0-9]*)$`)

// checkedIntegerString parses a canonical base-10 integer string. Leading
// zeroes, a leading `+` and `-0` are rejected so that one value has one
// spelling — receivers compare these as strings.
func checkedIntegerString(raw string, label string) (int64, error) {
	if !canonicalSigned.MatchString(raw) || raw == "-0" {
		return 0, fmt.Errorf("%s must be a canonical base-10 integer string, found %q", label, raw)
	}
	n, err := strconv.ParseInt(raw, 10, 64)
	if err != nil {
		return 0, fmt.Errorf("%s is out of range for a 64-bit signed integer: %q", label, raw)
	}
	return n, nil
}

func checkedUnsignedString(raw string, label string) (uint64, error) {
	if !canonicalSigned.MatchString(raw) || raw == "" || raw[0] == '-' {
		return 0, fmt.Errorf("%s must be a canonical base-10 unsigned integer string, found %q", label, raw)
	}
	n, err := strconv.ParseUint(raw, 10, 64)
	if err != nil {
		return 0, fmt.Errorf("%s is out of range for a 64-bit unsigned integer: %q", label, raw)
	}
	return n, nil
}

// PackJSON is the inverse of [Ref.UnpackJSON]: it builds a value from canonical
// JSON.
//
// A root record field the reference has a default for may be left out; it is
// then that default, checked against the field's type like any other value.
func (r Ref) PackJSON(value any) (SchemaValue, error) {
	return (&packer{ref: r.At(r.typ), defaults: r.rootFieldDefaults()}).build(r.typ, value, "")
}

// PackJSONUnrestricted is [Ref.PackJSON] without the checks of restrictions,
// at any depth; [Ref.Validate] makes them later. A command-line reader decodes
// every argument this way before it validates the whole input, as golem-schema
// does. An empty path or URL is still refused, because it is malformed.
func (r Ref) PackJSONUnrestricted(value any) (SchemaValue, error) {
	return (&packer{ref: r.At(r.typ), defaults: r.rootFieldDefaults(), unrestricted: true}).build(r.typ, value, "")
}

// PackJSONBytes is [Ref.PackJSON] over serialised JSON.
func (r Ref) PackJSONBytes(data []byte) (SchemaValue, error) {
	value, err := decodeJSONBytes(data)
	if err != nil {
		return nil, err
	}
	return r.PackJSON(value)
}

// PackJSONBytesUnrestricted is [Ref.PackJSONUnrestricted] over serialised
// JSON.
func (r Ref) PackJSONBytesUnrestricted(data []byte) (SchemaValue, error) {
	value, err := decodeJSONBytes(data)
	if err != nil {
		return nil, err
	}
	return r.PackJSONUnrestricted(value)
}

// decodeJSONBytes checks one serialised JSON value and keeps its text, so
// the packer reads it through the schema.
func decodeJSONBytes(data []byte) (json.RawMessage, error) {
	var value json.RawMessage
	dec := json.NewDecoder(bytes.NewReader(data))
	if err := dec.Decode(&value); err != nil {
		return nil, fmt.Errorf("golem: invalid JSON: %w", err)
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil, errors.New("golem: invalid JSON: data after the value")
	}
	if err := checkJSONUnicode(string(data), ""); err != nil {
		return nil, err
	}
	return value, nil
}

// decodePackJSON retains child text until its schema is known. JSON leaves
// must be checked before decoding can discard duplicate object members.
func decodePackJSON(raw json.RawMessage, shallow bool) (any, error) {
	raw = bytes.TrimSpace(raw)
	if shallow && len(raw) > 0 {
		switch raw[0] {
		case '{':
			var fields map[string]json.RawMessage
			if err := json.Unmarshal(raw, &fields); err != nil {
				return nil, err
			}
			out := make(map[string]any, len(fields))
			for key, value := range fields {
				out[key] = value
			}
			return out, nil
		case '[':
			var items []json.RawMessage
			if err := json.Unmarshal(raw, &items); err != nil {
				return nil, err
			}
			out := make([]any, len(items))
			for i, value := range items {
				out[i] = value
			}
			return out, nil
		}
	}
	var value any
	dec := json.NewDecoder(bytes.NewReader(raw))
	// Numbers stay exact until the schema says how to read them.
	dec.UseNumber()
	err := dec.Decode(&value)
	return value, err
}

// UnpackJSONBytes is [Ref.UnpackJSON] followed by serialisation.
func (r Ref) UnpackJSONBytes(v SchemaValue) ([]byte, error) {
	rendered, err := r.UnpackJSON(v)
	if err != nil {
		return nil, err
	}
	return json.Marshal(rendered)
}

type packer struct {
	ref Ref
	// defaults are the root record's field defaults. The first build call,
	// which is the root's, takes them, so no nested record sees them.
	defaults map[string]SchemaValue
	// unrestricted skips the checks of restrictions; see PackJSONUnrestricted.
	unrestricted bool
}

// restricted returns the error of a restriction check, or nil when the
// packer skips restrictions.
func (p *packer) restricted(err error) error {
	if p.unrestricted {
		return nil
	}
	return err
}

func (p *packer) build(t SchemaType, value any, path string) (SchemaValue, error) {
	defaults := p.defaults
	p.defaults = nil
	body, err := p.ref.At(t).body()
	if err != nil {
		return nil, err
	}
	if raw, ok := value.(json.RawMessage); ok {
		shallow, decode := false, true
		switch body.(type) {
		case JsonType:
			if err := checkJSON(string(raw), path); err != nil {
				return nil, err
			}
		case RecordType, VariantType, ResultType, TupleType, ListType, FixedListType, MapType:
			shallow = true
		case OptionType, UnionType:
			// These wrappers use the same text as their selected inner type.
			decode = bytes.Equal(bytes.TrimSpace(raw), []byte("null"))
		}
		if decode {
			value, err = decodePackJSON(raw, shallow)
			if err != nil {
				return nil, fmt.Errorf("%s: invalid JSON: %w", pathOrRoot(path), err)
			}
		}
	}

	switch b := body.(type) {
	case BoolType:
		v, ok := value.(bool)
		if !ok {
			return nil, typeErr(path, "boolean", value)
		}
		return BoolValue{Value: v}, nil

	case S8Type:
		n, err := jsonInt(value, path, math.MinInt8, math.MaxInt8)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, signedBound(n), path))
		}
		return S8Value{Value: int8(n)}, err
	case S16Type:
		n, err := jsonInt(value, path, math.MinInt16, math.MaxInt16)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, signedBound(n), path))
		}
		return S16Value{Value: int16(n)}, err
	case S32Type:
		n, err := jsonInt(value, path, math.MinInt32, math.MaxInt32)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, signedBound(n), path))
		}
		return S32Value{Value: int32(n)}, err
	case S64Type:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "canonical integer string", value)
		}
		n, err := checkedIntegerString(raw, pathOrRoot(path))
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, signedBound(n), path))
		}
		return S64Value{Value: n}, err

	case U8Type:
		n, err := jsonUint(value, path, math.MaxUint8)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, unsignedBound(n), path))
		}
		return U8Value{Value: uint8(n)}, err
	case U16Type:
		n, err := jsonUint(value, path, math.MaxUint16)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, unsignedBound(n), path))
		}
		return U16Value{Value: uint16(n)}, err
	case U32Type:
		n, err := jsonUint(value, path, math.MaxUint32)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, unsignedBound(n), path))
		}
		return U32Value{Value: uint32(n)}, err
	case U64Type:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "canonical integer string", value)
		}
		n, err := checkedUnsignedString(raw, pathOrRoot(path))
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, unsignedBound(n), path))
		}
		return U64Value{Value: n}, err

	case F32Type:
		f, err := jsonFloat(value, path)
		if err == nil && math.IsInf(float64(float32(f)), 0) {
			err = fmt.Errorf("%s: %v is outside the f32 range", pathOrRoot(path), f)
		}
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, floatBound(float64(float32(f))), path))
		}
		return F32Value{Value: float32(f)}, err
	case F64Type:
		f, err := jsonFloat(value, path)
		if err == nil {
			err = p.restricted(checkNumeric(b.Restrictions, floatBound(f), path))
		}
		return F64Value{Value: f}, err

	case CharType:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "single-character string", value)
		}
		runes := []rune(raw)
		if len(runes) != 1 {
			return nil, fmt.Errorf("%s: expected exactly one character, found %d", pathOrRoot(path), len(runes))
		}
		return CharValue{Value: runes[0]}, nil
	case StringType:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "string", value)
		}
		return StringValue{Value: raw}, nil
	case JsonType:
		raw, err := json.Marshal(value)
		if err != nil {
			return nil, fmt.Errorf("%s: invalid JSON: %w", pathOrRoot(path), err)
		}
		if err := checkJSON(string(raw), path); err != nil {
			return nil, err
		}
		return JsonValue{Value: string(raw)}, nil
	case PathType:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "string", value)
		}
		// An empty path is malformed, not a restricted value.
		err := checkPath(b.Spec, raw, path)
		if raw != "" {
			err = p.restricted(err)
		}
		return PathValue{Value: raw}, err
	case UrlType:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "string", value)
		}
		// An empty URL is malformed, not a restricted value.
		err := checkURL(b.Restrictions, raw, path)
		if raw != "" {
			err = p.restricted(err)
		}
		return UrlValue{Value: raw}, err

	case DatetimeType:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "RFC 3339 timestamp", value)
		}
		ts, err := time.Parse(time.RFC3339Nano, raw)
		if err != nil {
			return nil, fmt.Errorf("%s: %q is not an RFC 3339 timestamp", pathOrRoot(path), raw)
		}
		return DatetimeValue{Seconds: ts.Unix(), Nanoseconds: uint32(ts.Nanosecond())}, nil

	case DurationType:
		obj, ok := value.(map[string]any)
		if !ok {
			return nil, typeErr(path, `an object with "nanoseconds"`, value)
		}
		if err := onlyKeys(obj, path, "nanoseconds"); err != nil {
			return nil, err
		}
		raw, ok := obj["nanoseconds"].(string)
		if !ok {
			return nil, typeErr(child(path, "nanoseconds"), "canonical integer string", obj["nanoseconds"])
		}
		n, err := checkedIntegerString(raw, pathOrRoot(child(path, "nanoseconds")))
		return DurationValue{Nanoseconds: n}, err

	case UUIDType:
		raw, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "hyphenated UUID string", value)
		}
		u, err := values.ParseUUID(raw)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", pathOrRoot(path), err)
		}
		return UUIDValue{Value: u}, nil

	case QuantityType:
		obj, ok := value.(map[string]any)
		if !ok {
			return nil, typeErr(path, "a quantity object", value)
		}
		if err := onlyKeys(obj, path, "mantissa", "scale", "unit"); err != nil {
			return nil, err
		}
		rawMantissa, ok := obj["mantissa"].(string)
		if !ok {
			return nil, typeErr(child(path, "mantissa"), "canonical integer string", obj["mantissa"])
		}
		mantissa, err := checkedIntegerString(rawMantissa, pathOrRoot(child(path, "mantissa")))
		if err != nil {
			return nil, err
		}
		scale, err := jsonInt(obj["scale"], child(path, "scale"), math.MinInt32, math.MaxInt32)
		if err != nil {
			return nil, err
		}
		unit, ok := obj["unit"].(string)
		if !ok {
			return nil, typeErr(child(path, "unit"), "string", obj["unit"])
		}
		q := QuantityValue{Mantissa: mantissa, Scale: int32(scale), Unit: unit}
		return QuantityValueNode{Value: q}, p.restricted(checkQuantity(b.Spec, q, path))

	case TextType:
		obj, ok := value.(map[string]any)
		if !ok {
			return nil, typeErr(path, `an object with "text"`, value)
		}
		if err := onlyKeys(obj, path, "text", "language"); err != nil {
			return nil, err
		}
		text, ok := obj["text"].(string)
		if !ok {
			return nil, typeErr(child(path, "text"), "string", obj["text"])
		}
		out := TextValue{Text: text}
		if lang, present := obj["language"]; present {
			s, ok := lang.(string)
			if !ok {
				return nil, typeErr(child(path, "language"), "string", lang)
			}
			out.Language = &s
		}
		return out, p.restricted(checkText(b.Restrictions, out, path))

	case BinaryType:
		obj, ok := value.(map[string]any)
		if !ok {
			return nil, typeErr(path, `an object with "bytes"`, value)
		}
		if err := onlyKeys(obj, path, "bytes", "mimeType"); err != nil {
			return nil, err
		}
		encoded, ok := obj["bytes"].(string)
		if !ok {
			return nil, typeErr(child(path, "bytes"), "base64url string", obj["bytes"])
		}
		raw, err := base64.RawURLEncoding.Strict().DecodeString(encoded)
		if err != nil {
			return nil, fmt.Errorf("%s: not base64url without padding", pathOrRoot(child(path, "bytes")))
		}
		out := BinaryValue{Bytes: raw}
		if mime, present := obj["mimeType"]; present {
			s, ok := mime.(string)
			if !ok {
				return nil, typeErr(child(path, "mimeType"), "string", mime)
			}
			if !mimeTypeRE.MatchString(s) {
				return nil, fmt.Errorf("%s: %q is not a MIME type", pathOrRoot(child(path, "mimeType")), s)
			}
			out.MimeType = &s
		}
		return out, p.restricted(checkBinary(b.Restrictions, out, path))

	case RecordType:
		obj, ok := value.(map[string]any)
		if !ok {
			return nil, typeErr(path, "object", value)
		}
		// Every problem with the record is reported together, so a caller
		// working from JSON learns about all its mistakes at once.
		var issues []Issue
		keys := make([]string, 0, len(obj))
		for key := range obj {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		for _, key := range keys {
			if !hasField(b.Fields, key) {
				issues = append(issues, Issue{Path: child(path, key), Message: fmt.Sprintf("unknown field %q", key)})
			}
		}
		fields := make([]SchemaValue, 0, len(b.Fields))
		for _, f := range b.Fields {
			raw, present := obj[f.Name]
			if !present {
				if d, defaulted := defaults[f.Name]; defaulted {
					if err := p.ref.validate(f.Body, d, child(path, f.Name), 0); err != nil {
						issues = append(issues, Issue{Path: child(path, f.Name), Message: err.Error()})
						continue
					}
					fields = append(fields, cloneValue(d))
					continue
				}
				// An optional field may be left out: it is then None.
				if fb, err := p.ref.At(f.Body).body(); err == nil {
					if _, optional := fb.(OptionType); optional {
						fields = append(fields, OptionValue{})
						continue
					}
				}
				issues = append(issues, Issue{Path: child(path, f.Name), Message: fmt.Sprintf("missing field %q", f.Name)})
				continue
			}
			built, err := p.build(f.Body, raw, child(path, f.Name))
			if err != nil {
				var ve *ValidationError
				if errors.As(err, &ve) {
					issues = append(issues, ve.Issues...)
				} else {
					issues = append(issues, Issue{Path: child(path, f.Name), Message: err.Error()})
				}
				continue
			}
			fields = append(fields, built)
		}
		if len(issues) > 0 {
			return nil, &ValidationError{Issues: issues}
		}
		return RecordValue{Fields: fields}, nil

	case VariantType:
		// A payload-less case is its bare name; one with a payload is a
		// single-key object.
		if name, ok := value.(string); ok {
			for i, c := range b.Cases {
				if c.Name == name {
					if c.Payload != nil {
						return nil, fmt.Errorf("%s: case %q needs a payload", pathOrRoot(path), name)
					}
					return VariantValue{Case: uint32(i)}, nil
				}
			}
			return nil, fmt.Errorf("%s: %q is not a declared case", pathOrRoot(path), name)
		}
		obj, ok := value.(map[string]any)
		if !ok || len(obj) != 1 {
			return nil, typeErr(path, "a case name or a single-key object", value)
		}
		for name, raw := range obj {
			for i, c := range b.Cases {
				if c.Name != name {
					continue
				}
				if c.Payload == nil {
					return nil, fmt.Errorf("%s: case %q carries no payload", pathOrRoot(path), name)
				}
				built, err := p.build(*c.Payload, raw, child(path, name))
				if err != nil {
					return nil, err
				}
				return VariantValue{Case: uint32(i), Payload: &built}, nil
			}
			return nil, fmt.Errorf("%s: %q is not a declared case", pathOrRoot(path), name)
		}
		return nil, typeErr(path, "a case name or a single-key object", value)

	case EnumType:
		name, ok := value.(string)
		if !ok {
			return nil, typeErr(path, "string", value)
		}
		for i, c := range b.Cases {
			if c == name {
				return EnumValue{Case: uint32(i)}, nil
			}
		}
		return nil, fmt.Errorf("%s: %q is not a declared case", pathOrRoot(path), name)

	case FlagsType:
		items, ok := value.([]any)
		if !ok {
			return nil, typeErr(path, "array of flag names", value)
		}
		set := make([]bool, len(b.Flags))
		for _, item := range items {
			name, ok := item.(string)
			if !ok {
				return nil, typeErr(path, "array of flag names", item)
			}
			found := false
			for i, declared := range b.Flags {
				if declared == name {
					set[i], found = true, true
					break
				}
			}
			if !found {
				return nil, fmt.Errorf("%s: %q is not a declared flag", pathOrRoot(path), name)
			}
		}
		return FlagsValue{Set: set}, nil

	case TupleType:
		items, ok := value.([]any)
		if !ok {
			return nil, typeErr(path, "array", value)
		}
		if len(items) != len(b.Elements) {
			return nil, fmt.Errorf("%s: expected %d element(s), found %d",
				pathOrRoot(path), len(b.Elements), len(items))
		}
		out := make([]SchemaValue, 0, len(items))
		for i, elem := range b.Elements {
			built, err := p.build(elem, items[i], child(path, fmt.Sprintf("[%d]", i)))
			if err != nil {
				return nil, err
			}
			out = append(out, built)
		}
		return TupleValue{Elements: out}, nil

	case ListType:
		items, err := p.buildItems(b.Element, value, path)
		if err != nil {
			return nil, err
		}
		return ListValue{Items: items}, nil

	case FixedListType:
		items, err := p.buildItems(b.Element, value, path)
		if err != nil {
			return nil, err
		}
		if uint32(len(items)) != b.Length {
			return nil, fmt.Errorf("%s: expected %d item(s), found %d",
				pathOrRoot(path), b.Length, len(items))
		}
		return FixedListValue{Items: items}, nil

	case MapType:
		pairs, ok := value.([]any)
		if !ok {
			return nil, typeErr(path, "array of [key, value] pairs", value)
		}
		entries := make([]MapEntry, 0, len(pairs))
		for i, raw := range pairs {
			if text, ok := raw.(json.RawMessage); ok {
				raw, err = decodePackJSON(text, true)
				if err != nil {
					return nil, err
				}
			}
			pair, ok := raw.([]any)
			if !ok || len(pair) != 2 {
				return nil, typeErr(child(path, fmt.Sprintf("[%d]", i)), "[key, value] pair", raw)
			}
			k, err := p.build(b.Key, pair[0], child(path, fmt.Sprintf("[%d].key", i)))
			if err != nil {
				return nil, err
			}
			v, err := p.build(b.Value, pair[1], child(path, fmt.Sprintf("[%d].value", i)))
			if err != nil {
				return nil, err
			}
			entries = append(entries, MapEntry{Key: k, Value: v})
		}
		return MapValue{Entries: entries}, nil

	case OptionType:
		if value == nil {
			return OptionValue{}, nil
		}
		inner, err := p.build(b.Inner, value, path)
		if err != nil {
			return nil, err
		}
		return OptionValue{Value: &inner}, nil

	case ResultType:
		obj, ok := value.(map[string]any)
		if !ok || len(obj) != 1 {
			return nil, typeErr(path, `{"ok": ...} or {"err": ...}`, value)
		}
		if raw, present := obj["ok"]; present {
			inner, err := p.buildResultArm(b.Ok, raw, child(path, "ok"))
			if err != nil {
				return nil, err
			}
			return ResultValue{Value: inner}, nil
		}
		if raw, present := obj["err"]; present {
			inner, err := p.buildResultArm(b.Err, raw, child(path, "err"))
			if err != nil {
				return nil, err
			}
			return ResultValue{IsErr: true, Value: inner}, nil
		}
		return nil, typeErr(path, `{"ok": ...} or {"err": ...}`, value)

	case UnionType:
		var selected *UnionBranch
		for _, branch := range b.Branches {
			if matchesJSONDiscriminator(branch.Discriminator, value) {
				if selected != nil {
					return nil, fmt.Errorf("%s: value matches multiple declared union branches", pathOrRoot(path))
				}
				selected = &branch
			}
		}
		if selected == nil {
			return nil, fmt.Errorf("%s: value matches no declared union branch", pathOrRoot(path))
		}
		built, err := p.build(selected.Body, value, child(path, selected.Tag))
		if err != nil {
			return nil, err
		}
		return UnionValue{Tag: selected.Tag, Body: built}, nil

	case SecretType, QuotaTokenType, PermissionCardType:
		return nil, fmt.Errorf("%s: host-managed capabilities cannot be built from JSON", pathOrRoot(path))
	case StreamType, FutureType:
		return nil, fmt.Errorf("%s: streams and futures cannot be built from JSON", pathOrRoot(path))
	}
	return nil, fmt.Errorf("%s: unsupported schema type %T", pathOrRoot(path), body)
}

func matchesJSONDiscriminator(rule DiscriminatorRule, value any) bool {
	if raw, ok := value.(json.RawMessage); ok {
		var err error
		value, err = decodePackJSON(raw, true)
		if err != nil {
			return false
		}
	}
	text, hasText := value.(string)
	switch d := rule.(type) {
	case PrefixRule:
		return hasText && strings.HasPrefix(text, d.Value)
	case SuffixRule:
		return hasText && strings.HasSuffix(text, d.Value)
	case ContainsRule:
		return hasText && strings.Contains(text, d.Value)
	case RegexRule:
		re, err := regexp.Compile(d.Pattern)
		return hasText && err == nil && re.MatchString(text)
	case FieldEqualsRule:
		obj, ok := value.(map[string]any)
		if !ok {
			return false
		}
		field, present := obj[d.FieldName]
		if d.Literal == nil {
			return present
		}
		if raw, ok := field.(json.RawMessage); ok {
			var err error
			field, err = decodePackJSON(raw, false)
			if err != nil {
				return false
			}
		}
		text, ok := field.(string)
		return ok && text == *d.Literal
	case FieldAbsentRule:
		obj, ok := value.(map[string]any)
		_, present := obj[d.FieldName]
		return ok && !present
	}
	return false
}

func (p *packer) buildItems(elem SchemaType, value any, path string) ([]SchemaValue, error) {
	items, ok := value.([]any)
	if !ok {
		return nil, typeErr(path, "array", value)
	}
	out := make([]SchemaValue, 0, len(items))
	for i, item := range items {
		built, err := p.build(elem, item, child(path, fmt.Sprintf("[%d]", i)))
		if err != nil {
			return nil, err
		}
		out = append(out, built)
	}
	return out, nil
}

func (p *packer) buildResultArm(declared *SchemaType, value any, path string) (*SchemaValue, error) {
	if declared == nil {
		if raw, ok := value.(json.RawMessage); ok && bytes.Equal(bytes.TrimSpace(raw), []byte("null")) {
			value = nil
		}
		if value != nil {
			return nil, fmt.Errorf("%s: arm declares no payload", pathOrRoot(path))
		}
		return nil, nil
	}
	built, err := p.build(*declared, value, path)
	if err != nil {
		return nil, err
	}
	return &built, nil
}

// onlyKeys rejects keys a fixed-shape object does not define.
func onlyKeys(obj map[string]any, path string, keys ...string) error {
	for key := range obj {
		if !slices.Contains(keys, key) {
			return fmt.Errorf("%s: unknown field %q", pathOrRoot(path), key)
		}
	}
	return nil
}

var mimeTypeRE = regexp.MustCompile(mimeTypePattern)

func hasField(fields []NamedField, name string) bool {
	for _, f := range fields {
		if f.Name == name {
			return true
		}
	}
	return false
}

func jsonInt(value any, path string, min, max int64) (int64, error) {
	switch v := value.(type) {
	case json.Number:
		// JSON reads -0 as a float, so it is not an integer.
		n, err := v.Int64()
		if err != nil || v.String() == "-0" {
			return 0, fmt.Errorf("%s: %q is not an integer", pathOrRoot(path), v.String())
		}
		return boundsCheck(n, min, max, path)
	case float64:
		if v != math.Trunc(v) || (v == 0 && math.Signbit(v)) {
			return 0, fmt.Errorf("%s: %v is not an integer", pathOrRoot(path), v)
		}
		// Converting a float beyond the int64 range is implementation-defined,
		// so the range is checked on the float first.
		if v < -0x1p63 || v >= 0x1p63 {
			return 0, fmt.Errorf("%s: %v is outside the range [%d, %d]", pathOrRoot(path), v, min, max)
		}
		return boundsCheck(int64(v), min, max, path)
	case int64:
		return boundsCheck(v, min, max, path)
	case int:
		return boundsCheck(int64(v), min, max, path)
	case int32:
		return boundsCheck(int64(v), min, max, path)
	// UnpackJSON renders an unsigned integer as uint64, which PackJSON takes
	// back.
	case uint64:
		if v > math.MaxInt64 {
			return 0, fmt.Errorf("%s: %d is outside the range [%d, %d]", pathOrRoot(path), v, min, max)
		}
		return boundsCheck(int64(v), min, max, path)
	default:
		return 0, typeErr(path, "integer", value)
	}
}

func boundsCheck(n, min, max int64, path string) (int64, error) {
	if n < min || n > max {
		return 0, fmt.Errorf("%s: %d is outside the range [%d, %d]", pathOrRoot(path), n, min, max)
	}
	return n, nil
}

func jsonUint(value any, path string, max uint64) (uint64, error) {
	n, err := jsonInt(value, path, 0, math.MaxInt64)
	if err != nil {
		return 0, err
	}
	if uint64(n) > max {
		return 0, fmt.Errorf("%s: %d is outside the range [0, %d]", pathOrRoot(path), n, max)
	}
	return uint64(n), nil
}

func jsonFloat(value any, path string) (float64, error) {
	switch v := value.(type) {
	case json.Number:
		f, err := v.Float64()
		if err != nil {
			return 0, fmt.Errorf("%s: %q is not a number", pathOrRoot(path), v.String())
		}
		return f, nil
	case float64:
		return v, nil
	case int64:
		return float64(v), nil
	case int:
		return float64(v), nil
	default:
		return 0, typeErr(path, "number", value)
	}
}

func typeErr(path, want string, got any) error {
	return fmt.Errorf("%s: expected %s, found %s", pathOrRoot(path), want, jsonKindName(got))
}

func jsonKindName(v any) string {
	switch t := v.(type) {
	case nil:
		return "null"
	case bool:
		return "boolean"
	case string:
		return "string"
	case json.Number:
		return "number " + t.String()
	case float64, int64, int:
		return "number"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	default:
		return fmt.Sprintf("%T", v)
	}
}
