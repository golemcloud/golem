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

//! The recipes of the HTTP, websocket, durable stream and tool resources.

use super::*;
use crate::websocket::{Accept, PeerScript, TestPeer};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The body that an [`HttpPeer`] answers every request with.
pub(crate) const HTTP_PEER_BODY: &str = "held body";

/// An in-process HTTP/1.1 server that reads each whole request, answers it with status 200, the
/// header `x-held: yes` and [`HTTP_PEER_BODY`], and counts the requests.
pub(crate) struct HttpPeer {
    pub(crate) port: u16,
    requests: Arc<AtomicUsize>,
    accept_loop: JoinHandle<()>,
}

impl HttpPeer {
    pub(crate) async fn start() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let requests = Arc::new(AtomicUsize::new(0));
        let accept_loop = tokio::spawn({
            let requests = Arc::clone(&requests);
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let requests = Arc::clone(&requests);
                    tokio::spawn(async move {
                        let mut received = Vec::new();
                        while let Some(request_len) = read_request(&mut stream, &mut received).await
                        {
                            received.drain(..request_len);
                            requests.fetch_add(1, Ordering::SeqCst);
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nx-held: yes\r\ncontent-length: {}\r\n\r\n{}",
                                HTTP_PEER_BODY.len(),
                                HTTP_PEER_BODY
                            );
                            if stream.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            }
        });
        Ok(Self {
            port,
            requests,
            accept_loop,
        })
    }

    pub(crate) fn authority(&self) -> String {
        format!("localhost:{}", self.port)
    }

    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// Reads one whole request into `received`, its head and its body of a `content-length` or a
/// chunked transfer, and gives its length; `None` when the connection ends first.
async fn read_request(stream: &mut tokio::net::TcpStream, received: &mut Vec<u8>) -> Option<usize> {
    let mut buffer = [0u8; 4096];
    loop {
        if let Some(head_end) = received
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
        {
            let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
            let content_length = head.lines().find_map(|line| {
                line.strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            });
            if let Some(length) = content_length {
                if received.len() >= head_end + length {
                    return Some(head_end + length);
                }
            } else if head.contains("transfer-encoding: chunked") {
                if let Some(end) = received[head_end..]
                    .windows(5)
                    .position(|window| window == b"0\r\n\r\n")
                {
                    return Some(head_end + end + 5);
                }
            } else {
                return Some(head_end);
            }
        }
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
        }
    }
}

impl Drop for HttpPeer {
    fn drop(&mut self) {
        self.accept_loop.abort();
    }
}

/// Mutable fields, request options, an unread response with its immutable headers, two
/// websockets with different reconstruction policies, a durable stream reader and writer, and a
/// tool RPC come back as replay makes them. The record of the response carries the send's span,
/// its request head and its `Start`, so a recipe that lost the resend or the span differs; the
/// records of the websockets carry the policies, so a recipe that swapped them differs, and the
/// peer sees no new connection, so a recipe that connected at recreation differs too.
#[test]
#[timeout("4m")]
async fn http_websocket_stream_and_tool_resources_are_recreated_as_replay_reconstructs_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let http_peer = HttpPeer::start().await?;
    let websocket_peer = TestPeer::start(Accept::Concurrently, PeerScript::Drain).await;
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start(deps, &context, host_api_tests, "http").await?;
    for (method, params) in [
        ("hold_http", data_value!(http_peer.authority())),
        ("hold_websockets", data_value!(websocket_peer.url())),
        (
            "hold_streams_and_tools",
            data_value!(
                "http://localhost:1/held-stream".to_string(),
                "held-tool".to_string()
            ),
        ),
    ] {
        let held: Result<(), String> = holder.call(method, params).await?;
        assert_eq!(held, Ok(()), "{method}");
    }

    let observed = holder.observe().await?;

    for (recipe, count) in [
        // The kept fields and the response headers.
        ("wasi:http/types.fields", 2),
        ("wasi:http/types.request-options", 1),
        ("wasi:http/types.response", 1),
        ("golem:websocket/client.websocket-connection", 2),
        ("golem:agent/durable-streams.durable-stream-reader", 1),
        ("golem:agent/durable-streams.durable-stream-writer", 1),
        ("golem:tool/host.tool-rpc", 1),
    ] {
        assert_eq!(
            observed.live_of(recipe).len(),
            count,
            "{count} {recipe} recorded"
        );
    }
    observed.assert_recreated_as_replayed();
    assert_eq!(
        http_peer.requests(),
        1,
        "neither replay nor the recipe sends the request again"
    );
    assert_eq!(
        websocket_peer.accepted(),
        2,
        "neither replay nor the recipe connects the websockets again"
    );
    Ok(())
}
