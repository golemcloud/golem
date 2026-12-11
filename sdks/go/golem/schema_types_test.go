package golem

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"reflect"
	"testing"

	core "github.com/golemcloud/golem/sdks/go/core/schema"
	"github.com/golemcloud/golem/sdks/go/golem/internal/engine"
	"github.com/golemcloud/golem/sdks/go/golem/internal/witschema"
)

type corpusDelivery interface{ deliveryCorpus() }
type corpusDisabled struct{}
type corpusMail struct{ Address string }
type corpusRetry struct{ Value uint32 }

func (corpusDisabled) deliveryCorpus() {}
func (corpusMail) deliveryCorpus()     {}
func (corpusRetry) deliveryCorpus()    {}

var _ = DefineVariant[corpusDelivery](Case[corpusDisabled]("disabled"), Case[corpusMail]("mail"), WrappedCase[corpusRetry]("retry"))

type corpusDeliveryUnion interface{ deliveryUnionCorpus() }
type corpusMailUnion struct{ Kind, Address string }
type corpusQueueUnion struct{ Kind, QueueName string }

func (corpusMailUnion) deliveryUnionCorpus()  {}
func (corpusQueueUnion) deliveryUnionCorpus() {}

var _ = DefineUnion[corpusDeliveryUnion](
	Branch[corpusMailUnion]("mail", ByFieldEquals("kind", "mail")),
	Branch[corpusQueueUnion]("queue", ByFieldEquals("kind", "queue")),
)

type corpusEnum uint8

var _ = DefineEnum[corpusEnum]("disabled", "enabled")

type corpusNode struct {
	DisplayName string
	Next        *corpusNode
}

type corpusUnitVariant interface{ unitVariantCorpus() }
type corpusUnitDisabled struct{}
type corpusUnitEnabled struct{}

func (corpusUnitDisabled) unitVariantCorpus() {}
func (corpusUnitEnabled) unitVariantCorpus()  {}

var _ = DefineVariant[corpusUnitVariant](Case[corpusUnitDisabled]("disabled"), Case[corpusUnitEnabled]("enabled"))

type corpusPayload interface{ payloadCorpus() }
type corpusNone struct{}
type corpusScalar struct{ Value int32 }
type corpusValueRecord struct{ Value int32 }
type corpusEmptyRecord struct{ Value struct{} }
type corpusEmptyTuple struct{ Value Unit }
type corpusSingleTuple struct{ Value Tuple1[int32] }
type corpusPair struct{ Value Tuple2[int32, string] }
type corpusOther struct{ Value int32 }

func (corpusNone) payloadCorpus()        {}
func (corpusScalar) payloadCorpus()      {}
func (corpusValueRecord) payloadCorpus() {}
func (corpusEmptyRecord) payloadCorpus() {}
func (corpusEmptyTuple) payloadCorpus()  {}
func (corpusSingleTuple) payloadCorpus() {}
func (corpusPair) payloadCorpus()        {}
func (corpusOther) payloadCorpus()       {}

var _ = DefineVariant[corpusPayload](Case[corpusNone]("none"), WrappedCase[corpusScalar]("scalar"),
	Case[corpusValueRecord]("record"), WrappedCase[corpusEmptyRecord]("emptyRecord"),
	WrappedCase[corpusEmptyTuple]("emptyTuple"), WrappedCase[corpusSingleTuple]("tuple"),
	WrappedCase[corpusPair]("pair"), WrappedCase[corpusOther]("other"))

type corpusNestedUnion interface{ nestedUnionCorpus() }
type corpusNestedMail struct {
	Kind     string
	Delivery corpusDelivery
}

func (corpusNestedMail) nestedUnionCorpus() {}

var _ = DefineUnion[corpusNestedUnion](Branch[corpusNestedMail]("mail", ByFieldEquals("kind", "mail")))

type corpusFlags struct{ Read, Write, Execute bool }

var _ = DefineFlags[corpusFlags]()

type corpusPrefix interface{ prefixCorpus() }
type corpusPrefixMail struct{ Value string }
type corpusPrefixQueue struct{ Value string }

func (corpusPrefixMail) prefixCorpus()  {}
func (corpusPrefixQueue) prefixCorpus() {}

var _ = DefineUnion[corpusPrefix](
	WrappedBranch[corpusPrefixMail]("mail", ByPrefix("mail:")),
	WrappedBranch[corpusPrefixQueue]("queue", ByPrefix("queue:")),
)

type corpusSuffix interface{ suffixCorpus() }
type corpusSuffixQueue struct{ Value string }

func (corpusSuffixQueue) suffixCorpus() {}

var _ = DefineUnion[corpusSuffix](WrappedBranch[corpusSuffixQueue]("queue", BySuffix(".queue")))

