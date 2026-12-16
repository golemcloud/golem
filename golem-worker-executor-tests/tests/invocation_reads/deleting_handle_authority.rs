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
use golem_worker_executor::worker::{WorkerDeletionHook, WorkerDeletionStage};
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::sync::Semaphore;

struct GateBeforeStage {
    target: OwnedAgentId,
    entered: Semaphore,
    release: Semaphore,
    gated: AtomicBool,
}

#[async_trait::async_trait]
impl WorkerDeletionHook for GateBeforeStage {
    async fn before_stage(
        &self,
        target: &OwnedAgentId,
        stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        if target == &self.target
            && stage == WorkerDeletionStage::CacheRemoved
            && !self.gated.swap(true, Ordering::AcqRel)
        {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
}

/// What the test observes while the deletion is held at `CacheRemoved`: whether the owner is
/// cached before and after the operations, and the operations of the unrelated caller without
/// and with management permission.
struct GatedObservations {
    cached_before: bool,
    cached_after: bool,
    denied: Vec<(Operation, response::Result)>,
    allowed: Vec<(Operation, response::Result)>,
}

#[test]
#[timeout("4m")]
async fn deleting_cached_handle_requires_authority_before_disclosing_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let management = Arc::new(AtomicBool::new(false));
    let executor = start_with_overrides(deps, &context, handle_management(&management)).await?;
    let ScheduledAgents {
        target,
        starter,
        other,
        ..
    } = scheduled_agents(
        &executor,
        &context,
        fixture,
        "deleting-handle-authority",
        "deleting-handle-starter",
        Some("deleting-handle-other"),
    )
    .await?;
    let other = other.expect("the other client is started");
    let key = schedule_from(&executor, &target, &starter, 23).await?;
    assert_eq!(
        handle_success(
            &handle_operation(
                &executor,
                &target,
                &starter.agent_id,
                key,
                Operation::Status
            )
            .await?
        ),
        Some(&success::Result::Status(
            InvocationLifecycleState::Scheduled as i32
        ))
    );
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        let result = handle_operation(&executor, &target, &other.agent_id, key, operation).await?;
        assert!(
            is_denied(&result),
            "the unrelated caller must be denied before deletion: {operation:?}: {result:?}"
        );
    }

    let gate = Arc::new(GateBeforeStage {
        target: target.clone(),
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
        gated: AtomicBool::new(false),
    });
    executor.set_worker_deletion_hook(gate.clone());
    let mut deleting = tokio::spawn({
        let executor = executor.clone();
        let target = target.clone();
        async move { executor.delete_worker(&target).await }
    });

    // Collect observations without assertions or early returns from the test: even a failed
    // request must release the gate and join deletion before it reports the failure.
    let observations: anyhow::Result<GatedObservations> = async {
        within(
            SETTLE_TIMEOUT,
            "the deletion to enter the CacheRemoved gate",
            gate.entered.acquire(),
        )
        .await??
        .forget();
        let cached_before = executor.worker_is_cached(&target).await;
        let mut denied = Vec::new();
        let mut allowed = Vec::new();
        for authorized in [false, true] {
            management.store(authorized, Ordering::SeqCst);
            for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
                let result = within(
                    GATE_TIMEOUT,
                    format!("{operation:?} during the gated deletion"),
                    handle_operation(&executor, &target, &other.agent_id, key, operation),
                )
                .await??;
                if authorized {
                    allowed.push((operation, result));
                } else {
                    denied.push((operation, result));
                }
            }
        }
        let cached_after = executor.worker_is_cached(&target).await;
        Ok(GatedObservations {
            cached_before,
            cached_after,
            denied,
            allowed,
        })
    }
    .await;
    gate.release.add_permits(1);
    let deletion = within(SETTLE_TIMEOUT, "the gated deletion", &mut deleting).await;
    if deletion.is_err() {
        deleting.abort();
        let _ = deleting.await;
    }
    deletion???;
    let GatedObservations {
        cached_before,
        cached_after,
        denied,
        allowed,
    } = observations?;
    assert!(
        cached_before && cached_after,
        "the retired owner must remain cached throughout the gated operations"
    );
    for (operation, result) in denied {
        assert!(
            is_denied(&result),
            "a stopped authority actor must not disclose deletion before authorization: {operation:?}: {result:?}"
        );
    }
    // CacheRemoved follows durable removal and actor shutdown. The cached generation answers
    // authorized reads as not found, not as a live invocation or a deletion-in-progress refusal.
    for (operation, result) in allowed {
        assert!(
            matches!(handle_success(&result), Some(success::Result::NotFound(_))),
            "an authorized operation on the removed generation must be typed not-found: {operation:?}: {result:?}"
        );
    }
    assert!(!executor.worker_is_cached(&target).await);
    Ok(())
}
