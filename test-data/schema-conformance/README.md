# Schema conformance corpora

These hand-authored corpora describe the shared schema contract, not config
projection. A producer must match the expectations, not regenerate them to match
its output. The [config corpus](../config-conformance/README.md) separately covers
defaults, catalogs, cascades, bindings and reconstruction. The
[REST wire corpus](../rest-wire-form/README.md) and rich-tool corpora have separate
contracts; these checks do not replace them.

## Model and reflection

`model-v1.json` supplies canonical JSON, rejection categories, JSON Schema
projections and graph semantics for model-level reflection runners. Each SDK
builds its own named fixtures. Enumerating schema kinds here does not establish
that the SDK can author each type through its native public API.

`metadataExamples` supplies valid and malformed JSON text for schema examples.
Each example must contain one JSON value: a string example is `"Ada"`, not `Ada`.
Authoring annotations and schema validation reject malformed examples. Renderers
parse examples strictly; they never turn malformed text into a string value.
Raw mutable metadata carriers can still be constructed without validation. Go
has no example annotation or graph validator, so its reflection renderer returns
an error for malformed examples.

`metadataExamples.paired` checks child and field examples together. Every supplied
example must parse, even when output precedence hides it. The valid control keeps
the current child-first output in Rust, TypeScript, Effect and Go, and field-first
output in Scala and MoonBit; it does not establish a new shared precedence rule.

## Native types and values

Each `types-v1.json` `types` entry is a `SchemaType` root in the shared `defs`
graph. Each value case supplies three independent expectations: canonical
`json`, an authored `yaml` value, and the structural `wire` value in the REST
wire form for that graph. The wire expectation fixes case indices, union tags,
payloads and collection positions; a self-consistent but wrong encoder/decoder
must not pass. It does not require every SDK to use the reference graph's record
field order.

The `golem-schema` runner validates the graphs and structural values, decodes
canonical JSON, compares it with the independent structural expectation, and
renders canonical JSON. Generated JSON Schema must accept the positive values
and reject the negative values. Every declared type needs a positive value case.
Error cases must fail decoding or schema validation. The CLI separately loads
the same YAML vectors through manifest parsing and config resolution.

The matrix covers primitives, named Variant and Enum, discriminator-selected
Union, records, tuples, flags, maps, fixed lists, optional lists, optional list
slots and finite recursion. Union cases cover prefix, suffix, contains, regex,
field equality, field presence and field absence. A present null field selects
the presence branch, not the absence branch. Mixed regex/suffix rules test both
unique selections and rejection of an ambiguous value. `model-v1.json` retains
the rich scalar and JSON Schema checks.

Canonical JSON and YAML must describe the same value, not the same text. A
payloadless Variant is `disabled`; a payload case is `{ mail: { address: ... } }`.
A record Union is `{ kind: mail, address: ... }`, without a second case wrapper.
Quote wide integer strings and boolean-looking strings in YAML. Native enums
and tagged objects may differ. Their schemas must match the declared kinds,
names and types; native record field order may differ. Do not normalize branch
names or change Union into Variant to pass. Definition IDs may differ across
graphs. Maps use arrays of key/value pairs, not string-keyed objects.

Each SDK consumer must declare native types through its supported public schema
API and encode/decode independent native values. For portable schema comparison,
the harness may put record fields in the same name order before using cross-graph
equivalence. Do not reorder enum or Variant cases, Union branches, tuple slots or
collection values. Keep production schema-equivalence checks unchanged: a raw
positional value cannot be reinterpreted with a differently ordered schema.

Check native positional encoding against the native schema. Separately render
canonical JSON with the source schema and pack it with the reference schema;
compare the result with the independent `wire` expectation. Check the reverse
direction and exchange values between native consumers too. A JSON conversion
test does not establish direct positional RPC compatibility. Manifest resolution
encodes JSON against each consuming owner's declaration; generated RPC clients
must use the callee's metadata. Those actual paths retain their guest acceptance
checks.

Config compilation and name projection are separate assertions, not substitutes
for ordinary schema compilation. TypeScript must check Zod, Valibot and ArkType
independently. A hand-built graph or local roundtrip does not establish native
authoring. Unsupported authoring forms remain explicit gaps, not passing or
skipped rows. Python needs its actual SDK to qualify.

