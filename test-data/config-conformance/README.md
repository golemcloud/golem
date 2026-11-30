# Config conformance corpus

`v1.json` contains hand-authored schemas, inputs and expected results. It is not
generated from an SDK, extracted metadata or the resolver. A producer must match
these expectations, not regenerate them to match its output.

## Type and value matrix

`types.json` extends this corpus with ordinary data types. Each `types` entry is
a `SchemaType` root in the shared `defs` graph. Each value case supplies three
independent expectations: canonical `json`, an authored `yaml` value, and the
structural `wire` value in the [REST wire form](../rest-wire-form/README.md).
The wire expectation fixes case indices, union tags, payloads and collection
positions; a self-consistent but wrong encoder/decoder must not pass.

The CLI runner loads the YAML through `Application::from_yaml_str` as an agent's
config field. It compares both input forms with the expected structural value,
renders canonical JSON, and resolves the field through the config resolver.
It also checks that the generated JSON Schema accepts the positive values and
rejects the negative values. Every declared type must have a value case. Error
cases must fail decoding or schema validation. This runner does not build or
invoke SDK guests or make HTTP requests.

The matrix covers primitives, named Variant and Enum, discriminator-selected
Union, records, tuples, flags, maps, fixed lists, optional lists, optional list
slots and finite recursion. Union cases cover prefix, suffix, contains, regex,
field equality, field presence and field absence. In particular, a present null
field selects the presence branch, not the absence branch. Mixed regex/suffix
rules test both unique selections and rejection of an ambiguous value, rather
than choosing the first matching branch. Existing reflection vectors in
`../reflection-conformance/v1.json` retain the rich scalar and JSON
Schema checks; the config layer/default cases below retain their own role.

Canonical JSON and YAML must describe the same value, not the same text. A
payloadless Variant is `disabled`; a payload case is `{ mail: { address: ... } }`.
A record Union is `{ kind: mail, address: ... }`, without a second case wrapper.
Quote wide integer strings and boolean-looking strings in YAML. Native language
enums and tagged objects may differ, but their declared schema and canonical
values must match. Do not normalize branch names or change Union into Variant
to make a comparison pass. Definition IDs may differ across graphs. Maps use an
array of key/value pairs in canonical JSON and YAML, not a string-keyed object.

The Rust `schema_reexport` runner declares native types with the public `Schema`
derive and constructs native values independently of the corpus. It compares
their schemas by cross-graph equivalence and checks canonical JSON, native
decoding and WIT schema/value encoding. Its coverage is deliberately incomplete:
the current SDK has no built-in `IntoSchema`/`FromSchema` conversion for flags
or fixed lists. Those rows remain host-only gaps, not qualified SDK rows. This
runner does not build a WASM guest or execute a cross-language call.

Run the type/value checks from the repository root:

```sh
cargo test -p golem-cli --lib -- type_corpus_preserves_json_yaml_and_structural_values --report-time
cargo test --manifest-path sdks/rust/Cargo.toml -p golem-rust --test schema_reexport -- config_type_corpus_matches_native_rust_values --report-time
```

Each SDK delivery must declare these types through its supported public API,
compare the emitted schema by cross-graph equivalence, and encode/decode native
values against these expectations. TypeScript must do this separately for Zod,
Valibot and ArkType. A hand-built schema graph or a local roundtrip does not
establish that a typed native value works. An unsupported authoring form is a gap,
not a passing or skipped row. Python needs its actual SDK before it can qualify.

The subsequent guest checks must exercise the same values through manifest
deployment/config reads, HTTP request/response bodies, and cross-SDK calls. Keep
the canonical HTTP body distinct from the tagged REST invocation envelope.
Passing these local runners does not establish those checks or SDK parity.
An SDK's existing reflection corpus runner is not a substitute for a native
type/value consumer of `types.json`.
Managed resources, capability transfer, futures and streams retain their separate
runtime acceptance. Nested options have distinct structural states, but ordinary
canonical JSON maps both outer absence and present inner absence to null; do not
claim that this JSON form preserves those states.

## Executable static contract

`schemas` uses the native `SchemaGraph` and `AgentConfigDeclarationSchema` JSON
forms. `default_value` is an optional canonical JSON **string**: an omitted field
differs from the string `"null"`. `Local` is the metadata source for static fields.
Graph definition IDs need not match across producers; field paths, branch tags,
discriminators, types and decoded canonical defaults must match. JSON whitespace
and object-key order are not differences in the config contract.

