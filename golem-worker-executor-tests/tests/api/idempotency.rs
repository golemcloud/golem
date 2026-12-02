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

use super::support::promise_id_from_value;
use super::*;
use golem_common::model::oplog::PublicAgentInvocation;
use golem_common::model::{IdempotencyScope, OwnedInvocationId};
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, poll_until};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

/// How often the duplicate-reads test reads the oplog length again while the body runs.
const BODY_PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Asserts that `error` rejects a request that reuses an accepted invocation's identity with a
/// different request.
fn assert_idempotency_conflict(error: &anyhow::Error, message: &str) {
    assert_worker_error!(
        *error,
        WorkerExecutorError::InvalidRequest { details }
            if details.starts_with("IdempotencyConflict:"),
        "{message}"
    );
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoking_with_same_idempotency_key_is_idempotent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let repo_id = agent_key!("Repository", "test-repo-2");
    let worker_id = executor.start_agent(&component.id, repo_id.clone()).await?;

    let idempotency_key = IdempotencyKey::fresh();
    let scope = executor.idempotency_scope().unwrap();
    assert!(matches!(scope, IdempotencyScope::Pair { .. }));
    let final_key = OwnedInvocationId::external(
        worker_id.agent_id,
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        "add",
        Some(scope),
        Some(&idempotency_key),
    )
    .id();
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &repo_id,
            &idempotency_key,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &repo_id,
            &idempotency_key,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    let conflict = executor
        .invoke_and_await_agent_with_key(
            &component,
            &repo_id,
            &idempotency_key,
            "add",
            data_value!("G1000", "Changed description"),
        )
        .await
        .expect_err("changed input must not reuse the accepted invocation");
    assert_idempotency_conflict(&conflict, "changed input under the same key");
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| is_method_start_of(entry, final_key)),
        1,
        "the repeated and the conflicting request must not start the invocation again"
    );

    let contents = executor
        .invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let contents_value = contents
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        contents_value,
        SchemaValue::List {
            elements: vec![SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("G1000".to_string()),
                    SchemaValue::String("Golem T-Shirt M".to_string()),
                    SchemaValue::U64(1),
                ],
            }],
        }
    );
    Ok(())
}

