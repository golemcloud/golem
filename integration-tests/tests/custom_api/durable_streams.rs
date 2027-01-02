// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::stream_requests::{fork_request, header};
use super::{assert_invocation_receipt, assert_no_invocation_receipt};
use crate::custom_api::http_test_context::{HttpTestContext, per_database_test_context};
use base64::Engine;
use golem_client::api::InvocationClient;
use golem_client::api::RegistryServiceDeployEnvironmentError;
use golem_client::model::{Invocation, InvocationOutcome};
use golem_common::agent_key;
use golem_common::base_model::api::error_code;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::caller::PublicPrincipal;
use golem_common::model::durable_stream::{
    LocalStreamId, SessionStreamRole, StreamError, StreamRegisteredRecord, StreamSessionRecord,
    StreamTerminal, StreamTerminalAuthor, StreamTerminalOrigin,
};
use golem_common::model::invocation_id::OwnedInvocationId;
use golem_common::model::invocation_session_public::{
    DecimalU64, INVOCATION_SESSION_VERSION, InvocationSelector, PublicAgentTarget,
    PublicClientMessage, PublicInvocationOutcome, PublicServerMessage, PublicStreamDirection,
    PublicStreamOutcome,
};
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentId, OplogIndex, PromiseId};
use golem_common::schema::FromSchema;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::derive_keyed_agent_id;
use integration_tests::public_session::PublicInvocationSocket;
use pretty_assertions::assert_eq;
use reqwest::header::{
    ACCEPT_ENCODING, ALLOW, CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderMap, IF_NONE_MATCH,
};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use std::time::{Duration, Instant};
use test_r::{define_matrix_dimension, inherit_test_dep, tag, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

#[path = "durable_streams_client.rs"]
mod reference_client;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);
inherit_test_dep!(
    #[tagged_as("sqlite")]
    EnvBasedTestDependencies
);

async fn build_test_context(deps: &EnvBasedTestDependencies) -> HttpTestContext {
    HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
        .agents([
            "DurableStreamAgent",
            "EphemeralStreamAgent",
            "PhantomStreamAgent",
        ])
        .build(deps)
        .await
        .unwrap()
}

per_database_test_context!(HttpTestContext, build_test_context);

define_matrix_dimension!(db: HttpTestContext -> "postgres", "sqlite");

/// How long a slot or the agent's observations may take to reach the awaited state.
const CLOSE_DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
// The per-stream append budget is exactly 100 requests per one-second window.
const APPEND_WINDOW: Duration = Duration::from_millis(1100);
/// The window of the route-local append and catch-up rate limits.
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);
/// A long poll without data returns after about 30 seconds.
const LONG_POLL_TIMEOUT_FLOOR: Duration = Duration::from_secs(29);
/// A long poll that waits for an output handle must not start a second 30 second data wait.
const LONG_POLL_SINGLE_WAIT_CEILING: Duration = Duration::from_secs(36);
/// A long poll returns this soon after the producer appends data.
const LONG_POLL_WAKE_BOUND: Duration = Duration::from_secs(2);
/// A long poll on a cancelled slot returns at once, well before this request timeout.
const CANCELLED_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the server may take to release a disconnected live reader.
const READER_RELEASE_DEADLINE: Duration = Duration::from_secs(3);
/// The TTL of a session that expires during a test, long enough for its invocation to start.
const EXPIRING_SESSION_TTL: Duration = Duration::from_secs(5);

/// The routes of one invocation session of a `DurableStreamAgent` method.
struct StreamSession {
    agent_id: String,
    method: String,
    session: String,
    delay_ms: Option<u64>,
}

impl StreamSession {
    /// A new session of `method` on the agent `ds3-{session}`.
    fn new(method: &str) -> Self {
        let session = Uuid::new_v4().to_string();
        Self {
            agent_id: format!("ds3-{session}"),
            method: method.to_string(),
            session,
            delay_ms: None,
        }
    }

    /// The same session ID for `method` on the agent `agent_id`, without a delay.
    fn with_agent(&self, agent_id: &str, method: &str) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            method: method.to_string(),
            session: self.session.clone(),
            delay_ms: None,
        }
    }

    /// Adds `?delay_ms={delay_ms}` to the stream paths and to [`Self::delayed_manifest`].
    fn delayed(mut self, delay_ms: u64) -> Self {
        self.delay_ms = Some(delay_ms);
        self
    }

    fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn session(&self) -> &str {
        &self.session
    }

    /// The session path, without the delay query.
    fn manifest(&self) -> String {
        format!(
            "/durable-stream-agents/{}/{}/invocations/{}",
            self.agent_id, self.method, self.session
        )
    }

    /// The session path with the delay query.
    fn delayed_manifest(&self) -> String {
        self.with_delay(self.manifest())
    }

    fn stream(&self, slot: &str) -> String {
        self.with_delay(format!("{}/streams/{slot}", self.manifest()))
    }

    /// The fork `name` of the session. Fork paths have no delay query.
    fn fork(&self, name: &str) -> StreamFork {
        StreamFork {
            manifest: format!(
                "/durable-stream-agents/{}/{}/forks/{name}/invocations/{}",
                self.agent_id, self.method, self.session
            ),
        }
    }

    fn with_delay(&self, path: String) -> String {
        match self.delay_ms {
            Some(delay_ms) => format!("{path}?delay_ms={delay_ms}"),
            None => path,
        }
    }
}

/// The routes of one fork of a [`StreamSession`].
struct StreamFork {
    manifest: String,
}

impl StreamFork {
    fn manifest(&self) -> String {
        self.manifest.clone()
    }

    fn stream(&self, slot: &str) -> String {
        format!("{}/streams/{slot}", self.manifest)
    }
}

fn native_string(value: impl Into<String>) -> Value {
    serde_json::json!({"kind": "string", "value": value.into()})
}

fn native_constructor_id(value: impl Into<String>) -> Value {
    serde_json::json!({
        "kind": "record",
        "value": {"fields": [native_string(value)]}
    })
}

fn native_input_stream(provisional_ref: Uuid) -> Value {
    serde_json::json!({
        "kind": "record",
        "value": {"fields": [{
            "kind": "stream",
            "value": {"provisionalRef": provisional_ref}
        }]}
    })
}

async fn create(agent: &HttpTestContext, path: &str) -> anyhow::Result<Response> {
    Ok(agent.put(path).send().await?)
}

/// A `200 OK` GET response: its headers and its decoded body.
struct StreamRead<T> {
    headers: HeaderMap,
    value: T,
}

impl<T> StreamRead<T> {
    fn next_offset(&self) -> String {
        header(&self.headers, "stream-next-offset")
    }
}

/// GETs `path`, asserts `200 OK` and decodes the JSON body.
async fn read_json(agent: &HttpTestContext, path: &str) -> anyhow::Result<StreamRead<Value>> {
    let response = agent.get(path).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    Ok(StreamRead {
        headers,
        value: response.json::<Value>().await?,
    })
}

/// GETs `path`, asserts `200 OK` and reads the body bytes.
async fn read_bytes(agent: &HttpTestContext, path: &str) -> anyhow::Result<StreamRead<Vec<u8>>> {
    let response = agent.get(path).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    Ok(StreamRead {
        headers,
        value: response.bytes().await?.to_vec(),
    })
}

/// Closes the input stream at `path` with a bodiless `POST`.
async fn close_input(agent: &HttpTestContext, path: &str) -> anyhow::Result<Response> {
    Ok(agent
        .post(path)
        .header("stream-closed", "true")
        .send()
        .await?)
}

/// The external producer headers of an append.
struct ProducerAppend<'a> {
    id: &'a str,
    epoch: &'a str,
    seq: &'a str,
}

impl ProducerAppend<'_> {
    /// A JSON `POST` to `path` with the producer headers; the caller adds the body.
    fn request(&self, agent: &HttpTestContext, path: &str) -> RequestBuilder {
        agent
            .post(path)
            .header(CONTENT_TYPE, "application/json")
            .header("producer-id", self.id)
            .header("producer-epoch", self.epoch)
            .header("producer-seq", self.seq)
    }
}

/// The worker that the `agent-id` route of the agent `agent_id` reports. Asserts that it is
/// the keyed agent ID of `DurableStreamAgent(agent_id)`.
async fn stream_agent_worker(
    agent: &HttpTestContext,
    agent_id: &str,
) -> anyhow::Result<OwnedAgentId> {
    let reported = agent
        .put(&format!("/durable-stream-agents/{agent_id}/agent-id"))
        .send()
        .await?
        .json::<String>()
        .await?;
    let worker = OwnedAgentId::new(agent.env_id, &AgentId(Uuid::parse_str(&reported)?));
    assert_eq!(
        worker,
        derive_keyed_agent_id(
            &agent.user,
            &agent.component_id,
            &agent_key!("DurableStreamAgent", agent_id.to_string()),
        )
        .await?
    );
    Ok(worker)
}

/// The local stream ID of the session output that the oplog registers.
fn registered_output(oplog: &[PublicOplogEntryWithIndex]) -> LocalStreamId {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamRegistered(params) => {
                let record = StreamRegisteredRecord::from_value(params.record.value()).unwrap();
                (record.session_role == Some(SessionStreamRole::Output))
                    .then_some(LocalStreamId(entry.oplog_index))
            }
            _ => None,
        })
        .expect("registered output")
}

/// Polls `HEAD path` until it reports `stream-closed: true`. Fails at once on a status other
/// than `200 OK`.
async fn wait_for_closed(agent: &HttpTestContext, path: &str) -> anyhow::Result<()> {
    let what = format!("{path} to close");
    within(
        CLOSE_DEADLINE,
        &what,
        poll_until(CLOSE_DEADLINE, POLL_INTERVAL, &what, || async move {
            let response = agent.head(path).send().await?;
            anyhow::ensure!(
                response.status() == StatusCode::OK,
                "HEAD {path} returned {}",
                response.status()
            );
            Ok(
                if response
                    .headers()
                    .get("stream-closed")
                    .is_some_and(|value| value == "true")
                {
                    Ok(())
                } else {
                    Err("not closed".to_string())
                },
            )
        }),
    )
    .await?
}

