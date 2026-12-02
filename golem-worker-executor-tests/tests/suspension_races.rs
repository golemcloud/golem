// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use crate::Tracing;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::shardmanager::ShardEpochEntry;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AssignShardsRequest, RevokeShardsRequest, assign_shards_response, revoke_shards_response,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ResumeWorkerRequest, resume_worker_response,
};
use golem_common::model::oplog::AgentError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::within;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, poll_until};
use golem_test_framework::oplog::{Count, OplogRules};
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor_test_utils::scheduler_storage_decorator::{
    InnerSchedulerStorage, SchedulerStorageDecorator,
};

use golem_common::agent_key;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{IdempotencyKey, PromiseId, ScheduleId, ScheduledAction, ShardId};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::serialization::deserialize;
use golem_common::{data_value, model::AgentStatus};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::storage::scheduler::SchedulerStorageError;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::fmt::{Debug, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

async fn run_retirement_during_insert(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    shard_lost: bool,
) -> anyhow::Result<()> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let armed = Arc::new(AtomicBool::new(false));
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_scheduler_storage: Some(
                Arc::new(InsertGate {
                    position: InsertGatePosition::Before,
                    armed: armed.clone(),
                    entered: entered.clone(),
                    release: release.clone(),
                })
                .wrap_scheduler_storage(),
            ),
            ..Default::default()
        },
    )
    .await?;
    let mut client = executor.client.clone();
    let incarnation = "5eed0000-0000-4000-8000-000000000001";
    if shard_lost {
        let response = client
            .assign_shards(AssignShardsRequest {
                executor_count: 1,
                number_of_shards: 1,
                shard_epochs: vec![ShardEpochEntry {
                    shard_id: Some(golem_api_grpc::proto::golem::shardmanager::ShardId {
                        value: 0,
                    }),
                    epoch: 1,
                }],
                revision: 1,
                incarnation_id: incarnation.into(),
            })
            .await?
            .into_inner();
        assert!(matches!(
            response.result,
            Some(assign_shards_response::Result::Success(_))
        ));
    }
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!(
        "Clock",
        if shard_lost {
            "retire-during-insert"
        } else {
            "interrupt-during-insert"
        }
    );
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "healthcheck", data_value!())
        .await?;
    let owned = worker_id.clone();
    let old = executor.active_agent(&owned).await.unwrap();
    let boundary = OplogIndex::from_u64(executor.oplog_max_index(&worker_id).await?.as_u64() + 1);
    let key = IdempotencyKey::fresh();
    armed.store(true, Ordering::Release);
    executor
        .invoke_agent_with_key(&component, &agent_id, &key, "sleep_p3", data_value!(12u64))
        .await?;
    within(
        Duration::from_secs(10),
        "the entered signal",
        entered.notified(),
    )
    .await?;
    assert!(executor.worker_is_loaded(&owned).await);
    // Completion of the service request proves retirement reached the owner while the
    // automatic decision is still blocked; elapsed time is not evidence of arrival.
    if shard_lost {
        let response = within(
            Duration::from_secs(10),
            "the shard revoke",
            client.revoke_shards(RevokeShardsRequest {
                shard_ids: vec![golem_api_grpc::proto::golem::shardmanager::ShardId { value: 0 }],
                revision: 1,
                incarnation_id: incarnation.into(),
                executor_count: 1,
            }),
        )
        .await??
        .into_inner();
        assert!(matches!(
            response.result,
            Some(revoke_shards_response::Result::Success(_))
        ));
    } else {
        within(
            Duration::from_secs(10),
            "the interrupt",
            executor.interrupt(&worker_id),
        )
        .await??;
        assert_eq!(
            executor.get_worker_metadata(&worker_id).await?.status,
            AgentStatus::Interrupted
        );
    }
    assert!(!old.primary().is_loaded().await);
    if !shard_lost {
        let retired_entries = executor.get_oplog(&worker_id, boundary).await?;
        assert!(!retired_entries.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::Suspend(_) | PublicOplogEntry::AgentInvocationFinished(_)
        )));
    }
    release.notify_one();
    if shard_lost {
        let response = client
            .assign_shards(AssignShardsRequest {
                executor_count: 1,
                number_of_shards: 1,
                shard_epochs: vec![ShardEpochEntry {
                    shard_id: Some(golem_api_grpc::proto::golem::shardmanager::ShardId {
                        value: 0,
                    }),
                    epoch: 2,
                }],
                revision: 2,
                incarnation_id: incarnation.into(),
            })
            .await?
            .into_inner();
        assert!(matches!(
            response.result,
            Some(assign_shards_response::Result::Success(_))
        ));
    } else {
        executor.resume(&worker_id, false).await?;
    }
    assert!(
        within(
            Duration::from_secs(20),
            "the invocation",
            executor.invoke_and_await_agent_with_key(
                &component,
                &agent_id,
                &key,
                "sleep_p3",
                data_value!(12u64),
            )
        )
        .await??
        .into_typed::<bool>()?
    );
    assert!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "healthcheck", data_value!())
            .await?
            .into_typed::<bool>()?
    );
    let replacement = executor.active_agent(&owned).await.unwrap();
    assert!(!Arc::ptr_eq(&old, &replacement));
    let entries = executor.get_oplog(&worker_id, boundary).await?;
    assert_eq!(entries.iter().filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationFinished(params)
            if params.method_name.as_deref().is_some_and(|name| name.replace('-', "_") == "sleep_p3")
    )).count(), 1);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_)))
            .count(),
        usize::from(!shard_lost)
    );
    Ok(())
}

