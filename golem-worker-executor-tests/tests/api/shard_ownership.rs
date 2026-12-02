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
use test_r::{test, timeout};

/// Shard-assignment recovery must not acknowledge an assignment whose activations failed.
///
/// Recovery resolves each running worker's identity and metadata while enumerating the shard,
/// then resolves its identity again when the worker is activated. This fails the activation read
/// only, so enumeration succeeds and activation does not. The assignment must fail - the shard
/// manager retries a failed one, whereas a worker skipped here would stay stopped, unrecorded,
/// until an unrelated invocation happened to arrive - and the retry, once storage is back, must
/// restart the worker.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shard_assignment_fails_when_a_recovered_worker_cannot_be_activated(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AssignShardsRequest, RevokeShardsRequest, assign_shards_response, revoke_shards_response,
    };
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "recovery-activation-fails");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    // A long invocation keeps the worker Running, which is what puts it in the recovery index.
    executor
        .invoke_agent(&component, &agent_id, "sleep_for", data_value!(60.0f64))
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    let shard = ShardId { value: 0 };
    let mut client = executor.client.clone();
    let revoked = client
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![shard],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        revoked.result,
        Some(revoke_shards_response::Result::Success(_))
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("worker remained loaded after its shard was revoked"))?;
    // Retire the unloaded shell as the idle-expiry sweep would, so activation must reconstruct the
    // worker and load its metadata. This is also the shape of an executor restart.
    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(!executor.worker_is_cached(&owned_agent_id).await);

    // Enumeration resolves the worker's identity, then loads its metadata (which resolves the
    // identity again); activation resolves it once more. Fail the activation read.
    faults.fail_after(
        "read_cached_agent_mode",
        2,
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    let assigned = client
        .assign_shards(AssignShardsRequest {
            executor_count: 1,
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(shard),
                epoch: 0,
            }],
            number_of_shards: 1,
            revision: 2,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
        })
        .await?
        .into_inner();
    let failure = match assigned.result {
        Some(assign_shards_response::Result::Failure(failure)) => format!("{failure:?}"),
        other => panic!("an assignment whose activation failed was acknowledged: {other:?}"),
    };
    assert!(
        failure.contains("failed to restart") && failure.contains("injected"),
        "the assignment failed for a different reason: {failure}"
    );
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);

    // Storage is back: the retried assignment restarts the worker.
    faults.clear();
    let assigned = client
        .assign_shards(AssignShardsRequest {
            executor_count: 1,
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(shard),
                epoch: 0,
            }],
            number_of_shards: 1,
            revision: 3,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
        })
        .await?
        .into_inner();
    assert!(
        matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ),
        "{:?}",
        assigned.result
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("worker was not restarted by the retried assignment"))?;

    drop(client);
    drop(executor);
    Ok(())
}

/// Control for [`a_caller_is_answered_when_its_agents_shard_is_taken_away`].
///
/// An agent's shard leaves this executor and comes straight back, and the
/// promise it is parked on is then completed here. A revoke gives the agent up
/// rather than restarting it in place - a restart would reopen its oplog at an
/// epoch this executor no longer holds - so the caller is answered at once with
/// an error it can retry, and the shard returning a moment later does not
/// un-answer it. What has to survive the round trip is the work: the agent is
/// this executor's again, the invocation it was running finishes here, and the
/// retry worker-service makes under the same idempotency key is handed that
/// result instead of running it a second time. So the test below is measuring
/// the handoff and not the giving-up.
///
/// It does *not* prove the `select!` is cancel-safe, though it did have to stop
/// claiming that twice. Only the `wait_for` future is dropped on a tick;
/// `EventsSubscription` keeps the same `broadcast::Receiver`, which holds its
/// cursor and buffers anything published while no `recv()` is pending. Nothing
/// is rebuilt, so nothing can be lost, and no test here could tell you
/// otherwise: the promise below is completed at a moment uncorrelated with the
/// tick, so a genuinely lossy variant would pass this almost every time.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_answered_when_its_agents_shard_comes_back(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut parked = park_a_caller_on_a_promise(
        &executor,
        &context,
        host_api_tests,
        "promise-shard-returned",
    )
    .await?;

    info!("Revoking the shard, then handing it straight back");

    revoke_shard_zero(&executor).await?;
    assign_shard_zero(&executor).await?;

    // Answered by the giving-up, not left to the ownership re-check: the revoke reached this
    // executor, so nothing here waits to find out that the agent moved.
    let answer = parked
        .answer_within(
            Duration::from_secs(20),
            "caller parked in invoke_and_await was never answered, although the revoke had \
             already given its agent up here",
        )
        .await?;
    let error = answer.expect_err(
        "the agent was given up when its shard was revoked, so the parked call cannot have \
         been handed a value",
    );
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("ShardingNotReady") || rendered.contains("Sharding not ready"),
        "the caller has to be told to retry rather than handed a failure it would surface to \
         the user; instead it got: {rendered}"
    );

    // Sit here long enough for the re-check to have run several times, so the retry below is
    // answered by an agent that survived the window rather than one that happened to be quick.
    sleep(INVOCATION_OWNERSHIP_RECHECK_INTERVAL * 3).await;

    parked.complete_the_promise(&executor, vec![42]).await?;

    let value = parked
        .retry_within(
            &executor,
            Duration::from_secs(60),
            "the retry was never answered even though the shard came back and the promise \
             was completed on this executor",
        )
        .await?;
    assert_eq!(
        value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );

    // The value alone cannot tell the retry being handed the parked call's own answer apart from
    // a second, independent run of `await_promise` that happened to read the same completed
    // promise: both return `[42]`. Count the method's oplog pair instead - the idempotency key
    // must have deduplicated the retry into the original invocation, so there can only be one.
    use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry};
    let oplog = executor
        .get_oplog(&parked.agent_id, OplogIndex::INITIAL)
        .await?;
    let started = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => matches!(
                &params.invocation,
                PublicAgentInvocation::AgentMethodInvocation(m)
                    if m.method_name.replace('-', "_") == "await_promise"
            ),
            _ => false,
        })
        .count();
    let finished = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params) => params
                .method_name
                .as_deref()
                .is_some_and(|name| name.replace('-', "_") == "await_promise"),
            _ => false,
        })
        .count();
    assert_eq!(
        (started, finished),
        (1, 1),
        "the retry under the same idempotency key must be answered from the recorded run, not \
         by executing await_promise a second time"
    );
    Ok(())
}

