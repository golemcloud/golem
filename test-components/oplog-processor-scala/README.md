# Scala oplog processor fixture

Build the Scala SDK and publish it to the local Ivy cache, then build and copy the component with the Golem CLI:

```sh
# Repository root. For an existing SDK build, first remove sdks/scala/target/.local-publish-marker.
cargo make build-sdk-scala

(cd test-components/oplog-processor-scala && \
  golem build --yes --force-build -P release && \
  golem --preset release exec copy)
```

The build produces `golem-temp/agents/oplog_processor.preinitialized.wasm`; the copy command makes it available as `test-components/oplog_processor_scala_release.wasm` for integration tests. Publish or install component `oplog:processor`, then configure `callbackUrl` and optionally `settings` (`batchLimit` and `labels`) on the processor installation. If omitted, `settings` defaults to `batchLimit: 16` and `labels: [scala-default]`. The processor posts a JSON batch to `callbackUrl`. It includes `source_worker_id`, `entry_count`, `first_entry_index` (a string), `invocations` with `fn_name`, and `settings` with `batch_limit` and `labels`.
