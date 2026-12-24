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
use crate::tool_streaming::standalone_fixture::{StandaloneFixture, StandaloneSetup};
use axum::routing::post;
use axum::{Json, Router};
use golem_common::model::agent::{ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::caller::{ClaimVisibility, PublicCaller};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::public_oplog_entry::AgentInvocationStartedParams;
use golem_common::model::oplog::{
    AgentLogLine, LogLevel, OplogIndex, PublicAgentInvocation, PublicAttributeValue,
    PublicOplogEntry, PublicOplogEntryWithIndex, PublicSpanData, PublicSpanOutcome,
};
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentId, AgentStatus, IdempotencyKey, InterruptKind, InvocationOwner, OwnedAgentId,
    OwnedInvocationId, PromiseId, Timestamp,
};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::debug_render::debug_render_oplog_entry;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, poll_until, spin_until};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, callers,
};
use http::HeaderMap;
use log::info;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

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
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How often `invocation_context_test` checks whether the HTTP server received the contexts.
const CONTEXTS_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Starts `agent` with the `PORT` environment variable set to `port`.
async fn start_agent_on_port(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    port: u16,
) -> anyhow::Result<OwnedAgentId> {
    executor
        .start_agent_with(
            &component.id,
            agent.clone(),
            HashMap::from([("PORT".to_string(), port.to_string())]),
            Vec::new(),
        )
        .await
}

/// The number of `SpanClosed` entries that refer to the resource started at `send_index`.
fn span_closes_of(history: &[PublicOplogEntryWithIndex], send_index: OplogIndex) -> usize {
    history.count_of(|entry| {
        matches!(entry, PublicOplogEntry::SpanClosed(close)
            if close.resource_start_index == Some(send_index))
    })
}

/// The number of spans in an invocation context that the guest reported.
fn span_count(context: &serde_json::Value) -> usize {
    context
        .as_object()
        .unwrap()
        .get("spans")
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

#[test]
#[tracing::instrument]
async fn get_oplog_1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;

    let agent_id = agent_key!("GolemHostApi", "getoplog1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let idempotency_key1 = IdempotencyKey::fresh();
    let idempotency_key2 = IdempotencyKey::fresh();

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key1,
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key2,
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog2 = executor.get_oplog(&worker_id, OplogIndex::NONE).await?;

    assert_eq!(oplog[0].oplog_index, OplogIndex::INITIAL);
    assert!(matches!(oplog[0].entry, PublicOplogEntry::Create(_)));

    assert_eq!(oplog2[0].oplog_index, OplogIndex::INITIAL);
    assert!(matches!(oplog2[0].entry, PublicOplogEntry::Create(_)));

    let invoke_count = oplog.count_of(|entry| {
        matches!(
            entry,
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::AgentMethodInvocation(_),
                ..
            })
        )
    });
    assert!(
        invoke_count >= 3,
        "Expected at least 3 AgentInvocationStarted entries with AgentMethodInvocation, got {invoke_count}"
    );

    Ok(())
}

/// The attributes of the span that the executor opens for an invocation, as the invocation start
/// records it and the `otlp-exporter` plugin exports it.
fn invocation_span_attributes(
    invocation_context: &[Vec<PublicSpanData>],
) -> HashMap<String, String> {
    let attributes = |span: &PublicSpanData| match span {
        PublicSpanData::LocalSpan(span) => span
            .attributes
            .iter()
            .map(|attribute| {
                let PublicAttributeValue::String(value) = &attribute.value;
                (attribute.key.clone(), value.value.clone())
            })
            .collect::<HashMap<_, _>>(),
        PublicSpanData::ExternalSpan(_) => HashMap::new(),
    };
    let mut spans = invocation_context
        .iter()
        .flatten()
        .map(attributes)
        .filter(|attributes| {
            attributes.get("name").map(String::as_str) == Some("invoke-exported-function")
        });
    let span = spans.next().expect("the invocation's span");
    assert!(spans.next().is_none(), "one span per invocation");
    span
}

