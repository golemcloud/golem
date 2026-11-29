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
#[timeout("120s")]
async fn queued_methods_validate_against_the_selected_update_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::caller::Caller;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::{AgentInvocation, InvocationId};
    use golem_common::schema::SchemaValue;
    use golem_worker_executor::worker::ResultOrSubscription;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TestHttpServer::start().await;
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
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "revision_one_only", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let mut control = http_server.f1_control(2117).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_clone = agent_id.clone();
    let held = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_clone,
                "blocking_stable",
                data_value!(2117u64),
            )
            .await
    });
    control.await_reached().await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let pending = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(1, 0, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, component.revision);

    let invocation = |method_name: &str| AgentInvocation::AgentMethod {
        idempotency_key: InvocationId(uuid::Uuid::new_v4()),
        method_name: method_name.to_string(),
        allow_streams: false,
        input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: Caller::anonymous(),
        scope_card: None,
    };
    let removed = invocation("revision_one_only");
    let added = invocation("revision_two_only");
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    for request in [&removed, &added] {
        assert!(matches!(
            worker.clone().invoke(request.clone()).await?,
            ResultOrSubscription::Pending(_)
        ));
    }
    // Both observations use revision one's read-only policy while the update is
    // pending. Revision two makes the method mutating, so neither caller may
    // borrow the other key's execution result.
    let mut reads = [
        Box::pin(
            worker
                .clone()
                .invoke_and_await(invocation("revision_cache_probe")),
        ),
        Box::pin(
            worker
                .clone()
                .invoke_and_await(invocation("revision_cache_probe")),
        ),
    ];
    for read in &mut reads {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), read)
                .await
                .is_err(),
            "a cache miss cannot complete while the gate is held"
        );
    }
    assert!(!held.is_finished());
    control.resume();
    assert_eq!(held.await??.into_typed::<u32>()?, 100);

    assert!(matches!(
        worker.clone().invoke_and_await(removed).await,
        Err(WorkerExecutorError::InvalidRequest { details })
            if details.contains("revision_one_only") && details.contains("not found")
    ));
    let output = worker.clone().invoke_and_await(added).await?;
    assert_eq!(output.component_revision, Some(target.revision));
    assert!(matches!(
        output.result,
        golem_common::model::AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(2)
        }
    ));
    let mut values = Vec::new();
    for read in reads {
        let output = read.await?;
        assert_eq!(output.component_revision, Some(target.revision));
        let golem_common::model::AgentInvocationResult::AgentMethod {
            output: SchemaValue::U32(value),
        } = output.result
        else {
            panic!("expected the selected revision's counter result");
        };
        values.push(value);
    }
    values.sort();
    assert_eq!(values, vec![101, 102]);
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
            .await?
            .into_typed::<u32>()?,
        102
    );
    http_server.abort();
    Ok(())
}

/// A repeated trigger with an accepted key is answered by the retained invocation, even after an
/// update removed its method.
#[test]
#[timeout("120s")]
async fn repeated_trigger_after_an_update_keeps_the_retained_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{AgentInvocationMode, InvocationStart};
    use golem_common::model::IdempotencyKey;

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
    let key = IdempotencyKey::fresh();
    let (_, input) = data_value!().into_parts();
    let trigger = |method_name: &str| -> anyhow::Result<InvocationStart> {
        Ok({
            let mut start = executor
                .invocation(&component, method_name)
                .on_agent(&worker_id)
                .with_component_id()
                .idempotency_key(&key)
                .with_request_key()
                .mode(AgentInvocationMode::Schedule)
                .build()?;
            start.input = Some(input.clone().try_into().map_err(anyhow::Error::msg)?);
            start
        })
    };
    let starts = |entries: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        entries
            .iter()
            .filter(|entry| {
                matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(&start.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(call)
                                if call.method_name == "revision_one_only"))
            })
            .count()
    };

    executor
        .invoke_agent_session(trigger("revision_one_only")?)
        .await?;
    // Invocations run in order, so this read returns after the trigger finished.
    executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    // Revision two cannot replay the removed method, so the update restores a snapshot.
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;

    executor
        .invoke_agent_session(trigger("revision_one_only")?)
        .await?;
    assert_eq!(
        starts(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?),
        1,
        "the repeated trigger must not execute the method again"
    );

    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // An account requests the update: the queued manual update and its `PendingUpdate` both
    // record it.
    let requester = callers::account(AccountId::new());
    let attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Manual,
            updated_component.revision,
            false,
            requester.clone(),
        )
        .await?;

    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let requesters = update_requesters(&executor, &worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Explanation: we can call 'get' on the updated component that does not exist in previous
    // versions, and it returns the previous global state which has been transferred to it
    // using the v2 component's 'save' function through the v3 component's load function.

    drop(executor);
    http_server.abort();

    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    assert_requested_by(&requesters, attempt, &requester, 2);

    Ok(())
}

