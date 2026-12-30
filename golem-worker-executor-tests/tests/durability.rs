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

use crate::Tracing;
use crate::filesystem_snapshots::{InvocationShape, invocation_shape};
use anyhow::anyhow;
use axum::Router;
use axum::extract::Query;
use axum::routing::{any, get};
use futures::StreamExt as _;
use golem_api_grpc::proto::golem::worker::{LogEvent, OplogEntryWithIndex};
use golem_api_grpc::proto::golem::workerexecutor::v1::{GetOplogRequest, get_oplog_response};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentConfigEntryDto, ParsedAgentKey, SnapshotKind};
use golem_common::model::caller::ClaimVisibility;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::SnapshotParams;
use golem_common::model::oplog::{
    AgentError, DurableInvocationId, OplogEntry, OplogIndex, OplogPayload, PublicAgentInvocation,
    PublicOplogEntry, PublicOplogEntryWithIndex, PublicOplogPageEntry, PublicRuntimeImage,
    PublicSnapshotData, PublicSnapshotState, RuntimeImageBase, RuntimeImageBinding,
    RuntimeImageOpenEntries, SnapshotState,
};
use golem_common::model::{AgentEvent, AgentStatus, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{
    AgentResult, CALL_TIMEOUT, SETTLE_TIMEOUT, TestDsl, WorkerLogEventStream, within,
};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, OplogRules, OplogShape, OplogView};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, assert_snapshot_recovery_loaded,
    assert_worker_error, start, start_with_snapshot_policy,
};
use pretty_assertions::assert_eq;
use prost::Message;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{Notify, Semaphore};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("snapshot_decline")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long a test waits for automatic snapshots and for snapshot recovery events.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an agent to reach a status.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits at a gate that a custom durable operation of the guest must reach.
const CUSTOM_GATE_TIMEOUT: Duration = Duration::from_secs(20);

const EVERY_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 1 };
const EVERY_SECOND_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };
const SNAPSHOT_TEST_INVOCATIONS: usize = 10;
/// The value in the payload of the runtime image that the restart test records: no invocation
/// of the probe reaches it.
const RUNTIME_IMAGE_PROBE_VALUE: u64 = 99;
/// The period of the periodic snapshot policy in the idle-period tests.
const SHORT_SNAPSHOT_PERIOD: Duration = Duration::from_millis(500);
/// A wait several snapshot periods long, after which no further periodic snapshot is due.
const IDLE: Duration = Duration::from_secs(4);

const HTTP_SEND: &str = "http::client::send";
const CONSUME_BODY: &str = "http::types::response::consume-body";

/// The query of the HTTP callbacks of the custom durability agent.
#[derive(Deserialize)]
struct Payload {
    payload: String,
}

/// The payloads that the HTTP stub received, in arrival order.
#[derive(Clone, Default)]
struct CallbackHistory(Arc<Mutex<Vec<String>>>);

impl CallbackHistory {
    fn record(&self, entry: impl Into<String>) {
        self.0.lock().unwrap().push(entry.into());
    }

    fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// A started `CustomDurability` agent of the host API test component.
struct CustomDurabilityAgent {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// Stores `host_api_tests` and starts the `CustomDurability` agent `name`, which calls `server`.
async fn start_custom_durability_agent(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    name: &str,
    server: &LocalHttpServer,
) -> anyhow::Result<CustomDurabilityAgent> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("CustomDurability", name);
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), server.env(), Vec::new())
        .await?;
    Ok(CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    })
}

/// Whether `start` is a `Start` of `function_name` that has no durable invocation ID of its own.
fn is_root_call(start: &PublicOplogEntryWithIndex, function_name: &str) -> bool {
    matches!(
        &start.entry,
        PublicOplogEntry::Start(params)
            if params.function_name == function_name && params.invocation_id.is_none()
    )
}

/// Invokes `increment` on the agent `times` times, one after the other.
async fn increment(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    times: usize,
) -> anyhow::Result<()> {
    for _ in 0..times {
        executor
            .invoke_and_await_agent(component, agent_id, "increment", data_value!())
            .await?;
    }
    Ok(())
}

fn total_memory_growth(entries: &[PublicOplogEntryWithIndex]) -> u64 {
    entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::GrowMemory(params) => Some(params.delta),
            _ => None,
        })
        .sum()
}

/// The snapshot entries in the oplog of `agent_id`.
async fn snapshot_count(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<usize> {
    Ok(executor
        .get_oplog(agent_id, OplogIndex::INITIAL)
        .await?
        .snapshot_indexes()
        .len())
}

/// The number of `Snapshot` entries after the last `AgentInvocationFinished` entry of `oplog`.
fn snapshots_after_last_finished(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    let last_finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("the agent finished an invocation");
    oplog
        .snapshot_indexes()
        .into_iter()
        .filter(|index| *index > last_finished)
        .count()
}

/// A recovery that rejected the snapshot at `rejected` and then loaded the one at `loaded`.
#[derive(Debug, PartialEq)]
struct SnapshotFallback {
    rejected: OplogIndex,
    loaded: OplogIndex,
}

/// Waits for the log event that says why a periodic save wrote no snapshot, and gives its message.
/// The executor emits this message only for a failed save, which restarts the agent; a declined
/// save emits no event and continues.
pub(crate) async fn periodic_snapshot_save_failure(
    events: &mut UnboundedReceiver<LogEvent>,
) -> String {
    let message = within(SNAPSHOT_TIMEOUT, "the periodic save failure", async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::Log {
                context, message, ..
            }) = AgentEvent::try_from(event)
                && context == "save-snapshot"
            {
                return message;
            }
        }
        panic!("Worker event stream ended before the periodic save failure");
    })
    .await
    .expect("Timed out waiting for the periodic save failure");
    assert!(
        message.starts_with("Periodic snapshot save function failed: "),
        "the save must fail and restart the agent, not decline: {message}"
    );
    message
}

/// Expects the recovery to reject the snapshot at one index with `expected_error` and then to
/// load the snapshot at another index.
async fn snapshot_recovery_fell_back(
    events: &mut UnboundedReceiver<LogEvent>,
    expected_error: &str,
) -> SnapshotFallback {
    within(SNAPSHOT_TIMEOUT, "the snapshot recovery events", async {
        // The stream pulls one event at a time, and `next` stops at the first success, so it
        // consumes the events up to that success and no more.
        let fell_back = futures::stream::poll_fn(|context| events.poll_recv(context))
            .scan(None, |rejected: &mut Option<OplogIndex>, event| {
                let found = match AgentEvent::try_from(event) {
                    Ok(AgentEvent::SnapshotRecoveryFailed {
                        snapshot_index,
                        error,
                        ..
                    }) => {
                        assert!(
                            rejected.is_none(),
                            "Snapshot recovery from {snapshot_index} failed after an earlier failure: {error}"
                        );
                        assert!(
                            error.contains(expected_error),
                            "Snapshot recovery failed with unexpected error: {error}"
                        );
                        *rejected = Some(snapshot_index);
                        None
                    }
                    Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                        let rejected = rejected.unwrap_or_else(|| {
                            panic!(
                                "Snapshot recovery from {snapshot_index} succeeded before a failure"
                            )
                        });
                        Some(SnapshotFallback {
                            rejected,
                            loaded: snapshot_index,
                        })
                    }
                    _ => None,
                };
                std::future::ready(Some(found))
            })
            .filter_map(std::future::ready);
        std::pin::pin!(fell_back)
            .next()
            .await
            .unwrap_or_else(|| {
                panic!("Worker event stream ended before the snapshot recovery events")
            })
    })
    .await
    .expect("Timed out waiting for the snapshot recovery events")
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotLoadProbeStatus {
    value: u64,
    loaded_value: Option<u64>,
    origin: String,
    mode: String,
    agent_type: String,
    agent_id: Option<String>,
    config_marker: String,
    read_bytes: usize,
    constructor_calls_at_restore: u32,
    constructor_calls_now: u32,
    load_calls_now: u32,
}

/// An executor and the Rust SDK test component with a unique `SnapshotLoadProbe` config marker.
struct SnapshotLoadProbeFixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    config_marker: String,
}

async fn start_snapshot_load_probe(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    agent_sdk_rust: &PrecompiledComponent,
    snapshot_policy: SnapshotPolicy,
) -> anyhow::Result<SnapshotLoadProbeFixture> {
    let context = TestContext::new(last_unique_id);
    let config_marker = format!("snapshot-config-{}", context.redis_prefix());
    let executor = start_with_snapshot_policy(deps, &context, snapshot_policy).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .with_agent_config(
            "SnapshotLoadProbe",
            vec![AgentConfigEntryDto {
                path: vec!["marker".to_string()],
                value: serde_json::Value::String(config_marker.clone()).into(),
            }],
        )
        .store()
        .await?;
    Ok(SnapshotLoadProbeFixture {
        executor,
        component,
        config_marker,
    })
}

