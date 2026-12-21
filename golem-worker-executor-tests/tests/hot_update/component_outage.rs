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

use super::*;
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentConfigSource;
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::{IdempotencyKey, PromiseId};
use golem_common::schema::TypedSchemaValue;
use golem_test_framework::dsl::{GATE_TIMEOUT, stdout_event_matching, within};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{ReplayAdmissionGateHandle, ReplayAdmissionStage};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(UpdateV2);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v2")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_update_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);
const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);

/// The host functions of `cancel_then_read_config`: the promise read it cancels (A), the clock
/// wait that completes (C), and the config read it decides after them.
const PROMISE: &str = "golem::api::get_promise_result";
const CLOCK: &str = "clocks::monotonic-clock::wait-until";
const CONFIG: &str = "golem::agent::get_config_value";

/// How long the retained-preparation tests wait for a step that the executor reaches on its own.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// The memory budget of an executor that cannot fit a 4 GiB target.
const SYSTEM_MEMORY_BUDGET: u64 = 1024 * 1024 * 1024;

/// How long a test watches for a component fetch that must not happen.
const NO_FETCH_WINDOW: Duration = Duration::from_millis(750);

#[test]
#[timeout("60s")]
async fn reconstruction_accepts_an_append_after_its_status_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    let overrides = TestExecutorOverrides::default().with_component_service_outage(&outage);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent = agent_key!("WalletReplayProbe", "replay-horizon");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
        .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);

    let FetchGate { entered, release } = outage.gate_component(component.revision);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "create_release_promise",
        data_value!(),
    );
    within(STEP_TIMEOUT, "the reconstruction component fetch", entered).await??;
    let active = executor.active_agent(&worker_id).await.unwrap();
    let horizon = active.execution().oplog().current_oplog_index().await;
    // The component fetch follows startup's initial drain. Its next commit installs replay.
    executor.append_after_next_oplog_commit(&worker_id.agent_id);
    release.send(()).unwrap();
    let result = within(
        STEP_TIMEOUT,
        "the invocation after reconstruction",
        invocation,
    )
    .await???;
    assert_eq!(result.background_failure(), None);
    let promise = result.into_typed::<PromiseId>()?;
    assert!(promise.oplog_idx > horizon.next());
    let entries = executor.get_oplog(&worker_id, horizon.next()).await?;
    let entry = entries.first().expect("the post-commit append must remain");
    assert_eq!(entry.oplog_index, horizon.next());
    assert!(
        matches!(entry.entry, PublicOplogEntry::Suspend(_)),
        "the post-commit append must remain in the oplog: {entry:?}"
    );
    Ok(())
}

