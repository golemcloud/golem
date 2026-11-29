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
use pretty_assertions::assert_eq;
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
#[tracing::instrument]
async fn gol838_primary_reconstruction_retains_cancelled_accessor_preparation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    #[tagged_as("agent_update_v2")] _agent_update_v2: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent::AgentConfigSource;
    use golem_common::model::card::parse_polymorphic_permission;
    use golem_common::model::{IdempotencyKey, PromiseId};
    use golem_test_framework::dsl::stdout_event_matching;
    use golem_worker_executor_test_utils::ReplayAdmissionStage;

    const PROMISE: &str = "golem::api::get_promise_result";
    const CLOCK: &str = "clocks::monotonic-clock::wait-until";
    const CONFIG: &str = "golem::agent::get_config_value";
    for fail_metadata in [false, true] {
        let context = TestContext::new(last_unique_id);
        let outage = Arc::new(Outage::default());
        let wrapped_outage = outage.clone();
        let overrides = TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapped_outage.clone(),
                })
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let component =
            executor
                .component_dep(&context.default_environment_id, agent_update_v1)
                .update_agent_provision_config("WalletReplayProbe", |config| {
                    config.initial_permissions.lower_bound.positive.push(
                        parse_polymorphic_permission("config(?agent) @ * : read : *").unwrap(),
                    );
                    config.initial_permissions.lower_bound.negative.push(
                        parse_polymorphic_permission("secret(?env) @ * : hold : probe").unwrap(),
                    );
                })
                .store()
                .await?;
        let agent = agent_key!("WalletReplayProbe", "primary-preparation-cancellation");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        let promise = executor
            .invoke_and_await_agent(&component, &agent, "create_release_promise", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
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
        tokio::time::timeout(Duration::from_secs(10), end.entered()).await?;
        let clock_start = end.start_index();
        let invocation_start = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                executor.commit_oplog(&worker_id.agent_id).await?;
                let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                assert!(entries.iter().any(|entry| entry.oplog_index == clock_start
                    && matches!(&entry.entry, PublicOplogEntry::Start(call) if call.function_name == CLOCK)));
                let promise_start = entries.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(call) if call.function_name == PROMISE => Some(entry.oplog_index),
                    _ => None,
                });
                let invocation_start = entries.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(start) => match &start.invocation {
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == "cancel_then_read_config" => Some(entry.oplog_index),
                        _ => None,
                    },
                    _ => None,
                });
                if let (Some(promise_start), Some(invocation_start)) = (promise_start, invocation_start) {
                    assert!(entries.iter().any(|entry| matches!(&entry.entry,
                        PublicOplogEntry::End(call) if call.start_index == clock_start)));
                    assert!(!entries.iter().any(|entry| match &entry.entry {
                        PublicOplogEntry::End(call) => call.start_index == promise_start,
                        PublicOplogEntry::Cancelled(call) => call.start_index == promise_start,
                        PublicOplogEntry::CompletionDelivered(call) => call.start_index == clock_start,
                        PublicOplogEntry::CompletionDiscarded(call) => call.start_index == clock_start,
                        PublicOplogEntry::AgentInvocationFinished(_) => entry.oplog_index > invocation_start,
                        _ => false,
                    }), "the committed cut must retain incomplete A and markerless completed C");
                    break anyhow::Ok(invocation_start);
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        let target = executor
            .update_component(&component.id, "it_agent_update_v2_release")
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
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.auto_update_worker(&worker_id, target.revision, false),
        )
        .await??;
        end.abort();
        executor.shutdown_and_wait_for_invocation_loops().await?;
        drop(end);
        drop(executor);

        let (startup_entered, startup_release) = outage.gate_component(target.revision);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        tokio::time::timeout(Duration::from_secs(30), startup_entered).await??;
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
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(a.entered(), c.entered());
        })
        .await?;
        // Startup has already fetched its metadata. This gate selects only the update-point
        // preparation in the unfinished guest invocation, not creation of the replacement Store.
        let (metadata_entered, metadata_release) = outage.gate_metadata(target.revision);
        a.release();
        tokio::time::timeout(Duration::from_secs(10), metadata_entered).await??;
        let creations_before = outage.gets.lock().unwrap().clone();
        c.release();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if stdout_event_matching(&event, "wallet-replay-accessor-dropped\n") {
                    return anyhow::Ok(());
                }
            }
            anyhow::bail!("log stream ended before the guest dropped its accessor")
        })
        .await??;
        executor.commit_oplog(&worker_id.agent_id).await?;
        let held = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert!(
            !held.iter().any(|entry| entry.oplog_index > invocation_start
                && matches!(&entry.entry,
            PublicOplogEntry::Start(call) if call.function_name == CONFIG)),
            "the new config decision must wait for retained preparation"
        );
        assert_eq!(
            *outage.gets.lock().unwrap(),
            creations_before,
            "dropping an accessor must not replace its Store"
        );
        if fail_metadata {
            outage.begin(target.revision);
        }
        metadata_release.send(()).unwrap();
        if fail_metadata {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let metadata = executor.get_worker_metadata(&worker_id).await?;
                    if outage.refused() > 0
                        && metadata.last_error_kind == Some(OplogErrorKind::Recovery)
                    {
                        break anyhow::Ok(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            let failed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert!(
                !failed
                    .iter()
                    .any(|entry| entry.oplog_index > invocation_start
                        && matches!(&entry.entry,
                PublicOplogEntry::Start(call) if call.function_name == CONFIG)),
                "metadata failure must not admit a config decision from the stale prefix"
            );
            assert!(!failed.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Invocation
            )));
            outage.end();
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "cancel_then_read_config",
                    params,
                ),
            )
            .await??
            .into_typed::<(String, bool)>()?;
            assert_eq!(
                result,
                ("ConfigValueError::PermissionDenied".to_string(), true)
            );
            let completed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert!(!completed.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Invocation
            )));
            assert_eq!(
                completed
                    .iter()
                    .filter(|entry| matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(call) if call.function_name == PROMISE
                    ))
                    .count(),
                1,
                "recovery reuses the incomplete promise Start"
            );
        } else {
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "cancel_then_read_config",
                    params,
                ),
            )
            .await??
            .into_typed::<(String, bool)>()?;
            assert_eq!(
                result,
                ("ConfigValueError::PermissionDenied".to_string(), true)
            );
            assert_eq!(
                *outage.gets.lock().unwrap(),
                creations_before,
                "the same Store must finish after helping"
            );
            executor.commit_oplog(&worker_id.agent_id).await?;
            let completed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            assert_eq!(
                completed
                    .iter()
                    .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::Start(call) if call.function_name == PROMISE))
                    .count(),
                1,
                "reconstruction reuses the incomplete promise Start"
            );
            assert!(completed.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::CompletionDelivered(call) if call.start_index == clock_start)));
            assert!(
                completed
                    .iter()
                    .any(|entry| entry.oplog_index > invocation_start
                        && matches!(&entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            );
        }
    }
    Ok(())
}

