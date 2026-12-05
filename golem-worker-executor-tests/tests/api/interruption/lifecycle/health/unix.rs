use super::*;
use anyhow::Context as _;
use futures::FutureExt;
use golem_common::model::oplog::OplogEntry;
use golem_test_framework::dsl::SETTLE_TIMEOUT;
use golem_worker_executor::model::ExecutionStatus;
use golem_worker_executor::services::HasActiveAgents;
use golem_worker_executor::services::golem_config::FilesystemStorageMode;
use golem_worker_executor::worker::{CreateIntent, NewOwner};
use pretty_assertions::assert_eq;
use std::os::unix::fs::PermissionsExt;
use test_r::{test, timeout};

/// The wait-suspend grace that keeps the invocation in its promise wait for the whole test.
const NO_WAIT_SUSPEND: Duration = Duration::from_secs(3600);

struct RestorePermissions(std::path::PathBuf, std::fs::Permissions);

impl Drop for RestorePermissions {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, self.1.clone());
    }
}

#[test]
#[timeout("3m")]
async fn native_failed_cleanup_releases_execution_refuses_startup_and_repairs_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_failed_cleanup(last_unique_id, deps, agent_counters, false).await
}

#[test]
#[timeout("3m")]
async fn native_failed_cleanup_releases_execution_refuses_startup_and_repairs_later(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    native_failed_cleanup(last_unique_id, deps, agent_counters, true).await
}

