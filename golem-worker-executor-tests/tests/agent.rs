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
use crate::api::MutableResourceLimitsRegistry;
use crate::execution_observations::WorkerObservations;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId as GrpcShardId};
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, AgentTarget, InvocationStart, InvocationStatus, invocation_session_result,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AssignShardsRequest, CreateWorkerRequest, assign_shards_response, create_worker_response,
};
use golem_common::model::account::AccountId;
use golem_common::model::account_usage::{AccountUsagePeriod, MonthlyUsageMode};
use golem_common::model::agent::{
    AgentConfigEntryDto, AgentKey, AgentMethodInput, AgentMode, AgentTypeName, NativeMethodInput,
    ParsedAgentKey, RevertLastInvocations, RevertWorkerTarget,
};
use golem_common::model::component::{
    AgentTypeProvisionConfigUpdate, ComponentDto, ComponentRevision, ConfigBindingDto,
};
use golem_common::model::durable_stream::StreamSessionRecord;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::CreateParams;
use golem_common::model::oplog::{
    AgentError, CreateParameters, EphemeralCannotSuspendError, OplogEntry, OplogIndex,
    OplogPayload, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, AgentMetadata, AgentStatus, IdempotencyKey,
    InterruptKind, InvocationId, InvocationRequestKey, OwnedAgentId, ShardAssignment, ShardId,
    Timestamp,
};
use golem_common::schema::graph::{SchemaGraph, TypedSchemaValue};
use golem_common::schema::multimodal::{self, StandardPart};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::serialization::serialize;
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::MonthlyResourcePolicy;
use golem_test_framework::dsl::invocation_error::InvocationErrorExt;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Count, OplogRules, OplogShape, OplogView};
use golem_worker_executor::services::agent_types::local_type_id;
use golem_worker_executor::services::golem_config::ResourceUsageMeteringConfig;
use golem_worker_executor::services::oplog::{CommitLevel, TEST_READ};
use golem_worker_executor::services::resource_limits::{
    AtomicResourceEntry, ResourceLimits, ResourceLimitsGrpc,
};
use golem_worker_executor::services::{HasOplog, UsesAllDeps};
use golem_worker_executor::storage::scheduler::SchedulerStorage;
use golem_worker_executor::storage::scheduler::sqlite::SqliteSchedulerStorage;
use golem_worker_executor::worker::Worker;
use golem_worker_executor_test_utils::{
    AgentInitializationEnqueueGateHandle, ExecutorTest, LastUniqueId, PrecompiledComponent,
    StoredOplogView, Teardown, TestContext, TestExecutorOverrides, TestWorkerCtx,
    TestWorkerExecutor, WorkerExecutorTestDependencies, assert_worker_error, callers,
    copy_agent_oplog_to, copy_create_entry_to, id_target, key_target,
    scheduler_sqlite_storage_config, start, start_with_resource_limits,
    start_with_resource_limits_and_configure, take_agent_oplog_over_at_epoch,
};
use jiff::SignedDuration;
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio_util::sync::CancellationToken;

/// The custom error of the `RustMethodFailure` methods, as the executor renders it.
const RUST_METHOD_GAVE_UP: &str = "\"method gave up\"";
/// The custom error of the `RustMethodFailure` constructor, as the executor renders it.
const RUST_CONSTRUCTOR_GAVE_UP: &str = "\"constructor gave up\"";
/// The host function that reads a chunk of an HTTP response body.
const CONSUME_BODY_CHUNK: &str = "http::types::response::consume-body-chunk";
/// The host function that takes the body of an HTTP response.
const CONSUME_BODY: &str = "http::types::response::consume-body";
/// How long a test waits for a finished agent to leave the executor's cache.
const EVICTION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test watches that a method failure stays unpublished while its response-body work
/// is active.
const UNPUBLISHED_FAILURE_WINDOW: Duration = Duration::from_millis(300);
/// How long a test waits for an active ephemeral method to grow its memory.
const MEMORY_GROWTH_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a test waits for the gates of the pending-payload reuse scenario.
const PENDING_PAYLOAD_GATE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a test waits for an invocation that its completion restart re-runs.
const RESTARTED_INVOCATION_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an idle agent stays cached in the ephemeral archival tests.
const EPHEMERAL_TTL: Duration = Duration::from_secs(2);
/// How often the oplog sweep runs in the ephemeral archival tests.
const SWEEP_INTERVAL: Duration = Duration::from_millis(100);
/// How often a test looks an invocation up again while it waits for its recorded failure.
const LOOKUP_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How far in the future a delayed schedule of a stream method is requested.
const DELAYED_SCHEDULE: SignedDuration = SignedDuration::from_secs(1);
/// How long a test watches that a rejected delayed schedule creates nothing.
const DELAYED_SCHEDULE_WINDOW: Duration = Duration::from_secs(2);
/// How far ahead a test counts the scheduled actions that are due.
const SCHEDULER_HORIZON: SignedDuration = SignedDuration::from_hours(24);
/// How far in the future a delayed ephemeral invocation is scheduled.
const EPHEMERAL_SCHEDULE_DELAY: SignedDuration = SignedDuration::from_secs(3);
/// How long a test waits for the delayed ephemeral invocation to run.
const SCHEDULED_RUN_WAIT: Duration = Duration::from_secs(5);
/// A schedule time that no test reaches.
const FAR_FUTURE: SignedDuration = SignedDuration::from_hours(1);
/// The delay between the out-of-memory retries of the memory-pressure test.
const OOM_RETRY_DELAY: Duration = Duration::from_millis(100);
/// How long the blocker agent of the memory-pressure test stays running, in milliseconds.
const BLOCKER_BUSY_MS: u32 = 3_000;
/// How long the ephemeral method stays active while its memory limit is lowered, in
/// milliseconds.
const ACTIVE_METHOD_BUSY_MS: u32 = 60_000;
/// How often the resource limits of the lowered-limit test are metered.
const METERING_BATCH_INTERVAL: Duration = Duration::from_millis(10);

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_rpc")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo_unnamed")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("static_config_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_config_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("permissions_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_moonbit")]
    PrecompiledComponent
);

/// Asserts that `error` is the recorded failure of a `RustMethodFailure` method.
fn assert_rust_method_gave_up(error: &anyhow::Error) {
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(message),
            ..
        } if message == RUST_METHOD_GAVE_UP
    );
}

/// The `AgentInvocationStarted` entries of the agent method invocation `invocation_id`.
fn method_invocation_starts(
    oplog: &[PublicOplogEntryWithIndex],
    invocation_id: InvocationId,
) -> Vec<&PublicOplogEntryWithIndex> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry, PublicOplogEntry::AgentInvocationStarted(start)
                    if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == invocation_id)
            )
        })
        .collect()
}

/// Asserts that the method invocation `invocation_id` started once, and that its start has
/// `expected_failures` `AgentInvocationFailed` entries.
fn assert_failed_once(
    oplog: &[PublicOplogEntryWithIndex],
    invocation_id: InvocationId,
    expected_failures: usize,
) {
    let starts = method_invocation_starts(oplog, invocation_id);
    assert_eq!(starts.len(), 1);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry, PublicOplogEntry::AgentInvocationFailed(failure)
                    if failure.start_index == starts[0].oplog_index
            ))
            .count(),
        expected_failures
    );
}

/// Gates the next `Start` of the wall clock on `worker`, which a `RustMethodFailure` method
/// records after its HTTP effect.
async fn gate_after_http_effect(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
) -> AgentInitializationEnqueueGateHandle {
    executor
        .gate_after_next_append(&worker.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::WallClockNow,
                    ..
                }
            )
        })
        .await
}

/// An HTTP server that counts the POST requests to its root, and its URL.
struct EffectServer {
    server: LocalHttpServer,
    url: String,
    requests: Arc<AtomicUsize>,
}

async fn counting_effect_server() -> anyhow::Result<EffectServer> {
    let requests = Arc::new(AtomicUsize::new(0));
    let route = {
        let requests = requests.clone();
        axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    "effect completed"
                }
            }),
        )
    };
    let server = LocalHttpServer::serve(route).await?;
    let url = format!("http://localhost:{}/", server.port());
    Ok(EffectServer {
        server,
        url,
        requests,
    })
}

/// Waits until the executor no longer caches the ephemeral `worker` and its compressed layers
/// have no rows.
async fn wait_for_ephemeral_archive(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    worker: &OwnedAgentId,
) -> anyhow::Result<()> {
    within(EVICTION_TIMEOUT, "the agent to leave the cache", async {
        while executor.worker_is_cached(worker).await
            || crate::oplog_sweep::ephemeral_layer_rows(deps, context, &worker.agent_id).await? != 0
        {
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    })
    .await?
}

/// The keyed agent whose constructor failed, and the error of its creation.
struct FailedConstructor {
    worker: OwnedAgentId,
    error: anyhow::Error,
}

/// Creates the keyed agent of `key`, whose constructor fails, and waits until it is `Failed`.
async fn fail_constructor(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    key: &ParsedAgentKey,
) -> anyhow::Result<FailedConstructor> {
    let error = executor
        .start_agent(&component.id, key.clone())
        .await
        .expect_err("create must report the constructor failure");
    let worker = keyed_agent_id(component.environment_id, key);
    executor
        .wait_for_status(&worker, AgentStatus::Failed, GATE_TIMEOUT)
        .await?;
    Ok(FailedConstructor { worker, error })
}

/// The metadata the executor created the cached agent `worker` with.
async fn cached_identity(executor: &TestWorkerExecutor, worker: &OwnedAgentId) -> AgentMetadata {
    executor
        .active_agents()
        .try_get(worker)
        .await
        .unwrap_or_else(|| panic!("{worker} is cached"))
        .get_initial_worker_metadata()
}

/// The parameters of the `Create` entry of `oplog`.
fn create_params(oplog: &[PublicOplogEntryWithIndex]) -> &CreateParams {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Create(params) => Some(params),
            _ => None,
        })
        .expect("Expected a Create entry at the start of the oplog")
}

/// The parameters of the stored `Create` entry of `worker`.
async fn stored_create(worker: &Worker<TestWorkerCtx>) -> anyhow::Result<Box<CreateParameters>> {
    let OplogEntry::Create { parameters, .. } = HasOplog::oplog(worker)
        .read(TEST_READ, OplogIndex::INITIAL)
        .await?
    else {
        panic!("expected stored Create");
    };
    Ok(parameters)
}

/// An `EnvVar` of the agent-rpc test component.
#[derive(FromSchema)]
struct EnvVar {
    key: String,
    value: String,
}

/// The result of `TestAgent.envVarTest` of the agent-rpc test component.
#[derive(FromSchema)]
struct EnvVarReport {
    parent: Vec<EnvVar>,
    child: Vec<EnvVar>,
}

/// The environment variables of `vars` by name.
fn env_var_map(vars: Vec<EnvVar>) -> BTreeMap<String, String> {
    vars.into_iter().map(|var| (var.key, var.value)).collect()
}

macro_rules! method_failure_test {
    ($test_name:ident, $fixture:literal, $agent_type:literal, $declared:literal, $failure:literal) => {
        #[test]
        #[timeout("2m")]
        async fn $test_name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            _tracing: &Tracing,
            #[tagged_as($fixture)] fixture: &PrecompiledComponent,
        ) -> anyhow::Result<()> {
            let ExecutorTest {
                mut executor,
                component,
                ..
            } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
            let failure = $failure;
            let agent = agent_key!($agent_type, failure);
            let worker = executor.start_agent(&component.id, agent.clone()).await?;
            assert_eq!(
                executor
                    .invoke_and_await_typed::<Result<i64, String>>(
                        &component,
                        &agent,
                        $declared,
                        data_value!()
                    )
                    .await?,
                Err("declared error".to_string())
            );
            assert_eq!(
                executor
                    .invoke_and_await_typed::<i64>(&component, &agent, "value", data_value!())
                    .await?,
                0
            );
            let key = IdempotencyKey::fresh();
            let error = executor
                .invoke_and_await_agent_with_key(&component, &agent, &key, failure, data_value!())
                .await
                .expect_err("the method must fail its invocation");
            assert_worker_error!(
                error,
                WorkerExecutorError::InvocationFailed {
                    error: AgentError::InternalError(message),
                    ..
                } if message.contains("method gave up"),
                "the method failure must fail only its invocation"
            );
            assert_eq!(
                executor
                    .invoke_and_await_typed::<i64>(&component, &agent, "value", data_value!())
                    .await?,
                7,
                "a fresh call must observe the mutation made before the failure"
            );
            assert_eq!(
                executor
                    .invoke_and_await_typed::<i64>(&component, &agent, "increment", data_value!())
                    .await?,
                8,
                "the agent must still accept mutations after the failed invocation"
            );
            // The agent stays `Running` until the last invocation has recorded its settlement.
            executor
                .wait_for_status(&worker, AgentStatus::Idle, GATE_TIMEOUT)
                .await?;
            let before = executor.get_oplog_last_index(&worker).await?;
            executor = executor.restart(Teardown::Release).await?;
            let error = executor
                .invoke_and_await_agent_with_key(&component, &agent, &key, failure, data_value!())
                .await
                .expect_err("cold lookup must preserve the original failure");
            assert_worker_error!(
                error,
                WorkerExecutorError::InvocationFailed {
                    error: AgentError::InternalError(message),
                    ..
                } if message.contains("method gave up"),
                "the cold lookup must return the recorded failure"
            );
            assert_eq!(executor.get_oplog_last_index(&worker).await?, before);
            assert_eq!(
                executor
                    .invoke_and_await_typed::<i64>(&component, &agent, "value", data_value!())
                    .await?,
                8,
                "reconstruction must retain the failed mutation and subsequent work"
            );
            assert_eq!(
                executor
                    .invoke_and_await_typed::<i64>(&component, &agent, "increment", data_value!())
                    .await?,
                9
            );
            Ok(())
        }
    };
}

method_failure_test!(
    rust_method_error_fails_only_its_invocation,
    "agent_sdk_rust",
    "RustMethodFailure",
    "declared_error",
    "fail"
);

