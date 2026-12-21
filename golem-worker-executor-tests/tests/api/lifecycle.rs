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

use super::support::wait_until_unloaded;
use super::*;
use futures::StreamExt;
use golem_common::model::oplog::PublicAgentInvocation;
use golem_common::schema::IntoSchema;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, poll_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use redis::aio::MultiplexedConnection;
use test_r::{test, timeout};
use tokio_stream::wrappers::UnboundedReceiverStream;

/// How long a test waits for a status or a load state that the agent reaches soon after the
/// test acts, and for the service graph of a dropped executor to be released.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a test checks again whether the service graph of a dropped executor is released.
const RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long a test lets a long-running invocation run before it simulates a crash.
const RUN_BEFORE_CRASH: Duration = Duration::from_secs(5);

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn dropping_executor_releases_services(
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
    let counter_id = agent_key!("Counter", "release-services");
    executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    let leak_detector = executor.leak_detector();

    // Verify the sentinel is alive while the executor is running
    assert!(
        leak_detector.upgrade().is_some(),
        "Leak sentinel should be alive while executor is running"
    );

    drop(executor);

    poll_until(
        STATUS_TIMEOUT,
        RELEASE_POLL_INTERVAL,
        "the service graph to be released",
        || async {
            Ok(if leak_detector.upgrade().is_some() {
                Err("the leak sentinel is alive".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await
    .expect("Service graph leaked after dropping an executor with a cached agent");

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn interruption(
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
    let agent_id = agent_key!("Clocks", "interruption-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warmup: ensure the agent constructor has completed before we invoke the
    // long-running function we intend to interrupt.
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "interruption",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    executor.interrupt(&worker_id).await?;
    let result = fiber.await?;

    drop(executor);

    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(
        err_msg.contains("Interrupted via the Golem API"),
        "expected the interrupt error, got: {err_msg}"
    );
    Ok(())
}

/// A guest invocation exceeding the configured `limits.max_invocation_duration` is aborted and
/// fails like a trap: no invocation-finished marker is written and normal retry handling
/// applies. With a single-attempt retry policy the worker ends up `Failed` and the awaiting
/// client observes the timeout error.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn max_invocation_duration_aborts_long_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_invocation_duration = Some(Duration::from_secs(2));
            config.retry = RetryConfig {
                max_attempts: 1,
                min_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(10),
                multiplier: 1.0,
                max_jitter_factor: None,
            };
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "max-invocation-duration-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // An invocation well under the limit succeeds normally.
    executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await?;

    // `interruption` sleeps for ~10 seconds in 100ms steps, well over the 2s limit.
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "interruption", data_value!())
        .await;

    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(
        err_msg.contains("maximum invocation duration"),
        "Expected the max invocation duration error, got: {err_msg}"
    );

    executor
        .wait_for_status(&worker_id, AgentStatus::Failed, STATUS_TIMEOUT)
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn simulated_crash(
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
    let agent_id = agent_key!("Clocks", "simulated-crash-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let mut rx = executor.capture_output(&worker_id).await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "interruption",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    tokio::time::sleep(RUN_BEFORE_CRASH).await;

    let _ = executor.simulated_crash(&worker_id).await;
    let result = fiber.await?;

    let mut events = vec![];
    rx.recv_many(&mut events, 100).await;
    drop(executor);

    assert!(
        result.is_ok(),
        "Expected successful result after simulated crash recovery, got: {:?}",
        result.err()
    );
    assert_eq!(
        stdout_events(events.into_iter()),
        vec!["Starting interruption test\n"]
    );
    Ok(())
}

/// A line of the cart that `Repository.list` in the `agent_counters` component returns.
#[derive(IntoSchema)]
struct CartItem {
    product_id: String,
    name: String,
    quantity: u64,
}

impl CartItem {
    fn new(product_id: &str, name: &str, quantity: u64) -> Self {
        Self {
            product_id: product_id.to_string(),
            name: name.to_string(),
            quantity,
        }
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn shopping_cart_example(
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

    let repo_id = agent_key!("Repository", "test-repo");
    let worker_id = executor.start_agent(&component.id, repo_id.clone()).await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1000", "Golem T-Shirt M"),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1001", "Golem Cloud Subscription 1y"),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1002", "Mud Golem"),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &repo_id,
            "add",
            data_value!("G1002", "Mud Golem"),
        )
        .await?;

    let contents = executor
        .invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let contents_value = contents
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        contents_value,
        vec![
            CartItem::new("G1000", "Golem T-Shirt M", 1),
            CartItem::new("G1001", "Golem Cloud Subscription 1y", 1),
            CartItem::new("G1002", "Mud Golem", 2),
        ]
        .to_value()
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn dynamic_worker_creation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Environment", "dynamic-worker-creation-1");

    let args = executor
        .invoke_and_await_agent(&component, &agent_id, "get_arguments", data_value!())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;

    let env = executor
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?;

    let agent_key = agent_id.to_string();
    let worker_agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent_id)
        .agent_id
        .to_string();
    assert_eq!(args, Ok(vec![component.component_name.to_string()]));
    assert_eq!(
        env,
        Ok(vec![
            ("GOLEM_AGENT_ID".to_string(), worker_agent_id),
            ("GOLEM_AGENT_KEY".to_string(), agent_key),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "Environment".to_string()),
        ])
    );
    Ok(())
}

fn get_env_result_from_value(env: SchemaValue) -> HashMap<String, String> {
    match env {
        SchemaValue::Result(ResultValuePayload::Ok { value: Some(inner) }) => match *inner {
            SchemaValue::List { elements: items } => {
                let pairs = items
                    .into_iter()
                    .filter_map(|item| match item {
                        SchemaValue::Tuple { elements: values } if values.len() == 2 => {
                            let mut iter = values.into_iter();
                            match (iter.next(), iter.next()) {
                                (
                                    Some(SchemaValue::String(key)),
                                    Some(SchemaValue::String(value)),
                                ) => Some((key, value)),
                                _ => None,
                            }
                        }
                        _ => None,
                    })
                    .collect::<Vec<(String, String)>>();
                HashMap::from_iter(pairs)
            }
            _ => panic!("Unexpected result value"),
        },
        _ => panic!("Unexpected result value"),
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ephemeral_worker_creation_with_name_is_not_persistent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("EphemeralCounter", "test");

    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;

    drop(executor);

    assert_eq!(result, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn component_env_variables(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("Environment", vec![("FOO".to_string(), "bar".to_string())])
        .store()
        .await?;

    let agent_id = agent_key!("Environment", "component-env-variables-1");
    let agent_key = agent_id.to_string();
    let worker_agent_id = crate::agent::keyed_agent_id(component.environment_id, &agent_id)
        .agent_id
        .to_string();

    let env = executor
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?;

    assert_eq!(
        env,
        Ok(vec![
            ("FOO".to_string(), "bar".to_string()),
            ("GOLEM_AGENT_ID".to_string(), worker_agent_id),
            ("GOLEM_AGENT_KEY".to_string(), agent_key),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "Environment".to_string()),
        ])
    );

    Ok(())
}

/// The agent-type env and the create env cannot set the variables that Golem sets, but
/// `GOLEM_WORKER_NAME` and `GOLEM_COMPONENT_ID` are ordinary variables.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn an_env_cannot_override_the_variables_that_golem_sets(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env(
            "Environment",
            vec![
                ("GOLEM_WORKER_NAME".to_string(), "from-type-env".to_string()),
                ("GOLEM_AGENT_ID".to_string(), "forged".to_string()),
                ("GOLEM_AGENT_TYPE".to_string(), "forged".to_string()),
            ],
        )
        .store()
        .await?;

    let key = agent_key!("Environment", "env-cannot-override-golem-variables");
    let agent_id = executor
        .start_agent_with(
            &component.id,
            key.clone(),
            HashMap::from([
                (
                    "GOLEM_COMPONENT_ID".to_string(),
                    "from-create-env".to_string(),
                ),
                ("GOLEM_AGENT_KEY".to_string(), "forged".to_string()),
                ("GOLEM_COMPONENT_REVISION".to_string(), "forged".to_string()),
            ]),
            Vec::<AgentConfigEntryDto>::new(),
        )
        .await?;
    assert_eq!(
        agent_id,
        crate::agent::keyed_agent_id(component.environment_id, &key)
    );

    let mut env = executor
        .invoke_and_await_agent(&component, &key, "get_environment", data_value!())
        .await?
        .into_typed::<Result<Vec<(String, String)>, String>>()?
        .map_err(anyhow::Error::msg)?;
    env.sort();

    assert_eq!(
        env,
        vec![
            ("GOLEM_AGENT_ID".to_string(), agent_id.agent_id.to_string()),
            ("GOLEM_AGENT_KEY".to_string(), key.to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "Environment".to_string()),
            (
                "GOLEM_COMPONENT_ID".to_string(),
                "from-create-env".to_string()
            ),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
            ("GOLEM_WORKER_NAME".to_string(), "from-type-env".to_string()),
        ]
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn component_env_variables_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("Environment", vec![("FOO".to_string(), "bar".to_string())])
        .store()
        .await?;

    let agent_id = agent_key!("Environment", "component-env-variables-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Worker metadata env contains only per-worker overrides — agent-type defaults
    // (FOO=bar is set on the component, not passed as a per-worker override) are
    // not stored in the worker record; they are applied at runtime in get_environment.
    let AgentMetadataDto { mut env, .. } = executor.get_worker_metadata(&worker_id).await?;
    env.retain(|k, _| k == "FOO");
    assert_eq!(env, HashMap::new());

    let updated_component = executor
        .update_component_with_env(
            &component.id,
            "Environment",
            "golem_it_host_api_tests_release",
            &[("BAR".to_string(), "baz".to_string())],
        )
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    let env = executor
        .invoke_and_await_agent(&component, &agent_id, "get_environment", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let env = get_env_result_from_value(env);

    // Rust initializes libc's environment cache during agent initialization. Replaying
    // that initialization restores its recorded values, even after a component update.
    assert_eq!(env.get("FOO"), Some(&"bar".to_string()));
    assert_eq!(env.get("BAR"), None);
    assert_eq!(
        env.get("GOLEM_AGENT_ID"),
        Some(&worker_id.agent_id.to_string())
    );

    let fresh_agent = agent_key!("Environment", "component-env-variables-2");
    let fresh_agent_id = executor
        .start_agent(&updated_component.id, fresh_agent.clone())
        .await?;
    let fresh_env = executor
        .invoke_and_await_agent(
            &updated_component,
            &fresh_agent,
            "get_environment",
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let fresh_env = get_env_result_from_value(fresh_env);
    assert_eq!(fresh_env.get("FOO"), None);
    assert_eq!(fresh_env.get("BAR"), Some(&"baz".to_string()));
    assert_eq!(
        fresh_env.get("GOLEM_AGENT_ID"),
        Some(&fresh_agent_id.agent_id.to_string())
    );
    assert_eq!(
        fresh_env.get("GOLEM_AGENT_KEY"),
        Some(&fresh_agent.to_string())
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn component_env_and_worker_env_priority(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .with_env("Environment", vec![("FOO".to_string(), "bar".to_string())])
        .store()
        .await?;

    let agent_id = agent_key!("Environment", "component-env-variables-1");
    let worker_env = HashMap::from_iter(vec![("FOO".to_string(), "baz".to_string())]);

    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), worker_env, Vec::new())
        .await?;

    let AgentMetadataDto { mut env, .. } = executor.get_worker_metadata(&worker_id).await?;
    env.retain(|k, _| k == "FOO");

    assert_eq!(
        env,
        HashMap::from_iter(vec![("FOO".to_string(), "baz".to_string())])
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn cold_existing_only_acquisition_preserves_persisted_identity_without_starting(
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
    let agent_id = agent_key!("InstantiationGrowthCounter", "cold-existing-only");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("ACQUISITION_TEST".to_string(), "preserved".to_string())]),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();
    let (mut rx, abort_capture) = executor.capture_output_with_termination(&worker_id).await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "delayed_increment",
            data_value!(30_000u64),
        )
        .await?;
    within(STATUS_TIMEOUT, "delayed_increment to start", async {
        while let Some(Some(event)) = rx.recv().await {
            if matches!(
                event.event,
                Some(log_event::Event::InvocationStarted(ref started))
                    if started.function == "delayed_increment"
            ) {
                return Ok(());
            }
        }
        Err(anyhow!("Log stream ended before delayed_increment started"))
    })
    .await??;
    let _ = abort_capture.send(());
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;
    executor.interrupt(&worker_id).await?;
    wait_until_unloaded(&executor, &owned_agent_id, STATUS_TIMEOUT).await?;

    let before = executor.get_worker_metadata(&worker_id).await?;
    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(!executor.worker_is_cached(&owned_agent_id).await);

    // Interrupting an already-interrupted worker is a no-op after acquisition. It exercises the
    // cold existing-only constructor without starting a guest generation.
    executor.interrupt(&worker_id).await?;
    let after = executor.get_worker_metadata(&worker_id).await?;
    assert!(executor.worker_is_cached(&owned_agent_id).await);
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);
    assert_eq!(after.component_revision, before.component_revision);
    assert_eq!(after.env, before.env);
    assert_eq!(after.config, before.config);
    assert_eq!(after.fingerprint, before.fingerprint);
    assert_eq!(after.status, AgentStatus::Interrupted);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn existing_only_hydration_repairs_initialization_after_create_only_crash(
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
    let counter_id = agent_key!("Counter", "existing-only-initialization-repair");
    let worker_id = crate::agent::keyed_agent_id(component.environment_id, &counter_id);
    let mut gate = executor
        .gate_next_agent_initialization_enqueue(&worker_id.agent_id)
        .await;

    let starting_executor = executor.clone();
    let component_id = component.id;
    let starting_counter_id = counter_id.clone();
    let starting = tokio::spawn(async move {
        starting_executor
            .start_agent(&component_id, starting_counter_id)
            .await
    });
    gate.entered().await;
    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    drop(gate);
    let executor = executor.restart(Teardown::Drop).await?;
    executor.interrupt(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 1);

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let initialization_count = entries.count_of(|entry| {
        matches!(
            entry,
            PublicOplogEntry::PendingAgentInvocation(params)
                if matches!(
                    params.invocation,
                    PublicAgentInvocation::AgentInitialization(_)
                )
        )
    });
    assert_eq!(
        initialization_count, 1,
        "the hydration must enqueue the initialization once"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn recovering_an_old_worker_after_updating_a_component(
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

    let counter_id = agent_key!("Counter", "recover-test");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r1 = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Updating the component with an incompatible new version
    executor
        .update_component(&component.id, "golem_it_agent_rpc")
        .await?;

    // Creating a new worker of the updated component and call it
    let new_agent_id = agent_key!("SimpleChildAgent", "recover-test-new");
    let _worker_id2 = executor
        .start_agent(&component.id, new_agent_id.clone())
        .await?;

    let r2 = executor
        .invoke_and_await_agent(&component, &new_agent_id, "value", data_value!())
        .await?;

    // Restarting the server to force worker recovery
    let executor = executor.restart(Teardown::Drop).await?;

    // Call the first worker again to check if it is still working. The updated component no
    // longer implements `Counter`, so its key does not resolve, but its ID still reaches it.
    let r3 = executor
        .invoke_and_await_agent_by_id(&component, &worker_id, None, "increment", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    executor.delete_worker(&worker_id).await?;
    assert!(
        executor
            .get_worker_metadata_opt(&worker_id)
            .await?
            .is_none()
    );
    drop(executor);

    assert_eq!(r1.into_typed::<u32>()?, 1);
    assert_eq!(r2.into_typed::<f64>()?, 1.0);
    assert_eq!(r3.into_typed::<u32>()?, 2);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn trying_to_use_a_wasm_that_wasmtime_cannot_load_provides_good_error_message(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // case: WASM can be parsed, but wasmtime does not support it
    let blob_dir = tempfile::tempdir()?;
    let executor = start_with_overrides(
        deps,
        &context,
        isolated_compilation_cache(blob_dir.path().to_path_buf()),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let target_dir = deps.component_service_directory.clone();
    let component_path = target_dir.join(format!("wasms/{}-0.wasm", component.id));

    let span = Span::current();
    tokio::task::spawn_blocking(move || {
        let _enter = span.enter();

        let mut file = std::fs::File::options()
            .write(true)
            .truncate(false)
            .open(&component_path)
            .expect("Failed to open component file");
        file.write_at(&[1, 2, 3, 4], 0)
            .expect("Failed to write to component file");
        file.flush().expect("Failed to flush component file");
    })
    .await
    .unwrap();

    let agent_id = agent_key!("Clocks", "bad-wasm-1");
    let result = executor.try_start_agent(&component.id, agent_id).await?;

    let Err(WorkerExecutorError::ComponentParseFailed {
        component_id,
        component_revision,
        reason,
    }) = result
    else {
        panic!("Expected ComponentParseFailed, got {:?}", result)
    };
    assert_eq!(component_id, component.id);
    assert_eq!(component_revision, ComponentRevision::INITIAL);
    assert_eq!(reason, "failed to parse WebAssembly module");
    Ok(())
}

// These tests corrupt Wasm and must not read or remove an artifact shared with another test.
fn isolated_compilation_cache(root: std::path::PathBuf) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.blob_storage =
                BlobStorageConfig::LocalFileSystem(LocalFileSystemBlobStorageConfig {
                    root: root.clone(),
                });
        })),
        ..Default::default()
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn trying_to_use_a_wasm_that_wasmtime_cannot_load_provides_good_error_message_after_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let blob_dir = tempfile::tempdir()?;
    let overrides = isolated_compilation_cache(blob_dir.path().to_path_buf());
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clocks", "bad-wasm-2");
    let worker_id = executor
        .try_start_agent(&component.id, agent_id.clone())
        .await??;

    // worker is idle. if we restart the server, it will get recovered
    drop(executor);

    // corrupting the uploaded WASM
    let component_path = deps
        .component_service_directory
        .join(format!("wasms/{}-0.wasm", component.id));
    let engine = wasmtime::Engine::new(
        &golem_common::wasmtime_config::create_wasmtime_config_with_fs_cache(),
    )?;
    let artifact_fingerprint =
        golem_common::wasmtime_config::wasmtime_artifact_fingerprint(&engine);
    let compiled_component_path =
        DefaultCompiledComponentService::key(component.wasm_hash, &artifact_fingerprint);

    let span = Span::current();
    tokio::task::spawn_blocking(move || {
        let _enter = span.enter();
        debug!("Corrupting {:?}", component_path);
        let mut file = std::fs::File::options()
            .write(true)
            .truncate(false)
            .open(&component_path)
            .expect("Failed to open component file");
        file.write_at(&[1, 2, 3, 4], 0)
            .expect("Failed to write to component file");
        file.flush().expect("Failed to flush component file");
    })
    .await
    .unwrap();

    debug!("Deleting {:?}", compiled_component_path);
    FileSystemBlobStorage::new(blob_dir.path())
        .await?
        .delete(
            "test",
            "delete-compiled-component",
            BlobStorageNamespace::CompilationCache,
            compiled_component_path.as_ref(),
        )
        .await
        .expect("Failed to delete compiled component");

    let executor = start_with_overrides(deps, &context, overrides).await?;

    debug!("Trying to invoke recovered worker");

    // trying to invoke the previously created worker
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "sleep_for", data_value!(0.0f64))
        .await;

    let err = result.expect_err("Expected ComponentParseFailed error");
    let err_msg = format!("{err}");
    assert!(
        err_msg.contains("failed to parse WebAssembly module"),
        "Expected ComponentParseFailed error, got: {err_msg}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn counter_resource_test_1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCounter", "counter1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "inc_by", data_value!(5u64))
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?;

    let result_value = result.into_typed::<u64>()?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(result_value, 5);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reconstruct_interrupted_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = durable_storage.start(deps, &context, None).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("Clocks", "interruption-2");
    let warmup_key = IdempotencyKey::fresh();
    let interrupted_key = IdempotencyKey::fresh();
    let fresh_key = IdempotencyKey::fresh();
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warmup: ensure the agent constructor has completed before we invoke the
    // long-running function we intend to interrupt.
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &warmup_key,
            "sleep_for",
            data_value!(0.0f64),
        )
        .await?;

    let output = UnboundedReceiverStream::new(executor.capture_output(&worker_id).await?);
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation_key = interrupted_key.clone();
    let fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent_with_key(
                    &component_clone,
                    &agent_id_clone,
                    &invocation_key,
                    "interruption",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    assert!(
        within(
            SETTLE_TIMEOUT,
            "the interrupted method to print its first line",
            output.any(|event| futures::future::ready(stdout_event_matching(
                &event,
                "Starting interruption test\n"
            )))
        )
        .await?,
        "the interrupted method must enter the guest before the interrupt"
    );

    executor.interrupt(&worker_id).await?;
    let result = fiber.await?;

    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let expected_keys = [
        constructor_key(&before),
        executor
            .external_invocation_key(&worker_id.agent_id, &warmup_key, "sleep_for")
            .await?,
        executor
            .external_invocation_key(&worker_id.agent_id, &interrupted_key, "interruption")
            .await?,
        executor
            .external_invocation_key(&worker_id.agent_id, &fresh_key, "sleep_for")
            .await?,
    ];
    executor.shutdown_and_wait_for_invocation_loops().await?;
    executor.remove_cached_status(&worker_id.agent_id).await?;
    drop(executor);
    let executor = durable_storage.start(deps, &context, None).await?;

    let status = executor.get_worker_metadata(&worker_id).await?.status;

    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(
        err_msg.contains("Interrupted via the Golem API"),
        "expected the interrupt error, got: {err_msg}"
    );
    assert_eq!(status, AgentStatus::Interrupted);

    let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(after, before);

    executor.resume(&worker_id, false).await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let completed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &interrupted_key,
            "interruption",
            data_value!(),
        )
        .await?;
    assert_eq!(completed.into_typed::<String>()?, "done");
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &fresh_key,
            "sleep_for",
            data_value!(0.0f64),
        )
        .await?;
    let recovered = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_settled_history(&recovered, &expected_keys);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn losing_redis_ends_cached_sessions_but_preserves_agent_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = durable_storage.start_with_cache(deps, &context).await?;
    let server = HeldPostServer::start().await?;
    let agent = create_cache_loss_agent(&executor, &context, host_api_tests, server.port).await?;
    let sign_in = CacheLossSignIn::sign_in(deps, &context, agent.component.id).await?;

    let mut redis =
        lose_the_cache_during_a_request(&executor, deps, &context, &agent, &server, &sign_in)
            .await?;

    cache_loss_before_restart(executor, &agent).await?;
    let redis_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{}*", context.redis_prefix()))
        .query_async(&mut redis)
        .await?;
    if !redis_keys.is_empty() {
        let _: u64 = redis::cmd("DEL")
            .arg(redis_keys)
            .query_async(&mut redis)
            .await?;
    }
    let executor = durable_storage.start_with_cache(deps, &context).await?;
    cache_loss_after_restart(&executor, &agent).await?;
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        1,
        "the restart must not repeat the held request"
    );
    Ok(())
}

/// A `/post-example` endpoint that counts its requests and holds each one until the test
/// releases it.
struct HeldPostServer {
    port: u16,
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
    requests: Arc<AtomicUsize>,
    _task: AbortOnDropHandle<()>,
}

impl HeldPostServer {
    async fn start() -> anyhow::Result<Self> {
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let task = AbortOnDropHandle::new(tokio::spawn({
            let entered = entered.clone();
            let release = release.clone();
            let requests = requests.clone();
            async move {
                let route = Router::new().route(
                    "/post-example",
                    axum::routing::post(move || {
                        let entered = entered.clone();
                        let release = release.clone();
                        let requests = requests.clone();
                        async move {
                            requests.fetch_add(1, Ordering::SeqCst);
                            entered.add_permits(1);
                            release.acquire().await.unwrap().forget();
                            axum::Json(serde_json::json!({
                                "percentage": 17.5,
                                "message": "cache loss did not interrupt the request"
                            }))
                        }
                    }),
                );
                axum::serve(listener, route).await.unwrap();
            }
        }));
        Ok(Self {
            port,
            entered,
            release,
            requests,
            _task: task,
        })
    }
}

/// Creates the `GolemWasiHttp` agent that calls `port`, runs its first `increment`, and names the
/// invocations of the test.
async fn create_cache_loss_agent(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    host_api_tests: &PrecompiledComponent,
    port: u16,
) -> anyhow::Result<CacheLossAgent> {
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemWasiHttp", "cache-loss");
    let keys = [(); 6].map(|()| IdempotencyKey::fresh());
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &keys[0],
            "increment",
            data_value!(),
        )
        .await?;
    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let expected_keys = futures::future::try_join_all(
        keys.iter()
            .zip([
                "increment",
                "run",
                "get_count",
                "get_count",
                "increment",
                "get_count",
            ])
            .map(|(key, method)| {
                executor.external_invocation_key(&worker_id.agent_id, key, method)
            }),
    )
    .await?;
    let expected_keys = expected_keys
        .into_iter()
        .chain([constructor_key(&before)])
        .collect::<Box<[_]>>();
    Ok(CacheLossAgent {
        component,
        agent_id,
        worker_id,
        keys,
        expected_keys,
    })
}

/// A browser session of a route that the OIDC fixture protects, with its sessions in the Redis
/// cache of the test.
struct CacheLossSignIn {
    oidc: OidcFixture,
    protected_route: ResolvedRouteEntry,
    handler: OidcHandler,
    cookie: String,
}

impl CacheLossSignIn {
    /// Signs in to the protected route and checks that the session cookie authenticates.
    async fn sign_in(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        component_id: ComponentId,
    ) -> anyhow::Result<Self> {
        let redis_pool = RedisPool::configured(&RedisConfig {
            host: deps.redis.public_host(),
            port: deps.redis.public_port(),
            key_prefix: context.redis_prefix(),
            ..Default::default()
        })
        .await?;
        let oidc = OidcFixture::start().await?;
        let scheme = Arc::new(SecuritySchemeDetails {
            id: SecuritySchemeId::new(),
            revision: SecuritySchemeRevision::INITIAL,
            name: SecuritySchemeName("cache-loss-sign-in".into()),
            provider_type: Provider::custom("fixture".into(), oidc.issuer.to_string())
                .map_err(anyhow::Error::msg)?,
            client_id: ClientId::new("fixture-client".into()),
            client_secret: ClientSecret::new("fixture-secret".into()),
            redirect_url: RedirectUrl::new("http://cache-loss.example.com/oidc/callback".into())?,
            scopes: vec![Scope::new("email".into())],
            login: SecuritySchemeLogin::Cookie(golem_schema::Empty {}),
        });
        let protected_route = ResolvedRouteEntry {
            domain: Domain("cache-loss.example.com".into()),
            public_scheme: "http".into(),
            public_authority: "cache-loss.example.com".into(),
            route: Arc::new(RichCompiledRoute {
                account_id: AccountId::new(),
                account_email: AccountEmail::new("owner@example.com"),
                environment_id: context.default_environment_id,
                deployment_revision: DeploymentRevision::INITIAL,
                route_id: 1,
                route_match: golem_common::model::agent::HttpMethod::Method(
                    golem_schema::http::HttpMethod::Get(Default::default()),
                )
                .into(),
                path: vec![PathSegment::Literal {
                    value: "protected".into(),
                }],
                behavior: RichRouteBehaviour::WebhookCallback(WebhookCallbackBehaviour {
                    component_id,
                }),
                security: RichRouteSecurity::SecurityScheme(RichSecuritySchemeRouteSecurity {
                    security_scheme: scheme.clone(),
                }),
                cors: CorsOptions {
                    allowed_patterns: Vec::new(),
                },
            }),
            captured_path_parameters: Vec::new(),
            request_target: golem_schema::http::HttpRequestTarget::parse("/protected")
                .map_err(anyhow::Error::msg)?,
            openapi_inputs: None,
        };
        let handler = OidcHandler::new(
            Arc::new(RedisSessionStore::new(
                redis_pool.clone(),
                Expiration::EX(300),
            )),
            Arc::new(DefaultIdentityProvider),
        );
        let mut unauthenticated =
            RichRequest::new(poem::Request::builder().uri_str("/protected").finish());
        let redirect = handler
            .apply_oidc_incoming_middleware(&mut unauthenticated, &protected_route)
            .await?
            .expect("a protected route must require sign-in");
        assert!(unauthenticated.authenticated_session().is_none());
        assert_eq!(redirect.status, http::StatusCode::FOUND);
        let provider = OidcFixture::client_without_redirects()
            .get(redirect.headers[http::header::LOCATION].to_str()?)
            .send()
            .await?;
        let callback_url = url::Url::parse(provider.headers()[http::header::LOCATION].to_str()?)?;
        let mut callback = RichRequest::new(
            poem::Request::builder()
                .uri_str(format!(
                    "{}?{}",
                    callback_url.path(),
                    callback_url.query().unwrap()
                ))
                .finish(),
        );
        let callback = handler
            .handle_oidc_callback_behaviour(&mut callback, &protected_route, &scheme)
            .await?;
        assert_eq!(callback.status, http::StatusCode::FOUND);
        let cookie = callback.headers[http::header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .expect("sign-in cookie")
            .to_string();
        let sign_in = Self {
            oidc,
            protected_route,
            handler,
            cookie,
        };
        let mut authenticated = sign_in.request();
        assert!(
            sign_in
                .handler
                .apply_oidc_incoming_middleware(&mut authenticated, &sign_in.protected_route)
                .await?
                .is_none()
        );
        assert_eq!(
            authenticated.authenticated_session().unwrap().subject,
            "fixture-user"
        );
        Ok(sign_in)
    }

    /// A request to the protected route with the session cookie.
    fn request(&self) -> RichRequest {
        RichRequest::new(
            poem::Request::builder()
                .uri_str("/protected")
                .header(http::header::COOKIE, self.cookie.as_str())
                .finish(),
        )
    }
}

/// Deletes every Redis key of the test while the agent's `run` is held in its HTTP request, then
/// checks that the sign-in session is lost and that `run` still completes with one request.
/// Returns the Redis connection it used.
async fn lose_the_cache_during_a_request(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    agent: &CacheLossAgent,
    server: &HeldPostServer,
    sign_in: &CacheLossSignIn,
) -> anyhow::Result<MultiplexedConnection> {
    let invocation = AbortOnDropHandle::new(tokio::spawn({
        let executor = executor.clone();
        let component = agent.component.clone();
        let agent_id = agent.agent_id.clone();
        let key = agent.keys[1].clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &agent_id, &key, "run", data_value!())
                .await
        }
    }));
    within(
        SETTLE_TIMEOUT,
        "the run invocation to send its HTTP request",
        server.entered.acquire(),
    )
    .await??
    .forget();

    let mut redis = deps.redis.get_async_connection(0).await;
    let redis_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{}*", context.redis_prefix()))
        .query_async(&mut redis)
        .await?;
    assert!(!redis_keys.is_empty());
    let removed: u64 = redis::cmd("DEL")
        .arg(redis_keys)
        .query_async(&mut redis)
        .await?;
    assert!(removed > 0);
    let mut expired = sign_in.request();
    let sign_in_again = sign_in
        .handler
        .apply_oidc_incoming_middleware(&mut expired, &sign_in.protected_route)
        .await?
        .expect("the lost sign-in session must not authenticate the cookie");
    assert_eq!(sign_in_again.status, http::StatusCode::FOUND);
    assert!(expired.authenticated_session().is_none());
    let sign_in_url = url::Url::parse(sign_in_again.headers[http::header::LOCATION].to_str()?)?;
    assert_eq!(sign_in_url.origin(), sign_in.oidc.issuer.origin());
    assert_eq!(sign_in_url.path(), "/authorize");

    server.release.add_permits(1);
    invocation.await??;
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    Ok(redis)
}

struct CacheLossAgent {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    keys: [IdempotencyKey; 6],
    expected_keys: Box<[InvocationId]>,
}

async fn cache_loss_before_restart(
    executor: TestWorkerExecutor,
    agent: &CacheLossAgent,
) -> anyhow::Result<()> {
    let count = executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[2],
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 1);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    Ok(())
}

async fn cache_loss_after_restart(
    executor: &TestWorkerExecutor,
    agent: &CacheLossAgent,
) -> anyhow::Result<()> {
    let count = executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[3],
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 1);
    executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[4],
            "increment",
            data_value!(),
        )
        .await?;
    let count = executor
        .invoke_and_await_agent_with_key(
            &agent.component,
            &agent.agent_id,
            &agent.keys[5],
            "get_count",
            data_value!(),
        )
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 2);
    let entries = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_settled_history(&entries, &agent.expected_keys);
    Ok(())
}
