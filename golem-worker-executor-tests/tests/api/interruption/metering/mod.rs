use super::*;
use golem_test_framework::dsl::GATE_TIMEOUT;
use golem_worker_executor::workerctx::WorkerCtx;

mod compute;
mod configuration;
mod monitor;
mod reconstruction;
mod storage;

test_r::tag_suite!(compute, group5);
test_r::tag_suite!(monitor, group5);
test_r::tag_suite!(reconstruction, group5);
test_r::tag_suite!(storage, group5);

/// Spins until `worker` has an eviction class, that is, it released its permit, for at most
/// `GATE_TIMEOUT`.
async fn wait_evictable<Ctx: WorkerCtx>(worker: &Worker<Ctx>, what: &str) -> anyhow::Result<()> {
    spin_until(GATE_TIMEOUT, what, move || async move {
        Ok(if worker.eviction_class().await.is_some() {
            Ok(())
        } else {
            Err("no eviction class yet".to_string())
        })
    })
    .await
}