#[test]
#[timeout("3m")]
async fn a_stop_after_a_method_error_settles_without_repeating_its_mutation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for durable in [true, false] {
        for restart in [false, true] {
            let context = TestContext::new(last_unique_id);
            let mut executor = start(deps, &context).await?;
            let component = executor
                .component_dep(&context.default_environment_id, fixture)
                .store()
                .await?;
            let name = agent_key!(
                if durable {
                    "RustMethodFailure"
                } else {
                    "RustEphemeralMethodFailure"
                },
                format!("late-stop-{restart}")
            );
            let key = IdempotencyKey::fresh();
            let id = if durable {
                executor.start_agent(&component.id, name.clone()).await?
            } else {
                ephemeral_agent_id(&executor, component.environment_id, &name, &key, "fail")
            };
            let mut result_gate = executor
                .gate_after_next_append(&id.agent_id, |entry| {
                    matches!(entry, OplogEntry::AgentInvocationFailed { .. })
                })
                .await;
            let invocation = tokio::spawn({
                let executor = executor.clone();
                let component = component.clone();
                let name = name.clone();
                let key = key.clone();
                async move {
                    executor
                        .invoke_and_await_agent_with_key(
                            &component,
                            &name,
                            &key,
                            "fail",
                            data_value!(),
                        )
                        .await
                }
            });
            result_gate.entered().await;
            let worker = executor.active_agent(&id).await.unwrap().primary();
            let kind = if restart {
                InterruptKind::Restart
            } else {
                InterruptKind::Interrupt(Timestamp::now_utc())
            };
            let mut stopped = worker.set_interrupting(kind).await?.unwrap();
            worker.join_accepted_stops_for_test().await?;
            result_gate.release();
            tokio::time::timeout(Duration::from_secs(30), stopped.recv()).await??;
            let error = invocation
                .await?
                .expect_err("the recorded method error is retained");
            assert!(format!("{error:#}").contains("method gave up"), "{error:#}");
            let entries = worker
                .oplog()
                .read_exact(
                    TEST_READ,
                    OplogIndex::INITIAL,
                    worker.oplog().current_oplog_index().await.as_u64(),
                )
                .await?;
            let failed = entries
                .values()
                .find_map(|entry| match entry {
                    OplogEntry::AgentInvocationFailed {
                        invocation_id,
                        awaits_settlement: true,
                        ..
                    } => Some(*invocation_id),
                    _ => None,
                })
                .expect("the method error was recorded at return");
            assert_eq!(entries.values().filter(|entry| matches!(entry,
                OplogEntry::AgentInvocationSettled { invocation_id, .. } if *invocation_id == failed
            )).count(), 1);
            assert!(
                !entries
                    .values()
                    .any(|entry| matches!(entry, OplogEntry::Error { .. })),
                "the lifecycle stop must not fail completed work: {entries:?}"
            );
            drop(worker);
            executor.release().await?;
            executor = start(deps, &context).await?;
            let error = executor
                .invoke_and_await_agent_with_key(&component, &name, &key, "fail", data_value!())
                .await
                .expect_err("cold lookup retains the recorded method failure");
            assert!(format!("{error:#}").contains("method gave up"), "{error:#}");
            if durable {
                executor.resume(&id, false).await?;
                assert_eq!(
                    executor
                        .invoke_and_await_agent(&component, &name, "value", data_value!(),)
                        .await?
                        .into_typed::<i64>()?,
                    7,
                    "reconstruction must not repeat the failed mutation"
                );
            }
            let after = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
            assert_eq!(after.iter().filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationSettled(params) if params.invocation_id == failed
            )).count(), 1, "cold lookup/reconstruction must not settle the method twice");
        }
    }
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a_stronger_stop_during_settlement_proof_leaves_the_result_for_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stopped_settlement_proof_loses_authority(last_unique_id, deps, fixture, false).await
}

#[test]
#[timeout("2m")]
async fn a_fenced_settlement_preserves_the_committed_result_for_the_new_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stopped_settlement_proof_loses_authority(last_unique_id, deps, fixture, true).await
}

async fn stopped_settlement_proof_loses_authority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    fence: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let name = agent_key!("RustMethodFailure", "stronger-stop-during-settlement");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    let mut returned = executor
        .gate_after_next_append(&id.agent_id, |entry| {
            matches!(entry, OplogEntry::AgentInvocationFailed { .. })
        })
        .await;
    let key = IdempotencyKey::fresh();
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, "fail", data_value!())
                .await
        }
    });
    returned.entered().await;
    let worker = executor.active_agent(&id).await.unwrap().primary();
    // Fold the prefix committed by the append gate before checking the invocation's calls.
    worker
        .commit_oplog_and_update_state(CommitLevel::Always)
        .await?;
    let mut check = executor.gate_next_call_check(&id.agent_id);
    let mut receipt = worker
        .set_interrupting(InterruptKind::Restart)
        .await?
        .unwrap();
    worker.join_accepted_stops_for_test().await?;
    worker.get_last_known_status().await;
    returned.release();
    within(GATE_TIMEOUT, "the open-call check", check.entered()).await?;
    let prefix = executor.stored_oplog(&id.agent_id).await;
    if fence {
        take_agent_oplog_over_at_epoch(deps, &context, &id, 1).await?;
    } else {
        worker
            .set_interrupting(InterruptKind::ShardLost)
            .await?
            .expect("shard loss supersedes the pending nonterminal restart");
        worker.join_accepted_stops_for_test().await?;
    }
    check.release();
    tokio::time::timeout(Duration::from_secs(30), receipt.recv()).await??;
    worker.wait_for_stopped_cleanup_for_test().await?;
    let failure = invocation
        .await?
        .expect_err("the recorded error is retained");
    assert!(
        format!("{failure:#}").contains("method gave up"),
        "{failure:#}"
    );
    let entries = executor.stored_oplog(&id.agent_id).await;
    assert_eq!(
        entries, prefix,
        "the retired generation must append nothing"
    );
    let failed = entries
        .iter()
        .find_map(|entry| match entry {
            OplogEntry::AgentInvocationFailed { invocation_id, .. } => Some(*invocation_id),
            _ => None,
        })
        .unwrap();
    assert!(
        !entries.iter().any(|entry| matches!(entry,
            OplogEntry::AgentInvocationSettled { invocation_id, .. } if *invocation_id == failed
        )),
        "the retired generation must not settle after its open-call check"
    );
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        OplogEntry::Error { .. } | OplogEntry::Interrupted { .. } | OplogEntry::Suspend { .. }
    )));
    drop(worker);
    executor.release().await?;
    executor = start(deps, &context).await?;
    if fence {
        let assigned = executor
            .client
            .clone()
            .assign_shards(AssignShardsRequest {
                shard_epochs: vec![ShardEpochEntry {
                    shard_id: Some(GrpcShardId { value: 0 }),
                    epoch: 1,
                }],
                number_of_shards: 1,
                revision: 1,
                incarnation_id: "5eed0000-0000-4000-8000-000000000001".into(),
                executor_count: 1,
            })
            .await?
            .into_inner();
        assert!(matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ));
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &name, "value", data_value!())
            .await?
            .into_typed::<i64>()?,
        7
    );
    let after = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(
        after
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationSettled(params) if params.invocation_id == failed
            ))
            .count(),
        1,
        "the replacement generation settles the recorded result once"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a_stop_after_ephemeral_construction_fails_the_pending_method_without_reexecution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let name = agent_key!("RustEphemeralMethodFailure", "stop-after-constructor");
    let key = IdempotencyKey::fresh();
    let id = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &name,
        &key,
        "increment",
    );
    let mut constructor = executor
        .gate_next_invocation_finished_append(&id.agent_id)
        .await;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "increment",
                    data_value!(),
                )
                .await
        }
    });
    constructor.entered().await;
    let worker = executor.active_agent(&id).await.unwrap().primary();
    let mut receipt = worker
        .set_interrupting(InterruptKind::Suspend(Timestamp::now_utc()))
        .await?
        .unwrap();
    worker.join_accepted_stops_for_test().await?;
    constructor.release();
    tokio::time::timeout(Duration::from_secs(30), receipt.recv()).await??;
    worker.wait_for_stopped_cleanup_for_test().await?;
    tokio::time::timeout(Duration::from_secs(30), invocation)
        .await??
        .expect_err("discarding a begun ephemeral Store fails its pending method");
    let before = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let constructor_id = before
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentInitialization(call) => Some(call.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .expect("the constructor started");
    assert_eq!(before.iter().filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationSettled(params) if params.invocation_id == constructor_id
    )).count(), 1, "the constructor settled before the pending method failed");
    assert_eq!(before.iter().filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationFinished(params) if params.invocation_id == constructor_id
    )).count(), 1, "the constructor retains its successful result");
    assert!(!before.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationStarted(params) if matches!(&params.invocation,
            PublicAgentInvocation::AgentMethodInvocation(method) if method.method_name == "increment"
        )
    )));
    drop(worker);
    executor.release().await?;
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent_with_key(&component, &name, &key, "increment", data_value!())
        .await
        .expect_err("cold acquisition must not execute a begun ephemeral owner");
    let after = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(
        after
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(params) if matches!(&params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method) if method.method_name == "increment"
                )
            ))
            .count(),
        0
    );
    Ok(())
}

/// The input of `A2aHandlerAgent.on_message`: a standard multimodal value with
/// one text part.
fn a2a_message(text: &str) -> TypedSchemaValue {
    golem_common::schema::build_input_record(vec![TypedSchemaValue::new(
        SchemaGraph {
            defs: vec![],
            root: multimodal::standard_multimodal_schema_type(),
        },
        multimodal::standard_multimodal_value(&[StandardPart::text(text)]),
    )])
    .unwrap()
}

/// The error that the A2A handler fixtures return for a message whose first part is `reject`.
const HANDLER_REJECTION: &str = "rejected by the handler";

/// The declared errors of the A2A handler fixtures. `Rejected` completes an A2A task as
/// rejected.
#[derive(Debug, PartialEq, FromSchema)]
enum HandlerError {
    Rejected(String),
    Unavailable(String),
}

/// The reply of a handler with declared errors.
type HandlerReply = Result<Vec<StandardPart>, HandlerError>;