/// An executor that loses an agent must answer anyone still awaiting it.
///
/// [`Worker::wait_for_invocation_result`] can end in exactly two ways: the
/// result turns up in this `Worker`'s in-memory state, or an
/// `Event::InvocationCompleted` lands on *this executor's* event bus. Once the
/// agent belongs to a different executor, neither can happen here - the work is
/// finished over there, on a bus this caller does not subscribe to. There is no
/// timeout and no ownership re-check, so the caller waits for as long as it is
/// willing to. Chaos scenario S11 measured that as the client's own
/// timeout, 120s, on an executor that was never killed and whose transport was
/// never disturbed, so nothing below the application layer had anything to
/// notice.
///
/// What it should get is an error worker-service answers by invalidating its
/// routing table and retrying against the new owner. Two errors carry that
/// meaning, and which one arrives depends on how the agent was lost: a revoke
/// that reaches this executor gives the agent up and answers its callers with
/// `ShardingNotReady` at once, while a shard that moves without a revoke
/// arriving is caught by the periodic ownership re-check, which reports
/// `InvalidShardId`. Either is a retry; silence is not.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_answered_when_its_agents_shard_is_taken_away(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut parked =
        park_a_caller_on_a_promise(&executor, &context, host_api_tests, "promise-shard-taken")
            .await?;

    info!("Revoking the shard that owns the suspended agent, for good");

    revoke_shard_zero(&executor).await?;

    // The agent is somebody else's now. Whatever this executor does about that,
    // the caller holding an open invoke_and_await has to be told something: an
    // error it can retry against the new owner is fine, silence is not.
    // Four turns of INVOCATION_OWNERSHIP_RECHECK_INTERVAL, which is 5s. Left
    // absolute on purpose: a bound derived from that constant would stretch
    // along with it, and this test has to stay red when it is neutralised.
    let answer = parked
        .answer_within(
            Duration::from_secs(20),
            "caller parked in invoke_and_await was never answered, although this \
             executor no longer owns the agent and can never finish the call",
        )
        .await?;
    info!(result = ?answer, "caller was answered");

    let error =
        answer.expect_err("nobody completed the promise, so the only honest answer is an error");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("ShardingNotReady")
            || rendered.contains("Sharding not ready")
            || rendered.contains("InvalidShardId"),
        "the caller has to be told the shard moved, because that is what makes \
         worker-service invalidate its routing table and retry against the new \
         owner; instead it got: {rendered}"
    );
    Ok(())
}

/// A result that lands while ownership is being checked must still win.
///
/// The check and the completion are not ordered against each other. If the
/// check comes back "not ours" a moment after the invocation finished here, the
/// caller has to be handed its result rather than sent to a new owner that
/// would run the work a second time. Mutation testing is what found this:
/// deleting the re-poll from the timer arm left every other test green.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_result_that_lands_while_ownership_is_being_checked_still_reaches_the_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (overrides, controls) = fake_ownership();
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let parked =
        park_a_caller_on_a_promise(&executor, &context, host_api_tests, "promise-check-race")
            .await?;

    controls.hold_the_next_check().await?;

    info!("Ownership check is held open; landing the result behind it");

    parked.complete_the_promise(&executor, vec![42]).await?;
    executor
        .wait_for_status(&parked.agent_id, AgentStatus::Idle, Duration::from_secs(20))
        .await?;

    // Only now does the held check report that the agent is not ours. The
    // result is already sitting in the agent's invocation results.
    controls.release_the_held_check()?;

    let value = parked
        .value_within(
            Duration::from_secs(20),
            "caller was never answered, although its result had already landed",
        )
        .await?;
    assert_eq!(
        value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );

    // Without this the test also passes when the held check reports that the
    // agent is still ours, which exercises none of the code it is aimed at.
    assert_eq!(
        controls.agent_moved_reports(),
        1,
        "the caller's re-check should have been told exactly once that the agent had moved"
    );
    Ok(())
}

