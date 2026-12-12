# TypeScript and Effect oplog processor fixtures

From the repository root, with `wasm-rquickjs`, the `wasm32-wasip2` Rust target, and
`WASI_SDK_PATH` set:

```sh
(cd sdks/ts && pnpm install --frozen-lockfile && pnpm --filter @golemcloud/golem-ts-sdk run build && pnpm run build-agent-template)
(cd sdks/effect && npm ci && npm run build-agent-template)
node test-components/oplog-processor-js/build.mjs ts
node test-components/oplog-processor-js/build.mjs effect
```

Each fixture pre-initializes the SDK's `wasm/oplog_processor_guest.wasm` with its bundled JavaScript.
This keeps JavaScript startup work outside the server's limited config discovery call. The builds
produce `test-components/oplog_processor_ts.wasm` and `test-components/oplog_processor_effect.wasm`.
Use these files directly as `componentWasm` when packaging or deploying a processor component.
The normal `agent_guest.wasm` does not export a processor.

Set installation parameter `callbackUrl` to the callback endpoint. The optional `settings` override
is a whole record such as `{ batchLimit: 31, labels: [packaged, audit] }`. Without an override,
the host applies `{ batchLimit: 17, labels: [sdk-default] }` from the processor schema. On delivery,
the endpoint receives `source_worker_id`, `invocations` with `fn_name` for each method start, and
`settings` with `batch_limit` and `labels`. The fixture does not use the settings to filter batches.