#[test]
#[timeout("60s")]
async fn reconstruction_applies_an_automatic_update_appended_after_its_status_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    let overrides = TestExecutorOverrides::default().with_component_service_outage(&outage);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent = agent_key!("WalletReplayProbe", "replay-horizon-update");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, &agent_update_v2.wasm_name)
        .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);

    let FetchGate { entered, release } = outage.gate_component(component.revision);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "create_release_promise",
        data_value!(),
    );
    within(STEP_TIMEOUT, "the reconstruction component fetch", entered).await??;
    let active = executor.active_agent(&worker_id).await.unwrap();
    let horizon = active.execution().oplog().current_oplog_index().await;
    // The component fetch follows startup's initial drain. Its next commit installs replay.
    executor.append_automatic_update_after_next_oplog_commit(&worker_id.agent_id, target.revision);
    release.send(()).unwrap();
    let result = within(
        STEP_TIMEOUT,
        "the invocation after reconstruction",
        invocation,
    )
    .await???;
    assert_eq!(result.background_failure(), None);

    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, STEP_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, target.revision);
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let update = entries
        .iter()
        .find(|entry| entry.oplog_index == horizon.next())
        .expect("the post-commit append must remain");
    assert!(
        matches!(
            &update.entry,
            PublicOplogEntry::PendingUpdate(params)
                if params.target_revision == target.revision
                    && matches!(params.description, PublicUpdateDescription::Automatic(_))
        ),
        "the automatic update must remain just past the horizon: {update:?}"
    );
    // One update writes its admission and, at the head of the queue, its strategy entry. Both
    // name the admission; a lost or duplicated admission would name another attempt.
    let attempts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingUpdate(params) => Some(params.update_attempt_index),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, vec![horizon.next(), horizon.next()]);
    assert_eq!(
        entries.count_of(|entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_))),
        1
    );
    assert_eq!(
        entries.count_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_))),
        0
    );
    // A successful recovery clears the retry count, so only the oplog shows a retried start.
    assert!(
        !entries.iter().any(|entry| entry.oplog_index > horizon
            && matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    Ok(())
}

/// A reconstruction of `WalletReplayProbe` on the target of a persisted automatic update, held
/// with the update-point preparation of the unfinished `cancel_then_read_config` retained after
/// its accessor was dropped, and the metadata fetch of that preparation held at its gate.
struct RetainedPreparation {
    _events: UnboundedReceiver<LogEvent>,
    _replay_gates: [ReplayAdmissionGateHandle; 2],
    executor: TestWorkerExecutor,
    component: ComponentDto,
    target: ComponentDto,
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
    /// The key and parameters of the retained `cancel_then_read_config` call.
    key: IdempotencyKey,
    params: TypedSchemaValue,
    clock_start: OplogIndex,
    invocation_start: OplogIndex,
    /// The component fetches of each revision before the clock wait was released.
    creations_before: HashMap<ComponentRevision, usize>,
    /// Releases the held metadata fetch of the update-point preparation.
    metadata_release: oneshot::Sender<()>,
    outage: Arc<ComponentServiceOutage>,
    _context: TestContext,
}

/// Holds `cancel_then_read_config` after the end of its clock wait with its promise read
/// incomplete, persists an automatic update, restarts the executor, and replays up to the
/// update-point preparation, whose metadata fetch is held while the guest drops its accessor.
async fn retain_cancelled_accessor_preparation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    agent_update_v2: &PrecompiledComponent,
) -> anyhow::Result<RetainedPreparation> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    // The secret hold check of the target's config read resolves the environment owner.
    let environments = Arc::new(TestEnvironmentStateService::default());
    environments.set_environment_owner(
        context.default_environment_id,
        EnvironmentOwnerPattern::Environment {
            account: "test@golem".into(),
            application: "test-app".try_into().unwrap(),
            environment: "test-env".try_into().unwrap(),
        },
    );
    let overrides = TestExecutorOverrides::default()
        .with_component_service_outage(&outage)
        .with_environment_state(&environments);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .update_agent_provision_config("WalletReplayProbe", |config| {
            config
                .initial_permissions
                .lower_bound
                .positive
                .push(parse_polymorphic_permission("config(?agent) @ * : read : *").unwrap());
            config
                .initial_permissions
                .lower_bound
                .negative
                .push(parse_polymorphic_permission("secret(?env) @ * : hold : probe").unwrap());
        })
        .store()
        .await?;
    let agent = agent_key!("WalletReplayProbe", "primary-preparation-cancellation");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let promise = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &agent,
            "create_release_promise",
            data_value!(),
        )
        .await?;

    // Hold the call after the End of its clock wait, with the promise read incomplete.
    let key = IdempotencyKey::fresh();
    let params = data_value!(promise);
    let mut end = executor.gate_next_call_end(&worker_id.agent_id, true).await;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key,
            "cancel_then_read_config",
            params.clone(),
        )
        .await?;
    within(
        GATE_TIMEOUT,
        "the End gate of the clock wait",
        end.entered(),
    )
    .await?;
    let clock_start = end.start_index();
    let invocation_start = within(STEP_TIMEOUT, "the committed cut", async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert!(entries.iter().any(|entry| entry.oplog_index == clock_start
                && matches!(&entry.entry, PublicOplogEntry::Start(call) if call.function_name == CLOCK)));
            let promise_start = entries.first_index_of(
                |entry| matches!(entry, PublicOplogEntry::Start(call) if call.function_name == PROMISE),
            );
            let invocation_start = entries
                .method_starts("cancel_then_read_config")
                .first()
                .map(|entry| entry.oplog_index);
            if let (Some(promise_start), Some(invocation_start)) = (promise_start, invocation_start)
            {
                assert!(entries.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::End(call) if call.start_index == clock_start)));
                assert!(
                    !entries.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::End(call) => call.start_index == promise_start,
                        PublicOplogEntry::Cancelled(call) => call.start_index == promise_start,
                        PublicOplogEntry::CompletionDelivered(call) =>
                            call.start_index == clock_start,
                        PublicOplogEntry::CompletionDiscarded(call) =>
                            call.start_index == clock_start,
                        PublicOplogEntry::AgentInvocationFinished(_) =>
                            entry.oplog_index > invocation_start,
                        _ => false,
                    }),
                    "the committed cut must retain incomplete A and markerless completed C"
                );
                break anyhow::Ok(invocation_start);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    // The source reads the config locally, the target from a secret.
    let target = executor
        .update_component(&component.id, &agent_update_v2.wasm_name)
        .await?;
    for (metadata, source) in [
        (&component.metadata, AgentConfigSource::Local),
        (&target.metadata, AgentConfigSource::Secret),
    ] {
        let agent_type = metadata
            .agent_types
            .iter()
            .find(|agent_type| agent_type.declaration.type_name == agent.agent_type)
            .map(|agent_type| agent_type.declaration.clone())
            .unwrap();
        assert_eq!(
            agent_type
                .config
                .iter()
                .find(|entry| entry.path == ["probe"])
                .unwrap()
                .source,
            source
        );
    }

    // Persist the update before restart so background recovery cannot enter source replay
    // and consume the admission gates before the target revision's startup preflight.
    within(
        STEP_TIMEOUT,
        "the automatic update request",
        executor.auto_update_worker(&worker_id, target.revision, false),
    )
    .await??;
    end.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(end);
    drop(executor);

    // The restarted executor holds the startup fetch of the target, then the replayed promise
    // read and clock wait.
    let FetchGate {
        entered: startup_entered,
        release: startup_release,
    } = outage.gate_component(target.revision);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    within(
        SETTLE_TIMEOUT,
        "the startup fetch of the target",
        startup_entered,
    )
    .await??;
    let mut a = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        PROMISE,
        ReplayAdmissionStage::AfterStart,
    );
    let mut c = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        CLOCK,
        ReplayAdmissionStage::AfterStart,
    );
    let mut events = executor.capture_output(&worker_id).await?;
    startup_release.send(()).unwrap();
    within(
        SETTLE_TIMEOUT,
        "the replayed promise read and clock wait",
        async {
            tokio::join!(a.entered(), c.entered());
        },
    )
    .await?;
    // Startup has already fetched its metadata. This gate selects only the update-point
    // preparation in the unfinished guest invocation, not creation of the replacement Store.
    let FetchGate {
        entered: metadata_entered,
        release: metadata_release,
    } = outage.gate_metadata(target.revision);
    a.release();
    within(
        GATE_TIMEOUT,
        "the metadata fetch of the update-point preparation",
        metadata_entered,
    )
    .await??;
    let creations_before = outage.gets();
    c.release();
    within(STEP_TIMEOUT, "the guest to drop its accessor", async {
        while let Some(event) = events.recv().await {
            if stdout_event_matching(&event, "wallet-replay-accessor-dropped\n") {
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("log stream ended before the guest dropped its accessor")
    })
    .await??;

    // The retained preparation holds back the config decision and keeps its Store.
    executor.commit_oplog(&worker_id.agent_id).await?;
    let held = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !held.iter().any(|entry| entry.oplog_index > invocation_start
            && matches!(&entry.entry,
        PublicOplogEntry::Start(call) if call.function_name == CONFIG)),
        "the new config decision must wait for retained preparation"
    );
    assert_eq!(
        outage.gets(),
        creations_before,
        "dropping an accessor must not replace its Store"
    );

    Ok(RetainedPreparation {
        _events: events,
        _replay_gates: [a, c],
        executor,
        component,
        target,
        agent,
        worker_id,
        key,
        params,
        clock_start,
        invocation_start,
        creations_before,
        metadata_release,
        outage,
        _context: context,
    })
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn gol838_primary_reconstruction_retains_cancelled_accessor_preparation_when_the_component_is_held(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let retained = retain_cancelled_accessor_preparation(
        last_unique_id,
        deps,
        agent_update_v1,
        agent_update_v2,
    )
    .await?;
    let executor = &retained.executor;
    let worker_id = &retained.worker_id;

    // The preparation finishes once its metadata fetch is released, and the retried call
    // completes.
    retained.metadata_release.send(()).unwrap();
    let result = within(
        SETTLE_TIMEOUT,
        "the retained call",
        executor.invoke_and_await_typed_with_key::<(String, bool)>(
            &retained.component,
            &retained.agent,
            &retained.key,
            "cancel_then_read_config",
            retained.params.clone(),
        ),
    )
    .await??;
    assert_eq!(
        result,
        ("ConfigValueError::PermissionDenied".to_string(), true)
    );
    assert_eq!(
        retained.outage.gets(),
        retained.creations_before,
        "the same Store must finish after helping"
    );

    // The reconstruction reuses the promise Start, delivers the clock wait and records the
    // successful update.
    executor.commit_oplog(&worker_id.agent_id).await?;
    let completed = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        completed.count_of(
            |entry| matches!(entry, PublicOplogEntry::Start(call) if call.function_name == PROMISE)
        ),
        1,
        "reconstruction reuses the incomplete promise Start"
    );
    assert!(completed.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::CompletionDelivered(call) if call.start_index == retained.clock_start)));
    assert!(
        completed
            .iter()
            .any(|entry| entry.oplog_index > retained.invocation_start
                && matches!(&entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn gol838_primary_reconstruction_retains_cancelled_accessor_preparation_when_the_metadata_fails(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let retained = retain_cancelled_accessor_preparation(
        last_unique_id,
        deps,
        agent_update_v1,
        agent_update_v2,
    )
    .await?;
    let executor = &retained.executor;
    let worker_id = &retained.worker_id;
    let outage = &retained.outage;

    // The held metadata fetch fails, so the agent retries through recovery.
    outage.begin(retained.target.revision);
    retained.metadata_release.send(()).unwrap();
    within(STEP_TIMEOUT, "a refused recovery", async {
        loop {
            let metadata = executor.get_worker_metadata(worker_id).await?;
            if outage.refused() > 0 && metadata.last_error_kind == Some(OplogErrorKind::Recovery) {
                break anyhow::Ok(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    // The failure admits no config decision from the stale prefix and records no invocation
    // error.
    let failed = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !failed
            .iter()
            .any(|entry| entry.oplog_index > retained.invocation_start
                && matches!(&entry.entry,
            PublicOplogEntry::Start(call) if call.function_name == CONFIG)),
        "metadata failure must not admit a config decision from the stale prefix"
    );
    assert!(!failed.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Invocation
    )));

    // After the outage the retried call completes, reusing the promise Start.
    outage.end();
    let result = within(
        SETTLE_TIMEOUT,
        "the retained call",
        executor.invoke_and_await_typed_with_key::<(String, bool)>(
            &retained.component,
            &retained.agent,
            &retained.key,
            "cancel_then_read_config",
            retained.params.clone(),
        ),
    )
    .await??;
    assert_eq!(
        result,
        ("ConfigValueError::PermissionDenied".to_string(), true)
    );
    let completed = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert!(!completed.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Invocation
    )));
    assert_eq!(
        completed.count_of(
            |entry| matches!(entry, PublicOplogEntry::Start(call) if call.function_name == PROMISE)
        ),
        1,
        "recovery reuses the incomplete promise Start"
    );
    Ok(())
}

/// The overrides of an executor whose memory budget is [`SYSTEM_MEMORY_BUDGET`], with the
/// component service faults of `outage`.
fn memory_budget_overrides(outage: &Arc<ComponentServiceOutage>) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.memory.system_memory_override = Some(SYSTEM_MEMORY_BUDGET);
        })),
        ..Default::default()
    }
    .with_component_service_outage(outage)
}

