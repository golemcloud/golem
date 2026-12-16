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
use anyhow::Context;
use axum::Router;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::{delete, get};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{AgentError, OplogEntry, OplogIndex, PublicOplogEntryWithIndex};
use golem_common::model::{IdempotencyKey, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{LogOutputGuard, SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use pretty_assertions::{assert_eq, assert_ne};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;
use tracing::{debug, instrument};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const HTTP_SEND: &str = "http::client::send";

/// The saga's three forward steps, then the compensations of all three in reverse order.
const COMPENSATED_SAGA: [&str; 6] = ["=> 1", "=> 2", "=> 3", "<= 3", "<= 2", "<= 1"];
/// [`COMPENSATED_SAGA`] up to the held compensation of step 2.
const HELD_AT_SECOND_COMPENSATION: [&str; 5] = ["=> 1", "=> 2", "=> 3", "<= 3", "<= 2"];
/// [`COMPENSATED_SAGA`], then the retried saga whose forward steps all succeed.
const RETRIED_SAGA: [&str; 10] = [
    "=> 1", "=> 2", "=> 3", "<= 3", "<= 2", "<= 1", "=> 1", "=> 2", "=> 3", "=> 4",
];

/// A peer that counts requests separately from keyed effects. The first selected
/// compensation takes effect but loses its response when the owner is stopped.
pub(crate) struct SagaPeer {
    _http_server: LocalHttpServer,
    pub port: u16,
    pub attempts: Arc<Mutex<Vec<(String, String)>>>,
    pub effects: Arc<Mutex<Vec<(String, String)>>>,
    pub held: Arc<Notify>,
    pub release: Arc<Notify>,
}

impl SagaPeer {
    pub async fn start(hold: &str) -> Self {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let effects = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let held = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hold = hold.to_string();
        let record = {
            let attempts = attempts.clone();
            let effects = effects.clone();
            let held = held.clone();
            let release = release.clone();
            move |event: String, headers: HeaderMap| {
                let attempts = attempts.clone();
                let effects = effects.clone();
                let held = held.clone();
                let release = release.clone();
                let hold = hold.clone();
                async move {
                    let key = headers
                        .get("idempotency-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let first = {
                        let mut attempts = attempts.lock().unwrap();
                        let first = !attempts.iter().any(|(e, _)| e == &event);
                        attempts.push((event.clone(), key.clone()));
                        first
                    };
                    {
                        let mut effects = effects.lock().unwrap();
                        if !effects.iter().any(|(_, k)| k == &key) {
                            effects.push((event.clone(), key));
                        }
                    }
                    if event == hold && first {
                        held.notify_one();
                        release.notified().await;
                    }
                }
            }
        };
        let forward = record.clone();
        let undo = record.clone();
        let route = Router::new()
            .route(
                "/step/{step}",
                get(move |Path(step): Path<u64>, headers: HeaderMap| {
                    let record = forward.clone();
                    async move {
                        record(format!("=> {step}"), headers).await;
                        if step == 3 { "true" } else { "false" }
                    }
                })
                .delete(move |Path(step): Path<u64>, headers: HeaderMap| {
                    let record = undo.clone();
                    async move {
                        record(format!("<= {step}"), headers).await;
                        "false"
                    }
                }),
            )
            .route(
                "/callback",
                get(
                    move |Query(query): Query<HashMap<String, String>>, headers: HeaderMap| {
                        let record = record.clone();
                        async move {
                            let payload = query["payload"].clone();
                            record(payload.clone(), headers).await;
                            payload
                        }
                    },
                ),
            );
        let http_server = LocalHttpServer::serve(route).await.unwrap();
        let port = http_server.port();
        Self {
            _http_server: http_server,
            port,
            attempts,
            effects,
            held,
            release,
        }
    }

    pub fn assert_recovered(&self, expected: &[&str], held: &str) {
        let effects = self.effects.lock().unwrap().clone();
        let attempts = self.attempts.lock().unwrap().clone();
        assert!(
            attempts.iter().all(|(_, key)| !key.is_empty()),
            "lost idempotency key: {attempts:?}"
        );
        assert_eq!(
            effects
                .iter()
                .map(|(event, _)| event.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        for event in expected {
            let keys = attempts
                .iter()
                .filter(|(e, _)| e == event)
                .map(|(_, key)| key)
                .collect::<Vec<_>>();
            assert_eq!(
                keys.len(),
                if *event == held { 2 } else { 1 },
                "attempts for {event}: {attempts:?}"
            );
            assert!(
                keys.iter().all(|key| !key.is_empty() && *key == keys[0]),
                "lost key for {event}: {attempts:?}"
            );
        }
        assert_eq!(attempts.len(), expected.len() + 1);
    }

    pub fn assert_checkpoint(oplog: &[PublicOplogEntryWithIndex], completed: usize) {
        let sends = oplog.starts_of(HTTP_SEND);
        assert_eq!(sends.len(), completed + 1);
        for (index, send) in sends.iter().enumerate() {
            assert_eq!(
                !oplog.call(send.oplog_index).ends.is_empty(),
                index < completed,
                "HTTP completion at crash checkpoint: {send:?}"
            );
        }
    }
}

impl Drop for SagaPeer {
    fn drop(&mut self) {
        self.release.notify_waiters();
    }
}

#[test]
#[instrument]
#[timeout("4m")]
async fn golem_rust_compensation_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = SagaPeer::start("<= 2").await;
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("GolemHostApi", "compensation-owner-loss");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([
                ("PORT".to_string(), peer.port.to_string()),
                ("HTTP_TIMEOUT_SECS".to_string(), "120".to_string()),
            ]),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let mut invocation = executor.spawn_invoke_and_await_with_key(
        &component,
        &agent_id,
        &key,
        "fallible_transaction_test",
        data_value!(),
    );
    within(SETTLE_TIMEOUT, "the saga to reach the compensation hold", async {
        tokio::select! {
            _ = peer.held.notified() => {}
            result = &mut invocation => panic!("saga finished before the compensation hold: {result:?}; attempts: {:?}", peer.attempts.lock().unwrap()),
        }
    })
    .await
    .with_context(|| format!("attempts: {:?}", peer.attempts.lock().unwrap()))?;
    assert_eq!(
        peer.effects
            .lock()
            .unwrap()
            .iter()
            .map(|(e, _)| e.clone())
            .collect::<Vec<_>>(),
        HELD_AT_SECOND_COMPENSATION
    );
    SagaPeer::assert_checkpoint(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        4,
    );
    invocation.abort();
    let _ = invocation.await;
    executor.release().await?;
    peer.release.notify_one();

    let executor = start(deps, &context).await?;
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "fallible_transaction_test",
            data_value!(),
        )
        .await;
    assert!(result.is_err());
    let stored = executor.stored_oplog(&worker_id.agent_id).await;
    let errors = stored
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::Error { error, .. } => Some(error),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(errors.as_slice(), [AgentError::DeterministicTrap(_)]),
        "{errors:?}"
    );
    peer.assert_recovered(&COMPENSATED_SAGA, "<= 2");
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let sends = oplog.starts_of(HTTP_SEND);
    assert_eq!(
        sends.len(),
        6,
        "repair must reuse the interrupted HTTP Start"
    );
    for send in sends {
        assert!(!oplog.call(send.oplog_index).ends.is_empty());
    }
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// Answers `GET /step/{step}` with `true` while the step was called fewer times than
/// `fail_per_step(step)`, otherwise `false`, and `DELETE /step/{step}` with `false`. With
/// `log_steps`, records `=> {step}` and `<= {step}` events.
struct StepServer {
    http_server: LocalHttpServer,
    events: Arc<Mutex<Vec<String>>>,
}

impl StepServer {
    async fn start(
        fail_per_step: Arc<impl Fn(u64) -> u64 + Send + Sync + 'static>,
        log_steps: bool,
    ) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let forward_events = events.clone();
        let undo_events = events.clone();

        let call_count_per_step = Arc::new(Mutex::new(HashMap::<u64, u64>::new()));
        let route = Router::new()
            .route(
                "/step/{step}",
                get(move |step: Path<u64>| async move {
                    let step = step.0;
                    let mut steps = call_count_per_step.lock().unwrap();
                    let step_count = steps.entry(step).and_modify(|e| *e += 1).or_insert(0);

                    debug!("step: {} occurrence {step_count}", step);
                    if log_steps {
                        forward_events.lock().unwrap().push(format!("=> {step}"));
                    }

                    match step_count {
                        n if *n < fail_per_step(step) => "true",
                        _ => "false",
                    }
                }),
            )
            .route(
                "/step/{step}",
                delete(move |step: Path<u64>| async move {
                    let step = step.0;
                    debug!("step: undo {step}");
                    if log_steps {
                        undo_events.lock().unwrap().push(format!("<= {step}"));
                    }
                    "false"
                }),
            );

        let http_server = LocalHttpServer::serve(route).await.unwrap();
        Self {
            http_server,
            events,
        }
    }

    /// Step 3 returns `true` once; the other steps always return `false`.
    async fn step_three_succeeds_once() -> Self {
        Self::start(
            Arc::new(|step| match step {
                3 => 1,
                _ => 0,
            }),
            true,
        )
        .await
    }

    fn env(&self) -> HashMap<String, String> {
        self.http_server.env()
    }

    fn abort(self) {
        drop(self.http_server)
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

/// A `GolemHostApi` agent with its log output streamed.
struct SagaFixture {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    log_output: LogOutputGuard,
}

async fn start_saga_agent(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    host_api_tests: &PrecompiledComponent,
    name: &str,
    env: HashMap<String, String>,
) -> anyhow::Result<SagaFixture> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("GolemHostApi", name);
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let log_output = executor.log_output_scoped(&worker_id).await?;
    Ok(SagaFixture {
        executor,
        component,
        agent_id,
        worker_id,
        log_output,
    })
}

// golem-rust library tests

#[test]
#[instrument]
async fn golem_rust_explicit_oplog_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let SagaFixture {
        executor,
        component,
        agent_id,
        worker_id,
        log_output: _log_output,
    } = start_saga_agent(
        deps,
        last_unique_id,
        host_api_tests,
        "explicit-oplog-commit",
        HashMap::new(),
    )
    .await?;

    // Test environments use non-replicated indexed storage, so committing to 0 replicas must
    // succeed immediately.
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "explicit_commit", data_value!(0u8))
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(result.is_ok());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn golem_rust_fallible_transaction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let steps = StepServer::step_three_succeeds_once().await;
    let SagaFixture {
        executor,
        component,
        agent_id,
        worker_id,
        log_output: _log_output,
    } = start_saga_agent(
        deps,
        last_unique_id,
        host_api_tests,
        "fallible-transaction",
        steps.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "fallible_transaction_test",
            data_value!(),
        )
        .await;

    let events = steps.events();

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    steps.abort();

    assert!(result.is_err());
    assert_eq!(events, COMPENSATED_SAGA);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn golem_rust_infallible_transaction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let steps = StepServer::step_three_succeeds_once().await;
    let SagaFixture {
        executor,
        component,
        agent_id,
        worker_id,
        log_output: _log_output,
    } = start_saga_agent(
        deps,
        last_unique_id,
        host_api_tests,
        "infallible-transaction",
        steps.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "infallible_transaction_test",
            data_value!(),
        )
        .await?;

    let events = steps.events();

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    steps.abort();

    assert_eq!(result, 11);
    assert_eq!(events, RETRIED_SAGA);

    Ok(())
}

