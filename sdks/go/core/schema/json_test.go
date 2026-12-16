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
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"
)

// roundTrip packs canonical JSON and renders it back, which is the property
// every case below turns on.
func roundTrip(t *testing.T, root SchemaType, in string) string {
	t.Helper()
	r := NewRef(SchemaGraph{Root: root})
	v, err := r.PackJSONBytes([]byte(in))
	if err != nil {
		t.Fatalf("PackJSONBytes(%s): %v", in, err)
	}
	out, err := r.UnpackJSONBytes(v)
	if err != nil {
		t.Fatalf("UnpackJSONBytes: %v", err)
	}
	return string(out)
}

func TestNativeJSONDepth(t *testing.T) {
	r := NewRef(SchemaGraph{Root: typ(JsonType{})})
	for _, depth := range []int{126, 127, 128, 200} {
		for _, empty := range []bool{false, true} {
			text := `"quoted \\\" [{}] \\ brackets"`
			start := 0
			if empty {
				text, start = "[]", 1
			}
			for i := start; i < depth; i++ {
				if i%2 == 0 {
					text = "[" + text + "]"
				} else {
					text = `{"child":` + text + "}"
				}
			}
			raw := JsonValue{Value: text}
			_, packErr := r.PackJSONBytes([]byte(text))
			_, renderErr := r.UnpackJSONBytes(raw)
			for _, err := range []error{packErr, renderErr, r.Validate(raw)} {
				if depth <= 127 && err != nil {
					t.Fatalf("depth %d rejected: %v", depth, err)
				}
				if depth > 127 && (err == nil || !strings.Contains(err.Error(), "maximum depth of 127")) {
					t.Fatalf("depth %d: expected depth error, got %v", depth, err)
				}
			}
			wire, err := MarshalWireValue(raw)
			if err != nil {
				t.Fatal(err)
			}
			got, err := UnmarshalWireValue(wire)
			if err != nil || !reflect.DeepEqual(got, raw) {
				t.Fatalf("raw text changed: %v", err)
			}
		}
	}
	jsonType := typ(JsonType{})
	recordType := typ(RecordType{Fields: []NamedField{{Name: "payload", Body: jsonType}}})
	for _, depth := range []int{127, 128} {
		leaf := `{"x":` + strings.Repeat("[", depth-1) + "0" + strings.Repeat("]", depth-1) + `,"x":0}`
		for _, c := range []struct {
			name string
			root SchemaType
			text string
		}{
			{"root", jsonType, leaf},
			{"record", recordType, `{"payload":` + leaf + `}`},
			{"list", typ(ListType{Element: jsonType}), `[` + leaf + `]`},
			{"option", typ(OptionType{Inner: jsonType}), leaf},
			{"result", typ(ResultType{Ok: &jsonType}), `{"ok":` + leaf + `}`},
			{"map", typ(MapType{Key: typ(StringType{}), Value: jsonType}), `[["key",` + leaf + `]]`},
			{"union", typ(UnionType{Branches: []UnionBranch{{Tag: "json", Body: recordType, Discriminator: FieldAbsentRule{FieldName: "kind"}}}}), `{"payload":` + leaf + `}`},
		} {
			got, err := NewRef(SchemaGraph{Root: c.root}).PackJSONBytes([]byte(c.text))
			if depth == 127 {
				if err != nil {
					t.Fatalf("%s: valid leaf rejected with its schema envelope: %v", c.name, err)
				}
				if err := NewRef(SchemaGraph{Root: c.root}).Validate(got); err != nil {
					t.Fatalf("%s: invalid packed value: %v", c.name, err)
				}
			} else if err == nil {
				t.Fatalf("%s: duplicate member concealed an over-depth leaf", c.name)
			}
		}
	}
}