/// The reply of the first accepted message: the message and the count of handled messages.
fn first_accepted_reply() -> Vec<StandardPart> {
    vec![
        StandardPart::text("hello"),
        StandardPart::data(r#"{"handled":1}"#),
    ]
}

/// The names an A2A handler fixture gives its agent type and methods.
struct A2aHandlerNames {
    agent_type: &'static str,
    on_message: &'static str,
    handled: &'static str,
}

#[test]
#[timeout("2m")]
async fn a2a_handler_rejection_completes_its_invocation_without_a_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    a2a_handler_rejection(
        last_unique_id,
        deps,
        fixture,
        A2aHandlerNames {
            agent_type: "A2aHandlerAgent",
            on_message: "on_message",
            handled: "handled",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn moonbit_a2a_handler_rejection_completes_its_invocation_without_a_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_moonbit")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    a2a_handler_rejection(
        last_unique_id,
        deps,
        fixture,
        A2aHandlerNames {
            agent_type: "MoonBitA2aHandler",
            on_message: "on_message",
            handled: "handled",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn scala_a2a_handler_rejection_completes_its_invocation_without_a_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("tool_streaming_scala")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    a2a_handler_rejection(
        last_unique_id,
        deps,
        fixture,
        A2aHandlerNames {
            agent_type: "ScalaA2aHandler",
            on_message: "onMessage",
            handled: "handled",
        },
    )
    .await
}

/// A rejection is the declared `rejected` error of a completed invocation: it
/// starts no retry, the agent serves the next message, and lookup by the same
/// idempotency key after a restart returns it without running the handler.
async fn a2a_handler_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    names: A2aHandlerNames,
) -> anyhow::Result<()> {
    let ExecutorTest {
        mut executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!(names.agent_type, "rejection");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let rejected: HandlerReply = Err(HandlerError::Rejected(HANDLER_REJECTION.to_string()));

    // A rejected message completes its invocation.
    let key = IdempotencyKey::fresh();
    let reply = executor
        .invoke_and_await_typed_with_key::<HandlerReply>(
            &component,
            &agent,
            &key,
            names.on_message,
            a2a_message("reject"),
        )
        .await?;
    assert_eq!(
        reply, rejected,
        "a rejection is the declared `rejected` error of a completed invocation"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&oplog).assert_settled();
    assert_eq!(
        oplog.count_of(|entry| matches!(
            entry,
            PublicOplogEntry::Error(_) | PublicOplogEntry::AgentInvocationFailed(_)
        )),
        0,
        "a rejection must not fail the invocation or start the retry policy"
    );
    let handled = executor
        .invoke_and_await_typed::<u32>(&component, &agent, names.handled, data_value!())
        .await?;
    assert_eq!(handled, 0);

    // The agent keeps serving messages.
    let reply = executor
        .invoke_and_await_typed::<HandlerReply>(
            &component,
            &agent,
            names.on_message,
            a2a_message("hello"),
        )
        .await?;
    assert_eq!(
        reply,
        Ok(first_accepted_reply()),
        "the agent must keep serving messages after a rejection"
    );

    // Lookup by the same key after a restart returns the recorded rejection. The reply arrives
    // at the result, before the `AgentInvocationSettled` of the invocation.
    crate::http::settled_oplog(&executor, &worker).await?;
    let before = executor.get_oplog_last_index(&worker).await?;
    executor = executor.restart(Teardown::Release).await?;
    let reply = executor
        .invoke_and_await_typed_with_key::<HandlerReply>(
            &component,
            &agent,
            &key,
            names.on_message,
            a2a_message("reject"),
        )
        .await?;
    assert_eq!(reply, rejected, "lookup must keep the rejection");
    assert_eq!(
        executor.get_oplog_last_index(&worker).await?,
        before,
        "lookup must not run the handler again"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a2a_handler_that_throws_fails_only_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("TsA2aHandler", "throwing");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;

    // A throwing handler fails only its invocation.
    let failure = executor
        .invoke_and_await_agent(&component, &agent, "onMessage", a2a_message("fail"))
        .await
        .expect_err("a throwing handler must fail its invocation");
    assert_worker_error!(
        failure,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(message),
            ..
        } if message.contains("handler gave up"),
        "a throwing handler must fail its invocation with its error"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogRules::of(&oplog).failed(Count::exactly(1)).check();
    assert_ne!(
        executor.get_worker_metadata(&worker).await?.status,
        AgentStatus::Failed,
        "a throwing handler must not fail the agent"
    );

    // The agent still rejects and accepts the next messages. The TS handler declares its
    // rejection as a plain string.
    let rejected = executor
        .invoke_and_await_typed::<Result<Vec<StandardPart>, String>>(
            &component,
            &agent,
            "onMessage",
            a2a_message("reject"),
        )
        .await?;
    assert_eq!(rejected, Err(HANDLER_REJECTION.to_string()));
    let accepted = executor
        .invoke_and_await_typed::<Result<Vec<StandardPart>, String>>(
            &component,
            &agent,
            "onMessage",
            a2a_message("hello"),
        )
        .await?;
    assert_eq!(
        accepted,
        Ok(first_accepted_reply()),
        "the agent must serve the next message after a throwing handler"
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn native_json_survives_rpc_and_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("RichTypesAgent", "json-history");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let values = vec![
        serde_json::json!({"b": [1, null, {"x": "y"}], "a": 1.5}),
        serde_json::json!([false, 7, null]),
        serde_json::Value::Null,
    ];
    for value in &values {
        let returned = executor
            .invoke_and_await_agent(&component, &agent, "echo_json", data_value!(value.clone()))
            .await?
            .into_typed::<serde_json::Value>()?;
        assert_eq!(&returned, value);
    }
    let returned = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "rpc_json",
            data_value!(values[0].clone()),
        )
        .await?
        .into_typed::<serde_json::Value>()?;
    assert_eq!(returned, values[0]);
    let target = agent_key!("RichTypesAgent", "json-rpc-target");
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    assert_json_history(&executor, &component, &agent, &values).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    assert_json_history(&executor, &component, &agent, &values).await?;
    assert_json_history(&executor, &component, &target, &values[..1]).await?;
    for worker in [&worker, &target_worker] {
        let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
        OplogShape::of(&oplog).assert_settled();
    }
    let fresh = serde_json::json!({"after": [true, 19]});
    executor
        .invoke_and_await_agent(&component, &target, "echo_json", data_value!(fresh.clone()))
        .await?;
    assert_json_history(&executor, &component, &target, &[values[0].clone(), fresh]).await?;
    Ok(())
}

async fn assert_json_history(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    expected: &[serde_json::Value],
) -> anyhow::Result<()> {
    let actual = executor
        .invoke_and_await_agent(component, agent, "json_values", data_value!())
        .await?
        .into_typed::<Vec<serde_json::Value>>()?;
    assert_eq!(
        actual, expected,
        "replay must retain JSON values without repeating an RPC effect"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn method_failure_tail_survives_cold_lookup_and_state_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("RustMethodFailure", "cold-failure-tail");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let failure = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "fail", data_value!())
        .await
        .expect_err("the invocation must fail");
    assert_rust_method_gave_up(&failure);
    let before = executor.get_oplog_last_index(&worker).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let failure = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "fail", data_value!())
        .await
        .expect_err("cold lookup must retain the failure");
    assert_rust_method_gave_up(&failure);
    assert_eq!(
        executor.get_oplog_last_index(&worker).await?,
        before,
        "lookup must not activate the guest or record a second execution"
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(&component, &agent, "value", data_value!())
            .await?,
        7
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(&component, &agent, "increment", data_value!())
            .await?,
        8
    );
    let invocation_id = executor
        .external_invocation_key(&worker.agent_id, &key, "fail")
        .await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_failed_once(&oplog, invocation_id, 1);
    Ok(())
}

/// A method failure recorded after the method's background work drained follows the `Cancelled`
/// of an awaited call that the method dropped, and that `Cancelled` closes the call's span.
#[test]
#[timeout("2m")]
async fn stream_method_failure_follows_the_cancel_of_a_dropped_awaited_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("RustMethodFailure", "drop-then-fail");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let metadata = executor.get_worker_metadata(&worker).await?;
    let request_key = InvocationRequestKey::external(executor.idempotency_scope(), Some(&key));
    let (_, input) = data_value!().into_parts();
    let invocation = InvocationStart {
        target: Some(id_target(&worker)),
        component_id: Some(component.id.into()),
        method_name: Some("fail_stream_after_dropping_rpc".to_string()),
        input: Some(input.try_into().map_err(anyhow::Error::msg)?),
        allow_streams: true,
        mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
        idempotency_key: Some(key.clone().into()),
        component_owner_account_id: Some(component.account_id.into()),
        environment_id: Some(component.environment_id.into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        freshness_disposition:
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
        attempt_id: Some(uuid::Uuid::new_v4().into()),
        expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
        request_key: Some(request_key.into()),
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let error = executor
        .invoke_agent_session(invocation)
        .await
        .expect_err("the method must fail");
    assert!(
        format!("{error:#}").contains("method gave up after dropping a call (pending: true)"),
        "{error:#}"
    );

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let invoke_start = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        })
        .unwrap_or_else(|| panic!("missing awaited RPC Start: {oplog:#?}"));
    let PublicOplogEntry::Start(start) = &invoke_start.entry else {
        unreachable!()
    };
    let invoke_span = start.span_started.as_ref().unwrap().span_id.clone();
    let cancelled = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled)
            if cancelled.start_index == invoke_start.oplog_index
                && cancelled.span_finished.as_ref().is_some_and(|span| span.span_id == invoke_span))
        })
        .unwrap_or_else(|| panic!("the dropped call has no span-closing Cancelled: {oplog:#?}"));
    let failed = oplog
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFailed(_)))
        .unwrap_or_else(|| panic!("the method failure is not recorded: {oplog:#?}"));
    assert!(
        cancelled.oplog_index < failed.oplog_index,
        "the dropped call's Cancelled must precede the method failure: {oplog:#?}"
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn stream_method_failure_settles_active_http_tail_before_publication_and_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let requests = Arc::new(AtomicUsize::new(0));
    let release_body = Arc::new(tokio::sync::Notify::new());
    let route = {
        let requests = requests.clone();
        let release_body = release_body.clone();
        axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let requests = requests.clone();
                let release_body = release_body.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    axum::response::Response::builder()
                        .header("content-length", "16")
                        .body(axum::body::Body::from_stream(futures::stream::once(
                            async move {
                                release_body.notified().await;
                                Ok::<_, std::convert::Infallible>("effect completed")
                            },
                        )))
                        .unwrap()
                }
            }),
        )
    };
    let server = LocalHttpServer::serve(route).await?;
    let url = format!("http://localhost:{}/", server.port());
    let agent = agent_key!("RustMethodFailure", "stream-failure-tail");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "value", data_value!())
        .await?;
    let mut gate = gate_after_http_effect(&executor, &worker).await;
    let key = IdempotencyKey::fresh();
    let metadata = executor.get_worker_metadata(&worker).await?;
    let invocation_id = executor
        .external_invocation_key(&worker.agent_id, &key, "fail_stream_after_http")
        .await?;
    let invocation = executor
        .invocation(&component, "fail_stream_after_http")
        .on_agent(&worker)
        .with_component_id()
        .allow_streams()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input(data_value!(url))?
        .idempotency_key(&key)
        .with_request_key()
        .build()?;
    let mut failure = Box::pin(executor.invoke_agent_session(invocation));
    tokio::select! {
        _ = gate.entered() => {}
        result = &mut failure => panic!("stream invocation ended before the HTTP checkpoint: {result:?}"),
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let queued = IdempotencyKey::fresh();
    let queued_id = executor
        .external_invocation_key(&worker.agent_id, &queued, "value")
        .await?;
    executor
        .invoke_agent_with_key(&component, &agent, &queued, "value", data_value!())
        .await?;
    drop(gate);
    assert!(
        within(
            UNPUBLISHED_FAILURE_WINDOW,
            "the method failure",
            &mut failure
        )
        .await
        .is_err(),
        "a method failure must not be published while its response-body work is active"
    );
    let held = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        held.starts_of(CONSUME_BODY_CHUNK)
            .iter()
            .any(|start| held.call(start.oplog_index).ends.is_empty()),
        "the host must be waiting for real response-body I/O"
    );
    OplogRules::of(&held).failed(Count::exactly(0)).check();
    assert!(method_invocation_starts(&held, queued_id).is_empty());
    release_body.notify_one();
    let error = failure
        .as_mut()
        .await
        .expect_err("the method must fail after settling its tail");
    assert_rust_method_gave_up(&error);
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<i64>(
                &component,
                &agent,
                &queued,
                "value",
                data_value!()
            )
            .await?,
        7
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(method_invocation_starts(&entries, invocation_id).len(), 1);
    let terminal = entries
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFailed(_)))
        .unwrap()
        .oplog_index;
    let body = entries.starts_of(CONSUME_BODY).first().unwrap().oplog_index;
    let body_end = entries
        .call(body)
        .ends
        .first()
        .expect("the response body must have a completed durable outcome")
        .oplog_index;
    assert!(body_end < terminal);
    drop(failure);

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(&component, &agent, "increment", data_value!())
            .await?,
        8
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "reconstruction must reuse the completed HTTP effect"
    );
    let reconstructed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogRules::of(&reconstructed)
        .failed(Count::exactly(1))
        .check();
    Ok(())
}

#[test]
#[timeout("2m")]
async fn method_failure_repairs_an_incomplete_tail_without_repeating_completed_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let EffectServer {
        server: _server,
        url,
        requests,
    } = counting_effect_server().await?;
    let agent = agent_key!("RustMethodFailure", "incomplete-failure-tail");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "value", data_value!())
        .await?;
    let mut gate = gate_after_http_effect(&executor, &worker).await;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "fail_after_http",
            data_value!(url.clone()),
        )
        .await?;
    gate.entered().await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let queued = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &queued, "value", data_value!())
        .await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogRules::of(&oplog).failed(Count::exactly(0)).check();
    let executor = executor.crash_at_gate(gate).await?;
    let failure = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "fail_after_http",
            data_value!(url),
        )
        .await
        .expect_err("recovery must finish the original failed invocation");
    assert_rust_method_gave_up(&failure);
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<i64>(
                &component,
                &agent,
                &queued,
                "value",
                data_value!()
            )
            .await?,
        7,
        "already queued work must not fail with the method"
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<i64>(&component, &agent, "increment", data_value!())
            .await?,
        8
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "replay must not repeat the completed HTTP effect"
    );
    let invocation_id = executor
        .external_invocation_key(&worker.agent_id, &key, "fail_after_http")
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_failed_once(&entries, invocation_id, 1);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn ephemeral_method_failure_keeps_archived_results_and_never_repairs_a_started_method_completed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    ephemeral_method_failure_keeps_archived_results(last_unique_id, deps, fixture, false).await
}

#[test]
#[timeout("2m")]
async fn ephemeral_method_failure_keeps_archived_results_and_never_repairs_a_started_method_crashed_mid_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    ephemeral_method_failure_keeps_archived_results(last_unique_id, deps, fixture, true).await
}

/// An ephemeral method failure stays terminal, whether the method completed (`incomplete` is
/// false) or the executor crashed after its HTTP effect (`incomplete` is true). Archival and
/// cold lookup do not repeat the HTTP effect.
async fn ephemeral_method_failure_keeps_archived_results(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    incomplete: bool,
) -> anyhow::Result<()> {
    let overrides = TestExecutorOverrides::configured(|config| {
        config.active_agents.ttl = EPHEMERAL_TTL;
        config.oplog.sweep.interval = SWEEP_INTERVAL;
    });
    let ExecutorTest {
        context,
        mut executor,
        component,
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, overrides).await?;
    let EffectServer {
        server: _server,
        url,
        requests,
    } = counting_effect_server().await?;
    let agent = agent_key!(
        "RustEphemeralMethodFailure",
        format!("failure-{incomplete}")
    );
    let key = IdempotencyKey::fresh();
    let worker = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &agent,
        &key,
        "fail_after_http",
    );
    if incomplete {
        let mut gate = gate_after_http_effect(&executor, &worker).await;
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "fail_after_http",
                data_value!(url.clone()),
            )
            .await?;
        gate.entered().await;
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogRules::of(&oplog).failed(Count::exactly(0)).check();
        executor = executor.crash_at_gate(gate).await?;
    }
    let failure = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "fail_after_http",
            data_value!(url.clone()),
        )
        .await
        .expect_err("an ephemeral method failure must remain terminal");
    assert_ephemeral_method_failure(&failure, incomplete);
    if let Err(error) = wait_for_ephemeral_archive(&executor, deps, &context, &worker).await {
        let cached = executor.worker_is_cached(&worker).await;
        let layer_rows =
            crate::oplog_sweep::ephemeral_layer_rows(deps, &context, &worker.agent_id).await?;
        anyhow::bail!(
            "ephemeral cleanup failed: incomplete={incomplete}, cached={cached}, layer_rows={layer_rows}: {error}"
        );
    }
    let invocation_id = executor
        .external_invocation_key(&worker.agent_id, &key, "fail_after_http")
        .await?;
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_failed_once(&entries, invocation_id, usize::from(!incomplete));
    let before = executor.get_oplog_last_index(&worker).await?;
    executor = executor.restart(Teardown::Release).await?;
    let failure = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "fail_after_http",
            data_value!(url.clone()),
        )
        .await
        .expect_err("cold lookup must retain the archived failure");
    assert_ephemeral_method_failure(&failure, incomplete);
    assert_eq!(executor.get_oplog_last_index(&worker).await?, before);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "archival and cold lookup must not repeat HTTP"
    );
    Ok(())
}

/// An ephemeral agent whose method failed is terminal: an incomplete method is refused as a
/// request, and a completed one keeps its recorded failure.
fn assert_ephemeral_method_failure(failure: &anyhow::Error, incomplete: bool) {
    if incomplete {
        assert_worker_error!(
            failure,
            WorkerExecutorError::InvalidRequest { details }
                if details == "An ephemeral agent cannot accept another invocation or be resumed"
        );
    } else {
        assert_rust_method_gave_up(failure);
    }
}

#[test]
#[timeout("1m")]
async fn constructor_failure_refuses_admission_on_an_already_acquired_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        mut executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("RustMethodFailure", "fail-constructor");
    let worker_id = keyed_agent_id(component.environment_id, &agent);
    let creation_error = executor
        .start_agent(&component.id, agent)
        .await
        .expect_err("create must report the constructor failure");
    assert!(format!("{creation_error:#}").contains("constructor gave up"));
    // Use the acquired shell directly, as ingress does if construction fails after acquisition.
    let mut worker = executor.active_agent(&worker_id).await.unwrap().primary();
    executor
        .wait_for_status(&worker_id, AgentStatus::Failed, GATE_TIMEOUT)
        .await?;

    for cold in [false, true] {
        if cold {
            drop(worker);
            executor = executor.restart(Teardown::Release).await?;
            let healthy = agent_key!("RustMethodFailure", "healthy-after-restart");
            let healthy_id = executor.start_agent(&component.id, healthy.clone()).await?;
            assert_eq!(
                executor
                    .invoke_and_await_typed::<i64>(&component, &healthy, "increment", data_value!())
                    .await?,
                1
            );
            let healthy_worker = executor.active_agent(&healthy_id).await.unwrap().primary();
            worker = Worker::get_exact_existing_suspended(healthy_worker.all(), &worker_id).await?;
        }
        let before = executor.stored_oplog(&worker_id.agent_id).await;
        for scheduled in [false, true] {
            let invocation = AgentInvocation::AgentMethod {
                ancestors: Default::default(),
                idempotency_key: InvocationId(uuid::Uuid::new_v4()),
                method_name: "value".to_string(),
                allow_streams: false,
                input: data_value!().into_parts().1.try_into().unwrap(),
                invocation_context: InvocationContextStack::fresh(),
                caller: callers::anonymous(),
                scope_card: None,
            };
            let error = if scheduled {
                worker
                    .schedule_invocation(invocation, jiff::Timestamp::now() + FAR_FUTURE)
                    .await
                    .expect_err("a failed constructor must refuse a new schedule")
            } else {
                match worker.clone().invoke(invocation).await {
                    Err(error) => error,
                    Ok(_) => panic!("a failed constructor accepted work that can never run"),
                }
            };
            assert!(
                matches!(&error, WorkerExecutorError::PreviousInvocationFailed { .. }),
                "unexpected admission error: {error:#}"
            );
            assert!(format!("{error:#}").contains("constructor gave up"));
        }
        assert_eq!(executor.stored_oplog(&worker_id.agent_id).await, before);
        assert_eq!(
            executor.get_worker_metadata(&worker_id).await?.status,
            AgentStatus::Failed
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_rust_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture,
            agent_type: "RustMethodFailure",
            name: "fail-constructor",
            method: "value",
            detail: "constructor gave up",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_rust_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture,
            agent_type: "RustMethodFailure",
            name: "panic-control",
            method: "panic",
            detail: "method panicked",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_go_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] go_fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture: go_fixture,
            agent_type: "CounterAgent",
            name: "fail-constructor",
            method: "value",
            detail: "wasm trap",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_scala_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("tool_streaming_scala")] scala_fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture: scala_fixture,
            agent_type: "ScalaMethodFailure",
            name: "fail-constructor",
            method: "value",
            detail: "ScalaMethodFailureImpl",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_effect_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("permissions_effect")] effect_fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture: effect_fixture,
            agent_type: "EffectMethodFailure",
            name: "fail-constructor",
            method: "value",
            detail: "constructor gave up",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_ts_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] ts_fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture: ts_fixture,
            agent_type: "TsMethodFailure",
            name: "fail-constructor",
            method: "value",
            detail: "constructor gave up",
        },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn method_failure_classification_keeps_constructors_and_rust_panics_fatal_moonbit_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("tool_streaming_moonbit")] moonbit_fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    fatal_control_stays_fatal(
        deps,
        last_unique_id,
        FatalControl {
            fixture: moonbit_fixture,
            agent_type: "MoonBitMethodFailure",
            name: "fail-constructor",
            method: "value",
            detail: "constructor gave up",
        },
    )
    .await
}

