use super::*;
use anyhow::ensure;
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_test_framework::dsl::{GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::{Count, OplogRules, OplogView};
use golem_worker_executor_test_utils::{BlobStoreExistsGate, FailingBlobStoreService};
use test_r::test;

use crate::api::interruption::support::{
    QuotaHarness, QuotaSetup, QuotaTarget, Resource, ensure_ephemeral_stop_error,
};

macro_rules! case {
    ($name:ident, $mode:ident) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] component: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_stop(last_unique_id, deps, component, AgentMode::$mode).await
        }
    };
}
case!(durable_blob_provider_memory_quota, Durable);
case!(ephemeral_blob_provider_memory_quota, Ephemeral);

/// How long the stop may take to unload the worker while the blob provider is withheld.
const PHYSICAL_RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

const METHOD: &str = "container_exists";

async fn pending_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let blob = Arc::new(BlobStoreExistsGate::default());
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .overrides(TestExecutorOverrides {
            wrap_blob_store_service: Some(Arc::new({
                let blob = blob.clone();
                move |inner| {
                    Arc::new(FailingBlobStoreService::with_exists_gate(
                        inner,
                        blob.clone(),
                    ))
                }
            })),
            ..Default::default()
        })
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(fixture).await?;
    let seed = quota
        .idle_seed(
            &component,
            agent_key!("BlobStore", "storage-observation-seed"),
        )
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if !durable {
        agent_key!("EphemeralStorageObservation", "pending-storage")
    } else {
        agent_key!("BlobStore", "pending-storage")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let input = data_value!("withheld-container");
    let mut invocation = tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        let input = input.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, input)
                .await
        }
    });
    let QuotaHarness {
        executor,
        limits,
        context,
        policy,
        ..
    } = &quota;
    let QuotaTarget { worker, owned, .. } = &target;
    let result = async {
        within(
            GATE_TIMEOUT,
            "blob provider first Poll::Pending",
            blob.pending.notified(),
        )
        .await?;
        let before = executor.committed_oplog(owned).await?;
        let matches_boundary = |name: &str| name.ends_with("::container_exists");
        let starts: Vec<_> = before
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) if matches_boundary(&start.function_name) => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect();
        ensure!(starts.len() == 1, "expected one open boundary: {before:#?}");
        let start = starts[0];
        ensure!(before.call(start).terminal_count() == 0);
        ensure!(!invocation.is_finished());
        limits.initialize_account(context.account_id).await?;
        let mut raw = worker.raw_interrupt_for_test();
        let refresh = quota.exhaust().await?;
        let signal = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        spin_until(
            PHYSICAL_RELEASE_TIMEOUT,
            "physical release while blob provider remains withheld",
            move || async move {
                Ok(if worker.is_loaded().await {
                    Err("still loaded".to_string())
                } else {
                    Ok(())
                })
            },
        )
        .await?;
        worker.join_accepted_stops_for_test().await?;
        worker.retained_cleanup_for_test().await?;
        refresh.await?;
        ensure!(
            blob.dropped.load(Ordering::SeqCst) == 1 && blob.attempts.load(Ordering::SeqCst) == 1
        );
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(stopped.call(start).terminal_count() == 0);
        OplogRules::of(&stopped)
            .count("Cancelled", Count::exactly(0), |entry| {
                matches!(entry, PublicOplogEntry::Cancelled(_))
            })
            .ensure()?;
        let history = target.raw_history().await?;
        let errors = history.errors();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(!invocation.is_finished());
            blob.release.add_permits(1);
            quota.grant_and_resume(policy.clone(), owned).await?;
            let output = within(GATE_TIMEOUT, "same-key continuation", &mut invocation).await???;
            ensure!(!output.into_typed::<bool>()?);
            let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
            ensure!(recovered.call(start).terminal_count() == 1);
            let recovered_starts: Vec<_> = recovered
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(call) if matches_boundary(&call.function_name) => {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .collect();
            ensure!(recovered_starts.first() == Some(&start));
            ensure!(recovered_starts.len() == 1);
            let cached = executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, input.clone())
                .await?;
            ensure!(!cached.into_typed::<bool>()?);
            ensure!(blob.attempts.load(Ordering::SeqCst) == 2);
        } else {
            ensure_ephemeral_stop_error(Resource::Memory, &errors)?;
            ensure!(
                within(
                    GATE_TIMEOUT,
                    "ephemeral invocation failure",
                    &mut invocation
                )
                .await??
                .is_err()
            );
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    blob.release.add_permits(10);
    if result.is_err() && !invocation.is_finished() {
        invocation.abort();
        let _ = (&mut invocation).await;
    }
    drop((target, seed));
    drop(quota);
    result
}