async fn native_failed_cleanup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    later: bool,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let storage_root = root.path().to_path_buf();
    let context = TestContext::new(last_unique_id);
    let shutdown = CancellationToken::new();
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: false,
    };
    let registry = MutableResourceLimitsRegistry::new(available_quota_policy());
    let mut account_limits = registry.current_limits();
    account_limits.max_concurrent_agents_per_executor = 1;
    let registry = Arc::new(MutableResourceLimitsRegistry {
        limits: std::sync::Mutex::new(account_limits),
        ..registry
    });
    let limits = ResourceLimitsGrpc::new(
        registry,
        UNBOUNDED_BATCH_INTERVAL,
        Duration::ZERO,
        metering,
        shutdown.clone(),
    );
    let configure_root = storage_root.clone();
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| {
            config.resource_usage_metering = metering;
            // The stop must find the invocation in its promise wait, not suspended by it.
            config.suspend.wait_suspend_grace = NO_WAIT_SUSPEND;
            config.filesystem_storage.mode = FilesystemStorageMode::Directory {
                root: configure_root.clone().into_boxed_path(),
            };
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let seed_id = executor
        .start_agent(&component.id, agent_key!("Counter", "native-cleanup-seed"))
        .await?;
    let seed = executor
        .production_active_agent(&seed_id)
        .await
        .unwrap()
        .primary();
    wait_for_invocation_pair(&executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
    let entry = limits.initialize_account(context.account_id).await?;
    assert_eq!(entry.max_concurrent_agents_per_executor(), 1);
    let account = seed
        .active_agents()
        .register_account_concurrency(context.account_id, entry)
        .await;
    // A real account lease proves the seed has released capacity before the target starts.
    let seed_permit = within(
        GATE_TIMEOUT,
        "the seed's account permit",
        account.acquire(seed_id.agent_id),
    )
    .await?;
    drop(seed_permit);
    // The constructor of the first round and the later invocation of the second wait for a
    // promise, so the stop finds the target's invocation running.
    let name = if later {
        agent_key!("Counter", "native-cleanup-later")
    } else {
        agent_key!(
            "ConstructorProbe",
            "native-cleanup-constructor",
            false,
            true
        )
    };
    let id = crate::agent::keyed_agent_id(component.environment_id, &name).agent_id;
    let owned = OwnedAgentId::new(context.default_environment_id, &id);
    let worker = Worker::get_or_create_suspended_with_freshness(
        seed.all(),
        &owned,
        None,
        vec![],
        None,
        None,
        &InvocationContextStack::fresh(),
        callers::anonymous(),
        InvocationFreshnessDisposition::MayExist,
        CreateIntent::Create {
            owner: NewOwner::keyed(component.id, name.clone()),
            idempotency_key: None,
            exclusive: false,
        },
    )
    .await?;
    if later {
        Worker::start_if_needed(worker.clone()).await?;
        wait_for_invocation_pair(&executor, &id, OplogIndex::INITIAL).await?;
        let worker = &worker;
        spin_until(
            GATE_TIMEOUT,
            "the target's eviction class",
            move || async move {
                Ok(match worker.eviction_class().await {
                    Some(_) => Ok(()),
                    None => Err("no eviction class".to_string()),
                })
            },
        )
        .await?;
    }
    if later {
        executor
            .invoke_agent(&component, &name, "increment_after_promise", data_value!())
            .await?;
    } else {
        Worker::start_if_needed(worker.clone()).await?;
    }
    wait_for_promise_wait(&executor, &id).await?;
    let directory = storage_root
        .join(context.default_environment_id.to_string())
        .join(format!("{:08x}", id.type_tag()))
        .join(golem_service_base::storage::blob::agent_path_segment(&id));
    assert!(directory.is_dir());
    let contender_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", format!("native-cleanup-contender-{later}")),
    )
    .agent_id;
    assert_ne!(contender_id, id);
    let mut contender = Box::pin(account.acquire(contender_id));
    assert!(
        (&mut contender).now_or_never().is_none(),
        "the real FIFO contender must wait while the running target holds its only account permit"
    );
    let parent = directory.parent().unwrap().to_path_buf();
    let permissions = RestorePermissions(parent.clone(), std::fs::metadata(&parent)?.permissions());
    // Keep reads available. Only removing the runtime root from its parent must fail.
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o500))?;
    let denied = std::fs::create_dir(parent.join("dac-proof")).unwrap_err();
    assert_eq!(
        denied.kind(),
        std::io::ErrorKind::PermissionDenied,
        "this native witness requires ordinary DAC enforcement, not a privileged bypass"
    );
    assert!(
        matches!(
            &*worker
                .owner_runtime_resources()
                .execution_status()
                .read()
                .unwrap(),
            ExecutionStatus::Running { .. }
        ),
        "the target waits for its promise inside its running invocation"
    );
    let kind = InterruptKind::Suspend(Timestamp::now_utc());
    let mut receipt = worker
        .set_interrupting(kind)
        .await?
        .context("a stop of a running invocation has a receipt")?;
    within(
        GATE_TIMEOUT,
        "the accepted stop",
        worker.join_accepted_stops_for_test(),
    )
    .await??;
    assert_eq!(
        worker.selected_owner_failure_for_test().await,
        Some(ToolOwnerFailureMetadata::Lifecycle)
    );
    within(GATE_TIMEOUT, "the stop receipt", receipt.recv()).await??;
    let error = {
        let worker = &worker;
        spin_until(
            SETTLE_TIMEOUT,
            "the failed runtime deletion to refuse commands",
            move || async move {
                Ok(match worker.await_ready_to_process_commands().await {
                    Err(error) => Ok(error),
                    Ok(()) => Err("still ready to process commands".to_string()),
                })
            },
        )
        .await?
    };
    assert!(
        error.to_string().contains(&denied.to_string()),
        "actual runtime deletion must fail with the demonstrated DAC denial: {error}"
    );
    assert!(worker.retained_cleanup_for_test().await.is_err());
    assert!(directory.exists());
    let contender_permit = within(
        GATE_TIMEOUT,
        "the contender's account permit",
        contender.as_mut(),
    )
    .await?;
    assert!(
        directory.exists(),
        "execution capacity must return while the failed filesystem root still exists"
    );
    assert!(Worker::start_if_needed(worker.clone()).await.is_err());
    assert!(worker.await_ready_to_process_commands().await.is_err());
    assert_eq!(
        worker.await_ready_to_process_commands().await.unwrap_err(),
        error
    );
    // A management resume of the shell whose cleanup failed is refused, and records nothing.
    let before_resume = raw_history(&worker).await?.entries.len();
    assert!(executor.resume(&owned, false).await.is_err());
    let history = raw_history(&worker).await?;
    assert_eq!(history.entries.len(), before_resume);
    assert_eq!(history.suspends(), 1);
    assert!(!history.entries.values().any(|entry| matches!(
        entry,
        OplogEntry::Interrupted { .. } | OplogEntry::Error { .. }
    )));
    assert!(directory.exists());
    drop(permissions);
    within(
        SETTLE_TIMEOUT,
        "the repairing deletion",
        executor.delete_worker(&owned),
    )
    .await??;
    worker.retained_cleanup_for_test().await?;
    worker.join_accepted_stops_for_test().await?;
    assert!(!directory.exists());
    assert!(Worker::start_if_needed(worker.clone()).await.is_err());
    drop(contender_permit);
    shutdown.cancel();
    Ok(())
}