Each `staticCases` entry selects a schema, an exact-path catalog and ordered
configuration layers, from lowest to highest precedence. Its result is either an
independently specified field map or an error category. Defaults fill absence;
they do not repair supplied invalid values or broken selectors. Record overlays
retain missing fields, discriminator changes replace the previous union branch,
and optional tuple positions retain their indices. Canonical field names do not
recase catalog paths.

The `reference` object supplies the real Rust guest's deployment fill, creation
override and expected `read` result. The raw JSON returned by that guest uses its
Rust serialization for the union (`{"Text":"selected:value"}`); canonical config
JSON uses the prefix discriminator (`"selected:value"`). These are different
representations, not interchangeable expectations.

Build the Rust `agent-sdk-rust` test component with the current SDK and CLI using
its `golem.yaml`; `test-components/build-components.sh` owns the build/copy flow.
The copied output is `test-components/golem_it_agent_sdk_rust_release.wasm`.
From the repository root, run:

```sh
cargo test -p golem-cli --lib -- model::config::conformance --report-time
RUST_MIN_STACK=33554432 cargo test -p golem-worker-executor-tests --test integration -- static_config_defaults_and_creation_overrides_survive_reconstruction rust_static_corpus_values_survive_reconstruction --report-time
```

The CLI runner checks all static cases and compares actual guest metadata
with the reference graph using cross-graph type equivalence. The executor test
deploys that component, reads through the guest host API, destroys and recreates
the executor over the same storage, and checks the static result and settled
oplog. The executor corpus test supplies independently expected resolved values
for the fields present in the layers and leaves absent fields to metadata
defaults. Manifest resolution and rejected inputs belong to the CLI runner.
Neither test builds components or launches external tools.

## Source forms are not managed runtime acceptance

`sourceCases` checks only the resolver's source plans. An omitted Shared optional
retains absence; adding a catalog entry alone does not attach it. An explicitly
bound entry containing null remains live. Omission preserves an inherited
binding. A supplied broken selector, anonymous null, wrong catalog kind, missing
Shared list binding or missing Secret binding fails rather than becoming absence.

Those checks do not execute Shared reads, catalog edits, revision updates or
special-field operations. The [development plan, Revision 3](https://linear.app/golem-cloud/document/typed-config-and-bindings-development-plan-revision-3-a70a29fa0e27)
assigns runtime acceptance to the delivering units: Shared reads and identity
retention (TC-02/03/04/27/29), File/Tool/RetryPolicy/Secret/Quota (TC-08 through
TC-14), readiness (TC-28), SDK consumers, and assembled acceptance (TC-15/16/44).
Source-plan checks do not complete those units.

## SDK entrypoints

These are existing local build/test entrypoints, not claims that each SDK has
ported this corpus. Each static SDK delivery must consume the corpus, build an
actual guest and add its host/reconstruction case. Unit mocks and successful WASM
validation alone do not complete that delivery. Follow each SDK's prerequisites
and pinned generators before running its commands.

| SDK / delivery     | Working directory            | Existing entrypoints                                                                                                                                 |
| ------------------ | ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| Rust / TC-17       | `sdks/rust`                  | `cargo test -p golem-rust --lib --test agent`; build `test-components/agent-sdk-rust` through its manifest                                           |
| TypeScript / TC-18 | `sdks/ts`                    | `pnpm --filter @golemcloud/golem-ts-sdk run test`; `pnpm run build`; `pnpm run build-agent-template`                                                 |
| Effect / TC-19     | `sdks/effect`                | `npm test`; `npm run build-agent-template`; `npm run check:artifacts`                                                                                |
| Go / TC-20         | `sdks/go/golem`              | `go test ./...`; `GOOS=wasip1 GOARCH=wasm go build ./...`; build `test-components/agent-sdk-go/module` with the repository-pinned Go fork            |
| Scala / TC-21      | `sdks/scala`                 | `sbt '++3.8.2; golemTestAll'`; `sbt '++3.8.2; testAgents/golemBuildComponent'`; affected Mill consumers also require their own build                 |
| MoonBit / TC-22    | `sdks/moonbit/golem_sdk`     | `bash scripts/run-sdk-tests.sh agents config reflection`; `moon check --target wasm`; build an actual foreign-library guest with the pinned bindings |
| Python / TC-23     | Not present in this checkout | Requires the actual backend and its announced entrypoint; no placeholder runner                                                                      |

The commands above remain runnable without AI schemas, managed-resource
authorities or special-field suppliers. A failure to extract a portable default
must be an explicit producer error, not silent loss of the default or an SDK-local
fallback at read time.