/// The two idempotency keys that one `generate_idempotency_keys` call generates, with the
/// invocation's own idempotency key when `key` is given.
async fn generate_keys(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    key: Option<&IdempotencyKey>,
) -> anyhow::Result<(String, String)> {
    match key {
        None => {
            executor
                .invoke_and_await_typed(
                    component,
                    agent_id,
                    "generate_idempotency_keys",
                    data_value!(),
                )
                .await
        }
        Some(key) => {
            executor
                .invoke_and_await_typed_with_key(
                    component,
                    agent_id,
                    key,
                    "generate_idempotency_keys",
                    data_value!(),
                )
                .await
        }
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn idempotency_keys_in_ephemeral_workers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;

    let agent_id = agent_key!("HostFunctionTests", "idempotency_keys_in_ephemeral_workers");
    let idempotency_key1 = IdempotencyKey::fresh();
    let idempotency_key2 = IdempotencyKey::fresh();

    let result11 = generate_keys(&executor, &component, &agent_id, None).await?;
    let result21 = generate_keys(&executor, &component, &agent_id, Some(&idempotency_key1)).await?;
    let result31 = generate_keys(&executor, &component, &agent_id, Some(&idempotency_key2)).await?;
    let result12 = generate_keys(&executor, &component, &agent_id, None).await?;
    let result22 = generate_keys(&executor, &component, &agent_id, Some(&idempotency_key1)).await?;
    let result32 = generate_keys(&executor, &component, &agent_id, Some(&idempotency_key2)).await?;

    for (first, second) in [
        &result11, &result21, &result31, &result12, &result22, &result32,
    ] {
        assert_ne!(first, second, "one call generates two different keys");
    }

    assert_ne!(
        result11, result12,
        "without an idempotency key each invocation generates new keys"
    );
    assert_ne!(result11, result21);
    assert_ne!(result11, result31);
    assert_eq!(
        result21, result22,
        "the same idempotency key generates the same keys"
    );
    assert_eq!(result31, result32);

    Ok(())
}
