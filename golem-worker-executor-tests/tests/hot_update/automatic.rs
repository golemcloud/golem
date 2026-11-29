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
use pretty_assertions::{assert_eq, assert_ne};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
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

#[test]
#[tracing::instrument]
async fn auto_update_on_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();

    let mut control = http_server.f1_control(100).await;
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(50u64))
                .await
        }
        .in_current_span(),
    );

    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    control.resume();
    let mut control2 = http_server.f1_control(110).await;

    control2.await_reached().await;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);
    control2.resume();

    let result = fiber.await??;
    info!("result: {result:?}");

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?; // awaiting a result from f3 to make sure the metadata already contains the updates
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: f1 is interrupted in the middle to update the worker, so it get restarted
    // and eventually finishes with 150. The update is marked as a success.
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0
    assert_eq!(result.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn incompatible_http_timeout_update_rejects_and_recovers_queued_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_update_effect")] baseline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
    let router = Router::new().route(
        "/message",
        post(move || {
            let observed = observed.clone();
            async move {
                let count = observed.fetch_add(1, Ordering::SeqCst) + 1;
                format!("response-{count}")
            }
        }),
    );
    let server = LocalHttpServer::serve(router).await?;
    let url = server.url("/message");
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, baseline)
        .store()
        .await?;
    let id = agent_key!("HttpUpdateProbe", "http-history");
    let worker = executor.start_agent(&component.id, id.clone()).await?;
    let result = executor
        .invoke_and_await_agent(&component, &id, "run", data_value!(url.clone()))
        .await?;
    assert_eq!(result.into_typed::<String>()?, "response-1");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let control_id = agent_key!("HttpUpdateProbe", "no-http-history");
    let control = executor
        .start_agent(&component.id, control_id.clone())
        .await?;
    let updated = executor
        .update_component(&component.id, "golem_it_http_update_effect_timeout")
        .await?;
    executor
        .auto_update_worker(&control, updated.revision, false)
        .await?;
    let result = executor
        .invoke_and_await_agent(&component, &control_id, "ping", data_value!())
        .await?;
    assert_eq!(result.into_typed::<String>()?, "timeout");
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(&control).await?),
        UpdateCounts::new(0, 1, 0)
    );

    let FetchGate {
        entered: fetch_entered,
        release: release_fetch,
    } = outage.gate_component(updated.revision);
    executor
        .auto_update_worker(&worker, updated.revision, false)
        .await?;
    fetch_entered.await?;
    let ping_key = golem_common::model::IdempotencyKey::fresh();
    let stored_ping_key = executor
        .external_invocation_key(&worker.agent_id, &ping_key, "ping")
        .await?;
    let mut result_wait = crate::invocation_waits::result_wait(&worker.agent_id, &stored_ping_key);
    let ping = {
        let executor = executor.clone();
        let component = component.clone();
        let id = id.clone();
        let key = ping_key.clone();
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &id, &key, "ping", data_value!())
                .await
        }))
    };
    result_wait.entered().await?;
    let queued = executor.get_worker_metadata(&worker).await?;
    assert_eq!(queued.pending_invocation_count, 1);
    assert_eq!(UpdateCounts::of(&queued), UpdateCounts::new(1, 0, 0));
    release_fetch.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(20), ping).await???;
    assert_eq!(result.into_typed::<String>()?, "baseline");
    let metadata = executor.get_worker_metadata(&worker).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.pending_invocation_count, 0);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));
    assert!(metadata.updates.iter().any(|update| matches!(update,
        UpdateRecord::FailedUpdate(update) if update.details.as_deref().is_some_and(|details|
            details.starts_with("UPDATE_REPLAY_FAILED:")))));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    drop(executor);

    let executor = start(deps, &context).await?;
    let result = executor
        .invoke_and_await_agent(&component, &id, "ping", data_value!())
        .await?;
    assert_eq!(result.into_typed::<String>()?, "baseline");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "completed replay must not repeat HTTP"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let queued_ping = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(params)
                if matches!(&params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == stored_ping_key) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the ping must be durably queued");
    let pending_update = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update must be enqueued")
        .oplog_index;
    let failed_update = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
        .expect("the update must be rejected")
        .oplog_index;
    assert!(pending_update < queued_ping && queued_ping < failed_update);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
        1
    );
    for (method_name, expected_completions) in [("run", 1), ("ping", 2)] {
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationFinished(finished)
                        if finished.method_name.as_deref() == Some(method_name)))
                .count(),
            expected_completions,
            "unexpected completion count for {method_name}"
        );
    }
    let fresh = executor
        .invoke_and_await_agent(&component, &id, "run", data_value!(url))
        .await?;
    assert_eq!(fresh.into_typed::<String>()?, "response-2");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_without_snapshot_falls_back_to_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let stable = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(stable.into_typed::<u32>()?, 7);
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let success = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("automatic fallback must record a successful terminal outcome");
    assert_eq!(success.mode, AgentUpdateMode::Automatic);
    assert!(success.snapshot_assisted_details.is_none());

    let source = executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(source.into_typed::<u32>()?, 2);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// An interrupt that lands while the start replays the whole history of a pending plain automatic