/// A fatal control: an agent whose constructor fails (`name` is `fail-constructor`) or whose
/// `method` panics, and the text its failure carries.
struct FatalControl<'a> {
    fixture: &'a PrecompiledComponent,
    agent_type: &'static str,
    name: &'static str,
    method: &'static str,
    detail: &'static str,
}

/// The control fails fatally, records no `AgentInvocationFailed`, and rejects a later
/// invocation before and after a restart.
async fn fatal_control_stays_fatal(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    control: FatalControl<'_>,
) -> anyhow::Result<()> {
    let FatalControl {
        fixture,
        agent_type,
        name,
        method,
        detail,
    } = control;
    let ExecutorTest {
        mut executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!(agent_type, name);
    let worker = if name == "fail-constructor" {
        fail_constructor(&executor, &component, &agent)
            .await?
            .worker
    } else {
        executor.start_agent(&component.id, agent.clone()).await?
    };
    let key = IdempotencyKey::fresh();
    let failure = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, method, data_value!())
        .await
        .expect_err("the control must remain fatal");
    assert_worker_error!(
        failure,
        WorkerExecutorError::PreviousInvocationFailed { error, stderr }
            | WorkerExecutorError::InvocationFailed { error, stderr }
            if error.message().contains(detail) || stderr.contains(detail),
        "the fatal control must fail with {detail:?}"
    );
    for cold in [false, true] {
        if cold {
            executor = executor.restart(Teardown::Release).await?;
        }
        let failure = executor
            .invoke_and_await_agent(&component, &agent, "value", data_value!())
            .await
            .expect_err("a fatal control must reject a later invocation");
        let expected = if !cold {
            None
        } else if matches!(agent_type, "ScalaMethodFailure" | "EffectMethodFailure") {
            Some("golem:agent/guest@2.0.0#initialize")
        } else {
            Some(detail)
        };
        // Warm, the variant is the whole check; cold, the recorded failure must also name its
        // cause.
        assert_worker_error!(
            failure,
            WorkerExecutorError::PreviousInvocationFailed { error, stderr }
                if expected.is_none_or(|expected| {
                    error.message().contains(expected) || stderr.contains(expected)
                }),
            "a fatal control must reject a later invocation (cold: {cold})"
        );
        assert_eq!(
            executor.get_worker_metadata(&worker).await?.status,
            AgentStatus::Failed
        );
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogRules::of(&oplog).failed(Count::exactly(0)).check();
    }
    Ok(())
}

#[test]
#[timeout("2m")]
async fn method_failure_replay_rejects_success_or_trap_in_place_of_a_local_terminal_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    forged_method_failure_fails_replay_closed(last_unique_id, deps, fixture, "value").await
}

#[test]
#[timeout("2m")]
async fn method_failure_replay_rejects_success_or_trap_in_place_of_a_local_terminal_trap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    forged_method_failure_fails_replay_closed(last_unique_id, deps, fixture, "panic").await
}

/// Forges a recorded method failure for a started call of `method`, which actually succeeds
/// (`value`) or traps (`panic`). Replay fails closed, and the recorded outcome stays.
async fn forged_method_failure_fails_replay_closed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    method: &str,
) -> anyhow::Result<()> {
    let ExecutorTest {
        mut executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("RustMethodFailure", format!("mismatched-{method}"));
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "value", data_value!())
        .await?;
    let mut gate = executor
        .gate_after_next_append(&worker.agent_id, |entry| {
            matches!(entry, OplogEntry::AgentInvocationStarted { .. })
        })
        .await;
    let key = IdempotencyKey::fresh();
    let invocation_id = executor
        .external_invocation_key(&worker.agent_id, &key, method)
        .await?;
    executor
        .invoke_agent_with_key(&component, &agent, &key, method, data_value!())
        .await?;
    gate.entered().await;
    // The gate holds the status actor's append receipt, so inspect storage directly.
    let entries = executor.stored_oplog(&worker.agent_id).await;
    let anchor = OplogIndex::from_u64(
        *entries
            .invocation(&invocation_id)
            .started
            .first()
            .expect("the gated invocation start must be committed") as u64
            + 1,
    );
    // Deliberately forge an incompatible completed outcome. Reconstruction must not
    // accept a successful body or an actual Wasm trap as the recorded method error.
    let terminal = OplogEntry::agent_invocation_failed(
        None,
        invocation_id,
        AgentError::InternalError("recorded method failure".into()),
        anchor,
        false,
    );
    let terminal_index = executor
        .commit_oplog_entry_bypassing_worker_status(&worker.agent_id, terminal.clone())
        .await?;
    let persisted_terminal =
        executor.stored_oplog(&worker.agent_id).await[terminal_index.as_u64() as usize - 1].clone();
    executor = executor.crash_at_gate(gate).await?;
    let failure = executor
        .invoke_and_await_agent(&component, &agent, "value", data_value!())
        .await
        .expect_err("incompatible replay must fail closed");
    // Replay reports the divergence as `UnexpectedOplogEntry`. When the resume races other
    // work, the same divergence can surface as a runtime error with the same text.
    assert_worker_error!(
        failure,
        WorkerExecutorError::FailedToResumeAgent { reason, .. }
            if matches!(
                reason.as_ref(),
                WorkerExecutorError::UnexpectedOplogEntry { .. }
            ) || matches!(
                reason.as_ref(),
                WorkerExecutorError::Runtime { details }
                    if details.starts_with("Unexpected oplog entry")
            ),
        "unexpected recovery failure"
    );
    let entries = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(
        &entries[terminal_index.as_u64() as usize - 1],
        &persisted_terminal
    );
    assert_eq!(entries.iter().filter(|entry| matches!(
            entry, OplogEntry::AgentInvocationFailed { start_index, .. } if *start_index == anchor
        )).count(), 1, "recovery must not replace or duplicate the recorded method failure");
    let lookup = executor
        .invoke_agent_session(
            executor
                .lookup(&component)
                .on_agent(&worker)
                .with_component_id()
                .idempotency_key(&IdempotencyKey::new(invocation_id.to_string()))
                .build()?,
        )
        .await
        .expect_err("the original key must keep its recorded failure");
    assert_worker_error!(
        lookup,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(message),
            ..
        } if message == "recorded method failure",
        "recorded outcome changed"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn lookup_of_a_completed_method_returns_its_value_and_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("RpcBlockingCounter", "lookup-value");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "inc_by", data_value!(5u64))
        .await?;
    let key = IdempotencyKey::fresh();
    let awaited = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "get_value", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent, "inc_by", data_value!(2u64))
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker.agent_id, &key, "get_value")
        .await?;

    let lookup = executor
        .invoke_agent_session(
            executor
                .lookup(&component)
                .on_agent(&worker)
                .idempotency_key(&IdempotencyKey::new(invocation_id.to_string()))
                .build()?,
        )
        .await?;
    assert_eq!(lookup.status, Some(InvocationStatus::Complete as i32));
    assert_eq!(lookup.component_revision, Some(component.revision.get()));
    let Some(invocation_session_result::Result::MethodResult(value)) = lookup.result else {
        anyhow::bail!("expected the method result, got {:?}", lookup.result);
    };
    assert_eq!(
        Some(&SchemaValue::try_from(value).map_err(anyhow::Error::msg)?),
        awaited.value()
    );
    assert_eq!(awaited.into_typed::<u64>()?, 5);
    Ok(())
}

method_failure_test!(
    ts_method_error_fails_only_its_invocation,
    "agent_sdk_ts",
    "TsMethodFailure",
    "declaredError",
    "fail"
);
method_failure_test!(
    ts_async_method_error_fails_only_its_invocation,
    "agent_sdk_ts",
    "TsMethodFailure",
    "declaredError",
    "failAsync"
);
method_failure_test!(
    effect_method_error_fails_only_its_invocation,
    "permissions_effect",
    "EffectMethodFailure",
    "declaredError",
    "fail"
);
method_failure_test!(
    scala_method_error_fails_only_its_invocation,
    "tool_streaming_scala",
    "ScalaMethodFailure",
    "declaredError",
    "fail"
);
method_failure_test!(
    scala_async_method_error_fails_only_its_invocation,
    "tool_streaming_scala",
    "ScalaMethodFailure",
    "declaredError",
    "failAsync"
);
method_failure_test!(
    moonbit_method_error_fails_only_its_invocation,
    "tool_streaming_moonbit",
    "MoonBitMethodFailure",
    "declared_error",
    "fail"
);

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn static_config_defaults_and_creation_overrides_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_static_config_reconstruction(last_unique_id, deps, agent_sdk_rust).await
}

#[test]
#[timeout("120s")]
async fn scala_static_config_defaults_and_creation_overrides_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("static_config_scala")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let entry = |path: &str, value: serde_json::Value| AgentConfigEntryDto {
        path: vec![path.into()],
        value: value.into(),
    };
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut component = executor
        .component_dep(&context.default_environment_id, guest)
        .with_agent_config(
            "StaticConfigAgent",
            vec![entry(
                "settings",
                serde_json::json!({ "label": "deployment", "count": 43 }),
            )],
        )
        .store()
        .await?;
    let agent_id = agent_key!("StaticConfigAgent", "creation");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::new(),
            vec![
                entry(
                    "settings",
                    serde_json::json!({ "label": "creation", "count": 59 }),
                ),
                entry("maxChars", serde_json::json!(0)),
                entry("enabled", serde_json::json!(false)),
            ],
        )
        .await?;
    let deployed_agent_id = agent_key!("StaticConfigAgent", "deployment");
    let deployed_worker_id = executor
        .start_agent(&component.id, deployed_agent_id.clone())
        .await?;
    let workers = [&deployed_worker_id, &worker_id];
    let mut reads = [
        (
            &deployed_agent_id,
            "deployment|deployment|UInt(43)|(None,Some(7),retained)|4000|None|true",
        ),
        (
            &agent_id,
            "creation|creation|UInt(59)|(None,Some(7),retained)|0|None|false",
        ),
    ]
    .map(|(id, expected)| (id, format!("{expected};{expected}")));
    for (id, expected) in &reads {
        let actual = executor
            .invoke_and_await_agent(&component, id, "read", data_value!())
            .await?
            .into_typed::<String>()?;
        assert_eq!(&actual, expected);
    }
    let peer = executor
        .invoke_and_await_agent(&component, &deployed_agent_id, "readPeer", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        peer,
        "peer|typed-peer|UInt(71)|(None,Some(7),retained)|0|None|false"
    );
    let mut fresh_reads = Vec::new();
    for (snapshot, label, count, config) in [
        (
            false,
            "new-revision",
            0,
            Some(vec![ConfigBindingDto {
                path: vec!["settings".into()],
                value: serde_json::json!({"label": "new-revision", "count": 0}).into(),
                origins: None,
            }]),
        ),
        (true, "new-revision", 0, None),
        (true, "code-default", 31, Some(vec![])),
    ] {
        component = executor
            .update_component_with(
                &component.id,
                component.revision,
                None,
                Some(BTreeMap::from([(
                    AgentTypeName("StaticConfigAgent".into()),
                    AgentTypeProvisionConfigUpdate {
                        config,
                        ..Default::default()
                    },
                )])),
                vec![],
            )
            .await?;
        if snapshot {
            reads[0].1 = format!(
                "deployment|deployment|UInt(43)|(None,Some(7),retained)|4000|None|true;deployment|{label}|UInt({count})|(None,Some(7),retained)|4000|None|true"
            );
        }
        for ((id, expected), worker) in reads.iter().zip(workers) {
            if snapshot {
                executor
                    .manual_update_worker(worker, component.revision, false)
                    .await?;
            } else {
                executor
                    .auto_update_worker(worker, component.revision, false)
                    .await?;
            }
            let actual = executor
                .invoke_and_await_agent(&component, id, "read", data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(&actual, expected);
            assert_eq!(
                executor
                    .get_worker_metadata(worker)
                    .await?
                    .component_revision,
                component.revision
            );
        }
        let name = format!("fresh-{}", component.revision);
        let fresh_id = agent_key!("StaticConfigAgent", name.clone());
        executor
            .start_agent(&component.id, fresh_id.clone())
            .await?;
        let expected =
            format!("{name}|{label}|UInt({count})|(None,Some(7),retained)|4000|None|true");
        let expected = format!("{expected};{expected}");
        let actual = executor
            .invoke_and_await_agent(&component, &fresh_id, "read", data_value!())
            .await?
            .into_typed::<String>()?;
        assert_eq!(actual, expected);
        fresh_reads.push((fresh_id, expected));
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start(deps, &context).await?;
    for (id, expected) in reads
        .iter()
        .map(|(id, expected)| (*id, expected))
        .chain(fresh_reads.iter().map(|(id, expected)| (id, expected)))
    {
        let actual = executor
            .invoke_and_await_agent(&component, id, "read", data_value!())
            .await?
            .into_typed::<String>()?;
        assert_eq!(&actual, expected);
    }
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    OplogShape::of(&oplog).assert_settled();
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(finished) if finished.method_name.as_deref() == Some("read")))
            .count(),
        5,
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn moonbit_static_config_defaults_and_creation_overrides_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_config_moonbit")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_static_config_reconstruction(last_unique_id, deps, component).await
}

async fn check_static_config_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    guest: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("../../test-data/config-conformance/v1.json"))?;
    let reference = &corpus["reference"];
    let agent_type = reference["agentType"].as_str().unwrap();
    let entries = |layer: &str| {
        reference[layer]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, value)| AgentConfigEntryDto {
                path: vec![path.clone()],
                value: value.clone().into(),
            })
            .collect()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, guest)
        .with_agent_config(agent_type, entries("deployment"))
        .store()
        .await?;
    let agent_id = agent_key!(agent_type, "captured-defaults");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::new(),
            entries("creation"),
        )
        .await?;
    let deployed_agent_id = agent_key!(agent_type, "deployment-defaults");
    let reads = [
        (&deployed_agent_id, &reference["expectedDeploymentRead"]),
        (&agent_id, &reference["expectedRead"]),
    ];
    for (id, expected) in reads {
        let actual = executor
            .invoke_and_await_agent(&component, id, "read", data_value!())
            .await?
            .into_typed::<String>()?;
        assert_eq!(
            &serde_json::from_str::<serde_json::Value>(&actual)?,
            expected
        );
    }

    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start(deps, &context).await?;
    for (id, expected) in reads {
        let actual = executor
            .invoke_and_await_agent(&component, id, "read", data_value!())
            .await?
            .into_typed::<String>()?;
        assert_eq!(
            &serde_json::from_str::<serde_json::Value>(&actual)?,
            expected
        );
    }
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    OplogShape::of(&oplog).assert_settled();
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count(),
        3,
    );
    Ok(())
}

