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

use super::mcp_serve::{counters_context, invoke};
use super::{TestContext, cmd, flag};
use axum::http::StatusCode;
use axum::http::request::Parts;
use golem_common::model::oplog::public_oplog_entry::LogParams;
use golem_common::model::oplog::{
    LogLevel, OplogCursor, OplogIndex, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex, PublicOplogPageEntry,
};
use golem_common::model::{InvocationId, Timestamp};
use serde_json::{Value, json};
use std::str::FromStr;
use test_r::{test, timeout};

/// A recorded write to stdout or stderr that leaves its line open.
fn open_write(
    oplog_index: u64,
    timestamp: &str,
    level: LogLevel,
    invocation_id: InvocationId,
    message: &str,
) -> Value {
    serde_json::to_value(PublicOplogPageEntry::Included(PublicOplogEntryWithIndex {
        oplog_index: OplogIndex::from_u64(oplog_index),
        attribution: PublicOplogEntryAttribution::agent(),
        entry: PublicOplogEntry::Log(LogParams {
            timestamp: Timestamp::from_str(timestamp).unwrap(),
            invocation_id: Some(invocation_id),
            level,
            context: String::new(),
            message: message.to_string(),
            trace_context: None,
        }),
    }))
    .unwrap()
}

/// Forwards every request to `router`, except the reads of an agent's recorded output: it answers
/// the first page with `first_page` and every later page, which has a cursor, with an error.
async fn start_failing_log_proxy(router: String, first_page: Value) -> String {
    start_proxy(router, move |parts| {
        parts.uri.path().ends_with("/log").then(|| {
            if parts.uri.query().unwrap_or_default().contains("cursor=") {
                (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({
                        "code": "invalid-request",
                        "errors": ["scripted failure of a later page"]
                    })),
                )
            } else {
                (StatusCode::OK, axum::Json(first_page.clone()))
            }
        })
    })
    .await
}

/// Forwards every request to `router`, except a request that `answer` answers.
async fn start_proxy(
    router: String,
    answer: impl Fn(&Parts) -> Option<(StatusCode, axum::Json<Value>)> + Clone + Send + Sync + 'static,
) -> String {
    let client = reqwest::Client::new();
    let proxy = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let client = client.clone();
        let router = router.clone();
        let answer = answer.clone();
        async move {
            let (parts, body) = request.into_parts();
            if let Some(response) = answer(&parts) {
                return axum::response::IntoResponse::into_response(response);
            }
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut headers = parts.headers.clone();
            headers.remove(reqwest::header::HOST);
            let response = client
                .request(parts.method, format!("{router}{}", parts.uri))
                .headers(headers)
                .body(body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let mut headers = response.headers().clone();
            for name in [
                reqwest::header::CONTENT_LENGTH,
                reqwest::header::CONTENT_ENCODING,
                reqwest::header::TRANSFER_ENCODING,
            ] {
                headers.remove(name);
            }
            let mut response = axum::response::Response::new(axum::body::Body::from(
                response.bytes().await.unwrap(),
            ));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            response
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, proxy).await.unwrap() });
    format!("http://127.0.0.1:{port}")
}

/// Runs `golem agent log` with stdout and stderr in one file, so the output keeps the order in
/// which the command wrote it. Separate pipes, as `TestContext::cli` uses, lose that order.
async fn agent_log_in_write_order(ctx: &TestContext, agent: &str) -> (bool, String) {
    let output = tempfile::NamedTempFile::new().unwrap();
    // Both descriptors share one file offset, so the writes of both streams append in order.
    let status = tokio::process::Command::new(&ctx.golem_cli_path)
        .arg("--config-dir")
        .arg(ctx.config_dir.path())
        .args([cmd::AGENT, "log", agent])
        .env_remove("GOLEM_BUILTIN_LOCAL_URL")
        .envs(&ctx.env)
        .current_dir(&ctx.working_dir)
        .stdout(output.as_file().try_clone().unwrap())
        .stderr(output.as_file().try_clone().unwrap())
        .kill_on_drop(true)
        .status()
        .await
        .unwrap();
    (
        status.success(),
        std::fs::read_to_string(output.path()).unwrap(),
    )
}