#[test]
#[tracing::instrument]
async fn custom_durability_1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(AtomicU32::new(0));
    let history = CallbackHistory::default();
    let route_history = history.clone();
    let route = Router::new().route(
        "/callback",
        get(move |query: Query<Payload>| async move {
            route_history.record(query.payload.clone());
            let result = format!(
                "{}-{}",
                response.fetch_add(1, Ordering::AcqRel),
                query.payload
            );
            tracing::info!("responding to callback: {result}");
            result
        }),
    );
    let http_server = LocalHttpServer::serve(route).await?;
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = start_custom_durability_agent(
        &executor,
        &context,
        host_api_tests,
        "custom-durability-1",
        &http_server,
    )
    .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "callback", data_value!("a"))
        .await?;

    // The live custom operation is one logical call, and its host calls are observational.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let logical_starts = oplog.starts_of("golem-it::test-callback");
    assert_eq!(
        logical_starts.len(),
        1,
        "one custom logical call is recorded"
    );
    let logical_start = logical_starts[0].oplog_index;
    assert!(!oplog.call(logical_start).ends.is_empty());
    let observational_starts = oplog.owned_starts(logical_start);
    assert!(
        !observational_starts.is_empty(),
        "host calls owned by the custom invocation are recorded as ordinary observational calls"
    );
    assert!(
        observational_starts.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::api::get_self_metadata"
        )),
        "every host effect initiated by the live custom invocation is observational; starts: {:#?}",
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params) => Some((
                    entry.oplog_index,
                    &params.function_name,
                    params.observational_owner,
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    // After a restart, replay keeps the completed call and the next call continues from it.
    let executor = executor.restart(Teardown::Drop).await?;
    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "callback", data_value!("b"))
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    drop(http_server);

    assert_eq!(result1.into_typed::<String>()?, "0-a");
    assert_eq!(result2.into_typed::<String>()?, "1-b");
    assert_eq!(history.entries(), ["a", "b"]);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn custom_durability_counter_ids_handle_nested_and_concurrent_no_input_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let response = Arc::new(AtomicU32::new(0));
    let history = CallbackHistory::default();

    let route_history = history.clone();
    let slow_recorded = Arc::new(Notify::new());
    let fast_counter_assigned = Arc::new(Notify::new());
    let route = Router::new().route(
        "/callback",
        any(move |Query(params): Query<Payload>| {
            let response = response.clone();
            let history = route_history.clone();
            let slow_recorded = slow_recorded.clone();
            let fast_counter_assigned = fast_counter_assigned.clone();
            async move {
                // Record slow first, but assign fast's response counter before slow's.
                if params.payload == "fast" {
                    slow_recorded.notified().await;
                }
                history.record(params.payload.clone());
                if params.payload == "slow" {
                    slow_recorded.notify_one();
                    fast_counter_assigned.notified().await;
                }
                let result = format!(
                    "{}-{}",
                    response.fetch_add(1, Ordering::AcqRel),
                    params.payload
                );
                if params.payload == "fast" {
                    fast_counter_assigned.notify_one();
                }
                result
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = start_custom_durability_agent(
        &executor,
        &context,
        host_api_tests,
        "counter-invocation-ids",
        &server,
    )
    .await?;

    let nested = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &agent_id,
            "nested_no_input",
            data_value!(),
        )
        .await?;
    assert_eq!(nested, vec!["0-nested", "1-root-sibling"]);

    let concurrent = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &agent_id,
            "concurrent_no_input",
            data_value!(),
        )
        .await?;

    // Concurrent siblings share the anchor of their agent invocation and own their effects.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let concurrent_anchor = oplog
        .method_starts("concurrent_no_input")
        .first()
        .expect("concurrent agent invocation")
        .oplog_index;
    let mut concurrent_starts: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem-it::test-generator"
                    && params
                        .invocation_id
                        .is_some_and(|id| id.anchor == concurrent_anchor) =>
            {
                Some((entry.oplog_index, params))
            }
            _ => None,
        })
        .collect();
    concurrent_starts.sort_by_key(|(_, params)| params.invocation_id.unwrap().ordinal);
    assert_eq!(
        concurrent_starts.len(),
        2,
        "both concurrent custom invocations must share the agent invocation anchor"
    );
    for (ordinal, (start_index, params)) in concurrent_starts.iter().enumerate() {
        assert_eq!(
            params.parent_start_index, None,
            "concurrent calls are siblings"
        );
        assert_eq!(params.invocation_id.unwrap().ordinal, ordinal as u64);
        for function_name in [HTTP_SEND, CONSUME_BODY] {
            let effects: Vec<_> = oplog
                .owned_starts(*start_index)
                .into_iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(effect) if effect.function_name == function_name => {
                        Some(effect)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                effects.len(),
                1,
                "each sibling owns its own {function_name}"
            );
            assert!(effects.iter().all(|effect| effect.invocation_id.is_none()));
        }
    }
    assert_eq!(
        concurrent,
        vec!["3-slow", "2-fast"],
        "the slow call starts first but completes after its identical sibling"
    );

    // Every custom Start has a unique invocation ID, and the nested one has its parent.
    let custom_starts: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem-it::test-generator"
                    || params.function_name == "golem-it::test-generator-parent" =>
            {
                Some((
                    entry.oplog_index,
                    params.parent_start_index,
                    params.invocation_id,
                ))
            }
            _ => None,
        })
        .collect();
    assert_eq!(custom_starts.len(), 5);
    assert!(custom_starts.iter().all(|(_, _, id)| id.is_some()));
    let unique_ids: HashSet<_> = custom_starts
        .iter()
        .map(|(_, _, id)| id.expect("custom Start invocation ID"))
        .collect();
    assert_eq!(unique_ids.len(), custom_starts.len());
    let outer_start = custom_starts
        .iter()
        .find(|(_, parent, _)| parent.is_none())
        .expect("outer custom Start")
        .0;
    assert!(
        custom_starts
            .iter()
            .any(|(_, parent, _)| *parent == Some(outer_start)),
        "the nested generator has the outer custom invocation as its call-tree parent"
    );

    // Recovery replays the completed calls without repeating their effects.
    assert_eq!(
        history.entries(),
        ["nested", "root-sibling", "slow", "fast"]
    );
    executor.simulated_crash(&worker_id).await?;
    let after_recovery = executor
        .invoke_and_await_typed::<String>(&component, &agent_id, "callback", data_value!("after"))
        .await?;
    assert_eq!(after_recovery, "4-after");
    assert_eq!(
        history.entries(),
        ["nested", "root-sibling", "slow", "fast", "after"],
        "replay must not re-execute nested or concurrent generator effects"
    );

    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn custom_durability_cancelled_finish_drops_result_in_its_scope_when_the_finish_is_fallible(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    cancelled_finish_drops_result_in_its_scope(last_unique_id, deps, host_api_tests, true).await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn custom_durability_cancelled_finish_drops_result_in_its_scope_when_the_finish_is_infallible(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    cancelled_finish_drops_result_in_its_scope(last_unique_id, deps, host_api_tests, false).await
}

async fn cancelled_finish_drops_result_in_its_scope(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    fallible: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let history = CallbackHistory::default();
    let cancel = Arc::new(Semaphore::new(0));
    let route_history = history.clone();
    let route_cancel = cancel.clone();
    let routes = Router::new()
        .route(
            "/cancel",
            any(move || {
                let cancel = route_cancel.clone();
                async move {
                    cancel.acquire().await.unwrap().forget();
                    "cancelled"
                }
            }),
        )
        .route(
            "/callback",
            any(move |Query(params): Query<Payload>| {
                let history = route_history.clone();
                async move {
                    history.record(params.payload.clone());
                    params.payload
                }
            }),
        );
    let server = LocalHttpServer::serve(routes).await?;
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = start_custom_durability_agent(
        &executor,
        &context,
        host_api_tests,
        &format!("cancel-result-{fallible}"),
        &server,
    )
    .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "warmup_environment", data_value!())
        .await?;

    // Hold the delivery of the accepted custom End while the guest cancels the operation.
    let mut events = executor.capture_output(&worker_id).await?;
    let (accepted, release) = executor.gate_next_oplog_function_end(
        &worker_id.agent_id,
        HostFunctionName::Custom("golem-it::cancel-result".to_string()),
        false,
    );
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "cancel_pending_result",
        data_value!(fallible),
    );
    within(CUSTOM_GATE_TIMEOUT, "custom End acceptance", accepted).await??;
    // End is accepted, but finish cannot deliver before its receipt is released.
    cancel.add_permits(1);
    // Logging does not drain oplog appends. The destructor's HTTP call does, so its
    // effect must wait until the accepted finish receipt is released below.
    within(CALL_TIMEOUT, "undelivered result destruction", async {
        while let Some(event) = events.recv().await {
            if matches!(AgentEvent::try_from(event), Ok(AgentEvent::Log { message, .. })
                if message.ends_with("dropping undelivered custom result"))
            {
                return;
            }
        }
        panic!("event stream ended before result destruction");
    })
    .await?;
    release.send(()).unwrap();
    invocation.await??;

    // The undelivered result is dropped in the custom scope, and the completion is discarded.
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let custom_start = entries
        .starts_of("golem-it::cancel-result")
        .first()
        .expect("custom operation began")
        .oplog_index;
    assert_eq!(
        entries
            .owned_starts(custom_start)
            .into_iter()
            .filter(|entry| is_root_call(entry, HTTP_SEND))
            .count(),
        1,
        "undelivered result destructor retains its custom scope"
    );
    let custom_call = entries.call(custom_start);
    assert_eq!(custom_call.ends.len(), 1);
    assert!(!custom_call.discards.is_empty());

    // Reconstruction does not repeat the destructor effect.
    executor.simulated_crash(&worker_id).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<String>(
                &component,
                &agent_id,
                "callback",
                data_value!("fresh")
            )
            .await?,
        "fresh"
    );
    assert_eq!(
        history.entries(),
        ["result-drop", "after-cancel", "fresh"],
        "reconstruction neither repeats the destructor effect nor loses the later root call"
    );
    drop(server);
    Ok(())
}

/// The agent of the partial concurrent recovery test, with the gates of its HTTP stub.
struct PartialRecovery {
    executor: TestWorkerExecutor,
    agent: CustomDurabilityAgent,
    history: CallbackHistory,
    /// Notified when the guest sends `/release`, after its first custom operation finished.
    checkpoint: Arc<Notify>,
    /// Holds the second callback and `/release` until it is closed.
    resume: Arc<Semaphore>,
    server: LocalHttpServer,
}

async fn start_partial_recovery(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<PartialRecovery> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let history = CallbackHistory::default();
    let second_arrived = Arc::new(Notify::new());
    let checkpoint = Arc::new(Notify::new());
    let resume = Arc::new(Semaphore::new(0));

    let route_history = history.clone();
    let callback_resume = resume.clone();
    let release_resume = resume.clone();
    let route_checkpoint = checkpoint.clone();
    let route = Router::new()
        .route(
            "/callback",
            any(move |Query(params): Query<Payload>| {
                let history = route_history.clone();
                let arrived = second_arrived.clone();
                let resume = callback_resume.clone();
                async move {
                    history.record(params.payload.clone());
                    match params.payload.as_str() {
                        "first" => arrived.notified().await,
                        "second" => {
                            arrived.notify_one();
                            let _ = resume.acquire().await;
                        }
                        _ => {}
                    }
                    params.payload
                }
            }),
        )
        .route(
            "/release",
            any(move || {
                let checkpoint = route_checkpoint.clone();
                let resume = release_resume.clone();
                async move {
                    // The guest sends this only after finishing the first custom operation.
                    checkpoint.notify_one();
                    let _ = resume.acquire().await;
                    "released"
                }
            }),
        );
    let server = LocalHttpServer::serve(route).await?;
    let agent = start_custom_durability_agent(
        &executor,
        &context,
        host_api_tests,
        "partial-concurrent-recovery",
        &server,
    )
    .await?;
    Ok(PartialRecovery {
        executor,
        agent,
        history,
        checkpoint,
        resume,
        server,
    })
}

/// A root custom operation of an agent invocation.
#[derive(Debug, PartialEq)]
struct GeneratorRoot {
    start: OplogIndex,
    id: DurableInvocationId,
}

/// The root `golem-it::test-generator` operations of the agent invocation at `anchor`, in
/// ordinal order. Each must have no call-tree parent.
fn generator_roots(
    entries: &[PublicOplogEntryWithIndex],
    anchor: OplogIndex,
) -> Vec<GeneratorRoot> {
    let mut roots = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem-it::test-generator"
                    && params.invocation_id.is_some_and(|id| id.anchor == anchor) =>
            {
                assert_eq!(params.parent_start_index, None);
                Some(GeneratorRoot {
                    start: entry.oplog_index,
                    id: params.invocation_id.unwrap(),
                })
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    roots.sort_by_key(|root| root.id.ordinal);
    roots
}

/// The oplog positions of `concurrent_first_finishes` when the crash comes.
struct SiblingsBeforeCrash {
    anchor: OplogIndex,
    siblings: Vec<GeneratorRoot>,
    release_send: OplogIndex,
    release_send_invocation_id: Option<DurableInvocationId>,
}

/// Waits until the first sibling finished and the guest sent `/release`, then checks that the
/// first sibling has its End and the second sibling and the release request have none.
async fn siblings_after_first_finishes(
    fixture: &PartialRecovery,
) -> anyhow::Result<SiblingsBeforeCrash> {
    let worker_id = &fixture.agent.worker_id;
    within(
        CUSTOM_GATE_TIMEOUT,
        "the release request after the first custom operation",
        fixture.checkpoint.notified(),
    )
    .await?;
    fixture.executor.commit_oplog(&worker_id.agent_id).await?;
    let before = fixture
        .executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?;
    let anchor = before
        .method_starts("concurrent_first_finishes")
        .first()
        .expect("concurrent invocation anchor")
        .oplog_index;
    let siblings = generator_roots(&before, anchor);
    assert_eq!(siblings.len(), 2);
    assert_eq!(siblings[0].id.ordinal, 0);
    assert_eq!(siblings[1].id.ordinal, 1);
    assert_eq!(before.call(siblings[0].start).ends.len(), 1);
    assert_eq!(before.call(siblings[1].start).ends.len(), 0);

    let release_send = before
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == HTTP_SEND
                    && params.invocation_id.is_some_and(|id| id.anchor == anchor) =>
            {
                Some((entry.oplog_index, params))
            }
            _ => None,
        })
        .expect("release request has started");
    assert_eq!(release_send.1.observational_owner, None);
    assert_eq!(release_send.1.invocation_id.unwrap().ordinal, 2);
    assert_eq!(release_send.1.parent_start_index, None);
    assert_eq!(before.call(release_send.0).ends.len(), 0);

    Ok(SiblingsBeforeCrash {
        anchor,
        siblings,
        release_send: release_send.0,
        release_send_invocation_id: release_send.1.invocation_id,
    })
}