#[test]
#[timeout("300s")]
async fn rust_static_corpus_values_survive_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use serde_json::{Value, json};

    let corpus: Value =
        serde_json::from_str(include_str!("../../test-data/config-conformance/v1.json"))?;
    let mut executed = 0;
    for case in corpus["staticCases"].as_array().unwrap() {
        // The CLI corpus runner owns manifest and catalog rejection, before owner creation.
        if case.get("error").is_some() {
            continue;
        }
        let agent_type = match case["schema"].as_str().unwrap() {
            "reference" => "StaticDefaultsAgent",
            "recordUnion" => "StaticDeliveryAgent",
            "recursive" => "StaticRecursiveAgent",
            "canonicalName" => "StaticNamedAgent",
            "required" => "StaticRequiredAgent",
            "optionalDefault" => "StaticOptionalAgent",
            "emptyValues" => "StaticEmptyAgent",
            other => anyhow::bail!("uncovered static schema {other}"),
        };
        let id = case["id"].as_str().unwrap();
        let layers = case["layers"].as_array().unwrap();
        let mut fills = Vec::new();
        for (name, value) in case["expected"].as_object().unwrap() {
            // Supply independently resolved values; leave absent fields to metadata defaults.
            if !layers.iter().any(|layer| layer.get(name).is_some()) {
                continue;
            }
            fills.push(AgentConfigEntryDto {
                path: vec![name.clone()],
                value: value.clone().into(),
            });
        }
        let mut expected = case["expected"].clone();
        if case["schema"] == "reference" {
            let choice = expected["choice"].as_str().unwrap().to_string();
            let tag = if choice.starts_with("selected:") {
                "Text"
            } else {
                assert!(choice.starts_with("other:"));
                "Other"
            };
            expected["choice"] = json!({tag: choice});
        }
        for mode in ["deployment", "creation"] {
            let context = TestContext::new(last_unique_id);
            let executor = start(deps, &context).await?;
            let component = executor
                .component_dep(&context.default_environment_id, agent_sdk_rust)
                .with_agent_config(
                    agent_type,
                    if mode == "deployment" {
                        fills.clone()
                    } else {
                        vec![]
                    },
                )
                .store()
                .await?;
            let agent_id = agent_key!(agent_type, format!("{id}-{mode}"));
            let worker_id = executor
                .start_agent_with(
                    &component.id,
                    agent_id.clone(),
                    HashMap::new(),
                    if mode == "creation" {
                        fills.clone()
                    } else {
                        vec![]
                    },
                )
                .await?;
            let actual = executor
                .invoke_and_await_agent(&component, &agent_id, "read", data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(
                serde_json::from_str::<Value>(&actual)?,
                expected,
                "{id}/{mode}"
            );
            executor.shutdown_and_wait_for_invocation_loops().await?;
            drop(executor);
            let executor = start(deps, &context).await?;
            let actual = executor
                .invoke_and_await_agent(&component, &agent_id, "read", data_value!())
                .await?
                .into_typed::<String>()?;
            assert_eq!(
                serde_json::from_str::<Value>(&actual)?,
                expected,
                "{id}/{mode}/reconstructed"
            );
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            OplogShape::of(&oplog).assert_settled();
            assert_eq!(
                oplog
                    .iter()
                    .filter(|entry| matches!(
                        &entry.entry,
                        PublicOplogEntry::AgentInvocationFinished(_)
                    ))
                    .count(),
                3,
                "{id}/{mode}: constructor and two reads must finish"
            );
            executor.shutdown_and_wait_for_invocation_loops().await?;
            executed += 1;
        }
    }
    assert_eq!(executed, 22);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_serial_agent_self_rpc_is_a_reentrant_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
    let agent_id = agent_key!("SelfRpcAgent", "worker-name");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "selfRpc", data_value!())
        .await;

    let err = result.expect_err("a serial agent's self-call would wait for its caller");
    assert!(
        err.to_string().contains("reentrant-call"),
        "the self-call fails with reentrant-call instead of hanging: {err}"
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let scope_starts: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.request.is_none() => Some(entry.oplog_index),
            _ => None,
        })
        .collect();
    for start_index in scope_starts {
        assert!(
            !oplog.call(start_index).ends.is_empty(),
            "durable scope opened at {start_index} was not closed"
        );
    }

    Ok(())
}

/// Looks the invocation up until it has a recorded failure that contains `expected`, and returns
/// that failure. A delayed schedule is not found before it starts.
async fn await_recorded_failure(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker: &OwnedAgentId,
    invocation_id: InvocationId,
    expected: &str,
) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
    loop {
        let lookup = executor
            .invoke_agent_session(
                executor
                    .lookup(component)
                    .on_agent(worker)
                    .with_component_id()
                    .idempotency_key(&IdempotencyKey::new(invocation_id.to_string()))
                    .build()?,
            )
            .await;
        let observed = match lookup {
            Err(error)
                if matches!(
                    error.worker_error(),
                    Some(WorkerExecutorError::InvalidRequest { details }) if details.contains(expected)
                ) =>
            {
                return Ok(format!("{error:#}"));
            }
            other => format!("{other:?}"),
        };
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("no recorded failure containing {expected:?}; last lookup: {observed}");
        }
        tokio::time::sleep(LOOKUP_POLL_INTERVAL).await;
    }
}

/// A scheduled call that creates its agent is checked against the revision that the creation
/// selects, even when it is delayed, so a call to a stream method creates nothing. A call to an
/// existing agent is checked only when it executes.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn streaming_schedule_is_rejected_without_creating_or_queueing_a_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let scheduler =
        SqliteSchedulerStorage::configured(&scheduler_sqlite_storage_config(deps, &context))
            .await
            .map_err(anyhow::Error::msg)?;
    let agent_id = agent_key!("StreamingRpcTarget", "rejected-schedule");
    let worker_id = keyed_agent_id(component.environment_id, &agent_id);
    let component_id = component.id.to_string();
    let blobs_before = files_below(&deps.blob_storage_root())?
        .into_iter()
        .filter(|path| path.to_string_lossy().contains(&component_id))
        .collect::<HashSet<_>>();

    for schedule_at in [
        None,
        Some(prost_types::Timestamp {
            seconds: jiff::Timestamp::now().as_second() + DELAYED_SCHEDULE.as_secs(),
            nanos: 0,
        }),
    ] {
        let error = executor
            .invoke_agent_session({
                let mut start = executor
                    .invocation(&component, "produce")
                    .target(key_target(&agent_id)?)
                    .with_component_id()
                    .allow_streams()
                    .mode(AgentInvocationMode::Schedule)
                    .input(data_value!(vec![1_u32, 2, 3]))?
                    .build()?;
                start.schedule_at = schedule_at;
                start.request_key = Some(InvocationRequestKey::external(None, None).into());
                start
            })
            .await
            .expect_err("scheduled streaming invocation must be rejected");
        assert_worker_error!(
            error,
            WorkerExecutorError::InvalidRequest { details }
                if details == "the selected method requires a streaming invocation"
        );
    }

    tokio::time::sleep(DELAYED_SCHEDULE_WINDOW).await;
    assert_eq!(executor.get_worker_metadata_opt(&worker_id).await?, None);
    let assignment = ShardAssignment::unexpiring(1, [ShardId::new(0)]);
    assert_eq!(
        scheduler
            .count_due(jiff::Timestamp::now() + SCHEDULER_HORIZON, &assignment)
            .await?,
        0,
        "rejection must not create an immediate or delayed scheduled action"
    );
    assert_eq!(
        files_below(&deps.blob_storage_root())?
            .into_iter()
            .filter(|path| path.to_string_lossy().contains(&component_id))
            .collect::<HashSet<_>>(),
        blobs_before,
        "rejection must not upload an invocation or result payload"
    );

    // An existing agent may change revision before the call runs, so the call is accepted and
    // fails when it executes.
    let existing_id = agent_key!("StreamingRpcTarget", "existing-schedule");
    let existing_worker = executor
        .start_agent(&component.id, existing_id.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_session(
            executor
                .invocation(&component, "produce")
                .on_agent(&existing_worker)
                .with_component_id()
                .allow_streams()
                .idempotency_key(&key)
                .with_request_key()
                .mode(AgentInvocationMode::Schedule)
                .input(data_value!(vec![1_u32, 2, 3]))?
                .build()?,
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&existing_worker.agent_id, &key, "produce")
        .await?;
    await_recorded_failure(
        &executor,
        &component,
        &existing_worker,
        invocation_id,
        "requires a streaming invocation",
    )
    .await?;
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn invocation_classification_uses_the_existing_workers_component_revision_streaming(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component: streaming_component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let streaming_agent_id = agent_key!("StreamingRpcTarget", "pinned-streaming-revision");
    let streaming_worker_id = executor
        .start_agent(&streaming_component.id, streaming_agent_id.clone())
        .await?;
    executor
        .update_component(&streaming_component.id, &agent_rpc.wasm_name)
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_session(
            executor
                .invocation(&streaming_component, "produce")
                .on_agent(&streaming_worker_id)
                .with_component_id()
                .allow_streams()
                .idempotency_key(&key)
                .with_request_key()
                .mode(AgentInvocationMode::Schedule)
                .input(data_value!(vec![1_u32, 2, 3]))?
                .build()?,
        )
        .await?;
    // The old revision declares `produce` as a stream method, so its scheduled execution fails
    // even though the current revision has no such stream.
    let invocation_id = executor
        .external_invocation_key(&streaming_worker_id.agent_id, &key, "produce")
        .await?;
    await_recorded_failure(
        &executor,
        &streaming_component,
        &streaming_worker_id,
        invocation_id,
        "requires a streaming invocation",
    )
    .await?;
    let streaming_metadata = executor.get_worker_metadata(&streaming_worker_id).await?;
    assert_eq!(
        streaming_metadata.component_revision,
        ComponentRevision::INITIAL
    );
    assert_eq!(streaming_metadata.pending_invocation_count, 0);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn invocation_classification_uses_the_existing_workers_component_revision_stream_free(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component: stream_free_component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
    let stream_free_agent_id = agent_key!("TestAgent", "pinned-stream-free-revision");
    let stream_free_worker_id = executor
        .start_agent(&stream_free_component.id, stream_free_agent_id.clone())
        .await?;
    executor
        .update_component(&stream_free_component.id, &agent_rpc_rust.wasm_name)
        .await?;

    // The updated component does not implement `TestAgent`, so only the ID still reaches it.
    let output = executor
        .invoke_and_await_agent_by_id(
            &stream_free_component,
            &stream_free_worker_id,
            None,
            "run",
            data_value!(0_f64),
        )
        .await?;
    assert_eq!(
        output.into_return_value(),
        Some(SchemaValue::List {
            elements: Vec::new()
        })
    );
    let stream_free_metadata = executor.get_worker_metadata(&stream_free_worker_id).await?;
    assert_eq!(
        stream_free_metadata.component_revision,
        ComponentRevision::INITIAL
    );
    Ok(())
}

/// A same-key external REST retry by ID observes a stream-free result that a public session
/// recorded. Whether the result may cross the REST boundary comes from the component revision
/// that recorded it, so it still holds after a deployment removes the agent type and the agent
/// is reconstructed.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn rest_retry_of_a_session_result_uses_the_recorded_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent = agent_key!("RustMethodFailure", "rest-retry-recorded-revision");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let start_for =
        |executor: &TestWorkerExecutor, target: AgentTarget| -> anyhow::Result<InvocationStart> {
            executor
                .invocation(&component, "increment")
                .with_component_id()
                .idempotency_key(&key)
                .with_request_key()
                .input(data_value!())?
                .target(target)
                .build()
        };
    let rest_retry = async |executor: &TestWorkerExecutor| -> anyhow::Result<_> {
        let mut start = start_for(executor, id_target(&worker))?;
        let (native, _) =
            NativeMethodInput::capture(start.input.take().expect("input"), Vec::new())
                .map_err(anyhow::Error::msg)?;
        start.captured_method_input = Some(
            serialize(&AgentMethodInput::Native(native.for_external_rest()))
                .map_err(anyhow::Error::msg)?,
        );
        Ok(executor.invoke_agent_session(start).await?.result)
    };

    let mut session = start_for(&executor, key_target(&agent)?)?;
    session.allow_streams = true;
    session.attempt_id = Some(uuid::Uuid::new_v4().into());
    let recorded = executor.invoke_agent_session(session).await?.result;
    assert!(recorded.is_some());
    assert_eq!(rest_retry(&executor).await?, recorded);
    let entries = executor.stored_oplog(&worker.agent_id).await;
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        golem_common::model::oplog::OplogEntry::AgentInvocationReturned { .. }
    )));
    assert_eq!(entries.iter().filter(|entry| matches!(entry,
        golem_common::model::oplog::OplogEntry::AgentInvocationFinished {
            method_name: Some(method), result: golem_common::model::oplog::FinishedResult::Payload(_), ..
        } if method == "increment"
    )).count(), 1);
    let public = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(!public.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::StreamSession(record)
            if matches!(golem_common::model::durable_stream::StreamSessionRecord::from_value(record.record.value()),
                Ok(golem_common::model::durable_stream::StreamSessionRecord::RemoteResult(_)))
    )));

    // The latest revision has no `RustMethodFailure` type.
    executor
        .update_component(&component.id, &agent_counters.wasm_name)
        .await?;
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(rest_retry(&executor).await?, recorded);
    assert_eq!(
        executor
            .get_worker_metadata(&worker)
            .await?
            .component_revision,
        ComponentRevision::INITIAL
    );
    Ok(())
}

fn files_below(root: &Path) -> anyhow::Result<HashSet<PathBuf>> {
    fn visit(root: &Path, current: &Path, files: &mut HashSet<PathBuf>) -> anyhow::Result<()> {
        if !current.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(current)? {
            let path = entry?.path();
            if path.is_dir() {
                visit(root, &path, files)?;
            } else {
                files.insert(path.strip_prefix(root)?.to_path_buf());
            }
        }
        Ok(())
    }

    let mut files = HashSet::new();
    visit(root, root, &mut files)?;
    Ok(files)
}