#[test]
#[timeout("10 minutes")]
async fn agent_log_shows_the_open_lines_before_the_error_of_a_later_page() {
    let mut ctx = counters_context(&["local"]).await;
    let agent = r#"Counter("agent-log-page-error")"#;
    invoke(&ctx, "local", agent).await;

    let (stdout_writer, stderr_writer) = (InvocationId::new(), InvocationId::new());
    let cursor = OplogCursor {
        next_oplog_index: 4,
        current_component_revision: 0,
        query_hash: String::new(),
    };
    let first_page = json!({
        "entries": [
            open_write(2, "2026-01-01T00:00:01Z", LogLevel::Stdout, stdout_writer, "hel"),
            open_write(3, "2026-01-01T00:00:02Z", LogLevel::Stderr, stderr_writer, "oops"),
        ],
        "next": cursor,
        "firstIndexInChunk": 2,
        "lastIndex": 100,
    });
    let router = ctx.env_mut()["GOLEM_BUILTIN_LOCAL_URL"].clone();
    let proxy = start_failing_log_proxy(router, first_page).await;
    ctx.add_env_var("GOLEM_BUILTIN_LOCAL_URL", proxy);

    let open_lines = [
        format!("[2026-01-01T00:00:01.000Z] [STDOUT  ] [{agent}.{stdout_writer}] hel"),
        format!("[2026-01-01T00:00:02.000Z] [STDERR  ] [{agent}.{stderr_writer}] oops"),
    ];

    // The open lines are output of the command, on stdout; the error is on stderr.
    let outputs = ctx.cli([cmd::AGENT, "log", agent]).await;
    assert!(!outputs.success(), "the failed page read fails the command");
    let (stdout, stderr) = (outputs.stdout_text(), outputs.stderr_text());
    for expected in &open_lines {
        assert!(
            stdout.lines().any(|line| line == expected),
            "the line that the first page left open shows on stdout: {expected}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
    // The CLI wraps the error message, so the check joins its words.
    assert!(
        stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("scripted failure of a later page"),
        "the error of the page read shows on stderr:\n{stderr}"
    );

    // The open lines show before the error.
    let (success, output) = agent_log_in_write_order(&ctx, agent).await;
    assert!(
        !success,
        "the failed page read fails the command:\n{output}"
    );
    let error = output
        .find("scripted failure")
        .unwrap_or_else(|| panic!("the command shows the error of the page read:\n{output}"));
    for expected in &open_lines {
        let line = output.find(&format!("{expected}\n")).unwrap_or_else(|| {
            panic!("the command shows the line that the first page left open: {expected}\n{output}")
        });
        assert!(
            line < error,
            "the line that the first page left open shows before the error: {expected}\n{output}"
        );
    }
}

#[test]
#[timeout("10 minutes")]
async fn agent_log_reads_an_agent_by_its_id_without_listing_the_agents_of_its_type() {
    let mut ctx = counters_context(&["local"]).await;
    let agent = r#"Counter("agent-log-by-id")"#;
    invoke(&ctx, "local", agent).await;
    let metadata = ctx
        .cli([cmd::AGENT, cmd::GET, agent, flag::FORMAT, "json"])
        .await;
    assert!(metadata.success_or_dump());
    let agent_id = metadata
        .stdout_json::<Value>()
        .into_iter()
        .find(|document| document["$type"] == "agent.get")
        .unwrap()["metadata"]["agentId"]
        .as_str()
        .unwrap()
        .to_string();

    // A caller that may view the agent, but may not list the agents of its type.
    let router = ctx.env_mut()["GOLEM_BUILTIN_LOCAL_URL"].clone();
    let proxy = start_proxy(router, |parts| {
        parts.uri.path().ends_with("/agents/find").then(|| {
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "error": "scripted refusal of the agent listing" })),
            )
        })
    })
    .await;
    ctx.add_env_var("GOLEM_BUILTIN_LOCAL_URL", proxy);

    let log = ctx.cli([cmd::AGENT, "log", &agent_id]).await;
    assert!(
        log.success_or_dump(),
        "the read of the agent's output by its ID"
    );
    let typed_id = format!("Counter[{agent_id}]");
    let log = ctx.cli([cmd::AGENT, "log", &typed_id]).await;
    assert!(
        log.success_or_dump(),
        "the read of the agent's output by its typed ID"
    );
    let other_typed_id = format!("OtherCounter[{agent_id}]");
    let log = ctx.cli([cmd::AGENT, "log", &other_typed_id]).await;
    assert!(
        !log.success(),
        "the read of the agent's output by its ID with another type fails"
    );
    assert!(
        log.stderr_contains("does not belong to the"),
        "the failed read names the type mismatch:\n{}",
        log.stderr_text()
    );
    let page = ctx
        .cli([cmd::AGENT, "log", &agent_id, "--page", flag::FORMAT, "json"])
        .await;
    assert!(
        page.success_or_dump(),
        "the read of a page of the agent's output by its ID"
    );
}