/// A stop arriving while a manual update is in flight must not deadlock either side.
///
/// The update is enqueued from the invocation loop, under the worker lifecycle lock, while an
/// interrupt takes the same worker down. The order is forced: the loop is held inside its
/// enqueue, the interrupt is issued against it, then the enqueue is released. Either outcome is
/// legal, a hang is not - and the timeout is the assertion.
#[test]
#[tracing::instrument]
#[timeout(120000)]
async fn a_stop_racing_a_manual_update_never_deadlocks(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    // The loop is held inside its enqueue of the update, under the worker lifecycle lock, and
    // the interrupt is issued while it waits there.
    let mut gate = executor
        .gate_next_pending_update_enqueue(&worker_id.agent_id)
        .await;
    let update = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        let revision = updated_component.revision;
        spawn(
            async move {
                executor
                    .manual_update_worker(&worker_id, revision, false)
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::timeout(Duration::from_secs(60), gate.entered())
        .await
        .map_err(|_| anyhow::anyhow!("the loop never reached the update's enqueue"))?;
    let stop = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        spawn(async move { executor.interrupt(&worker_id).await }.in_current_span())
    };
    // The interrupt has to take the worker down while the loop holds the lock; a short wait
    // without a hook for "the stop is waiting on the loop", then the enqueue is released.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(gate);

    let (update, stop) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(update, stop)
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!("a stop racing a manual update deadlocked: neither call came back")
    })?;
    // Either may fail on its own terms - the worker is being stopped - but neither may hang, and
    // the executor has to stay usable afterwards.
    let _ = update?;
    let _ = stop?;

    // The worker is still answerable, and on a revision that is one of the two legal outcomes -
    // the method set differs between them, so the probe is the metadata rather than a call.
    let metadata = tokio::time::timeout(
        Duration::from_secs(60),
        executor.get_worker_metadata(&worker_id),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the agent never answered again after the race"))??;
    assert!(
        metadata.component_revision == updated_component.revision
            || metadata.component_revision == ComponentRevision::INITIAL,
        "the update either landed or did not, but the revision must be one of the two, got {:?}",
        metadata.component_revision
    );
    assert!(
        !matches!(metadata.status, AgentStatus::Failed),
        "a stop racing an update must not fail the agent, got {:?}",
        metadata.status
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_without_save_snapshot(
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
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    // The save fails, so no `PendingUpdate` exists: the queued manual update alone records the
    // requester.
    let requester = callers::account(AccountId::new());
    let attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Manual,
            updated_component.revision,
            false,
            requester.clone(),
        )
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let requesters = update_requesters(&executor, &worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Explanation: We are trying to update v1 to v3 using snapshots, but v1 does not
    // export a save function, so the update attempt fails and the worker continues running
    // the original version which we can invoke.
    // f3 returns args.len() + env_vars.len(): no args, PORT, and the GOLEM_AGENT_ID,
    // GOLEM_AGENT_KEY, GOLEM_AGENT_TYPE and GOLEM_COMPONENT_REVISION that Golem sets
    assert_eq!(result.into_typed::<u64>()?, 5);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));
    assert_requested_by(&requesters, attempt, &requester, 1);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn auto_update_on_running_followed_by_manual(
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

    let updated_component_1 = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component_1.revision
    );

    let updated_component_2 = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component_2.revision
    );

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
        .auto_update_worker(&worker_id, updated_component_1.revision, false)
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component_2.revision, false)
        .await?;
    control.resume();

    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);
    control2.resume();

    let result1 = fiber.await??;
    info!("result1: {result1:?}");

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    info!("result2: {result2:?}");

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Expectation: f1 is interrupted in the middle to update the worker, so it get restarted
    // and eventually finishes with 150. The update is marked as a success, but immediately
    // it gets updated again to v3 on which we can call the previously non-existent 'get'
    // function to get the same state that was generated by 'v2'.
    assert_eq!(result1.into_typed::<u64>()?, 150);
    assert_eq!(result2.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component_2.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 2, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_with_failing_load(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    // Explanation: We try to update v2 to v4, but v4's load function always fails. So
    // the component must stay on v2, on which we can invoke f3.
    // f3 returns args.len() + env_vars.len(): no args, PORT, and the GOLEM_AGENT_ID,
    // GOLEM_AGENT_KEY, GOLEM_AGENT_TYPE and GOLEM_COMPONENT_REVISION that Golem sets
    assert_eq!(result.into_typed::<u64>()?, 5);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));

    Ok(())
}