#[test]
#[timeout("60s")]
async fn explicit_interrupt_during_automatic_schedule_persistence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_retirement_during_insert(last_unique_id, deps, host_api_tests, false).await
}

#[test]
#[timeout("60s")]
async fn shard_retirement_during_automatic_schedule_persistence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_retirement_during_insert(last_unique_id, deps, host_api_tests, true).await
}

#[test]
#[timeout("45s")]
async fn invocation_deadline_unwinds_parked_p3_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_grace = Duration::from_secs(300);
                config.limits.max_invocation_duration = Some(Duration::from_secs(5));
                config.oplog.max_operations_before_commit = 1;
                config.retry.max_attempts = 1;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clock", "deadline-parked-p3");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "healthcheck", data_value!())
        .await?;
    let boundary = OplogIndex::from_u64(executor.oplog_max_index(&worker_id).await?.as_u64() + 1);
    let invocation =
        executor.invoke_and_await_agent(&component, &agent_id, "sleep_p3", data_value!(60u64));
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("invocation ended before durable wait was observed: {result:?}"),
        parked = poll_until(
            Duration::from_secs(4),
            Duration::from_millis(10),
            "the durable wait in the oplog",
            || async {
                let parked = executor.get_oplog(&worker_id, boundary).await?.iter().any(|entry| matches!(
                    &entry.entry, PublicOplogEntry::Start(start) if start.function_name.contains("wait")
                ));
                Ok(if parked { Ok(()) } else { Err("no wait started".to_string()) })
            },
        ) => { parked?; }
    }
    assert!(executor.worker_is_loaded(&worker_id.clone()).await);
    let error = within(Duration::from_secs(10), "the invocation", invocation)
        .await?
        .expect_err("deadline must fail the invocation");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(details),
            ..
        } if details.contains("maximum invocation duration")
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Failed, Duration::from_secs(10))
        .await?;
    let entries = executor.get_oplog(&worker_id, boundary).await?;
    let waits: Vec<_> = entries
        .iter()
        .filter(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::Start(start) if start.function_name.contains("wait")
            )
        })
        .collect();
    assert_eq!(waits.len(), 1);
    assert!(!entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end) if end.start_index == waits[0].oplog_index
    )));
    assert!(!entries.iter().any(|entry| matches!(
        entry.entry,
        PublicOplogEntry::AgentInvocationFinished(_)
            | PublicOplogEntry::Suspend(_)
            | PublicOplogEntry::Interrupted(_)
    )));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