/// The metadata of a component with one core module that declares `memory_wat`, such as
/// `(memory 65536 65536 shared)`, whose initial memory is 4 GiB.
fn shared_memory_metadata(memory_wat: &str) -> anyhow::Result<ComponentMetadata> {
    let wasm = wat::parse_str(format!("(component (core module {memory_wat}))"))?;
    Ok(golem_component_analysis::analyse_component(
        &wasm,
        Vec::new(),
        Default::default(),
        Default::default(),
        Default::default(),
    )?)
}

async fn target_get_regression(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    failure: Option<WorkerExecutorError>,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        memory_budget_overrides(&outage),
    )
    .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let target = executor.update_component(&component.id, v2.0).await?;
    outage.affect(target.revision);
    let shared = failure.is_none();
    if let Some(error) = failure {
        outage.fail_next_get(target.revision, error);
    } else {
        // The binary is small, but its initial memory is larger than the executor's budget.
        let metadata = shared_memory_metadata("(memory 65536 65536 shared)")?;
        assert!(metadata.has_shared_linear_memory());
        assert_eq!(
            metadata.initial_linear_memory_bytes(),
            4 * 1024 * 1024 * 1024
        );
        outage.set_shared_metadata(vec![(target.revision, metadata.memories().to_vec())]);
    }
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    // Observe settlement before invoking again: a fresh invocation must not drive recovery.
    let expected_counts = if shared { ONE_FAILED } else { ONE_SUCCEEDED };
    let metadata = executor
        .wait_for_update_counts(&worker_id, expected_counts, SETTLE_TIMEOUT)
        .await?;

    // A shared target is refused before its fetch; a failed fetch is retried once, without
    // a resume.
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(
        metadata.component_revision,
        if shared {
            component.revision
        } else {
            target.revision
        }
    );
    assert_eq!(outage.target_gets(), if shared { 0 } else { 2 });
    assert_eq!(outage.refused(), if shared { 0 } else { 1 });
    if shared {
        let details = failed_updates(&metadata).find_map(|update| update.details.as_deref());
        assert_eq!(
            details,
            Some(
                "UPDATE_TARGET_REFUSED: The target revision uses WebAssembly threads, which Golem does not support"
            )
        );
    }

    // The agent keeps its state and works on, with no invocation error.
    let value = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(value, 10);
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let value = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(value, 20);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(UpdateCounts::of(&metadata), expected_counts);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(!oplog.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Invocation)));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn runtime_target_get_retries_update_without_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        Some(WorkerExecutorError::Runtime {
            details: "one-shot target fetch failure".to_string(),
        }),
    )
    .await
}