/// update of an idle agent on its target, with the replay held at the HTTP call of
/// `blocking_stable`. The published status of the agent stays `Idle` during the start, so the
/// interrupt is ignored, and the update completes.
#[test]
#[timeout("120s")]
async fn an_interrupt_during_the_full_replay_of_a_pending_automatic_update_of_an_idle_agent_is_ignored_and_the_update_completes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "blocking_stable",
            data_value!(903u64),
        )
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    let mut replaying = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        "client::send",
        golem_worker_executor_test_utils::ReplayAdmissionStage::BeforeScope,
    );
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    tokio::time::timeout(Duration::from_secs(30), replaying.entered()).await?;
    let interrupt = executor.interrupt(&worker_id);
    let interrupted_while_held = tokio::time::timeout(Duration::from_secs(10), interrupt).await;
    let while_held = executor.get_worker_metadata(&worker_id).await?;
    replaying.release();
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let updated = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let (descriptions, _) = update_entries(&executor, &worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let stable = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?
        .into_typed::<u32>()?;

    assert!(
        matches!(interrupted_while_held, Ok(Ok(()))),
        "{interrupted_while_held:?}"
    );
    assert_eq!(while_held.status, AgentStatus::Idle);
    assert_eq!(UpdateCounts::of(&while_held), UpdateCounts::new(1, 0, 0));
    assert_eq!(while_held.component_revision, component.revision);
    assert_eq!(updated.status, AgentStatus::Idle);
    assert_eq!(updated.component_revision, target.revision);
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
    );
    assert_eq!(stable, 7);
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_full_replay_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_automatic_update_rejects_agent_mode_change(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotPolicy::Disabled,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn failing_auto_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();

    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: we finish executing f1 which returns with 300. Then we try updating, but the
    // updated f1 would return 150 which we detect as a divergence and fail the update. After this
    // f2's original version is executed which returns random u64.
    assert_ne!(result.clone().into_typed::<u64>()?, 150);
    assert_ne!(result.into_typed::<u64>()?, 300);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle_with_non_diverging_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f4", data_value!())
        .await?;

    info!("result: {result:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the f3 function is not changing between the versions, so we can safely
    // update the component and call f4 which only exists in the new version.
    // the current state which is 0
    assert_eq!(result.into_typed::<u64>()?, 11);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn failing_auto_update_on_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();

    let mut control = http_server.f1_control(100).await;
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(20u64))
                .await
        }
        .in_current_span(),
    );

    control.await_reached().await;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    control.resume();
    let mut control2 = http_server.f1_control(110).await;

    control2.await_reached().await;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);
    control2.resume();

    let result = fiber.await??;
    info!("result: {result:?}");

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?; // awaiting a result from f3 to make sure the metadata already contains the updates
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: f1 is interrupted in the middle to update the worker, so it get restarted
    // and tries to get updated, but it fails because f2 was previously executed, and it is
    // diverging from the new version. The update is marked as a failure and the invocation continues
    // with the original version, resulting in 300.
    assert_eq!(result.into_typed::<u64>()?, 300);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_idle_to_non_existing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // Now we try to update to version target_version + 1, which does not exist.
    executor
        .auto_update_worker(&worker_id, updated_component.revision.next()?, false)
        .await?;

    // We expect this update to fail, and the component to remain on `target_version` and remain
    // responsible to further invocations:

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0
    assert_eq!(result1.into_typed::<u64>()?, 0);
    assert_eq!(result2.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 1));
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(failed.starts_with("UPDATE_TARGET_NOT_FOUND: "), "{failed}");

    Ok(())
}