/// Checks that recovery re-ran only the suspended sibling, completed every call under its
/// original Start and rolled nothing back.
async fn check_recovered_siblings(
    fixture: &PartialRecovery,
    before: &SiblingsBeforeCrash,
) -> anyhow::Result<()> {
    let effects = fixture.history.entries();
    assert_eq!(effects.iter().filter(|p| *p == "first").count(), 1);
    assert_eq!(effects.iter().filter(|p| *p == "second").count(), 2);

    let recovered = fixture
        .executor
        .get_oplog(&fixture.agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        generator_roots(&recovered, before.anchor),
        before.siblings,
        "recovery retains both logical identities"
    );
    for sibling in &before.siblings {
        assert_eq!(recovered.call(sibling.start).ends.len(), 1);
        assert!(
            recovered
                .owned_starts(sibling.start)
                .into_iter()
                .any(|entry| is_root_call(entry, HTTP_SEND))
        );
    }
    assert!(
        recovered
            .iter()
            .all(|entry| !matches!(&entry.entry, PublicOplogEntry::Revert(_))),
        "call-local recovery must not roll back sibling history"
    );

    let root_sends: Vec<_> = recovered
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == HTTP_SEND
                    && params
                        .invocation_id
                        .is_some_and(|id| id.anchor == before.anchor) =>
            {
                Some((entry.oplog_index, params))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        root_sends.len(),
        1,
        "the release request completes under its original Start"
    );
    assert_eq!(root_sends[0].0, before.release_send);
    assert_eq!(root_sends[0].1.observational_owner, None);
    assert_eq!(root_sends[0].1.parent_start_index, None);
    assert_eq!(
        root_sends[0].1.invocation_id,
        before.release_send_invocation_id
    );
    assert_eq!(recovered.call(root_sends[0].0).ends.len(), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn custom_durability_recovers_with_one_completed_and_one_suspended_sibling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_partial_recovery(deps, last_unique_id, host_api_tests).await?;
    let executor = &fixture.executor;
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = &fixture.agent;
    executor
        .invoke_and_await_agent(component, agent_id, "warmup_environment", data_value!())
        .await?;

    // Crash while the first sibling has finished and the second is suspended in its callback.
    let invocation = executor.spawn_invoke_and_await(
        component,
        agent_id,
        "concurrent_first_finishes",
        data_value!(),
    );
    let before_crash = siblings_after_first_finishes(&fixture).await?;
    executor.simulated_crash(worker_id).await?;
    // Closing the gate also releases requests from the discarded Store, if still connected.
    fixture.resume.close();

    assert_eq!(
        invocation.await??.into_typed::<Vec<String>>()?,
        vec!["first", "second"]
    );
    check_recovered_siblings(&fixture, &before_crash).await?;
    drop(fixture.server);
    Ok(())
}

/// The agent of the poll and drop scope test, with the history of its HTTP stub.
struct PollAndDrop {
    executor: TestWorkerExecutor,
    agent: CustomDurabilityAgent,
    history: CallbackHistory,
    server: LocalHttpServer,
}

async fn start_poll_and_drop(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<PollAndDrop> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let history = CallbackHistory::default();
    let second_arrived = Arc::new(Notify::new());
    let release_second = Arc::new(Notify::new());

    let route_history = history.clone();
    let release_history = history.clone();
    let release = release_second.clone();
    let route = Router::new()
        .route(
            "/callback",
            any(move |Query(params): Query<Payload>| {
                let history = route_history.clone();
                let arrived = second_arrived.clone();
                let release = release_second.clone();
                async move {
                    history.record(params.payload.clone());
                    match params.payload.as_str() {
                        "first" => arrived.notified().await,
                        "second" => {
                            arrived.notify_one();
                            release.notified().await;
                        }
                        _ => {}
                    }
                    params.payload
                }
            }),
        )
        .route(
            "/release",
            any(move || {
                let release = release.clone();
                let history = release_history.clone();
                async move {
                    history.record("release");
                    release.notify_one();
                    "released"
                }
            }),
        );
    let server = LocalHttpServer::serve(route).await?;
    let agent = start_custom_durability_agent(
        &executor,
        &context,
        host_api_tests,
        "poll-and-drop-scopes",
        &server,
    )
    .await?;
    Ok(PollAndDrop {
        executor,
        agent,
        history,
        server,
    })
}

/// Runs the two concurrent invocations and gives the custom Starts they recorded.
async fn run_concurrent_operations(fixture: &PollAndDrop) -> anyhow::Result<Vec<OplogIndex>> {
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = &fixture.agent;
    for (method, expected) in [
        ("concurrent_first_finishes", vec!["first", "second"]),
        ("concurrent_nested", vec!["nested", "nested"]),
    ] {
        let result = fixture
            .executor
            .invoke_and_await_typed::<Vec<String>>(component, agent_id, method, data_value!())
            .await?;
        assert_eq!(result, expected);
    }
    let before = fixture
        .executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?;
    Ok(before
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name.starts_with("golem-it::") => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect())
}

/// Checks that the replay of the completed concurrent invocations performed no HTTP effects and
/// appended no custom Starts.
async fn check_completed_replay(
    fixture: &PollAndDrop,
    starts_before: &[OplogIndex],
) -> anyhow::Result<()> {
    assert_eq!(
        fixture.history.entries().len(),
        6,
        "completed replay performs no HTTP effects"
    );
    let recovered = fixture
        .executor
        .get_oplog(&fixture.agent.worker_id, OplogIndex::INITIAL)
        .await?;
    let recovered_starts: Vec<_> = recovered
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name.starts_with("golem-it::")
                    && params.function_name != "golem-it::test-callback" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        recovered_starts, starts_before,
        "completed replay appends no custom Starts"
    );
    Ok(())
}

/// Runs `scope_lifecycle`, then checks the call trees, the scopes of the effects and the
/// terminals of every custom operation recorded so far.
async fn check_scope_lifecycle(fixture: &PollAndDrop) -> anyhow::Result<()> {
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = &fixture.agent;
    let lifecycle = fixture
        .executor
        .invoke_and_await_typed::<Vec<String>>(
            component,
            agent_id,
            "scope_lifecycle",
            data_value!(),
        )
        .await?;
    assert_eq!(
        lifecycle,
        vec!["prepared", "sibling", "ready-drop", "fresh"]
    );
    let mut effects = fixture.history.entries();
    effects.sort();
    assert_eq!(
        effects,
        [
            "after-restart",
            "cancel-drop",
            "first",
            "fresh",
            "nested",
            "nested",
            "ready-drop",
            "release",
            "second",
            "sibling"
        ]
    );

    let oplog = fixture
        .executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?;
    let anchor_for = |method: &str| {
        oplog
            .method_starts(method)
            .first()
            .expect("agent invocation anchor")
            .oplog_index
    };
    let roots_for = |anchor| {
        let mut roots = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name.starts_with("golem-it::")
                        && params.invocation_id.is_some_and(|id| id.anchor == anchor) =>
                {
                    Some((entry.oplog_index, params))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        roots.sort_by_key(|(_, params)| params.invocation_id.unwrap().ordinal);
        roots
    };
    let end_of = |start| oplog.call(start).ends.first().map(|end| end.oplog_index);
    let owned_root_calls = |owner: OplogIndex, function_name: &str| {
        oplog
            .owned_starts(owner)
            .into_iter()
            .filter(|entry| is_root_call(entry, function_name))
            .count()
    };

    // The concurrent roots are siblings in Start order.
    let adverse_anchor = anchor_for("concurrent_first_finishes");
    let adverse = roots_for(adverse_anchor);
    let nested = roots_for(anchor_for("concurrent_nested"));
    for roots in [&adverse, &nested] {
        assert_eq!(roots.len(), 2);
        for (ordinal, (_, params)) in roots.iter().enumerate() {
            assert_eq!(params.parent_start_index, None);
            assert_eq!(params.invocation_id.unwrap().ordinal, ordinal as u64);
        }
    }

    // The first-begun operation finishes first, and the release request comes between the two.
    assert!(
        end_of(adverse[0].0).unwrap() < end_of(adverse[1].0).unwrap(),
        "first-begun operation finishes while second is still held"
    );
    for (start, _) in &adverse {
        for name in [HTTP_SEND, CONSUME_BODY] {
            assert_eq!(owned_root_calls(*start, name), 1);
        }
    }
    let release_sends: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == HTTP_SEND
                    && params
                        .invocation_id
                        .is_some_and(|id| id.anchor == adverse_anchor) =>
            {
                Some((entry.oplog_index, params))
            }
            _ => None,
        })
        .collect();
    assert_eq!(release_sends.len(), 1);
    assert_eq!(release_sends[0].1.observational_owner, None);
    assert!(end_of(adverse[0].0).unwrap() < release_sends[0].0);
    assert!(release_sends[0].0 < end_of(adverse[1].0).unwrap());

    // Each nested root has one child, which owns its own effects.
    for (root, _) in &nested {
        let children: Vec<_> = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem-it::test-generator"
                        && params.parent_start_index == Some(*root) =>
                {
                    Some((entry.oplog_index, params))
                }
                _ => None,
            })
            .collect();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].1.invocation_id.unwrap().anchor, *root);
        assert_eq!(children[0].1.invocation_id.unwrap().ordinal, 0);
        for name in [HTTP_SEND, CONSUME_BODY] {
            assert_eq!(owned_root_calls(children[0].0, name), 1);
        }
    }

    // The scope lifecycle roots, their children, and the terminals of finished and dropped scopes.
    let lifecycle_roots = roots_for(anchor_for("scope_lifecycle"));
    assert_eq!(
        lifecycle_roots
            .iter()
            .map(|(_, params)| params.function_name.as_str())
            .collect::<Vec<_>>(),
        [
            "golem-it::prepared-parent",
            "golem-it::abandoned",
            "golem-it::drop-sibling",
            "golem-it::completed-body",
            "golem-it::test-generator"
        ]
    );
    for (ordinal, (_, params)) in lifecycle_roots.iter().enumerate() {
        assert_eq!(params.parent_start_index, None);
        assert_eq!(params.invocation_id.unwrap().ordinal, ordinal as u64);
    }
    for (name, parent, finished) in [
        ("prepared", lifecycle_roots[0].0, true),
        ("abandoned-child", lifecycle_roots[1].0, false),
        ("sync-child", lifecycle_roots[2].0, true),
    ] {
        let child = oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name == format!("golem-it::{name}") =>
                {
                    Some((entry.oplog_index, params))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(child.1.parent_start_index, Some(parent));
        assert_eq!(child.1.invocation_id.unwrap().anchor, parent);
        assert_eq!(child.1.invocation_id.unwrap().ordinal, 0);
        assert_eq!(end_of(child.0).is_some(), finished);
        if name == "abandoned-child" {
            assert_eq!(
                oplog
                    .owned_starts(child.0)
                    .into_iter()
                    .filter(|entry| matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(params) if params.function_name == HTTP_SEND
                    ))
                    .count(),
                1,
                "cancelled body destructor executes in the child's scope"
            );
        }
    }
    assert!(
        end_of(lifecycle_roots[1].0).is_none(),
        "unfinished drop writes no End"
    );
    assert!(oplog.starts_of("golem-it::unpolled").is_empty());
    let completed = lifecycle_roots[3].0;
    let destructor_effect = oplog
        .owned_starts(completed)
        .into_iter()
        .find(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == HTTP_SEND
            )
        })
        .expect("completed body destructor retains its custom scope")
        .oplog_index;
    assert!(destructor_effect < end_of(completed).unwrap());
    Ok(())
}