/// An executor that does not know its shards yet has not lost the agent.
///
/// `check_worker` fails in that state too, with the `Unknown` that
/// `sharding_not_ready_error` produces, and only `InvalidShardId` means the
/// agent has moved. Treating any failure as a move would fail callers during
/// startup and rebalance windows, when an assignment is simply on its way.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_not_given_up_on_while_the_shard_assignment_is_missing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (overrides, controls) = fake_ownership();
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let parked =
        park_a_caller_on_a_promise(&executor, &context, host_api_tests, "promise-not-ready")
            .await?;

    info!("Reporting no shard assignment for long enough to span several re-checks");

    controls.pretend_the_assignment_is_missing();
    sleep(INVOCATION_OWNERSHIP_RECHECK_INTERVAL * 2 + Duration::from_secs(1)).await;
    controls.stop_pretending();

    // Both bounds earn their place. Without the lower one this passes against an
    // executor that never had the fake installed and reported nothing at all.
    // Without the upper one it passes just as happily when the re-check stops
    // being paced and spins: dropping the deadline reset in
    // `wait_for_invocation_result` turns these two checks into millions, and
    // every other assertion in this file is blind to that.
    let checks = controls.assignment_missing_reports();
    assert!(
        (2..=5).contains(&checks),
        "expected a handful of re-checks across an 11s window while the assignment \
         was missing, got {checks}"
    );

    parked.complete_the_promise(&executor, vec![42]).await?;

    let value = parked
        .value_within(
            Duration::from_secs(30),
            "caller was given up on while this executor merely did not know its \
             shards yet",
        )
        .await?;
    assert_eq!(
        value,
        SchemaValue::List {
            elements: vec![SchemaValue::U8(42)]
        }
    );
    Ok(())
}

/// The ownership re-check has to run while the event bus is lagging, too.
///
/// A subscriber that has fallen `invocation_result_broadcast_capacity` events
/// behind is handed `Lagged` the instant it is polled, and the wait backs off
/// 100ms and starts over. When unrelated events keep overflowing the buffer
/// inside that 100ms, every restart is handed `Lagged` at once. A `select!`
/// that polls the subscription ahead of the deadline then takes that arm every
/// time and never reaches the deadline, so the caller whose agent moved is
/// back to waiting out its own timeout, which is the one thing the re-check
/// exists to prevent.
///
/// The buffer is shrunk to 16 so a burst of 64 every 50ms is enough to keep
/// the receiver behind; with the default 100000 the flood would have to be
/// that much larger to say the same thing.
///
/// The agent is moved by [`fake_ownership`] rather than by a real revoke. A
/// revoke that reaches this executor gives the agent up and answers its callers
/// itself, so the re-check this test exists for would never run and the flood
/// would prove nothing.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_is_answered_when_its_agents_shard_is_taken_away_while_the_event_bus_lags(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let (mut overrides, controls) = fake_ownership();
    overrides.configure = Some(Arc::new(|config| {
        config.limits.invocation_result_broadcast_capacity = 16;
    }));
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let mut parked = park_a_caller_on_a_promise(
        &executor,
        &context,
        host_api_tests,
        "promise-shard-taken-bus-lagging",
    )
    .await?;

    let events = executor.event_bus(&parked.agent_id.agent_id).await?;

    info!("Reporting the agent as moved, then flooding the event bus with somebody else's news");

    controls.pretend_the_agent_moved();

    let somebody_else = crate::agent::keyed_agent_id(
        context.default_environment_id,
        &agent_key!("GolemHostApi", "somebody-else-entirely"),
    )
    .agent_id;
    // A probe that is never read, on the same bus. A quiet bus answers the
    // caller too, so without this the assertion below passes whether or not
    // the flood reaches the buffer at all.
    let mut probe = events.subscribe();
    let flood = tokio::spawn(async move {
        loop {
            for _ in 0..64 {
                events.publish(Event::WorkerLoaded {
                    agent_id: somebody_else,
                    start_attempt: uuid::Uuid::new_v4(),
                    result: Ok(()),
                });
            }
            sleep(Duration::from_millis(50)).await;
        }
    });

    // Left unread while the flood runs, so the buffer overflows under it however
    // the runtime schedules the two. Reading it straight away races the flood:
    // a reader on another worker thread can keep pace with it and never lag.
    sleep(Duration::from_millis(200)).await;
    let overflowed =
        tokio::time::timeout(Duration::from_secs(2), probe.wait_for(|_| None::<()>)).await;
    if !matches!(overflowed, Ok(Err(RecvError::Lagged(_)))) {
        flood.abort();
        bail!(
            "the flood did not overflow the event bus (probe saw {overflowed:?}), so this \
             test would say nothing about a lagging subscription"
        );
    }

    // Same absolute bound as the quiet-bus test, for the same reason.
    let answer = parked
        .answer_within(
            Duration::from_secs(20),
            "caller parked in invoke_and_await was never answered: this executor no \
             longer owns the agent, and the lagging event bus kept the ownership \
             re-check from ever running",
        )
        .await;
    flood.abort();
    let answer = answer?;
    info!(result = ?answer, "caller was answered");

    let error =
        answer.expect_err("nobody completed the promise, so the only honest answer is an error");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("InvalidShardId"),
        "the caller has to be told the shard moved; instead it got: {rendered}"
    );
    // Without this the test also passes when the answer came from somewhere other than the
    // re-check, which is the one path the flood is here to starve.
    assert!(
        controls.agent_moved_reports() >= 1,
        "the ownership re-check never ran while the bus was lagging, so nothing here says the \
         deadline arm survives a starved subscription"
    );
    Ok(())
}