/// An exported span of an agent invocation carries an ID that `golem invocation get` accepts: it
/// parses as `<agent ID>.<UUID>`, and the agent it names finds the invocation by the UUID.
#[test]
#[tracing::instrument]
async fn agent_invocation_span_leads_to_the_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent = agent_key!("GolemHostApi", "invocation-span");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let method = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::AgentMethodInvocation(method),
                ..
            }) => Some(method),
            _ => None,
        })
        .expect("the method's invocation start");
    let attributes = invocation_span_attributes(&method.invocation_context);
    let reference = attributes
        .get("golem.invocation.id")
        .expect("the span carries the invocation ID")
        .parse::<OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;

    assert_eq!(
        reference,
        OwnedInvocationId::new(worker_id.agent_id, method.invocation_id),
        "the ID names the agent and the invocation"
    );
    assert_eq!(
        attributes.get("golem.agent.id"),
        Some(&worker_id.agent_id.to_string()),
        "the span carries the target reference"
    );
    let InvocationOwner::Agent(owner) = reference.owner() else {
        panic!("an agent invocation is owned by its agent: {reference}");
    };
    let found = executor
        .get_invocation(owner, worker_id.environment_id, reference.id())
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the agent the ID names finds the invocation");
    assert_eq!(
        found.operation.as_deref(),
        Some("generate_idempotency_keys")
    );

    Ok(())
}

/// An exported span of a standalone tool invocation carries an ID that `golem invocation get`
/// accepts: it parses as `<tool name>.<UUID>`, and the owner that the tool name and the UUID
/// address finds the invocation.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_invocation_span_leads_to_the_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture
        .call(&executor, &IdempotencyKey::fresh().value, "native-order")
        .await?;

    call.result(&executor).await?;

    let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let tool = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::ExternalTool(tool),
                ..
            }) => Some(tool),
            _ => None,
        })
        .expect("the tool's invocation start");
    let attributes = invocation_span_attributes(&tool.invocation_context);
    let reference = attributes
        .get("golem.invocation.id")
        .expect("the span carries the invocation ID")
        .parse::<OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;

    let tool_name = ToolName::try_from("streaming").map_err(anyhow::Error::msg)?;
    assert_eq!(
        reference,
        OwnedInvocationId::new(InvocationOwner::Tool(tool_name.clone()), call.invocation_id),
        "the ID names the tool and the invocation"
    );
    assert_eq!(
        attributes.get("golem.tool.name"),
        Some(&tool_name.to_string()),
        "the span carries the target reference"
    );
    assert_eq!(
        attributes.get("golem.agent.id"),
        None,
        "the owner's agent ID is not the target of a standalone tool invocation"
    );
    let InvocationOwner::Tool(name) = reference.owner() else {
        panic!("a standalone tool invocation is owned by its tool: {reference}");
    };
    let owner = AgentId::standalone_tool_invocation(
        call.owned.environment_id,
        fixture.tools.deployment.registered_tools[name].type_id,
        reference.id(),
    );
    let found = executor
        .get_invocation(&owner, call.owned.environment_id, reference.id())
        .await?
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .expect("the owner the ID addresses finds the invocation");
    assert_eq!(found.operation.as_deref(), Some("tool:streaming/no-stream"));

    Ok(())
}

/// An ordinary agent's Create entry records no never-live mark, and the agent reports its folded
/// status with no underlying status, also after the executor restarts and the agent is
/// reconstructed from its oplog.
#[test]
#[timeout("2m")]
async fn ordinary_agent_is_not_never_live_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("GolemHostApi", "ordinary-not-never-live");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let PublicOplogEntry::Create(create) = &oplog[0].entry else {
        panic!("the first entry is not Create: {:?}", oplog[0].entry);
    };
    assert!(!create.never_live);

    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.status, AgentStatus::Idle);
    assert_eq!(metadata.underlying_status, None);
    Ok(())
}