func TestNativeJSONProjection(t *testing.T) {
	root := typ(JsonType{})
	for _, in := range []string{`{"b":[1,null,{"x":"y"}],"a":1.5}`, `[null,false]`, `"text"`, `3.5`, `true`, `null`, `18446744073709551615`, `"\ud83d\ude00"`, `{"\ud83d\ude00":"\\ud800"}`} {
		out := roundTrip(t, root, in)
		var want, got any
		if err := json.Unmarshal([]byte(in), &want); err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal([]byte(out), &got); err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(want, got) {
			t.Fatalf("%s projected as %s", in, out)
		}
		if in == `18446744073709551615` && out != in {
			t.Fatalf("integer text changed: %s", out)
		}
	}
	r := NewRef(SchemaGraph{Root: root})
	for _, text := range []string{"", "{", "null trailing", "1e400", `"\ud800"`, `{"key":"\udfff"}`, `{"\ud800":true}`} {
		v := JsonValue{Value: text}
		if _, err := r.PackJSONBytes([]byte(text)); err == nil {
			t.Errorf("packed %q", text)
		}
		if err := r.Validate(v); err == nil {
			t.Errorf("accepted %q", text)
		}
		if _, err := r.UnpackJSONBytes(v); err == nil {
			t.Errorf("rendered %q", text)
		}
		wire, err := MarshalWireValue(v)
		if err != nil {
			t.Fatal(err)
		}
		got, err := UnmarshalWireValue(wire)
		if err != nil || got != v {
			t.Fatalf("transport lost raw text: %v, %v", got, err)
		}
	}
	if err := r.Validate(StringValue{Value: `{}`}); err == nil {
		t.Fatal("accepted old string node")
	}
	record := typ(RecordType{Fields: []NamedField{{Name: "payload", Body: root}}})
	if got := roundTrip(t, record, `{"payload":{"x":[false,null]}}`); got != `{"payload":{"x":[false,null]}}` {
		t.Fatal(got)
	}
	optional := NewRef(SchemaGraph{Root: typ(OptionType{Inner: root})})
	if got, err := optional.PackJSONBytes([]byte("null")); err != nil || !reflect.DeepEqual(got, OptionValue{}) {
		t.Fatalf("optional null: %v, %v", got, err)
	}
	projected, err := optional.ToJSONSchemaBytes(false)
	if err != nil || !strings.Contains(string(projected), `"anyOf"`) {
		t.Fatalf("optional schema: %s, %v", projected, err)
	}
}

func mustReject(t *testing.T, root SchemaType, in, wantMsg string) {
	t.Helper()
	_, err := NewRef(SchemaGraph{Root: root}).PackJSONBytes([]byte(in))
	if err == nil {
		t.Fatalf("packing %s succeeded, want a failure mentioning %q", in, wantMsg)
	}
	if !strings.Contains(err.Error(), wantMsg) {
		t.Errorf("packing %s failed with %q, want it to mention %q", in, err, wantMsg)
	}
}

// TestWideIntegersAreCanonicalStrings: s64 and u64 do not fit a JSON number,
// so they travel as canonical base-10 strings, never as numbers capped at
// 2^53-1.
func TestWideIntegersAreCanonicalStrings(t *testing.T) {
	if got := roundTrip(t, typ(S64Type{}), `"-9223372036854775808"`); got != `"-9223372036854775808"` {
		t.Errorf("s64 round-tripped to %s", got)
	}
	if got := roundTrip(t, typ(U64Type{}), `"18446744073709551615"`); got != `"18446744073709551615"` {
		t.Errorf("u64 round-tripped to %s", got)
	}
	// Values far beyond the double-safe range survive exactly.
	if got := roundTrip(t, typ(S64Type{}), `"9007199254740993"`); got != `"9007199254740993"` {
		t.Errorf("a value past 2^53 round-tripped to %s", got)
	}
}

// TestWideIntegerAsNumberIsRejected — a wide integer as a JSON number loses
// precision past 2^53, so it is not accepted.
func TestWideIntegerAsNumberIsRejected(t *testing.T) {
	mustReject(t, typ(S64Type{}), `42`, "canonical integer string")
	mustReject(t, typ(U64Type{}), `42`, "canonical integer string")
}

// TestNonCanonicalIntegerStringsAreRejected — one value must have one
// spelling, because receivers compare these as strings.
func TestNonCanonicalIntegerStringsAreRejected(t *testing.T) {
	for _, bad := range []string{`"007"`, `"+7"`, `"-0"`, `" 7"`, `"7 "`, `"0x7"`, `""`} {
		mustReject(t, typ(S64Type{}), bad, "canonical base-10 integer string")
	}
}

// TestNarrowIntegersAreNumbers — the other half of the rule: through 32 bits
// they are JSON numbers, not strings.
func TestNarrowIntegersAreNumbers(t *testing.T) {
	for _, tc := range []struct {
		root SchemaType
		in   string
	}{
		{typ(S8Type{}), `-128`},
		{typ(S16Type{}), `32767`},
		{typ(S32Type{}), `-2147483648`},
		{typ(U8Type{}), `255`},
		{typ(U32Type{}), `4294967295`},
	} {
		if got := roundTrip(t, tc.root, tc.in); got != tc.in {
			t.Errorf("%s round-tripped to %s", tc.in, got)
		}
	}
	mustReject(t, typ(S8Type{}), `128`, "outside the range")
	mustReject(t, typ(S32Type{}), `"5"`, "expected integer")
}

