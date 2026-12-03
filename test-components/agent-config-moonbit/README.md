# MoonBit static configuration guest

`StaticDefaultsAgent(String)` has the reference declarations from
`test-data/config-conformance/v1.json`: a named record through an alias, a custom
discriminated union, a tuple with two optional positions and an optional string
without a default. `StaticShapeAgent()` adds a recursive named record, a renamed
field, explicit null, false and an empty list. Both keep the injected `Config`
and return the captured settings from `read`.

Use the MoonBit and Golem wit-bindgen versions pinned by `sdks/moonbit/AGENTS.md`
and `golem_sdk/scripts/install-wit-bindgen.sh`. The local workspace resolves the
SDK and generator from this checkout. The normal `build-components.sh moonbit`
group builds this fixture and copies it to `test-components/golem_it_agent_config_moonbit.wasm`.

To build and stage only this fixture, run from this directory:

```sh
golem --preset release build --yes --skip-check
golem --preset release exec copy
```

The equivalent manual pipeline is:

From `sdks/moonbit/golem_sdk_tools`:

```sh
moon run cmd -- reexports ../golem_sdk ../../../test-components/agent-config-moonbit/component
moon run cmd -- agents ../../../test-components/agent-config-moonbit --component-dir component
```

From this directory:

```sh
../../sdks/moonbit/golem_sdk/scripts/run-sdk-tests.sh component/config_test.mbt
moon check --target wasm component
moon build --target wasm --release component
node check-core.mjs _build/wasm/release/build/golemcloud/agent_config_moonbit/component/component.wasm
wasm-tools component embed ../../sdks/moonbit/golem_sdk/wit \
  _build/wasm/release/build/golemcloud/agent_config_moonbit/component/component.wasm \
  --world agent-guest --encoding utf16 \
  --output _build/wasm/release/agent_config_moonbit.embed.wasm
wasm-tools component new _build/wasm/release/agent_config_moonbit.embed.wasm \
  --output _build/wasm/release/agent_config_moonbit.agent.wasm
wasm-tools validate --features all _build/wasm/release/agent_config_moonbit.agent.wasm
cp _build/wasm/release/agent_config_moonbit.agent.wasm ../golem_it_agent_config_moonbit.wasm
```

`check-core.mjs` executes actual metadata, initialization and invocation exports.
It is a standalone SDK test, not a required fixture build step. It compares
declarations and schema graphs with the independent corpus. After construction,
it mutates the values served by the fake host and verifies that repeated method
calls retain the materialized config without additional static host reads.
A fresh guest loads the changed values. It also checks canonical
paths, recursive data and failed host reads/decodes without a code fallback.
It does **not** resolve selectors, merge layers, validate supplied config defaults,
perform an explicit update or replay an oplog. Fresh instantiation is not executor
reconstruction. The CLI constructor-update regression covers recapture on explicit
update and replay after a real server restart.

The generated-override test checks that recursive creation values use canonical
config field names while ordinary method schemas retain native field names.

## Hosted acceptance

Use the final component above with the existing
`static_config_defaults_and_creation_overrides_survive_reconstruction` host case.
Its `StaticDefaultsAgent`, constructor string, `read` result and config paths match
the corpus reference. Register this component under an `agent_config_moonbit`
`PrecompiledComponent` fixture, then reuse that case's deployment/creation layers,
both reference reads, executor shutdown/restart and settled-oplog checks. The host
test must consume the prebuilt component rather than launch MoonBit or Node.
The SDK core-export check alone does not complete this hosted acceptance.
