use super::*;
use crate::api::interruption::support::raw_history;
use golem_test_framework::dsl::{spin_until, within};
use golem_worker_executor::services::oplog::CommitLevel;
use golem_worker_executor::services::resource_limits::ResourceUsageFlusher;
use golem_worker_executor::workerctx::default::Context;
use golem_worker_executor_test_utils::TestWorkerExecutor;
use test_r::test;
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scenario {
    Quota { completion_first: bool },
    CheckpointOnly,
    RefundBeforeCaller,
}

#[test]
#[timeout("2m")]
async fn actual_grow_memory_predecessors_allow_unfinished_rpc(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_rpc_scenario(
        last_unique_id,
        deps,
        fixture,
        Resource::Compute,
        AgentMode::Durable,
        Scenario::CheckpointOnly,
    )
    .await
}

#[test]
#[timeout("2m")]
async fn prepaid_target_refund_restores_caller_capacity_then_rpc_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_rpc_scenario(
        last_unique_id,
        deps,
        fixture,
        Resource::Compute,
        AgentMode::Durable,
        Scenario::RefundBeforeCaller,
    )
    .await
}

pub(super) fn observe_usage(
    worker: &Arc<Worker<Context>>,
) -> (Arc<dyn ResourceUsageFlusher>, mpsc::UnboundedReceiver<u64>) {
    let (send, receive) = mpsc::unbounded_channel();
    let source: Arc<dyn ResourceUsageFlusher> = Arc::new(ObservedUsageFlusher {
        owner: Arc::downgrade(worker),
        send,
    });
    worker
        .owner_runtime_resources()
        .register_resource_usage_flusher(Arc::downgrade(&source));
    (source, receive)
}

pub(super) async fn usage_flushes(
    flushes: &mut mpsc::UnboundedReceiver<u64>,
    policy_revision: u64,
    count: usize,
) -> anyhow::Result<()> {
    within(STEP_TIMEOUT, "owner usage flushes", async {
        let mut seen = 0;
        while seen < count {
            let current = flushes.recv().await.context("owner usage flusher closed")?;
            if current == policy_revision {
                seen += 1;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(())
}

pub(super) async fn entry_count(
    worker: &Arc<Worker<Context>>,
    intercepted: &OplogEntry,
    expected: usize,
) -> anyhow::Result<()> {
    // Raw oplog timestamps have millisecond precision on persistence.
    let persisted = intercepted.clone().rounded();
    let persisted = &persisted;
    spin_until(
        STOP_BOUND,
        "intercepted GrowMemory append count",
        move || async move {
            worker
                .commit_oplog_and_update_state(CommitLevel::Always)
                .await?;
            let entries = raw_history(worker).await?.entries;
            let count = entries
                .values()
                .cloned()
                .map(OplogEntry::rounded)
                .filter(|entry| entry == persisted)
                .count();
            ensure!(
                count <= expected,
                "intercepted GrowMemory append count {count}, expected {expected}: {intercepted:?}"
            );
            Ok(if count == expected {
                Ok(())
            } else {
                Err(format!("{count} appends"))
            })
        },
    )
    .await
}

pub(super) async fn physical_cleanup(worker: &Arc<Worker<Context>>) -> anyhow::Result<()> {
    within(
        STOP_BOUND,
        "RPC Store cleanup exceeded the existing stop bound",
        async {
            while worker.is_loaded().await {
                tokio::task::yield_now().await;
            }
            worker.join_accepted_stops_for_test().await?;
            worker.retained_cleanup_for_test().await?;
            Ok::<_, anyhow::Error>(())
        },
    )
    .await??;
    Ok(())
}

pub(super) async fn compute_suspension(worker: &Arc<Worker<Context>>) -> anyhow::Result<()> {
    let entries = raw_history(worker.as_ref()).await?.entries;
    let mut suspends = 0;
    for entry in entries.values() {
        match entry {
            OplogEntry::Suspend { .. } => suspends += 1,
            OplogEntry::Error { .. }
            | OplogEntry::Interrupted { .. }
            | OplogEntry::Exited { .. } => bail!("wrong target compute terminal: {entry:?}"),
            _ => {}
        }
    }
    ensure!(
        suspends == 1,
        "expected one target compute Suspend, got {suspends}"
    );
    Ok(())
}

pub(super) async fn cleanup(
    executor: &TestWorkerExecutor,
    workers: [&Arc<Worker<Context>>; 2],
    ids: [&AgentId; 2],
) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for (worker, id) in workers.into_iter().zip(ids) {
        let interrupt = tokio::time::timeout(
            CLEANUP_TIMEOUT,
            executor.interrupt(&OwnedAgentId::new(
                executor.context.default_environment_id,
                id,
            )),
        )
        .await;
        if !matches!(interrupt, Ok(Ok(()))) {
            errors.push(format!("{id} cleanup interrupt: {interrupt:?}"));
        }
        // Public Interrupt leaves already-idle agents loaded. Use their real idle eviction.
        worker.stop_if_idle().await;
        if let Err(error) = physical_cleanup(worker).await {
            errors.push(format!("{id} physical cleanup: {error:#}"));
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join("; "));
    Ok(())
}