#[test]
#[timeout("120s")]
async fn restart_target_get_retries_update_without_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        Some(WorkerExecutorError::Interrupted {
            kind: InterruptKind::Restart,
        }),
    )
    .await
}

#[test]
#[timeout("120s")]
async fn oversized_shared_memory_update_refused_before_target_get(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(last_unique_id, deps, agent_update_v1, v2, None).await
}

#[test]
#[timeout("120s")]
async fn refused_shared_target_readmits_the_next_queued_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        memory_budget_overrides(&outage),
    )
    .await?;
    let mut http_server = TestHttpServer::start().await;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;

    // An idle agent ignores an interrupt and restarts for an automatic update even with
    // `disable_wakeup`. Interrupt it while it runs, so both updates stay queued.
    let mut control = http_server.f1_control(903).await;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "blocking_stable",
        data_value!(903u64),
    );
    control.await_reached().await;
    executor.interrupt(&worker_id).await?;
    control.resume();
    let _ = invocation.await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, STATUS_TIMEOUT)
        .await?;

    // Queue a shared target, then a supported target, as two revisions of the same wasm.
    let shared = executor.update_component(&component.id, v2.0).await?;
    let supported = executor.update_component(&component.id, v2.0).await?;
    let mut memories = Vec::new();
    for (revision, memory) in [
        (shared.revision, "(memory 65536 65536 shared)"),
        (supported.revision, "(memory 65536 65536)"),
    ] {
        memories.push((
            revision,
            shared_memory_metadata(memory)?.memories().to_vec(),
        ));
    }
    outage.set_shared_metadata(memories);
    executor
        .auto_update_worker(&worker_id, shared.revision, true)
        .await?;
    executor
        .auto_update_worker(&worker_id, supported.revision, true)
        .await?;
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(&worker_id).await?),
        UpdateCounts::new(2, 0, 0)
    );

    // The resume refuses the shared target and admits the supported one.
    let resume_executor = executor.clone();
    let resume_id = worker_id.clone();
    let resume = spawn(async move { resume_executor.resume(&resume_id, true).await });
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(1, 0, 1), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, component.revision);

    // The supported target also requires 4 GiB. It cannot fit the 1 GiB budget, so its
    // component must never be loaded using the source's smaller reservation.
    tokio::time::sleep(NO_FETCH_WINDOW).await;
    let gets = outage.gets();
    assert_eq!(gets.get(&shared.revision).copied().unwrap_or(0), 0);
    assert_eq!(gets.get(&supported.revision).copied().unwrap_or(0), 0);
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(&worker_id).await?),
        UpdateCounts::new(1, 0, 1)
    );
    executor.interrupt(&worker_id).await?;
    let _ = resume.await?;
    http_server.abort();
    Ok(())
}

