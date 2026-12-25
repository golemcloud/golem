use super::support::{assign_shard_zero, revoke_shard_zero};
use super::*;
use golem_common::model::oplog::{AgentError, OplogEntry};
use golem_common::model::{InvocationRequestKey, ShardEpoch};
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, spin_until, within};
use golem_worker_executor::services::HasOplog;
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor_test_utils::assert_worker_error;
use golem_worker_executor_test_utils::start_with_concurrent_agent_limit;
use pretty_assertions::assert_eq;
use test_r::test;

/// How long the test waits for the fenced caller's answer and for the fenced generation to
/// release its permit and cache entry.
const FENCE_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);

/// The stored `AgentInvocationStarted` entries of the invocation `key`.
fn count_started<'a>(
    entries: impl IntoIterator<Item = &'a OplogEntry>,
    key: &InvocationId,
) -> usize {
    entries
        .into_iter()
        .filter(|entry| {
            matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id, .. }
                if invocation_id == key)
        })
        .count()
}

#[test]
#[timeout("2m")]
async fn selected_success_fence_releases_and_removes_old_generation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    selected_writer_fence(last_unique_id, deps, agent_counters, false).await
}

#[test]
#[timeout("2m")]
async fn selected_failure_fence_releases_and_removes_old_generation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    selected_writer_fence(last_unique_id, deps, agent_counters, true).await
}

async fn selected_writer_fence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    failure: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_key!("FailingCounter", format!("fenced-selected-{failure}"));
    let id = executor.start_agent(&component.id, name.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &name, "add", data_value!(1u64))
        .await?;
    let owned = id.clone();
    let worker = executor
        .production_active_agent(&owned)
        .await
        .unwrap()
        .primary();
    let fingerprint = worker.get_initial_worker_metadata().fingerprint;
    let (selected, release) = executor
        .gate_next_invocation_outcome_append(&id.agent_id)
        .await;
    let key = IdempotencyKey::fresh();
    let stored_key = InvocationRequestKey::external(executor.idempotency_scope(), Some(&key))
        .finalize(id.agent_id, fingerprint, "add")
        .id();
    let caller = AbortOnDropHandle::new(tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "add",
                    data_value!(if failure { 11u64 } else { 2u64 }),
                )
                .await
        }
    }));
    within(
        GATE_TIMEOUT,
        "the selected invocation's outcome append gate",
        selected,
    )
    .await??;
    let mut contender = Box::pin(executor.acquire_account_concurrent_agent_permit(id.agent_id));
    assert!(futures::poll!(contender.as_mut()).is_pending());
    // Persist the selected invocation's prefix before the new owner takes over.
    executor.commit_oplog(&id.agent_id).await?;
    let entries = agent_oplog_length(deps, &context, &owned).await?;
    let prefix = worker
        .oplog()
        .read_exact(TEST_READ, OplogIndex::INITIAL, entries)
        .await?;
    assert_eq!(count_started(prefix.values(), &stored_key), 1);
    let finished = prefix
        .values()
        .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
        .count();
    assert!(
        !prefix
            .values()
            .any(|entry| matches!(entry, OplogEntry::Error { .. }))
    );
    take_agent_oplog_over_at_epoch(deps, &context, &owned, 1).await?;
    release.send(false).unwrap();

    let answer = within(
        FENCE_RELEASE_TIMEOUT,
        "the answer to the selected invocation's caller",
        caller,
    )
    .await??;
    let rendered = format!(
        "{:#}",
        answer.expect_err("a refused outcome must not be published")
    );
    assert!(
        rendered.contains("Sharding not ready") || rendered.contains("fenced"),
        "caller must reroute, got {rendered}"
    );
    // Keep the old Arc alive: release and removal must belong to this exact generation.
    within(
        FENCE_RELEASE_TIMEOUT,
        "the selected writer's fenced generation to release its permit and cache entry",
        async {
            drop(contender.await);
            let (executor, owned) = (&executor, &owned);
            spin_until(
                FENCE_RELEASE_TIMEOUT,
                "the fenced generation to leave the cache",
                move || async move {
                    Ok(if executor.worker_is_cached(owned).await {
                        Err("still cached".to_string())
                    } else {
                        Ok(())
                    })
                },
            )
            .await
        },
    )
    .await??;
    worker.join_accepted_stops_for_test().await?;
    worker.retained_cleanup_for_test().await?;
    assert!(!worker.is_loaded().await);
    assert_eq!(
        agent_oplog_length(deps, &context, &owned).await?,
        entries,
        "ShardLost must append no terminal or lifecycle entry"
    );
    assert_eq!(
        worker
            .oplog()
            .read_exact(TEST_READ, OplogIndex::INITIAL, entries)
            .await?,
        prefix
    );

    revoke_shard_zero(&executor).await?;
    take_agent_oplog_over_at_epoch(deps, &context, &owned, 2).await?;
    assign_shard_zero(&executor, 2).await?;
    if failure {
        // The assignment's recovery runs the uncommitted invocation, which traps and fails the
        // agent. Wait for that, so the retry always meets the recorded failure.
        executor
            .wait_for_status(&id, AgentStatus::Failed, SETTLE_TIMEOUT)
            .await?;
    }
    let retried = executor
        .invoke_and_await_agent_with_key(
            &component,
            &name,
            &key,
            "add",
            data_value!(if failure { 11u64 } else { 2u64 }),
        )
        .await;
    if failure {
        let error = retried.expect_err("the new owner must record the guest failure");
        assert_worker_error!(error, WorkerExecutorError::PreviousInvocationFailed {
            error: AgentError::DeterministicTrap(_), stderr,
        } if stderr.contains("value is too large"),
            "the fresh owner must publish the actual guest trap");
    } else {
        retried?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &name, "get", data_value!())
                .await?
                .into_typed::<u64>()?,
            3,
            "the new owner reconstructs the seed effect and executes the uncommitted invocation once"
        );
    }
    let replacement = executor
        .production_active_agent(&owned)
        .await
        .unwrap()
        .primary();
    assert!(!Arc::ptr_eq(&worker, &replacement));
    assert_eq!(
        replacement.get_initial_worker_metadata().fingerprint,
        fingerprint
    );
    assert_eq!(replacement.oplog().shard_epoch(), Some(ShardEpoch(2)));
    let history = replacement
        .oplog()
        .read_exact(
            TEST_READ,
            OplogIndex::INITIAL,
            replacement.oplog().current_oplog_index().await.as_u64(),
        )
        .await?;
    assert_eq!(
        count_started(history.values(), &stored_key),
        1,
        "retry must continue the original durable invocation"
    );
    assert_eq!(
        history
            .values()
            .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
            .count(),
        finished + if failure { 0 } else { 2 }
    );
    assert_eq!(
        history
            .values()
            .filter(|entry| matches!(entry, OplogEntry::Error { .. }))
            .count(),
        usize::from(failure)
    );
    if failure {
        assert!(history.values().any(|entry| matches!(entry,
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(invocation_id),
                error: AgentError::DeterministicTrap(_),
                ..
            } if invocation_id == &stored_key)));
    }
    Ok(())
}
