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

use super::cmd;
use super::mcp_serve::{counters_context, invoke};
use axum::http::StatusCode;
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
    let client = reqwest::Client::new();
    let proxy = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let client = client.clone();
        let router = router.clone();
        let first_page = first_page.clone();
        async move {
            let (parts, body) = request.into_parts();
            if parts.uri.path().ends_with("/log") {
                let response = if parts.uri.query().unwrap_or_default().contains("cursor=") {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({
                            "code": "invalid-request",
                            "errors": ["scripted failure of a later page"]
                        })),
                    )
                } else {
                    (StatusCode::OK, axum::Json(first_page))
                };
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

    let outputs = ctx.cli([cmd::AGENT, "log", agent]).await;
    assert!(!outputs.success(), "the failed page read fails the command");
    let stdout = outputs.stdout_text();
    for expected in [
        format!("[2026-01-01T00:00:01.000Z] [STDOUT  ] [{agent}.{stdout_writer}] hel"),
        format!("[2026-01-01T00:00:02.000Z] [STDERR  ] [{agent}.{stderr_writer}] oops"),
    ] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "the line that the first page left open shows before the error: {expected}\nstdout:\n{stdout}\nstderr:\n{}",
            outputs.stderr_text()
        );
    }
    // The CLI wraps the error message, so the check joins its words.
    let stderr = outputs.stderr_text();
    assert!(
        stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("scripted failure of a later page"),
        "{stderr}"
    );
}