fn promise_id_from_value(value: &SchemaValue) -> PromiseId {
    PromiseId::from_value(value).expect("expected a promise ID returned by the guest")
}

async fn assert_single_await_promise_completion(
    executor: &golem_worker_executor_test_utils::TestWorkerExecutor,
    worker_id: &golem_common::model::OwnedAgentId,
) -> anyhow::Result<()> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let started = oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(params)
                    if matches!(
                        &params.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name.replace('-', "_") == "await_promise"
                    )
            )
        })
        .count();
    let finished = oplog
        .iter()
        .filter(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationFinished(params)
                if params.method_name.as_deref().is_some_and(|name| name.replace('-', "_") == "await_promise")
        ))
        .count();
    assert_eq!((started, finished), (1, 1));
    Ok(())
}

#[derive(Clone, Copy)]
enum InsertGatePosition {
    Before,
    After,
    AfterResume,
}

struct InsertGate {
    position: InsertGatePosition,
    armed: Arc<AtomicBool>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl Debug for InsertGate {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InsertGate").finish_non_exhaustive()
    }
}

#[async_trait]
impl SchedulerStorageDecorator for InsertGate {
    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        id: ScheduleId,
        due: jiff::Timestamp,
        shard: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        let is_timer = matches!(
            deserialize::<ScheduledAction>(action).unwrap(),
            ScheduledAction::CompletePromise { .. }
        );
        let gate = is_timer && self.armed.swap(false, Ordering::AcqRel);
        if gate && matches!(self.position, InsertGatePosition::Before) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let result = inner.insert(id, due, shard, action).await;
        if gate && !matches!(self.position, InsertGatePosition::Before) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        result
    }
}

async fn run_insert_race(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    position: InsertGatePosition,
) -> anyhow::Result<()> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let armed = Arc::new(AtomicBool::new(false));
    let overrides = TestExecutorOverrides {
        wrap_scheduler_storage: Some(
            Arc::new(InsertGate {
                position,
                armed: armed.clone(),
                entered: entered.clone(),
                release: release.clone(),
            })
            .wrap_scheduler_storage(),
        ),
        ..Default::default()
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!(
        "Clock",
        match position {
            InsertGatePosition::Before => "ready-during-persistence",
            InsertGatePosition::After => "ready-after-persistence",
            InsertGatePosition::AfterResume => "resume-before-suspend-handoff",
        }
    );
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "healthcheck", data_value!())
        .await?;
    let boundary = executor.oplog_max_index(&worker_id).await?;

    armed.store(true, Ordering::Release);
    let invocation =
        executor.invoke_and_await_agent(&component, &agent_id, "sleep_p3", data_value!(12u64));
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("timer completed before its schedule was gated: {result:?}"),
        entered = within(Duration::from_secs(10), "the gated schedule insert", entered.notified()) => { entered?; }
    }
    if matches!(position, InsertGatePosition::AfterResume) {
        let loads = executor.instance_load_count(&worker_id.agent_id);
        let response = executor
            .client
            .clone()
            .resume_worker(ResumeWorkerRequest {
                agent_id: Some(worker_id.agent_id.into()),
                environment_id: Some(context.default_environment_id.into()),
                force: Some(true),
                auth_ctx: Some(executor.auth_ctx().into()),
                caller: Some(callers::anonymous().into()),
                expected_fingerprint: None,
            })
            .await?
            .into_inner();
        assert!(matches!(
            response.result,
            Some(resume_worker_response::Result::Success(_))
        ));
        // Reconstruction before the original timer deadline proves the earlier activation
        // survived the subsequent Suspend and unload handoff.
        armed.store(true, Ordering::Release);
        release.notify_one();
        tokio::select! {
            result = &mut invocation => panic!("long timer completed before reconstruction: {result:?}"),
            reloaded = poll_until(
                Duration::from_secs(5),
                Duration::from_millis(25),
                "the reconstruction of the worker",
                || async {
                    let current = executor.instance_load_count(&worker_id.agent_id);
                    Ok(if current > loads { Ok(()) } else { Err(format!("{current} loads")) })
                },
            ) => { reloaded?; }
        }
        assert!(executor.instance_load_count(&worker_id.agent_id) > loads);
    }
    // The real timer must complete even while its suspension policy is blocked in persistence.
    let result = within(Duration::from_secs(15), "the invocation", &mut invocation).await??;
    release.notify_one();

    assert!(result.into_typed::<bool>()?);
    assert!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "healthcheck", data_value!())
            .await?
            .into_typed::<bool>()?
    );
    let entries = executor.get_oplog(&worker_id, boundary).await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
            .count(),
        usize::from(matches!(position, InsertGatePosition::AfterResume)),
        "only the attempt preceding reconstruction may suspend"
    );
    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed
    );
    Ok(())
}