/// Check that GOLEM_COMPONENT_REVISION environment variable is updated as part of a worker update
#[test]
#[tracing::instrument]
async fn update_component_revision_environment_variable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("RevisionEnvAgent");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_revision_from_env_var",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "0");
    }

    let updated_component_1 = executor
        .update_component(&component.id, "it_agent_update_v1_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component_1.revision, false)
        .await?;

    {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_revision_from_env_var",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "0");

        // FIXME: broken as get-environment during the replay is getting cached
        // assert_eq!(result, data_value!("1"));
    }

    // agent created on the new version sees correct component version
    {
        let worker2 = crate::agent::create_unkeyed_agent(
            &executor,
            &component,
            &agent_key!("RevisionEnvAgent"),
        )
        .await?;

        let result = crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &worker2,
            None,
            "get_revision_from_env_var",
            data_value!(),
        )
        .await?;

        assert_eq!(result.into_typed::<String>()?, "1");
    }

    let updated_component_2 = executor
        .update_component(&component.id, "it_agent_update_v1_release")
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component_2.revision, false)
        .await?;

    {
        let result = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_revision_from_env_var",
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "2");
    }

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_with_disable_wakeup_keeps_worker_interrupted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let mut http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    // Invoke f1 with a blocking control point so the worker stays Running
    let mut control = http_server.f1_control(100).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(&component_clone, &agent_id_clone, "f1", data_value!(50u64))
                .await
        }
        .in_current_span(),
    );

    // Wait until the worker reaches the blocking point (Running state)
    control.await_reached().await;

    // Interrupt and resume concurrently: interrupt() blocks until the worker is
    // actually interrupted, but the worker is waiting for the HTTP response,
    // so we must resume the HTTP server in parallel to avoid a deadlock.
    let executor_clone2 = executor.clone();
    let worker_id_clone2 = worker_id.clone();
    let interrupt_fiber = spawn(async move { executor_clone2.interrupt(&worker_id_clone2).await });
    control.resume();
    interrupt_fiber.await??;

    // The invoke should fail due to interruption
    let _ = fiber.await?;

    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;

    // Upload an updated component
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    // Request auto-update with disable_wakeup=true
    executor
        .auto_update_worker(&worker_id, updated_component.revision, true)
        .await?;

    // Give some time for any unintended wake-up to happen
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Verify the worker is still Interrupted (not woken up)
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // The worker should still be interrupted since disable_wakeup was true
    assert_eq!(metadata.status, AgentStatus::Interrupted);
    // The update should be pending, not yet applied
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(1, 0, 0));

    Ok(())
}

/// An automatic update whose target makes a different host call than the recorded one fails with
/// the class `Divergence` and the divergence at the recorded `Start`. After a real restart, the
/// agent metadata and the public oplog still show the class, the index, both calls and the
/// request of the recorded call.
#[test]
#[timeout("120s")]
async fn a_diverging_automatic_update_keeps_its_class_and_divergence_across_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::{ReplayStep, StartIdentityField};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let source_result = executor
        .invoke_and_await_agent(&component, &agent_id, "suffix_host_value", data_value!())
        .await?;
    assert_eq!(source_result.into_typed::<u32>()?, 7);
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let from_metadata = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update fails");
    let from_oplog = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::FailedUpdate(params) => Some(params),
            _ => None,
        })
        .expect("the oplog records the failed update");
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(from_metadata.failure_class, UpdateFailureClass::Divergence);
    assert_eq!(from_oplog.failure_class, UpdateFailureClass::Divergence);
    assert!(
        from_oplog
            .details
            .as_deref()
            .is_some_and(|details| details.starts_with("UPDATE_REPLAY_FAILED")),
        "{:?}",
        from_oplog.details
    );
    let divergence = from_oplog
        .divergence
        .clone()
        .expect("the oplog keeps the divergence");
    assert_eq!(from_metadata.divergence.as_ref(), Some(&divergence));
    // The new code decides the divergence of an update replay, so it names no replay start.
    assert_eq!(divergence.replay_start, None);

    // The index names the recorded `Start` of the call that the source made.
    let recorded = oplog
        .iter()
        .find(|entry| entry.oplog_index == divergence.oplog_index)
        .expect("the divergence names an entry of the oplog");
    let PublicOplogEntry::Start(recorded) = &recorded.entry else {
        panic!("the divergence names a Start: {:?}", recorded.entry);
    };
    let (ReplayStep::HostCall(expected), ReplayStep::HostCall(actual)) =
        (&divergence.expected, &divergence.actual)
    else {
        panic!("both steps are host calls: {divergence:?}");
    };
    assert_eq!(expected.function_name, recorded.function_name);
    assert!(expected.function_name.contains("bytes"), "{expected:?}");
    assert!(actual.function_name.contains("u64"), "{actual:?}");
    assert!(
        divergence
            .mismatched
            .contains(&StartIdentityField::FunctionName)
    );
    assert!(recorded.request.is_some());
    assert_eq!(expected.request.as_deref(), recorded.request.as_ref());
    Ok(())
}