/// Starts a resident `SaveFaultAgent` whose save hook asks a local server whether to fail: the
/// server answers with `faults` in order and "ok" after them. Gives the agent, a new revision of
/// its component to update to, and the count of saves that asked the server.
async fn start_save_fault_agent(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    constructor_parameter_echo: &PrecompiledComponent,
    faults: &'static [&'static str],
) -> anyhow::Result<SaveFaultAgent> {
    let saves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let route = {
        let saves = saves.clone();
        Router::new().route(
            "/save-fault",
            axum::routing::get(move || {
                let save = saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { faults.get(save).copied().unwrap_or("ok") }
            }),
        )
    };
    let fault_server = LocalHttpServer::serve(route).await?;
    let port = fault_server.port();

    let executor = start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(256 * 1024 * 1024);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, constructor_parameter_echo)
        .store()
        .await?;
    let agent_id = agent_key!("SaveFaultAgent", "resident");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "setFaultPort",
            data_value!(port as f64),
        )
        .await?;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
    }
    let target = executor
        .update_component(&component.id, "golem_it_constructor_parameter_echo")
        .await?;
    Ok(SaveFaultAgent {
        executor,
        component,
        agent_id,
        worker_id,
        target_revision: target.revision,
        saves,
        fault_server,
    })
}

struct SaveFaultAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    target_revision: ComponentRevision,
    saves: Arc<std::sync::atomic::AtomicUsize>,
    fault_server: LocalHttpServer,
}