async fn target_get_regression(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: Option<WorkerExecutorError>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(1024 * 1024 * 1024);
            })),
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    *outage.revision.lock().unwrap() = Some(target.revision);
    let shared = failure.is_none();
    if let Some(error) = failure {
        *outage.get_failure.lock().unwrap() = Some((target.revision, error));
    } else {
        // The binary is small, but its initial memory is larger than the executor's budget.
        let wasm = wat::parse_str("(component (core module (memory 65536 65536 shared)))")?;
        let metadata =
            golem_common::model::component_metadata::ComponentMetadata::analyse_component(
                &wasm,
                Vec::new(),
                Default::default(),
                Default::default(),
                Default::default(),
            )?;
        assert!(metadata.has_shared_linear_memory());
        assert_eq!(
            metadata.initial_linear_memory_bytes(),
            4 * 1024 * 1024 * 1024
        );
        *outage.shared_metadata.lock().unwrap() =
            vec![(target.revision, metadata.memories().to_vec())];
    }
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    // Observe settlement before invoking again: a fresh invocation must not drive recovery.
    let expected_counts = if shared { (0, 0, 1) } else { (0, 1, 0) };
    let metadata = wait_for_update_counts(&executor, &worker_id, expected_counts).await?;
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(
        metadata.component_revision,
        if shared {
            component.revision
        } else {
            target.revision
        }
    );
    assert_eq!(
        outage.target_gets.load(std::sync::atomic::Ordering::SeqCst),
        if shared { 0 } else { 2 }
    );
    assert_eq!(outage.refused(), if shared { 0 } else { 1 });
    if shared {
        let details = metadata.updates.iter().find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.as_deref(),
            _ => None,
        });
        assert_eq!(
            details,
            Some(
                "UPDATE_TARGET_REFUSED: The target revision uses WebAssembly threads, which Golem does not support"
            )
        );
    }
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(value.into_typed::<u32>()?, 10);
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(value.into_typed::<u32>()?, 20);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(update_counts(&metadata), expected_counts);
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(
        last_unique_id,
        deps,
        agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(
        last_unique_id,
        deps,
        agent_update_v1,
        Some(WorkerExecutorError::Interrupted {
            kind: golem_service_base::error::worker_executor::InterruptKind::Restart,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    target_get_regression(last_unique_id, deps, agent_update_v1, None).await
}

#[test]
#[timeout("120s")]
async fn refused_shared_target_readmits_the_next_queued_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(1024 * 1024 * 1024);
            })),
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut http_server = TestHttpServer::start().await;
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    // An idle agent ignores an interrupt and restarts for an automatic update even with
    // `disable_wakeup`. Interrupt it while it runs, so both updates stay queued.
    let mut control = http_server.f1_control(903).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(903u64),
            )
            .await
    });
    control.await_reached().await;
    executor.interrupt(&worker_id).await?;
    control.resume();
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let shared = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let supported = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let mut memories = Vec::new();
    for (revision, memory) in [
        (shared.revision, "(memory 65536 65536 shared)"),
        (supported.revision, "(memory 65536 65536)"),
    ] {
        let wasm = wat::parse_str(format!("(component (core module {memory}))"))?;
        let metadata =
            golem_common::model::component_metadata::ComponentMetadata::analyse_component(
                &wasm,
                Vec::new(),
                Default::default(),
                Default::default(),
                Default::default(),
            )?;
        memories.push((revision, metadata.memories().to_vec()));
    }
    *outage.shared_metadata.lock().unwrap() = memories;
    executor
        .auto_update_worker(&worker_id, shared.revision, true)
        .await?;
    executor
        .auto_update_worker(&worker_id, supported.revision, true)
        .await?;
    assert_eq!(
        update_counts(&executor.get_worker_metadata(&worker_id).await?),
        (2, 0, 0)
    );
    let resume_executor = executor.clone();
    let resume_id = worker_id.clone();
    let resume = spawn(async move { resume_executor.resume(&resume_id, true).await });
    let metadata = wait_for_update_counts(&executor, &worker_id, (1, 0, 1)).await?;
    assert_eq!(metadata.component_revision, component.revision);
    // The supported target also requires 4 GiB. It cannot fit the 1 GiB budget, so its
    // component must never be loaded using the source's smaller reservation.
    tokio::time::sleep(Duration::from_millis(750)).await;
    let gets = outage.gets.lock().unwrap().clone();
    assert_eq!(gets.get(&shared.revision).copied().unwrap_or(0), 0);
    assert_eq!(gets.get(&supported.revision).copied().unwrap_or(0), 0);
    assert_eq!(
        update_counts(&executor.get_worker_metadata(&worker_id).await?),
        (1, 0, 1)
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    outage.begin(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let polled = (&executor, &worker_id, &outage);
    let during = tokio::time::timeout(
        Duration::from_secs(60),
        futures::StreamExt::into_future(futures::StreamExt::boxed(
            futures::TryStreamExt::try_skip_while(
                futures::StreamExt::then(
                    futures::stream::repeat(polled),
                    |(executor, worker_id, _)| async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        executor.get_worker_metadata(worker_id).await
                    },
                ),
                |metadata| {
                    futures::future::ready(Ok(!(polled.2.refused() > 0
                        && metadata.last_error.as_deref().is_some_and(|error| {
                            error.contains("component service is unavailable")
                        }))))
                },
            ),
        )),
    )
    .await?
    .0
    .expect("the metadata polls do not end")?;
    outage.end();
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(during.component_revision, component.revision);
    assert_eq!(update_counts(&during), (1, 0, 0));
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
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

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    outage.lose_metadata_after_get(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = wait_for_update_counts(&executor, &worker_id, (0, 0, 1)).await?;
    let details = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();

    assert!(details.starts_with("UPDATE_TARGET_NOT_FOUND"), "{details}");
    assert!(outage.refused() > 0);
    assert_eq!(metadata.component_revision, component.revision);

    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(accumulated.into_typed::<u32>()?, 20);
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(accumulated.into_typed::<u32>()?, 30);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(update_counts(&metadata), (0, 0, 1));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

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

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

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

    outage.make_metadata_unavailable_after_get(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            if outage.refused() > 0 && metadata.last_error_kind == Some(OplogErrorKind::Recovery) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let during = executor.get_worker_metadata(&worker_id).await?;
    outage.end();

    control.resume();
    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    control2.resume();
    let result = fiber.await??;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let error_count = |kind: OplogErrorKind| {
        oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Error(params) if params.kind == kind)
            })
            .count()
    };
    let invocation_errors = error_count(OplogErrorKind::Invocation);
    let recovery_errors = error_count(OplogErrorKind::Recovery);

    drop(executor);
    http_server.abort();

    assert_eq!(during.last_error_kind, Some(OplogErrorKind::Recovery));
    assert!(recovery_errors > 0);
    assert_eq!(during.component_revision, component.revision);
    assert_eq!(update_counts(&during), (1, 0, 0));
    assert_eq!(invocation_errors, 0);
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}