// TestPackJSONUnrestrictedLeavesRestrictionsToValidate: a command-line reader
// decodes every argument, at any depth, before it validates the input.
func TestPackJSONUnrestrictedLeavesRestrictionsToValidate(t *testing.T) {
	max := NumericBound{Kind: BoundUnsigned, Unsigned: 10}
	r := NewRef(SchemaGraph{Root: typ(ListType{Element: typ(U8Type{Restrictions: &NumericRestrictions{Max: &max}})})})
	in := []any{json.Number("5"), json.Number("50")}
	if _, err := r.PackJSON(in); err == nil {
		t.Errorf("PackJSON accepted a list element above its maximum")
	}
	v, err := r.PackJSONUnrestricted(in)
	if err != nil {
		t.Fatalf("PackJSONUnrestricted: %v", err)
	}
	if err := r.Validate(v); err == nil || !strings.Contains(err.Error(), "above maximum 10") {
		t.Errorf("Validate of the unrestricted value: %v", err)
	}
	sized := UnionBranch{Tag: "sized", Discriminator: FieldAbsentRule{FieldName: "kind"},
		Body: typ(RecordType{Fields: []NamedField{{Name: "n", Body: typ(U8Type{Restrictions: &NumericRestrictions{Max: &max}})}}})}
	union := NewRef(SchemaGraph{Root: typ(UnionType{Branches: []UnionBranch{sized}})})
	if _, err := union.PackJSON(map[string]any{"n": json.Number("50")}); err == nil {
		t.Errorf("PackJSON accepted a union branch field above its maximum")
	}
	u, err := union.PackJSONUnrestricted(map[string]any{"n": json.Number("50")})
	if err != nil {
		t.Fatalf("PackJSONUnrestricted of a union: %v", err)
	}
	if err := union.Validate(u); err == nil || !strings.Contains(err.Error(), "above maximum 10") {
		t.Errorf("Validate of the unrestricted union value: %v", err)
	}
	for _, root := range []SchemaType{typ(PathType{}), typ(UrlType{})} {
		if _, err := NewRef(SchemaGraph{Root: root}).PackJSONUnrestricted(""); err == nil {
			t.Errorf("PackJSONUnrestricted accepted an empty %T", root.Body)
		}
	}
}

// TestDurationIsAnObjectOfNanoseconds — not an ISO-8601 string.
func TestDurationIsAnObjectOfNanoseconds(t *testing.T) {
	in := `{"nanoseconds":"-1500000000"}`
	if got := roundTrip(t, typ(DurationType{}), in); got != in {
		t.Errorf("duration round-tripped to %s", got)
	}
	mustReject(t, typ(DurationType{}), `"PT1.5S"`, "nanoseconds")
	mustReject(t, typ(DurationType{}), `{"nanoseconds":1500000000}`, "canonical integer string")
}

func TestQuantityCarriesMantissaScaleAndUnit(t *testing.T) {
	in := `{"mantissa":"12345","scale":3,"unit":"kg"}`
	if got := roundTrip(t, typ(QuantityType{Spec: QuantitySpec{BaseUnit: "kg"}}), in); got != in {
		t.Errorf("quantity round-tripped to %s", got)
	}
	mustReject(t, typ(QuantityType{Spec: QuantitySpec{BaseUnit: "kg"}}),
		`{"mantissa":12345,"scale":3,"unit":"kg"}`, "canonical integer string")
}

func TestBinaryIsBase64URLWithoutPadding(t *testing.T) {
	// 0xFB 0xFF encodes to "-_8" in base64url; the standard alphabet would use
	// "+/" and padding, so this also pins the alphabet.
	in := `{"bytes":"-_8"}`
	if got := roundTrip(t, typ(BinaryType{}), in); got != in {
		t.Errorf("binary round-tripped to %s", got)
	}
	mustReject(t, typ(BinaryType{}), `{"bytes":"+/8="}`, "base64url")
}

func TestOptionAbsentIsNull(t *testing.T) {
	root := typ(OptionType{Inner: typ(StringType{})})
	if got := roundTrip(t, root, `null`); got != `null` {
		t.Errorf("an absent option round-tripped to %s", got)
	}
	if got := roundTrip(t, root, `"here"`); got != `"here"` {
		t.Errorf("a present option round-tripped to %s", got)
	}
}

func TestResultArms(t *testing.T) {
	root := typ(ResultType{
		Ok:  &SchemaType{Body: S32Type{}},
		Err: &SchemaType{Body: StringType{}},
	})
	for _, in := range []string{`{"ok":7}`, `{"err":"nope"}`} {
		if got := roundTrip(t, root, in); got != in {
			t.Errorf("%s round-tripped to %s", in, got)
		}
	}
	// An arm that declares no payload carries null.
	bare := typ(ResultType{Err: &SchemaType{Body: StringType{}}})
	if got := roundTrip(t, bare, `{"ok":null}`); got != `{"ok":null}` {
		t.Errorf("a payload-less ok arm round-tripped to %s", got)
	}
	mustReject(t, bare, `{"ok":5}`, "arm declares no payload")
}