#[test]
#[timeout("45s")]
async fn timer_ready_while_scheduler_insert_is_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_insert_race(
        last_unique_id,
        deps,
        host_api_tests,
        InsertGatePosition::Before,
    )
    .await
}

#[test]
#[timeout("45s")]
async fn timer_ready_before_persisted_schedule_returns(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_insert_race(
        last_unique_id,
        deps,
        host_api_tests,
        InsertGatePosition::After,
    )
    .await
}

#[test]
#[timeout("45s")]
async fn resume_during_persistence_survives_suspend_handoff(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_insert_race(
        last_unique_id,
        deps,
        host_api_tests,
        InsertGatePosition::AfterResume,
    )
    .await
}

/// Local durable calls commit nothing themselves, so only the commit threshold commits them. The
/// status follows those commits: while the invocation still waits for its promise, its oplog index
/// covers the calls made before the wait.
#[test]
#[timeout("60s")]
async fn status_follows_threshold_commits_while_the_invocation_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const CALLS: u64 = 500;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_grace = Duration::from_secs(300);
                config.oplog.max_operations_before_commit = 16;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "status-follows-threshold-commits");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let promise_id = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .expect("create_promise must return an id");
    let before = executor
        .get_worker_metadata(&worker_id)
        .await?
        .last_oplog_index;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "local_calls_then_await_promise",
            crate::raw_params(vec![SchemaValue::U64(CALLS), promise_id.clone()]),
        )
        .await?;

    // Each call appends at least one entry. Without a fold on the threshold commits the index
    // stays at the start of the invocation until the promise completes.
    let covered = poll_until(
        SETTLE_TIMEOUT,
        Duration::from_millis(50),
        "the status to follow the threshold commits",
        || async {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            Ok(
                if metadata.last_oplog_index.as_u64() >= before.as_u64() + CALLS {
                    Ok(metadata)
                } else {
                    Err(format!("last oplog index {}", metadata.last_oplog_index))
                },
            )
        },
    )
    .await?;
    assert_eq!(covered.status, AgentStatus::Running);
    let oplog = executor.get_oplog(&worker_id, before.next()).await?;
    OplogRules::of(&oplog).finished(Count::exactly(0)).check();

    executor
        .complete_promise(
            &context.default_environment_id,
            &promise_id_from_value(&promise_id),
            vec![5],
        )
        .await?;
    let params = crate::raw_params(vec![SchemaValue::U64(CALLS), promise_id]);
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                params,
            )
            .await?
            .into_typed::<Vec<u8>>()?,
        vec![5]
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("30s")]
async fn promise_completed_before_wait_returns_without_suspending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "promise-completed-before-wait");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let promise_id = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .expect("create_promise must return an id");
    let boundary = executor.oplog_max_index(&worker_id).await?;
    executor
        .complete_promise(
            &context.default_environment_id,
            &promise_id_from_value(&promise_id),
            vec![3, 1, 4],
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let params = crate::raw_params(vec![promise_id]);
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "await_promise",
            params.clone(),
        )
        .await?;
    assert_eq!(result.into_typed::<Vec<u8>>()?, vec![3, 1, 4]);
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &agent_id, &key, "await_promise", params)
            .await?
            .into_typed::<Vec<u8>>()?,
        vec![3, 1, 4]
    );
    assert!(
        executor
            .get_oplog(&worker_id, boundary)
            .await?
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Suspend(_)))
    );
    assert!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .is_some()
    );
    assert_single_await_promise_completion(&executor, &worker_id).await
}