/// A stop that reaches a generation already given up must leave the generation that replaced it
/// alone.
///
/// A given-up agent passes through the stop's removal more than once - from its own loop and
/// again from the give-up that waited for it - and a handle kept past its generation can stop it
/// once more. Removal keyed by agent id alone would let any of those passes evict whatever was
/// cached under that id by then: here, the newer generation the shard's return created.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_stop_through_a_given_up_generation_leaves_the_next_generation_cached(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "stale-generation-stop");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);

    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let stale = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after its first invocation"))?
        .primary();

    revoke_shard_zero(&executor).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the agent stayed cached after its shard was revoked"))?;

    assign_shard_zero(&executor).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let fresh = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after the shard came back"))?
        .primary();
    assert!(
        !Arc::ptr_eq(&stale, &fresh),
        "the shard's return must have created a new generation, or this test proves nothing"
    );

    // The stale generation is already unloaded and given up, so this goes straight to the
    // removal.
    stale.test_stop().await;

    assert!(
        executor.worker_is_cached(&owned_agent_id).await,
        "a stop through the given-up generation evicted the generation that replaced it"
    );
    let cached = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is no longer cached"))?
        .primary();
    assert!(
        Arc::ptr_eq(&cached, &fresh),
        "the cached generation changed under a stop through a stale handle"
    );
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    Ok(())
}

/// A retry scheduled before the shard moved must not resume the agent afterwards.
///
/// A crash schedules the loop's own restart. If the shard is revoked in that window, the agent is
/// retired, and the loop's gate on the retirement token (invocation_loop.rs, ahead of any new
/// generation) has to stop it instead: no restart here, no `Resumed` written to an oplog the new
/// owner is taking over, and the caller told to reroute. Without the gate the retry would win the
/// race and resume an agent this executor no longer owns.
#[test]
#[tracing::instrument]
#[timeout(120000)]
async fn a_retry_scheduled_before_a_revoke_does_not_resume_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "retry-after-revoke");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent(&component, &agent_id, "interruption", data_value!())
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::sleep(Duration::from_secs(5)).await;

    // The crash schedules the loop's restart; the revoke lands while it is pending.
    let _ = executor.simulated_crash(&worker_id).await;
    revoke_shard_zero(&executor).await?;

    // Given up, so the pending retry must not bring it back: the agent leaves the cache and stays
    // out of it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the agent stayed cached after its shard was revoked"))?;

    let result = tokio::time::timeout(Duration::from_secs(30), invocation)
        .await
        .map_err(|_| anyhow!("the caller was never answered after the revoke"))??;
    assert!(
        result.is_err(),
        "the invocation must be handed back to the caller to reroute, not completed by an \
         executor that no longer owns the shard"
    );

    sleep(Duration::from_secs(2)).await;
    assert!(
        !executor.worker_is_cached(&owned_agent_id).await,
        "a retry scheduled before the revoke resumed an agent this executor had given up"
    );

    // The shard coming back is what may start it again, from the oplog, as a new generation.
    assign_shard_zero(&executor).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    Ok(())
}