/// The byte strings in the JSON form of a typed value: lists of `u8` values and binary payloads.
fn byte_strings(value: &serde_json::Value, out: &mut Vec<Vec<u8>>) {
    match value {
        serde_json::Value::Array(items) => {
            let as_u8 = |item: &serde_json::Value| {
                let number = match item {
                    serde_json::Value::Object(map) if map.get("kind") == Some(&"u8".into()) => {
                        map.get("value")
                    }
                    other => Some(other),
                };
                number
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u8::try_from(n).ok())
            };
            match items.iter().map(as_u8).collect::<Option<Vec<u8>>>() {
                Some(bytes) if !bytes.is_empty() => out.push(bytes),
                _ => items.iter().for_each(|item| byte_strings(item, out)),
            }
        }
        serde_json::Value::Object(map) => map.values().for_each(|item| byte_strings(item, out)),
        _ => {}
    }
}

/// The byte strings that the host-call responses of an oplog hold, such as the chunks that a
/// guest's `get-oplog` calls recorded.
fn recorded_response_bytes(oplog: &[PublicOplogEntryWithIndex]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for entry in oplog {
        if let PublicOplogEntry::End(end) = &entry.entry
            && let Some(response) = &end.response
        {
            byte_strings(&serde_json::to_value(response.value()).unwrap(), &mut out);
        }
    }
    out
}

fn method_invocation_callers(
    oplog: &[PublicOplogEntryWithIndex],
    method_name: &str,
) -> Vec<PublicCaller> {
    oplog
        .method_starts(method_name)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::AgentMethodInvocation(params),
                ..
            }) => Some(params.caller.clone()),
            _ => None,
        })
        .collect()
}

#[test]
#[tracing::instrument]
async fn public_oplog_shows_callers_and_keeps_claims_out_of_guest_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const MARKER: &str = "claimsmarker7f3a";

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("GolemHostApi", "callers");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let caller = callers::user_with_claims(
        "http://test-idp.com",
        "bob",
        &format!(r#"{{"sub":"bob","email":"{MARKER}@mail.example"}}"#),
    );
    executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller.clone(),
            "generate_idempotency_keys",
            data_value!(),
        )
        .await?;

    // Without the claims request, the oplog shows both roles and no claims.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        method_invocation_callers(&oplog, "generate_idempotency_keys"),
        vec![PublicCaller::new(&caller, ClaimVisibility::Hidden)]
    );
    assert!(!serde_json::to_string(&oplog)?.contains(MARKER));

    // With the claims request, both roles show the claims.
    let oplog = executor
        .get_oplog_with_claims(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        method_invocation_callers(&oplog, "generate_idempotency_keys"),
        vec![PublicCaller::new(&caller, ClaimVisibility::Shown)]
    );
    assert!(serde_json::to_string(&oplog)?.contains(MARKER));

    // The guest reads its own oplog. Its oplog keeps the chunk that it read: the chunk shows the
    // caller roles and never the claims, also for a reader that asks for the claims.
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "read_own_oplog_result",
            data_value!(),
        )
        .await?;
    for oplog in [
        executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        executor
            .get_oplog_with_claims(&worker_id, OplogIndex::INITIAL)
            .await?,
    ] {
        let chunks = recorded_response_bytes(&oplog)
            .into_iter()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .filter(|text| text.contains("AgentInvocationStarted"))
            .collect::<Vec<_>>();
        assert!(
            !chunks.is_empty(),
            "the guest's oplog read was not recorded"
        );
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk.contains(r#""subject":"bob""#)),
            "the recorded chunk shows no caller: {chunks:?}"
        );
        for chunk in &chunks {
            assert!(
                !chunk.contains(MARKER),
                "claims in a recorded chunk: {chunk}"
            );
        }
    }
    assert!(
        !serde_json::to_string(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?)?
            .contains(MARKER)
    );

    Ok(())
}