impl SaveFaultAgent {
    /// Requests a manual update, waits until it fails, and gives the details of the failure.
    async fn failed_update(&self) -> anyhow::Result<String> {
        self.executor
            .manual_update_worker(&self.worker_id, self.target_revision, false)
            .await?;
        let failed = self
            .executor
            .wait_for_update_counts(&self.worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
            .await?;
        Ok(failed
            .updates
            .iter()
            .find_map(|record| match record {
                UpdateRecord::FailedUpdate(update) => update.details.clone(),
                _ => None,
            })
            .unwrap_or_default())
    }

    /// Requests the manual update again at once and checks that it succeeds with the second save.
    async fn retried_update_succeeds(self) -> anyhow::Result<()> {
        self.executor
            .manual_update_worker(&self.worker_id, self.target_revision, false)
            .await?;
        let settled = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let metadata = self.executor.get_worker_metadata(&self.worker_id).await?;
                let UpdateCounts {
                    pending,
                    successful,
                    failed,
                } = UpdateCounts::of(&metadata);
                if pending == 0 && successful + failed == 2 {
                    break anyhow::Ok(metadata);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let failures: Vec<_> = settled
            .updates
            .iter()
            .filter_map(|record| match record {
                UpdateRecord::FailedUpdate(update) => update.details.clone(),
                _ => None,
            })
            .collect();
        let saves = self.saves.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            UpdateCounts::of(&settled),
            UpdateCounts::new(0, 1, 1),
            "{failures:?}, saves: {saves}"
        );
        assert_eq!(settled.component_revision, self.target_revision);
        assert_eq!(saves, 2);

        let count = self
            .executor
            .invoke_and_await_agent(&self.component, &self.agent_id, "get", data_value!())
            .await?;
        assert_eq!(count.into_typed::<f64>()?, 2.0);
        self.executor
            .check_oplog_is_queryable(&self.worker_id)
            .await?;
        drop(self.fault_server);
        Ok(())
    }
}

/// A save hook that runs out of memory fails the manual update. A second manual update requested
/// right after it, with no invocation, interrupt or eviction in between, takes its snapshot and
/// succeeds: the agent restarts with new memory permits, so the save does not run on the instance
/// that trapped.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_manual_update_after_a_save_hook_ran_out_of_memory_succeeds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let agent =
        start_save_fault_agent(deps, &context, constructor_parameter_echo, &["oom"]).await?;
    assert_eq!(
        agent.failed_update().await?,
        "failed to get a snapshot for manual update: Out of memory"
    );
    agent.retried_update_succeeds().await
}

/// A save hook that throws traps the guest (the SDK turns the uncaught error into a panic), and
/// it throws on every save: a restart would not heal it. So the agent keeps its instance after the
/// failed update, and a second update requested right after it fails without running the hook
/// again, as before the out-of-memory restart. The server counts each save that reached the hook.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_manual_update_whose_save_hook_threw_keeps_the_instance(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("constructor_parameter_echo")] constructor_parameter_echo: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let agent = start_save_fault_agent(
        deps,
        &context,
        constructor_parameter_echo,
        &["throw", "throw"],
    )
    .await?;
    let failure = agent.failed_update().await?;
    assert!(
        failure.starts_with("failed to get a snapshot for manual update: ")
            && failure.contains("save fault"),
        "{failure}"
    );

    agent
        .executor
        .manual_update_worker(&agent.worker_id, agent.target_revision, false)
        .await?;
    let settled = agent
        .executor
        .wait_for_update_counts(&agent.worker_id, UpdateCounts::new(0, 0, 2), SETTLE_TIMEOUT)
        .await?;
    let saves = agent.saves.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(saves, 1, "{:?}", settled.updates);
    assert_ne!(settled.component_revision, agent.target_revision);
    drop(agent.fault_server);
    Ok(())
}

