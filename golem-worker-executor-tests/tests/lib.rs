// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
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

#![recursion_limit = "256"]

use crate::persistent_storage::PersistentStorage;
use golem_service_support::tracing::{TracingConfig, init_tracing_returning_provider};
use golem_worker_executor_test_utils::{
    LastUniqueId, LastUniqueIdOwner, PrecompiledComponent, WorkerExecutorTestDependencies,
    test_component,
};
use std::fmt::Debug;
use std::sync::{Arc, Once};
use test_r::{sequential_suite, tag_suite, test_dep};

pub mod active_agents;
pub mod agent;
pub mod agent_sdk_go;
pub mod agent_sdk_moonbit;
pub mod agent_sdk_ts;
pub mod api;
pub mod archive_footprint;
pub mod background_work;
mod blob_mutation_storage;
pub mod blobstore;
mod cancel_idiom;
mod cancel_rejection;
pub mod compatibility;
pub mod concurrent_delivery_order;
pub mod concurrent_runtime_events;
mod control_records;
mod creation_records;
pub mod custom_durability_scala;
mod custom_durability_support;
mod delayed_retry_waits;
pub mod durability;
pub mod durability_effect;
pub mod effect_permissions;
mod entity_fence_waits;
mod execution_observations;
pub mod external_durable_stream;
pub mod filesystem_inspection;
pub mod filesystem_snapshots;
pub mod fork;
pub mod fuel;
pub mod gc_heap;
pub mod hot_update;
pub mod http;
mod idle_admission;
pub mod ignite_service;
pub mod in_function_retry;
pub mod indexed_storage;
pub mod instance_layer;
pub mod invocation_context;
mod invocation_reads;
mod invocation_timings;
mod invocation_waits;
pub mod key_value_storage;
pub mod keyvalue;
pub mod mcp_stdout;
pub mod name_tables;
pub mod namespace_routed_key_value_storage;
pub mod never_live;
pub mod non_serial;
pub mod observability;
pub mod oplog_archive_schedule;
pub mod oplog_blob_archive;
pub mod oplog_metrics;
pub mod oplog_processor;
pub mod oplog_retained_start;
pub mod oplog_sweep;
pub mod oplog_unreadable;
pub mod owner_tool_isolation;
mod panic_watch;
pub mod permission_cards_scala;
mod persistent_storage;
pub mod rdbms_concurrent;
pub mod rdbms_guest;
pub mod rdbms_service;
pub mod readonly;
pub mod reentrancy;
pub mod resource_limits;
pub mod retry_lifecycle;
pub mod retry_policies;
pub mod revert;
pub mod revert_replay_tail;
pub mod rpc;
pub mod scalability;
pub mod scan_budget;
pub mod scheduled_durable;
pub mod scheduled_ephemeral;
pub mod scheduler_storage;
mod scheduler_waits;
pub mod scope_cards;
pub mod sdk_concurrency;
mod snapshot_save_logs;
pub mod socket_replay;
pub mod stale_writer;
pub mod suspension_races;
pub mod tool_discovery;
pub mod tool_runtime_bypass;
pub mod tool_streaming;
pub mod transactions;
mod unreadable_call_paths;
pub mod wasi;
mod webhooks_and_promises;
pub mod websocket;
pub mod worker_initialization;

test_r::enable!();

#[test_dep(scope = Shared, tagged_as = "durable_sqlite")]
fn durable_sqlite() -> Arc<PersistentStorage> {
    Arc::new(persistent_storage::PersistentStorage::Sqlite)
}

#[test_dep(scope = Shared, tagged_as = "durable_postgres")]
async fn durable_postgres() -> Arc<PersistentStorage> {
    let postgres = golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb::new(
        &uuid::Uuid::new_v4().to_string(),
        false,
    )
    .await;
    Arc::new(persistent_storage::PersistentStorage::Postgres(Box::new(
        postgres,
    )))
}