#[test]
#[timeout("45s")]
async fn promise_completion_during_suspend_handoff_is_not_lost(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.agent_status_flush.interval = Duration::from_secs(3600);
            })),
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |inner| Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "promise-completion-during-handoff");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let promise_id = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .expect("create_promise must return an id");
    let params = crate::raw_params(vec![promise_id.clone()]);
    let key = IdempotencyKey::fresh();
    let mut gate = faults.pause_next("update_status");
    executor
        .invoke_agent_with_key(&component, &agent_id, &key, "await_promise", params.clone())
        .await?;
    within(
        Duration::from_secs(10),
        "the agent to suspend at the gate",
        async {
            loop {
                gate.entered().await;
                if executor.get_worker_metadata(&worker_id).await?.status == AgentStatus::Suspended
                {
                    break;
                }
                let next = faults.pause_next("update_status");
                gate.release();
                gate = next;
            }
            Ok::<(), anyhow::Error>(())
        },
    )
    .await??;
    let owned = worker_id.clone();
    // The suspended status is committed, but its forced cache flush holds the runtime
    // before unload. Completion must activate this stopping generation, not a cold one.
    assert!(executor.worker_is_loaded(&owned).await);
    let loads = executor.instance_load_count(&worker_id.agent_id);
    let completion = within(
        Duration::from_secs(5),
        "the promise completion",
        executor.complete_promise(
            &context.default_environment_id,
            &promise_id_from_value(&promise_id),
            vec![2, 7, 1, 8],
        ),
    )
    .await;
    gate.release();
    completion??;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    assert!(executor.instance_load_count(&worker_id.agent_id) > loads);
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &agent_id, &key, "await_promise", params)
            .await?
            .into_typed::<Vec<u8>>()?,
        vec![2, 7, 1, 8]
    );
    assert_single_await_promise_completion(&executor, &worker_id).await?;
    assert!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .is_some()
    );
    Ok(())
}

#[test]
#[timeout("45s")]
async fn promise_completion_after_unload_resumes_with_exact_data(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "promise-completion-after-unload");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let promise_id = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .expect("create_promise must return an id");
    let params = crate::raw_params(vec![promise_id.clone()]);
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent_id, &key, "await_promise", params.clone())
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;
    let owned = worker_id.clone();
    poll_until(
        Duration::from_secs(10),
        Duration::from_millis(25),
        "the agent to unload",
        || async {
            Ok(if executor.worker_is_loaded(&owned).await {
                Err("not yet".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    executor
        .complete_promise(
            &context.default_environment_id,
            &promise_id_from_value(&promise_id),
            vec![9, 2, 6, 5],
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "await_promise",
            params.clone(),
        )
        .await?;
    assert_eq!(result.into_typed::<Vec<u8>>()?, vec![9, 2, 6, 5]);
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &agent_id, &key, "await_promise", params)
            .await?
            .into_typed::<Vec<u8>>()?,
        vec![9, 2, 6, 5]
    );
    assert!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .is_some()
    );
    assert_single_await_promise_completion(&executor, &worker_id).await
}