// TestUnpackRejectsPayloadPresenceMismatch — a value built by hand can carry a
// payload its arm or case does not declare, or lack one it does; rendering
// fails instead of dropping or inventing the payload.
func TestUnpackRejectsPayloadPresenceMismatch(t *testing.T) {
	var five SchemaValue = S32Value{Value: 5}
	result := typ(ResultType{Ok: &SchemaType{Body: S32Type{}}})
	variant := typ(VariantType{Cases: []VariantCase{
		{Name: "none"},
		{Name: "some", Payload: &SchemaType{Body: S32Type{}}},
	}})
	for _, tc := range []struct {
		root    SchemaType
		value   SchemaValue
		wantMsg string
	}{
		{result, ResultValue{}, `arm "ok" declares a payload but carries none`},
		{result, ResultValue{IsErr: true, Value: &five}, `arm "err" carries a payload but declares none`},
		{variant, VariantValue{Case: 1}, `case "some" declares a payload but carries none`},
		{variant, VariantValue{Case: 0, Payload: &five}, `case "none" carries a payload but declares none`},
	} {
		_, err := NewRef(SchemaGraph{Root: tc.root}).UnpackJSON(tc.value)
		if err == nil || !strings.Contains(err.Error(), tc.wantMsg) {
			t.Errorf("UnpackJSON(%#v) = %v, want an error mentioning %q", tc.value, err, tc.wantMsg)
		}
	}
}

// TestVariantPayloadShape — a case with no payload is its bare name; one with
// a payload is a single-key object.
func TestVariantPayloadShape(t *testing.T) {
	root := typ(VariantType{Cases: []VariantCase{
		{Name: "none"},
		{Name: "some", Payload: &SchemaType{Body: S32Type{}}},
	}})
	if got := roundTrip(t, root, `"none"`); got != `"none"` {
		t.Errorf("a payload-less case round-tripped to %s", got)
	}
	if got := roundTrip(t, root, `{"some":5}`); got != `{"some":5}` {
		t.Errorf("a payload case round-tripped to %s", got)
	}
	mustReject(t, root, `{"none":5}`, "carries no payload")
	mustReject(t, root, `"some"`, "needs a payload")
	mustReject(t, root, `"absent"`, "not a declared case")
}

// TestFlagsAreTheSelectedNames — the wire form is the set of names that are
// on, not a record of booleans.
func TestFlagsAreTheSelectedNames(t *testing.T) {
	root := typ(FlagsType{Flags: []string{"read", "write", "admin"}})
	if got := roundTrip(t, root, `["read","admin"]`); got != `["read","admin"]` {
		t.Errorf("flags round-tripped to %s", got)
	}
	if got := roundTrip(t, root, `[]`); got != `[]` {
		t.Errorf("an empty flag set round-tripped to %s", got)
	}
	mustReject(t, root, `["nope"]`, "not a declared flag")
}

// TestMapIsAnArrayOfPairs — keys need not be strings, so a map cannot be a
// JSON object.
func TestMapIsAnArrayOfPairs(t *testing.T) {
	root := typ(MapType{Key: typ(S32Type{}), Value: typ(StringType{})})
	in := `[[1,"one"],[2,"two"]]`
	if got := roundTrip(t, root, in); got != in {
		t.Errorf("map round-tripped to %s", got)
	}
	mustReject(t, root, `{"1":"one"}`, "array of [key, value] pairs")
}

func TestRecordRejectsUnknownAndMissingFields(t *testing.T) {
	root := typ(RecordType{Fields: []NamedField{
		{Name: "name", Body: typ(StringType{})},
		{Name: "count", Body: typ(S32Type{})},
	}})
	if got := roundTrip(t, root, `{"count":2,"name":"a"}`); got != `{"count":2,"name":"a"}` {
		t.Errorf("record round-tripped to %s", got)
	}
	mustReject(t, root, `{"name":"a"}`, `missing field "count"`)
	mustReject(t, root, `{"name":"a","count":2,"extra":true}`, `unknown field "extra"`)
}

func fieldDefaultsRef() Ref {
	root := typ(RecordType{Fields: []NamedField{
		{Name: "name", Body: typ(StringType{})},
		{Name: "retries", Body: typ(U32Type{})},
		{Name: "nickname", Body: typ(OptionType{Inner: typ(StringType{})})},
		{Name: "label", Body: typ(OptionType{Inner: typ(StringType{})})},
		{Name: "inner", Body: typ(RecordType{Fields: []NamedField{{Name: "retries", Body: typ(U32Type{})}}})},
	}})
	x := SchemaValue(StringValue{Value: "x"})
	return NewRef(SchemaGraph{Root: root}).WithFieldDefaults(map[string]SchemaValue{
		"retries": U32Value{Value: 3},
		"label":   OptionValue{Value: &x},
	})
}