type corpusContains interface{ containsCorpus() }
type corpusContainsCache struct{ Value string }

func (corpusContainsCache) containsCorpus() {}

var _ = DefineUnion[corpusContains](WrappedBranch[corpusContainsCache]("cache", ByContains(":cache:")))

type corpusRegex interface{ regexCorpus() }
type corpusRegexJob struct{ Value string }

func (corpusRegexJob) regexCorpus() {}

var _ = DefineUnion[corpusRegex](WrappedBranch[corpusRegexJob]("job", ByRegex("^job-[0-9]+$")))

type corpusOverlap interface{ overlapCorpus() }
type corpusOverlapMail struct{ Value string }
type corpusOverlapQueue struct{ Value string }

func (corpusOverlapMail) overlapCorpus()  {}
func (corpusOverlapQueue) overlapCorpus() {}

var _ = DefineUnion[corpusOverlap](
	WrappedBranch[corpusOverlapMail]("mail", ByRegex("^mail:.*$")),
	WrappedBranch[corpusOverlapQueue]("queue", BySuffix(".queue")),
)

type corpusPresence interface{ presenceCorpus() }
type corpusConfigured struct{ Timeout Option[uint32] }
type corpusInherited struct{}

func (corpusConfigured) presenceCorpus() {}
func (corpusInherited) presenceCorpus()  {}

var _ = DefineUnion[corpusPresence](
	Branch[corpusConfigured]("configured", ByFieldPresent("timeout")),
	Branch[corpusInherited]("inherited", ByFieldAbsent("timeout")),
)

type corpusRecord struct {
	DisplayName string
	Delivery    corpusDelivery
	Fallback    Option[corpusDeliveryUnion]
}

type typeCorpusRow struct {
	ID, Type   string
	JSON, Wire json.RawMessage
}
type typeCorpus struct {
	Version        int
	Defs           json.RawMessage
	Types          map[string]json.RawMessage
	Values, Errors []typeCorpusRow
}

// Compare the independently declared graphs, ignoring reference IDs and metadata.
// The Go model has no cross-graph equivalence helper. Reference pairs close cycles;
// the remaining exported fields include every name, order and discriminator rule.
func sameCorpusType(got, want core.SchemaGraph, a, b reflect.Value, seen map[[2]string]bool) bool {
	if a.Type() != b.Type() {
		return false
	}
	if a.Type() == reflect.TypeFor[core.SchemaType]() {
		x, y := a.Interface().(core.SchemaType), b.Interface().(core.SchemaType)
		xref, xok := x.Body.(core.RefType)
		yref, yok := y.Body.(core.RefType)
		if xok && yok {
			key := [2]string{xref.Id, yref.Id}
			if seen[key] {
				return true
			}
			seen[key] = true
		}
		if xok {
			def, ok := got.Def(xref.Id)
			if !ok {
				return false
			}
			x = def.Body
		}
		if yok {
			def, ok := want.Def(yref.Id)
			if !ok {
				return false
			}
			y = def.Body
		}
		return sameCorpusType(got, want, reflect.ValueOf(x.Body), reflect.ValueOf(y.Body), seen)
	}
	switch a.Kind() {
	case reflect.Interface, reflect.Pointer:
		if a.IsNil() || b.IsNil() {
			return a.IsNil() == b.IsNil()
		}
		return sameCorpusType(got, want, a.Elem(), b.Elem(), seen)
	case reflect.Struct:
		for i := 0; i < a.NumField(); i++ {
			if a.Type().Field(i).Name != "Metadata" && !sameCorpusType(got, want, a.Field(i), b.Field(i), seen) {
				return false
			}
		}
		return true
	case reflect.Slice, reflect.Array:
		if a.Len() != b.Len() {
			return false
		}
		for i := 0; i < a.Len(); i++ {
			if !sameCorpusType(got, want, a.Index(i), b.Index(i), seen) {
				return false
			}
		}
		return true
	default:
		return reflect.DeepEqual(a.Interface(), b.Interface())
	}
}