#[test]
#[timeout("1m")]
async fn p3_unread_response_cleanup_reconstructs_before_next_accessor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let route = Router::new().route(
        "/drop-unread",
        post(move || {
            let request = server_requests.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                http::StatusCode::from_u16(200 + request as u16)
                    .expect("test request count must fit an HTTP status")
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let agent = agent_key!("RawWasiHttp", "p3-unread-cleanup-reconstruction");
    let worker = start_agent_on_port(&executor, &component, &agent, server.port()).await?;

    let first = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "drop_unread_response_then_wait",
            data_value!(),
        )
        .await?
        .into_typed::<u16>()?;
    assert_eq!(first, 201);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let initial_oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let send_index = initial_oplog
        .starts_of("http::client::send")
        .first()
        .expect("P3 send Start")
        .oplog_index;
    let cleanup = initial_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SpanClosed(close)
                if close.resource_start_index == Some(send_index) =>
            {
                Some(close)
            }
            _ => None,
        })
        .expect("span close hint referencing the P3 send");
    assert_eq!(cleanup.span_finished.outcome, PublicSpanOutcome::Abandoned);
    assert!(
        initial_oplog
            .starts_of("http::client::span-cleanup")
            .is_empty()
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let second = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "drop_unread_response_then_wait",
            data_value!(),
        )
        .await?
        .into_typed::<u16>()?;
    assert_eq!(second, 202);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "completed replay must not redispatch the first P3 send"
    );
    let reconstructed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(span_closes_of(&reconstructed, send_index), 1);
    drop(server);
    Ok(())
}

/// How the `HttpGc` agent drops the unread response: `live` in the original run, `restored` in
/// the run reconstructed after the restart, and whether the guest read part of the body first.
#[derive(Debug, Clone, Copy)]
struct DropSchedule {
    live: u8,
    restored: u8,
    partial_body: bool,
}

const FULL_BODY_DROP_SCHEDULES: [DropSchedule; 5] = [
    DropSchedule {
        live: 1,
        restored: 0,
        partial_body: false,
    },
    DropSchedule {
        live: 0,
        restored: 1,
        partial_body: false,
    },
    DropSchedule {
        live: 0,
        restored: 2,
        partial_body: false,
    },
    DropSchedule {
        live: 2,
        restored: 0,
        partial_body: false,
    },
    DropSchedule {
        live: 2,
        restored: 2,
        partial_body: false,
    },
];

const PARTIAL_BODY_DROP_SCHEDULES: [DropSchedule; 4] = [
    DropSchedule {
        live: 1,
        restored: 0,
        partial_body: true,
    },
    DropSchedule {
        live: 0,
        restored: 1,
        partial_body: true,
    },
    DropSchedule {
        live: 0,
        restored: 2,
        partial_body: true,
    },
    DropSchedule {
        live: 2,
        restored: 0,
        partial_body: true,
    },
];

#[test]
#[timeout("5m")]
async fn p3_unread_response_reconstructs_with_changed_drop_schedule_and_full_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for schedule in FULL_BODY_DROP_SCHEDULES {
        check_drop_schedule(last_unique_id, deps, fixture, schedule).await?;
    }
    Ok(())
}

#[test]
#[timeout("5m")]
async fn p3_unread_response_reconstructs_with_changed_drop_schedule_and_partial_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for schedule in PARTIAL_BODY_DROP_SCHEDULES {
        check_drop_schedule(last_unique_id, deps, fixture, schedule).await?;
    }
    Ok(())
}

/// An HTTP server whose `/drop-unread` route answers 201 with a body and trailers, and counts
/// its requests.
fn unread_response_route(requests: Arc<AtomicUsize>) -> Router {
    Router::new().route(
        "/drop-unread",
        post(move || {
            requests.fetch_add(1, Ordering::SeqCst);
            async {
                let mut trailers = HeaderMap::new();
                trailers.insert("x-finished", http::HeaderValue::from_static("yes"));
                let frames = futures::stream::iter([
                    Ok::<_, std::convert::Infallible>(http_body::Frame::data(
                        bytes::Bytes::from_static(b"unread response"),
                    )),
                    Ok(http_body::Frame::trailers(trailers)),
                ]);
                http::Response::builder()
                    .status(201)
                    .header("trailer", "x-finished")
                    .body(axum::body::Body::new(http_body_util::StreamBody::new(
                        frames,
                    )))
                    .unwrap()
            }
        }),
    )
}

