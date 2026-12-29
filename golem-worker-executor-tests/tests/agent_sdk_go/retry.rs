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

//! The Go SDK's retry DSL against a real failing endpoint: a policy that matches
//! on status code makes the host re-issue the request transparently, so the guest
//! only ever sees the eventual success. Mirrors
//! `agent_sdk_ts::sdk_policy::ts_http_status_retry_policy_retries_matching_status`.

use super::go_agent;
use crate::Tracing;
use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::get;
use golem_common::data_value;
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, WorkerExecutorTestDependencies,
};
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::{Semaphore, mpsc};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// How many requests the callback endpoint answers with 500 before it answers 200.
const FAIL_COUNT: u32 = 2;

#[derive(Deserialize)]
struct QueryParams {
    payload: String,
}

/// A `/callback` endpoint that answers 500 for the first `fail_count` requests and
/// `ok-{payload}` afterwards, and counts every request it receives.
struct FlakyCallback {
    server: LocalHttpServer,
    hits: Arc<AtomicU32>,
}

async fn flaky_callback(fail_count: u32) -> anyhow::Result<FlakyCallback> {
    let hits = Arc::new(AtomicU32::new(0));
    let hits_in_server = hits.clone();
    let route = Router::new().route(
        "/callback",
        get(move |query: Query<QueryParams>| {
            let hits = hits_in_server.clone();
            async move {
                let n = hits.fetch_add(1, Ordering::AcqRel);
                if n < fail_count {
                    (StatusCode::INTERNAL_SERVER_ERROR, "boom".to_string())
                } else {
                    (StatusCode::OK, format!("ok-{}", query.payload))
                }
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    Ok(FlakyCallback { server, hits })
}

/// The endpoint answers 500 for the first two requests and 200 afterwards. Under
/// a `retry.StatusCode.OneOf(500)` policy the guest's single `http.Get` still
/// returns the success body, and the server saw exactly three live requests —
/// proving the retries were real and bounded.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_retry_policy_retries_matching_status(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let callback = flaky_callback(FAIL_COUNT).await?;
    let http = go_agent(&test, "HttpAgent", "go-retry-1", callback.server.env()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let body = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "retry-callback", data_value!("x"))
        .await?;

    executor.check_oplog_is_queryable(&http.id).await?;
    drop(executor);
    let FlakyCallback { server, hits } = callback;
    drop(server);

    assert_eq!(body, "ok-x");
    assert_eq!(
        hits.load(Ordering::Acquire),
        FAIL_COUNT + 1,
        "the endpoint should have been hit once per attempt"
    );
    Ok(())
}

/// The first invocation retries while the second invocation holds a no-retry
/// scope with the same name. The policies must stay with their component tasks.
#[test]
#[timeout("2m")]
async fn go_retry_scopes_are_isolated_between_overlapping_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let hits = Arc::new([AtomicU32::new(0), AtomicU32::new(0)]);
    let releases = Arc::new([Semaphore::new(0), Semaphore::new(0)]);
    let (entered, mut arrivals) = mpsc::unbounded_channel();
    let server_hits = hits.clone();
    let server_releases = releases.clone();
    let server = LocalHttpServer::serve(Router::new().route(
        "/callback",
        get(move |query: Query<QueryParams>| {
            let hits = server_hits.clone();
            let releases = server_releases.clone();
            let entered = entered.clone();
            async move {
                if let Some(label) = query.payload.strip_prefix("gate-") {
                    let idx = usize::from(label != "Alice");
                    entered.send(label.to_string()).expect("arrival receiver");
                    releases[idx]
                        .acquire()
                        .await
                        .expect("release gate")
                        .forget();
                    return (StatusCode::OK, "gate released");
                }
                let idx = usize::from(query.payload != "Alice");
                let n = hits[idx].fetch_add(1, Ordering::AcqRel);
                if n < 2 {
                    (StatusCode::INTERNAL_SERVER_ERROR, "boom")
                } else {
                    (StatusCode::OK, "recovered")
                }
            }
        }),
    ))
    .await?;
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let http = go_agent(&test, "HttpAgent", "retry-isolation", server.env()).await?;
    let alice = test.executor.spawn_invoke_and_await(
        &test.component,
        &http.key,
        "scoped-callback",
        data_value!("Alice", 2u32),
    );
    assert_eq!(
        within(GATE_TIMEOUT, "Alice reaches HTTP", arrivals.recv()).await?,
        Some("Alice".to_string())
    );
    let bob = test.executor.spawn_invoke_and_await(
        &test.component,
        &http.key,
        "scoped-callback",
        data_value!("Bob", 0u32),
    );
    assert_eq!(
        within(
            GATE_TIMEOUT,
            "Bob holds a different retry scope",
            arrivals.recv()
        )
        .await?,
        Some("Bob".to_string())
    );
    releases[0].add_permits(1);
    assert_eq!(alice.await??.into_typed::<String>()?, "recovered");
    assert_eq!(
        hits[0].load(Ordering::Acquire),
        3,
        "Bob's no-retry scope must not suppress Alice's retries"
    );
    releases[1].add_permits(1);
    assert_eq!(bob.await??.into_typed::<String>()?, "boom");
    assert_eq!(
        hits[1].load(Ordering::Acquire),
        1,
        "Alice's retry scope must not retry Bob's request"
    );
    Ok(())
}

/// A `retry.Schedule` retries in the agent: the endpoint answers 500 twice,
/// so the agent makes three attempts with a durable sleep between them, and
/// no host policy is involved. After an executor restart the replay rebuilds
/// the agent from the oplog: it reaches the same attempt count without calling
/// the endpoint again.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_retry_schedule_retries_in_the_agent_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let callback = flaky_callback(FAIL_COUNT).await?;
    let http = go_agent(
        &test,
        "HttpAgent",
        "go-retry-schedule-1",
        callback.server.env(),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let result = executor
        .invoke_and_await_typed::<String>(
            &component,
            &http.key,
            "schedule-callback",
            data_value!("x"),
        )
        .await?;
    executor.check_oplog_is_queryable(&http.id).await?;
    assert_eq!(result, "3:ok-x");
    assert_eq!(callback.hits.load(Ordering::Acquire), FAIL_COUNT + 1);

    let executor = executor.restart(Teardown::Drop).await?;

    let attempts = executor
        .invoke_and_await_typed::<u32>(&component, &http.key, "schedule-attempts", data_value!())
        .await?;
    executor.check_oplog_is_queryable(&http.id).await?;
    drop(executor);
    let FlakyCallback { server, hits } = callback;
    drop(server);

    assert_eq!(attempts, 3, "the replay rebuilt a different attempt count");
    assert_eq!(
        hits.load(Ordering::Acquire),
        FAIL_COUNT + 1,
        "the replay called the endpoint again"
    );
    Ok(())
}