struct SnapshotLoadKeyValueService {
    inner: Arc<dyn KeyValueService>,
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl KeyValueService for SnapshotLoadKeyValueService {
    async fn get(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if bucket == "snapshot-load" {
            self.entered.send(key.clone())?;
            self.release.acquire().await?.forget();
        }
        self.inner.get(environment_id, bucket, key).await
    }

    async fn delete(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<()> {
        self.inner.delete(environment_id, bucket, key).await
    }

    async fn delete_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<()> {
        self.inner.delete_many(environment_id, bucket, keys).await
    }

    async fn exists(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<bool> {
        self.inner.exists(environment_id, bucket, key).await
    }

    async fn get_keys(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.get_keys(environment_id, bucket).await
    }

    async fn get_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.inner.get_many(environment_id, bucket, keys).await
    }

    async fn set(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
        outgoing_value: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.inner
            .set(environment_id, bucket, key, outgoing_value)
            .await
    }

    async fn set_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key_values: Arc<[(String, Vec<u8>)]>,
    ) -> anyhow::Result<()> {
        self.inner
            .set_many(environment_id, bucket, key_values)
            .await
    }
}

/// The update agent of a manual update test, on revision 2 with `f1` called once, so its state is
/// 150. The env variable `snapshot_env` of the agent steers the save of revision 2
/// (`SAVE_SNAPSHOT`) or the load of the target revision 3 (`LOAD_SNAPSHOT`).
async fn manual_update_agent_with_snapshot_env(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v2: &PrecompiledComponent,
    http_server: &TestHttpServer,
    snapshot_env: (&str, &str),
) -> anyhow::Result<(
    ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
    ComponentDto,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([
                ("PORT".to_string(), http_server.port().to_string()),
                (snapshot_env.0.to_string(), snapshot_env.1.to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;
    Ok((component, agent_id, worker_id, target))
}

/// An interrupt during the snapshot load of a manual update leaves the update pending. The load is
/// held at its key-value read while the interrupt arrives. The resume waits until the interrupted
/// start has unloaded the agent: a resume while the agent is still loaded starts nothing. The next
/// start loads the snapshot again, and only that load applies the update.
#[test]
#[timeout("120s")]
async fn an_interrupted_snapshot_load_keeps_a_manual_update_pending_and_the_next_start_loads_it_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (entered, mut loads) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let release_service = release.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_service: Some(Arc::new(move |inner| {
                Arc::new(SnapshotLoadKeyValueService {
                    inner,
                    entered: entered.clone(),
                    release: release_service.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id, target) = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        &http_server,
        ("LOAD_SNAPSHOT", "read-key"),
    )
    .await?;
    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    let owned_agent_id = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    let snapshot_key = before_update.clone().into_typed::<u64>()?.to_string();
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), loads.recv()).await?,
        Some(snapshot_key.clone())
    );
    executor
        .interrupt_loaded_worker(
            &worker_id.agent_id,
            golem_service_base::error::worker_executor::InterruptKind::Interrupt(
                golem_common::model::Timestamp::now_utc(),
            ),
        )
        .await?;
    release.add_permits(1);
    let interrupted = executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(30),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    executor.resume(&worker_id, false).await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), loads.recv()).await?,
        Some(snapshot_key)
    );
    release.add_permits(1);
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;
    let updated = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();

    assert_eq!(interrupted.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&interrupted), UpdateCounts::new(1, 0, 0));
    assert_eq!(before_update, after_update);
    assert_eq!(updated.component_revision, target.revision);
    assert_eq!(UpdateCounts::of(&updated), UpdateCounts::new(0, 1, 0));
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
    );
    Ok(())
}

/// A guest exit during the snapshot load of a manual update fails the update with a message that
/// names the exit, and the agent stays on its source revision with its state.
#[test]
#[timeout("120s")]
async fn a_guest_exit_during_the_snapshot_load_fails_a_manual_update_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id, target) = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        &http_server,
        ("LOAD_SNAPSHOT", "exit"),
    )
    .await?;

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let state = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?
        .into_typed::<u64>()?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();

    let (details, class) = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some((
                update.details.clone().unwrap_or_default(),
                update.failure_class,
            )),
            _ => None,
        })
        .expect("the exit must record a failed update");
    assert_eq!(
        details,
        "Manual update failed to load snapshot: the agent exited during the snapshot load"
    );
    assert_eq!(class, UpdateFailureClass::Interrupted);
    assert_eq!(state, 150);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));
    Ok(())
}

/// A guest exit during the snapshot save of a manual update is a lifecycle event: the update fails
/// with the class `Interrupted`, and the agent stays on its source revision.
#[test]
#[timeout("120s")]
async fn a_guest_exit_during_the_snapshot_save_fails_a_manual_update_as_interrupted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = TestHttpServer::start().await;
    let (component, _agent_id, worker_id, target) = manual_update_agent_with_snapshot_env(
        &executor,
        &context,
        agent_update_v2,
        &http_server,
        ("SAVE_SNAPSHOT", "exit"),
    )
    .await?;

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    http_server.abort();

    let (details, class) = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some((
                update.details.clone().unwrap_or_default(),
                update.failure_class,
            )),
            _ => None,
        })
        .expect("the exit must record a failed update");
    assert_eq!(
        details,
        "failed to get a snapshot for manual update: it called exit"
    );
    assert_eq!(class, UpdateFailureClass::Interrupted);
    assert_eq!(failed.component_revision, component.revision);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_using_v11(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Explanation: we can call 'get' on the updated component that does not exist in previous
    // versions, and it returns the previous global state which has been transferred to it
    // using the v2 component's 'save' function through the v3 component's load function.

    drop(executor);
    http_server.abort();

    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn manual_update_on_idle_using_golem_rust_sdk(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = TestHttpServer::start().await;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), http_server.port().to_string());

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;

    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Explanation: we can call 'get' on the updated component that does not exist in previous
    // versions, and it returns the previous global state which has been transferred to it
    // using the v2 component's 'save' function through the v3 component's load function.

    drop(executor);
    http_server.abort();

    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn agent_can_be_invoked_after_manual_snapshot_update_and_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v2)
        .store()
        .await?;

    let agent_id = agent_key!("UpdateTest");

    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v3_release")
        .await?;

    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    // restart and force the agent to reload the last snapshot
    drop(executor);
    let executor = start(deps, &context).await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(result.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_))),
        "routine recovery must not append a recovery-success marker"
    );

    Ok(())
}