// TestFieldDefaultsFillOmittedRootFields — a root field with a default may be
// left out of canonical JSON and packs as that default, while an option field
// without one is still none and an explicit value, null included, wins.
func TestFieldDefaultsFillOmittedRootFields(t *testing.T) {
	r := fieldDefaultsRef()
	got, err := r.PackJSONBytes([]byte(`{"name":"a","inner":{"retries":1}}`))
	if err != nil {
		t.Fatalf("PackJSONBytes: %v", err)
	}
	x := SchemaValue(StringValue{Value: "x"})
	want := RecordValue{Fields: []SchemaValue{
		StringValue{Value: "a"}, U32Value{Value: 3}, OptionValue{}, OptionValue{Value: &x},
		RecordValue{Fields: []SchemaValue{U32Value{Value: 1}}},
	}}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("packed %#v, want %#v", got, want)
	}
	if err := r.Validate(got); err != nil {
		t.Errorf("the filled record does not validate: %v", err)
	}

	got, err = r.PackJSONBytes([]byte(`{"name":"a","retries":5,"label":null,"inner":{"retries":1}}`))
	if err != nil {
		t.Fatalf("PackJSONBytes: %v", err)
	}
	fields := got.(RecordValue).Fields
	if fields[1] != (U32Value{Value: 5}) || !reflect.DeepEqual(fields[3], OptionValue{}) {
		t.Errorf("explicit values packed as %#v", fields)
	}
}

// TestFieldDefaultsApplyOnlyToTheRootRecord — a nested field that shares a
// defaulted root field's name, an unknown field and a missing required field
// are reported as before, each at its own path.
func TestFieldDefaultsApplyOnlyToTheRootRecord(t *testing.T) {
	r := fieldDefaultsRef()
	_, err := r.PackJSONBytes([]byte(`{"inner":{},"extra":1}`))
	var ve *ValidationError
	if !errors.As(err, &ve) {
		t.Fatalf("got %v, want a validation error", err)
	}
	var paths []string
	for _, i := range ve.Issues {
		paths = append(paths, i.Path+": "+i.Message)
	}
	want := []string{`extra: unknown field "extra"`, `name: missing field "name"`, `inner.retries: missing field "retries"`}
	if !reflect.DeepEqual(paths, want) {
		t.Errorf("issues %q, want %q", paths, want)
	}
	if _, err := r.At(r.Type()).PackJSONBytes([]byte(`{"name":"a","inner":{"retries":1}}`)); err == nil ||
		!strings.Contains(err.Error(), `missing field "retries"`) {
		t.Errorf("At kept the field defaults: %v", err)
	}
}

// TestFieldDefaultsDoNotShareStorage — mutating a packed default, or the value
// handed to WithFieldDefaults, does not change what a later pack produces.
func TestFieldDefaultsDoNotShareStorage(t *testing.T) {
	root := typ(RecordType{Fields: []NamedField{
		{Name: "tags", Body: typ(ListType{Element: typ(StringType{})})},
		{Name: "payload", Body: typ(BinaryType{})},
		{Name: "label", Body: typ(OptionType{Inner: typ(StringType{})})},
	}})
	label := SchemaValue(StringValue{Value: "x"})
	tags := ListValue{Items: []SchemaValue{StringValue{Value: "a"}}}
	payload := BinaryValue{Bytes: []byte{1, 2}}
	r := NewRef(SchemaGraph{Root: root}).WithFieldDefaults(map[string]SchemaValue{
		"tags": tags, "payload": payload, "label": OptionValue{Value: &label},
	})
	x := SchemaValue(StringValue{Value: "x"})
	want := RecordValue{Fields: []SchemaValue{
		ListValue{Items: []SchemaValue{StringValue{Value: "a"}}},
		BinaryValue{Bytes: []byte{1, 2}},
		OptionValue{Value: &x},
	}}

	tags.Items[0] = StringValue{Value: "changed"}
	payload.Bytes[0] = 9
	label = StringValue{Value: "changed"}
	first, err := r.PackJSON(map[string]any{})
	if err != nil {
		t.Fatalf("PackJSON: %v", err)
	}
	if !reflect.DeepEqual(first, want) {
		t.Fatalf("mutating the declared defaults changed the pack: %#v", first)
	}

	fields := first.(RecordValue).Fields
	fields[0].(ListValue).Items[0] = StringValue{Value: "mutated"}
	fields[1].(BinaryValue).Bytes[0] = 9
	*fields[2].(OptionValue).Value = StringValue{Value: "mutated"}
	second, err := r.PackJSON(map[string]any{})
	if err != nil {
		t.Fatalf("PackJSON: %v", err)
	}
	if !reflect.DeepEqual(second, want) {
		t.Errorf("mutating a packed value changed the next pack: %#v", second)
	}
}

// TestFieldDefaultIsCheckedAgainstItsField — a default that does not fit its
// field is a problem at that field, not a value sent on.
func TestFieldDefaultIsCheckedAgainstItsField(t *testing.T) {
	root := typ(RecordType{Fields: []NamedField{{Name: "retries", Body: typ(U32Type{})}}})
	r := NewRef(SchemaGraph{Root: root}).WithFieldDefaults(map[string]SchemaValue{"retries": StringValue{Value: "3"}})
	_, err := r.PackJSON(map[string]any{})
	var ve *ValidationError
	if !errors.As(err, &ve) || len(ve.Issues) != 1 || ve.Issues[0].Path != "retries" {
		t.Errorf("got %v, want one issue at retries", err)
	}
}