#[test]
#[tracing::instrument]
async fn agent_await_parallel_rpc_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!("TestAgent", unique_id);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor.log_output(&worker_id).await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!(20f64))
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(result.is_ok());
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rpc_created_agents_do_not_inherit_the_caller_environment(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .with_env(
            "TestAgent",
            vec![
                ("ENV1".to_string(), "1".to_string()),
                ("ENV2".to_string(), "2".to_string()),
            ],
        )
        .store()
        .await?;
    let unique_id = context.redis_prefix();
    let agent_id = agent_key!("TestAgent", unique_id);

    let mut env = HashMap::new();
    env.insert("ENV2".to_string(), "22".to_string());
    env.insert("ENV3".to_string(), "33".to_string());

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor.log_output(&worker_id).await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "envVarTest", data_value!())
        .await;

    let child_agent_id = agent_key!("ChildAgent", 0.0f64);
    let child_worker_id = keyed_agent_id(component.environment_id, &child_agent_id);

    executor.check_oplog_is_queryable(&worker_id).await?;
    executor.check_oplog_is_queryable(&child_worker_id).await?;

    let child_metadata = executor.get_worker_metadata(&child_worker_id).await?;
    let parent_identity = cached_identity(&executor, &worker_id).await;
    let child_identity = cached_identity(&executor, &child_worker_id).await;
    assert_eq!(parent_identity.component_id, Some(component.id));
    assert_eq!(
        parent_identity
            .agent_type_name
            .as_ref()
            .map(|name| name.0.as_str()),
        Some("TestAgent")
    );
    assert_eq!(parent_identity.canonical_key, Some(agent_id.to_string()));
    assert_eq!(child_identity.component_id, Some(component.id));
    assert_eq!(
        child_identity
            .agent_type_name
            .as_ref()
            .map(|name| name.0.as_str()),
        Some("ChildAgent")
    );
    assert_eq!(
        child_identity.canonical_key,
        Some(child_agent_id.to_string())
    );

    let result = result?;
    let report = result.into_typed::<EnvVarReport>()?;
    let parent_env_vars = env_var_map(report.parent);
    let child_env_vars = env_var_map(report.child);

    assert_eq!(
        parent_env_vars.into_iter().collect::<Vec<_>>(),
        vec![
            ("ENV1".to_string(), "1".to_string()),
            ("ENV2".to_string(), "22".to_string()),
            ("ENV3".to_string(), "33".to_string()),
            ("GOLEM_AGENT_ID".to_string(), worker_id.agent_id.to_string()),
            ("GOLEM_AGENT_KEY".to_string(), agent_id.to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "TestAgent".to_string()),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
        ]
    );
    // An agent created by RPC does not inherit its caller's environment: the child sees only
    // the component's environment of its own type, which is empty here, and its own identity.
    assert_eq!(
        child_env_vars.into_iter().collect::<Vec<_>>(),
        vec![
            (
                "GOLEM_AGENT_ID".to_string(),
                child_worker_id.agent_id.to_string()
            ),
            ("GOLEM_AGENT_KEY".to_string(), child_agent_id.to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "ChildAgent".to_string()),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
        ]
    );
    assert_eq!(child_metadata.env, HashMap::new());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ephemeral_agent_works(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;

    let agent_id1 = agent_key!("EphemeralEchoAgent", "param1");
    let agent_id2 = agent_key!("EphemeralEchoAgent", "param2");
    let idempotency_key = IdempotencyKey::fresh();
    let result1 = executor
        .invoke_and_await_typed_with_key::<String>(
            &component,
            &agent_id1,
            &idempotency_key,
            "changeAndGet",
            data_value!(),
        )
        .await?;

    let result2 = executor
        .invoke_and_await_typed_with_key::<String>(
            &component,
            &agent_id1,
            &idempotency_key,
            "changeAndGet",
            data_value!(),
        )
        .await?;

    let result3 = executor
        .invoke_and_await_typed::<String>(&component, &agent_id2, "changeAndGet", data_value!())
        .await?;

    let result4 = executor
        .invoke_and_await_typed::<String>(&component, &agent_id2, "changeAndGet", data_value!())
        .await?;

    assert_eq!(result1, "param1!");
    assert_eq!(result2, "param1!");
    assert_eq!(result3, "param2!");
    assert_eq!(result4, "param2!");
    Ok(())
}

#[test]
#[timeout("30s")]
#[tracing::instrument]
async fn ephemeral_agent_rejects_start_when_monthly_memory_is_exhausted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    struct ExhaustedMonthlyMemory;

    #[async_trait]
    impl ResourceLimits for ExhaustedMonthlyMemory {
        async fn initialize_account(
            &self,
            _account_id: AccountId,
        ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
            Ok(Arc::new(AtomicResourceEntry::new_with_monthly_policy(
                MonthlyResourcePolicy {
                    period: AccountUsagePeriod::current(),
                    mode: MonthlyUsageMode::HardLimit,
                    available_fuel: u64::MAX,
                    available_memory_gb_seconds: 0,
                    available_memory_byte_nanoseconds_remainder: 0,
                    available_durable_storage_byte_seconds: u64::MAX,
                    available_durable_storage_byte_nanoseconds_remainder: 0,
                    available_ephemeral_storage_byte_seconds: u64::MAX,
                    available_ephemeral_storage_byte_nanoseconds_remainder: 0,
                },
                usize::MAX,
                usize::MAX,
                u64::MAX,
                AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
            )))
        }
    }

    let context = TestContext::new(last_unique_id);
    let executor =
        start_with_resource_limits(deps, &context, Arc::new(ExhaustedMonthlyMemory)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let error = executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("EphemeralCounter", "monthly-memory-exhausted"),
            "increment",
            data_value!(),
        )
        .await
        .expect_err("exhausted monthly memory must reject ephemeral startup");

    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError { reason }),
            ..
        } if reason == "monthly memory exhausted"
    );
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn immediate_scheduled_ephemeral_invocation_reuses_completed_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;
    let logical_agent_id = agent_key!("EphemeralEchoAgent", "immediate-schedule-retry");
    let idempotency_key = IdempotencyKey::fresh();

    let initial_result = executor
        .invoke_and_await_typed_with_key::<String>(
            &component,
            &logical_agent_id,
            &idempotency_key,
            "changeAndGet",
            data_value!(),
        )
        .await?;
    assert_eq!(initial_result, "immediate-schedule-retry!");

    let worker_id = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &logical_agent_id,
        &idempotency_key,
        "changeAndGet",
    );

    executor
        .invoke_agent_session({
            let mut start = executor
                .invocation(&component, "changeAndGet")
                .on_agent(&worker_id)
                .with_component_id()
                .idempotency_key(&idempotency_key)
                .with_request_key()
                .mode(AgentInvocationMode::Schedule)
                .input(data_value!())?
                .build()?;
            start.constructor = Some(proto_agent_key(&logical_agent_id)?);
            start
        })
        .await?;

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn ephemeral_invocation_lookup_does_not_create_unknown_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;
    let idempotency_key = IdempotencyKey::fresh();
    let worker_id = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &agent_key!("EphemeralEchoAgent", "unknown-lookup"),
        &idempotency_key,
        "changeAndGet",
    );

    executor
        .invoke_agent_session(
            executor
                .lookup(&component)
                .on_agent(&worker_id)
                .with_component_id()
                .idempotency_key(&idempotency_key)
                .build()?,
        )
        .await?;
    assert_eq!(executor.get_worker_metadata_opt(&worker_id).await?, None);

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn scheduled_ephemeral_invocation_uses_schedule_time_component_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;
    let idempotency_key = IdempotencyKey::fresh();
    let logical_agent_id = agent_key!("EphemeralEchoAgent", "scheduled-revision");
    let worker_id = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &logical_agent_id,
        &idempotency_key,
        "changeAndGet",
    );

    executor
        .invoke_agent_session({
            let mut start = executor
                .invocation(&component, "changeAndGet")
                .on_agent(&worker_id)
                .with_component_id()
                .idempotency_key(&idempotency_key)
                .with_request_key()
                .mode(AgentInvocationMode::Schedule)
                .input(data_value!())?
                .build()?;
            start.constructor = Some(proto_agent_key(&logical_agent_id)?);
            start.schedule_at = Some(prost_types::Timestamp {
                seconds: jiff::Timestamp::now().as_second() + EPHEMERAL_SCHEDULE_DELAY.as_secs(),
                nanos: 0,
            });
            start
        })
        .await?;

    let updated_component = executor
        .update_component(&component.id, &constructor_parameter_echo_unnamed.wasm_name)
        .await?;
    assert_ne!(component.revision, updated_component.revision);

    tokio::time::sleep(SCHEDULED_RUN_WAIT).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);

    Ok(())
}

/// Verifies that `AgentMode` is persisted in the `Create` oplog entry of a Durable agent and that
/// the worker is accessible afterwards (i.e. its oplog can be queried using the persisted mode).
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn create_oplog_entry_persists_durable_agent_mode(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .with_agent_config(
            "CounterAgent",
            vec![AgentConfigEntryDto {
                path: vec!["var1".to_string()],
                value: serde_json::Value::String("value1".to_string()).into(),
            }],
        )
        .store()
        .await?;
    let agent_id = agent_key!("CounterAgent", "persistence-test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Drive the agent so that the Create entry has been written
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(create_params(&oplog).agent_mode, AgentMode::Durable);

    // The worker remains queryable using its persisted mode.
    executor.check_oplog_is_queryable(&worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.agent_id, worker_id.agent_id);
    let identity = cached_identity(&executor, &worker_id).await;
    assert_eq!(identity.component_id, Some(component.id));
    assert_eq!(
        identity
            .agent_type_name
            .as_ref()
            .map(|name| name.0.as_str()),
        Some("CounterAgent")
    );
    assert_eq!(identity.canonical_key, Some(agent_id.to_string()));

    let unkeyed_worker_id = create_unkeyed_agent(
        &executor,
        &component,
        &agent_key!("CounterAgent", "unkeyed-persistence"),
    )
    .await?;
    let unkeyed_worker = executor
        .active_agents()
        .try_get(&unkeyed_worker_id)
        .await
        .expect("explicitly created durable agent without a key is cached");
    let unkeyed_metadata = unkeyed_worker.get_initial_worker_metadata();
    assert_eq!(unkeyed_metadata.component_id, Some(component.id));
    assert_eq!(unkeyed_metadata.agent_type_name, identity.agent_type_name);
    assert_eq!(unkeyed_metadata.agent_mode, AgentMode::Durable);
    assert_eq!(unkeyed_metadata.canonical_key, None);
    let parameters = stored_create(&unkeyed_worker).await?;
    assert_eq!(parameters.component_id, Some(component.id));
    assert_eq!(parameters.agent_type_name, unkeyed_metadata.agent_type_name);
    assert_eq!(parameters.canonical_key, None);

    Ok(())
}

/// Verifies that `AgentMode` is persisted in the `Create` oplog entry of an Ephemeral agent.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn create_oplog_entry_persists_ephemeral_agent_mode(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;
    let agent_id = agent_key!("EphemeralEchoAgent", "persistence-test");
    let idempotency_key = IdempotencyKey::fresh();
    let worker_id = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &agent_id,
        &idempotency_key,
        "changeAndGet",
    );

    // Trigger an invocation so the worker has actually been instantiated and Create persisted.
    let identity_executor = executor.clone();
    let component_id = component.id;
    let identity_checked = executor.probe_next_primary_context(&worker_id.agent_id, move |ctx| {
        Box::pin(async move {
            let identity = cached_identity(&identity_executor, ctx.owned_agent_id()).await;
            assert_eq!(identity.component_id, Some(component_id));
            assert_eq!(
                identity
                    .agent_type_name
                    .as_ref()
                    .map(|name| name.0.as_str()),
                Some("EphemeralEchoAgent")
            );
            assert_eq!(identity.canonical_key, None);
            Ok(())
        })
    });
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key,
            "changeAndGet",
            data_value!(),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(create_params(&oplog).agent_mode, AgentMode::Ephemeral);
    identity_checked.await??;
    Ok(())
}

