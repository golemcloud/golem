# Go oplog processor test component

Build from the repository root after generating the Go SDK bindings:

```sh
cargo make generate-sdk-go-bindings
cd test-components/oplog-processor-go
GOLEM_GO_PATH=../../sdks/go/golem golem --preset release build --yes
golem --preset release exec copy
```

To build directly with the pinned Golem Go toolchain:

```sh
cd test-components/oplog-processor-go/module
GOFLAGS=-tags=golem_oplog_processor go tool componentize-go \
  --world golem:agent-guest/oplog-processor-guest build \
  --go "${GOLEM_GO_TOOLCHAIN}/bin/go" -o ../../oplog_processor_go.wasm
```

Both commands produce `test-components/oplog_processor_go.wasm` for component
`oplog:processor-go`. Install it as a processor on the source agent type. Set
the required `callbackUrl` parameter to a JSON callback endpoint. The optional
`label` is a nullable string. Omit `settings` to test the SDK-declared default
`{"batchLimit":7,"labels":["go-default"]}`, or set it to a record with the same
fields to test a deployment override.

The processor reads the installation config on each batch. It POSTs a JSON
object with `source_worker_id`, `account_id`, `first_entry_index`, `entry_count`,
`invocations` (`oplog_index` and `fn_name` for finished methods), `label`, and
`settings` (`batch_limit` and `labels`). A non-2xx response fails the batch.