// The tag is not in canonical JSON. Two branches with the same payload type
// must still select by discriminator, rather than picking the first body.
func TestUnionRetainsSelectedTag(t *testing.T) {
	root := typ(UnionType{Branches: []UnionBranch{
		{Tag: "selected", Body: typ(StringType{}), Discriminator: PrefixRule{Value: "selected:"}},
		{Tag: "other", Body: typ(StringType{}), Discriminator: PrefixRule{Value: "other:"}},
	}})
	r := NewRef(SchemaGraph{Root: root})
	for _, tag := range []string{"selected", "other"} {
		raw := `"` + tag + `:value"`
		got, err := r.PackJSONBytes([]byte(raw))
		if err != nil {
			t.Fatal(err)
		}
		if got.(UnionValue).Tag != tag {
			t.Fatalf("%s selected branch %q, want %q", raw, got.(UnionValue).Tag, tag)
		}
		if err := r.Validate(got); err != nil {
			t.Fatal(err)
		}
	}
	mustReject(t, root, `"neither:value"`, "matches no declared union branch")
}

// Union selection follows its discriminator, even when another body fits.
func TestUnionSelectsByDiscriminator(t *testing.T) {
	root := typ(UnionType{Branches: []UnionBranch{
		{Tag: "count", Body: typ(StringType{}), Discriminator: RegexRule{Pattern: `^\d+$`}},
		{Tag: "label", Body: typ(StringType{}), Discriminator: PrefixRule{Value: "label:"}},
	}})
	if got := roundTrip(t, root, `"7"`); got != `"7"` {
		t.Errorf("a count union value round-tripped to %s", got)
	}
	if got := roundTrip(t, root, `"label:seven"`); got != `"label:seven"` {
		t.Errorf("a string union value round-tripped to %s", got)
	}
	mustReject(t, root, `7`, "matches no declared union branch")
	mustReject(t, root, `"seven"`, "matches no declared union branch")
	mustReject(t, root, `true`, "matches no declared union branch")
	kind := "mail"
	root = typ(UnionType{Branches: []UnionBranch{
		{Tag: "mail", Body: typ(RecordType{Fields: []NamedField{
			{Name: "kind", Body: typ(StringType{})},
			{Name: "address", Body: typ(StringType{})},
		}}), Discriminator: FieldEqualsRule{FieldName: "kind", Literal: &kind}},
	}})
	if got := roundTrip(t, root, `{"kind":"mail","address":"ops"}`); got != `{"address":"ops","kind":"mail"}` {
		t.Errorf("an object union value round-tripped to %s", got)
	}
	mustReject(t, root, `{"kind":"queue","address":"ops"}`, "matches no declared union branch")
}

func TestUnionUsesRawJSONDiscriminators(t *testing.T) {
	for _, body := range []SchemaType{typ(UrlType{}), typ(PathType{})} {
		root := typ(UnionType{Branches: []UnionBranch{
			{Tag: "other", Body: body, Discriminator: PrefixRule{Value: "other:"}},
			{Tag: "selected", Body: body, Discriminator: PrefixRule{Value: "selected:"}},
		}})
		r := NewRef(SchemaGraph{Root: root})
		got, err := r.PackJSONBytes([]byte(`"selected:value"`))
		if err != nil {
			t.Fatalf("%T: %v", body.Body, err)
		}
		if got.(UnionValue).Tag != "selected" {
			t.Fatalf("%T selected %q", body.Body, got.(UnionValue).Tag)
		}
		if err := r.Validate(got); err != nil {
			t.Fatal(err)
		}
	}
	root := typ(UnionType{Branches: []UnionBranch{
		{Tag: "absent", Body: typ(RecordType{}), Discriminator: FieldAbsentRule{FieldName: "kind"}},
		{Tag: "present", Body: typ(RecordType{Fields: []NamedField{
			{Name: "kind", Body: typ(OptionType{Inner: typ(StringType{})})},
		}}), Discriminator: FieldEqualsRule{FieldName: "kind"}},
	}})
	r := NewRef(SchemaGraph{Root: root})
	got, err := r.PackJSONBytes([]byte(`{"kind":null}`))
	if err != nil {
		t.Fatal(err)
	}
	if got.(UnionValue).Tag != "present" {
		t.Fatalf("explicit null selected %q", got.(UnionValue).Tag)
	}
	if err := r.Validate(got); err != nil {
		t.Fatal(err)
	}
	ambiguous := typ(UnionType{Branches: []UnionBranch{
		{Tag: "first", Body: typ(StringType{}), Discriminator: PrefixRule{Value: "a"}},
		{Tag: "second", Body: typ(StringType{}), Discriminator: SuffixRule{Value: "z"}},
	}})
	mustReject(t, ambiguous, `"abz"`, "matches multiple declared union branches")
}

func TestDatetimeIsRFC3339(t *testing.T) {
	in := `"2026-09-23T12:34:56.789Z"`
	if got := roundTrip(t, typ(DatetimeType{}), in); got != in {
		t.Errorf("datetime round-tripped to %s", got)
	}
	mustReject(t, typ(DatetimeType{}), `"yesterday"`, "RFC 3339")
}