/// Build the schema-native invocation input carrier from already-encoded
/// parameter [`SchemaValue`](golem_common::schema::SchemaValue)s.
///
/// Used by the few tests that construct parameter values by hand (rather than
/// from `IntoSchema` Rust values via the `data_value!` macro). The invocation
/// DSL transmits only the encoded value tree — not the accompanying schema
/// graph — so a placeholder graph is attached to each element here.
pub fn raw_params(
    values: impl IntoIterator<Item = golem_common::schema::SchemaValue>,
) -> golem_common::schema::TypedSchemaValue {
    use golem_common::schema::{SchemaGraph, SchemaType, TypedSchemaValue, build_input_record};
    let elements = values
        .into_iter()
        .map(|value| {
            TypedSchemaValue::new(
                SchemaGraph {
                    defs: vec![],
                    root: SchemaType::bool(),
                },
                value,
            )
        })
        .collect();
    build_input_record(elements).expect("raw_params: build_input_record failed")
}

/// A fresh agent ID of type tag 7 in a fresh environment, for storage tests that need an agent
/// namespace no other test shares.
pub fn fresh_owned_agent_id() -> golem_common::model::OwnedAgentId {
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::type_id::TypeId;
    use golem_common::model::{AgentId, OwnedAgentId};
    OwnedAgentId::new(
        EnvironmentId::new(),
        &AgentId::random(TypeId::try_from(7u32).expect("7 is a valid type tag")),
    )
}

tag_suite!(api, group1);
tag_suite!(scheduled_durable, group1);
tag_suite!(scheduled_ephemeral, group1);
tag_suite!(retry_lifecycle, group1);
tag_suite!(worker_initialization, group1);
tag_suite!(blobstore, group1);
tag_suite!(keyvalue, group1);
tag_suite!(in_function_retry, in_function_retry);
tag_suite!(http, group1);
tag_suite!(external_durable_stream, group1);
tag_suite!(rdbms_concurrent, group1);
tag_suite!(rdbms_guest, group1);

tag_suite!(hot_update, group2);
tag_suite!(never_live, group2);
tag_suite!(instance_layer, group2);
tag_suite!(owner_tool_isolation, group2);
tag_suite!(active_agents, group2);
tag_suite!(transactions, group2);
tag_suite!(observability, group2);
tag_suite!(scan_budget, group2);
tag_suite!(retry_policies, group2);
tag_suite!(scope_cards, group2);

tag_suite!(rpc, group3);
tag_suite!(wasi, group3);
tag_suite!(socket_replay, group3);
tag_suite!(filesystem_inspection, group3);
tag_suite!(revert, group3);
tag_suite!(filesystem_snapshots, group3);

tag_suite!(websocket, group4);
tag_suite!(agent, group4);
tag_suite!(agent_sdk_ts, group4);
tag_suite!(agent_sdk_go, group4);
tag_suite!(agent_sdk_moonbit, group4);
tag_suite!(durability, group4);
tag_suite!(effect_permissions, group4);
tag_suite!(permission_cards_scala, group4);
tag_suite!(scalability, group4);
tag_suite!(readonly, group4);
tag_suite!(invocation_context, group4);
tag_suite!(background_work, group4);

tag_suite!(ignite_service, ignite_service);
tag_suite!(rdbms_service, rdbms_service);
tag_suite!(resource_limits, group1);
tag_suite!(oplog_metrics, group1);
tag_suite!(oplog_processor, group1);
tag_suite!(oplog_unreadable, group1);
tag_suite!(tool_discovery, group1);
tag_suite!(mcp_stdout, group1);
tag_suite!(suspension_races, group1);
tag_suite!(tool_runtime_bypass, group1);
tag_suite!(tool_streaming, tool_streaming);

sequential_suite!(key_value_storage);
sequential_suite!(namespace_routed_key_value_storage);
sequential_suite!(indexed_storage);
sequential_suite!(scheduler_storage);
sequential_suite!(oplog_blob_archive);
sequential_suite!(resource_limits);

#[derive(Debug)]
pub struct Tracing;

static TRACING_INIT: Once = Once::new();

