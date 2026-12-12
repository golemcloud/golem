# MoonBit oplog processor fixture

This component implements only `golem:api/oplog-processor@1.5.0`. It declares a
required `callback-url` string and a `settings` record with the default
`{"batchLimit":10,"labels":["moonbit-default"]}`. It loads both fields through
`Config[ProcessorConfig]` during each batch and posts JSON to the HTTP callback.
The callback includes `source_worker_id`, `account_id`, `first_entry_index`,
`entry_count`, `invocations` (finished method names as `fn_name`) and `settings`
(serialized as `batch_limit` and `labels`). The fixture expects an `http://` URL
with a path and a successful HTTP response. It does not enrich entries or probe
secrets like the Rust fixture.

After installing the pinned MoonBit and wit-bindgen tools and regenerating the
SDK bindings, run from this directory:

```sh
golem --preset release build --yes --skip-check
golem --preset release exec copy
```

The equivalent build without the Golem CLI, from this directory, is:

```sh
app="$PWD"
sdk="$app/../../sdks/moonbit/golem_sdk"
tools="$app/../../sdks/moonbit/golem_sdk_tools"
moon -C "$tools" run cmd -- reexports "$sdk" "$app/component" --oplog-processor
moon -C "$tools" run cmd -- agents "$app" --component-dir component
moon build --target wasm --release component
wasm-tools component embed "$sdk/wit" \
  _build/wasm/release/build/golemcloud/oplog_processor_moonbit/component/component.wasm \
  --world oplog-processor-guest --encoding utf16 \
  --output _build/wasm/release/oplog_processor_moonbit.embed.wasm
wasm-tools component new _build/wasm/release/oplog_processor_moonbit.embed.wasm \
  --output _build/wasm/release/oplog_processor_moonbit.wasm
wasm-tools validate --features all _build/wasm/release/oplog_processor_moonbit.wasm
cp _build/wasm/release/oplog_processor_moonbit.wasm ../oplog_processor_moonbit_release.wasm
```

Hosted tests can pack or install the copied artifact as a processor component.
Set `callback-url` on the consumer's processor installation. Test both an absent
`settings` field and an explicit override, and check the callback after invoking
the consumer agent. The host test should consume the built artifact; it need not
launch the MoonBit toolchain.
