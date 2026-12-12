// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

wasmtime::component::bindgen!({
    path: r"../wit",
    world: "golem:api/golem",
    imports: {
        "wasi:keyvalue/eventual.get": concurrent | trappable,
        "wasi:keyvalue/eventual.set": concurrent | trappable,
        "wasi:keyvalue/eventual.delete": concurrent | trappable,
        "wasi:keyvalue/eventual.exists": concurrent | trappable,
        "wasi:keyvalue/eventual-batch.get-many": concurrent | trappable,
        "wasi:keyvalue/eventual-batch.keys": concurrent | trappable,
        "wasi:keyvalue/eventual-batch.set-many": concurrent | trappable,
        "wasi:keyvalue/eventual-batch.delete-many": concurrent | trappable,
        "wasi:keyvalue/cache.get": concurrent | trappable,
        "wasi:keyvalue/cache.exists": concurrent | trappable,
        "wasi:keyvalue/cache.set": concurrent | trappable,
        "wasi:keyvalue/cache.get-or-set": concurrent | trappable,
        "wasi:keyvalue/cache.delete": concurrent | trappable,
        "wasi:keyvalue/cache.[drop]future-get-result": store | async | trappable,
        "wasi:keyvalue/cache.[drop]future-exists-result": store | async | trappable,
        "wasi:keyvalue/cache.[drop]future-result": store | async | trappable,
        "wasi:keyvalue/cache.[drop]future-get-or-set-result": store | async | trappable,
        "wasi:keyvalue/cache.[method]vacancy.vacancy-fill": concurrent | trappable,
        "wasi:keyvalue/cache.[drop]vacancy": store | async | trappable,
        "wasi:keyvalue/types.[method]incoming-value.incoming-value-consume-async": store | trappable,
        "wasi:keyvalue/types.[method]outgoing-value.outgoing-value-write-body-async": store | trappable,
        "wasi:blobstore/types.[method]incoming-value.incoming-value-consume-async": store | trappable,
        "wasi:blobstore/types.[method]outgoing-value.outgoing-value-write-body": store | trappable,
        "wasi:blobstore/container.[method]container.list-objects": concurrent | trappable,
        "wasi:blobstore/container.[method]container.get-data": concurrent | trappable,
        "wasi:blobstore/container.[method]container.has-object": concurrent | trappable,
        "wasi:blobstore/container.[method]container.object-info": concurrent | trappable,
        "wasi:blobstore/container.[method]container.clear": concurrent | trappable,
        "wasi:blobstore/container.[method]container.delete-object": concurrent | trappable,
        "wasi:blobstore/container.[method]container.delete-objects": concurrent | trappable,
        "wasi:blobstore/container.[method]container.write-data": concurrent | trappable,
        "wasi:blobstore/blobstore.container-exists": concurrent | trappable,
        "wasi:blobstore/blobstore.get-container": concurrent | trappable,
        "wasi:blobstore/blobstore.create-container": concurrent | trappable,
        "wasi:blobstore/blobstore.delete-container": concurrent | trappable,
        "wasi:blobstore/blobstore.copy-object": concurrent | trappable,
        "wasi:blobstore/blobstore.move-object": concurrent | trappable,
        "wasi:keyvalue/types.[drop]outgoing-value": store | async | trappable,
        "golem:rdbms/mysql.[drop]db-transaction": store | async | trappable,
        "golem:rdbms/postgres.[drop]db-transaction": store | async | trappable,
        "golem:rdbms/ignite2.[drop]db-transaction": store | async | trappable,
        "golem:agent/durable-streams.[method]durable-stream-reader.read": store | async | trappable,
        "golem:agent/durable-streams.[method]durable-stream-writer.append": store | async | trappable,
        "golem:agent/durable-streams.[static]durable-stream-reader.open": concurrent | trappable,
        "golem:agent/durable-streams.[static]durable-stream-writer.open": concurrent | trappable,
        "golem:agent/host.get-all-agent-types": concurrent | trappable,
        "golem:agent/host.get-agent-type": concurrent | trappable,
        "golem:agent/host.get-agent-type-by-agent-id": concurrent | trappable,
        "golem:agent/host.lookup-agent-id": concurrent | trappable,
        "golem:agent/host.[static]wasm-rpc.upsert": concurrent | trappable,
        "golem:agent/host.[static]wasm-rpc.get-by-id": concurrent | trappable,
        "golem:agent/host.[static]wasm-rpc.bind-self": concurrent | trappable,
        "golem:agent/host.create-webhook": concurrent | trappable,
        "golem:api/host.create-promise": concurrent | trappable,
        "golem:api/host.complete-promise": concurrent | trappable,
        "golem:api/host.resolve-component-id": concurrent | trappable,
        "golem:api/host.oplog-commit": concurrent | trappable,
        "golem:api/host.[method]get-agents.get-next": concurrent | trappable,
        "golem:api/oplog.[method]get-oplog.get-next": concurrent | trappable,
        "golem:api/oplog.[method]search-oplog.get-next": concurrent | trappable,
        "golem:api/oplog.enrich-oplog-entries": concurrent | trappable,
        "golem:api/host.get-self-metadata": concurrent | trappable,
        "golem:api/host.get-agent-metadata": concurrent | trappable,
        "golem:api/host.update-agent": concurrent | trappable,
        "golem:api/host.fork-agent": concurrent | trappable,
        "golem:api/host.revert-agent": concurrent | trappable,
        "golem:api/host.fork": concurrent | trappable,
        "golem:websocket/client.[static]websocket-connection.connect": concurrent | trappable,
        "golem:websocket/client.[method]websocket-connection.send": concurrent | trappable,
        "golem:websocket/client.[method]websocket-connection.close": concurrent | trappable,
        "golem:websocket/client.[method]websocket-connection.receive": store | async | trappable,
        "golem:websocket/client.[method]websocket-connection.receive-with-timeout": store | async | trappable,
        "golem:network/dns.resolve": concurrent | trappable,
        "golem:secrets/disguise.disguise": concurrent | trappable,
        "golem:secrets/reveal.reveal": concurrent | trappable,
        "golem:file-lock/locks.acquire": concurrent | trappable,
        "golem:permissions/types.id": concurrent | trappable,
        "golem:permissions/types.parents": concurrent | trappable,
        "golem:permissions/types.expires-at": concurrent | trappable,
        "golem:permissions/inspect.inspect-card": concurrent | trappable,
        "golem:permissions/derive.derive": concurrent | trappable,
        "golem:permissions/derive.derive-from-wallet": concurrent | trappable,
        "golem:permissions/derive.derive-scope": concurrent | trappable,
        "golem:permissions/wallet.self-wallet": concurrent | trappable,
        "golem:permissions/wallet.self-version": concurrent | trappable,
        "golem:permissions/wallet.install-card": concurrent | trappable,
        "golem:permissions/revoke.revoke-card": concurrent | trappable,
        "golem:quota/types.reserve": concurrent | trappable,
        "golem:quota/types.[static]reservation.commit": concurrent | trappable,
        "golem:durability/durability.begin-custom-durable-invocation": concurrent | trappable,
        "golem:durability/durability.begin-custom-durable-invocation-async": store | async | trappable,
        "golem:durability/durability.[static]live-custom-durable-invocation.finish": concurrent | trappable,
        "golem:durability/durability.[static]live-custom-durable-invocation.finish-async": store | async | trappable,
        "golem:durability/durability.[method]live-custom-durable-invocation.enter": store | trappable,
        "golem:durability/durability.[drop]live-custom-durable-invocation": store | trappable,
        "golem:durability/durability.exchange-custom-invocation-context": store | trappable,
        "golem:durability/durability.[drop]custom-invocation-context": store | trappable,
        "golem:api/retry-scope.[constructor]retry-policy-scope": store | trappable,
        "golem:api/retry-scope.[drop]retry-policy-scope": store | trappable,
        "golem:tool/host.get-all-tools": concurrent | trappable,
        "golem:tool/host.get-tool": concurrent | trappable,
        "golem:tool/host.create-stdin": concurrent | trappable,
        "golem:tool/host.create-stdin-from-stream": store | async | trappable,
        "golem:tool/host.create-output": concurrent | trappable,
        "golem:tool/host.get-invoke-results": store | async | trappable,
        "golem:tool/host.[method]tool-rpc.invoke": concurrent | trappable,
        "golem:tool/host.[method]tool-rpc.async-invoke-and-await": concurrent | trappable,
        default: async | trappable,
    },
    exports: { default: async },
    require_store_data_send: true,
    anyhow: true,
    wasmtime_crate: ::wasmtime,
    with: {
        "wasi:blobstore/container.container": super::durable_host::blobstore::types::ContainerEntry,
        "wasi:blobstore/types.incoming-value": super::durable_host::blobstore::types::IncomingValueEntry,
        "wasi:blobstore/types.outgoing-value": super::durable_host::blobstore::types::OutgoingValueEntry,
        "wasi:keyvalue/wasi-keyvalue-error.error": super::durable_host::keyvalue::error::ErrorEntry,
        "wasi:keyvalue/types.bucket": super::durable_host::keyvalue::types::BucketEntry,
        "wasi:keyvalue/types.incoming-value": super::durable_host::keyvalue::types::IncomingValueEntry,
        "wasi:keyvalue/types.outgoing-value": super::durable_host::keyvalue::types::OutgoingValueEntry,
        "wasi:keyvalue/cache.future-get-result": super::durable_host::keyvalue::caching::CacheFutureGetResultEntry,
        "wasi:keyvalue/cache.future-exists-result": super::durable_host::keyvalue::caching::CacheFutureExistsResultEntry,
        "wasi:keyvalue/cache.future-result": super::durable_host::keyvalue::caching::CacheFutureResultEntry,
        "wasi:keyvalue/cache.future-get-or-set-result": super::durable_host::keyvalue::caching::CacheFutureGetOrSetResultEntry,
        "wasi:keyvalue/cache.vacancy": super::durable_host::keyvalue::caching::CacheVacancyEntry,
        "golem:agent/common": golem_common::schema::agent::bindings::golem::agent::common,
        "golem:api/retry": golem_common::schema::agent::bindings::golem::api::retry,
        "golem:api/retry-scope.retry-policy-scope": super::durable_host::golem::retry_scope::RetryPolicyScopeEntry,
        "golem:api/context.span": super::durable_host::golem::invocation_context_api::SpanEntry,
        "golem:api/context.invocation-context": super::durable_host::golem::invocation_context_api::InvocationContextEntry,
        "golem:api/host.get-agents": super::durable_host::golem::v1x::GetAgentsEntry,
        "golem:api/host.get-promise-result": super::durable_host::golem::v1x::GetPromiseResultEntry,
        "golem:api/oplog.get-oplog": super::durable_host::golem::v1x::GetOplogReader,
        "golem:api/oplog.search-oplog": super::durable_host::golem::v1x::SearchOplogReader,
        "golem:durability/durability.live-custom-durable-invocation": super::durable_host::durability::LiveCustomDurableInvocation,
        "golem:durability/durability.custom-invocation-context": super::durable_host::durability::CustomInvocationContextSnapshot,
        "golem:core/types@2.0.0": golem_schema::schema::wit::wire,
        "golem:agent/host.wasm-rpc": super::durable_host::rpc::WasmRpcEntry,
        "golem:agent/host.invocation": super::durable_host::rpc::InvocationEntry,
        "golem:agent/durable-streams.durable-stream-reader": super::durable_host::external_durable_stream::DurableStreamReaderEntry,
        "golem:agent/durable-streams.durable-stream-writer": super::durable_host::external_durable_stream::DurableStreamWriterEntry,
        "golem:tool/common": golem_schema::schema::tool::wit::wire,
        "golem:tool/host.tool-stdin-writer": super::durable_host::tool::ToolStdinWriterEntry,
        "golem:tool/host.tool-stdin": super::durable_host::tool::ToolStdinEntry,
        "golem:tool/host.tool-stdin-closed": super::durable_host::tool::ToolStdinClosedEntry,
        "golem:tool/host.tool-output": super::durable_host::tool::ToolOutputEntry,
        "golem:tool/streams.tool-output-writer": super::durable_host::tool::ToolOutputWriterEntry,
        "golem:tool/host.tool-rpc": super::durable_host::tool::ToolRpcEntry,
        "golem:tool/host.future-invoke-result": super::durable_host::tool::FutureInvokeResultEntry,
        "golem:tool/underlying.underlying-tool": super::durable_host::tool::UnderlyingToolEntry,
        "golem:tool/underlying.underlying-invoke-result": super::durable_host::tool::UnderlyingInvokeResultEntry,
        // shared wasi dependencies of golem:rpc/wasm-rpc and golem:api/golem
        "wasi:clocks/system-clock": wasmtime_wasi::p3::bindings::clocks::system_clock,
        "golem:rdbms/ignite2.db-connection": super::durable_host::rdbms::ignite::Ignite2DbConnection,
        "golem:rdbms/ignite2.db-result-stream": super::durable_host::rdbms::ignite::DbResultStreamEntry,
        "golem:rdbms/ignite2.db-transaction": super::durable_host::rdbms::ignite::DbTransactionEntry,
        "golem:rdbms/mysql.db-connection": super::durable_host::rdbms::mysql::MysqlDbConnection,
        "golem:rdbms/mysql.db-result-stream": super::durable_host::rdbms::mysql::DbResultStreamEntry,
        "golem:rdbms/mysql.db-transaction": super::durable_host::rdbms::mysql::DbTransactionEntry,
        "golem:rdbms/postgres.db-connection": super::durable_host::rdbms::postgres::PostgresDbConnection,
        "golem:rdbms/postgres.db-result-stream": super::durable_host::rdbms::postgres::DbResultStreamEntry,
        "golem:rdbms/postgres.db-transaction": super::durable_host::rdbms::postgres::DbTransactionEntry,
        "golem:rdbms/postgres.lazy-db-column-type": super::durable_host::rdbms::postgres::LazyDbColumnTypeEntry,
        "golem:rdbms/postgres.lazy-db-value": super::durable_host::rdbms::postgres::LazyDbValueEntry,
        "golem:websocket/client.websocket-connection": super::durable_host::websocket::client::WebSocketConnectionEntry,
        "golem:quota/types.reservation": super::durable_host::quota::types::ReservationEntry,
    },
});