/// Installs an empty and a dropped invocation context snapshot, then checks the attribution of
/// the effects made around them.
async fn check_context_snapshots(fixture: &PollAndDrop) -> anyhow::Result<()> {
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = &fixture.agent;
    for mode in ["empty", "drop"] {
        fixture
            .executor
            .invoke_and_await_agent(component, agent_id, "context_probe", data_value!(mode))
            .await?;
    }
    let probes = fixture
        .executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?;

    // Installing the empty context clears the attribution, and reinstalling restores it.
    let empty_start = probes
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "context-probe-empty" => {
                Some((entry.oplog_index, params.invocation_id.unwrap().anchor))
            }
            _ => None,
        })
        .unwrap();
    let empty_effects: Vec<_> = probes
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == HTTP_SEND
                    && (params
                        .invocation_id
                        .is_some_and(|id| id.anchor == empty_start.1)
                        || params.observational_owner == Some(empty_start.0)) =>
            {
                Some(params)
            }
            _ => None,
        })
        .collect();
    assert_eq!(empty_effects.len(), 2);
    assert_eq!(
        empty_effects[0].observational_owner, None,
        "installing empty clears a nonempty context"
    );
    assert_eq!(
        empty_effects[1].observational_owner,
        Some(empty_start.0),
        "reinstalling the returned snapshot restores attribution"
    );

    // Dropping a snapshot leaves the live invocation open.
    let probe_start = probes
        .starts_of("context-probe")
        .first()
        .unwrap()
        .oplog_index;
    assert!(
        !probes.call(probe_start).ends.is_empty(),
        "dropping a snapshot does not close the live invocation"
    );
    assert!(
        probes
            .owned_starts(probe_start)
            .iter()
            .any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == HTTP_SEND
            ))
    );
    Ok(())
}

/// Checks that installing a stale, a stale ancestor or another invocation's context traps.
async fn check_invalid_context_installations(fixture: &PollAndDrop) -> anyhow::Result<()> {
    let component = &fixture.agent.component;
    for (name, mode, message) in [
        ("stale-context", "stale", "is no longer active"),
        ("stale-ancestor", "ancestor", "is no longer active"),
        (
            "cross-invocation-context",
            "cross",
            "belongs to another invocation",
        ),
    ] {
        let probe_agent = agent_key!("CustomDurability", name);
        fixture
            .executor
            .start_agent_with(
                &component.id,
                probe_agent.clone(),
                HashMap::new(),
                Vec::new(),
            )
            .await?;
        if mode == "cross" {
            fixture
                .executor
                .invoke_and_await_agent(
                    component,
                    &probe_agent,
                    "context_probe",
                    data_value!("save"),
                )
                .await?;
        }
        let error = fixture
            .executor
            .invoke_and_await_agent(component, &probe_agent, "context_probe", data_value!(mode))
            .await
            .expect_err("invalid snapshot installation must trap");
        assert_worker_error!(
            error,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::Unknown(details),
                ..
            } if details.contains(message),
            "the {name} installation traps with {message:?}"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn custom_durability_scopes_follow_poll_and_drop_execution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = start_poll_and_drop(deps, last_unique_id, host_api_tests).await?;
    let executor = &fixture.executor;
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = &fixture.agent;
    // The standard library's first environment read is a root durable call, too.
    executor
        .invoke_and_await_agent(component, agent_id, "warmup_environment", data_value!())
        .await?;

    // Completed concurrent invocations, then a crash.
    let starts_before = run_concurrent_operations(&fixture).await?;
    executor.simulated_crash(worker_id).await?;
    let after = executor
        .invoke_and_await_typed::<String>(
            component,
            agent_id,
            "callback",
            data_value!("after-restart"),
        )
        .await?;
    assert_eq!(after, "after-restart");
    check_completed_replay(&fixture, &starts_before).await?;

    check_scope_lifecycle(&fixture).await?;
    check_context_snapshots(&fixture).await?;
    check_invalid_context_installations(&fixture).await?;
    drop(fixture.server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn custom_durability_crash_mid_live_invocation_reexecutes_whole_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let history = CallbackHistory::default();
    let hold_first_callback = Arc::new(AtomicBool::new(true));
    let callback_arrived = Arc::new(Notify::new());
    let release_callback = Arc::new(Notify::new());

    let route_history = history.clone();
    let route_arrived = callback_arrived.clone();
    let route_release = release_callback.clone();
    let route_hold = hold_first_callback.clone();
    let probe_history = route_history.clone();
    let route = Router::new()
        .route(
            "/probe",
            get(move |Query(params): Query<Payload>| {
                probe_history.record(format!("probe:{}", params.payload));
                async { "probe" }
            }),
        )
        .route(
            "/callback",
            get(move |Query(params): Query<Payload>| {
                let history = route_history.clone();
                let arrived = route_arrived.clone();
                let release = route_release.clone();
                let hold = route_hold.clone();
                async move {
                    history.record(format!("callback:{}", params.payload));
                    if hold.swap(false, Ordering::SeqCst) {
                        arrived.notify_one();
                        release.notified().await;
                    }
                    format!("done-{}", params.payload)
                }
            }),
        );
    let server = LocalHttpServer::serve(route).await?;
    let CustomDurabilityAgent {
        component,
        agent_id,
        worker_id,
    } = start_custom_durability_agent(
        &executor,
        &context,
        host_api_tests,
        "custom-durability-mid-block",
        &server,
    )
    .await?;

    // Crash while the first callback of the custom operation is held.
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "callback_after_probe",
        data_value!("x"),
    );
    within(
        CUSTOM_GATE_TIMEOUT,
        "the first callback",
        callback_arrived.notified(),
    )
    .await?;
    executor.simulated_crash(&worker_id).await?;
    release_callback.notify_waiters();

    // Recovery re-executes the whole body of the live custom operation.
    let result = invocation.await??;
    assert_eq!(result.into_typed::<String>()?, "done-x");
    assert_eq!(
        history.entries(),
        ["probe:x", "callback:x", "probe:x", "callback:x"]
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let logical_starts = oplog.starts_of("golem-it::test-callback");
    assert_eq!(
        logical_starts.len(),
        1,
        "whole-block recovery keeps one logical custom invocation"
    );
    let logical_start = logical_starts[0].oplog_index;
    assert_eq!(
        oplog.call(logical_start).ends.len(),
        1,
        "the recovered custom invocation has one logical terminal"
    );
    assert!(
        oplog.owned_starts(logical_start).len() >= 2,
        "whole-block recovery keeps physical host calls observable as ordinary calls"
    );

    // Replay of the completed operation after a restart calls neither endpoint.
    let before_replay = history.entries().len();
    let executor = executor.restart(Teardown::Drop).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    assert_eq!(
        history.entries().len(),
        before_replay,
        "completed replay touches neither endpoint"
    );
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn immediate_recovery_does_not_duplicate_instantiation_memory_growth(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // A constructor of agent-counters grows the memory of this agent type by 16 pages. The
    // core initializer runs the constructors, so the growth happens while the component is
    // instantiated.
    const INSTANTIATION_GROWTH_BYTES: u64 = 16 * 65536;

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let control_id = agent_key!("Counter", "memory-growth-control");
    let control_worker_id = executor
        .start_agent(&component.id, control_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &control_id, "increment", data_value!())
        .await?;
    let control_bytes = executor
        .worker_memory_requirement(&control_worker_id)
        .await?;

    let agent_id = agent_key!("InstantiationGrowthCounter", "memory-growth-recovery");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    // The instantiation growth is recorded and counted in the memory requirement.
    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let growth_before = total_memory_growth(&before);
    assert!(
        growth_before > 0,
        "fixture must produce instantiation-time memory growth"
    );
    let canonical_bytes = executor.worker_memory_requirement(&worker_id).await?;
    assert!(
        canonical_bytes >= control_bytes + INSTANTIATION_GROWTH_BYTES,
        "the memory requirement must include the instantiation growth: control={control_bytes}, canonical={canonical_bytes}"
    );

    // Crash during a running invocation, so the recovery re-instantiates the component at once.
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "delayed_increment",
        data_value!(5_000u64),
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;
    executor.simulated_crash(&worker_id).await?;

    let recovered_result = invocation.await??;
    assert_eq!(
        recovered_result.into_typed::<u32>()?,
        2,
        "the interrupted invocation must complete after recovery without duplicating state"
    );
    let post_recovery_result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
        .await?;
    assert_eq!(
        post_recovery_result, 3,
        "the recovered worker must accept subsequent invocations"
    );

    // The recovery records no growth again and keeps the memory requirement.
    let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let growth_after = total_memory_growth(&after);
    assert_eq!(
        growth_after, growth_before,
        "immediate recovery must not persist instantiation growth again"
    );
    assert_eq!(
        executor.worker_memory_requirement(&worker_id).await?,
        canonical_bytes,
        "re-instantiation must preserve the canonical memory requirement"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn automatic_snapshot_disabled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::Disabled,
    )
    .await?;
    let agent_id = agent_key!("JsonSnapshotCounter", "disabled");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    increment(&executor, &component, &agent_id, SNAPSHOT_TEST_INVOCATIONS).await?;

    let snapshot_count = snapshot_count(&executor, &worker_id).await?;
    drop(executor);
    assert_eq!(
        snapshot_count, 0,
        "Expected no snapshots with disabled policy"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn automatic_snapshot_counts_across_residency_and_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::EveryNInvocation { count: 3 },
    )
    .await?;
    let agent_id = agent_key!("JsonSnapshotCounter", "every-third-across-restarts");
    // The constructor is the first completed invocation.
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .wait_for_oplog(
            &worker_id,
            STATUS_TIMEOUT,
            "the constructor to complete",
            |oplog| {
                oplog
                    .count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
                    == 1
            },
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    executor
        .interrupt_loaded_worker(
            &worker_id.agent_id,
            golem_common::model::InterruptKind::Suspend(golem_common::model::Timestamp::now_utc()),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, STATUS_TIMEOUT)
        .await?;
    within(STATUS_TIMEOUT, "the suspended agent to unload", async {
        while executor.worker_is_loaded(&worker_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    executor.resume(&worker_id, false).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
            .await?,
        1
    );
    assert_eq!(snapshot_count(&executor, &worker_id).await?, 0);

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
            .await?,
        2
    );
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SNAPSHOT_TIMEOUT)
        .await?;
    assert_eq!(snapshot_count(&executor, &worker_id).await?, 1);

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
            .await?,
        2
    );
    assert_snapshot_recovery_loaded(&mut events).await;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn automatic_snapshot_every_2nd_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let agent_id = agent_key!("JsonSnapshotCounter", "every-2nd");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Construction counts as an invocation; align subsequent snapshots with even increments.
    // This read also captures the state that the core initializer derived from its random seed
    // while the agent was created. The seed is recorded before the first snapshot, so recovery
    // from a snapshot must reproduce it by replaying the initializer's recorded host calls.
    let initializer_seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;

    increment(&executor, &component, &agent_id, SNAPSHOT_TEST_INVOCATIONS).await?;

    // A snapshot follows every second invocation, after the initializer's recorded calls.
    let expected_snapshot_count = 1 + SNAPSHOT_TEST_INVOCATIONS / 2;
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the automatic snapshots to be persisted",
            |oplog| oplog.snapshot_indexes().len() >= expected_snapshot_count,
        )
        .await?;
    assert!(
        oplog
            .iter()
            .take_while(|entry| !matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
            .any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == "monotonic_clock::now"
            )),
        "core initializer must record a clock call before the snapshot"
    );
    assert!(
        oplog
            .iter()
            .take_while(|entry| !matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
            .any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "random::insecure_seed::insecure_seed"
            )),
        "core initializer must record its random seed before the snapshot"
    );
    assert_eq!(
        oplog.snapshot_indexes().len(),
        expected_snapshot_count,
        "Expected a snapshot every 2 invocations"
    );

    // An odd invocation takes no snapshot.
    let tail = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
        .await?;
    assert_eq!(tail, 11);
    let oplog_with_tail = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog_with_tail.snapshot_indexes().last().copied(),
        oplog.snapshot_indexes().last().copied(),
        "The final increment must remain outside the last snapshot"
    );

    // Recovery loads the last snapshot and replays the increment after it.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result_after_restart = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(
        result_after_restart.into_typed::<u32>()?,
        11,
        "Counter should include the increment replayed after the automatic snapshot"
    );
    let initializer_seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    assert_eq!(
        initializer_seed_hash_after_restart, initializer_seed_hash,
        "snapshot recovery must replay the initializer's recorded random seed"
    );

    drop(executor);
    Ok(())
}