func checkTypeCorpus[T any](t *testing.T, corpus typeCorpus, name string, values map[string]T, covered map[string]bool) {
	t.Helper()
	covered[name] = true
	t.Run(name, func(t *testing.T) {
		builder := engine.GraphBuilder{E: defs.Engine}
		root := builder.Node(defs.Compile(reflect.TypeFor[T]()))
		if len(builder.Invalids) != 0 {
			t.Fatal(builder.Invalids)
		}
		wireGraph := builder.Build()
		wireGraph.Root = root
		converted, err := witschema.GraphToCore(wireGraph)
		if err != nil {
			t.Fatal(err)
		}
		graph := converted.Graph
		expected, err := core.UnmarshalWireGraph([]byte(fmt.Sprintf(`{"defs":%s,"root":%s}`, corpus.Defs, corpus.Types[name])))
		if err != nil {
			t.Fatal(err)
		}
		if !sameCorpusType(graph, expected, reflect.ValueOf(graph.Root), reflect.ValueOf(expected.Root), map[[2]string]bool{}) {
			t.Error("native schema differs from the independent corpus")
		}
		ref := core.NewRef(graph)
		checked := 0
		for _, row := range corpus.Values {
			if row.Type != name {
				continue
			}
			checked++
			t.Run(row.ID, func(t *testing.T) {
				native, ok := values[row.ID]
				if !ok {
					t.Fatal("missing independent native value")
				}
				encoded, err := witschema.ValueToCore(encodeValue(native))
				if err != nil {
					t.Fatal(err)
				}
				want, err := core.UnmarshalWireValue(row.Wire)
				if err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(encoded, want) {
					t.Errorf("structural value = %#v, want %#v", encoded, want)
				}
				canonical, err := ref.UnpackJSONBytes(encoded)
				if err != nil {
					t.Fatal(err)
				}
				var actual, expected any
				decode := func(raw []byte, target *any) {
					decoder := json.NewDecoder(bytes.NewReader(raw))
					decoder.UseNumber()
					if err := decoder.Decode(target); err != nil {
						t.Fatal(err)
					}
				}
				decode(canonical, &actual)
				decode(row.JSON, &expected)
				if !reflect.DeepEqual(actual, expected) {
					t.Errorf("canonical JSON = %s, want %s", canonical, row.JSON)
				}
				packed, err := ref.PackJSONBytes(row.JSON)
				if err != nil {
					t.Fatal(err)
				}
				wire, err := witschema.ValueToWit(packed)
				if err != nil {
					t.Fatal(err)
				}
				decoded, err := decodeValue[T](wire)
				if err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(decoded, native) {
					t.Errorf("native value = %#v, want %#v", decoded, native)
				}
			})
		}
		if checked != len(values) {
			t.Errorf("corpus has %d values, native table has %d", checked, len(values))
		}
		for _, row := range corpus.Errors {
			if row.Type != name {
				continue
			}
			t.Run(row.ID, func(t *testing.T) {
				if _, err := ref.PackJSONBytes(row.JSON); err == nil {
					t.Fatal("accepted noncanonical input")
				}
			})
		}
	})
}