/// The `Start` entries of the HTTP host functions in `history`.
fn http_starts(history: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name.starts_with("http::") => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

/// Runs the agent that drops an unread response as `schedule` says, suspends it after a
/// snapshot, restarts the executor and checks that the reconstruction neither resends the
/// request nor appends a span closure, and that a live drop of a replay-created response does.
async fn check_drop_schedule(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    schedule: DropSchedule,
) -> anyhow::Result<()> {
    let DropSchedule {
        live,
        restored,
        partial_body,
    } = schedule;
    let requests = Arc::new(AtomicUsize::new(0));
    let server = LocalHttpServer::serve(unread_response_route(requests.clone())).await?;
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            ..Default::default()
        },
    )
    .await?;
    let agent = agent_key!("HttpGc", format!("drop-{live}-{restored}-{partial_body}"));
    let worker = start_agent_on_port(&executor, &component, &agent, server.port()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "configure", data_value!(live, restored))
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &agent, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &IdempotencyKey::fresh(),
            "run",
            data_value!(promise.clone(), partial_body),
        )
        .await?;
    if partial_body && live == 2 {
        // The retained consume-body task is unfinished HTTP work, not an idle owner.
        // Suspend explicitly after the completed read and sentinel to test Store loss.
        spin_until(SETTLE_TIMEOUT, "the http-gc sentinel", || async {
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            Ok(
                if history.count_of(|entry| {
                    matches!(entry,
                    PublicOplogEntry::RemoveRetryPolicy(params)
                        if params.name == "http-gc-sentinel")
                }) > 0
                {
                    Ok(())
                } else {
                    Err("no http-gc-sentinel RemoveRetryPolicy".to_string())
                },
            )
        })
        .await?;
        executor
            .interrupt_loaded_worker(
                &worker.agent_id,
                InterruptKind::Suspend(Timestamp::now_utc()),
            )
            .await?;
    }
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(!before.snapshot_indexes().is_empty());
    let send_index = before
        .starts_of("http::client::send")
        .first()
        .expect("send Start")
        .oplog_index;
    let closes = |history: &[PublicOplogEntryWithIndex]| span_closes_of(history, send_index);
    if !partial_body {
        assert_eq!(closes(&before), usize::from(live != 2));
    }
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .complete_promise(&context.default_environment_id, &promise, Vec::new())
        .await?;
    let report = executor
        .invoke_and_await_agent(&component, &agent, "inspect", data_value!())
        .await?
        .into_typed::<(bool, u16)>()?;
    assert_eq!(report, (true, 201), "schedule {live} -> {restored}");
    assert_eq!(requests.load(Ordering::SeqCst), 1, "replay must not resend");
    let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        http_starts(&after),
        http_starts(&before),
        "collection must not create HTTP calls"
    );
    assert_eq!(
        closes(&after),
        closes(&before),
        "replay drops must not append"
    );
    if !partial_body && live == 2 && restored == 0 {
        // The original run retained the response; only replay drops it. SpanClosed
        // describes a live release, not an obligation to repair at the live tail.
        // Cleanup samples liveness at the drop, so even a later drain appends nothing.
        assert_eq!(
            closes(&after),
            0,
            "a replay-only drop has no durable closure"
        );
        executor
            .invoke_and_await_agent(&component, &agent, "release", data_value!())
            .await?;
        let released = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            closes(&released),
            0,
            "there is no retained response to close after the replay-only drop"
        );
    }
    assert!(after.starts_of("http::client::span-cleanup").is_empty());
    if !partial_body && live == 2 && restored == 2 {
        executor
            .invoke_and_await_agent(&component, &agent, "release", data_value!())
            .await?;
        let released = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            closes(&released),
            1,
            "a replay-created response dropped live must close its span"
        );
    }
    drop(server);
    Ok(())
}