/// The other half of the stale-handle contract: a handle kept past its generation must not be able
/// to *start* it either.
///
/// The stop-side test above pins that a stale handle cannot evict the generation that replaced it.
/// This one pins the guard at the other end (`start_if_needed_internal`, worker/mod.rs): a start
/// through a given-up generation would take permits, could append `Resumed` to an oplog the new
/// owner is now writing, and would publish its failures, by agent id, to the waiters of the
/// generation that replaced it. The caller gets a retriable error instead, and the live generation
/// is untouched.
#[test]
#[tracing::instrument]
async fn a_start_through_a_given_up_generation_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "stale-generation-start");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let stale = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after its first invocation"))?
        .primary();

    revoke_shard_zero(&executor).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the agent stayed cached after its shard was revoked"))?;

    assign_shard_zero(&executor).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let fresh = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after the shard came back"))?
        .primary();
    assert!(
        !Arc::ptr_eq(&stale, &fresh),
        "the shard's return must have created a new generation, or this test proves nothing"
    );

    let refused = Worker::start_if_needed(stale.clone()).await;
    match refused {
        Err(WorkerExecutorError::ShardingNotReady | WorkerExecutorError::OplogFenced { .. }) => {}
        Err(other) => panic!(
            "a start through a given-up generation must be answered with something the caller can \
             retry on the new owner, got {other}"
        ),
        Ok(_) => panic!("a start through a given-up generation was allowed"),
    }

    let cached = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is no longer cached"))?
        .primary();
    assert!(
        Arc::ptr_eq(&cached, &fresh),
        "the cached generation changed under a start through a stale handle"
    );
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    Ok(())
}

/// A caller awaiting an invocation whose oplog write was refused inside a host call must be told
/// to reroute.
///
/// A fence found in a host call surfaces as a `ShardLost` trap: the agent marks itself
/// given up and its loop stops without failing anyone. The executor's own assignment still
/// names the shard - this is the zombie, and nobody has told it - so the waiter's ownership
/// re-check keeps passing. Two things can answer the caller: the give-up spawned when the loop's
/// exit commit is refused, and the loop's own stop. The spawned one misses the caller whenever the
/// loop removes the agent before it looks, and nothing in a test can hold it back, so this pins
/// the outcome rather than that ordering.
///
/// The takeover lands while the guest is parked in `poll` inside `sleep_for`, after
/// `subscribe_duration` has committed through the status actor. The first write after it is then
/// the gated monotonic-clock hook's own commit when the guest reads the elapsed time: a refusal in
/// the host call, not in the status actor.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_caller_waiting_on_an_invocation_fenced_inside_a_host_call_is_told_to_reroute(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicOplogEntry;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "fenced-inside-a-host-call");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    let mut caller = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(6.0f64))
                    .await
            }
            .in_current_span(),
        )
    };
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let subscribed = oplog.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => oplog.iter().any(|start| {
                    start.oplog_index == end.start_index
                        && matches!(
                            &start.entry,
                            PublicOplogEntry::Start(params)
                                if params.function_name == "monotonic_clock::subscribe_duration"
                        )
                }),
                _ => false,
            });
            if subscribed {
                return anyhow::Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the guest never subscribed to its sleep"))??;
    // Lets `subscribe_duration`'s own commit finish, so the guest is parked in `poll` with about
    // five seconds of sleep left and nothing else is due to write.
    sleep(Duration::from_secs(1)).await;
    // Baseline for the no-further-progress check below: from here on, the guest's only next
    // durable operation is the monotonic-clock read that must be refused.
    let oplog_before_takeover = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let mut clock = executor
        .gate_next_monotonic_clock_start(&owned_agent_id)
        .await?;
    take_agent_oplog_over_at_epoch(deps, &context, &owned_agent_id, 1).await?;

    let answer = match tokio::time::timeout(Duration::from_secs(30), &mut caller).await {
        Ok(joined) => joined?,
        Err(_) => {
            caller.abort();
            bail!(
                "the caller was never answered, although its agent's oplog has a new owner and \
                 this executor gave the agent up"
            );
        }
    };
    info!(result = ?answer, "caller was answered");
    let error =
        answer.expect_err("the invocation's writes were refused, so it cannot have a value");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("ShardingNotReady") || rendered.contains("Sharding not ready"),
        "the caller has to be given the error worker-service reroutes on; instead it got: \
         {rendered}"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the fenced agent stayed cached on this executor"))?;

    // `entered()` only fires once the gated commit *succeeds* (`OwnerExecution::
    // test_after_monotonic_clock_start` sends it after the commit, not before), so its timing out
    // here does not by itself prove the guest ever reached the gate: the same timeout would be
    // observed if the agent had been interrupted by something else first, well before the
    // monotonic-clock read. Prove reachability directly from the oplog instead: nothing may follow
    // `subscribe_duration`'s `End` on this executor once the shard is taken away, since the
    // guest's only next durable operation is the monotonic-clock read the fence must have refused.
    let oplog_after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog_after.len(),
        oplog_before_takeover.len(),
        "no oplog entries may follow `subscribe_duration`'s `End` once the shard is taken away; \
         the guest's next durable call is the monotonic-clock read the fence must have refused"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), clock.entered())
            .await
            .is_err(),
        "the gated clock commit went through, so the refusal was not the host call's"
    );
    Ok(())
}