async fn observations(agent: &HttpTestContext, id: &str) -> anyhow::Result<Vec<u64>> {
    let response = agent
        .put(&format!("/durable-stream-agents/{id}/observations"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    response
        .json::<Vec<String>>()
        .await?
        .into_iter()
        .map(|value| value.parse().map_err(Into::into))
        .collect()
}

async fn wait_for_observations(
    agent: &HttpTestContext,
    id: &str,
    expected: &[u64],
) -> anyhow::Result<()> {
    let what = format!("observations {expected:?}");
    within(
        CLOSE_DEADLINE,
        &what,
        poll_until(CLOSE_DEADLINE, POLL_INTERVAL, &what, || async move {
            let actual = observations(agent, id).await?;
            if actual == expected {
                return Ok(Ok(()));
            }
            eprintln!("waiting for observations {expected:?}, current value is {actual:?}");
            Ok(Err(format!("current value is {actual:?}")))
        }),
    )
    .await?
}

fn assert_transparent_fork(headers: &HeaderMap) {
    for name in [
        "stream-forked-from",
        "stream-fork-offset",
        "stream-fork-sub-offset",
    ] {
        assert!(!headers.contains_key(name));
    }
}

async fn append_json(
    agent: &HttpTestContext,
    path: &str,
    value: Value,
    close: bool,
) -> anyhow::Result<Response> {
    let mut request = agent
        .post(path)
        .header(CONTENT_TYPE, "application/json")
        .json(&value);
    if close {
        request = request.header("stream-closed", "true");
    }
    Ok(request.send().await?)
}

async fn append_bytes(
    agent: &HttpTestContext,
    path: &str,
    content_type: &str,
    value: impl Into<reqwest::Body>,
    close: bool,
) -> anyhow::Result<Response> {
    Ok(agent
        .post(path)
        .header(CONTENT_TYPE, content_type)
        .header("stream-closed", close.to_string())
        .body(value)
        .send()
        .await?)
}

#[test]
#[tag(gol_102)]
#[timeout("120s")]
async fn string_stream_rejects_text_content_type_at_deployment(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let error =
        HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
            .agents(["InvalidDurableStreamAgent"])
            .build(deps)
            .await
            .expect_err("text/plain on stream<string> must fail deployment");
    let Some(golem_client::Error::Item(RegistryServiceDeployEnvironmentError::Error400(body))) =
        error.downcast_ref::<golem_client::Error<RegistryServiceDeployEnvironmentError>>()
    else {
        panic!("expected a 400 deployment error, got {error:#}");
    };
    assert_eq!(body.code, error_code::deployment_validation::FAILED);
    let method_invalid = format!(
        "{}: ",
        error_code::deployment_validation::HTTP_API_AGENT_METHOD_INVALID
    );
    assert!(
        body.errors
            .iter()
            .any(|entry| entry.starts_with(&method_invalid)),
        "missing {method_invalid}entry: {:?}",
        body.errors
    );
    let message = format!("{error:#}");
    assert!(
        message.contains("Durable Streams JSON slot 'input' must use application/json"),
        "unexpected error: {message}"
    );
    Ok(())
}

#[test]
#[tag(gol_102)]
#[timeout("180s")]
async fn customized_json_routes_apply_aliases_and_route_local_load_limits(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("custom-echo");
    let base = stream.manifest();
    let input = stream.stream("messages");
    let output = stream.stream("responses");
    // An agent runs one invocation at a time, and the primary session's open input keeps its
    // invocation running, so the secondary session uses an agent of its own to become ready.
    let secondary = stream.with_agent(
        &format!("{}-secondary", stream.agent_id()),
        "custom-echo-secondary",
    );
    let secondary_input = secondary.stream("secondary-messages");
    let secondary_output = secondary.stream("secondary-responses");

    // The primary route admits one append per window, and the secondary route has its own
    // session and append budget.
    assert_eq!(create(agent, &input).await?.status(), StatusCode::CREATED);
    assert_eq!(agent.head(&input).send().await?.status(), StatusCode::OK);
    let first = append_json(agent, &input, serde_json::json!("héllo 🌍"), false).await?;
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        append_json(agent, &input, serde_json::json!("rate-limited"), false)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    for value in ["secondary-1", "secondary-2"] {
        assert_eq!(
            append_json(agent, &secondary_input, serde_json::json!(value), false)
                .await?
                .status(),
            StatusCode::NO_CONTENT,
            "a separate route family has its own session and append budget"
        );
    }
    assert_eq!(
        append_json(
            agent,
            &secondary_input,
            serde_json::json!("secondary-rate-limited"),
            false,
        )
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // The primary route admits one live reader; the secondary reader does not count.
    let secondary_reader = agent
        .get(&format!("{secondary_input}?offset=now&live=sse"))
        .send()
        .await?;
    assert_eq!(secondary_reader.status(), StatusCode::OK);
    let live = format!("{input}?offset=now&live=sse");
    let first_reader = agent.get(&live).send().await?;
    assert_eq!(first_reader.status(), StatusCode::OK);
    let rejected_reader = agent.get(&live).send().await?;
    assert_eq!(rejected_reader.status(), StatusCode::TOO_MANY_REQUESTS);
    drop((first_reader, secondary_reader));

    // The aliases replace the canonical slot names.
    for canonical in ["input", "$result"] {
        assert_eq!(
            agent.get(&stream.stream(canonical)).send().await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    let manifest = agent.get(&base).send().await?.json::<Value>().await?;
    assert_eq!(
        manifest["streams"],
        serde_json::json!([
            {
                "name": "messages",
                "contentType": "application/json",
                "nextOffset": manifest["streams"][0]["nextOffset"],
                "closed": false,
                "cancelled": false,
                "deleted": false
            },
            {
                "name": "responses",
                "contentType": "application/json",
                "nextOffset": manifest["streams"][1]["nextOffset"],
                "closed": false,
                "cancelled": false,
                "deleted": false
            }
        ])
    );

    // Each route echoes the appends it accepted.
    tokio::time::sleep(RATE_LIMIT_WINDOW).await;
    for path in [&input, &secondary_input] {
        assert_eq!(
            close_input(agent, path).await?.status(),
            StatusCode::NO_CONTENT
        );
    }
    for (path, expected) in [
        (&output, serde_json::json!(["héllo 🌍"])),
        (
            &secondary_output,
            serde_json::json!(["secondary-1", "secondary-2"]),
        ),
    ] {
        wait_for_closed(agent, path).await?;
        assert_eq!(read_json(agent, path).await?.value, expected);
    }

    // The OpenAPI document describes the aliased routes and their limits.
    let openapi = agent
        .get("/openapi.json")
        .send()
        .await?
        .json::<Value>()
        .await?;
    let paths = &openapi["paths"];
    assert!(
        paths["/durable-stream-agents/{id}/custom-echo/invocations/{session}/streams/input"]
            .is_null()
    );
    let input_path =
        &paths["/durable-stream-agents/{id}/custom-echo/invocations/{session}/streams/messages"];
    assert!(input_path["post"].is_object());
    assert!(input_path["delete"].is_object());
    assert!(input_path["get"]["responses"]["429"].is_object());
    assert!(input_path["get"]["responses"]["503"].is_object());
    assert_eq!(
        input_path["get"]["responses"]["200"]["content"]["application/json"]["schema"]["type"],
        "array"
    );
    assert_eq!(
        input_path["get"]["responses"]["200"]["content"]["application/json"]["schema"]["items"]["type"],
        "string"
    );
    assert_eq!(
        input_path["x-golem-stream-slot"]["content-type"],
        "application/json"
    );
    assert!(
        paths["/durable-stream-agents/{id}/custom-echo/invocations/{session}"]["delete"]
            .is_object()
    );
    Ok(())
}

#[test]
#[tag(gol_102)]
#[timeout("180s")]
async fn customized_byte_routes_preserve_mime_sse_and_byte_exact_forks(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    const MIME: &str = "application/vnd.golem.events";
    let stream = StreamSession::new("custom-bytes");
    let base = stream.manifest();
    let input = stream.stream("uploads");
    let output = stream.stream("events");
    let fork = stream.fork("inside-utf8").stream("uploads");

    // The output echoes the uploaded bytes with the custom MIME type.
    let first = append_bytes(agent, &input, MIME, &b"A"[..], false).await?;
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    let fork_offset = header(first.headers(), "stream-next-offset");
    assert_eq!(
        append_bytes(agent, &input, MIME, &b"\xe2\x82\xacZ"[..], true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &output).await?;
    let read = read_bytes(agent, &output).await?;
    assert_eq!(header(&read.headers, CONTENT_TYPE.as_str()), MIME);
    assert_eq!(read.value.as_slice(), b"A\xe2\x82\xacZ");

    let manifest = agent.get(&base).send().await?.json::<Value>().await?;
    let slots = manifest["streams"].as_array().expect("stream manifest");
    assert_eq!(slots.len(), 2);
    for name in ["uploads", "events"] {
        let slot = slots
            .iter()
            .find(|slot| slot["name"] == name)
            .unwrap_or_else(|| panic!("missing public slot {name}"));
        assert_eq!(slot["contentType"], MIME);
    }

    // SSE carries the bytes base64-encoded.
    let sse = agent.get(&format!("{output}?live=sse")).send().await?;
    assert_eq!(
        header(sse.headers(), CONTENT_TYPE.as_str()),
        "text/event-stream"
    );
    assert_eq!(header(sse.headers(), "stream-sse-data-encoding"), "base64");
    let sse_body = sse.text().await?;
    let mut decoded = Vec::new();
    for encoded in sse_data_events(&sse_body) {
        decoded.extend(base64::engine::general_purpose::STANDARD.decode(encoded)?);
    }
    assert_eq!(decoded, b"A\xe2\x82\xacZ");

    // A fork may split a UTF-8 sequence at a byte sub-offset.
    let created = fork_request(agent, &fork, &input)
        .offset(&fork_offset)
        .sub_offset("2")
        .closed()
        .content_type(MIME)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let fork_read = agent.get(&fork).send().await?;
    assert_eq!(header(fork_read.headers(), CONTENT_TYPE.as_str()), MIME);
    assert_eq!(fork_read.bytes().await?.as_ref(), b"A\xe2\x82");

    // The aliases replace the canonical slot names.
    assert_eq!(
        agent.get(&stream.stream("input")).send().await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        agent.get(&stream.stream("$result")).send().await?.status(),
        StatusCode::NOT_FOUND
    );

    // The OpenAPI document describes the byte slots with their MIME type.
    let openapi = agent
        .get("/openapi.json")
        .send()
        .await?
        .json::<Value>()
        .await?;
    let paths = &openapi["paths"];
    for name in ["uploads", "events"] {
        let item = &paths[format!(
            "/durable-stream-agents/{{id}}/custom-bytes/invocations/{{session}}/streams/{name}"
        )];
        assert_eq!(item["x-golem-stream-slot"]["name"], name);
        assert_eq!(item["x-golem-stream-slot"]["content-type"], MIME);
        assert_eq!(item["x-golem-stream-slot"]["representation"], "bytes");
        assert!(item["delete"].is_object());
        assert_eq!(
            item["get"]["responses"]["200"]["content"][MIME]["schema"]["format"],
            "binary"
        );
    }
    assert!(
        paths["/durable-stream-agents/{id}/custom-bytes/invocations/{session}"]["delete"]
            .is_object()
    );
    Ok(())
}

/// Forks the echo input at its empty prefix, after appending to the source when `populated`,
/// and checks that the fork and the source execute independently.
async fn empty_prefix_fork_executes_independently(
    agent: &HttpTestContext,
    populated: bool,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let source = stream.stream("input");
    let fork = stream.fork("empty-prefix");
    let fork_input = fork.stream("input");
    assert_eq!(create(agent, &source).await?.status(), StatusCode::CREATED);
    let empty = agent.head(&source).send().await?;
    let origin = header(empty.headers(), "stream-next-offset");
    if populated {
        assert_eq!(
            append_json(agent, &source, serde_json::json!("source-only"), true)
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    let mut request = fork_request(agent, &fork_input, &source);
    if populated {
        request = request.offset(&origin);
    }
    let created = request.send().await?;
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        created.text().await?
    );

    // The fork starts empty and runs its own invocation.
    let prefix = agent.get(&fork_input).send().await?;
    assert_eq!(prefix.json::<Value>().await?, serde_json::json!([]));
    assert_eq!(
        append_json(agent, &fork_input, serde_json::json!(["fork-only"]), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let output = fork.stream("output");
    wait_for_closed(agent, &output).await?;
    let output = agent.get(&output).send().await?;
    assert_eq!(
        output.json::<Value>().await?,
        serde_json::json!(["fork-only"])
    );

    // The source keeps only its own appends.
    let source_read = agent.get(&source).send().await?;
    assert_eq!(
        source_read.json::<Value>().await?,
        if populated {
            serde_json::json!(["source-only"])
        } else {
            serde_json::json!([])
        }
    );
    if !populated {
        let closed = close_input(agent, &source).await?;
        assert_eq!(closed.status(), StatusCode::NO_CONTENT);
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn empty_prefix_fork_of_an_empty_source_executes_independently(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    empty_prefix_fork_executes_independently(agent, false).await
}

#[test]
#[timeout("120s")]
async fn empty_prefix_fork_of_a_populated_source_executes_independently(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    empty_prefix_fork_executes_independently(agent, true).await
}

#[test]
#[timeout("180s")]
async fn json_forks_share_a_prefix_and_then_diverge_independently(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let source = stream.stream("input");
    let source_output = stream.stream("output");
    let branch = stream.fork("branch");
    let fork = branch.stream("input");
    let fork_output = branch.stream("output");
    let nested = stream.fork("nested").stream("input");
    let fork_manifest = branch.manifest();

    // A fork cannot be created by an append.
    assert_eq!(
        append_json(agent, &fork, serde_json::json!("must-not-create"), false)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        append_json(
            agent,
            &source,
            serde_json::json!(["shared-1", "shared-2"]),
            false
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    let prefix = read_json(agent, &source).await?;
    let fork_offset = prefix.next_offset();
    assert_eq!(prefix.value, serde_json::json!(["shared-1", "shared-2"]));

    // Fork creation is idempotent for the same offset and rejects a different one.
    let created = fork_request(agent, &fork, &source)
        .offset(&fork_offset)
        .json(&serde_json::json!(["fork-1", "fork-2"]))
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(header(created.headers(), "location"), fork);
    assert_transparent_fork(created.headers());

    let repeated = fork_request(agent, &fork, &source)
        .offset(&fork_offset)
        .json(&serde_json::json!(["fork-1", "fork-2"]))
        .send()
        .await?;
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_transparent_fork(repeated.headers());
    let fork_head = agent.head(&fork).send().await?;
    assert_eq!(fork_head.status(), StatusCode::OK);
    assert_transparent_fork(fork_head.headers());
    assert!(fork_head.bytes().await?.is_empty());

    let source_only = append_json(agent, &source, serde_json::json!("source-only"), false).await?;
    assert_eq!(source_only.status(), StatusCode::NO_CONTENT);
    let different_offset = header(source_only.headers(), "stream-next-offset");
    assert_eq!(
        fork_request(agent, &fork, &source)
            .offset(&different_offset)
            .json(&serde_json::json!(["fork-1", "fork-2"]))
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        append_json(agent, &fork, serde_json::json!("fork-only"), false)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    // The fork holds the shared prefix and its own appends, and can be forked again.
    let fork_read = read_json(agent, &fork).await?;
    assert_transparent_fork(&fork_read.headers);
    let nested_offset = fork_read.next_offset();
    assert_eq!(
        fork_read.value,
        serde_json::json!(["shared-1", "shared-2", "fork-1", "fork-2", "fork-only"])
    );

    let nested_created = fork_request(agent, &nested, &fork)
        .offset(&nested_offset)
        .closed()
        .json(&serde_json::json!(["nested-only"]))
        .send()
        .await?;
    assert_eq!(nested_created.status(), StatusCode::CREATED);
    assert_transparent_fork(nested_created.headers());

    assert_eq!(
        append_json(agent, &fork, serde_json::json!("fork-after-nested"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        append_json(agent, &source, serde_json::json!("source-last"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    // Later appends to the source and the fork do not reach the forks below them.
    let nested_read = read_json(agent, &nested).await?;
    assert_transparent_fork(&nested_read.headers);
    assert_eq!(header(&nested_read.headers, "stream-closed"), "true");
    assert_eq!(
        nested_read.value,
        serde_json::json!([
            "shared-1",
            "shared-2",
            "fork-1",
            "fork-2",
            "fork-only",
            "nested-only"
        ])
    );

    for (path, expected) in [
        (
            &source,
            serde_json::json!(["shared-1", "shared-2", "source-only", "source-last"]),
        ),
        (
            &fork,
            serde_json::json!([
                "shared-1",
                "shared-2",
                "fork-1",
                "fork-2",
                "fork-only",
                "fork-after-nested"
            ]),
        ),
    ] {
        assert_eq!(read_json(agent, path).await?.value, expected);
    }

    // The fork's invocation echoes the fork's input.
    wait_for_closed(agent, &source_output).await?;
    wait_for_closed(agent, &fork_output).await?;
    assert_eq!(
        agent
            .get(&fork_output)
            .send()
            .await?
            .json::<Value>()
            .await?,
        serde_json::json!([
            "shared-1",
            "shared-2",
            "fork-1",
            "fork-2",
            "fork-only",
            "fork-after-nested"
        ])
    );

    // The fork's manifest records its origin.
    let manifest = read_json(agent, &fork_manifest).await?.value;
    assert_eq!(manifest["fork"]["sourcePath"], source);
    assert_eq!(manifest["fork"]["forkOffset"], fork_offset);
    assert_eq!(manifest["fork"]["subOffset"], 0);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn closed_output_can_be_forked_but_remains_externally_read_only(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let input = stream.stream("input");
    let source = stream.stream("output");
    let copy = stream.fork("output-copy");
    let copy_output = copy.stream("output");
    let explicit = stream.fork("explicit-terminal").stream("output");

    assert_eq!(
        append_json(agent, &input, serde_json::json!(["one", "two"]), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &source).await?;
    let source_read = read_json(agent, &source).await?;
    let fork_offset = source_read.next_offset();
    assert_eq!(source_read.value, serde_json::json!(["one", "two"]));

    // A fork without an offset copies the whole closed output.
    let created = fork_request(agent, &copy_output, &source).send().await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_transparent_fork(created.headers());
    let read = read_json(agent, &copy_output).await?;
    assert_transparent_fork(&read.headers);
    assert_eq!(read.value, serde_json::json!(["one", "two"]));

    // A fork at the terminal offset is the same fork point.
    let created = fork_request(agent, &explicit, &source)
        .offset(&fork_offset)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let manifest = agent
        .get(&copy.manifest())
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(manifest["fork"]["forkOffset"], fork_offset);

    // A forked output stays read-only.
    let post = append_json(agent, &copy_output, serde_json::json!("forbidden"), false).await?;
    assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(post.headers(), ALLOW.as_str()),
        "PUT, HEAD, GET, DELETE"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn fork_rejects_a_tombstoned_source(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let tombstoned = stream.stream("input");
    let rejected = stream.fork("too-late").stream("input");
    assert_eq!(
        append_json(agent, &tombstoned, serde_json::json!("retained"), false)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let read = agent.get(&tombstoned).send().await?;
    let tombstone_offset = header(read.headers(), "stream-next-offset");
    assert_eq!(
        agent.delete(&tombstoned).send().await?.status(),
        StatusCode::NO_CONTENT
    );

    assert_eq!(
        fork_request(agent, &rejected, &tombstoned)
            .offset(&tombstone_offset)
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn byte_fork_honours_the_sub_offset(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo-bytes");
    let source = stream.stream("input");
    let fork = stream.fork("partial").stream("input");
    let append = agent
        .post(&source)
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(&b"abc"[..])
        .send()
        .await?;
    assert_eq!(append.status(), StatusCode::NO_CONTENT);
    let source_read = read_bytes(agent, &source).await?;
    let fork_offset = source_read.next_offset();
    assert_eq!(source_read.value.as_slice(), b"abc");
    let append = agent
        .post(&source)
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(&b"def"[..])
        .send()
        .await?;
    assert_eq!(append.status(), StatusCode::NO_CONTENT);

    // The fork keeps the first two bytes after the fork offset.
    let created = fork_request(agent, &fork, &source)
        .offset(&fork_offset)
        .sub_offset("2")
        .content_type("application/octet-stream")
        .closed()
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_transparent_fork(created.headers());
    let fork_read = read_bytes(agent, &fork).await?;
    assert_transparent_fork(&fork_read.headers);
    assert_eq!(header(&fork_read.headers, "stream-closed"), "true");
    assert_eq!(fork_read.value.as_slice(), b"abcde");

    // A deleted fork is a tombstone that cannot be created again.
    assert_eq!(
        agent.delete(&fork).send().await?.status(),
        StatusCode::NO_CONTENT
    );
    let recreated = fork_request(agent, &fork, &source)
        .offset(&fork_offset)
        .sub_offset("2")
        .content_type("application/octet-stream")
        .closed()
        .send()
        .await?;
    assert_eq!(recreated.status(), StatusCode::CONFLICT);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_accepts_json_batches_and_is_idempotently_closed(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let input = stream.stream("input");
    let output = stream.stream("output");

    // The first append starts the invocation; later appends advance the offset.
    let batch = append_json(agent, &input, serde_json::json!(["a", "b"]), false).await?;
    assert_eq!(batch.status(), StatusCode::NO_CONTENT);
    assert_invocation_receipt(agent, &batch).await?;
    assert!(!batch.headers().contains_key("stream-closed"));
    let first_offset = header(batch.headers(), "stream-next-offset");
    let single = append_json(agent, &input, serde_json::json!("c"), false).await?;
    assert_eq!(single.status(), StatusCode::NO_CONTENT);
    assert_no_invocation_receipt(&single);
    assert!(header(single.headers(), "stream-next-offset") > first_offset);

    // Closing is idempotent and case-insensitive.
    for value in ["true", "TRUE"] {
        let closed = agent
            .post(&input)
            .header("stream-closed", value)
            .send()
            .await?;
        assert_eq!(closed.status(), StatusCode::NO_CONTENT);
        assert_eq!(header(closed.headers(), "stream-closed"), "true");
    }
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        read_json(agent, &output).await?.value,
        serde_json::json!(["a", "b", "c"])
    );

    // The output is read-only, and a deleted input is gone.
    let read_only = agent
        .post(&output)
        .json(&serde_json::json!("no"))
        .send()
        .await?;
    assert_eq!(read_only.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(read_only.headers(), ALLOW.as_str()),
        "PUT, HEAD, GET, DELETE"
    );

    assert_eq!(
        agent.delete(&input).send().await?.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        append_json(agent, &input, serde_json::json!("gone"), false)
            .await?
            .status(),
        StatusCode::GONE
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_frames_binary_batches(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo-bytes");
    let input = stream.stream("input");
    let output = stream.stream("$result");
    for (bytes, close) in [(&b"\x00\x01\xfe"[..], false), (&b"hello\xff"[..], true)] {
        let response =
            append_bytes(agent, &input, "application/octet-stream", bytes, close).await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    wait_for_closed(agent, &output).await?;
    assert_eq!(
        read_bytes(agent, &output).await?.value.as_slice(),
        b"\x00\x01\xfehello\xff"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_validates_json_records(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo-records");
    let input = stream.stream("input");
    let output = stream.stream("$result");
    assert_eq!(
        append_json(
            agent,
            &input,
            serde_json::json!({"name": "one", "number": 1}),
            false,
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        append_json(
            agent,
            &input,
            serde_json::json!([
                {"name": "two", "number": 2},
                {"name": "three", "number": 3}
            ]),
            false,
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );

    // An invalid record rejects the whole batch and names the item and the field.
    let invalid = append_json(
        agent,
        &input,
        serde_json::json!([
            {"name": "must-not-append", "number": 4},
            {"name": "invalid", "number": "not-a-number"}
        ]),
        false,
    )
    .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let problem = invalid.text().await?;
    let problem_json = serde_json::from_str::<Value>(&problem)?;
    assert_eq!(problem_json["path"], "$[1]");
    assert_eq!(problem_json["status"], 400);
    assert!(problem.contains("$[1]"), "missing item path: {problem}");
    assert!(
        problem.contains("number"),
        "missing field path/detail: {problem}"
    );

    // Only the valid batches reach the output.
    let close = close_input(agent, &input).await?;
    assert_eq!(close.status(), StatusCode::NO_CONTENT);
    wait_for_closed(agent, &output).await?;
    let records = agent.get(&output).send().await?.json::<Value>().await?;
    assert_eq!(
        records,
        serde_json::json!([
            {"name": "one", "number": 1},
            {"name": "two", "number": 2},
            {"name": "three", "number": 3}
        ])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn stream_sequence_conflicts_leave_each_slots_offset_unchanged(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = StreamSession::new("sink-pair");
    let left = session.stream("left");
    let right = session.stream("right");
    let post = |path: &str, sequence: &str, value: &str| {
        agent.post(path).header("stream-seq", sequence).json(value)
    };
    assert_eq!(
        post(&left, "5", "left").send().await?.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(&right, "1", "right").send().await?.status(),
        StatusCode::NO_CONTENT
    );
    let before = agent.head(&left).send().await?;
    let offset = header(before.headers(), "stream-next-offset");
    for sequence in ["5", "4", "10"] {
        assert_eq!(
            post(&left, sequence, "rejected").send().await?.status(),
            StatusCode::CONFLICT
        );
        let after = agent.head(&left).send().await?;
        assert_eq!(header(after.headers(), "stream-next-offset"), offset);
    }
    assert_eq!(
        post(&left, "6", "higher").send().await?.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        close_input(agent, &left).await?.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        close_input(agent, &right).await?.status(),
        StatusCode::NO_CONTENT
    );
    let output = session.stream("$result");
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        read_json(agent, &output).await?.value,
        serde_json::json!([["left", "higher", "right"]])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn lazy_creation_requires_all_query_bound_inputs(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    for method in [Method::PUT, Method::POST] {
        let session = StreamSession::new("prefixed-query");
        let input = session.stream("input");
        let rejected = agent
            .request(method.clone(), &input)
            .header(CONTENT_TYPE, "application/json")
            .body(if method == Method::POST {
                "\"first\""
            } else {
                ""
            })
            .send()
            .await?;
        assert_eq!(
            rejected.status(),
            if method == Method::PUT {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::NOT_FOUND
            }
        );
        assert_eq!(
            agent.get(&session.manifest()).send().await?.status(),
            StatusCode::NOT_FOUND
        );
        let created = agent
            .request(method.clone(), &format!("{input}?prefix=bound:"))
            .header(CONTENT_TYPE, "application/json")
            .body(if method == Method::POST {
                "\"first\""
            } else {
                ""
            })
            .send()
            .await?;
        assert_eq!(
            created.status(),
            if method == Method::PUT {
                StatusCode::CREATED
            } else {
                StatusCode::NO_CONTENT
            }
        );
        assert_eq!(
            append_json(agent, &input, serde_json::json!("last"), true)
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
        let output = session.stream("$result");
        wait_for_closed(agent, &output).await?;
        assert_eq!(
            read_json(agent, &output).await?.value,
            if method == Method::POST {
                serde_json::json!(["bound:first", "bound:last"])
            } else {
                serde_json::json!(["bound:last"])
            }
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_requires_explicit_body_arguments_before_lazy_start(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("prefixed");
    let base = stream.manifest();
    let input = stream.stream("input");
    let output = stream.stream("$result");

    // An append cannot start a method with body arguments; the problem names the PUT.
    let rejected = append_json(agent, &input, serde_json::json!("value"), false).await?;
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
    let problem = rejected.text().await?;
    let problem_json = serde_json::from_str::<Value>(&problem)?;
    assert_eq!(problem_json["path"], "$");
    assert_eq!(problem_json["status"], 404);
    assert!(
        problem.contains("PUT"),
        "missing PUT instruction: {problem}"
    );
    assert!(problem.contains(&base), "missing session URL: {problem}");

    // After the PUT, appends reach the method.
    let created = agent
        .put(&base)
        .json(&serde_json::json!({"prefix": "prefix:"}))
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(
        append_json(agent, &input, serde_json::json!("value"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        agent.get(&output).send().await?.json::<Value>().await?,
        serde_json::json!(["prefix:value"])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_validates_body_content_type_and_control_headers(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let input = StreamSession::new("echo").stream("input");

    // Malformed, mistyped and oversized bodies are rejected.
    for request in [
        agent.post(&input).body("\"missing content type\""),
        agent
            .post(&input)
            .header(CONTENT_TYPE, "application/json")
            .body("not json"),
        agent
            .post(&input)
            .header(CONTENT_TYPE, "application/json")
            .body("[]"),
        agent.post(&input),
        agent.post(&input).header("stream-seq", "").json("bad"),
        agent
            .post(&input)
            .header("stream-seq", "1")
            .header("stream-seq", "2")
            .json("bad"),
    ] {
        assert_eq!(request.send().await?.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        agent
            .post(&input)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body("x")
            .send()
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        agent
            .post(&input)
            .header(CONTENT_TYPE, "application/json")
            .body(vec![b'x'; 1024 * 1024 + 1])
            .send()
            .await?
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        agent
            .post(&input)
            .json(&vec!["tiny"; 4097])
            .send()
            .await?
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // A `stream-closed` value other than `true` does not close the stream.
    let ignored_close = append_json(agent, &input, serde_json::json!("open"), false).await?;
    assert_eq!(ignored_close.status(), StatusCode::NO_CONTENT);
    let ignored_close = agent
        .post(&input)
        .header(CONTENT_TYPE, "application/json")
        .header("stream-closed", "yes")
        .body("\"still-open\"")
        .send()
        .await?;
    assert_eq!(ignored_close.status(), StatusCode::NO_CONTENT);
    assert!(!ignored_close.headers().contains_key("stream-closed"));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn post_input_enforces_external_producer_sequence_and_epoch(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let input = stream.stream("input");
    let output = stream.stream("output");
    let post = |epoch: &str, seq: &str, value: &str| {
        ProducerAppend {
            id: "producer",
            epoch,
            seq,
        }
        .request(agent, &input)
        .body(format!("\"{value}\""))
    };

    // Invalid producer headers are rejected.
    for (epoch, sequence) in [("-1", "0"), ("0", "1.0"), ("9007199254740992", "0")] {
        assert_eq!(
            post(epoch, sequence, "bad").send().await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        agent
            .post(&input)
            .header("producer-id", "producer")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // A sequence gap is rejected; duplicates are acknowledged without appending.
    let initial_gap = post("7", "1", "gap").send().await?;
    assert_eq!(initial_gap.status(), StatusCode::CONFLICT);
    assert_eq!(header(initial_gap.headers(), "producer-expected-seq"), "0");
    assert_eq!(header(initial_gap.headers(), "producer-received-seq"), "1");
    assert_invocation_receipt(agent, &initial_gap).await?;

    let first = post("7", "0", "zero")
        .header("stream-seq", "5")
        .send()
        .await?;
    assert_eq!(first.status(), StatusCode::OK);
    assert_no_invocation_receipt(&first);
    let first_offset = header(first.headers(), "stream-next-offset");
    let second = post("7", "1", "one")
        .header("stream-seq", "6")
        .send()
        .await?;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(header(second.headers(), "producer-seq"), "1");
    // Producer retries take precedence over Stream-Seq and do not advance it.
    let duplicate = post("7", "0", "ignored")
        .header("stream-seq", "9")
        .send()
        .await?;
    assert_eq!(duplicate.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        header(duplicate.headers(), "stream-next-offset"),
        first_offset
    );
    assert_eq!(header(duplicate.headers(), "producer-seq"), "1");

    // A gap conflicts, an older epoch is fenced and a newer epoch restarts the sequence.
    let gap = post("7", "3", "gap").send().await?;
    assert_eq!(gap.status(), StatusCode::CONFLICT);
    assert_eq!(header(gap.headers(), "producer-expected-seq"), "2");
    assert_eq!(header(gap.headers(), "producer-received-seq"), "3");
    let fenced = post("6", "2", "fenced").send().await?;
    assert_eq!(fenced.status(), StatusCode::FORBIDDEN);
    assert_eq!(header(fenced.headers(), "producer-epoch"), "7");

    let new_epoch = post("8", "0", "new-epoch")
        .header("stream-seq", "7")
        .send()
        .await?;
    assert_eq!(new_epoch.status(), StatusCode::OK);
    assert_eq!(header(new_epoch.headers(), "producer-seq"), "0");

    // A retried close is acknowledged; an append after the close conflicts.
    let closed = post("8", "1", "closed")
        .header("stream-seq", "8")
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(closed.status(), StatusCode::OK);
    let final_offset = header(closed.headers(), "stream-next-offset");
    let retried = post("8", "1", "different")
        .header("stream-seq", "8")
        .header("stream-closed", "true")
        .send()
        .await?;
    assert_eq!(retried.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(retried.headers(), "producer-seq"), "1");
    assert_eq!(
        header(retried.headers(), "stream-next-offset"),
        final_offset
    );

    let after_close = post("8", "2", "after-close").send().await?;
    assert_eq!(after_close.status(), StatusCode::CONFLICT);
    assert_eq!(header(after_close.headers(), "stream-closed"), "true");
    assert_eq!(
        header(after_close.headers(), "stream-next-offset"),
        final_offset
    );

    // Only the accepted appends reach the output.
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        agent.get(&output).send().await?.json::<Value>().await?,
        serde_json::json!(["zero", "one", "new-epoch", "closed"])
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn post_input_offsets_and_retry_survive_reconstruction(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let worker = stream_agent_worker(agent, stream.agent_id()).await?;
    let input = stream.stream("input");
    let output = stream.stream("output");

    // Each producer append advances the offset.
    let mut offsets = Vec::new();
    for sequence in 0..100 {
        let response = ProducerAppend {
            id: "sequential",
            epoch: "0",
            seq: &sequence.to_string(),
        }
        .request(agent, &input)
        .json(&format!("value-{sequence:03}"))
        .send()
        .await?;
        assert_eq!(response.status(), StatusCode::OK, "sequence {sequence}");
        offsets.push(header(response.headers(), "stream-next-offset"));
    }
    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));

    tokio::time::sleep(APPEND_WINDOW).await;

    agent.user.simulated_crash(&worker).await?;

    // After reconstruction, a retry of the last append is a duplicate at the same offset.
    let retry = ProducerAppend {
        id: "sequential",
        epoch: "0",
        seq: "99",
    }
    .request(agent, &input)
    .header("stream-closed", "true")
    .json("value-099")
    .send()
    .await?;
    assert_eq!(retry.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(retry.headers(), "stream-next-offset"), offsets[99]);
    assert_eq!(header(retry.headers(), "producer-seq"), "99");

    let close = close_input(agent, &input).await?;
    assert_eq!(close.status(), StatusCode::NO_CONTENT);
    wait_for_closed(agent, &output).await?;
    let values = agent
        .get(&output)
        .send()
        .await?
        .json::<Vec<String>>()
        .await?;
    assert_eq!(
        values,
        (0..100)
            .map(|i| format!("value-{i:03}"))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn json_result_lifecycle_and_methods(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("json/3").delayed(0);
    let json = stream.stream("$result");
    let session_path = stream.manifest();

    // Invalid PUTs do not create the session.
    let absent = agent.head(&json).send().await?;
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);

    let rejected = agent
        .put(&json)
        .body("ignored input must not create a session")
        .send()
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_no_invocation_receipt(&rejected);
    let mismatch = agent
        .put(&json)
        .header(CONTENT_TYPE, "application/octet-stream")
        .send()
        .await?;
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(
        agent.head(&json).send().await?.status(),
        StatusCode::NOT_FOUND
    );

    // A repeated PUT attaches to the same invocation.
    let first = create(agent, &json).await?;
    assert_eq!(first.status(), StatusCode::CREATED);
    let receipt = assert_invocation_receipt(agent, &first).await?;
    assert_eq!(
        header(first.headers(), CONTENT_TYPE.as_str()),
        "application/json"
    );
    assert!(first.headers().contains_key("stream-next-offset"));
    let repeated = agent
        .put(&json)
        .header("Idempotency-Key", "unrelated-external-key")
        .send()
        .await?;
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_eq!(assert_invocation_receipt(agent, &repeated).await?, receipt);
    assert_eq!(
        agent
            .put(&json)
            .body("must not be discarded on attach either")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // HEAD reports the slot without a body; GET reads the result.
    let head = agent.head(&json).send().await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(
        header(head.headers(), CONTENT_TYPE.as_str()),
        "application/json"
    );
    assert_eq!(header(head.headers(), CACHE_CONTROL.as_str()), "no-store");
    assert_no_invocation_receipt(&head);
    assert!(head.bytes().await?.is_empty());

    wait_for_closed(agent, &json).await?;
    assert_eq!(
        read_json(agent, &json).await?.value,
        serde_json::json!(["message-0000", "message-0001", "message-0002"])
    );

    let response = agent.post(&json).send().await?;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        header(response.headers(), ALLOW.as_str()),
        "PUT, HEAD, GET, DELETE"
    );

    // Deleting the finished session keeps the closed result.
    for _ in 0..2 {
        assert_eq!(
            agent.delete(&session_path).send().await?.status(),
            StatusCode::NO_CONTENT
        );
    }
    let ended = read_json(agent, &json).await?;
    assert_eq!(header(&ended.headers, "stream-closed"), "true");
    assert!(!ended.headers.contains_key("stream-cancelled"));
    assert_eq!(
        ended.value,
        serde_json::json!(["message-0000", "message-0001", "message-0002"])
    );

    // A deleted slot is a tombstone.
    assert_eq!(
        agent.delete(&json).send().await?.status(),
        StatusCode::NO_CONTENT
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::DELETE,
        Method::PUT,
    ] {
        let expected = if method == Method::PUT {
            StatusCode::CONFLICT
        } else {
            StatusCode::GONE
        };
        assert_eq!(
            agent.request(method, &json).send().await?.status(),
            expected
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn byte_result_catch_up_advances_the_offset(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let bytes_path = StreamSession::new("bytes/260").delayed(0).stream("$result");
    assert_eq!(
        create(agent, &bytes_path).await?.status(),
        StatusCode::CREATED
    );
    let head = agent.head(&bytes_path).send().await?;
    assert_eq!(
        header(head.headers(), CONTENT_TYPE.as_str()),
        "application/octet-stream"
    );
    wait_for_closed(agent, &bytes_path).await?;

    // Each catch-up read advances the offset until the reader is up to date.
    let mut offset = "-1".to_owned();
    let mut bytes = Vec::new();
    loop {
        let read = read_bytes(agent, &format!("{bytes_path}&offset={offset}")).await?;
        let done = read
            .headers
            .get("stream-up-to-date")
            .is_some_and(|value| value == "true");
        let next = read.next_offset();
        bytes.extend_from_slice(&read.value);
        if done {
            break;
        }
        assert_ne!(
            next, offset,
            "catch-up must advance while more bytes remain"
        );
        offset = next;
    }
    assert_eq!(bytes, (0..260).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn echo_slots_report_the_json_content_type(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    assert_eq!(
        create(agent, &stream.stream("input")).await?.status(),
        StatusCode::CREATED
    );
    for slot in ["input", "output"] {
        let response = agent.head(&stream.stream(slot)).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(response.headers(), CONTENT_TYPE.as_str()),
            "application/json"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn generated_session_location_and_manifest(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let base = format!("/durable-stream-agents/generated-{}/json/2", Uuid::new_v4());

    // A PUT on the method route generates a session below it.
    let created = create(agent, &format!("{base}?delay_ms=0")).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let receipt = assert_invocation_receipt(agent, &created).await?;
    let location = header(created.headers(), "location");
    let session = location
        .strip_prefix(&format!("{base}/invocations/"))
        .expect("Location must identify a session below the original method URL");
    assert_eq!(Uuid::parse_str(session)?.to_string(), session);
    let stream = format!("{location}/streams/$result");
    wait_for_closed(agent, &stream).await?;
    wait_for_outcome(agent, &location).await?;

    // The session manifest describes the closed result slot.
    let metadata = agent.get(&location).send().await?;
    assert_eq!(metadata.status(), StatusCode::OK);
    assert_eq!(header(metadata.headers(), "cache-control"), "no-store");
    assert_no_invocation_receipt(&metadata);
    let metadata = metadata.json::<Value>().await?;
    assert_eq!(metadata["session"], session);
    assert_eq!(metadata["closed"], true);
    let slots = metadata["streams"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["name"], "$result");
    assert_eq!(slots[0]["contentType"], "application/json");
    assert_eq!(slots[0]["closed"], true);
    assert_eq!(slots[0]["cancelled"], false);
    assert_eq!(
        slots[0]["terminal"],
        serde_json::json!({"kind": "finished"})
    );
    assert_eq!(
        metadata["outcome"],
        serde_json::json!({"kind": "completed"})
    );

    let head = agent.head(&location).send().await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(head.headers(), "content-type"), "application/json");
    assert_eq!(header(head.headers(), "stream-closed"), "true");
    assert!(head.bytes().await?.is_empty());

    // A PUT on the location replays the session; different arguments conflict.
    let replay = agent
        .put(&format!("{location}?delay_ms=0"))
        .header("Idempotency-Key", "different-from-session-identity")
        .send()
        .await?;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(assert_invocation_receipt(agent, &replay).await?, receipt);
    let conflict = create(agent, &format!("{location}?delay_ms=1")).await?;
    assert_eq!(conflict.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_no_invocation_receipt(&conflict);
    assert_eq!(
        header(conflict.headers(), "content-type"),
        "application/problem+json"
    );
    assert_eq!(
        conflict.json::<serde_json::Value>().await?["error"],
        "idempotency-key-conflict"
    );
    assert_eq!(
        read_json(agent, &stream).await?.value,
        serde_json::json!(["message-0000", "message-0001"])
    );

    // A session ID that is not a canonical UUID cannot be created, so it names nothing.
    for session in [
        "not-a-uuid".to_string(),
        Uuid::new_v4().to_string().to_uppercase(),
    ] {
        let path = format!("{base}/invocations/{session}");
        let refused = create(agent, &format!("{path}?delay_ms=0")).await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{session}");
        assert_no_invocation_receipt(&refused);
        assert_eq!(
            agent.head(&path).send().await?.status(),
            StatusCode::NOT_FOUND,
            "{session}"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_re_created_agent_starts_a_new_invocation_for_an_old_session(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let name = format!("re-created-{}", Uuid::new_v4());
    let session = Uuid::new_v4();
    let location = format!("/durable-stream-agents/{name}/json/2/invocations/{session}");
    let stream = format!("{location}/streams/$result");

    let created = create(agent, &format!("{location}?delay_ms=0")).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let first = assert_invocation_receipt(agent, &created).await?;
    wait_for_closed(agent, &stream).await?;

    // The session's invocation lives in the agent's oplog, so it goes with the agent.
    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", name.clone()),
    )
    .await?;
    agent.user.delete_worker(&worker).await?;
    assert_eq!(
        agent.head(&location).send().await?.status(),
        StatusCode::NOT_FOUND
    );

    let created = create(agent, &format!("{location}?delay_ms=0")).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let second = assert_invocation_receipt(agent, &created).await?;
    assert_ne!(second, first);
    wait_for_closed(agent, &stream).await?;
    assert_eq!(
        read_json(agent, &stream).await?.value,
        serde_json::json!(["message-0000", "message-0001"])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn expiry_headers_are_validated_and_reported(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    // A zero TTL expires the stream at once.
    let zero_path = StreamSession::new("echo").stream("input");
    let zero = agent
        .put(&zero_path)
        .header("stream-ttl", "0")
        .send()
        .await?;
    assert_eq!(zero.status(), StatusCode::CREATED);
    assert_eq!(header(zero.headers(), "stream-ttl"), "0");
    let expired = agent.head(&zero_path).send().await?;
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        header(expired.headers(), CACHE_CONTROL.as_str()),
        "no-store"
    );

    // The TTL is reported and is part of the creation identity.
    let path = StreamSession::new("echo").stream("input");
    let created = agent.put(&path).header("stream-ttl", "2").send().await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(header(created.headers(), "stream-ttl"), "2");
    assert_eq!(
        header(created.headers(), CACHE_CONTROL.as_str()),
        "no-store"
    );

    let head = agent.head(&path).send().await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(head.headers(), "stream-ttl"), "2");
    assert_eq!(header(head.headers(), CACHE_CONTROL.as_str()), "no-store");
    assert_eq!(
        agent
            .put(&path)
            .header("stream-ttl", "2")
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        agent.put(&path).send().await?.status(),
        StatusCode::CONFLICT
    );

    // Malformed, conflicting and past expiries are rejected; an absolute expiry is normalised.
    for invalid in ["01", "-1", "+1", "1 0"] {
        let path = StreamSession::new("echo").stream("input");
        assert_eq!(
            agent
                .put(&path)
                .header("stream-ttl", invalid)
                .send()
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
            "{invalid:?}"
        );
    }
    let path = StreamSession::new("echo").stream("input");
    assert_eq!(
        agent
            .put(&path)
            .header("stream-ttl", "1")
            .header("stream-expires-at", "2099-01-01T00:00:00Z")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let absolute = "2099-01-01T00:00:00Z";
    let path = StreamSession::new("echo").stream("input");
    let created = agent
        .put(&path)
        .header("stream-expires-at", "2099-01-01T01:00:00+01:00")
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(header(created.headers(), "stream-expires-at"), absolute);
    let path = StreamSession::new("echo").stream("input");
    assert_eq!(
        agent
            .put(&path)
            .header("stream-expires-at", "2000-01-01T00:00:00Z")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

/// Everything of a response that a client can compare, without the time and the request's own
/// trace.
async fn observable(response: Response) -> anyhow::Result<(StatusCode, HeaderMap, Vec<u8>)> {
    let status = response.status();
    let mut headers = response.headers().clone();
    headers.remove("date");
    headers.remove("traceparent");
    headers.remove("tracestate");
    Ok((status, headers, response.bytes().await?.to_vec()))
}

/// After its expiry, a session answers like a session that never existed. Only a request that
/// would create it learns that the ID was used, also after the agent is reconstructed.
#[test]
#[timeout("120s")]
async fn an_expired_session_looks_unknown_and_its_id_is_not_reused(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let expired = StreamSession::new("echo");
    let created = agent
        .put(&expired.stream("input"))
        .header("stream-ttl", "0")
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let unknown = StreamSession {
        session: Uuid::new_v4().to_string(),
        ..expired.with_agent(expired.agent_id(), "echo")
    };

    let resources = |stream: &StreamSession| {
        [
            stream.manifest(),
            stream.stream("input"),
            stream.stream("output"),
        ]
    };
    for (expired_path, unknown_path) in resources(&expired).iter().zip(&resources(&unknown)) {
        for method in [Method::GET, Method::HEAD, Method::DELETE] {
            let actual = agent.request(method.clone(), expired_path).send().await?;
            let actual = observable(actual).await?;
            let reference = agent.request(method.clone(), unknown_path).send().await?;
            assert_eq!(actual.0, StatusCode::NOT_FOUND, "{method} {expired_path}");
            assert_eq!(
                actual,
                observable(reference).await?,
                "{method} {expired_path}"
            );
        }
    }
    // Neither the session itself nor an output accepts an append, so these create nothing.
    for (expired_path, unknown_path) in [
        (expired.manifest(), unknown.manifest()),
        (expired.stream("output"), unknown.stream("output")),
    ] {
        let actual = append_json(agent, &expired_path, serde_json::json!("x"), false).await?;
        let actual = observable(actual).await?;
        let reference = append_json(agent, &unknown_path, serde_json::json!("x"), false).await?;
        assert_eq!(actual.0, StatusCode::NOT_FOUND, "POST {expired_path}");
        assert_eq!(actual, observable(reference).await?, "POST {expired_path}");
    }

    assert_creating_requests_find_expired_id(agent, &expired).await?;
    let worker = stream_agent_worker(agent, expired.agent_id()).await?;
    agent.user.simulated_crash(&worker).await?;
    assert_creating_requests_find_expired_id(agent, &expired).await?;
    assert_eq!(
        agent.head(&expired.manifest()).send().await?.status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}

/// An exact retry of a creation with an absolute deadline has a past deadline once the session
/// expired. The past deadline is refused first, so it hides that the ID was used.
#[test]
#[timeout("120s")]
async fn a_past_deadline_is_refused_before_the_expired_session_id(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let manifest = stream.manifest();
    let deadline = (jiff::Timestamp::now() + EXPIRING_SESSION_TTL).to_string();
    let put = || {
        agent
            .put(&manifest)
            .header("stream-expires-at", deadline.as_str())
            .send()
    };
    assert_eq!(put().await?.status(), StatusCode::CREATED);
    let path = manifest.as_str();
    poll_until(
        CLOSE_DEADLINE,
        POLL_INTERVAL,
        "the session to expire",
        || async move {
            let status = agent.head(path).send().await?.status();
            Ok(if status == StatusCode::NOT_FOUND {
                Ok(())
            } else {
                Err(format!("HEAD returned {status}"))
            })
        },
    )
    .await?;

    assert_eq!(put().await?.status(), StatusCode::BAD_REQUEST);
    assert_creating_requests_find_expired_id(agent, &stream).await
}

/// Asserts that each request that creates the session `stream` answers
/// `409 idempotency-key-expired`.
async fn assert_creating_requests_find_expired_id(
    agent: &HttpTestContext,
    stream: &StreamSession,
) -> anyhow::Result<()> {
    let input = stream.stream("input");
    let responses = [
        ("session PUT", create(agent, &stream.manifest()).await?),
        ("input PUT", create(agent, &input).await?),
        ("output PUT", create(agent, &stream.stream("output")).await?),
        (
            "input POST",
            append_json(agent, &input, serde_json::json!("again"), false).await?,
        ),
    ];
    for (request, response) in responses {
        assert_eq!(response.status(), StatusCode::CONFLICT, "{request}");
        assert_no_invocation_receipt(&response);
        assert_eq!(
            header(response.headers(), "content-type"),
            "application/problem+json",
            "{request}"
        );
        assert_eq!(
            response.json::<Value>().await?["error"],
            "idempotency-key-expired",
            "{request}"
        );
    }
    Ok(())
}

/// Expiry interrupts an open stream: a long-poll that waits for data and an SSE response that
/// already sent its headers both end as cancelled, not as a clean end.
#[test]
#[timeout("120s")]
async fn expiry_ends_an_open_live_read_as_cancelled(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    // The second item comes long after the expiry.
    let stream = StreamSession::new("cancellation-output/5").delayed(20_000);
    let output = stream.stream("$result");
    let created = agent
        .put(&output)
        .header("stream-ttl", EXPIRING_SESSION_TTL.as_secs())
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let output_path = output.as_str();
    let first = within(CLOSE_DEADLINE, "the first item", async {
        loop {
            let read = read_json(agent, output_path).await?;
            if read.value != serde_json::json!([]) {
                return Ok::<_, anyhow::Error>(read);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await??;
    assert_eq!(first.value, serde_json::json!(["cancel-0"]));

    // The recorded first item answers at once, so the headers precede the expiry.
    let sse = agent
        .get(&format!("{output}&offset=-1&live=sse"))
        .send()
        .await?;
    assert_eq!(sse.status(), StatusCode::OK);
    assert!(!sse.headers().contains_key("stream-cancelled"));

    let live = agent
        .get(&format!(
            "{output}&offset={}&live=long-poll",
            first.next_offset()
        ))
        .send()
        .await?;
    assert_eq!(live.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(live.headers(), "stream-closed"), "true");
    assert_eq!(header(live.headers(), "stream-cancelled"), "true");
    let events = within(CLOSE_DEADLINE, "the SSE response to end", sse.text()).await??;
    let last_control = events
        .lines()
        .filter_map(|line| line.strip_prefix("data: {"))
        .next_back()
        .unwrap_or_else(|| panic!("no control event in {events}"));
    let last_control: Value = serde_json::from_str(&format!("{{{last_control}"))?;
    assert_eq!(last_control["streamClosed"], true, "{events}");
    assert_eq!(last_control["streamCancelled"], true, "{events}");
    assert_eq!(
        agent.head(&output).send().await?.status(),
        StatusCode::NOT_FOUND
    );

    let worker = stream_agent_worker(agent, stream.agent_id()).await?;
    let terminals = agent
        .user
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?
        .stream_terminal_records()?;
    assert!(
        matches!(
            terminals.as_slice(),
            [(_, terminal)] if matches!(
                terminal.terminal,
                StreamTerminal::Failed(StreamError::Interrupted(_))
            )
        ),
        "{terminals:?}"
    );
    Ok(())
}

/// Expiry does not end the invocation: it runs to its end, and its outcome stays readable by its
/// ID.
#[test]
#[timeout("120s")]
async fn an_expired_session_keeps_its_invocation_running(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let gated = start_gated_output(agent, &session, Some(EXPIRING_SESSION_TTL)).await?;
    let path = gated.path.as_str();
    within(
        CLOSE_DEADLINE,
        "the session to expire",
        poll_until(
            CLOSE_DEADLINE,
            POLL_INTERVAL,
            "the session to expire",
            || async move {
                let status = agent.head(path).send().await?.status();
                Ok(if status == StatusCode::NOT_FOUND {
                    Ok(())
                } else {
                    Err(format!("HEAD returned {status}"))
                })
            },
        ),
    )
    .await??;

    let invocation = gated.invocation.to_string();
    let running = invocation_by_id(agent, &invocation).await?;
    assert!(
        running.result.is_none(),
        "the expiry ended the invocation: {running:?}"
    );
    agent
        .user
        .complete_promise(&agent.env_id, &gated.release, Vec::new())
        .await?;
    // This method runs after the gated invocation settles. Its marker proves that the guest passed
    // the gate.
    assert_eq!(
        observations(agent, &format!("ds3-{session}")).await?,
        vec![0, 0, 0, 0, 0, 1, 0]
    );
    let ended = invocation_by_id(agent, &invocation).await?;
    assert!(
        matches!(ended.result, Some(InvocationOutcome::Method(_))),
        "{ended:?}"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn scalar_argument_does_not_hide_named_output(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("shadow/payload");
    let base = stream.manifest();
    let path = stream.stream("output");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    wait_for_closed(agent, &path).await?;
    assert_eq!(
        read_json(agent, &path).await?.value,
        serde_json::json!(["payload"])
    );
    let manifest = read_json(agent, &base).await?.value;
    let slots = manifest["streams"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["name"], "output");
    Ok(())
}

#[test]
#[timeout("120s")]
async fn phantom_and_ephemeral_sessions_have_stable_distinct_identities(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    // One session ID on two routes names two sessions, each with its own agent.
    let session = Uuid::new_v4().to_string();
    let mut agents = Vec::new();
    for mode in ["phantom", "ephemeral"] {
        let base = format!("/{mode}-stream-agents/identity/first");
        let path = format!("{base}/invocations/{session}/streams/$result");

        // A named session is stable and bound to its constructor.
        assert_eq!(
            create(agent, &path).await?.status(),
            StatusCode::CREATED,
            "{mode}"
        );
        wait_for_closed(agent, &path).await?;
        assert_eq!(create(agent, &path).await?.status(), StatusCode::OK);
        let mismatch =
            format!("/{mode}-stream-agents/identity/second/invocations/{session}/streams/$result");
        assert_eq!(
            create(agent, &mismatch).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let data = agent.get(&path).send().await?;
        assert_eq!(data.status(), StatusCode::OK);
        let first = data.json::<Vec<String>>().await?;
        assert_eq!(first.len(), 2);
        assert_eq!(first[0], "first");

        // A generated session addresses a distinct agent.
        let created = create(agent, &base).await?;
        assert_eq!(created.status(), StatusCode::CREATED);
        let generated = header(created.headers(), "location");
        let generated_path = format!("{generated}/streams/$result");
        wait_for_closed(agent, &generated_path).await?;
        let data = agent.get(&generated_path).send().await?;
        assert_eq!(data.status(), StatusCode::OK);
        let second = data.json::<Vec<String>>().await?;
        assert_eq!(second.len(), 2);
        assert_eq!(second[0], "first");
        assert_ne!(
            first[1], second[1],
            "different sessions must address distinct {mode} agents"
        );
        agents.push(first[1].clone());
    }
    assert_ne!(agents[0], agents[1]);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn session_put_binds_body_query_header_and_path(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let base = StreamSession::new("bound/route-value").manifest();
    let session_url = format!("{base}?count=3");
    let stream = format!("{base}/streams/$result?count=3");
    assert_eq!(
        create(agent, &stream).await?.status(),
        StatusCode::BAD_REQUEST
    );

    // A PUT with a missing or mistyped argument does not create the session.
    for request in [
        agent
            .put(&format!("{base}?count=3&v=3"))
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": "body-value"})),
        agent
            .put(&session_url)
            .json(&serde_json::json!({"message": "body-value"})),
        agent
            .put(&session_url)
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": 42})),
        agent
            .put(&session_url)
            .header("x-label", "header-value")
            .json(&serde_json::json!("body-value")),
    ] {
        assert_eq!(request.send().await?.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            agent.head(&session_url).send().await?.status(),
            StatusCode::NOT_FOUND
        );
    }

    // The same arguments attach to the session; different ones conflict.
    let mut receipt = None;
    for expected in [StatusCode::CREATED, StatusCode::OK] {
        let response = agent
            .put(&session_url)
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": "body-value"}))
            .send()
            .await?;
        assert_eq!(response.status(), expected);
        let current = assert_invocation_receipt(agent, &response).await?;
        if let Some(previous) = &receipt {
            assert_eq!(&current, previous);
        }
        receipt = Some(current);
    }
    for (label, message) in [
        ("different-header", "body-value"),
        ("header-value", "different-body"),
    ] {
        let response = agent
            .put(&session_url)
            .header("x-label", label)
            .json(&serde_json::json!({"message": message}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_no_invocation_receipt(&response);
    }

    // Unknown query parameters are rejected on every session and stream route.
    for (method, path) in [
        (Method::PUT, format!("{base}?count=3&v=3")),
        (Method::HEAD, format!("{base}?v=3")),
        (Method::DELETE, format!("{base}?v=3")),
        (
            Method::GET,
            format!("{base}/streams/$result?offset=now&v=3"),
        ),
        (Method::DELETE, format!("{base}/streams/$result?v=3")),
    ] {
        let response = agent
            .request(method, &path)
            .header("x-label", "header-value")
            .json(&serde_json::json!({"message": "body-value"}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }

    // A PUT on the existing slot attaches to the same invocation.
    let existing_slot = agent
        .put(&stream)
        .header("Idempotency-Key", "unrelated-slot-key")
        .send()
        .await?;
    assert_eq!(existing_slot.status(), StatusCode::OK);
    assert_eq!(
        Some(assert_invocation_receipt(agent, &existing_slot).await?),
        receipt
    );

    // The method received every bound argument.
    wait_for_closed(agent, &stream).await?;
    assert_eq!(
        read_json(agent, &stream).await?.value,
        serde_json::json!([
            "route-value|header-value|0|body-value",
            "route-value|header-value|1|body-value",
            "route-value|header-value|2|body-value"
        ])
    );
    let read_without_arguments =
        read_json(agent, &format!("{base}/streams/$result?offset=now")).await?;
    assert_eq!(read_without_arguments.value, serde_json::json!([]));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn session_conflicts_unknown_slots_and_offsets(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("isolated-a/2");
    let path = stream.stream("$result");
    let changed_args = stream
        .with_agent(stream.agent_id(), "isolated-a/3")
        .stream("$result");
    let other_method = stream
        .with_agent(stream.agent_id(), "isolated-b/2")
        .stream("$result");

    // A session ID is bound to the arguments of its method, not to the method.
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    assert_eq!(
        create(agent, &changed_args).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        create(agent, &other_method).await?.status(),
        StatusCode::CREATED
    );
    for (stream, expected) in [
        (&path, serde_json::json!(["a-0", "a-1"])),
        (&other_method, serde_json::json!(["b-0", "b-1"])),
    ] {
        wait_for_closed(agent, stream).await?;
        assert_eq!(create(agent, stream).await?.status(), StatusCode::OK);
        assert_eq!(read_json(agent, stream).await?.value, expected);
    }

    // Unknown slots are not found, in an existing and in a new session.
    let unknown = stream.stream("missing");
    assert_eq!(
        agent.get(&unknown).send().await?.status(),
        StatusCode::NOT_FOUND
    );
    let fresh_unknown = StreamSession::new("isolated-a/2").stream("missing");
    assert_eq!(
        agent.get(&fresh_unknown).send().await?.status(),
        StatusCode::NOT_FOUND
    );

    // A malformed offset is rejected; `now` and offsets beyond the tail read nothing.
    let malformed = format!("{path}?offset=not-an-offset");
    assert_eq!(
        agent.get(&malformed).send().await?.status(),
        StatusCode::BAD_REQUEST
    );
    let now = read_json(agent, &format!("{path}?offset=now")).await?;
    assert_eq!(now.value, serde_json::json!([]));

    let beyond = read_json(
        agent,
        &format!("{path}?offset=0100000000000000ffffffffffffffff0000000000000000"),
    )
    .await?;
    assert_eq!(beyond.value, serde_json::json!([]));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn websocket_and_http_sessions_have_isolated_identities(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let input_path = stream.stream("input");
    let input_reference = Uuid::new_v4();

    // A websocket invocation uses the session ID as its idempotency key.
    let mut socket =
        PublicInvocationSocket::connect(&agent.user.deps, agent.env_id, Some(&agent.user.token))
            .await?;
    socket
        .send(&PublicClientMessage::InvocationStart {
            attempt_id: Uuid::new_v4(),
            config: Vec::new(),
            idempotency_key: stream.session().to_string(),
            method_parameters: native_input_stream(input_reference).try_into()?,
            selector: Box::new(InvocationSelector {
                agent_type: "DurableStreamAgent".into(),
                application: agent.application_name.clone(),
                target: PublicAgentTarget::Key {
                    constructor_parameters: native_constructor_id(stream.agent_id()),
                },
                environment: agent.environment_name.clone(),
                method: "echo".into(),
            }),
            version: INVOCATION_SESSION_VERSION,
        })
        .await?;
    let accepted = socket.receive_stream_readiness().await?;
    let mappings = match accepted {
        PublicServerMessage::InvocationAccepted { mappings, .. }
        | PublicServerMessage::InvocationReady { mappings, .. } => mappings,
        other => anyhow::bail!("invocation was not accepted: {other:?}"),
    };
    let input_channel = mappings
        .iter()
        .find(|mapping| mapping.provisional_ref == Some(input_reference))
        .ok_or_else(|| anyhow::anyhow!("missing input mapping"))?
        .channel;
    socket
        .send(&PublicClientMessage::InputStreamItem {
            channel: input_channel,
            sequence: DecimalU64(0),
            value: native_string("ws-first"),
            version: INVOCATION_SESSION_VERSION,
        })
        .await?;
    let mut output = Vec::new();
    loop {
        if let PublicServerMessage::OutputStreamItem { value, .. } = socket.receive().await? {
            output.push(value);
            break;
        }
    }

    // The websocket invocation does not create the HTTP session.
    for method in [Method::GET, Method::HEAD, Method::DELETE] {
        let response = agent.request(method, &input_path).send().await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    // The HTTP session is a second invocation of the same agent, so it stays queued while the
    // websocket invocation runs, and its append is acknowledged only after it becomes ready.
    let http_append = append_json(agent, &input_path, serde_json::json!("http-only"), true);
    let websocket = async {
        socket
            .send(&PublicClientMessage::InputStreamItem {
                channel: input_channel,
                sequence: DecimalU64(1),
                value: native_string("ws-last"),
                version: INVOCATION_SESSION_VERSION,
            })
            .await?;
        socket
            .send(&PublicClientMessage::StreamEnd {
                channel: input_channel,
                direction: PublicStreamDirection::Input,
                outcome: PublicStreamOutcome::Finished,
                sequence: DecimalU64(2),
                version: INVOCATION_SESSION_VERSION,
            })
            .await?;
        loop {
            match socket.receive().await? {
                PublicServerMessage::OutputStreamItem { value, .. } => output.push(value),
                PublicServerMessage::InvocationFinished { outcome, .. } => {
                    assert!(matches!(outcome, PublicInvocationOutcome::Success));
                    break;
                }
                PublicServerMessage::InvocationRejected { code, message, .. } => {
                    anyhow::bail!("invocation rejected ({code:?}): {message}");
                }
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    let (http_append, ()) = tokio::try_join!(http_append, websocket)?;
    assert_eq!(http_append.status(), StatusCode::NO_CONTENT);

    // Each session sees only its own values.
    let public_values = serde_json::json!([native_string("ws-first"), native_string("ws-last")]);
    assert_eq!(serde_json::json!(output), public_values);
    let values = serde_json::json!(["http-only"]);
    for slot in ["input", "output"] {
        let path = stream.stream(slot);
        wait_for_closed(agent, &path).await?;
        let head = agent.head(&path).send().await?;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(header(head.headers(), "content-type"), "application/json");
        let read = read_json(agent, &path).await?;
        assert_eq!(header(&read.headers, "stream-closed"), "true");
        assert_eq!(read.value, values);
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn session_delete_is_cooperative_and_survives_reconstruction(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("cancellation-output/5").delayed(5000);
    let id = stream.agent_id();
    let path = stream.stream("$result");
    let session_path = stream.delayed_manifest();
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);

    let first = loop {
        let response = agent.get(&path).send().await?;
        if response.content_length() != Some(2) {
            break response;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first.json::<Value>().await?,
        serde_json::json!(["cancel-0"])
    );

    // Deleting the session cancels the output cooperatively; the guest observes it.
    for _ in 0..2 {
        assert_eq!(
            agent.delete(&session_path).send().await?.status(),
            StatusCode::NO_CONTENT
        );
    }
    wait_for_observations(agent, id, &[0, 0, 1, 1, 1, 0, 0]).await?;
    let history = read_json(agent, &path).await?;
    assert_eq!(header(&history.headers, "stream-closed"), "true");
    assert_eq!(header(&history.headers, "stream-cancelled"), "true");
    assert_eq!(history.value, serde_json::json!(["cancel-0"]));

    let marked = agent
        .put(&format!("/durable-stream-agents/{id}/mark/37"))
        .send()
        .await?;
    assert_eq!(marked.status(), StatusCode::OK);
    assert_eq!(marked.json::<Value>().await?, serde_json::json!("37"));
    assert_eq!(observations(agent, id).await?, vec![0, 0, 1, 1, 1, 37, 0]);

    // The host records the deletion as an interruption.
    let worker = stream_agent_worker(agent, id).await?;
    let before = agent
        .user
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?
        .stream_terminal_records()?;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].1.authored_by, StreamTerminalAuthor::Host);
    assert_eq!(before[0].1.origin, StreamTerminalOrigin::Control);
    assert_eq!(
        before[0].1.terminal,
        StreamTerminal::Failed(StreamError::Interrupted("session deleted".into()))
    );

    // Reconstruction keeps the observations, the cancelled output and the terminal.
    agent.user.simulated_crash(&worker).await?;
    agent.user.resume(&worker, false).await?;
    assert_eq!(observations(agent, id).await?, vec![0, 0, 1, 1, 1, 37, 0]);
    let history = read_json(agent, &path).await?;
    assert_eq!(header(&history.headers, "stream-cancelled"), "true");
    assert_eq!(history.value, serde_json::json!(["cancel-0"]));
    assert_eq!(
        agent
            .user
            .get_oplog(&worker, OplogIndex::INITIAL)
            .await?
            .stream_terminal_records()?,
        before,
        "administrative deletion must preserve Interrupted, not invent invocation cancellation"
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn input_slot_delete_is_guest_observable_and_tombstoned(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let input = stream.stream("input");
    let output = stream.stream("output");
    assert_eq!(create(agent, &input).await?.status(), StatusCode::CREATED);
    assert_eq!(
        append_json(agent, &input, serde_json::json!("kept"), false)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let output_path = output.as_str();
    within(
        CLOSE_DEADLINE,
        "the echoed input",
        poll_until(
            CLOSE_DEADLINE,
            POLL_INTERVAL,
            "the echoed input",
            || async move {
                let values = read_json(agent, output_path).await?.value;
                Ok(if values != serde_json::json!([]) {
                    assert_eq!(values, serde_json::json!(["kept"]));
                    Ok(())
                } else {
                    Err(format!("output is {values}"))
                })
            },
        ),
    )
    .await??;

    // A deleted input is a tombstone.
    assert_eq!(
        agent.delete(&input).send().await?.status(),
        StatusCode::NO_CONTENT
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::DELETE,
        Method::PUT,
    ] {
        let expected = if method == Method::PUT {
            StatusCode::CONFLICT
        } else {
            StatusCode::GONE
        };
        assert_eq!(
            agent.request(method, &input).send().await?.status(),
            expected
        );
    }

    // The guest consumer observes the deletion as an interruption.
    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", stream.agent_id().to_string()),
    )
    .await?;
    let worker = &worker;
    within(
        CLOSE_DEADLINE,
        "the consumer terminal of the deleted input",
        poll_until(
            CLOSE_DEADLINE,
            POLL_INTERVAL,
            "the consumer terminal of the deleted input",
            || async move {
                let observed = agent
                    .user
                    .get_oplog(worker, OplogIndex::INITIAL)
                    .await?
                    .stream_session_records()?
                    .into_iter()
                    .filter_map(|(_, record)| match record {
                        StreamSessionRecord::ConsumerTerminal(record) => Some(record.terminal),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                Ok(if !observed.is_empty() {
                    assert_eq!(
                        observed,
                        vec![StreamTerminal::Failed(StreamError::Interrupted(
                            "stream slot deleted".to_string(),
                        ))]
                    );
                    Ok(())
                } else {
                    Err("no consumer terminal".to_string())
                })
            },
        ),
    )
    .await??;

    // Reconstruction keeps the tombstone, and the manifest shows it. The next request loads the
    // agent again: its invocation failed on the interrupted input, so it cannot be resumed.
    agent.user.simulated_crash(worker).await?;
    assert_slot_deleted(agent, &stream, "input").await
}

/// Asserts that `slot` answers as a tombstone, and that the manifest of `stream` marks it as
/// deleted with an interrupted stream.
async fn assert_slot_deleted(
    agent: &HttpTestContext,
    stream: &StreamSession,
    slot: &str,
) -> anyhow::Result<()> {
    let path = stream.stream(slot);
    for (method, expected) in [
        (Method::GET, StatusCode::GONE),
        (Method::HEAD, StatusCode::GONE),
        (Method::POST, StatusCode::GONE),
        (Method::DELETE, StatusCode::GONE),
        (Method::PUT, StatusCode::CONFLICT),
    ] {
        let response = agent.request(method.clone(), &path).send().await?;
        assert_eq!(response.status(), expected, "{method} {path}");
        // The tombstone has no error name, so it cannot be read as an expired oplog.
        assert_eq!(response.text().await?, "", "{method} {path}");
    }
    let manifest = read_json(agent, &stream.manifest()).await?.value;
    let entry = manifest_slot(&manifest, slot);
    assert_eq!(entry["deleted"], true, "{manifest}");
    assert_eq!(entry["terminal"]["kind"], "failed", "{manifest}");
    assert_eq!(
        entry["terminal"]["error"]["kind"], "interrupted",
        "{manifest}"
    );
    Ok(())
}

/// The entry of the slot `name` in a session manifest.
fn manifest_slot<'a>(manifest: &'a Value, name: &str) -> &'a Value {
    manifest["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|slot| slot["name"] == name)
        .unwrap_or_else(|| panic!("no slot {name} in {manifest}"))
}

/// A clean close is not a delete: the input ends `finished`, and the slot stays readable.
#[test]
#[timeout("120s")]
async fn a_closed_input_is_finished_and_not_tombstoned(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("echo");
    let input = stream.stream("input");
    assert_eq!(create(agent, &input).await?.status(), StatusCode::CREATED);
    let closed = append_json(agent, &input, serde_json::json!("kept"), true).await?;
    assert_eq!(closed.status(), StatusCode::NO_CONTENT);

    let read = read_json(agent, &input).await?;
    assert_eq!(read.value, serde_json::json!(["kept"]));
    assert_eq!(header(&read.headers, "stream-closed"), "true");
    assert!(!read.headers.contains_key("stream-cancelled"));
    let manifest = read_json(agent, &stream.manifest()).await?.value;
    let entry = manifest_slot(&manifest, "input");
    assert_eq!(entry["deleted"], false, "{manifest}");
    assert_eq!(
        entry["terminal"],
        serde_json::json!({"kind": "finished"}),
        "{manifest}"
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn output_slot_delete_is_guest_observable_and_tombstoned(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("cancellation-output/5").delayed(5000);
    let id = stream.agent_id();
    let output = stream.stream("$result");
    assert_eq!(create(agent, &output).await?.status(), StatusCode::CREATED);
    let first = loop {
        let response = agent.get(&output).send().await?;
        if response.content_length() != Some(2) {
            break response;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    assert_eq!(
        first.json::<Value>().await?,
        serde_json::json!(["cancel-0"])
    );

    // A deleted output is a tombstone, and the guest observes the deletion.
    assert_eq!(
        agent.delete(&output).send().await?.status(),
        StatusCode::NO_CONTENT
    );
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::DELETE,
        Method::PUT,
    ] {
        let expected = if method == Method::PUT {
            StatusCode::CONFLICT
        } else {
            StatusCode::GONE
        };
        assert_eq!(
            agent.request(method, &output).send().await?.status(),
            expected
        );
    }
    wait_for_observations(agent, id, &[0, 0, 1, 1, 1, 0, 0]).await?;

    // Reconstruction keeps the tombstone and the observations.
    let worker = stream_agent_worker(agent, id).await?;
    agent.user.simulated_crash(&worker).await?;
    agent.user.resume(&worker, false).await?;
    assert_slot_deleted(agent, &stream, "$result").await?;
    assert_eq!(observations(agent, id).await?, vec![0, 0, 1, 1, 1, 0, 0]);
    Ok(())
}

#[test]
#[tag(gol_102)]
#[timeout("120s")]
async fn live_reader_limit_and_disconnect_release(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = StreamSession::new("echo").stream("input");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    let live = format!("{path}?offset=now&live=sse");
    // The raw socket below needs the port, path and query of the live URL.
    let url = agent.base_url.join(&live)?;

    // Fifteen readers and one raw reader fill the limit; the next reader is rejected.
    let mut readers = Vec::new();
    for _ in 0..15 {
        let mut response = agent.get(&live).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.chunk().await?.is_some());
        readers.push(response);
    }
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", url.port().unwrap())).await?;
    socket
        .write_all(
            format!(
                "GET {}?{} HTTP/1.1\r\nHost: {}\r\n\r\n",
                url.path(),
                url.query().unwrap(),
                agent.host_header.to_str()?
            )
            .as_bytes(),
        )
        .await?;
    let mut initial = Vec::new();
    while !initial.windows(2).any(|bytes| bytes == b"\n\n") {
        assert_ne!(socket.read_buf(&mut initial).await?, 0);
    }
    assert!(initial.starts_with(b"HTTP/1.1 200"));
    let rejected = agent.get(&live).send().await?;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(rejected.headers(), "retry-after"), "1");

    // Disconnecting the raw reader releases exactly one place.
    socket.shutdown().await?;
    drop(socket);
    tokio::time::timeout(READER_RELEASE_DEADLINE, async {
        loop {
            let response = agent.get(&live).send().await?;
            if response.status() == StatusCode::OK {
                readers.push(response);
                break;
            }
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let rejected = agent.get(&live).send().await?;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(rejected.headers(), "retry-after"), "1");
    Ok(())
}

#[test]
#[timeout("120s")]
async fn catch_up_burst_is_rate_limited_and_recovers(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = StreamSession::new("json/1").delayed(0).stream("$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    wait_for_closed(agent, &path).await?;

    // A burst of catch-up reads reaches the rate limit; accepted reads are complete.
    let responses = futures::future::join_all((0..256).map(|_| agent.get(&path).send())).await;
    let mut rejected = 0;
    let mut accepted = 0;
    for response in responses {
        let response = response?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            rejected += 1;
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.json::<Value>().await?,
                serde_json::json!(["message-0000"])
            );
            accepted += 1;
        }
    }
    assert!(accepted > 0);
    assert!(rejected > 0, "catch-up burst never reached the rate limit");

    // The limit recovers after its window.
    tokio::time::sleep(RATE_LIMIT_WINDOW).await;
    assert_eq!(
        read_json(agent, &path).await?.value,
        serde_json::json!(["message-0000"])
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn long_poll_wakes_on_new_data(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = StreamSession::new("json/2").delayed(300).stream("$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);

    let started = Instant::now();
    let wake = agent
        .get(&format!("{path}&offset=now&live=long-poll"))
        .send()
        .await?;
    assert_eq!(wake.status(), StatusCode::OK);
    assert!(started.elapsed() < LONG_POLL_WAKE_BOUND);
    assert!(!wake.json::<Value>().await?.as_array().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn long_poll_times_out_without_data(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let timeout_path = StreamSession::new("echo").stream("input");
    assert_eq!(
        create(agent, &timeout_path).await?.status(),
        StatusCode::CREATED
    );
    let head = agent.head(&timeout_path).send().await?;
    let offset = header(head.headers(), "stream-next-offset");

    let started = Instant::now();
    let response = agent
        .get(&format!("{timeout_path}?offset={offset}&live=long-poll"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(started.elapsed() >= LONG_POLL_TIMEOUT_FLOOR);
    assert_eq!(header(response.headers(), "stream-next-offset"), offset);
    assert!(response.headers().contains_key("stream-cursor"));
    assert_eq!(
        header(response.headers(), CACHE_CONTROL.as_str()),
        "no-store"
    );
    Ok(())
}

#[test]
#[timeout("180s")]
async fn output_stream_survives_guest_sleep_suspension(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = StreamSession::new("json/1")
        .delayed(15000)
        .stream("$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    wait_for_closed(agent, &path).await?;
    let result = read_json(agent, &path).await?;
    assert_eq!(header(&result.headers, "stream-closed"), "true");
    assert!(!result.headers.contains_key("stream-cancelled"));
    assert_eq!(result.value, serde_json::json!(["message-0000"]));
    Ok(())
}

#[test]
#[timeout("180s")]
async fn trapped_output_closes_without_the_cancelled_header(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("trapped-output");
    let path = stream.stream("$result");
    let input = stream.stream("input");
    let created = create(agent, &path).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let invocation_id = created.headers()["Golem-Invocation-Id"]
        .to_str()?
        .to_owned();
    let prefix = read_json(agent, &format!("{path}?live=long-poll")).await?;
    assert_eq!(prefix.value, serde_json::json!(["before-trap"]));

    // The guest traps after the first output item.
    assert_eq!(
        append_json(agent, &input, serde_json::json!("trap"), true)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    wait_for_closed(agent, &path).await?;

    // The host records one trap terminal for the output.
    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", stream.agent_id().to_string()),
    )
    .await?;
    let history = agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let output = registered_output(&history);
    let before = history.stream_terminal_records()?;
    let selected = before
        .iter()
        .filter(|(_, terminal)| terminal.stream_id == output)
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].1.authored_by, StreamTerminalAuthor::Host);
    assert_eq!(selected[0].1.origin, StreamTerminalOrigin::Control);
    assert!(
        matches!(
            &selected[0].1.terminal,
            StreamTerminal::Failed(StreamError::Trapped(message))
                if message.contains("::trapped_output")
                    && message.contains("wasm `unreachable` instruction executed")
        ),
        "the selected output terminal: {:?}",
        selected[0].1
    );

    // The output reads as closed, not cancelled, before and after a crash.
    for recovered in [false, true] {
        if recovered {
            agent.user.simulated_crash(&worker).await?;
        }
        for method in [Method::GET, Method::HEAD] {
            let response = agent.request(method.clone(), &path).send().await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(header(response.headers(), "stream-closed"), "true");
            assert!(
                !response.headers().contains_key("stream-cancelled"),
                "a producer trap is not consumer cancellation (recovered={recovered})"
            );
            if method == Method::GET {
                assert_eq!(
                    response.json::<Value>().await?,
                    serde_json::json!(["before-trap"])
                );
            }
        }
    }
    assert_eq!(
        agent
            .user
            .get_oplog(&worker, OplogIndex::INITIAL)
            .await?
            .stream_terminal_records()?,
        before,
        "reading the failed output after crash must not replace or repeat its terminal"
    );

    // Every slot of the failed invocation reads closed, and the manifest shows the failure with
    // the invocation API's error text. The output's own terminal stays its trap.
    let failure = invocation_failure(agent, &invocation_id).await?;
    let input_head = agent.head(&input).send().await?;
    assert_eq!(input_head.status(), StatusCode::OK);
    assert_eq!(header(input_head.headers(), "stream-closed"), "true");
    let manifest = agent
        .get(&stream.manifest())
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(manifest["closed"], true);
    assert_eq!(
        manifest["outcome"],
        serde_json::json!({"kind": "failed", "error": failure})
    );
    for slot in manifest["streams"].as_array().unwrap() {
        assert_eq!(slot["closed"], true, "{slot}");
    }
    let output = manifest["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|slot| slot["name"] == "$result")
        .unwrap();
    assert_eq!(output["terminal"]["kind"], "failed");
    assert_eq!(output["terminal"]["error"]["kind"], "trapped");
    Ok(())
}

#[test]
#[timeout("180s")]
async fn a_completed_invocation_keeps_the_terminal_of_each_slot(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let stream = StreamSession::new("forwarded-trap");
    let output = stream.stream("$result");
    let input = stream.stream("input");
    assert_eq!(create(agent, &output).await?.status(), StatusCode::CREATED);

    // The output forwards the stream of a callee that traps.
    wait_for_closed(agent, &output).await?;
    assert_eq!(
        agent.delete(&input).send().await?.status(),
        StatusCode::NO_CONTENT
    );
    wait_for_outcome(agent, &stream.manifest()).await?;

    let manifest = agent
        .get(&stream.manifest())
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(
        manifest["outcome"],
        serde_json::json!({"kind": "completed"}),
        "{manifest}"
    );
    let slot = |name: &str| {
        manifest["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|slot| slot["name"] == name)
            .cloned()
            .unwrap()
    };
    let result = slot("$result");
    assert_eq!(result["closed"], true);
    assert_eq!(result["terminal"]["kind"], "failed", "{result}");
    assert_eq!(result["terminal"]["error"]["kind"], "trapped", "{result}");
    let input = slot("input");
    assert_eq!(input["deleted"], true);
    assert_eq!(input["terminal"]["kind"], "failed", "{input}");
    assert_eq!(input["terminal"]["error"]["kind"], "interrupted", "{input}");
    Ok(())
}

/// Waits until the session manifest reports the invocation's outcome.
async fn wait_for_outcome(agent: &HttpTestContext, manifest: &str) -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let body = agent.get(manifest).send().await?.json::<Value>().await?;
            if body.get("outcome").is_some() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    })
    .await?
}

/// The recorded failure of an invocation, as the invocation API reports it once the invocation
/// ended.
async fn invocation_failure(agent: &HttpTestContext, id: &str) -> anyhow::Result<String> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            match invocation_by_id(agent, id).await?.result {
                Some(InvocationOutcome::Failure(failure)) => return Ok(failure.error),
                None => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                Some(other) => anyhow::bail!("invocation did not fail: {other:?}"),
            }
        }
    })
    .await?
}

/// The invocation `id`, as the invocation API reports it.
async fn invocation_by_id(agent: &HttpTestContext, id: &str) -> anyhow::Result<Invocation> {
    let client = agent
        .user
        .deps
        .worker_service()
        .invocation_http_client(&agent.user.token)
        .await;
    Ok(client.get_invocation(&agent.env_id.0, id, None).await?)
}

#[test]
#[timeout("180s")]
async fn cancellation_closes_pending_output_without_waiting_for_guest(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let session_path =
        format!("/durable-stream-agents/ds3-{session}/gated-output/invocations/{session}");
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&session_path)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let gated = start_gated_output(agent, &session, None).await?;
    let head = agent
        .client
        .head(agent.base_url.join(&gated.path)?)
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert!(!head.headers().contains_key("stream-closed"));
    let wrong_method = format!("/durable-stream-agents/ds3-{session}/json/1/invocations/{session}");
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&wrong_method)?)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&session_path)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_cancelled_output(agent, &gated.path).await?;

    agent
        .user
        .complete_promise(&agent.env_id, &gated.release, Vec::new())
        .await?;
    // This method runs after the gated invocation settles. Its marker proves the guest
    // returned its late output, rather than cancellation withdrawing an unstarted call.
    assert_eq!(
        observations(agent, &format!("ds3-{session}")).await?,
        vec![0, 0, 0, 0, 0, 1, 0]
    );
    assert_cancelled_output(agent, &gated.path).await?;
    agent.user.simulated_crash(&gated.worker).await?;
    assert_cancelled_output(agent, &gated.path).await?;
    Ok(())
}

#[test]
#[timeout("180s")]
async fn cancellation_closes_queued_output_without_starting_the_guest(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let session = Uuid::new_v4().to_string();
    let gated = start_gated_output(agent, &session, None).await?;
    let queued_session = Uuid::new_v4().to_string();
    let session_path =
        format!("/durable-stream-agents/ds3-{session}/json/1/invocations/{queued_session}");
    let path = format!("{session_path}/streams/$result?delay_ms=0");
    let created = create(agent, &path).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let queued = assert_invocation_receipt(agent, &created).await?;
    assert_eq!(
        agent
            .client
            .delete(agent.base_url.join(&session_path)?)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_cancelled_output(agent, &path).await?;

    // The earlier invocation is still gated during reconstruction. The cancelled call
    // must remain readable without either preparation or guest execution.
    agent.user.simulated_crash(&gated.worker).await?;
    assert_cancelled_output(agent, &path).await?;
    // The session never started, and it is closed because its invocation ended.
    let manifest = agent.get(&session_path).send().await?;
    assert_eq!(manifest.status(), StatusCode::OK);
    let manifest = manifest.json::<Value>().await?;
    assert_eq!(manifest["closed"], true, "{manifest}");
    assert_eq!(manifest["streams"], serde_json::json!([]), "{manifest}");
    let head = agent.head(&session_path).send().await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(header(head.headers(), "stream-closed"), "true");
    agent
        .user
        .complete_promise(&agent.env_id, &gated.release, Vec::new())
        .await?;
    assert_eq!(
        observations(agent, &format!("ds3-{session}")).await?,
        vec![0, 0, 0, 0, 0, 1, 0]
    );
    let history = agent
        .user
        .get_oplog(&gated.worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        !history.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == queued.id())
        )),
        "the cancelled queued invocation must never start"
    );
    // The delete is a control of the route's caller: the `CancelPendingInvocation` of the queued
    // invocation names it. The route has no authentication, so the caller is anonymous in both
    // roles.
    let requesters = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::CancelPendingInvocation(cancel) => {
                Some((cancel.invocation_id, cancel.requester.clone()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [(cancelled, Some(requester))] = requesters.as_slice() else {
        panic!("the delete must record one cancel with its requester: {requesters:#?}");
    };
    assert_eq!(*cancelled, queued.id());
    assert!(
        matches!(requester.original, PublicPrincipal::Anonymous(_))
            && matches!(requester.immediate, PublicPrincipal::Anonymous(_))
            && requester.tokens.is_empty(),
        "the anonymous route caller is the requester: {requester:?}"
    );
    assert_cancelled_output(agent, &path).await?;
    Ok(())
}

struct GatedOutput {
    worker: OwnedAgentId,
    release: PromiseId,
    path: String,
    invocation: OwnedInvocationId,
}

async fn start_gated_output(
    agent: &HttpTestContext,
    session: &str,
    ttl: Option<Duration>,
) -> anyhow::Result<GatedOutput> {
    let id = format!("ds3-{session}");
    let gate = agent
        .client
        .put(
            agent
                .base_url
                .join(&format!("/durable-stream-agents/{id}/create-output-gate"))?,
        )
        .send()
        .await?;
    assert_eq!(gate.status(), StatusCode::OK);
    let promise_index = gate.json::<String>().await?.parse::<u64>()?;
    let worker = derive_keyed_agent_id(
        &agent.user,
        &agent.component_id,
        &agent_key!("DurableStreamAgent", id),
    )
    .await?;
    let release = agent
        .user
        .promise_id(&worker, OplogIndex::from_u64(promise_index))
        .await?;
    let path = format!(
        "/durable-stream-agents/ds3-{session}/gated-output/invocations/{session}/streams/$result"
    );
    let mut create = agent.put(&path);
    if let Some(ttl) = ttl {
        create = create.header("stream-ttl", ttl.as_secs());
    }
    let created = create.send().await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let invocation = assert_invocation_receipt(agent, &created).await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let history = agent.user.get_oplog(&worker, OplogIndex::INITIAL).await?;
            if history.iter().any(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(&start.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.method_name == "gated_output")
                )
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(GatedOutput {
        worker,
        release,
        path,
        invocation,
    })
}

async fn assert_cancelled_output(agent: &HttpTestContext, path: &str) -> anyhow::Result<()> {
    let mut long_poll = agent.base_url.join(path)?;
    long_poll.query_pairs_mut().append_pair("live", "long-poll");
    let result = agent
        .client
        .get(long_poll)
        .timeout(CANCELLED_LONG_POLL_TIMEOUT)
        .send()
        .await?;
    assert_eq!(result.status(), StatusCode::NO_CONTENT);
    assert_eq!(header(result.headers(), "stream-closed"), "true");
    assert_eq!(header(result.headers(), "stream-cancelled"), "true");
    for method in [Method::HEAD, Method::GET] {
        let result = agent
            .client
            .request(method.clone(), agent.base_url.join(path)?)
            .send()
            .await?;
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(header(result.headers(), "stream-closed"), "true");
        assert_eq!(header(result.headers(), "stream-cancelled"), "true");
        if method == Method::GET {
            assert_eq!(result.json::<Value>().await?, serde_json::json!([]));
        }
    }
    Ok(())
}

#[test]
#[timeout("180s")]
async fn pending_output_and_data_share_long_poll_wait_budget(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = StreamSession::new("delayed-output/10000")
        .delayed(60000)
        .stream("$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);
    let started = Instant::now();
    let result = agent.get(&format!("{path}&live=long-poll")).send().await?;
    assert_eq!(result.status(), StatusCode::NO_CONTENT);
    assert!(started.elapsed() >= LONG_POLL_TIMEOUT_FLOOR);
    assert!(
        started.elapsed() < LONG_POLL_SINGLE_WAIT_CEILING,
        "waiting for an output handle must not start a second 30s data wait: {:?}",
        started.elapsed()
    );
    assert!(!result.headers().contains_key("stream-closed"));
    assert_eq!(header(result.headers(), "stream-up-to-date"), "true");
    Ok(())
}

#[test]
#[timeout("180s")]
async fn sse_reconnect_etag_and_binary_encoding(
    #[dimension(db)] agent: &HttpTestContext,
) -> anyhow::Result<()> {
    let path = StreamSession::new("json/1000").delayed(1).stream("$result");
    assert_eq!(create(agent, &path).await?.status(), StatusCode::CREATED);

    // A reader disconnects at a random point and resumes from the control offset.
    let mut first = agent
        .get(&format!("{path}&live=sse"))
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    assert_eq!(
        header(first.headers(), CONTENT_TYPE.as_str()),
        "text/event-stream"
    );
    assert_eq!(header(first.headers(), CACHE_CONTROL.as_str()), "no-store");
    let disconnect_after = 100 + (Uuid::new_v4().as_u128() % 700) as usize;
    let mut messages = Vec::<String>::new();
    let mut pending = Vec::new();
    let resume_offset = 'read: loop {
        let chunk = first
            .chunk()
            .await?
            .ok_or_else(|| anyhow::anyhow!("SSE ended before the selected reconnect point"))?;
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.windows(2).position(|bytes| bytes == b"\n\n") {
            let event = String::from_utf8(pending.drain(..end + 2).collect())?;
            if let Some(data) = event.strip_prefix("event: data\ndata: ") {
                messages.extend(serde_json::from_str::<Vec<String>>(data.trim_end())?);
            } else if let Some(data) = event.strip_prefix("event: control\ndata: ") {
                let control: Value = serde_json::from_str(data.trim_end())?;
                if messages.len() >= disconnect_after {
                    assert!(
                        messages.len() < 1000,
                        "must reconnect before consuming the entire stream"
                    );
                    break 'read control["streamNextOffset"]
                        .as_str()
                        .expect("control offset")
                        .to_owned();
                }
            }
        }
    };
    drop(first);
    let resumed = agent
        .get(&format!("{path}&live=sse&offset={resume_offset}"))
        .send()
        .await?
        .text()
        .await?;
    let (remaining, final_offset) = parse_sse(&resumed)?;
    messages.extend(remaining);
    assert_eq!(
        messages,
        (0..1000)
            .map(|i| format!("message-{i:04}"))
            .collect::<Vec<_>>()
    );

    // A reconnect at the terminal offset reads nothing.
    let reconnect = agent
        .get(&format!("{path}&live=sse&offset={final_offset}"))
        .send()
        .await?
        .text()
        .await?;
    assert!(
        parse_sse(&reconnect)?.0.is_empty(),
        "reconnect at the terminal offset duplicated data"
    );

    // A catch-up read of an open slot is immutable and conditional.
    let catch_up = agent.get(&path).send().await?;
    assert!(!catch_up.headers().contains_key("stream-closed"));
    assert_eq!(
        header(catch_up.headers(), CACHE_CONTROL.as_str()),
        "public, max-age=31536000, immutable"
    );
    let etag = header(catch_up.headers(), ETAG.as_str());
    let conditional = agent.get(&path).header(IF_NONE_MATCH, etag).send().await?;
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
    assert!(conditional.bytes().await?.is_empty());

    // SSE carries byte data base64-encoded.
    let binary = StreamSession::new("bytes/8").delayed(0).stream("$result");
    assert_eq!(create(agent, &binary).await?.status(), StatusCode::CREATED);
    let response = agent.get(&format!("{binary}&live=sse")).send().await?;
    assert_eq!(
        header(response.headers(), "stream-sse-data-encoding"),
        "base64"
    );
    let body = response.text().await?;
    let encoded = sse_data_events(&body)
        .next()
        .expect("binary SSE data event");
    assert_eq!(
        base64::engine::general_purpose::STANDARD.decode(encoded)?,
        (0..8).collect::<Vec<u8>>()
    );
    Ok(())
}

fn sse_data_events(body: &str) -> impl Iterator<Item = &str> {
    body.split("\n\n")
        .filter_map(|event| event.strip_prefix("event: data\ndata: ").map(str::trim_end))
}

fn parse_sse(body: &str) -> anyhow::Result<(Vec<String>, String)> {
    let mut messages = Vec::new();
    let mut offset = None;
    for event in body.split("\n\n") {
        if let Some(data) = event.strip_prefix("event: data\ndata: ") {
            messages.extend(serde_json::from_str::<Vec<String>>(data.trim_end())?);
        } else if let Some(data) = event.strip_prefix("event: control\ndata: ") {
            let control: Value = serde_json::from_str(data.trim_end())?;
            offset = control["streamNextOffset"].as_str().map(ToOwned::to_owned);
        }
    }
    Ok((
        messages,
        offset.ok_or_else(|| anyhow::anyhow!("SSE control event missing offset"))?,
    ))
}