/// A second manual update on the same agent. The first one leaves a snapshot
/// baseline behind, and everything after it still has to be replayed unless the
/// pending update's own override survives.
///
/// `SnapshotUpdateTest` stamps the build that wrote the snapshot into it, so
/// each update's own snapshot round-trip is visible: `1` after the update out of
/// v1, `2` after the one out of v2.
#[test]
#[tracing::instrument]
async fn manual_update_on_idle_twice(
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

    // A suffix between the two snapshots for the second update to account for.
    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    // Both revisions carry the same build, so nothing depends on a behaviour change.
    let first = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, first.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, first.revision, Duration::from_secs(30))
        .await?;

    let after_first = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    let second = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, second.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, second.revision, Duration::from_secs(30))
        .await?;

    let after_second = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    assert_ne!(second.revision, first.revision);
    assert_eq!(initial.into_typed::<u32>()?, 0);
    assert_eq!(after_first.into_typed::<u32>()?, 1);
    assert_eq!(after_second.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, second.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 2, 0));

    Ok(())
}

/// A manual update to a revision carrying an earlier build. Automatic update
/// cannot do this once any recorded invocation diverges, which is what makes
/// the snapshot path the one a rollback has to use.
#[test]
#[tracing::instrument]
async fn manual_update_on_idle_to_earlier_component(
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

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    let forward = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, forward.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, forward.revision, Duration::from_secs(30))
        .await?;

    let after_forward = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;

    // Re-uploading the original build as a new revision is what a rollback is.
    let back = executor
        .update_component(&component.id, "it_agent_update_v1_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, back.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, back.revision, Duration::from_secs(30))
        .await?;

    let after_rollback = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    // The snapshot carries the agent's state across both builds.
    assert_eq!(after_forward.into_typed::<u32>()?, 1);
    assert_eq!(after_rollback.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, back.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 2, 0));

    Ok(())
}

/// An automatic update on an agent that has already had a manual one.
///
/// The manual update's snapshot is the authoritative replay baseline, so a later
/// automatic update must replay only the suffix after it. The prefix cannot
/// replay: it recorded a `component_version` of 1 under a build that now answers
/// 2, so divergence detection would fail the update.
///
/// This does not guard the `set_override` fix, which it survives. It goes red
/// when the status reducer stops folding the snapshot region into the skipped
/// regions.
#[test]
#[tracing::instrument]
async fn auto_update_on_idle_after_manual_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("SnapshotCounter", "auto-after-manual");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    // Recorded under the original build, and unreplayable under any other one.
    let version_before = executor
        .invoke_and_await_agent(&component, &counter_id, "component_version", data_value!())
        .await?;

    let migrated = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, migrated.revision, false)
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Same build again, so nothing after the snapshot can diverge.
    let later = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, later.revision, false)
        .await?;
    let count = executor
        .invoke_and_await_agent(&component, &counter_id, "get", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);

    assert_eq!(version_before.into_typed::<u32>()?, 1);
    assert_eq!(count.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, later.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 2, 0));

    Ok(())
}