func TestCharIsOneCodePoint(t *testing.T) {
	if got := roundTrip(t, typ(CharType{}), `"é"`); got != `"é"` {
		t.Errorf("char round-tripped to %s", got)
	}
	mustReject(t, typ(CharType{}), `"ab"`, "exactly one character")
}

// TestHostManagedValuesHaveNoJSON — a caller never sees the material behind a
// capability, so there is nothing to render or build.
func TestHostManagedValuesHaveNoJSON(t *testing.T) {
	for _, root := range []SchemaType{
		typ(SecretType{Inner: typ(StringType{})}),
		typ(QuotaTokenType{}),
		typ(PermissionCardType{}),
	} {
		mustReject(t, root, `"anything"`, "host-managed capabilities")
	}
	mustReject(t, typ(StreamType{Item: &SchemaType{Body: StringType{}}}), `[]`,
		"streams and futures")
}

// TestNestedCompositesRoundTrip — the shapes compose, and a path in an error
// names where the problem is.
func TestNestedCompositesRoundTrip(t *testing.T) {
	root := typ(RecordType{Fields: []NamedField{
		{Name: "id", Body: typ(S64Type{})},
		{Name: "tags", Body: typ(ListType{Element: typ(StringType{})})},
		{Name: "size", Body: typ(OptionType{Inner: typ(QuantityType{Spec: QuantitySpec{BaseUnit: "B"}})})},
	}})
	in := `{"id":"1","size":{"mantissa":"5","scale":0,"unit":"B"},"tags":["a","b"]}`
	if got := roundTrip(t, root, in); got != in {
		t.Errorf("round-tripped to %s", got)
	}
	mustReject(t, root, `{"id":"1","tags":["a",2],"size":null}`, "tags[1]")
}

// TestPackedValuesAreOrdinaryGoValues — a caller can inspect what came back
// without reaching for reflection.
func TestPackedValuesAreOrdinaryGoValues(t *testing.T) {
	r := NewRef(SchemaGraph{Root: typ(RecordType{Fields: []NamedField{
		{Name: "n", Body: typ(S32Type{})},
	}})})
	v, err := r.PackJSONBytes([]byte(`{"n":3}`))
	if err != nil {
		t.Fatalf("PackJSONBytes: %v", err)
	}
	rec, ok := v.(RecordValue)
	if !ok {
		t.Fatalf("packed to %T, want RecordValue", v)
	}
	n, ok := rec.Fields[0].(S32Value)
	if !ok || n.Value != 3 {
		t.Errorf("field is %#v", rec.Fields[0])
	}
}

var _ = json.Marshal

func TestUUIDIsAHyphenatedString(t *testing.T) {
	in := `"dd00721b-3329-4621-a01d-c71f02cd78c6"`
	if got := roundTrip(t, typ(UUIDType{}), in); got != in {
		t.Errorf("round trip gave %s", got)
	}
	if got := roundTrip(t, typ(UUIDType{}), `"DD00721B-3329-4621-A01D-C71F02CD78C6"`); got != in {
		t.Errorf("an upper-case UUID round-tripped to %s", got)
	}
	mustReject(t, typ(UUIDType{}), `"dd00721b33294621a01dc71f02cd78c6"`, "hyphenated UUID")
	mustReject(t, typ(UUIDType{}), `42`, "hyphenated UUID string")
}

// A float beyond the int64 range must not convert into a value that passes the
// range check, an f32 that overflows is not infinity, and nothing may follow
// the value.
func TestNumbersOutOfRangeAndTrailingDataAreRejected(t *testing.T) {
	ref := NewRef(SchemaGraph{Root: typ(S32Type{})})
	for _, big := range []float64{1e20, -1e20, 0x1p63} {
		if _, err := ref.PackJSON(big); err == nil || !strings.Contains(err.Error(), "outside the range") {
			t.Errorf("packing %v as s32: %v", big, err)
		}
	}
	mustReject(t, typ(F32Type{}), `1e300`, "outside the f32 range")
	mustReject(t, typ(F32Type{}), `-1e39`, "outside the f32 range")
	if got := roundTrip(t, typ(F32Type{}), `1.5`); got != `1.5` {
		t.Errorf("f32 round-tripped to %s", got)
	}
	for _, in := range []string{`1 2`, `{"a":1} garbage`, `"x"]`} {
		if _, err := NewRef(SchemaGraph{Root: typ(StringType{})}).PackJSONBytes([]byte(in)); err == nil {
			t.Errorf("accepted %q", in)
		}
	}
}