The Rust `schema_reexport` runner uses the public `Schema` derive and independent
native values. It checks schema equivalence, canonical JSON, native decoding and
WIT schema/value encoding. Flags and fixed lists remain native conversion gaps.
It does not build a WASM guest or execute a cross-language call.

Run from the repository root:

```sh
cargo make generate-schema-conformance
cargo make check-schema-conformance
cargo test -p golem-schema --lib -- conformance schema_type_corpus --report-time
cargo test --manifest-path sdks/rust/Cargo.toml -p golem-rust --test schema_reexport -- schema_type_corpus_matches_native_rust_values --report-time
```

The generation and drift tasks validate both corpora, embed the model corpus
in Scala and MoonBit, and embed the native type corpus when its MoonBit test
package is present. CI and the normal unit-check task run the drift check.

Subsequent guest checks must exercise these values through manifest deployment,
config reads, HTTP request/response bodies and cross-SDK calls. Passing local
model, native or config runners does not establish those checks or SDK parity.
Keep canonical HTTP bodies distinct from tagged REST invocation envelopes.
Managed resources, capability transfer, futures and streams retain separate
runtime acceptance. Nested options have distinct structural states, but ordinary
canonical JSON maps both outer absence and present inner absence to null; this
JSON form does not preserve those states.

## Authoring sums

A sum with only payloadless cases infers Enum. A sum with payloads infers Variant.
Explicit Variant keeps that kind even when every case is payloadless. Explicit
Enum rejects payloads. A Union requires named branches and explicit discriminator
rules; it never selects the first branch that happens to decode.

| SDK | Explicit Enum / Variant | Explicit Union |
| --- | --- | --- |
| Rust | `#[schema(kind = "enum")]` / `#[schema(kind = "variant")]` on a derived enum | `#[schema(union)]` with case discriminator attributes |
| TypeScript | `s.enum(["disabled", "enabled"])` / `s.variant({ disabled: undefined, retry: s.u32() })` | `s.union([{ tag, schema, discriminator }, ...])` |
| Effect 4 | `WitTypes.Enum(["disabled", "enabled"])` / `WitTypes.Variant({ disabled: undefined, retry: WitTypes.Uint32 })` | `WitTypes.DiscriminatedUnion([{ tag, schema, discriminator }, ...])` |
| Go | `DefineEnum` / `DefineVariant` | `DefineUnion` with `Branch` / `WrappedBranch` and `By*` rules |
| Scala | `@schemaKind("enum")` / `@schemaKind("variant")` | `@schemaKind("union")` and `@unionCase(rule, value, literal)` on each case |
| MoonBit | `#derive.golem_schema(kind="enum")` / `#derive.golem_schema(kind="variant")` | `#derive.golem_schema(kind="union")` and `#derive.union_case(...)` on each case |

The native TypeScript Variant carrier is `{ tag, val }`; Effect uses
`{ _tag, value }`. Payloadless cases omit the payload property. Vendor tagged
object sums (Zod discriminated unions, Valibot variants, ArkType literal-tagged
objects and Effect tagged unions) infer the same Enum/Variant distinction. Their
literal discriminator supplies the case name, is absent from the canonical
payload and is restored on native decode. Other fields remain record fields,
including a field named `value`. Unnamed payload sums are rejected; use explicit
names or rules instead.

Scala cases are record payloads unless `@unwrappedPayload` selects the sole
constructor field, irrespective of its name or type. This makes a scalar payload,
a one-field record and a singleton tuple distinct. MoonBit uses positional
constructor arguments for scalar/tuple payloads and labelled arguments for record
payloads. The native fixture files exercise these forms, including empty records,
empty tuples, nested sums and two cases with the same payload type.

Union rules apply to the complete canonical body. Prefix, suffix, contains and
regex rules select strings; field equality, presence and absence select records.
Presence includes a field whose value is null. Exactly one rule must match.
Canonical JSON/YAML has no extra Union wrapper; structural values retain the
branch tag. These rules do not introduce generic field/case renaming or config
loading APIs. Generic name overrides remain deferred to GOL-2223.
