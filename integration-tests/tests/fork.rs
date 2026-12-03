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
use axum::extract::Path;
use axum::routing::get;
use axum::{Json, Router};
use golem_client::api::WorkerError;
use golem_client::model::ComponentDto;
use golem_common::base_model::api::error_code;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicAgentInvocationResult, PublicOplogEntry,
    PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentId, AgentStatus, IdempotencyKey, InvocationId};
use golem_common::schema::{FromSchema, IntoSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{AgentResult, TestDsl, TestDslExtended, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::{agent_type_id, invoke_and_await_agent_by_id, keyed_agent_id};
use integration_tests::api_error::assert_api_error;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tracing::{Instrument, info};
use uuid::Uuid;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

/// How long a test waits for an agent to reach a status after an invocation or a fork.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `fork_running_worker_2` waits for the forked and the source agent to become idle.
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a test waits for the polling call's delivered completion.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for the last invocation to settle.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often a test reads the oplog while it waits for the last invocation to settle.
const SETTLE_POLL: Duration = Duration::from_millis(100);
/// How long `fork_self` waits for the copied invocation to finish on the forked agent.
const FORKED_INVOCATION_TIMEOUT: Duration = Duration::from_secs(60);

/// An item of the `Repository` agent of the counters test component.
#[derive(Debug, PartialEq, IntoSchema, FromSchema)]
struct Item {
    id: String,
    description: String,
    count: u64,
}

/// The fields of an `Item` record.
const ITEM_FIELDS: usize = 3;

/// Decodes the item list that `list` returns. Each item record must have exactly
/// [`ITEM_FIELDS`] fields, as the record's full field list is part of the result.
fn into_items(result: AgentResult) -> anyhow::Result<Vec<Item>> {
    let Some(SchemaValue::List { elements }) = result.value() else {
        panic!("expected an item list: {result:?}");
    };
    for element in elements {
        let SchemaValue::Record { fields } = element else {
            panic!("expected an item record: {element:?}");
        };
        assert_eq!(
            fields.len(),
            ITEM_FIELDS,
            "the item record has exactly the expected fields: {fields:?}"
        );
    }
    result.into_typed()
}

impl Item {
    fn new(id: &str, description: &str, count: u64) -> Self {
        Self {
            id: id.to_string(),
            description: description.to_string(),
            count,
        }
    }
}

/// A local HTTP stub on a fixed port whose `GET /poll` route answers with `response`.
struct PollStub {
    response: Arc<Mutex<String>>,
    server: tokio::task::JoinHandle<()>,
}

impl PollStub {
    /// Serves `GET /poll` on `0.0.0.0:{port}`, answering `initial`.
    fn start(port: u16) -> Self {
        let response = Arc::new(Mutex::new("initial".to_string()));
        let server = run_http_server(&response, port);
        Self { response, server }
    }

    fn respond(&self, body: &str) {
        *self.response.lock().unwrap() = body.to_string();
    }
}

/// The counters test component and a fresh `Repository` agent key, which no agent has yet.
struct RepositoryFixture {
    component: ComponentDto,
    agent: ParsedAgentKey,
}

async fn counters_repository(
    user: &TestUserContext<EnvBasedTestDependencies>,
) -> anyhow::Result<RepositoryFixture> {
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;
    let agent = agent_key!("Repository", Uuid::new_v4().to_string());
    Ok(RepositoryFixture { component, agent })
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_interrupted_worker(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let host_http_port = 8586;

    let stub = PollStub::start(host_http_port);

    let component = user
        .component(&env.id, "golem_it_http_tests_release")
        .name("golem-it:http-tests")
        .store()
        .await?;
    let env = HashMap::from([("PORT".to_string(), host_http_port.to_string())]);

    let source_agent_id = agent_key!("HttpClient2");
    let agent_id = user
        .start_agent_with(&component.id, source_agent_id.clone(), env, Vec::new())
        .await?;

    user.log_output(&agent_id).await?;

    user.invoke_agent(
        &component,
        &source_agent_id,
        "start_polling",
        data_value!("first"),
    )
    .await?;

    user.wait_for_status(&agent_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    user.interrupt(&agent_id).await?;

    let oplog = user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;

    let last_index = OplogIndex::from_u64(oplog.len() as u64);

    let target_agent_id = user.fork_worker(&agent_id, last_index).await?;

    stub.respond("first");

    user.wait_for_status(&target_agent_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    let result = user
        .search_oplog(&target_agent_id, "Received first")
        .await?;

    stub.server.abort();

    assert_eq!(result.len(), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_running_worker_1(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let RepositoryFixture { component, agent } = counters_repository(&user).await?;
    let source_agent_id = user.start_agent(&component.id, agent.clone()).await?;

    user.invoke_and_await_agent(&component, &agent, "add", data_value!("G1002", "Mud Golem"))
        .await?;

    let source_oplog = user
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;

    let (idx, _) = source_oplog
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("Expected AgentInvocationStarted in oplog");

    let oplog_index_of_function_invoked = OplogIndex::from_u64((idx + 1) as u64);

    let target_agent_id = user
        .fork_worker(&source_agent_id, oplog_index_of_function_invoked)
        .await?;

    user.wait_for_status(&target_agent_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    user.check_oplog_is_queryable(&source_agent_id).await?;
    user.check_oplog_is_queryable(&target_agent_id).await?;

    let total_invocations = user
        // Oplog search uses case-insensitive substring matching, and idempotency keys are
        // random hex UUIDs which can contain "add" as a substring, so the query must also
        // require the method-invocation marker to avoid spuriously matching the agent's
        // constructor (agent-initialization) entry.
        .search_oplog(
            &target_agent_id,
            "add AND agent-method-invocation AND NOT pending",
        )
        .await?;

    assert_eq!(total_invocations.len(), 1);

    Ok(())
}

/// The last `CompletionDelivered` after the last `AgentInvocationStarted` at which every call
/// that the invocation started has reached its terminal. The oplog tail can lie between a
/// call's `End` and its delivery marker, or between a nested call's marker and its parent's
/// `End`; a fork is safe only at such a quiescent delivery marker.
fn quiescent_delivery(oplog: &[PublicOplogEntryWithIndex]) -> Option<OplogIndex> {
    let invocation_started_index = oplog.iter().rev().find_map(|entry| {
        matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            .then_some(entry.oplog_index)
    })?;
    let mut open_calls = HashSet::new();
    let mut delivered_index = None;
    for entry in oplog
        .iter()
        .filter(|entry| entry.oplog_index > invocation_started_index)
    {
        match &entry.entry {
            PublicOplogEntry::Start(_) => {
                open_calls.insert(entry.oplog_index);
            }
            PublicOplogEntry::End(end) => {
                open_calls.remove(&end.start_index);
            }
            PublicOplogEntry::Cancelled(cancelled) => {
                open_calls.remove(&cancelled.start_index);
            }
            PublicOplogEntry::CompletionDelivered(_) if open_calls.is_empty() => {
                delivered_index = Some(entry.oplog_index);
            }
            _ => {}
        }
    }
    delivered_index
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_running_worker_2(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;

    let host_http_port = 8587;
    let stub = PollStub::start(host_http_port);

    let component = user
        .component(&env.id, "golem_it_http_tests_release")
        .name("golem-it:http-tests")
        .store()
        .await?;
    let env = HashMap::from([("PORT".to_string(), host_http_port.to_string())]);

    let parsed_source_agent_id = agent_key!("HttpClient2");
    let source_agent_id = user
        .start_agent_with(
            &component.id,
            parsed_source_agent_id.clone(),
            env,
            Vec::new(),
        )
        .await?;

    user.log_output(&source_agent_id).await?;

    user.invoke_agent(
        &component,
        &parsed_source_agent_id,
        "start_polling",
        data_value!("first"),
    )
    .await?;

    user.wait_for_status(&source_agent_id, AgentStatus::Running, STATUS_TIMEOUT)
        .await?;

    let oplog = user
        .wait_for_oplog(
            &source_agent_id,
            DELIVERY_TIMEOUT,
            "the polling call's delivered completion",
            |oplog| quiescent_delivery(oplog).is_some(),
        )
        .await?;
    let last_delivered_index =
        quiescent_delivery(&oplog).expect("the awaited oplog has a quiescent delivery");

    let target_agent_id = user
        .fork_worker(&source_agent_id, last_delivered_index)
        .await?;

    stub.respond("first");

    user.wait_for_status(&target_agent_id, AgentStatus::Idle, IDLE_TIMEOUT)
        .await?;

    user.wait_for_status(&source_agent_id, AgentStatus::Idle, IDLE_TIMEOUT)
        .await?;

    let target_result = user
        .search_oplog(&target_agent_id, "Received first")
        .await?;
    let source_result = user
        .search_oplog(&source_agent_id, "Received first")
        .await?;

    stub.server.abort();

    assert_eq!(target_result.len(), 1);
    assert_eq!(source_result.len(), 1);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_idle_worker(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let RepositoryFixture { component, agent } = counters_repository(&user).await?;
    let source_agent_id = user.start_agent(&component.id, agent.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &agent,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;

    user.invoke_and_await_agent(&component, &agent, "add", data_value!("G1002", "Mud Golem"))
        .await?;

    let source_oplog = settled_oplog(&user, &source_agent_id).await?;
    let cut = source_oplog.last().unwrap().oplog_index;

    let target_agent_id = user.fork_worker(&source_agent_id, cut).await?;

    invoke_and_await_agent_by_id(
        &user,
        &agent.agent_type,
        &target_agent_id,
        "add",
        data_value!("G1002", "Mud Golem"),
    )
    .await?;

    let original_contents = into_items(
        user.invoke_and_await_agent(&component, &agent, "list", data_value!())
            .await?,
    )?;

    let forked_contents = into_items(
        invoke_and_await_agent_by_id(
            &user,
            &agent.agent_type,
            &target_agent_id,
            "list",
            data_value!(),
        )
        .await?,
    )?;

    assert_eq!(
        original_contents,
        vec![
            Item::new("G1001", "Golem Cloud Subscription 1y", 1),
            Item::new("G1002", "Mud Golem", 1),
        ]
    );

    assert_eq!(
        forked_contents,
        vec![
            Item::new("G1001", "Golem Cloud Subscription 1y", 1),
            Item::new("G1002", "Mud Golem", 2),
        ]
    );

    let result1 = user
        .search_oplog(&target_agent_id, "G1002 AND NOT pending")
        .await?;

    let result2 = user
        .search_oplog(&target_agent_id, "G1001 AND NOT pending")
        .await?;

    assert!(!result1.is_empty());
    assert!(!result2.is_empty());
    assert!(result1.len() > result2.len());

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_worker_with_invalid_oplog_index_cut_off(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let RepositoryFixture { component, agent } = counters_repository(&user).await?;
    let source_agent_id = user.start_agent(&component.id, agent.clone()).await?;

    user.invoke_and_await_agent(
        &component,
        &agent,
        "add",
        data_value!("G1001", "Golem Cloud Subscription 1y"),
    )
    .await?;

    let error = user
        .fork_worker(&source_agent_id, OplogIndex::INITIAL)
        .await
        .unwrap_err()
        .to_string();

    assert!(
        error.contains("oplog_index_cut_off must be at least 2"),
        "actual error: {error}"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_invalid_worker(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let RepositoryFixture { component, agent } = counters_repository(&user).await?;
    let type_id = agent_type_id(&user, &component, &agent.agent_type).await?;
    let source_agent_id = keyed_agent_id(&component, type_id, &agent)?;

    let result: Result<(), _> = Err(user
        .fork_worker(&source_agent_id, OplogIndex::from_u64(14))
        .await
        .unwrap_err()
        .downcast::<golem_client::Error<WorkerError>>()?);

    assert_api_error(&result, 404, error_code::AGENT_NOT_FOUND);
    let Err(golem_client::Error::Item(WorkerError::Error404(body))) = &result else {
        unreachable!("assert_api_error checked the variant");
    };
    assert!(
        body.error.contains("Worker not found")
            && body.error.contains(&source_agent_id.agent_id.to_string()),
        "actual error: {}",
        body.error
    );
    Ok(())
}

// Divergence possibility is mainly respect to environment variables referring to worker-ids.
// Fork shouldn't change the original environment variable values of the source worker
// stored in oplog until cut off
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_worker_ensures_zero_divergence_until_cut_off(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;

    let source_name = Uuid::new_v4().to_string();
    let parsed_source_agent_id = agent_key!("Environment", source_name.clone());
    let source_agent_id = user
        .start_agent(&component.id, parsed_source_agent_id.clone())
        .await?;

    let source_result = user
        .invoke_and_await_agent(
            &component,
            &parsed_source_agent_id,
            "get_environment",
            data_value!(),
        )
        .await?;

    let source_agent_name = source_agent_id.to_string();

    let oplog = settled_oplog(&user, &source_agent_id).await?;
    let cut = oplog.last().unwrap().oplog_index;

    // We fork the worker post the completion and see if oplog corresponding to environment value
    // has the same value as the source worker. As far as the fork cut off point is post the
    // completion, there shouldn't be any divergence for worker information even if forked
    // worker ID is different from the source worker ID
    let target_agent_id = user.fork_worker(&source_agent_id, cut).await?;

    // The fork retains every entry of the inclusive prefix, and fork provenance is appended after
    // it. The fork rewrites the target's identity in `Create` and its wallet pins, so the kinds of
    // the entries are compared, and the retained cut entry is compared in full.
    let forked_oplog = user
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    let forked_prefix = forked_oplog
        .iter()
        .take_while(|entry| entry.oplog_index <= cut)
        .collect::<Vec<_>>();
    assert_eq!(
        oplog
            .iter()
            .map(|entry| (entry.oplog_index, std::mem::discriminant(&entry.entry)))
            .collect::<Vec<_>>(),
        forked_prefix
            .iter()
            .map(|entry| (entry.oplog_index, std::mem::discriminant(&entry.entry)))
            .collect::<Vec<_>>(),
        "Forked worker oplog should retain every entry of the source until cut off"
    );
    assert_eq!(
        oplog.last().unwrap().entry,
        forked_prefix.last().unwrap().entry,
        "Forked worker oplog should have the same entries as source until cut off"
    );

    // Also verify the result contains the source worker's identity
    let result_str = format!("{:?}", source_result);
    assert!(
        result_str.contains(&source_name),
        "Environment should contain source worker name {source_agent_name}, got: {result_str}"
    );

    Ok(())
}

/// The oplog up to the `AgentInvocationSettled` that closes the last invocation. A method's
/// result is returned at `AgentInvocationFinished`; the invocation's background work then drains
/// and the agent becomes idle at its `AgentInvocationSettled`.
async fn settled_oplog(
    user: &TestUserContext<EnvBasedTestDependencies>,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    poll_until(
        SETTLE_TIMEOUT,
        SETTLE_POLL,
        "the last invocation to settle as the last entry",
        || async {
            let oplog = user.get_oplog(agent_id, OplogIndex::INITIAL).await?;
            let finished = oplog
                .iter()
                .rev()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationFinished(params) => Some(params.invocation_id),
                    _ => None,
                })
                .context("the oplog has no AgentInvocationFinished")?;
            let last = oplog.last().context("the oplog is empty")?;
            Ok(match &last.entry {
                PublicOplogEntry::AgentInvocationSettled(params)
                    if params.invocation_id == finished =>
                {
                    Ok(oplog)
                }
                _ => Err(format!("last entry {:?}", last.entry)),
            })
        },
    )
    .await
}

fn run_http_server(
    response: &Arc<Mutex<String>>,
    host_http_port: u16,
) -> tokio::task::JoinHandle<()> {
    let response_clone = response.clone();

    tokio::spawn(
        async move {
            let route = Router::new().route(
                "/poll",
                get(move || async move {
                    let body = response_clone.lock().unwrap();
                    body.clone()
                }),
            );

            let listener = tokio::net::TcpListener::bind(
                format!("0.0.0.0:{host_http_port}")
                    .parse::<SocketAddr>()
                    .unwrap(),
            )
            .await
            .unwrap();
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    )
}

/// The HTTP stub of the `fork_test` method, and the forked agent ID that the stub receives
/// at the second step.
struct ForkTestStub {
    server: LocalHttpServer,
    forked_agent_id: tokio::sync::oneshot::Receiver<String>,
}

/// Serves the two `fork_test` steps on all interfaces. The second step reports the forked
/// agent ID of its first call.
async fn start_fork_test_stub() -> anyhow::Result<ForkTestStub> {
    let (forked_agent_id_tx, forked_agent_id_rx) = tokio::sync::oneshot::channel::<String>();
    let forked_agent_id_tx = Arc::new(Mutex::new(Some(forked_agent_id_tx)));
    let route = Router::new()
        .route(
            "/fork-test/step1/{name}/{input}",
            get(move |args: Path<(String, String)>| async move {
                Json(format!("{}-{}", args.0.0, args.0.1))
            }),
        )
        .route(
            "/fork-test/step2/{name}/{fork}/{forked_agent_id}",
            get(move |args: Path<(String, String, String)>| {
                let forked_agent_id_tx = forked_agent_id_tx.clone();
                async move {
                    if let Some(forked_agent_id_tx) = forked_agent_id_tx.lock().unwrap().take() {
                        forked_agent_id_tx.send(args.2.clone()).unwrap();
                    }
                    Json(format!("{}-{}-{}", args.0.0, args.0.1, args.0.2))
                }
            }),
        );
    let server = LocalHttpServer::serve_on_all_interfaces(route).await?;
    Ok(ForkTestStub {
        server,
        forked_agent_id: forked_agent_id_rx,
    })
}

/// The forked agent started the copied `fork_test` invocation once, under the source's
/// invocation ID, and finished it once. Returns the forked agent's method result.
fn copied_fork_test_result(
    target_oplog: &[PublicOplogEntryWithIndex],
    source_invocation_id: InvocationId,
) -> SchemaValue {
    let target_starts: Vec<_> = target_oplog
        .method_starts("fork_test")
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method) => Some(method.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(target_starts, vec![source_invocation_id]);
    let target_finishes: Vec<_> = target_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(finished)
                if finished.method_name.as_deref() == Some("fork_test") =>
            {
                Some(finished)
            }
            _ => None,
        })
        .collect();
    assert_eq!(target_finishes.len(), 1);
    assert_eq!(target_finishes[0].invocation_id, source_invocation_id);
    let PublicAgentInvocationResult::AgentMethod(target_result) = &target_finishes[0].result else {
        panic!("Expected a fork_test method result");
    };
    target_result.output.value().clone()
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_self(deps: &EnvBasedTestDependencies, _tracing: &Tracing) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("golem-it:host-api-tests")
        .store()
        .await?;

    let stub = start_fork_test_stub().await?;
    let env = stub.server.env();

    info!("Using environment: {:?}", env);

    let parsed_source_agent_id = agent_key!("GolemHostApi", "source-worker");
    let source_agent_id = user
        .start_agent_with(
            &component.id,
            parsed_source_agent_id.clone(),
            env,
            Vec::new(),
        )
        .await?;

    user.log_output(&source_agent_id).await?;

    let idempotency_key = IdempotencyKey::fresh();
    let source_result = user
        .invoke_and_await_agent_with_key(
            &component,
            &parsed_source_agent_id,
            &idempotency_key,
            "fork_test",
            data_value!("hello"),
        )
        .await?
        .into_return_value()
        .expect("Expected return value");

    let forked_agent_id = stub.forked_agent_id.await.unwrap();
    let forked_agent_uuid: Uuid = forked_agent_id.parse().expect("Expected valid UUID");

    let target_agent_id =
        OwnedAgentId::new(source_agent_id.environment_id, &AgentId(forked_agent_uuid));
    let source_oplog = user
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    let source_invocation_id = source_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(finished)
                if finished.method_name.as_deref() == Some("fork_test") =>
            {
                Some(finished.invocation_id)
            }
            _ => None,
        })
        .expect("Expected the source fork_test invocation to finish");

    // The fork resumes the copied invocation. Submitting the external key again would
    // create a new invocation because the target has a different fingerprint.
    let target_oplog = within(
        FORKED_INVOCATION_TIMEOUT,
        "the copied fork_test invocation to finish",
        user.wait_for_oplog(
            &target_agent_id,
            FORKED_INVOCATION_TIMEOUT,
            "the copied fork_test invocation to finish",
            |oplog| {
                oplog.count_of(|entry| {
                    matches!(entry,
                        PublicOplogEntry::AgentInvocationFinished(finished)
                            if finished.invocation_id == source_invocation_id)
                }) > 0
            },
        ),
    )
    .await??;

    let target_result = copied_fork_test_result(&target_oplog, source_invocation_id);

    drop(stub.server);

    let source_name = source_agent_id.agent_id.to_string();
    assert_eq!(
        source_result,
        SchemaValue::String(format!(
            "{source_name}-hello::{source_name}-original-{forked_agent_id}"
        ))
    );
    assert_eq!(
        target_result,
        SchemaValue::String(format!(
            "{source_name}-hello::{}-forked-{forked_agent_id}",
            target_agent_id.agent_id
        ))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn fork_and_sync_with_promise(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, env) = user.app_and_env().await?;
    let component = user
        .component(&env.id, "golem_it_agent_promise")
        .store()
        .await?;

    let uuid = Uuid::new_v4();
    let promise_agent_id = agent_key!("PromiseAgent", uuid.to_string());
    let _worker = user
        .start_agent(&component.id, promise_agent_id.clone())
        .await?;

    let result1 = user
        .invoke_and_await_agent(
            &component,
            &promise_agent_id,
            "forkAndSyncWithPromise",
            data_value!(),
        )
        .await?;

    assert_eq!(
        result1.into_return_value(),
        Some(SchemaValue::String("Hello from forked agent!".to_string()))
    );

    let result2 = user
        .invoke_and_await_agent(
            &component,
            &promise_agent_id,
            "forkAndSyncWithPromise",
            data_value!(),
        )
        .await?;

    assert_eq!(
        result2.into_return_value(),
        Some(SchemaValue::String("Hello from forked agent!".to_string()))
    );

    Ok(())
}