/// An invocation enqueued onto an oplog that has a new owner must be refused, not accepted.
///
/// Enqueueing buffers the pending-invocation entry and commits it through the status actor, and
/// that commit is where the takeover is found. A refusal folded into "status unchanged" would
/// report the enqueue a success for a key that never reached the status, and neither the give-up
/// the refusal spawns nor the stop's removal fails keys the status does not hold - so nothing
/// would ever answer the caller.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn an_invocation_enqueued_onto_a_fenced_oplog_is_refused_rather_than_accepted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "fenced-enqueue");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;
    let idle = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the agent is not cached after its first invocation"))?
        .primary();

    take_agent_oplog_over_at_epoch(deps, &context, &owned_agent_id, 1).await?;

    // The refusal has to come from the enqueue's own commit. Had anything written to the idle
    // agent first, the give-up that write spawned could evict it, and the invocation would then
    // be refused at a fresh generation's open instead, which proves nothing about the enqueue.
    let cached = executor
        .active_agent(&owned_agent_id)
        .await
        .ok_or_else(|| anyhow!("the idle agent left the cache before the enqueue reached it"))?
        .primary();
    assert!(
        Arc::ptr_eq(&idle, &cached),
        "the generation that opened the oplog at the old epoch is no longer the cached one"
    );

    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64)),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "the caller was never answered: the invocation was accepted onto an oplog whose \
             pending entry the storage refused"
        )
    })?;
    info!(result = ?answer, "caller was answered");
    let error = answer.expect_err("the pending entry was never committed, so there is no value");
    let rendered = format!("{error:#}");
    assert!(
        // Refused before acceptance, the fence arrives as a rejection carrying the error the
        // worker service reroutes on.
        rendered.contains("Sharding not ready") || rendered.contains("fenced"),
        "the caller has to be given the error worker-service reroutes on; instead it got: \
         {rendered}"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned_agent_id).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the fenced agent stayed cached on this executor"))?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_deletion_that_outlived_the_shard_leaves_the_agent_to_its_new_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let name = agent_key!("Clocks", "deleted-after-its-shard-moved");
    let worker_id = executor.start_agent(&component.id, name.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &name, "sleep_for", data_value!(0.0f64))
        .await?;
    let owned = worker_id.clone();

    let hook = Arc::new(DeletionStageHook::new(
        owned.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }.in_current_span()
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated())
        .await
        .map_err(|_| anyhow!("the deletion never reached the removal of the durable state"))?;

    // The deletion was accepted while this executor owned the shard. Before it gets to the agent's
    // state the shard moves on, and the new owner takes the oplog over.
    take_agent_oplog_over_at_epoch(deps, &context, &owned, 1).await?;
    let entries = agent_oplog_length(deps, &context, &owned).await?;
    assert!(entries > 0);
    hook.release();

    let result = tokio::time::timeout(Duration::from_secs(30), deleting).await??;
    let rendered = format!(
        "{:#}",
        result.expect_err("the deletion belongs to the shard's new owner now")
    );
    assert!(
        rendered.contains("ShardingNotReady")
            || rendered.contains("Sharding not ready")
            || rendered.contains("fenced"),
        "the caller has to be sent to the new owner; instead it got: {rendered}"
    );
    assert_eq!(
        agent_oplog_length(deps, &context, &owned).await?,
        entries,
        "a deletion that lost the shard removes nothing from the new owner's oplog"
    );

    // The failed deletion stays cached with the stages it completed, so a retry here meets the
    // fence again instead of repeating them. It leaves once the shard leaves this executor.
    assert!(
        executor.worker_is_cached(&owned).await,
        "the failed deletion left the cache before its shard left this executor"
    );
    revoke_shard_zero(&executor).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_cached(&owned).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the failed deletion stayed cached after its shard was revoked"))?;
    Ok(())
}

/// A deletion removes the agent's derived state first and its oplog last. When a removal before
/// the oplog fails, the oplog is still there, and the retry finishes the job from it.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_deletion_that_fails_before_the_oplog_is_finished_by_its_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let name = agent_key!("Clocks", "deletion-retried-before-the-oplog-went");
    let worker_id = executor.start_agent(&component.id, name.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &name, "sleep_for", data_value!(0.0f64))
        .await?;
    let owned = worker_id.clone();

    // Armed once the deletion reaches the durable state, so the failure lands in the removal of the
    // derived state, before the oplog delete, rather than in an earlier stage.
    let hook = Arc::new(DeletionStageHook::new(
        owned.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }.in_current_span()
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated())
        .await
        .map_err(|_| anyhow!("the deletion never reached the removal of the durable state"))?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();

    let first = tokio::time::timeout(Duration::from_secs(30), deleting).await??;
    assert!(
        first.is_err(),
        "the injected failure has to fail the first attempt"
    );
    assert!(
        agent_oplog_length(deps, &context, &owned).await? > 0,
        "the first attempt failed before it reached the oplog, which has to still be there"
    );

    executor.delete_worker(&worker_id).await?;
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