/// While the component service cannot give the target of an update, the start of the agent fails
/// as a recovery that is retried, and no failed update is written; a start after the outage
/// applies the update.
#[test]
#[timeout("120s")]
async fn an_unavailable_component_service_delays_the_update_and_fails_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    // Request the update while the component service is down for the target.
    outage.begin(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let during = executor
        .wait_for_metadata(
            &worker_id,
            RECOVERY_RETRY_TIMEOUT,
            "a refused fetch of the unavailable target",
            |metadata| {
                outage.refused() > 0
                    && metadata
                        .last_error
                        .as_deref()
                        .is_some_and(|error| error.contains("component service is unavailable"))
            },
        )
        .await?;

    // After the outage, a resume applies the update.
    outage.end();
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(during.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&during), UpdateCounts::new(1, 0, 0));
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}

/// A target whose metadata is gone when the replay reaches the update point fails the update
/// there: one failed update with its code is written, and the agent runs on its source revision
/// with the state that the source built.
#[test]
#[timeout("120s")]
async fn a_failure_at_the_update_point_fails_the_update_once_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
    }

    // The target's metadata is lost once its component was fetched.
    let updated_component = executor.update_component(&component.id, v2.0).await?;
    outage.lose_metadata_after_get(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let details = failed_updates(&metadata)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();

    // The update fails with its code, and the agent stays on the source.
    assert!(details.starts_with("UPDATE_TARGET_NOT_FOUND"), "{details}");
    assert!(outage.refused() > 0);
    assert_eq!(metadata.component_revision, component.revision);

    // The agent keeps the state that the source built, and the failure is not repeated.
    let accumulated = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(accumulated, 20);
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let accumulated = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(accumulated, 30);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
    Ok(())
}