/// Declares a test of [`check_span_cut`] for one cut.
macro_rules! span_cut_test {
    ($name:ident, $cut:literal) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            check_span_cut(last_unique_id, deps, fixture, $cut).await
        }
    };
}

span_cut_test!(guest_span_is_reconstructed_from_its_creation_start, 0);
span_cut_test!(guest_span_is_reconstructed_from_its_creation_end, 1);
span_cut_test!(guest_span_is_reconstructed_from_its_attributes_start, 2);
span_cut_test!(guest_span_is_reconstructed_from_its_attributes_end, 3);
span_cut_test!(guest_span_is_reconstructed_from_its_finish_start, 4);
span_cut_test!(guest_span_is_reconstructed_from_its_finish_end, 5);
span_cut_test!(guest_span_is_reconstructed_without_a_revert, 6);

/// Runs `span_roundtrip`, reverts the agent to the `cut`-th `Start` or `End` of its span host
/// calls (no revert when `cut` is past them), restarts the executor and checks that the
/// reconstructed span equals the original and that the visible oplog has one span start, one
/// span finish and one `End` per span host call.
async fn check_span_cut(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    cut: usize,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("InvocationContext", format!("span-prefix-{cut}"));
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let original = executor
        .invoke_and_await_agent(&component, &agent, "span_roundtrip", data_value!())
        .await?
        .into_typed::<String>()?;
    let value: serde_json::Value = serde_json::from_str(&original)?;
    assert_eq!(value["x"], "last");
    assert_eq!(value["y"], "other");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let starts: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name.starts_with("golem::api::context") =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 3, "creation, attributes, and one finish only");
    let boundaries: Vec<_> = starts
        .iter()
        .flat_map(|start| {
            let ends: Vec<_> = oplog
                .call(*start)
                .ends
                .iter()
                .map(|end| end.oplog_index)
                .collect();
            std::iter::once(*start).chain(ends)
        })
        .collect();
    assert_eq!(boundaries.len(), 6);
    assert!(
        boundaries.is_sorted(),
        "each span call ends before the next one starts"
    );
    let mut retained = None;
    if cut < boundaries.len() {
        let index = boundaries[cut];
        executor
            .revert(
                &worker,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: index,
                }),
            )
            .await?;
        // The revert starts the agent, which continues the cut invocation after the `Revert`.
        let reverted = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let revert = reverted
            .iter()
            .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_)))
            .expect("the revert is recorded")
            .oplog_index;
        retained = Some((index, revert));
    }

    let executor = executor.restart(Teardown::Drop).await?;
    let reconstructed = executor
        .invoke_and_await_agent(&component, &agent, "last_span", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        reconstructed, original,
        "cut {cut} must preserve id, timestamp, parent, headers, and attributes"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let visible: Vec<_> = oplog
        .into_iter()
        .filter(|entry| {
            retained
                .is_none_or(|(cut, revert)| entry.oplog_index <= cut || entry.oplog_index > revert)
        })
        .collect();
    assert_eq!(
        visible.count_of(
            |entry| matches!(entry, PublicOplogEntry::Start(start) if start.span_started.is_some())
        ),
        1
    );
    assert_eq!(
        visible.count_of(
            |entry| matches!(entry, PublicOplogEntry::End(end) if end.span_finished.is_some())
        ),
        1
    );
    context_calls_ended_once(&visible).check();
    Ok(())
}

/// Each `golem::api::context` call has exactly one `End`.
fn context_calls_ended_once(oplog: &[PublicOplogEntryWithIndex]) -> OplogRules<'_> {
    OplogRules::of(oplog)
        .calls(Calls::matching("golem::api::context*", |_, start| {
            start.function_name.starts_with("golem::api::context")
        }))
        .each_has(Terminals::exactly(1).ends_only())
}