// A string that is not valid UTF-8 is refused, rather than rendered with
// U+FFFD in place of each invalid byte, on both the canonical and the wire
// path.
func TestInvalidUTF8IsRefused(t *testing.T) {
	bad := "ok\xffno"
	for _, c := range []struct {
		typ   SchemaType
		value SchemaValue
	}{
		{typ(StringType{}), StringValue{Value: bad}},
		{typ(TextType{}), TextValue{Text: bad}},
		{typ(PathType{}), PathValue{Value: bad}},
		{typ(UrlType{}), UrlValue{Value: bad}},
	} {
		if _, err := NewRef(SchemaGraph{Root: c.typ}).UnpackJSON(c.value); err == nil || !strings.Contains(err.Error(), "UTF-8") {
			t.Errorf("UnpackJSON(%#v): %v", c.value, err)
		}
		if _, err := MarshalWireValue(c.value); err == nil || !strings.Contains(err.Error(), "UTF-8") {
			t.Errorf("MarshalWireValue(%#v): %v", c.value, err)
		}
	}
	lang := bad
	if _, err := MarshalWireValue(TextValue{Text: "ok", Language: &lang}); err == nil {
		t.Error("a text language that is not UTF-8 was marshalled")
	}
}

// TestUnpackedValuesPackBack: PackJSON takes the ordinary Go values UnpackJSON
// renders, not only what encoding/json decodes, so a caller can rewrite a value
// it unpacked without serialising it first.
func TestUnpackedValuesPackBack(t *testing.T) {
	u32 := func(n uint32) *SchemaValue { var v SchemaValue = U32Value{Value: n}; return &v }
	root := typ(RecordType{Fields: []NamedField{
		{Name: "u8", Body: typ(U8Type{})},
		{Name: "u16", Body: typ(U16Type{})},
		{Name: "u32", Body: typ(U32Type{})},
		{Name: "u64", Body: typ(U64Type{})},
		{Name: "s8", Body: typ(S8Type{})},
		{Name: "f32", Body: typ(F32Type{})},
		{Name: "list", Body: typ(ListType{Element: typ(U16Type{})})},
		{Name: "fixed", Body: typ(FixedListType{Element: typ(FixedListType{Element: typ(U8Type{}), Length: 1}), Length: 1})},
		{Name: "option", Body: typ(OptionType{Inner: typ(U32Type{})})},
		{Name: "tuple", Body: typ(TupleType{Elements: []SchemaType{typ(U8Type{}), typ(U64Type{})}})},
		{Name: "map", Body: typ(MapType{Key: typ(U8Type{}), Value: typ(U32Type{})})},
		{Name: "result", Body: typ(ResultType{Ok: &SchemaType{Body: U32Type{}}})},
		{Name: "duration", Body: typ(DurationType{})},
		{Name: "quantity", Body: typ(QuantityType{Spec: QuantitySpec{BaseUnit: "B"}})},
		{Name: "union", Body: typ(UnionType{Branches: []UnionBranch{
			{Tag: "sized", Body: typ(RecordType{Fields: []NamedField{{Name: "side", Body: typ(U32Type{})}}}), Discriminator: FieldAbsentRule{FieldName: "kind"}},
		}})},
	}})
	in := RecordValue{Fields: []SchemaValue{
		U8Value{Value: 255},
		U16Value{Value: 65535},
		U32Value{Value: 4294967295},
		U64Value{Value: 18446744073709551615},
		S8Value{Value: -128},
		F32Value{Value: 0.5},
		ListValue{Items: []SchemaValue{U16Value{Value: 1}}},
		FixedListValue{Items: []SchemaValue{FixedListValue{Items: []SchemaValue{U8Value{Value: 2}}}}},
		OptionValue{Value: u32(3)},
		TupleValue{Elements: []SchemaValue{U8Value{Value: 4}, U64Value{Value: 5}}},
		MapValue{Entries: []MapEntry{{Key: U8Value{Value: 6}, Value: U32Value{Value: 7}}}},
		ResultValue{Value: u32(8)},
		DurationValue{Nanoseconds: 9},
		QuantityValueNode{Value: QuantityValue{Mantissa: 10, Scale: 1, Unit: "B"}},
		UnionValue{Tag: "sized", Body: RecordValue{Fields: []SchemaValue{U32Value{Value: 11}}}},
	}}
	r := NewRef(SchemaGraph{Root: root})
	unpacked, err := r.UnpackJSON(in)
	if err != nil {
		t.Fatalf("UnpackJSON: %v", err)
	}
	out, err := r.PackJSON(unpacked)
	if err != nil {
		t.Fatalf("PackJSON(%#v): %v", unpacked, err)
	}
	if !reflect.DeepEqual(out, SchemaValue(in)) {
		t.Errorf("%#v packed back to %#v", in, out)
	}
	mustRejectValue := func(root SchemaType, value any, wantMsg string) {
		t.Helper()
		_, err := NewRef(SchemaGraph{Root: root}).PackJSON(value)
		if err == nil || !strings.Contains(err.Error(), wantMsg) {
			t.Errorf("packing %#v: got %v, want a failure mentioning %q", value, err, wantMsg)
		}
	}
	mustRejectValue(typ(U8Type{}), uint64(256), "outside the range")
	mustRejectValue(typ(S32Type{}), uint64(1<<63), "outside the range")
}