/// A stop can be the first write to find that the shard has a new owner. Its final commit is
/// then refused, and the waiters of the invocations it cuts short have to be told to retry on the
/// new owner - not handed the stop's own error, which is cached as a failure the new owner's run
/// of the invocation never corrects.
///
/// The invocation is paused with its `AgentInvocationStarted` buffered and not yet committed,
/// so the stop's commit is not empty: an empty commit queries nothing and finds no fence.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_stop_that_finds_the_fence_on_its_own_commit_tells_the_caller_to_reroute(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "fenced-on-the-stops-commit");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;

    let mut started = executor
        .gate_next_invocation_started(&owned_agent_id)
        .await?;
    let idempotency_key = IdempotencyKey::fresh();
    let mut caller = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let idempotency_key = idempotency_key.clone();
        tokio::spawn(
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &agent_id,
                        &idempotency_key,
                        "sleep_for",
                        data_value!(0.0f64),
                    )
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::timeout(Duration::from_secs(10), started.entered())
        .await
        .map_err(|_| anyhow!("the invocation never buffered its start entry"))?;

    take_agent_oplog_over_at_epoch(deps, &context, &owned_agent_id, 1).await?;
    // An external stop carrying an error of its own, which the waiters must not be given.
    let deletion = {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        tokio::spawn(async move { executor.delete_worker(&worker_id).await }.in_current_span())
    };
    // The stop waits for the paused guest; let it go once the stop is under way.
    sleep(Duration::from_millis(500)).await;
    started.release();
    let _ = tokio::time::timeout(Duration::from_secs(30), deletion).await;

    let answer = match tokio::time::timeout(Duration::from_secs(30), &mut caller).await {
        Ok(joined) => joined?,
        Err(_) => {
            caller.abort();
            bail!("the caller was never answered");
        }
    };
    info!(result = ?answer, "caller was answered");
    let error = answer.expect_err("the invocation moved to the shard's new owner");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("Sharding not ready") || rendered.contains("fenced"),
        "the caller has to be told to retry on the new owner; instead it got: {rendered}"
    );
    assert!(
        !rendered.contains("deleted"),
        "the stop's own error reached the caller: {rendered}"
    );

    // Nothing was cached for the key. A retry on this executor is turned away at admission - the
    // agent is being deleted here - but never answered from a cached failure, which comes back as
    // an invocation failure rather than a rejection.
    let retried = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key,
            "sleep_for",
            data_value!(0.0f64),
        )
        .await;
    if let Err(error) = &retried {
        let rendered = format!("{error:#}");
        assert!(
            !(rendered.contains("invocation failed") && rendered.contains("deleted")),
            "the retry was answered from a cached failure: {rendered}"
        );
    }
    Ok(())
}

/// Starts an agent, opens an `invoke_and_await` against it, and returns once
/// that call is parked on a promise.
///
/// The returned fiber is the caller. It is deliberately left running: every test
/// using this asks what the executor does to a caller it has stopped being able
/// to answer.
async fn park_a_caller_on_a_promise(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    agent_name: &str,
) -> anyhow::Result<ParkedCaller> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", agent_name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let promise_data = crate::raw_params(vec![promise_id_value.clone()]);

    // Parked under an explicit key so a test can reissue the call the way worker-service reissues
    // one it was told to reroute: the retry lands on this same invocation instead of starting a
    // second run of it.
    let idempotency_key = IdempotencyKey::fresh();

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let key_clone = idempotency_key.clone();
    let params = promise_data.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent_with_key(
                    &component_clone,
                    &agent_id_clone,
                    &key_clone,
                    "await_promise",
                    params,
                )
                .await
        }
        .in_current_span(),
    );

    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    Ok(ParkedCaller {
        agent_id: worker_id,
        promise_id: promise_id_value,
        caller: fiber,
        component,
        parsed_agent_id: agent_id,
        idempotency_key,
        promise_data,
    })
}

/// A caller left parked inside `invoke_and_await`, and what a test needs to
/// either answer it or take its agent away.
struct ParkedCaller {
    agent_id: OwnedAgentId,
    promise_id: SchemaValue,
    caller: JoinHandle<anyhow::Result<AgentResult>>,
    /// What it takes to reissue the parked call under its own idempotency key.
    component: ComponentDto,
    parsed_agent_id: golem_common::model::agent::ParsedAgentKey,
    idempotency_key: IdempotencyKey,
    promise_data: golem_common::schema::TypedSchemaValue,
}

impl ParkedCaller {
    /// Waits for the parked call to come back. The outer result says whether it
    /// was answered at all; the inner one is what it was told.
    async fn answer_within(
        &mut self,
        patience: Duration,
        gave_up: &str,
    ) -> anyhow::Result<anyhow::Result<AgentResult>> {
        match tokio::time::timeout(patience, &mut self.caller).await {
            Ok(joined) => Ok(joined?),
            Err(_) => {
                self.caller.abort();
                Err(anyhow!("{gave_up}"))
            }
        }
    }