/// While recovery replays a bootstrap block, the core initializer may make only direct read
/// calls. An idempotency key that the initializer generated is a recorded write in the block, so
/// recovery rejects the periodic snapshot that names the block, and the start recovers by full
/// replay with the same initializer state.
#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn a_periodic_snapshot_whose_bootstrap_block_holds_a_write_is_rejected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_INVOCATION).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .with_env(
            "SnapshotCounter",
            vec![(
                "INITIALIZER_GENERATES_IDEMPOTENCY_KEY".to_string(),
                "1".to_string(),
            )],
        )
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "initializer-write");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initializer_seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    for expected in 1..=2 {
        let count = executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
            .await?;
        assert_eq!(count, expected);
    }

    // The newest snapshot names a bootstrap block that holds the generated idempotency key.
    let last_finished = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("the second increment has completed");
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the automatic snapshot of the second increment",
            |oplog| {
                oplog
                    .snapshot_indexes()
                    .last()
                    .is_some_and(|index| *index > last_finished)
            },
        )
        .await?;
    let newest_snapshot = oplog
        .iter()
        .rev()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
        .expect("the second increment should commit its automatic snapshot");
    let newest = newest_snapshot.oplog_index;
    let PublicOplogEntry::Snapshot(newest_params) = &newest_snapshot.entry else {
        unreachable!("the entry is a snapshot");
    };
    let bootstrap = newest_params
        .bootstrap
        .clone()
        .expect("the core initializer made durable calls");
    assert!(
        oplog.iter().any(|entry| bootstrap.contains(entry.oplog_index)
            && matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == "golem::api::generate_idempotency-key"
            )),
        "the bootstrap block {bootstrap} must hold the idempotency key that the core initializer generated"
    );

    // The restart rejects the newest snapshot and recovers the same state by full replay.
    let executor = executor.restart(Teardown::Drop).await?;
    let count_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    // The start stores the rejected records before it publishes readiness.
    let rejected = executor
        .rejected_automatic_snapshots(&worker_id.agent_id)
        .await?;
    let initializer_seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;

    assert!(
        rejected.contains(&newest),
        "recovery must reject the newest snapshot {newest}, but rejected {rejected:?}"
    );
    assert_eq!(count_after_restart, 2);
    assert_eq!(
        initializer_seed_hash_after_restart, initializer_seed_hash,
        "full replay must replay the initializer's recorded random seed"
    );

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn automatic_snapshot_periodic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const PERIOD: Duration = Duration::from_secs(2);
    const INVOCATION_GAP: Duration = Duration::from_millis(500);
    const FINAL_WAIT: Duration = Duration::from_secs(3);

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::Periodic { period: PERIOD },
    )
    .await?;
    let agent_id = agent_key!("JsonSnapshotCounter", "periodic");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    for _ in 0..SNAPSHOT_TEST_INVOCATIONS {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
        tokio::time::sleep(INVOCATION_GAP).await;
    }
    tokio::time::sleep(FINAL_WAIT).await;

    let snapshot_count = snapshot_count(&executor, &worker_id).await?;
    assert!(
        snapshot_count >= 1,
        "Expected at least 1 snapshot with periodic policy (every 2s over ~5s of invocations), got {snapshot_count}"
    );
    assert!(
        snapshot_count <= SNAPSHOT_TEST_INVOCATIONS,
        "Expected at most {SNAPSHOT_TEST_INVOCATIONS} snapshots, got {snapshot_count}"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result_after_restart = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(
        result_after_restart.into_typed::<u32>()?,
        SNAPSHOT_TEST_INVOCATIONS as u32,
        "Counter should be restored from the automatic snapshot after restart"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_periodic_skips_idle_and_read_only_periods(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::Periodic {
            period: SHORT_SNAPSHOT_PERIOD,
        },
    )
    .await?;
    let agent_id = agent_key!("JsonSnapshotCounter", "periodic-idle");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    increment(&executor, &component, &agent_id, 3).await?;
    tokio::time::sleep(IDLE).await;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        snapshots_after_last_finished(&oplog),
        1,
        "An idle agent takes one periodic snapshot after its last change, and no more"
    );

    for _ in 0..3 {
        let peeked = executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "peek", data_value!())
            .await?;
        assert_eq!(peeked, 3);
    }
    tokio::time::sleep(IDLE).await;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        snapshots_after_last_finished(&oplog),
        0,
        "Read-only invocations do not change the state, so they need no periodic snapshot"
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    tokio::time::sleep(IDLE).await;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        snapshots_after_last_finished(&oplog),
        1,
        "A change after an idle time takes one periodic snapshot again"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_periodic_takes_pending_snapshot_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The first executor takes no snapshot, so the restart comes before the snapshot of the
    // increments.
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::Disabled,
    )
    .await?;
    let agent_id = agent_key!("JsonSnapshotCounter", "periodic-restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    increment(&executor, &component, &agent_id, 3).await?;

    // The restart changes the snapshot policy, so it starts the new executor explicitly.
    drop(executor);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::Periodic {
            period: SHORT_SNAPSHOT_PERIOD,
        },
    )
    .await?;
    for _ in 0..3 {
        let peeked = executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "peek", data_value!())
            .await?;
        assert_eq!(peeked, 3);
    }
    tokio::time::sleep(IDLE).await;
    // The period has passed when the agent starts again, so the snapshot can come between the
    // read-only invocations; only the first executor's increments can need it.
    assert_eq!(
        snapshot_count(&executor, &worker_id).await?,
        1,
        "The increments replayed after the restart take one periodic snapshot, and no more"
    );

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn snapshot_based_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::EveryNInvocation { count: 3 },
    )
    .await?;
    let agent_id = agent_key!("SnapshotCounter", "recovery");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    increment(&executor, &component, &agent_id, 105).await?;
    let result_before = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    let snapshot_count = snapshot_count(&executor, &worker_id).await?;
    assert!(
        snapshot_count >= 1,
        "Expected at least one snapshot before restart, got {snapshot_count}"
    );

    // Recovery from the snapshot restores the state, and the counter continues from it.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result_after = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(
        result_before, result_after,
        "Worker state should be preserved across restart via snapshot recovery"
    );

    let increment_after = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
        .await?;
    assert_eq!(
        increment_after, 106,
        "Counter should continue from 106 after snapshot recovery"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("240s")]
#[tracing::instrument]
async fn oplog_returns_snapshots_larger_than_the_grpc_message_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // Larger than the 32 MiB gRPC message limit between the executor and its clients.
    const STATE_SIZE: u64 = 40 * 1024 * 1024;

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_sdk_rust,
        EVERY_INVOCATION,
    )
    .await?;
    let agent_id = agent_key!("LargeOplogEntryAgent", "large-snapshot");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "set_state_size",
            data_value!(STATE_SIZE),
        )
        .await?;
    // The executor writes a snapshot after it publishes the result of an invocation, so the
    // snapshot of the first invocation is in the oplog once the second invocation completes.
    let state_size = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "state_size", data_value!())
        .await?;
    assert_eq!(state_size, STATE_SIZE);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let latest_snapshot = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(SnapshotParams {
                state: PublicSnapshotState::Application(application),
                ..
            }) => Some(&application.data),
            _ => None,
        })
        .next_back()
        .expect("every invocation should create a snapshot");
    let PublicSnapshotData::Raw(snapshot) = latest_snapshot else {
        panic!("the oplog should include the full snapshot payload, got {latest_snapshot:?}");
    };
    assert_eq!(snapshot.mime_type, "application/octet-stream");
    // The state bytes of `LargeOplogEntryAgent`, which follow the envelope of the Rust SDK.
    let expected_state: Vec<u8> = (0..STATE_SIZE).map(|i| (i % 251) as u8).collect();
    assert!(
        snapshot.data.ends_with(&expected_state),
        "the snapshot payload of {} bytes should end with the {STATE_SIZE} byte agent state",
        snapshot.data.len()
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("240s")]
#[tracing::instrument]
async fn oplog_returns_host_call_entries_larger_than_the_page_entry_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The recorded response is several MiB once encoded: larger than the 1 MiB limit for an
    // entry in an oplog page, and larger than one chunk of the oplog entry stream.
    const LENGTH: u64 = 1536 * 1024;

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("LargeOplogEntryAgent", "large-host-call");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let length = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "read_random_bytes",
            data_value!(LENGTH),
        )
        .await?;
    assert_eq!(length, LENGTH);

    // The full oplog holds the whole host call response.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let encoded_size_of = |entry: &PublicOplogEntryWithIndex| -> anyhow::Result<usize> {
        Ok(Message::encoded_len(
            &OplogEntryWithIndex::try_from(entry.clone()).map_err(|err| anyhow!(err))?,
        ))
    };
    // The agent makes other, small random host calls too; the largest response is the one of
    // `read_random_bytes`.
    let mut random_bytes_ends = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::End(end) = &entry.entry
            && let Some(start) = oplog
                .iter()
                .find(|start| start.oplog_index == end.start_index)
            && let PublicOplogEntry::Start(start) = &start.entry
            && start.function_name.contains("random")
        {
            random_bytes_ends.push((encoded_size_of(entry)?, entry));
        }
    }
    let (encoded_size, random_bytes_end) = random_bytes_ends
        .into_iter()
        .max_by_key(|(size, _)| *size)
        .expect("the oplog should hold the random bytes host call");
    assert!(
        encoded_size > 4 * 1024 * 1024,
        "the full host call response should be in the oplog, got an entry of {encoded_size} bytes"
    );

    // A single oplog page leaves the entry out and describes it instead.
    let page = executor
        .client
        .clone()
        .get_oplog(GetOplogRequest {
            agent_id: Some(worker_id.agent_id.into()),
            from_oplog_index: Some(random_bytes_end.oplog_index.into()),
            cursor: None,
            count: 1,
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            claims: ClaimVisibility::Hidden.to_protobuf(),
            to_oplog_index: None,
            scan_allowance: None,
            expected_fingerprint: None,
        })
        .await?
        .into_inner();
    let Some(get_oplog_response::Result::Success(page)) = page.result else {
        panic!("the oplog page read should succeed");
    };
    let page_entries = page
        .entries
        .into_iter()
        .map(PublicOplogPageEntry::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| anyhow!(err))?;
    let [PublicOplogPageEntry::Omitted(omitted)] = page_entries.as_slice() else {
        let kinds: Vec<_> = page_entries
            .iter()
            .map(|entry| match entry {
                PublicOplogPageEntry::Included(entry) => {
                    format!("included {}", entry.entry.entry_type())
                }
                PublicOplogPageEntry::Omitted(omitted) => format!("omitted {}", omitted.entry_type),
            })
            .collect();
        panic!("the page should omit the large entry, got {kinds:?}");
    };
    assert_eq!(omitted.oplog_index, random_bytes_end.oplog_index);
    assert_eq!(omitted.entry_type, "End");
    assert_eq!(omitted.size, encoded_size as u64);
    assert_eq!(omitted.component_revision, component.revision);

    // A read with the revision of the page and a read that scans the oplog for it agree.
    for component_revision in [Some(omitted.component_revision), None] {
        let entry = executor
            .get_oplog_entry(
                &worker_id.agent_id,
                component.environment_id,
                omitted.oplog_index,
                component_revision,
            )
            .await?;
        assert_eq!(&entry, random_bytes_end);
    }

    drop(executor);
    Ok(())
}

