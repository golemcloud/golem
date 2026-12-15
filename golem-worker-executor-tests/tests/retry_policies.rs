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

use crate::Tracing;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::schema::SchemaValue;
use golem_common::{agent_id, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies, start,
};
use std::time::{Duration, SystemTime};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[timeout("30s")]
#[tracing::instrument]
async fn resolved_partially_missing_union_retries_in_guest(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_id!("GolemHostApi", "local-retry-parity");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    for (status, expected) in [(None, 2), (Some(503_u16), 3), (Some(404_u16), 2)] {
        let attempts = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "retry_resolved_policy",
                data_value!(status),
            )
            .await?
            .into_typed::<Result<u64, String>>()?
            .map_err(anyhow::Error::msg)?;
        assert_eq!(attempts, expected, "status: {status:?}");
    }
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn set_retry_policy_is_persisted_to_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let parsed_agent_id = agent_id!("GolemHostApi", "set-retry-oplog");
    let agent_id = executor
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "set_simple_count_retry_policy",
            data_value!("test-policy".to_string(), 10u32, 5u32),
        )
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "has_retry_policy",
            data_value!("test-policy".to_string()),
        )
        .await?;
    let has_it = result.into_typed::<bool>()?;
    assert!(has_it);

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let has_set = oplog
        .iter()
        .any(|e| matches!(&e.entry, PublicOplogEntry::SetRetryPolicy(_)));
    assert!(has_set, "Expected SetRetryPolicy oplog entry");

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "get_retry_policy_count",
            data_value!(),
        )
        .await?;
    let count = result.into_typed::<u64>()?;
    assert!(count >= 1, "Expected at least 1 retry policy, got {count}");

    executor.check_oplog_is_queryable(&agent_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn remove_retry_policy_is_persisted_to_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let parsed_agent_id = agent_id!("GolemHostApi", "remove-retry-oplog");
    let agent_id = executor
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "set_simple_count_retry_policy",
            data_value!("removable".to_string(), 5u32, 3u32),
        )
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "has_retry_policy",
            data_value!("removable".to_string()),
        )
        .await?;
    assert!(result.into_typed::<bool>()?);

    executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "remove_named_retry_policy",
            data_value!("removable".to_string()),
        )
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "has_retry_policy",
            data_value!("removable".to_string()),
        )
        .await?;
    assert!(!result.into_typed::<bool>()?);

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let has_remove = oplog
        .iter()
        .any(|e| matches!(&e.entry, PublicOplogEntry::RemoveRetryPolicy(_)));
    assert!(has_remove, "Expected RemoveRetryPolicy oplog entry");

    executor.check_oplog_is_queryable(&agent_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn retry_policy_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let parsed_agent_id = agent_id!("GolemHostApi", "restart-retry");

    let agent_id = executor
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "set_simple_count_retry_policy",
            data_value!("persistent".to_string(), 10u32, 7u32),
        )
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "has_retry_policy",
            data_value!("persistent".to_string()),
        )
        .await?;
    assert!(result.into_typed::<bool>()?);

    drop(executor);

    // Restart executor with the same context — component store persists
    let executor = start(deps, &context).await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "has_retry_policy",
            data_value!("persistent".to_string()),
        )
        .await?;
    assert!(
        result.into_typed::<bool>()?,
        "Retry policy should survive restart via oplog replay"
    );

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "list_retry_policy_names",
            data_value!(),
        )
        .await?;
    let names = result.into_return_value().unwrap();
    match &names {
        SchemaValue::List { elements: items } => {
            let name_strings: Vec<&str> = items
                .iter()
                .filter_map(|v| match v {
                    SchemaValue::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            assert!(
                name_strings.contains(&"persistent"),
                "Expected 'persistent' in policy names, got {name_strings:?}"
            );
        }
        other => panic!("Expected List return value, got {other:?}"),
    }

    executor.check_oplog_is_queryable(&agent_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn get_missing_retry_policy_returns_false(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let parsed_agent_id = agent_id!("GolemHostApi", "missing-retry");
    let agent_id = executor
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "has_retry_policy",
            data_value!("nonexistent".to_string()),
        )
        .await?;
    assert!(!result.into_typed::<bool>()?);

    executor.check_oplog_is_queryable(&agent_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn list_retry_policy_names_returns_all(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let parsed_agent_id = agent_id!("GolemHostApi", "list-retry-names");
    let agent_id = executor
        .start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    for (name, priority, max_retries) in [("zebra", 1u32, 1u32), ("alpha", 2, 2), ("middle", 3, 3)]
    {
        executor
            .invoke_and_await_agent(
                &component,
                &parsed_agent_id,
                "set_simple_count_retry_policy",
                data_value!(name.to_string(), priority, max_retries),
            )
            .await?;
    }

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parsed_agent_id,
            "list_retry_policy_names",
            data_value!(),
        )
        .await?;
    let names = result.into_return_value().unwrap();
    match &names {
        SchemaValue::List { elements: items } => {
            let name_strings: Vec<&str> = items
                .iter()
                .filter_map(|v| match v {
                    SchemaValue::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            assert!(
                name_strings.contains(&"zebra"),
                "Expected 'zebra' in {name_strings:?}"
            );
            assert!(
                name_strings.contains(&"alpha"),
                "Expected 'alpha' in {name_strings:?}"
            );
            assert!(
                name_strings.contains(&"middle"),
                "Expected 'middle' in {name_strings:?}"
            );
        }
        other => panic!("Expected List return value, got {other:?}"),
    }

    executor.check_oplog_is_queryable(&agent_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn golem_rust_set_retry_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_id!("GolemHostApi", "set-retry-policy-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let mut _log_output_guards = Vec::new();
    _log_output_guards.push(executor.log_output_scoped(&worker_id).await?);

    let start = SystemTime::now();
    let result1 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "fail_with_custom_max_retries",
            data_value!(2u64),
        )
        .await;
    let elapsed = start.elapsed().unwrap();

    let result2 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "fail_with_custom_max_retries",
            data_value!(1u64),
        )
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(elapsed < Duration::from_secs(3)); // 2 retry attempts, 1s delay
    assert!(result1.is_err());
    assert!(result2.is_err());
    let result1_err = format!("{}", result1.unwrap_err());
    assert!(
        result1_err.contains("error while executing at wasm backtrace:")
            || result1_err.contains("Invocation failed"),
        "Unexpected error: {result1_err}"
    );
    let result2_err = format!("{}", result2.unwrap_err());
    assert!(
        result2_err.contains("Previous invocation failed")
            || result2_err.contains("error while executing at wasm backtrace:"),
        "Unexpected error: {result2_err}"
    );

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn guest_and_explicit_host_traps_after_an_effect_are_permanent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::AgentStatus;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let effects = Arc::new(AtomicUsize::new(0));
    let observed = effects.clone();
    let router = axum::Router::new().route(
        "/effect",
        axum::routing::post(move || {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                "recorded effect"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let authority = format!("localhost:{}", listener.local_addr()?.port());
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    for (expected_effects, via_host) in [(1, false), (2, true)] {
        let parsed_agent_id = agent_id!("GolemHostApi", format!("trap-after-effect-{via_host}"));
        let worker_id = executor
            .start_agent(&component.id, parsed_agent_id.clone())
            .await?;
        executor
            .invoke_and_await_agent(
                &component,
                &parsed_agent_id,
                "set_simple_count_retry_policy",
                data_value!("retry-everything".to_string(), 0u32, 3u32),
            )
            .await?;
        let error = executor
            .invoke_and_await_agent(
                &component,
                &parsed_agent_id,
                "trap_after_recorded_effect",
                data_value!(authority.clone(), via_host),
            )
            .await
            .expect_err("a trap must not return to the guest");
        assert!(
            error.to_string().contains("terminal compensation failure"),
            "the caller must receive the original trap reason: {error}"
        );
        executor
            .wait_for_status(&worker_id, AgentStatus::Failed, Duration::from_secs(5))
            .await?;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let failures: Vec<_> = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Error(params) => Some(params),
                _ => None,
            })
            .collect();
        assert_eq!(
            failures.len(),
            1,
            "only the terminal failure is recorded, not retry errors"
        );
        assert!(
            failures[0].retry_policy_state.is_none(),
            "a deterministic trap must bypass the catch-all policy"
        );
        assert!(
            oplog
                .iter()
                .all(|entry| !matches!(entry.entry, PublicOplogEntry::Jump(_)))
        );
        assert_eq!(
            effects.load(Ordering::SeqCst),
            expected_effects,
            "the recorded side effect must not execute again"
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::Start(params) if params.function_name == "http::client::send"
                ))
                .count(),
            1,
            "the invocation must not append another send"
        );
        executor.check_oplog_is_queryable(&worker_id).await?;
    }
    server.abort();
    Ok(())
}