pub mod p2_monotonic_clock {
    wasmtime::component::bindgen!({
        path: r"../wit",
        world: "wasi:clocks/imports@0.2.6",
        imports: {
            "wasi:clocks/monotonic-clock.now": async | trappable,
            "wasi:clocks/monotonic-clock": concurrent | trappable,
            default: async | trappable,
        },
        require_store_data_send: true,
        anyhow: true,
        wasmtime_crate: ::wasmtime,
        with: {
            "wasi:io/poll@0.2.6": wasmtime_wasi::p2::bindings::io::poll,
            "wasi:clocks/wall-clock@0.2.6": wasmtime_wasi::p2::bindings::clocks::wall_clock,
        },
    });
}

/// Second bindgen for the oplog-processor plugin component shape. It generates
/// only the `golem:api/oplog-processor` export accessor (`call_process`); every
/// type its signature references is `with:`-mapped to the modules the primary
/// `golem` world bindgen already produced (or the same external crates), so no
/// host/value/identity binding is regenerated.
pub mod oplog_processor_plugin {
    wasmtime::component::bindgen!({
        path: r"../wit",
        world: "golem:api/oplog-processor-plugin",
        exports: { default: async },
        require_store_data_send: true,
        anyhow: true,
        wasmtime_crate: ::wasmtime,
        with: {
            "golem:core/types@2.0.0": golem_schema::schema::wit::wire,
            "golem:api/host": crate::preview2::golem::api1_5_0::host,
            "golem:api/oplog": crate::preview2::golem::api1_5_0::oplog,
            "golem:api/context": crate::preview2::golem::api1_5_0::context,
            "golem:api/retry": golem_common::schema::agent::bindings::golem::api::retry,
            "wasi:clocks/system-clock": wasmtime_wasi::p3::bindings::clocks::system_clock,
        },
    });
}