func TestNativeSchemaTypeCorpus(t *testing.T) {
	raw, err := os.ReadFile("../../../test-data/schema-conformance/types-v1.json")
	if err != nil {
		t.Fatal(err)
	}
	var corpus typeCorpus
	if err := json.Unmarshal(raw, &corpus); err != nil {
		t.Fatal(err)
	}
	if corpus.Version != 1 {
		t.Fatalf("unsupported corpus version %d", corpus.Version)
	}
	covered := map[string]bool{}
	checkTypeCorpus(t, corpus, "bool", map[string]bool{"bool/false": false}, covered)
	checkTypeCorpus(t, corpus, "s8", map[string]int8{"s8/min": -128}, covered)
	checkTypeCorpus(t, corpus, "s16", map[string]int16{"s16/max": 32767}, covered)
	checkTypeCorpus(t, corpus, "s32", map[string]int32{"s32/min": -2147483648}, covered)
	checkTypeCorpus(t, corpus, "s64", map[string]int64{"s64/beyond-js-integer": -9007199254740993}, covered)
	checkTypeCorpus(t, corpus, "u8", map[string]uint8{"u8/max": 255}, covered)
	checkTypeCorpus(t, corpus, "u16", map[string]uint16{"u16/max": 65535}, covered)
	checkTypeCorpus(t, corpus, "u32", map[string]uint32{"u32/max": 4294967295}, covered)
	checkTypeCorpus(t, corpus, "u64", map[string]uint64{"u64/max": 18446744073709551615}, covered)
	checkTypeCorpus(t, corpus, "f32", map[string]float32{"f32/fraction": 1.25}, covered)
	checkTypeCorpus(t, corpus, "f64", map[string]float64{"f64/fraction": -19.625}, covered)
	checkTypeCorpus(t, corpus, "char", map[string]Char{"char/unicode": '中'}, covered)
	checkTypeCorpus(t, corpus, "string", map[string]string{"string/yaml-boolean-looking": "true", "string/empty": ""}, covered)
	checkTypeCorpus(t, corpus, "variant", map[string]corpusDelivery{
		"variant/unit": corpusDisabled{}, "variant/record": corpusMail{"ops@example.test"}, "variant/zero": corpusRetry{0},
	}, covered)
	checkTypeCorpus(t, corpus, "record-union", map[string]corpusDeliveryUnion{
		"union/mail": corpusMailUnion{"mail", "ops@example.test"}, "union/queue": corpusQueueUnion{"queue", "jobs"},
	}, covered)
	checkTypeCorpus(t, corpus, "enum", map[string]corpusEnum{"enum/second": 1}, covered)
	checkTypeCorpus(t, corpus, "unit-variant", map[string]corpusUnitVariant{"unit-variant/second": corpusUnitEnabled{}}, covered)
	checkTypeCorpus(t, corpus, "payload-variant", map[string]corpusPayload{
		"payload-variant/none": corpusNone{}, "payload-variant/scalar": corpusScalar{3},
		"payload-variant/record": corpusValueRecord{5}, "payload-variant/empty-record": corpusEmptyRecord{},
		"payload-variant/empty-tuple": corpusEmptyTuple{}, "payload-variant/tuple": corpusSingleTuple{Tuple1[int32]{A: 7}},
		"payload-variant/pair": corpusPair{Tuple2[int32, string]{A: -2, B: "retained"}}, "payload-variant/other": corpusOther{3},
	}, covered)
	checkTypeCorpus(t, corpus, "nested-union", map[string]corpusNestedUnion{"nested-union/variant": corpusNestedMail{"mail", corpusRetry{13}}}, covered)
	checkTypeCorpus(t, corpus, "flags", map[string]corpusFlags{"flags/asymmetric": {true, false, true}}, covered)
	checkTypeCorpus(t, corpus, "tuple", map[string]Tuple2[Option[uint32], string]{"tuple/absent-first-slot": {A: None[uint32](), B: "retained"}}, covered)
	checkTypeCorpus(t, corpus, "list", map[string][]Option[corpusDelivery]{
		"list/optional-slots": {Some[corpusDelivery](corpusDisabled{}), None[corpusDelivery](), Some[corpusDelivery](corpusRetry{7})}, "list/empty": {},
	}, covered)
	checkTypeCorpus(t, corpus, "optional-list", map[string]Option[[]string]{"optional-list/absent": None[[]string](), "optional-list/present-empty": Some([]string{})}, covered)
	checkTypeCorpus(t, corpus, "fixed-list", map[string][2]uint8{"fixed-list/positions": {3, 11}}, covered)
	checkTypeCorpus(t, corpus, "map", map[string]map[string]uint32{"map/entry": {"jobs": 7}}, covered)
	checkTypeCorpus(t, corpus, "result", map[string]Result[string, uint32]{"result/ok": Ok[string, uint32]("ready"), "result/err": Err[string, uint32](7)}, covered)
	checkTypeCorpus(t, corpus, "recursive", map[string]corpusNode{"recursive/finite": {"outer", &corpusNode{"inner", nil}}}, covered)
	checkTypeCorpus(t, corpus, "prefix-union", map[string]corpusPrefix{"union/prefix-mail": corpusPrefixMail{"mail:ops"}, "union/prefix-queue": corpusPrefixQueue{"queue:jobs"}}, covered)
	checkTypeCorpus(t, corpus, "suffix-union", map[string]corpusSuffix{"union/suffix": corpusSuffixQueue{"jobs.queue"}}, covered)
	checkTypeCorpus(t, corpus, "contains-union", map[string]corpusContains{"union/contains": corpusContainsCache{"app:cache:primary"}}, covered)
	checkTypeCorpus(t, corpus, "regex-union", map[string]corpusRegex{"union/regex": corpusRegexJob{"job-17"}}, covered)
	checkTypeCorpus(t, corpus, "overlap-union", map[string]corpusOverlap{"union/overlap-mail-only": corpusOverlapMail{"mail:ops"}, "union/overlap-queue-only": corpusOverlapQueue{"jobs.queue"}}, covered)
	checkTypeCorpus(t, corpus, "presence-union", map[string]corpusPresence{
		"union/presence-null": corpusConfigured{None[uint32]()}, "union/presence-zero": corpusConfigured{Some[uint32](0)}, "union/field-absent": corpusInherited{},
	}, covered)
	checkTypeCorpus(t, corpus, "record", map[string]corpusRecord{
		"record/nested-sums": {"nested", corpusRetry{9}, Some[corpusDeliveryUnion](corpusQueueUnion{"queue", "backup"})},
	}, covered)
	if len(covered) != len(corpus.Types) {
		t.Fatalf("covered %d types, corpus has %d", len(covered), len(corpus.Types))
	}
	for name := range corpus.Types {
		if !covered[name] {
			t.Errorf("missing native authoring row %s", name)
		}
	}
}