/// The claims of a caller can be large. A 200 KiB claim set is recorded with the invocation, and
/// after a crash the agent reads the same bytes back from the oplog.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_caller_with_200_kib_of_claims_survives_blob_storage_and_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let probe = agent_key!(
        "InvocationContextProbe",
        format!("claims-{}", context.redis_prefix())
    );
    let probe_id = executor.keyed_agent_id(component.environment_id, &probe)?;

    let claims = format!(
        "{{\"sub\":\"big-claims\",\"padding\":\"{}\",\"spaced\": [ 1 ,2.50 ]}}",
        "x".repeat(200 * 1024)
    );
    let caller = callers::user_with_claims("https://claims.test", "big-claims", &claims);
    let digest = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &probe,
            caller.clone(),
            "record_caller_claims_digest",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(
        digest.ends_with(&format!(":{}", claims.len())),
        "the guest must see every byte of the claims: {digest}"
    );

    // A real restart: the agent is rebuilt from its oplog, which reads the recorded caller back.
    let executor = executor.restart(Teardown::Drop).await?;
    executor.resume(&probe_id, false).await?;
    executor
        .wait_for_status(&probe_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let digests: Vec<String> = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &probe,
            caller,
            "recorded_caller_claims_digests",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(digests, vec![digest]);

    drop(executor);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_load_restores_without_initialization_and_replays_only_the_suffix(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let SnapshotLoadProbeFixture {
        executor,
        component,
        config_marker,
    } = start_snapshot_load_probe(
        deps,
        last_unique_id,
        agent_sdk_rust,
        SnapshotPolicy::EveryNInvocation { count: 4 },
    )
    .await?;
    let agent_id = agent_key!("SnapshotLoadProbe", "read");
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;
    let account_id = AccountId::new();
    let caller = callers::account(account_id);

    for expected in 1..=4 {
        let result = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &agent_id,
                caller.clone(),
                "increment",
                data_value!(),
            )
            .await?;
        assert_eq!(result.into_typed::<u64>()?, expected);
    }

    // The latest snapshot holds the state after invocation three, without a caller.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let latest_snapshot = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(SnapshotParams {
                state: PublicSnapshotState::Application(application),
                ..
            }) => Some(&application.data),
            _ => None,
        })
        .next_back()
        .expect("the third invocation should create a snapshot");
    let PublicSnapshotData::Raw(snapshot) = latest_snapshot else {
        panic!("custom Rust snapshots should use the binary envelope");
    };
    assert_eq!(snapshot.mime_type, "application/octet-stream");
    assert_eq!(
        snapshot.data.first(),
        Some(&3),
        "expected binary envelope v3, which holds no caller"
    );
    assert_eq!(
        &snapshot.data[1..],
        3u64.to_be_bytes().as_slice(),
        "the latest snapshot should contain the state after invocation three"
    );
    let oplog_before_recovery = executor.oplog_max_index(&worker_id).await?;

    // Only the management resume writes; snapshot loading and suffix replay write nothing.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let recovery_entries = executor
        .get_oplog(&worker_id, oplog_before_recovery.next())
        .await?;
    assert!(
        matches!(recovery_entries.as_slice(), [entry]
            if matches!(entry.entry, PublicOplogEntry::ResumeRequested(_))),
        "only the management resume may write to the oplog: {recovery_entries:#?}"
    );

    // The restored agent ran no constructor and loaded the snapshot once.
    let status = executor
        .invoke_and_await_agent_as_caller(&component, &agent_id, caller, "status", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let status: SnapshotLoadProbeStatus = serde_json::from_str(&status)?;

    assert_eq!(status.value, 4, "the invocation suffix should be replayed");
    assert_eq!(status.loaded_value, Some(3));
    assert_eq!(status.origin, "restored");
    assert_eq!(status.mode, "read");
    assert_eq!(status.agent_type, "SnapshotLoadProbe");
    let expected_agent_id = worker_id.agent_id.to_string();
    assert_eq!(status.agent_id.as_deref(), Some(expected_agent_id.as_str()));
    assert_eq!(status.config_marker, config_marker);
    assert_eq!(status.read_bytes, 4, "local reads should remain available");
    assert_eq!(status.constructor_calls_at_restore, 0);
    assert_eq!(status.constructor_calls_now, 0);
    assert_eq!(status.load_calls_now, 1);

    // The recovery recorded neither host calls nor a load invocation.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let recovery_entries: Vec<_> = oplog
        .iter()
        .filter(|entry| entry.oplog_index > oplog_before_recovery)
        .collect();
    OplogRules::of(&oplog)
        .calls(Calls::all())
        .each_before(oplog_before_recovery.next())
        .check();
    assert!(
        recovery_entries.iter().all(|entry| !matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationStarted(params)
                if matches!(params.invocation, PublicAgentInvocation::LoadSnapshot(_))
        )),
        "snapshot loading must not be recorded as an agent invocation"
    );

    drop(executor);
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_load_rejects_a_write_and_falls_back_to_the_older_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    snapshot_load_rejects_and_falls_back(last_unique_id, deps, agent_sdk_rust, "write").await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_load_rejects_http_and_falls_back_to_the_older_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    snapshot_load_rejects_and_falls_back(last_unique_id, deps, agent_sdk_rust, "http").await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_load_rejects_rpc_and_falls_back_to_the_older_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    snapshot_load_rejects_and_falls_back(last_unique_id, deps, agent_sdk_rust, "rpc").await
}

/// The `SnapshotLoadProbe` agent of `mode` attempts a side effect while its latest snapshot
/// loads. The restart rejects that snapshot, loads the older one and replays the suffix.
async fn snapshot_load_rejects_and_falls_back(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_rust: &PrecompiledComponent,
    mode: &str,
) -> anyhow::Result<()> {
    let SnapshotLoadProbeFixture {
        executor,
        component,
        config_marker,
    } = start_snapshot_load_probe(deps, last_unique_id, agent_sdk_rust, EVERY_INVOCATION).await?;
    let caller = callers::account(AccountId::new());
    let agent_id = agent_key!("SnapshotLoadProbe", mode);
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;

    for expected in 1..=2 {
        let result = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &agent_id,
                caller.clone(),
                "increment",
                data_value!(),
            )
            .await?;
        assert_eq!(result.into_typed::<u64>()?, expected);
    }
    let last_finished = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("the second increment has completed");
    // Automatic snapshot creation follows publication of the invocation result.
    let snapshots = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the automatic snapshot of the second increment",
            |oplog| {
                oplog
                    .snapshot_indexes()
                    .last()
                    .is_some_and(|index| *index > last_finished)
            },
        )
        .await?
        .snapshot_indexes();
    let [.., older, newest] = snapshots[..] else {
        panic!(
            "{mode} probe should have an older loadable snapshot before the failing latest snapshot"
        );
    };
    let oplog_before_recovery = executor.oplog_max_index(&worker_id).await?;

    // The restart rejects only the latest snapshot and loads the older one.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    let host_function = match mode {
        "write" => "golem::api::create_promise",
        "http" => "http::client::send",
        _ => "golem::rpc::wasm-rpc::upsert",
    };
    let fallback = snapshot_recovery_fell_back(
        &mut events,
        &format!(
            "Read-only agent method 'load-snapshot' attempted side effect via '{host_function}'"
        ),
    )
    .await;
    assert_eq!(
        fallback,
        SnapshotFallback {
            rejected: newest,
            loaded: older,
        },
        "{mode}: only the failing latest snapshot is rejected, and the start loads the older one"
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    // The persisted idle status can predate preparation. Wait for its rejection commit instead.
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the rejection of the latest snapshot",
            |oplog| {
                oplog.iter().any(|entry| {
                    entry.oplog_index > oplog_before_recovery
                        && matches!(entry.entry, PublicOplogEntry::PeriodicSnapshotRejections(_))
                })
            },
        )
        .await?;
    let recovery_entries: Vec<_> = oplog
        .into_iter()
        .filter(|entry| entry.oplog_index > oplog_before_recovery)
        .map(|entry| entry.entry)
        .collect();
    assert!(
        matches!(recovery_entries.as_slice(),
            [PublicOplogEntry::ResumeRequested(_), PublicOplogEntry::PeriodicSnapshotRejections(params)]
                if params.indexes == [newest]),
        "{mode}: only the management resume and the rejected latest snapshot may write to the oplog: {recovery_entries:#?}"
    );

    // The older snapshot and the replay after it restore the state.
    let status = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller.clone(),
            "status",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    let status: SnapshotLoadProbeStatus = serde_json::from_str(&status)?;

    assert_eq!(
        status.value, 2,
        "{mode}: the older snapshot and the replay after it restore state"
    );
    assert_eq!(
        status.loaded_value,
        Some(1),
        "{mode}: the older snapshot was loaded"
    );
    assert_eq!(status.origin, "restored", "{mode}: snapshot restore");
    assert_eq!(status.mode, mode);
    assert_eq!(status.config_marker, config_marker);
    assert_eq!(
        status.read_bytes, 4,
        "{mode}: the load of the older snapshot read its bytes"
    );
    assert_eq!(
        status.constructor_calls_now, 0,
        "{mode}: the start from the older snapshot ran no constructor"
    );
    assert_eq!(
        status.load_calls_now, 1,
        "{mode}: the failed load state was discarded, and the older snapshot loaded once"
    );

    drop(executor);
    Ok(())
}

/// A start that selects a runtime image of an agent whose snapshots are application snapshots
/// treats it as a miss: the agent keeps no bases of images, so the restart rejects the image
/// without running the guest's load hook, loads the older application snapshot and replays the
/// suffix.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn restart_rejects_a_runtime_image_and_falls_back_to_the_application_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let SnapshotLoadProbeFixture {
        executor,
        component,
        ..
    } = start_snapshot_load_probe(deps, last_unique_id, agent_sdk_rust, EVERY_INVOCATION).await?;
    let caller = callers::account(AccountId::new());
    let agent_id = agent_key!("SnapshotLoadProbe", "read");
    let worker_id = executor.keyed_agent_id(component.environment_id, &agent_id)?;

    for expected in 1..=2 {
        let result = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &agent_id,
                caller.clone(),
                "increment",
                data_value!(),
            )
            .await?;
        assert_eq!(result.into_typed::<u64>()?, expected);
    }
    let last_finished = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("the second increment has completed");
    let application_snapshot = *executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the automatic snapshot of the second increment",
            |oplog| {
                oplog
                    .snapshot_indexes()
                    .last()
                    .is_some_and(|index| *index > last_finished)
            },
        )
        .await?
        .snapshot_indexes()
        .last()
        .expect("the application snapshot exists");

    // This agent's snapshots are application snapshots, so the test records an image. Its
    // payload is a valid snapshot of the probe with a value no invocation produced: a start that
    // handed the image to the guest's load hook would restore that value. A start takes the wallet and the
    // bootstrap block of the agent from the record it selects, so the image keeps those of the
    // application snapshot.
    let OplogEntry::Snapshot {
        active_cards,
        wallet_generation,
        bootstrap,
        ..
    } = executor.stored_oplog(&worker_id.agent_id).await
        [application_snapshot.as_u64() as usize - 1]
        .clone()
    else {
        panic!("the entry at {application_snapshot} is the application snapshot");
    };
    let image_payload = RUNTIME_IMAGE_PROBE_VALUE.to_be_bytes().to_vec();
    let digest = golem_common::model::diff::Hash::new(blake3::hash(&image_payload));
    let binding = RuntimeImageBinding {
        component_revision: component.revision,
        wasm_hash: golem_common::model::diff::Hash::try_from("ab".repeat(32).as_str())?,
        format_version: 1,
    };
    let open_entries = RuntimeImageOpenEntries {
        invocations: vec![OplogIndex::from_u64(3), OplogIndex::from_u64(5)],
        calls: vec![OplogIndex::from_u64(4)],
    };
    let runtime_image = executor
        .add_and_commit_oplog_entry(
            &worker_id.agent_id,
            OplogEntry::snapshot(
                SnapshotState::RuntimeImage {
                    size: image_payload.len() as u64,
                    digest: Box::new(digest),
                    payload: OplogPayload::Inline(Box::new(image_payload)),
                    base: RuntimeImageBase::Full(golem_schema::Empty {}),
                    binding: Box::new(binding.clone()),
                    open_entries: Box::new(open_entries.clone()),
                },
                active_cards,
                wallet_generation,
                None,
                bootstrap,
            ),
        )
        .await?;
    let oplog_before_recovery = executor.oplog_max_index(&worker_id).await?;

    // The restart rejects the runtime image and loads the application snapshot before it.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    executor.resume(&worker_id, false).await?;
    let fallback = snapshot_recovery_fell_back(&mut events, "does not restore").await;
    assert_eq!(
        fallback,
        SnapshotFallback {
            rejected: runtime_image,
            loaded: application_snapshot,
        },
        "the runtime image is a miss, and the start loads the application snapshot before it"
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let oplog = executor
        .wait_for_oplog(
            &worker_id,
            SNAPSHOT_TIMEOUT,
            "the rejection of the runtime image",
            |oplog| {
                oplog.iter().any(|entry| {
                    entry.oplog_index > oplog_before_recovery
                        && matches!(entry.entry, PublicOplogEntry::PeriodicSnapshotRejections(_))
                })
            },
        )
        .await?;
    // No entry follows the application snapshot but the image, a hint, so the start is live
    // when it loads the snapshot and records its memory size; that hint is accounting.
    let recovery_entries: Vec<_> = oplog
        .iter()
        .filter(|entry| {
            entry.oplog_index > oplog_before_recovery
                && !matches!(entry.entry, PublicOplogEntry::MemorySizeReconciled(_))
        })
        .map(|entry| entry.entry.clone())
        .collect();
    assert!(
        matches!(recovery_entries.as_slice(),
            [PublicOplogEntry::ResumeRequested(_), PublicOplogEntry::PeriodicSnapshotRejections(params)]
                if params.indexes == [runtime_image]),
        "only the management resume and the rejected runtime image may write to the oplog: {recovery_entries:#?}"
    );

    // Queries describe the image without its bytes.
    let image_entry = oplog
        .iter()
        .find(|entry| entry.oplog_index == runtime_image)
        .expect("the oplog holds the runtime image");
    let PublicOplogEntry::Snapshot(SnapshotParams {
        state: PublicSnapshotState::RuntimeImage(image),
        ..
    }) = &image_entry.entry
    else {
        panic!("the runtime image renders as a runtime image: {image_entry:#?}");
    };
    assert_eq!(
        image,
        &PublicRuntimeImage {
            binding,
            base: RuntimeImageBase::Full(golem_schema::Empty {}),
            size: 8,
            digest,
            open_entries,
        }
    );

    // The application snapshot and the replay after it restore the state.
    let status = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller.clone(),
            "status",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    let status: SnapshotLoadProbeStatus = serde_json::from_str(&status)?;
    assert_eq!(
        status.value, 2,
        "the application snapshot restores the state"
    );
    assert_eq!(
        status.loaded_value,
        Some(2),
        "the application snapshot was loaded, not the runtime image's payload"
    );
    assert_eq!(status.origin, "restored");
    assert_eq!(
        status.load_calls_now, 1,
        "the guest's load hook ran only for the application snapshot"
    );

    drop(executor);
    Ok(())
}