/// One idempotency key names a different invocation for each operation and each caller scope.
/// The scope is the caller's pair, not the kind of authority, so an agent authority of the same
/// account shares the user's scope. A caller with no scope, such as the system, never
/// deduplicates by its key.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn idempotency_keys_are_scoped_by_operation_and_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "idempotency-key-scopes");
    executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let AuthCtx::User(user) = executor.auth_ctx() else {
        bail!("the test executor authenticates as a user");
    };
    let mut other_user = user.clone();
    other_user.account_id = AccountId::new();
    let other_user = executor.as_caller(AuthCtx::User(other_user));
    let same_account_agent = executor.as_caller(AuthCtx::agent_with_effective_surface(
        user.account_id,
        user.account_email.clone(),
        user.effective_surface.clone(),
    ));
    let system = executor.as_caller(AuthCtx::System);

    let key = IdempotencyKey::fresh();
    let steps = [
        (&executor, "increment", data_value!(), 1),
        (&executor, "increment", data_value!(), 1),
        (&executor, "sleep_and_increment", data_value!(0u32), 2),
        (&other_user, "increment", data_value!(), 3),
        (&same_account_agent, "increment", data_value!(), 1),
        (&system, "increment", data_value!(), 4),
        (&system, "increment", data_value!(), 5),
        (&executor, "increment", data_value!(), 1),
    ];
    for (step, (caller, method, input, expected)) in steps.into_iter().enumerate() {
        let result = caller
            .invoke_and_await_agent_with_key(&component, &counter_id, &key, method, input)
            .await?
            .into_typed::<u32>()?;
        assert_eq!(result, expected, "step {step}: {method}");
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoking_with_same_idempotency_key_is_idempotent_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 2;
            config.invocation_results.bloom_bits = 128;
            config.invocation_results.bloom_hashes = 2;
            config.invocation_results.physical_index_catch_up_chunk_size = 2;
        })),
        ..TestExecutorOverrides::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "idempotency-index-after-restart");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let mut oldest_key = None;
    for expected in 1..=32 {
        let idempotency_key = IdempotencyKey::fresh();
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &counter_id,
                &idempotency_key,
                "increment",
                data_value!(),
            )
            .await?
            .into_typed::<u32>()?;
        assert_eq!(result, expected);
        oldest_key.get_or_insert(idempotency_key);
    }

    let executor = executor.restart(Teardown::Drop).await?;
    executor.resume(&worker_id, false).await?;

    let oldest_key = oldest_key.unwrap();
    let scope = executor.idempotency_scope().unwrap();
    assert!(matches!(scope, IdempotencyScope::Pair { .. }));
    let final_key = OwnedInvocationId::external(
        worker_id.agent_id,
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        "increment",
        Some(scope),
        Some(&oldest_key),
    )
    .id();
    let read_exact_before = executor.oplog_service_call_count(&worker_id.agent_id, "read_exact");
    let duplicate_result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &counter_id,
            &oldest_key,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(duplicate_result, 1);
    assert!(
        executor.oplog_service_call_count(&worker_id.agent_id, "read_exact") > read_exact_before,
        "the terminal index must lead back to the accepted request for conflict detection"
    );

    let next_key = IdempotencyKey::fresh();
    let next_result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &counter_id,
            &next_key,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(next_result, 33);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| is_method_start_of(entry, final_key)),
        1,
        "the duplicate after the restart must not start the invocation again"
    );

    // Every terminal names the invocation that started before it, across the restart.
    let mut started_invocation_id = None;
    let mut started = 0;
    let mut finished = 0;
    for entry in &oplog {
        match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(parameters) => {
                started_invocation_id = match &parameters.invocation {
                    PublicAgentInvocation::AgentInitialization(init) => Some(init.invocation_id),
                    PublicAgentInvocation::AgentMethodInvocation(method) => {
                        Some(method.invocation_id)
                    }
                    PublicAgentInvocation::ExternalTool(tool) => Some(tool.invocation_id),
                    PublicAgentInvocation::ProcessOplogEntries(process) => {
                        Some(process.invocation_id)
                    }
                    PublicAgentInvocation::SaveSnapshot(_)
                    | PublicAgentInvocation::LoadSnapshot(_)
                    | PublicAgentInvocation::ManualUpdate(_) => None,
                };
                if started_invocation_id.is_some() {
                    started += 1;
                }
            }
            PublicOplogEntry::AgentInvocationFinished(parameters) => {
                if let Some(started_invocation_id) = &started_invocation_id {
                    assert_eq!(
                        &parameters.invocation_id, started_invocation_id,
                        "AgentInvocationFinished at {} names another invocation",
                        entry.oplog_index
                    );
                    finished += 1;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        finished, started,
        "every started invocation must finish exactly once"
    );
    assert!(
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationFinished(parameters)
                if parameters.invocation_id == final_key)),
        "the deduplicated invocation must have finished"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// A duplicate request is compared with the accepted one by reading the request entry that the
/// status or the result index points at. It must not search the oplog for it, so the reads of a
/// duplicate check do not grow with the body of the invocation: while it runs, after it
/// completed and left the in-memory result index, and after a restart.
#[test]
#[timeout("4m")]
async fn duplicate_request_checks_do_not_read_more_for_longer_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            // A suspension while the invocation waits would replay it, which reads the oplog.
            config.suspend.wait_suspend_grace = Duration::from_secs(300);
            // Every entry of the running body is committed, so the test sees it grow.
            config.oplog.max_operations_before_commit = 1;
            // Completed results leave the exact in-memory index after a few more results and
            // are found through the persisted index instead.
            config.invocation_results.recent_capacity = 1;
            config.invocation_results.bloom_bits = 64;
            config.invocation_results.hydrated_cache_capacity = 0;
            // A search of the oplog would read it in many small chunks.
            config.invocation_results.physical_index_catch_up_chunk_size = 16;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let request = |calls: u64, promise_id: &SchemaValue| {
        crate::raw_params(vec![SchemaValue::U64(calls), promise_id.clone()])
    };

    let mut agents = Vec::new();
    let mut reads = Vec::new();
    for calls in [5u64, 400] {
        let agent_id = agent_key!("GolemHostApi", format!("duplicate-reads-{calls}"));
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let promise_id = executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .expect("create_promise must return an id");
        let key = IdempotencyKey::fresh();
        let started = executor.oplog_max_index(&worker_id).await?;
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls, &promise_id),
            )
            .await?;
        poll_until(
            SETTLE_TIMEOUT,
            BODY_PROGRESS_POLL_INTERVAL,
            format!("the body to commit its {calls} local calls"),
            || async {
                let max_index = executor.oplog_max_index(&worker_id).await?;
                Ok(if max_index.as_u64() < started.as_u64() + calls {
                    Err(format!("oplog at {max_index}"))
                } else {
                    Ok(())
                })
            },
        )
        .await?;

        let before = executor.oplog_entries_read(&worker_id.agent_id);
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls, &promise_id),
            )
            .await?;
        let running = executor.oplog_entries_read(&worker_id.agent_id) - before;
        let conflict = executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls + 1, &promise_id),
            )
            .await
            .expect_err("a changed request must conflict while the invocation runs");
        assert_idempotency_conflict(&conflict, "a changed request while the invocation runs");

        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &promise_id_from_value(&promise_id),
                vec![5],
            )
            .await?;
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent_id,
                &key,
                "local_calls_then_await_promise",
                request(calls, &promise_id),
            )
            .await?;
        assert_eq!(result.into_typed::<Vec<u8>>()?, vec![5]);
        // Later results move this one out of the exact in-memory index.
        for _ in 0..3 {
            executor
                .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
                .await?;
        }
        let completed = measured_duplicate_reads(
            &executor,
            &component,
            (&agent_id, &worker_id.agent_id),
            &key,
            calls,
            &promise_id,
        )
        .await?;
        reads.push((running, completed));
        agents.push((agent_id, worker_id, key, calls, promise_id));
    }
    assert_eq!(reads[0], reads[1], "running and completed duplicate reads");

    let executor = executor.restart(Teardown::Drop).await?;
    let mut restarted = Vec::new();
    for (agent_id, worker_id, key, calls, promise_id) in &agents {
        restarted.push(
            measured_duplicate_reads(
                &executor,
                &component,
                (agent_id, &worker_id.agent_id),
                key,
                *calls,
                promise_id,
            )
            .await?,
        );
    }
    assert_eq!(
        restarted[0], restarted[1],
        "duplicate reads after a restart"
    );
    Ok(())
}