#[test]
#[timeout("60s")]
async fn explicit_structural_ephemeral_creation_has_no_canonical_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;
    let agent_id = agent_key!("EphemeralEchoAgent", "explicit-creation");
    let worker_id = executor
        .create_unkeyed_agent(&component.id, None, agent_id, HashMap::new())
        .await?;
    let worker = executor
        .active_agents()
        .try_get(&worker_id)
        .await
        .expect("explicitly created ephemeral agent is cached");
    let metadata = worker.get_initial_worker_metadata();
    assert_eq!(metadata.agent_mode, AgentMode::Ephemeral);
    let parameters = stored_create(&worker).await?;
    assert_eq!(parameters.agent_mode, AgentMode::Ephemeral);
    assert_eq!(parameters.canonical_key, None);
    assert_eq!(metadata.canonical_key, None);
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn reverted_inactive_ephemeral_agent_stays_inactive(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let logical_agent_id = agent_key!("EphemeralCounter", "reverted-inactive");

    let result = executor
        .invoke_and_await_agent(&component, &logical_agent_id, "increment", data_value!())
        .await?;
    let final_agent_id = result.agent_id().clone();
    executor
        .wait_until_uncached(&final_agent_id, EVICTION_TIMEOUT)
        .await?;

    // The revert reconstructs the agent for observation only and stops it externally before it
    // appends the cut. The retained `Restart` keeps the agent fail-stop afterwards.
    executor
        .revert(
            &final_agent_id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1,
            }),
        )
        .await?;
    let error = executor
        .resume(&final_agent_id, false)
        .await
        .expect_err("an inactive ephemeral agent must not start after a revert");
    assert!(
        error
            .to_string()
            .contains("An ephemeral agent cannot accept another invocation or be resumed"),
        "{error}"
    );
    assert!(
        executor
            .get_oplog(&final_agent_id, OplogIndex::INITIAL)
            .await?
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_))),
        "the revert must be recorded"
    );
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn archived_ephemeral_agent_remains_observable_and_can_be_deleted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo_unnamed")]
    constructor_parameter_echo_unnamed: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, constructor_parameter_echo_unnamed).await?;
    let logical_agent_id = agent_key!("EphemeralEchoAgent", "archived-delete");

    let result = executor
        .invoke_and_await_agent(&component, &logical_agent_id, "changeAndGet", data_value!())
        .await?;
    let final_agent_id = result.agent_id().clone();
    assert_eq!(result.into_typed::<String>()?, "archived-delete!");

    executor
        .wait_until_uncached(&final_agent_id, EVICTION_TIMEOUT)
        .await?;

    let metadata = executor.get_worker_metadata(&final_agent_id).await?;
    assert_eq!(metadata.agent_id, final_agent_id.agent_id);
    assert!(
        !executor
            .get_oplog(&final_agent_id, OplogIndex::INITIAL)
            .await?
            .is_empty()
    );

    executor.delete_worker(&final_agent_id).await?;
    assert_eq!(
        executor.get_worker_metadata_opt(&final_agent_id).await?,
        None
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn ephemeral_agent_fails_terminally_instead_of_restarting_after_live_method_started(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const EXECUTOR_MEMORY_BYTES: u64 = 32 * 1024 * 1024;
    const GROWTH_MARGIN_BYTES: u64 = 512 * 1024;

    let overrides = TestExecutorOverrides::configured(|config| {
        config.memory.system_memory_override = Some(EXECUTOR_MEMORY_BYTES);
        config.memory.worker_memory_ratio = 1.0;
        config.memory.component_size_coefficient = 0.0;
        config.memory.oom_retry_config.min_delay = OOM_RETRY_DELAY;
        config.memory.oom_retry_config.max_delay = OOM_RETRY_DELAY;
    });
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, agent_counters, overrides).await?;
    let blocker_agent = agent_key!("Counter", "ephemeral-restart-blocker");
    let blocker_worker = executor
        .start_agent(&component.id, blocker_agent.clone())
        .await?;
    let blocker_owned = blocker_worker.clone();
    executor
        .wait_for_status(&blocker_worker, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    let blocker_bytes = executor.worker_memory_requirement(&blocker_owned).await?;
    assert!(blocker_bytes > GROWTH_MARGIN_BYTES);
    let growth_bytes = EXECUTOR_MEMORY_BYTES - blocker_bytes - GROWTH_MARGIN_BYTES;

    // A running worker cannot be evicted, so the growth traps with out-of-memory.
    executor
        .invoke_agent(
            &component,
            &blocker_agent,
            "busy_for",
            data_value!(BLOCKER_BUSY_MS),
        )
        .await?;
    executor
        .wait_for_status(&blocker_worker, AgentStatus::Running, GATE_TIMEOUT)
        .await?;

    let ephemeral_agent = agent_key!("EphemeralCounter", "ephemeral-restart-growing");
    let idempotency_key = IdempotencyKey::fresh();
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &ephemeral_agent,
            &idempotency_key,
            "allocate_memory",
            data_value!(u32::try_from(growth_bytes)?),
        )
        .await;
    let error = result.expect_err("the accepted invocation must fail terminally");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::OutOfMemory,
            ..
        }
    );

    let worker = ephemeral_agent_id(
        &executor,
        component.environment_id,
        &ephemeral_agent,
        &idempotency_key,
        "allocate_memory",
    );
    executor
        .wait_until_uncached(&worker, EVICTION_TIMEOUT)
        .await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let method_starts: Vec<_> = oplog
        .method_starts("allocate_memory")
        .iter()
        .map(|entry| entry.oplog_index)
        .collect();
    assert_eq!(method_starts.len(), 1, "{oplog:#?}");
    let method_start = method_starts[0];
    let finishes: Vec<_> = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .map(|entry| entry.oplog_index)
        .collect();
    OplogRules::of(&oplog).finished(Count::exactly(1)).check();
    assert!(finishes[0] < method_start, "only the constructor finished");
    assert!(
        oplog.iter().any(|entry| entry.oplog_index > method_start
            && matches!(entry.entry, PublicOplogEntry::Error(_))),
        "{oplog:#?}"
    );
    assert!(
        !oplog.iter().any(|entry| entry.oplog_index > method_start
            && matches!(entry.entry, PublicOplogEntry::Restart(_))),
        "{oplog:#?}"
    );
    assert_eq!(
        executor.get_worker_metadata(&worker).await?.status,
        AgentStatus::Failed
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn ephemeral_agent_fails_terminally_when_active_memory_limit_is_lowered(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const ALLOCATION: u32 = 16 * 1024 * 1024;
    const METHOD: &str = "allocate_memory_and_busy_for";
    let registry = Arc::new(MutableResourceLimitsRegistry::new(MonthlyResourcePolicy {
        period: AccountUsagePeriod::current(),
        mode: MonthlyUsageMode::HardLimit,
        available_fuel: u64::MAX,
        available_memory_gb_seconds: u64::MAX,
        available_memory_byte_nanoseconds_remainder: 0,
        available_durable_storage_byte_seconds: u64::MAX,
        available_durable_storage_byte_nanoseconds_remainder: 0,
        available_ephemeral_storage_byte_seconds: u64::MAX,
        available_ephemeral_storage_byte_nanoseconds_remainder: 0,
    }));
    let shutdown = CancellationToken::new();
    let _cancel_on_drop = shutdown.clone().drop_guard();
    let metering = ResourceUsageMeteringConfig::default();
    let limits = ResourceLimitsGrpc::new(
        registry.clone(),
        METERING_BATCH_INTERVAL,
        Duration::ZERO,
        metering,
        shutdown,
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits,
        Arc::new(move |config| config.resource_usage_metering = metering),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("EphemeralCounter", "active-memory-limit");
    let key = IdempotencyKey::fresh();
    let worker = ephemeral_agent_id(&executor, component.environment_id, &agent, &key, METHOD);
    let invocation = executor.invoke_and_await_agent_with_key(
        &component,
        &agent,
        &key,
        METHOD,
        data_value!(ALLOCATION, ACTIVE_METHOD_BUSY_MS),
    );
    let lower_limit = async {
        within(
            MEMORY_GROWTH_TIMEOUT,
            "the active method to grow its memory",
            async {
                loop {
                    if let Ok(oplog) = executor.get_oplog(&worker, OplogIndex::INITIAL).await
                        && let Some(start) = oplog.method_starts(METHOD).first()
                        && oplog.iter().any(|entry| {
                            entry.oplog_index > start.oplog_index
                                && matches!(entry.entry, PublicOplogEntry::GrowMemory(_))
                        })
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            },
        )
        .await?;
        // The guest has grown its memory inside the active method, not just its constructor.
        registry.set_max_memory_per_worker(u64::from(ALLOCATION / 2));
        anyhow::Ok(())
    };
    let (result, lowered) = tokio::join!(invocation, lower_limit);
    lowered?;
    let error = result.expect_err("active ephemeral suspension must fail the caller");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError { reason }),
            ..
        } if reason == "suspended while an invocation was active"
    );
    wait_for_ephemeral_archive(&executor, deps, &context, &worker).await?;
    assert_eq!(
        executor.get_worker_metadata(&worker).await?.status,
        AgentStatus::Failed
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts: Vec<_> = oplog
        .method_starts(METHOD)
        .iter()
        .map(|entry| entry.oplog_index)
        .collect();
    assert_eq!(starts.len(), 1, "{oplog:#?}");
    assert!(
        oplog.iter().any(|entry| entry.oplog_index > starts[0]
            && matches!(entry.entry, PublicOplogEntry::Error(_))),
        "{oplog:#?}"
    );
    assert!(
        !oplog.iter().any(|entry| entry.oplog_index > starts[0]
            && matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "{oplog:#?}"
    );
    let cached = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            METHOD,
            data_value!(ALLOCATION, ACTIVE_METHOD_BUSY_MS),
        )
        .await
        .expect_err("same-key invocation must return the recorded failure");
    assert_worker_error!(
        cached,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError { reason }),
            ..
        } if reason == "suspended while an invocation was active"
    );
    assert!(
        executor
            .get_oplog(&worker, oplog.last().unwrap().oplog_index.next())
            .await?
            .is_empty(),
        "same-key invocation must not append to the archived oplog"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn fork_publication_retry_preserves_independent_state_across_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = crate::fork::start_with_local_resume(deps, &context, true).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let source = agent_key!("RpcCounter", "fork-retry");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &source, "inc_by", data_value!(5u64))
        .await?;
    let prefix = executor.get_oplog(&source_id, OplogIndex::INITIAL).await?;
    let cut = prefix.last().unwrap().oplog_index;
    let target_id = crate::fork::fresh_fork_target(&source_id);
    let source_metadata = cached_identity(&executor, &source_id).await;
    assert_eq!(source_metadata.component_id, Some(component.id));
    assert_eq!(
        source_metadata
            .agent_type_name
            .as_ref()
            .map(|name| name.0.as_str()),
        Some("RpcCounter")
    );
    assert_eq!(source_metadata.canonical_key, Some(source.to_string()));
    let error = crate::fork::fork_worker_to(&executor, &source_id, &target_id, cut)
        .await
        .expect_err("injected lost response");
    assert!(
        error.to_string().contains("lost fork resume response"),
        "{error}"
    );
    crate::fork::fork_worker_to(&executor, &source_id, &target_id, cut).await?;
    executor
        .invoke_and_await_agent(&component, &source, "inc_by", data_value!(11u64))
        .await?;
    invoke_and_await_agent_by_id(
        &executor,
        &component,
        &target_id,
        None,
        "inc_by",
        data_value!(2u64),
    )
    .await?;
    let fork_metadata = cached_identity(&executor, &target_id).await;
    assert_eq!(fork_metadata.component_id, Some(component.id));
    assert_eq!(
        fork_metadata.agent_type_name,
        source_metadata.agent_type_name
    );
    assert_eq!(fork_metadata.canonical_key, None);
    // Retrying after the target has run must not overwrite it with the old prefix.
    crate::fork::fork_worker_to(&executor, &source_id, &target_id, cut).await?;
    assert!(
        crate::fork::fork_worker_to(&executor, &source_id, &target_id, cut.previous())
            .await
            .is_err()
    );
    drop(executor);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    crate::fork::fork_worker_to(&executor, &source_id, &target_id, cut).await?;
    let actual = invoke_and_await_agent_by_id(
        &executor,
        &component,
        &target_id,
        None,
        "get_value",
        data_value!(),
    )
    .await?
    .into_typed::<u64>()?;
    assert_eq!(actual, 7);
    let actual = executor
        .invoke_and_await_typed::<u64>(&component, &source, "get_value", data_value!())
        .await?;
    assert_eq!(actual, 16);
    for (id, expected) in [(&source_id, &source_metadata), (&target_id, &fork_metadata)] {
        let reloaded = cached_identity(&executor, id).await;
        assert_eq!(reloaded.component_id, expected.component_id);
        assert_eq!(reloaded.agent_type_name, expected.agent_type_name);
        assert_eq!(reloaded.canonical_key, expected.canonical_key);
    }
    let fork_history = executor.get_oplog(&target_id, OplogIndex::INITIAL).await?;
    let markers = fork_history
        .iter()
        .filter_map(|entry| {
            let PublicOplogEntry::StreamSession(record) = &entry.entry else {
                return None;
            };
            let StreamSessionRecord::ForkCut(cut) =
                StreamSessionRecord::from_value(record.record.value()).ok()?
            else {
                return None;
            };
            Some((entry.oplog_index, cut))
        })
        .collect::<Vec<_>>();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].0, cut.next());
    assert_eq!(markers[0].1.cut_index, cut);
    assert_eq!(
        markers[0].1.creation_fingerprint,
        executor.get_worker_metadata(&target_id).await?.fingerprint
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn pending_payload_reuse_preserves_counter_effects_across_restart_and_replay_external(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_payload_reuse_preserves_counter_effects(last_unique_id, deps, agent_rpc_rust, 1).await
}

#[test]
#[timeout("180s")]
async fn pending_payload_reuse_preserves_counter_effects_across_restart_and_replay_inline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_payload_reuse_preserves_counter_effects(last_unique_id, deps, agent_rpc_rust, 1_000_000)
        .await
}

/// With oplog payloads up to `max_payload_size` inline, every `AgentInvocationStarted` of an
/// invocation reuses the payload of its `PendingAgentInvocation`, across a crash before the
/// start, a crash at completion and a replay, and each invocation finishes once.
async fn pending_payload_reuse_preserves_counter_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    max_payload_size: usize,
) -> anyhow::Result<()> {
    let overrides = TestExecutorOverrides::configured(move |config| {
        config.oplog.max_payload_size = max_payload_size;
    });
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, agent_rpc_rust, overrides).await?;
    let agent = agent_key!("RpcCounter", format!("payload-reuse-{max_payload_size}"));
    let worker_id = executor
        .start_agent(&component.id, agent.clone())
        .await?
        .agent_id;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &agent, "get_value", data_value!())
            .await?,
        0
    );
    let first_key = IdempotencyKey::fresh();
    let stored_first_key = executor
        .external_invocation_key(&worker_id, &first_key, "inc_by")
        .await?;
    let mut started = executor
        .gate_next_invocation_started_append(&worker_id)
        .await;
    let first = executor.spawn_invoke_and_await_with_key(
        &component,
        &agent,
        &first_key,
        "inc_by",
        data_value!(7u64),
    );
    within(
        PENDING_PAYLOAD_GATE_TIMEOUT,
        "the first invocation's start gate",
        started.entered(),
    )
    .await?;
    let history = executor.stored_oplog(&worker_id).await;
    let first_record = history.invocation(&stored_first_key);
    assert!(!first_record.pending.is_empty());
    assert!(first_record.started.is_empty());
    started.abort();

    let executor = executor.abort_and_restart(first, Teardown::Drop).await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &first_key,
            "inc_by",
            data_value!(7u64),
        )
        .await?;
    assert!(executor.instance_load_count(&worker_id) > 0);

    let second_key = IdempotencyKey::fresh();
    let stored_second_key = executor
        .external_invocation_key(&worker_id, &second_key, "inc_by")
        .await?;
    let before_completion_restart = executor.instance_load_count(&worker_id);
    let mut completion = executor.gate_next_agent_invocation_success(&worker_id);
    let second = executor.spawn_invoke_and_await_with_key(
        &component,
        &agent,
        &second_key,
        "inc_by",
        data_value!(11u64),
    );
    within(
        PENDING_PAYLOAD_GATE_TIMEOUT,
        "the second invocation's completion gate",
        completion.entered(),
    )
    .await?;
    let history = executor.stored_oplog(&worker_id).await;
    assert!(!history.invocation(&stored_second_key).started.is_empty());
    assert!(!history.iter().rev().take_while(|entry| !matches!(entry,
            OplogEntry::AgentInvocationStarted { invocation_id: idempotency_key, .. } if *idempotency_key == stored_second_key))
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. })));
    completion.abort_as_restart();
    within(
        RESTARTED_INVOCATION_TIMEOUT,
        "the second invocation after its restart",
        second,
    )
    .await???;
    assert!(executor.instance_load_count(&worker_id) > before_completion_restart);
    let output_key = IdempotencyKey::fresh();
    let stored_output_key = executor
        .external_invocation_key(&worker_id, &output_key, "inc_and_return_text")
        .await?;
    let expected_output = "x".repeat(10_000);
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<String>(
                &component,
                &agent,
                &output_key,
                "inc_and_return_text",
                data_value!(10_000u32),
            )
            .await?,
        expected_output
    );

    let executor = executor.restart(Teardown::Drop).await?;
    for (key, amount) in [(&first_key, 7u64), (&second_key, 11u64)] {
        executor
            .invoke_and_await_agent_with_key(&component, &agent, key, "inc_by", data_value!(amount))
            .await?;
    }
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<String>(
                &component,
                &agent,
                &output_key,
                "inc_and_return_text",
                data_value!(10_000u32),
            )
            .await?,
        expected_output
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &agent, "get_value", data_value!())
            .await?,
        19
    );
    let history = executor.stored_oplog(&worker_id).await;
    let mut active_key = None;
    let mut completions = HashMap::new();
    for entry in &history {
        match entry {
            OplogEntry::AgentInvocationStarted {
                invocation_id: idempotency_key,
                ..
            } => {
                active_key = Some(idempotency_key);
            }
            OplogEntry::AgentInvocationFinished { .. } => {
                *completions
                    .entry(active_key.take().expect("Started before Finished"))
                    .or_insert(0usize) += 1;
            }
            _ => {}
        }
    }
    for key in [&stored_first_key, &stored_second_key, &stored_output_key] {
        let pending = history
            .iter()
            .filter_map(|entry| match entry {
                OplogEntry::PendingAgentInvocation {
                    invocation_id: idempotency_key,
                    payload,
                    ..
                } if idempotency_key == key => Some(payload),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            matches!(pending[0], OplogPayload::External { .. }),
            max_payload_size == 1
        );
        let starts = history
            .iter()
            .filter_map(|entry| match entry {
                OplogEntry::AgentInvocationStarted {
                    invocation_id: idempotency_key,
                    payload,
                    ..
                } if idempotency_key == key => Some(payload),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(!starts.is_empty());
        for payload in starts {
            assert_eq!(payload, pending[0]);
        }
        assert_eq!(completions.get(key), Some(&1));
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn pending_payload_reuse_keeps_manual_snapshot_update_distinct_from_method_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent = agent_key!("SnapshotUpdateTest");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<u32>(
                &component,
                &agent,
                &key,
                "stable_value",
                data_value!()
            )
            .await?,
        7
    );
    executor
        .invoke_and_await_agent(&component, &agent, "pre_snapshot_value", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(
                &component,
                &agent,
                "loaded_snapshot_revision",
                data_value!()
            )
            .await?,
        1
    );

    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "stable_value", data_value!())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent, "accumulated_value", data_value!())
            .await?,
        11
    );
    executor
        .invoke_and_await_agent(&component, &agent, "stable_value", data_value!())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent, "accumulated_value", data_value!())
            .await?,
        21
    );
    Ok(())
}