    /// Completes the promise this caller is parked on, which is what lets the
    /// invocation it is waiting for finish.
    async fn complete_the_promise(
        &self,
        executor: &TestWorkerExecutor,
        payload: Vec<u8>,
    ) -> anyhow::Result<()> {
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &promise_id_from_value(&self.promise_id),
                payload,
            )
            .await?;
        Ok(())
    }

    /// Reissues the parked call under its original idempotency key, the way
    /// worker-service reissues one an executor told it to reroute, and returns
    /// the value that retry is given.
    ///
    /// The key is what makes this a retry rather than a second run: an
    /// invocation already recorded under it is not executed again, so the answer
    /// here is the answer to the call that was parked.
    async fn retry_within(
        &self,
        executor: &TestWorkerExecutor,
        patience: Duration,
        gave_up: &str,
    ) -> anyhow::Result<SchemaValue> {
        tokio::time::timeout(
            patience,
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.parsed_agent_id,
                &self.idempotency_key,
                "await_promise",
                self.promise_data.clone(),
            ),
        )
        .await
        .map_err(|_| anyhow!("{gave_up}"))??
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))
    }

    /// Waits for the parked call and returns the value it was given, failing if
    /// it was not answered in time or was answered with an error.
    async fn value_within(
        mut self,
        patience: Duration,
        gave_up: &str,
    ) -> anyhow::Result<SchemaValue> {
        self.answer_within(patience, gave_up)
            .await??
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))
    }
}

/// Recovery enumerates the running workers of the delivered shards, and only then activates each
/// one. When the shard is revoked in between, the activation is refused (`ShardingNotReady`: the
/// shard is no longer held), and that agent belongs to whoever holds the shard next. It has to be
/// skipped: failing the whole assignment for it would stop every other agent from being resumed,
/// and, at executor startup, fail the start.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn shard_assignment_recovery_skips_an_agent_whose_shard_is_revoked_mid_scan(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        AssignShardsRequest, RevokeShardsRequest, assign_shards_response, revoke_shards_response,
    };
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "recovery-revoked-mid-scan");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();

    // A long invocation keeps the worker Running, which is what puts it in the recovery index.
    executor
        .invoke_agent(&component, &agent_id, "sleep_for", data_value!(60.0f64))
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;

    let shard = ShardId { value: 0 };
    let mut client = executor.client.clone();
    let revoked = client
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![shard],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        revoked.result,
        Some(revoke_shards_response::Result::Success(_))
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("worker remained loaded after its shard was revoked"))?;
    executor.retire_unloaded_worker(&owned_agent_id).await?;

    // Pause recovery at its first read, during enumeration, and revoke the shard again while it
    // waits: enumeration has already listed the agent, activation will find the shard gone.
    let gate = faults.pause_next("read_cached_agent_mode");
    let assigning = {
        let mut client = client.clone();
        tokio::spawn(
            async move {
                client
                    .assign_shards(AssignShardsRequest {
                        executor_count: 1,
                        shard_epochs: vec![ShardEpochEntry {
                            shard_id: Some(shard),
                            epoch: 0,
                        }],
                        number_of_shards: 1,
                        revision: 2,
                        incarnation_id: TEST_SHARD_MANAGER.to_string(),
                    })
                    .await
            }
            .in_current_span(),
        )
    };
    tokio::time::timeout(Duration::from_secs(10), gate.entered())
        .await
        .map_err(|_| anyhow!("recovery never reached its enumeration read"))?;
    let revoked = client
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![shard],
            revision: 3,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        revoked.result,
        Some(revoke_shards_response::Result::Success(_))
    ));
    gate.release();

    let assigned = tokio::time::timeout(Duration::from_secs(30), assigning)
        .await
        .map_err(|_| anyhow!("the assignment never answered"))???
        .into_inner();
    assert!(
        matches!(
            assigned.result,
            Some(assign_shards_response::Result::Success(_))
        ),
        "an agent whose shard left mid-recovery failed the whole assignment: {:?}",
        assigned.result
    );
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);

    drop(client);
    drop(executor);
    Ok(())
}

// A wallet read that the invocation loop answered before the executor shut down finds the status
// actor stopped. It answers with the routing miss, which the worker service retries on the
// agent's next owner, rather than with an error it would pass to the user.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn wallet_read_answered_before_an_executor_shutdown_is_retried_elsewhere(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let name = "wallet-read-before-shutdown";
    crate::panic_watch::watch_panics_naming(name);
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let worker = executor
        .active_agents()
        .try_get(&worker_id)
        .await
        .expect("the agent is resident");
    let mut wallet = Box::pin(worker.get_wallet_cards());
    assert!(futures::poll!(&mut wallet).is_pending());
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.queued_command_count_for_test().await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    let wallet = wallet.await;
    let panics = crate::panic_watch::panics_naming(name);
    assert!(panics.is_empty(), "{panics:#?}");
    assert!(
        matches!(wallet, Err(WorkerExecutorError::ShardingNotReady)),
        "{wallet:?}"
    );
    Ok(())
}