/// The oplog entries one duplicate of a completed invocation reads. A first duplicate loads the
/// agent and may fold the oplog into the persisted result index; only the second is measured. A
/// changed request must still conflict.
async fn measured_duplicate_reads(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    (agent_id, worker_id): (&ParsedAgentKey, &AgentId),
    key: &IdempotencyKey,
    calls: u64,
    promise_id: &SchemaValue,
) -> anyhow::Result<u64> {
    let duplicate = async |calls: u64| {
        executor
            .invoke_and_await_agent_with_key(
                component,
                agent_id,
                key,
                "local_calls_then_await_promise",
                crate::raw_params(vec![SchemaValue::U64(calls), promise_id.clone()]),
            )
            .await
    };
    duplicate(calls).await?;
    let before = executor.oplog_entries_read(worker_id);
    assert_eq!(duplicate(calls).await?.into_typed::<Vec<u8>>()?, vec![5]);
    let reads = executor.oplog_entries_read(worker_id) - before;
    let conflict = duplicate(calls + 1)
        .await
        .expect_err("a changed request must conflict after the invocation completed");
    assert_idempotency_conflict(
        &conflict,
        "a changed request after the invocation completed",
    );
    Ok(reads)
}

/// Whether `entry` is the `AgentInvocationStarted` of the agent method invocation `invocation_id`.
fn is_method_start_of(entry: &PublicOplogEntry, invocation_id: InvocationId) -> bool {
    matches!(entry,
        PublicOplogEntry::AgentInvocationStarted(parameters)
            if matches!(&parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                if method.invocation_id == invocation_id))
}