/// The periodic save hook runs read-only: a write, an HTTP request and an RPC call in it are
/// refused with a read-only violation of `save-snapshot` before they reach their peer, and the
/// save writes no snapshot.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn periodic_snapshot_save_refuses_write_http_and_rpc(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_sdk_rust,
        EVERY_INVOCATION,
    )
    .await?;
    let requests = Arc::new(AtomicU32::new(0));
    let http_peer = LocalHttpServer::serve(Router::new().route(
        "/",
        get({
            let requests = requests.clone();
            move || {
                requests.fetch_add(1, Ordering::SeqCst);
                async { "ok" }
            }
        }),
    ))
    .await?;

    for (mode, peer, host_function) in [
        ("write", String::new(), "golem::api::create_promise"),
        ("http", http_peer.url("/"), "http::client::send"),
        (
            "rpc",
            "periodic-snapshot-save-rpc-peer".to_string(),
            "golem::rpc::wasm-rpc::upsert",
        ),
    ] {
        let agent_id = agent_key!("SnapshotSaveProbe", mode, peer.clone(), 256u32);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let mut events = executor.capture_output(&worker_id).await?;
        let mut server_log = crate::snapshot_save_logs::subscribe(&worker_id.agent_id);
        let incremented = executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
        assert_eq!(incremented.into_typed::<u64>()?, 1);
        let failure = periodic_snapshot_save_failure(&mut events).await;
        assert!(
            failure.contains("periodic snapshot save stderr 255"),
            "{mode}: the agent event retains the latest stderr: {failure}"
        );
        let server_failure = within(
            SNAPSHOT_TIMEOUT,
            "the periodic save server warning",
            server_log.fields(),
        )
        .await
        .expect("the server warning must have an explicit agent_id")?;
        assert_eq!(
            server_failure,
            HashMap::from([
                ("agent_id".to_string(), worker_id.agent_id.to_string()),
                ("error_kind".to_string(), "guest_error".to_string()),
                (
                    "message".to_string(),
                    "Periodic snapshot save function failed; restarting worker to recover the store"
                        .to_string(),
                ),
            ]),
            "{mode}: the server warning contains only the agent, category and static message"
        );
        assert!(
            failure.contains(&format!(
                "Read-only agent method 'save-snapshot' attempted side effect via '{host_function}'"
            )),
            "{mode}: {failure}"
        );
        // The save after `increment` ends before the agent runs `get`.
        let value = executor
            .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
            .await?;
        assert_eq!(
            value.into_typed::<u64>()?,
            1,
            "{mode}: the agent keeps its state"
        );
        // The start loads the instance once; the restart after the refused save loads it again.
        let loads = executor.instance_load_count(&worker_id.agent_id);
        assert!(
            loads >= 2,
            "{mode}: the refused save restarts the agent before `get`, but it loaded {loads} times"
        );
        let snapshots = executor
            .get_oplog(&worker_id, OplogIndex::INITIAL)
            .await?
            .snapshot_indexes();
        assert_eq!(
            snapshots,
            Vec::<OplogIndex>::new(),
            "{mode}: the refused save writes no snapshot"
        );
    }

    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "the HTTP request must not reach the peer"
    );
    let rpc_peer_count = executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("ReadonlyAgent", "periodic-snapshot-save-rpc-peer"),
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(
        rpc_peer_count.into_typed::<u64>()?,
        0,
        "the RPC call must not reach the peer"
    );
    Ok(())
}

/// A failed periodic save restarts the agent on the same worker, and the restart rejects the
/// latest snapshot because its load panics before the replay of its suffix. The save's
/// error and stderr stay on its `save-snapshot` event; the load error, which the executor also
/// logs, carries none of them, whether the bounded event history still holds the save's
/// invocation start or not.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_failed_periodic_save_keeps_its_details_out_of_the_next_snapshot_load_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_sdk_rust,
        EVERY_INVOCATION,
    )
    .await?;

    // Three lines keep the save's invocation start in the event history; 256 lines evict it.
    for stderr_lines in [3u32, 256] {
        let agent_id = agent_key!("FailedSaveRecoveryProbe", stderr_lines);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let mut events = executor.capture_output(&worker_id).await?;
        for expected in 1..=2u64 {
            let value = executor
                .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
                .await?;
            assert_eq!(value.into_typed::<u64>()?, expected);
        }

        let save_failure = periodic_snapshot_save_failure(&mut events).await;
        assert!(
            save_failure.contains("failed save detail")
                && save_failure.contains(&format!("failed save stderr {}", stderr_lines - 1)),
            "{stderr_lines} lines: the save event keeps the save's error and latest stderr: {save_failure}"
        );

        // The restart loaded the older snapshot and replayed both increments.
        let value = executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
        assert_eq!(value.into_typed::<u64>()?, 3, "{stderr_lines} lines");

        let load_error = within(SNAPSHOT_TIMEOUT, "the snapshot load failure", async {
            while let Some(event) = events.recv().await {
                if let Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) =
                    AgentEvent::try_from(event)
                {
                    return error;
                }
            }
            panic!("Worker event stream ended before the snapshot load failure");
        })
        .await
        .expect("Timed out waiting for the snapshot load failure");
        assert!(
            load_error.starts_with("Snapshot recovery failed to load snapshot: ")
                && load_error.contains("golem:api/load-snapshot"),
            "{stderr_lines} lines: {load_error}"
        );
        assert!(
            !load_error.contains("failed save"),
            "{stderr_lines} lines: the load error must not carry the save's details: {load_error}"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn snapshot_based_recovery_preserves_state_across_multiple_restarts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_INVOCATION,
    )
    .await?;
    let agent_id = agent_key!("SnapshotCounter", "multi-restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    increment(&executor, &component, &agent_id, 105).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    increment(&executor, &component, &agent_id, 3).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(
        result.into_typed::<u32>()?,
        108,
        "Counter should be 108 after 105 increments, restart, then 3 more increments"
    );

    drop(executor);
    Ok(())
}

/// The counter agents that take the default JSON snapshot of their SDK.
#[derive(Clone, Copy)]
enum JsonCounter {
    /// `SnapshotCounterAgent` of the TypeScript test component, started with the default
    /// snapshot policy.
    Ts,
    /// `JsonSnapshotCounter` of the Rust test component, started with a snapshot after every
    /// invocation.
    Rust,
}

impl JsonCounter {
    async fn start(
        self,
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        component: &PrecompiledComponent,
    ) -> anyhow::Result<ExecutorTest> {
        match self {
            JsonCounter::Ts => ExecutorTest::start(deps, last_unique_id, component).await,
            JsonCounter::Rust => {
                ExecutorTest::start_with_snapshot_policy(
                    deps,
                    last_unique_id,
                    component,
                    EVERY_INVOCATION,
                )
                .await
            }
        }
    }

    fn agent_key(self, scenario: &str) -> ParsedAgentKey {
        match self {
            JsonCounter::Ts => agent_key!("SnapshotCounterAgent", format!("ts-{scenario}")),
            JsonCounter::Rust => agent_key!("JsonSnapshotCounter", format!("rust-{scenario}")),
        }
    }

    /// The counter value of `result`: a number in TypeScript, a `u32` in Rust.
    fn count(self, result: AgentResult) -> anyhow::Result<f64> {
        match self {
            JsonCounter::Ts => result.into_typed::<f64>(),
            JsonCounter::Rust => Ok(f64::from(result.into_typed::<u32>()?)),
        }
    }

    fn name(self) -> &'static str {
        match self {
            JsonCounter::Ts => "TS",
            JsonCounter::Rust => "Rust",
        }
    }

    fn multiple_restarts_message(self) -> &'static str {
        match self {
            JsonCounter::Ts => {
                "Counter should be 6 after two rounds of 3 increments across restarts"
            }
            JsonCounter::Rust => {
                "Counter should be 6 after two rounds of 3 increments across restarts (rust)"
            }
        }
    }
}

/// Asserts that every snapshot of `oplog` is a JSON snapshot whose `state.count` is between 0
/// and `max`. TypeScript writes the count as a JSON number, Rust as an unsigned integer.
fn assert_json_snapshot_counts(
    oplog: &[PublicOplogEntryWithIndex],
    counter: JsonCounter,
    max: u32,
) {
    let snapshots = oplog.iter().filter_map(|entry| match &entry.entry {
        PublicOplogEntry::Snapshot(SnapshotParams {
            state: PublicSnapshotState::Application(application),
            ..
        }) => Some(application),
        _ => None,
    });
    for (i, snapshot) in snapshots.enumerate() {
        match &snapshot.data {
            PublicSnapshotData::Json(json_data) => {
                let state = json_data
                    .data
                    .get("state")
                    .unwrap_or_else(|| panic!("Snapshot {i} JSON missing 'state' field"));
                assert!(
                    state.get("count").is_some(),
                    "Snapshot {i} JSON state missing 'count' field"
                );
                match counter {
                    JsonCounter::Ts => {
                        let count = state["count"].as_f64().unwrap_or_else(|| {
                            panic!("Snapshot {i} 'count' is not a number: {:?}", state["count"])
                        });
                        assert!(
                            (0.0..=f64::from(max)).contains(&count),
                            "Snapshot {i} count should be between 0 and {max}, got {count}"
                        );
                    }
                    JsonCounter::Rust => {
                        let count = state["count"].as_u64().unwrap_or_else(|| {
                            panic!("Snapshot {i} 'count' is not a number: {:?}", state["count"])
                        });
                        assert!(
                            (0..=u64::from(max)).contains(&count),
                            "Snapshot {i} count should be between 0 and {max}, got {count}"
                        );
                    }
                }
            }
            other => {
                panic!(
                    "Expected JSON snapshot but got {:?}",
                    std::mem::discriminant(other)
                );
            }
        }
    }
}