#[test]
#[timeout("1m")]
async fn finished_guest_span_attribute_error_does_not_open_operation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = agent_key!("InvocationContext", "finished-span-error");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    assert!(
        executor
            .invoke_and_await_agent(&component, &agent, "mutate_finished_span", data_value!())
            .await
            .is_err()
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(!oplog.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::api::context::span::set-attributes")));
    Ok(())
}

#[test]
#[tracing::instrument]
async fn search_oplog_1(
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

    let repo_id = agent_key!("Repository", "search-oplog-1");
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

    executor
        .invoke_and_await_agent(&component, &repo_id, "list", data_value!())
        .await?;

    executor
        .invoke_and_await_agent(&component, &repo_id, "get", data_value!("G1002"))
        .await?;

    let result1 = executor.search_oplog(&worker_id, "G1002").await?;

    let result2 = executor
        .search_oplog(&worker_id, "imported-function")
        .await?;

    let result3 = executor
        .search_oplog(&worker_id, "id:G1001 OR id:G1000")
        .await?;

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    for entry in entries {
        println!(
            "{}\n{}",
            entry.oplog_index,
            debug_render_oplog_entry(&entry.entry)
        );
    }

    assert_eq!(result1.len(), 2, "G1002"); // TODO: this is temporarily not working because of using the dynamic invoke API and not having structured information in the oplog
    // Includes the core initializer's monotonic clock call.
    assert_eq!(result2.len(), 3, "imported-function");
    assert_eq!(result3.len(), 0, "id:G1001 OR id:G1000"); // TODO: this is temporarily not working because of using the dynamic invoke API and not having structured information in the oplog

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn get_oplog_with_api_changing_updates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f4", data_value!())
        .await?;

    let oplog = crate::http::settled_oplog(&executor, &worker_id).await?;

    // there might be a pending invocation entry before the update entry. Filter it out to make the test more robust
    let oplog = oplog
        .into_iter()
        .filter(|entry| !matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
        .filter(|entry| {
            !matches!(
                entry.entry,
                PublicOplogEntry::GrowMemory(_) | PublicOplogEntry::MemorySizeReconciled(_)
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(result.into_typed::<u64>()?, 11);

    let _ = executor.check_oplog_is_queryable(&worker_id).await;

    // The constructor and each of the three method invocations end with a settlement entry.
    OplogRules::of(&oplog).settled(Count::exactly(4)).check();
    assert_eq!(oplog.len(), 20, "unexpected oplog: {oplog:#?}");

    Ok(())
}

#[test]
#[tracing::instrument]
async fn get_oplog_starting_with_updated_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "f4", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let oplog = crate::http::settled_oplog(&executor, &worker_id)
        .await?
        .into_iter()
        .filter(|entry| !matches!(entry.entry, PublicOplogEntry::GrowMemory(_)))
        .collect::<Vec<_>>();

    assert_eq!(result.into_typed::<u64>()?, 11);
    // The constructor and the method invocation each end with a settlement entry.
    OplogRules::of(&oplog).settled(Count::exactly(2)).check();
    assert_eq!(oplog.len(), 13, "unexpected oplog: {oplog:#?}");

    Ok(())
}

#[test]
#[tracing::instrument]
#[allow(clippy::await_holding_lock)]
async fn invocation_context_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;

    let contexts = Arc::new(Mutex::new(Vec::new()));
    let contexts_clone = contexts.clone();

    let traceparents = Arc::new(Mutex::new(Vec::new()));
    let traceparents_clone = traceparents.clone();

    let route = Router::new().route(
        "/invocation-context",
        post(
            move |headers: HeaderMap, body: Json<serde_json::Value>| async move {
                contexts_clone.lock().unwrap().push(body.0);
                traceparents_clone
                    .lock()
                    .unwrap()
                    .push(headers.get("traceparent").cloned());
                "ok"
            },
        ),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let host_http_port = http_server.port();

    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("InvocationContext", "w1");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env.clone(), Vec::new())
        .await?;
    // An agent that RPC creates does not inherit the caller's environment, so the agent that
    // `test1` calls must already exist with the port of the HTTP server.
    executor
        .start_agent_with(
            &component.id,
            agent_key!("InvocationContext", "w2"),
            env,
            Vec::new(),
        )
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "test1", data_value!())
        .await?;

    poll_until(
        SETTLE_TIMEOUT,
        CONTEXTS_POLL_INTERVAL,
        "the three invocation contexts",
        || async {
            let count = contexts.lock().unwrap().len();
            Ok(if count == 3 {
                Ok(())
            } else {
                Err(format!("{count} contexts"))
            })
        },
    )
    .await?;

    let dump: Vec<_> = contexts.lock().unwrap().drain(..).collect();
    info!("{dump:#?}");

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(http_server);
    drop(executor);

    let traceparents = traceparents.lock().unwrap();

    assert_eq!(traceparents.len(), 3);
    assert!(traceparents.iter().all(|tp| tp.is_some()));

    assert_eq!(span_count(&dump[0]), 2); // root, invoke-exported-function
    assert_eq!(span_count(&dump[1]), 5); // + rpc-connection, rpc-invocation, invoke-exported-function
    assert_eq!(span_count(&dump[2]), 10); // + custom1, custom2, rpc-connection, rpc-invocation, invoke-exported-function

    Ok(())
}

/// The lines that an agent's recorded output holds at `level`, in oplog order. Every entry of the
/// output must be a `Log` entry.
fn recorded_lines(output: &[AgentLogLine], level: LogLevel) -> Vec<String> {
    let mut text = String::new();
    for line in output {
        if line.level == level {
            text.push_str(&line.message);
        }
    }
    text.lines().map(str::to_string).collect()
}

/// The number of successful `add` calls before the failing one, in
/// `agent_log_reads_a_failed_agents_output_without_loading_it`.
const ADDS_BEFORE_FAILURE: usize = 50;

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn agent_log_reads_a_failed_agents_output_without_loading_it(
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
    let agent_id = agent_key!("FailingCounter", "agent-log-failed");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    for _ in 0..ADDS_BEFORE_FAILURE {
        executor
            .invoke_and_await_agent(&component, &agent_id, "add", data_value!(1u64))
            .await?;
    }
    executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(50u64))
        .await
        .expect_err("adding a too large value fails the agent");
    let executor = executor.restart(Teardown::Drop).await?;
    assert!(
        !executor.worker_is_loaded(&worker_id).await,
        "the failed agent is not loaded after the restart"
    );

    let output = executor.get_agent_log(&worker_id).await?;

    // History lost after an unload: every add wrote one stderr line, and the failing add also
    // wrote the panic message, after them.
    let stderr = recorded_lines(&output, LogLevel::Stderr);
    let log_lines = stderr
        .iter()
        .filter(|line| *line == "error log message")
        .count();
    assert_eq!(
        log_lines,
        ADDS_BEFORE_FAILURE + 1,
        "one line for each add, the failing one included: {stderr:#?}"
    );
    let last_log_line = stderr
        .iter()
        .rposition(|line| line == "error log message")
        .unwrap();
    assert!(
        stderr[last_log_line..]
            .iter()
            .any(|line| line.contains("value is too large")),
        "the panic message follows the last line of the failing add: {stderr:#?}"
    );

    // The read never loads the agent: it stays unloaded and failed.
    assert!(
        !executor.worker_is_loaded(&worker_id).await,
        "reading the recorded output loaded the failed agent"
    );
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.status, AgentStatus::Failed);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn agent_log_returns_every_line_across_an_unload_in_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
    let agent_id = agent_key!("Logging", "agent-log-unloaded");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "run_high_volume", data_value!())
        .await?;
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "run_high_volume", data_value!())
        .await?;

    let output = executor.get_agent_log(&worker_id).await?;

    // A 128-event ring: each run wrote 100 lines, and the read returns all 200, in order, also
    // the lines of the run before the unload.
    let run = (1..=100).map(|n| format!("Iteration {n}"));
    let expected = run.clone().chain(run).collect::<Vec<_>>();
    assert_eq!(recorded_lines(&output, LogLevel::Stdout), expected);

    Ok(())
}