/// A call of `increment` on the counter `worker_id` in `mode`, or a lookup of a fresh key, with
/// a fresh idempotency key.
fn counter_invocation(
    component: &ComponentDto,
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    mode: AgentInvocationMode,
    schedule_at: Option<prost_types::Timestamp>,
    expected_fingerprint: Option<AgentFingerprint>,
) -> anyhow::Result<InvocationStart> {
    let lookup = mode == AgentInvocationMode::Lookup;
    let builder = if lookup {
        executor.lookup(component)
    } else {
        executor
            .invocation(component, "increment")
            .mode(mode)
            .input(data_value!())?
    };
    let builder = builder.on_agent(worker_id).with_component_id();
    let builder = match expected_fingerprint {
        Some(fingerprint) => builder.expect_fingerprint(fingerprint.0),
        None => builder,
    };
    let mut start = builder.build()?;
    start.schedule_at = schedule_at;
    if !lookup {
        start.request_key = Some(InvocationRequestKey::external(None, None).into());
    }
    Ok(start)
}

/// Every invocation mode with `expected_fingerprint`, which must each fail as not found.
async fn assert_every_mode_refuses_fingerprint(
    component: &ComponentDto,
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    expected_fingerprint: AgentFingerprint,
) -> anyhow::Result<()> {
    let later = prost_types::Timestamp {
        seconds: jiff::Timestamp::now().as_second() + FAR_FUTURE.as_secs(),
        nanos: 0,
    };
    for (mode, schedule_at) in [
        (AgentInvocationMode::Await, None),
        (AgentInvocationMode::Schedule, None),
        (AgentInvocationMode::Schedule, Some(later)),
        (AgentInvocationMode::Lookup, None),
    ] {
        let error = executor
            .invoke_agent_session(counter_invocation(
                component,
                executor,
                worker_id,
                mode,
                schedule_at,
                Some(expected_fingerprint),
            )?)
            .await
            .expect_err("a stale expected fingerprint must be refused");
        assert_worker_error!(
            error,
            WorkerExecutorError::AgentNotFound { agent_id } if *agent_id == worker_id.agent_id,
            "{mode:?} with schedule_at {schedule_at:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn expected_fingerprint_admits_only_the_named_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let agent = agent_key!("Counter", "expected-fingerprint");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let first = executor.get_worker_metadata(&worker_id).await?.fingerprint;

    for expected in [Some(first), None] {
        executor
            .invoke_agent_session(counter_invocation(
                &component,
                &executor,
                &worker_id,
                AgentInvocationMode::Await,
                None,
                expected,
            )?)
            .await?;
    }
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent, "increment", data_value!())
            .await?,
        3,
        "the call with the matching fingerprint and the call without one both ran"
    );

    executor.delete_worker(&worker_id).await?;
    assert_every_mode_refuses_fingerprint(&component, &executor, &worker_id, first).await?;
    assert_eq!(
        executor.get_worker_metadata_opt(&worker_id).await?,
        None,
        "a refused call must not create the agent"
    );

    executor.start_agent(&component.id, agent.clone()).await?;
    let second = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    assert_ne!(first, second);
    // The new incarnation is resident, so the guard compares a worker that is already resolved.
    assert_every_mode_refuses_fingerprint(&component, &executor, &worker_id, first).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    // After a restart the agent is cold, so the guard compares the metadata it loads.
    assert_every_mode_refuses_fingerprint(&component, &executor, &worker_id, first).await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.fingerprint, second);
    assert_eq!(
        metadata.pending_invocation_count, 0,
        "a refused call must not enqueue or schedule an invocation"
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &agent, "increment", data_value!())
            .await?,
        1,
        "no refused call ran on the new incarnation"
    );
    Ok(())
}

/// The worker service checks an oplog read against the agent's metadata before it asks the
/// executor. An agent deleted between the two is not found, as it is for the metadata check, and
/// not an invalid request: `golem invocation trace` shows a node that is not found as opaque.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn an_oplog_read_of_a_deleted_agent_is_agent_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let agent = agent_key!("Counter", "deleted-oplog-read");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_typed::<u32>(&component, &agent, "increment", data_value!())
        .await?;

    executor.delete_worker(&worker_id).await?;

    let reads = [
        (
            "get_oplog",
            executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await
                .map(|_| ()),
        ),
        (
            "get_oplog_entry",
            executor
                .get_oplog_entry(
                    &worker_id.agent_id,
                    worker_id.environment_id,
                    OplogIndex::INITIAL,
                    None,
                )
                .await
                .map(|_| ()),
        ),
        (
            "search_oplog",
            executor
                .search_oplog(&worker_id, "increment")
                .await
                .map(|_| ()),
        ),
    ];
    for (read, result) in reads {
        let error = result.expect_err("the agent is deleted");
        assert!(
            matches!(
                error.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::AgentNotFound { agent_id })
                    if *agent_id == worker_id.agent_id
            ),
            "{read} of the deleted agent must be agent not found: {error:#}"
        );
    }
    Ok(())
}

/// The proto form of the agent key of `key`.
pub(crate) fn proto_agent_key(
    key: &ParsedAgentKey,
) -> anyhow::Result<golem_api_grpc::proto::golem::worker::AgentKey> {
    AgentKey::new(key.agent_type.clone(), key.parameters.clone())?
        .try_into()
        .map_err(anyhow::Error::msg)
}

/// The ID of the keyed agent of `key` in `environment_id`.
pub(crate) fn keyed_agent_id(environment_id: EnvironmentId, key: &ParsedAgentKey) -> OwnedAgentId {
    let agent_key = AgentKey::new(key.agent_type.clone(), key.parameters.clone())
        .expect("a test agent key has canonical parameters");
    OwnedAgentId::new(
        environment_id,
        &AgentId::keyed(
            environment_id,
            local_type_id(environment_id, &key.agent_type),
            &agent_key,
        ),
    )
}

/// The ID of the instance that runs the test DSL's ephemeral invocation of `method` on `key`
/// under `idempotency_key`.
pub(crate) fn ephemeral_agent_id(
    executor: &TestWorkerExecutor,
    environment_id: EnvironmentId,
    key: &ParsedAgentKey,
    idempotency_key: &IdempotencyKey,
    method: &str,
) -> OwnedAgentId {
    let owner_key =
        InvocationRequestKey::external(executor.idempotency_scope(), Some(idempotency_key))
            .owner_key(method);
    OwnedAgentId::new(
        environment_id,
        &AgentId::ephemeral_invocation(
            environment_id,
            local_type_id(environment_id, &key.agent_type),
            &owner_key,
        ),
    )
}

/// Creates an agent of the type and constructor parameters of `key` without a key, at a fresh
/// ID, and returns its ID.
pub(crate) async fn create_unkeyed_agent(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    key: &ParsedAgentKey,
) -> anyhow::Result<OwnedAgentId> {
    let agent_id = OwnedAgentId::new(
        component.environment_id,
        &AgentId::random(local_type_id(component.environment_id, &key.agent_type)),
    );
    create_unkeyed_agent_at(executor, component, key, &agent_id).await?;
    Ok(agent_id)
}

/// Creates an agent of the type and constructor parameters of `key` without a key at
/// `agent_id`, such as the instance of an ephemeral invocation before the invocation reaches
/// it. An existing agent at `agent_id` is kept.
pub(crate) async fn create_unkeyed_agent_at(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    key: &ParsedAgentKey,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let response = executor
        .client
        .clone()
        .create_worker(CreateWorkerRequest {
            constructor: Some(proto_agent_key(key)?),
            unkeyed_id: Some(agent_id.agent_id.into()),
            component_id: Some(component.id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            ignore_already_existing: true,
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })
        .await?
        .into_inner();
    match response.result {
        Some(create_worker_response::Result::Success(_)) => Ok(()),
        other => Err(anyhow::anyhow!(
            "Creating {key} without a key failed: {other:?}"
        )),
    }
}

/// Invokes `method` on the agent with ID `agent_id` and awaits its result.
pub(crate) async fn invoke_and_await_agent_by_id(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &OwnedAgentId,
    idempotency_key: Option<&IdempotencyKey>,
    method: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<AgentResult> {
    let result = executor
        .invoke_agent_session({
            let mut start = executor
                .invocation(component, method)
                .on_agent(agent_id)
                .with_component_id()
                .input(params)?
                .build()?;
            start.environment_id = Some(agent_id.environment_id.into());
            start.idempotency_key = idempotency_key.cloned().map(Into::into);
            start.request_key = Some(
                InvocationRequestKey::external(executor.idempotency_scope(), idempotency_key)
                    .into(),
            );
            start
        })
        .await?;
    let value = match result.result {
        Some(
            golem_api_grpc::proto::golem::worker::invocation_session_result::Result::MethodResult(
                value,
            ),
        ) => Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?),
        _ => None,
    };
    Ok(AgentResult::new(value, agent_id.clone()))
}

/// When the ID that a key derives already holds an agent of another key, the key collides: an
/// invocation by the key and a guest's `upsert` of it fail, and neither reaches that agent.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn a_key_whose_id_holds_an_agent_of_another_key_collides(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let owner = executor
        .start_agent(&component.id, agent_key!("GolemHostApi", "collision-owner"))
        .await?;
    let caller = agent_key!("GolemHostApi", "collision-caller");
    executor.start_agent(&component.id, caller.clone()).await?;
    let requested = agent_key!("GolemHostApi", "collision-requested");
    let collided = keyed_agent_id(context.default_environment_id, &requested);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    copy_create_entry_to(deps, &context, &owner, &collided).await?;

    let executor = start(deps, &context).await?;
    let error = executor
        .invoke_and_await_agent(&component, &requested, "get_self_uri", data_value!())
        .await
        .expect_err("an invocation by a colliding key must fail");
    assert_worker_error!(
        error,
        WorkerExecutorError::AgentKeyCollision { agent_id, .. } if *agent_id == collided.agent_id
    );
    let upserted = executor
        .invoke_and_await_typed::<Result<(), String>>(
            &component,
            &caller,
            "outbound_agent_rpc_invoke_and_await_result",
            data_value!("GolemHostApi", "collision-requested", "get_self_uri"),
        )
        .await?;
    let error = upserted.expect_err("a guest upsert of a colliding key must fail");
    assert!(
        error.contains("has another key than the requested"),
        "{error}"
    );
    let oplog = executor.get_oplog(&collided, OplogIndex::INITIAL).await?;
    let method_invocations = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(params) => matches!(
                params.invocation,
                PublicAgentInvocation::AgentMethodInvocation(_)
            ),
            PublicOplogEntry::AgentInvocationStarted(params) => matches!(
                params.invocation,
                PublicAgentInvocation::AgentMethodInvocation(_)
            ),
            _ => false,
        })
        .count();
    assert_eq!(
        method_invocations, 0,
        "no colliding request reaches the agent at the colliding ID: {oplog:#?}"
    );
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a_key_collision_hides_the_other_agents_constructor_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let owner = agent_key!("RustMethodFailure", "fail-constructor");
    let FailedConstructor {
        worker: owner_id,
        error,
    } = fail_constructor(&executor, &component, &owner).await?;
    assert!(format!("{error:#}").contains("constructor gave up"));
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let requested = agent_key!("RustMethodFailure", "collision-requested");
    let collided = keyed_agent_id(component.environment_id, &requested);
    copy_agent_oplog_to(deps, &context, &owner_id, &collided).await?;

    let executor = start(deps, &context).await?;
    let before = executor.stored_oplog(&collided.agent_id).await;
    for resident in [false, true] {
        if resident {
            let healthy = executor
                .start_agent(&component.id, agent_key!("RustMethodFailure", "healthy"))
                .await?;
            let worker = executor.active_agent(&healthy).await.unwrap().primary();
            Worker::get_exact_existing_suspended(worker.all(), &collided).await?;
        }
        let error = executor
            .invoke_and_await_agent(&component, &requested, "increment", data_value!())
            .await
            .unwrap_err();
        // The key collision hides the constructor failure of the agent at the colliding ID.
        assert_worker_error!(
            error,
            WorkerExecutorError::AgentKeyCollision { agent_id, .. } if *agent_id == collided.agent_id,
            "resident={resident}"
        );
        assert_eq!(executor.stored_oplog(&collided.agent_id).await, before);
    }
    let error = executor
        .invoke_and_await_agent(&component, &owner, "increment", data_value!())
        .await
        .unwrap_err();
    assert_worker_error!(
        error,
        WorkerExecutorError::PreviousInvocationFailed {
            error: AgentError::InternalError(message),
            ..
        } if message == RUST_CONSTRUCTOR_GAVE_UP
    );
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

/// Concurrent upserts of one key and a keyed create racing them make one agent: every upsert
/// gets its ID, the oplog has one `Create` entry, and the constructor runs once. The keyed create
/// either wins, and its overrides are the agent's, or conflicts and leaves its overrides out.
/// The rounds alternate which side starts first, so that both outcomes occur.
#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn concurrent_upserts_and_a_keyed_create_of_one_key_make_one_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const UPSERTS: usize = 8;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;

    let mut outcomes = Vec::new();
    for round in 0..10 {
        let key = agent_key!("Counter", format!("concurrent-{round}"));
        let upserts = futures::future::join_all(
            (0..UPSERTS).map(|_| executor.start_agent(&component.id, key.clone())),
        );
        let keyed_create = async {
            let request = CreateWorkerRequest {
                ignore_already_existing: false,
                env: [("OWNER".to_string(), "keyed-create".to_string())].into(),
                ..executor.create_keyed_worker_request(&component.id, &key)?
            };
            executor.send_create_worker(request).await
        };
        let (upserts, keyed_create) = if round % 2 == 0 {
            let (keyed_create, upserts) = tokio::join!(keyed_create, upserts);
            (upserts, keyed_create)
        } else {
            tokio::join!(upserts, keyed_create)
        };
        let upserts = upserts.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
        let agent_id = upserts[0].clone();
        assert!(
            upserts.iter().all(|id| *id == agent_id),
            "round {round}: {upserts:?}"
        );
        let create_won = match keyed_create? {
            Ok(success) => {
                let created: AgentId = success
                    .agent_id
                    .ok_or_else(|| anyhow::anyhow!("the create response has no agent ID"))?
                    .try_into()
                    .map_err(anyhow::Error::msg)?;
                assert_eq!(created, agent_id.agent_id, "round {round}");
                true
            }
            Err(error) => {
                assert!(
                    matches!(error, WorkerExecutorError::AgentAlreadyExists { .. }),
                    "round {round}: {error:?}"
                );
                false
            }
        };

        assert_eq!(
            executor
                .invoke_and_await_typed::<u32>(&component, &key, "increment", data_value!())
                .await?,
            1,
            "round {round}"
        );
        let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
        let creates = oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Create(_)))
            .count();
        let constructor_runs = oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(start.invocation, PublicAgentInvocation::AgentInitialization(_))
                )
            })
            .count();
        assert_eq!((creates, constructor_runs), (1, 1), "round {round}");
        let env = executor.get_worker_metadata(&agent_id).await?.env;
        assert_eq!(
            env.get("OWNER").map(String::as_str),
            create_won.then_some("keyed-create"),
            "round {round}"
        );
        outcomes.push(create_won);
    }
    assert!(
        outcomes.contains(&true) && outcomes.contains(&false),
        "both outcomes of the race must occur: {outcomes:?}"
    );
    Ok(())
}