/// Five increments take JSON snapshots, and a restart restores the counter from them.
async fn json_snapshot_recovery(
    counter: JsonCounter,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = counter.start(deps, last_unique_id, component).await?;
    let agent_id = counter.agent_key("recovery");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    increment(&executor, &component, &agent_id, 5).await?;
    let result_before = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_eq!(
        counter.count(result_before.clone())?,
        5.0,
        "Counter should be 5 after 5 increments"
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !oplog.snapshot_indexes().is_empty(),
        "Expected at least one snapshot before restart, got 0"
    );
    assert_json_snapshot_counts(&oplog, counter, 5);

    // The restart restores the state from the JSON snapshot, and the counter continues.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result_after = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(
        result_before,
        result_after,
        "{} agent state should be preserved across restart via default JSON snapshot recovery",
        counter.name()
    );

    let increment_after = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    assert_eq!(
        counter.count(increment_after)?,
        6.0,
        "Counter should continue from 6 after snapshot recovery"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    Ok(())
}

/// Two rounds of three increments across restarts take JSON snapshots, and a final restart
/// restores the counter from them.
async fn json_snapshot_recovery_across_restarts(
    counter: JsonCounter,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = counter.start(deps, last_unique_id, component).await?;
    let agent_id = counter.agent_key("multi-restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    increment(&executor, &component, &agent_id, 3).await?;
    let first_round_snapshots = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .snapshot_indexes()
        .len();
    assert!(
        first_round_snapshots > 0,
        "Expected at least one snapshot after first round of increments"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    increment(&executor, &component, &agent_id, 3).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog.snapshot_indexes().len() > first_round_snapshots,
        "Expected more snapshots after second round of increments"
    );
    assert_json_snapshot_counts(&oplog, counter, 6);

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(
        counter.count(result)?,
        6.0,
        "{}",
        counter.multiple_restarts_message()
    );

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn ts_default_json_snapshot_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    json_snapshot_recovery(
        JsonCounter::Ts,
        last_unique_id,
        deps,
        constructor_parameter_echo,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn ts_default_json_snapshot_recovery_restores_a_principal_ref(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, constructor_parameter_echo)
        .store()
        .await?;
    let agent_id = agent_key!("CreatorSnapshotAgent", "ts-principal-ref");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let creator = callers::user("https://login.example/", "Subject-1");

    executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            creator.clone(),
            "claim",
            data_value!(),
        )
        .await?;
    let creator_matches_before_restart = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            creator.clone(),
            "isCreator",
            data_value!(),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        creator_matches_before_restart,
        "the claim stores the PrincipalRef of its caller"
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let last_snapshot_state = oplog
        .iter()
        .rev()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(SnapshotParams {
                state: PublicSnapshotState::Application(application),
                ..
            }) => match &application.data {
                PublicSnapshotData::Json(json_data) => json_data.data.get("state").cloned(),
                _ => None,
            },
            _ => None,
        })
        .expect("a JSON snapshot follows the claim");
    assert_eq!(
        last_snapshot_state,
        serde_json::json!({
            "creator": { "issuer": "https://login.example/", "subject": "Subject-1" }
        }),
        "the default snapshot saves the PrincipalRef as the issuer and subject record"
    );

    drop(executor);
    let executor = start(deps, &context).await?;
    let mut events = executor.capture_output(&worker_id).await?;

    let creator_matches = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            creator,
            "isCreator",
            data_value!(),
        )
        .await?
        .into_typed::<bool>()?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert!(
        creator_matches,
        "the restored PrincipalRef equals the PrincipalRef of the same caller"
    );

    for other in [
        callers::user("https://login.example", "Subject-1"),
        callers::user("https://login.example/", "subject-1"),
    ] {
        let other_matches = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &agent_id,
                other,
                "isCreator",
                data_value!(),
            )
            .await?
            .into_typed::<bool>()?;
        assert!(
            !other_matches,
            "the restored PrincipalRef differs from a caller with another issuer or subject"
        );
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn ts_default_json_snapshot_recovery_across_multiple_restarts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    json_snapshot_recovery_across_restarts(
        JsonCounter::Ts,
        last_unique_id,
        deps,
        constructor_parameter_echo,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rust_default_json_snapshot_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    json_snapshot_recovery(JsonCounter::Rust, last_unique_id, deps, agent_counters).await
}

#[test]
#[tracing::instrument]
async fn rust_default_json_snapshot_recovery_across_multiple_restarts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    json_snapshot_recovery_across_restarts(JsonCounter::Rust, last_unique_id, deps, agent_counters)
        .await
}

/// On an executor without filesystem snapshots, `SqliteSnapshotAgent` takes no periodic snapshot:
/// its constructor writes the file of its file-backed database, so the tree differs from its
/// initial files, and a start from a record without a name would not get the file back. The
/// restart replays the whole oplog, which rebuilds the databases.
#[test]
#[tracing::instrument]
async fn ts_sqlite_file_database_without_filesystem_snapshots_takes_no_snapshot_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(50);

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo).await?;
    let agent_id = agent_key!("SqliteSnapshotAgent", "sqlite-no-filesystem-snapshots");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "addItem", data_value!("apple"))
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "addLog", data_value!("started"))
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "setLabel", data_value!("after-init"))
        .await?;
    let state_before = executor
        .invoke_and_await_agent(&component, &agent_id, "getState", data_value!())
        .await?;
    // The snapshot after an invocation, and its check, run after the invocation returned to the
    // caller, so the test waits for the checks.
    within(
        SETTLE_TIMEOUT,
        "two checks that find a changed tree",
        std::pin::pin!(
            futures::stream::repeat(())
                .then(|()| tokio::time::sleep(CAPTURE_POLL_INTERVAL))
                .filter(|()| std::future::ready(executor.filesystem_captures("changed") >= 2))
        )
        .next(),
    )
    .await?;
    let snapshots = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .snapshot_indexes();

    // The restart replays the whole oplog, without a snapshot recovery.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let state_after = executor
        .invoke_and_await_agent(&component, &agent_id, "getState", data_value!())
        .await?;
    let recoveries: Vec<String> = within(
        SNAPSHOT_TIMEOUT,
        "the recovery events of the first invocation",
        futures::stream::poll_fn(|context| events.poll_recv(context))
            .filter_map(|event| std::future::ready(AgentEvent::try_from(event).ok()))
            .take_while(|event| {
                std::future::ready(!matches!(event, AgentEvent::InvocationFinished { .. }))
            })
            .filter_map(|event| {
                std::future::ready(match event {
                    AgentEvent::SnapshotRecoveryFailed { snapshot_index, .. } => {
                        Some(format!("failed at {snapshot_index}"))
                    }
                    AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. } => {
                        Some(format!("loaded at {snapshot_index}"))
                    }
                    _ => None,
                })
            })
            .collect(),
    )
    .await?;

    assert!(
        snapshots.is_empty(),
        "a periodic snapshot was taken after the database file existed: {snapshots:?}"
    );
    assert_eq!(state_before, state_after);
    assert!(recoveries.is_empty(), "{recoveries:?}");
    executor.check_oplog_is_queryable(&worker_id).await?;
    assert_eq!(
        invocation_shape(&executor.stored_oplog(&worker_id.agent_id).await),
        InvocationShape::settled()
    );
    drop(executor);
    Ok(())
}

/// With an executor policy that takes a snapshot after each invocation, an ephemeral agent with
/// snapshot hooks takes none, and a durable agent of the same component still takes snapshots.
/// The executor keeps no filesystem snapshots, so each snapshot checks the tree of its agent after
/// the save hook: a check count of zero shows that no snapshot of the ephemeral agent ran.
#[test]
#[tracing::instrument]
async fn an_ephemeral_agent_takes_no_snapshot_and_a_durable_agent_does(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The snapshot after an invocation runs after the invocation returned to the caller.
    const SNAPSHOT_AFTER_RETURN: Duration = Duration::from_secs(2);

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_INVOCATION,
    )
    .await?;
    let checks = || {
        ["initial_files", "changed", "captured", "unchanged"]
            .map(|outcome| executor.filesystem_captures(outcome))
            .into_iter()
            .sum::<u64>()
    };
    let ephemeral = agent_key!("EphemeralSnapshotCounter", "no-snapshot");
    executor
        .create_unkeyed_agent(&component.id, None, ephemeral.clone(), HashMap::new())
        .await?;

    increment(&executor, &component, &ephemeral, 2).await?;
    tokio::time::sleep(SNAPSHOT_AFTER_RETURN).await;
    let ephemeral_checks = checks();
    let durable = agent_key!("SnapshotCounter", "snapshots");
    let durable_id = executor.start_agent(&component.id, durable.clone()).await?;
    increment(&executor, &component, &durable, 2).await?;
    tokio::time::sleep(SNAPSHOT_AFTER_RETURN).await;

    assert_eq!(ephemeral_checks, 0);
    assert!(snapshot_count(&executor, &durable_id).await? >= 1);
    assert!(checks() >= 1);
    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn monotonic_clock_now_replay_parity(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("MonotonicClockState", "monotonic-replay-parity-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Live: record a single `monotonic_clock::now()` reading. This goes through the
    // concurrent-replay path (eager `Start` + resolver-matched `End`) and stores the value in
    // the agent's state.
    let recorded_live = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "record_now", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart the executor so the worker is recovered by replaying its oplog. During replay
    // `monotonic_clock::now()` must yield the recorded value, so the rebuilt agent state must equal
    // the live reading.
    let executor = executor.restart(Teardown::Drop).await?;

    let recorded_after_replay = executor
        .invoke_and_await_typed::<u64>(&component, &agent_id, "get_recorded", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(
        recorded_live, recorded_after_replay,
        "monotonic_clock::now() must replay to the same value recorded live"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn declined_snapshots_retry_after_the_next_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        snapshot_decline,
        // The component declares no snapshot kind, so the executor default decides it.
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 2 };
            config.oplog.default_snapshot_kind = SnapshotKind::Application;
        }),
    )
    .await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let restarts = before.count_of(|entry| matches!(entry, PublicOplogEntry::Restart(_)));
    let mut output = executor.make_worker_log_event_stream(&worker).await?;

    for expected in 1..=3 {
        assert_eq!(
            executor
                .invoke_and_await_typed::<u32>(&component, &key, "increment", data_value!())
                .await?,
            expected
        );
        output
            .wait_for_stdout("snapshot deliberately declined\n", SNAPSHOT_TIMEOUT)
            .await?;
    }
    let declined = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        declined.snapshot_indexes().is_empty(),
        "declines must not persist snapshots"
    );
    assert_eq!(
        declined.count_of(|entry| matches!(entry, PublicOplogEntry::Restart(_))),
        restarts,
        "declines must not reconstruct the instance"
    );

    executor
        .invoke_and_await_agent(&component, &key, "allow", data_value!())
        .await?;
    // Allowing is the fifth invocation, not a multiple of N: a decline must retry on this call.
    executor
        .wait_for_snapshot_after(&worker, OplogIndex::INITIAL, SNAPSHOT_TIMEOUT)
        .await?;
    assert_eq!(snapshot_count(&executor, &worker).await?, 1);
    drop(output);

    check_declined_snapshot_recovery(
        executor.restart(Teardown::Drop).await?,
        &component,
        &key,
        &worker,
    )
    .await
}

async fn check_declined_snapshot_recovery(
    executor: TestWorkerExecutor,
    component: &ComponentDto,
    key: &ParsedAgentKey,
    worker: &OwnedAgentId,
) -> anyhow::Result<()> {
    let mut events = executor.capture_output(worker).await?;
    let result = executor
        .invoke_and_await_typed::<u32>(component, key, "increment", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    assert_eq!(result, 4, "the saved counter must survive reconstruction");
    let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}