/// While the component service cannot give the metadata of the target at the update point, and
/// the replay reaches the update point inside a host call of the in-flight invocation, the agent
/// retries through recovery: the invocation records no error and no failed update is written,
/// and after the outage the update completes and the invocation finishes on the target.
#[test]
#[timeout("120s")]
async fn an_unavailable_component_service_at_a_host_call_update_point_retries_and_fails_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let mut http_server = TestHttpServer::start().await;
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    // Request the update while `f1` is held, with the target's metadata unavailable once its
    // component was fetched.
    let mut control = http_server.f1_control(100).await;
    let fiber = executor.spawn_invoke_and_await(&component, &agent_id, "f1", data_value!(50u64));
    control.await_reached().await;
    outage.make_metadata_unavailable_after_get(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_metadata(
            &worker_id,
            RECOVERY_RETRY_TIMEOUT,
            "a refused recovery",
            |metadata| {
                outage.refused() > 0 && metadata.last_error_kind == Some(OplogErrorKind::Recovery)
            },
        )
        .await?;
    let during = executor.get_worker_metadata(&worker_id).await?;

    // After the outage, the restarted `f1` runs to its end on the target.
    outage.end();
    control.resume();
    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    control2.resume();
    let result = fiber.await??;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_errors = oplog.count_of(|entry| {
        matches!(entry, PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Invocation)
    });
    let recovery_errors = oplog.count_of(|entry| {
        matches!(entry, PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Recovery)
    });
    drop(executor);
    http_server.abort();

    // During the outage the agent retried through recovery, on the source, with the update
    // pending.
    assert_eq!(during.last_error_kind, Some(OplogErrorKind::Recovery));
    assert!(recovery_errors > 0);
    assert_eq!(during.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&during), UpdateCounts::new(1, 0, 0));

    // The invocation recorded no error and finished on the target.
    assert_eq!(invocation_errors, 0);
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}