fn test_observer_filter(
    predicate: impl Fn(&tracing::Metadata<'_>) -> bool + Send + Sync + 'static,
) -> impl tracing_subscriber::layer::Filter<tracing_subscriber::Registry> + Send + Sync {
    // An unbounded hint makes dependency TRACE arguments expensive even when output is filtered.
    tracing_subscriber::filter::filter_fn(move |metadata| {
        *metadata.level() <= tracing::Level::DEBUG && predicate(metadata)
    })
    .with_max_level_hint(tracing::level_filters::LevelFilter::DEBUG)
}

fn test_observer_layers()
-> Vec<Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>> {
    vec![
        snapshot_save_logs::layer(),
        invocation_timings::layer(),
        invocation_waits::layer(),
        scheduler_waits::layer(),
        entity_fence_waits::layer(),
        delayed_retry_waits::layer(),
        scope_cards::secret_egress::layer(),
    ]
}

impl Tracing {
    pub fn init() -> Self {
        TRACING_INIT.call_once(|| {
            let mut directives = golem_service_support::tracing::directive::default_deps();
            // The timing observer includes these boundaries in the selected probe's report.
            // Do not print every oplog append of every other integration test.
            directives.push(
                "golem_worker_executor_test_utils::oplog_timing=off"
                    .parse()
                    .unwrap(),
            );
            let _ = init_tracing_returning_provider(
                &TracingConfig::test_pretty_without_time("worker-executor-tests")
                    .with_env_overrides(),
                golem_service_support::tracing::filter::for_all_outputs::debug_env_with_directives(
                    directives,
                ),
                test_observer_layers(),
            );
        });
        Self
    }
}

#[test_dep(scope = PerWorker)]
pub fn tracing() -> Tracing {
    Tracing::init()
}

// `WorkerExecutorTestDependencies` is a Hosted dep so workers
// can run in parallel under capture without each spawning its own Redis,
// TempDirs, and component cache. The parent constructs once and ships a
// descriptor; each worker reconstructs an equivalent struct that attaches
// to the parent's resources via `HostedDep::from_descriptor`.
//
// Hosted owner constructors cannot depend on other test_deps, so we drop
// the `&Tracing` parameter here. Tracing remains a separate PerWorker
// dep installed inside each worker subprocess.
#[test_dep(scope = Hosted)]
pub async fn test_dependencies() -> WorkerExecutorTestDependencies {
    WorkerExecutorTestDependencies::new().await
}

// Globally unique id allocator served by a single AtomicU64 in the
// parent process. Workers receive a `LastUniqueId` stub that round-trips
// each `next()` call to the parent — no per-worker partitioning, no
// `u16` saturation risk, and uniqueness holds across the whole suite
// regardless of `--test-threads`.
#[test_dep(scope = HostedRpc, stub = LastUniqueId)]
pub fn last_unique_id_owner() -> LastUniqueIdOwner {
    LastUniqueIdOwner::new()
}

// Pre-compiled test components - these warm the analysis cache during
// test-r dependency initialization so that tests don't pay the cold
// compilation cost of `extract_agent_types`.

test_component!(
    host_api_tests,
    "host_api_tests",
    "golem_it_host_api_tests_release",
    "golem-it:host-api-tests"
);
test_component!(
    agent_rpc,
    "agent_rpc",
    "golem_it_agent_rpc",
    "golem-it:agent-rpc"
);
test_component!(
    agent_rpc_rust,
    "agent_rpc_rust",
    "golem_it_agent_rpc_rust_release",
    "golem-it:agent-rpc-rust"
);
test_component!(
    external_durable_streams,
    "external_durable_streams",
    "golem_it_external_durable_streams_release",
    "golem-it:external-durable-streams"
);
test_component!(
    agent_rpc_rust_as_resolve_target,
    "agent_rpc_rust_as_resolve_target",
    "golem_it_agent_rpc_rust_release",
    "component-resolve-target"
);
test_component!(
    tool_streaming_rust_provider,
    "tool_streaming_rust_provider",
    "golem_it_tool_streaming_rust_provider_release",
    "golem-it:tool-streaming-rust-provider"
);
test_component!(
    tool_streaming_rust_caller,
    "tool_streaming_rust_caller",
    "golem_it_tool_streaming_rust_caller_release",
    "golem-it:tool-streaming-rust-caller"
);
test_component!(
    rate_limit_middleware,
    "rate_limit_middleware",
    "golem_it_tool_streaming_rate_limit_middleware_release",
    "golem-it:tool-streaming-rate-limit-middleware"
);
test_component!(
    tool_runtime_bypass_owner,
    "tool_runtime_bypass_owner",
    "golem_it_tool_runtime_bypass_owner_release",
    "golem-it:tool-runtime-bypass-owner"
);
test_component!(
    tool_runtime_bypass_provider,
    "tool_runtime_bypass_provider",
    "golem_it_tool_runtime_bypass_provider_release",
    "golem-it:tool-runtime-bypass-provider"
);
test_component!(
    filesystem_tools,
    "filesystem_tools",
    "../builtin-tools/filesystem-tools",
    "golem:filesystem-tools"
);
test_component!(
    audit_middleware,
    "audit_middleware",
    "golem_audit_middleware_release",
    "golem:audit-middleware"
);
test_component!(
    javascript_tools,
    "javascript_tools",
    "../builtin-tools/javascript-tools",
    "golem:javascript-tools"
);
test_component!(
    typescript_tools,
    "typescript_tools",
    "../builtin-tools/typescript-tools",
    "golem:typescript-tools"
);
test_component!(python, "python", "../builtin-tools/python", "golem:python");
test_component!(bash, "bash", "../builtin-tools/bash", "golem:bash");
test_component!(
    git_tool,
    "git_tool",
    "../builtin-tools/git-tool",
    "golem:git-tool"
);
test_component!(
    git_network_probe,
    "git_network_probe",
    "golem_it_git_network_probe",
    "golem-it:git-network-probe"
);
test_component!(
    web_fetch,
    "web_fetch",
    "../builtin-tools/web-fetch",
    "golem:web-fetch"
);
test_component!(
    tool_streaming_ts_provider,
    "tool_streaming_ts_provider",
    "golem_it_tool_streaming_ts_provider",
    "golem-it:tool-streaming-ts-provider"
);
test_component!(
    tool_streaming_ts_caller,
    "tool_streaming_ts_caller",
    "golem_it_tool_streaming_ts_caller",
    "golem-it:tool-streaming-ts-caller"
);
test_component!(
    tool_streaming_scala,
    "tool_streaming_scala",
    "golem_it_tool_streaming_scala",
    "scala:examples"
);
test_component!(
    tool_streaming_moonbit,
    "tool_streaming_moonbit",
    "golem_it_tool_streaming_moonbit",
    "golem:moonbit-examples"
);
test_component!(
    tool_streaming_moonbit_lifecycle_gol40,
    "tool_streaming_moonbit_lifecycle_gol40",
    "golem_it_tool_streaming_moonbit_lifecycle_gol40",
    "golem:moonbit-lifecycle-gol40"
);
test_component!(
    tool_streaming_effect_provider,
    "tool_streaming_effect_provider",
    "golem_it_tool_streaming_effect_provider",
    "golem-it:tool-streaming-effect-provider"
);
test_component!(
    tool_streaming_effect_caller,
    "tool_streaming_effect_caller",
    "golem_it_tool_streaming_effect_caller",
    "golem-it:tool-streaming-effect-caller"
);
test_component!(
    tool_streaming_go_provider,
    "tool_streaming_go_provider",
    "golem_it_tool_streaming_go_provider",
    "golem-it:tool-streaming-go-provider"
);
test_component!(
    tool_streaming_go_caller,
    "tool_streaming_go_caller",
    "golem_it_tool_streaming_go_caller",
    "golem-it:tool-streaming-go-caller"
);
test_component!(
    permissions_effect,
    "permissions_effect",
    "golem_it_permissions_effect",
    "golem-it:permissions-effect"
);
test_component!(
    custom_durability_effect,
    "custom_durability_effect",
    "golem_it_custom_durability_effect",
    "golem-it:custom-durability-effect"
);
test_component!(
    snapshot_sqlite_effect,
    "snapshot_sqlite_effect",
    "golem_it_snapshot_sqlite_effect",
    "golem-it:snapshot-sqlite-effect"
);
test_component!(
    http_update_effect,
    "http_update_effect",
    "golem_it_http_update_effect_baseline",
    "golem-it:http-update-effect-baseline"
);
test_component!(
    agent_counters,
    "agent_counters",
    "it_agent_counters_release",
    "it:agent-counters"
);
test_component!(
    agent_sdk_rust,
    "agent_sdk_rust",
    "golem_it_agent_sdk_rust_release",
    "golem-it:agent-sdk-rust"
);
test_component!(
    static_config_scala,
    "static_config_scala",
    "golem_it_static_config_scala",
    "scala:static-config"
);
test_component!(
    agent_config_moonbit,
    "agent_config_moonbit",
    "golem_it_agent_config_moonbit",
    "golem-it:agent-config-moonbit"
);
test_component!(
    http_tests,
    "http_tests",
    "golem_it_http_tests_release",
    "golem-it:http-tests"
);
test_component!(
    constructor_parameter_echo,
    "constructor_parameter_echo",
    "golem_it_constructor_parameter_echo",
    "golem-it:constructor-parameter-echo"
);
test_component!(
    constructor_parameter_echo_unnamed,
    "constructor_parameter_echo_unnamed",
    "golem_it_constructor_parameter_echo",
    "golem_it_constructor_parameter_echo"
);
test_component!(
    agent_initializer,
    "agent_initializer",
    "it_agent_initializer_release",
    "it:agent-initializer"
);
test_component!(
    agent_update_v1,
    "agent_update_v1",
    "it_agent_update_v1_release",
    "it:agent-update"
);
test_component!(
    snapshot_decline,
    "snapshot_decline",
    "snapshot_decline_release",
    "snapshot:decline"
);
test_component!(
    agent_update_v2,
    "agent_update_v2",
    "it_agent_update_v2_release",
    "it:agent-update"
);
test_component!(
    agent_update_v3,
    "agent_update_v3",
    "it_agent_update_v3_release",
    "it:agent-update"
);
test_component!(
    initial_file_system,
    "initial_file_system",
    "it_initial_file_system_release",
    "golem-it:initial-file-system"
);
test_component!(
    large_dynamic_memory,
    "large_dynamic_memory",
    "scalability_large_dynamic_memory_release",
    "scalability:large-dynamic-memory"
);
test_component!(
    gc_heap,
    "gc_heap",
    "golem_it_gc_heap_release",
    "golem-it:gc-heap"
);
test_component!(
    gc_initializer,
    "gc_initializer",
    "golem_it_gc_initializer_release",
    "golem-it:gc-heap"
);
test_component!(
    large_initial_memory,
    "large_initial_memory",
    "scalability_large_initial_memory_release",
    "scalability:large-initial-memory"
);
test_component!(
    agent_sdk_ts,
    "agent_sdk_ts",
    "golem_it_agent_sdk_ts",
    "golem-it:agent-sdk-ts"
);
test_component!(
    agent_sdk_go,
    "agent_sdk_go",
    "golem_it_agent_sdk_go",
    "golem-it:agent-sdk-go"
);
test_component!(
    agent_sdk_moonbit,
    "agent_sdk_moonbit",
    "golem_it_agent_sdk_moonbit",
    "golem-it:agent-sdk-moonbit"
);
test_component!(
    agent_sdk_moonbit_gc,
    "agent_sdk_moonbit_gc",
    "golem_it_agent_sdk_moonbit_gc",
    "golem-it:agent-sdk-moonbit"
);
test_component!(
    agent_sdk_effect,
    "agent_sdk_effect",
    "golem_it_agent_sdk_effect",
    "golem-it:agent-sdk-effect"
);
test_component!(
    agent_sdk_scala,
    "agent_sdk_scala",
    "golem_it_agent_sdk_scala",
    "golem-it:agent-sdk-scala"
);