/// Typed export accessor for components implementing `golem:tool/guest`.
/// All imported interfaces and value types are mapped to the primary world bindings so a tool
/// sidecar uses exactly the same host implementations and resource table entries as an agent.
pub mod tool_guest {
    wasmtime::component::bindgen!({
        path: r"../wit",
        world: "golem:tool/tool-guest",
        imports: { default: async | trappable },
        exports: { default: async },
        require_store_data_send: true,
        anyhow: true,
        wasmtime_crate: ::wasmtime,
        with: {
            "golem:core/types@2.0.0": golem_schema::schema::wit::wire,
            "golem:agent/common@2.0.0": golem_common::schema::agent::bindings::golem::agent::common,
            "golem:agent/host@2.0.0": crate::preview2::golem::agent::host,
            "golem:api/host@1.5.0": crate::preview2::golem::api1_5_0::host,
            "golem:tool/common": golem_schema::schema::tool::wit::wire,
            "golem:tool/streams": crate::preview2::golem::tool::streams,
            "golem:tool/host": crate::preview2::golem::tool::host,
        },
    });
}

/// Typed export accessor for tool-middleware components. Imported interfaces and resources are
/// shared with the primary world so middleware executes against the owner's ordinary hosts.
pub mod tool_middleware_guest {
    wasmtime::component::bindgen!({
        path: r"../wit",
        world: "golem:tool/tool-middleware-runtime",
        imports: { default: async | trappable },
        exports: { default: async },
        require_store_data_send: true,
        anyhow: true,
        wasmtime_crate: ::wasmtime,
        with: {
            "golem:core/types@2.0.0": golem_schema::schema::wit::wire,
            "golem:agent/common@2.0.0": golem_common::schema::agent::bindings::golem::agent::common,
            "golem:agent/host@2.0.0": crate::preview2::golem::agent::host,
            "golem:api/host@1.5.0": crate::preview2::golem::api1_5_0::host,
            "golem:tool/common": golem_schema::schema::tool::wit::wire,
            "golem:tool/streams": crate::preview2::golem::tool::streams,
            "golem:tool/host": crate::preview2::golem::tool::host,
            "golem:tool/underlying": crate::preview2::golem::tool::underlying,
        },
    });
}

pub type InputStream = wasmtime_wasi::DynInputStream;
pub type OutputStream = wasmtime_wasi::DynOutputStream;

pub type Pollable = wasmtime_wasi::p2::bindings::io::poll::Pollable;

// reexports so that we don't have to change version numbers everywhere
pub use self::golem::api1_5_0 as golem_api_1_x;
pub use self::golem::durability as golem_durability;
pub use self::golem::quota as golem_quota;
pub use golem_common::schema::agent::bindings::golem::agent as golem_agent;
