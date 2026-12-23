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

use super::streams::with_reader_identity;
use super::*;
use crate::websocket::{Accept, PeerScript, TestPeer};
use golem_common::model::OwnedAgentId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::payload::OplogPayload;
use golem_common::model::oplog::{HostStreamKind, OplogEntry};
use pretty_assertions::assert_eq;
use std::sync::{Arc, Mutex};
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
/// header `x-held: yes` and [`HTTP_PEER_BODY`], and keeps the requests.
pub(crate) struct HttpPeer {
    pub(crate) port: u16,
    received: Arc<Mutex<Vec<ReceivedRequest>>>,
    accept_loop: JoinHandle<()>,
}

/// A request that an [`HttpPeer`] read: its headers, with lowercase names, and its body without
/// the transfer framing.
#[derive(Clone, Debug)]
pub(crate) struct ReceivedRequest {
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl ReceivedRequest {
    /// The values of the header `name`, in order.
    pub(crate) fn header(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

impl HttpPeer {
    pub(crate) async fn start() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let accept_loop = tokio::spawn({
            let received = Arc::clone(&received);
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let received = Arc::clone(&received);
                    tokio::spawn(async move {
                        let mut buffer = Vec::new();
                        while let Some((request, request_len)) =
                            read_request(&mut stream, &mut buffer).await
                        {
                            buffer.drain(..request_len);
                            received.lock().unwrap().push(request);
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
            received,
            accept_loop,
        })
    }

    pub(crate) fn authority(&self) -> String {
        format!("localhost:{}", self.port)
    }

    pub(crate) fn requests(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    /// The requests that the peer read, in order.
    pub(crate) fn received(&self) -> Vec<ReceivedRequest> {
        self.received.lock().unwrap().clone()
    }
}

/// Reads one whole request into `received`, its head and its body of a `content-length` or a
/// chunked transfer, and gives it with its length in `received`; `None` when the connection ends
/// first.
async fn read_request(
    stream: &mut tokio::net::TcpStream,
    received: &mut Vec<u8>,
) -> Option<(ReceivedRequest, usize)> {
    let mut buffer = [0u8; 4096];
    loop {
        if let Some(head_end) = received
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
        {
            let head = String::from_utf8_lossy(&received[..head_end]).to_string();
            let headers = head
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
                .collect::<Vec<_>>();
            let request = |body: Vec<u8>| ReceivedRequest {
                headers: headers.clone(),
                body,
            };
            let content_length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok());
            let chunked = headers
                .iter()
                .any(|(name, value)| name == "transfer-encoding" && value.contains("chunked"));
            if let Some(length) = content_length {
                if received.len() >= head_end + length {
                    let body = received[head_end..head_end + length].to_vec();
                    return Some((request(body), head_end + length));
                }
            } else if chunked {
                if let Some((body, body_len)) = dechunk(&received[head_end..]) {
                    return Some((request(body), head_end + body_len));
                }
            } else {
                return Some((request(Vec::new()), head_end));
            }
        }
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
        }
    }
}

/// The body of a whole chunked transfer at the start of `bytes`, and its length with the framing
/// and the empty trailers; `None` while the transfer is incomplete.
fn dechunk(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut body = Vec::new();
    let mut at = 0;
    loop {
        let line_end = at
            + bytes[at..]
                .windows(2)
                .position(|window| window == b"\r\n")?;
        let size = std::str::from_utf8(&bytes[at..line_end]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        at = line_end + 2;
        if size == 0 {
            return (bytes.len() >= at + 2 && &bytes[at..at + 2] == b"\r\n")
                .then_some((body, at + 2));
        }
        if bytes.len() < at + size + 2 {
            return None;
        }
        body.extend_from_slice(&bytes[at..at + size]);
        at += size + 2;
    }
}

/// The record of a tool RPC, as its recipe encodes it.
#[derive(desert_rust::BinaryCodec)]
struct ToolRpcPayload {
    tool_name: String,
    owner_id: OwnedAgentId,
}

/// The live records, with the tool RPC owned by an agent of another environment.
fn with_another_tool_owner(live: &[HostResourceRecord]) -> Vec<HostResourceRecord> {
    live.iter()
        .map(|record| {
            if record.recipe != "golem:tool/host.tool-rpc" {
                return record.clone();
            }
            let mut payload = desert_rust::deserialize::<ToolRpcPayload>(&record.payload)
                .expect("the tool RPC record decodes");
            payload.owner_id.environment_id = EnvironmentId::new();
            HostResourceRecord {
                payload: desert_rust::serialize_to_byte_vec(&payload).expect("the payload encodes"),
                ..record.clone()
            }
        })
        .collect()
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
/// peer sees no new connection, so a recipe that connected at recreation differs too. A tool RPC
/// record of another owner and a reader record of another identity are misses.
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

    let observed = holder
        .observe_altered(|live| {
            vec![
                with_another_tool_owner(live),
                with_reader_identity(live, Some("another-stream")),
            ]
        })
        .await?;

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
    let [tool_owner, stream_identity] = observed.altered.as_slice() else {
        panic!("two altered record sets: {:?}", observed.altered);
    };
    let tool_owner = tool_owner
        .as_ref()
        .expect_err("a tool RPC of another owner is a miss");
    assert!(tool_owner.contains("not to the recorded"), "{tool_owner}");
    let stream_identity = stream_identity
        .as_ref()
        .expect_err("a reader of another identity is a miss");
    assert!(
        stream_identity.contains("not the recorded another-stream"),
        "{stream_identity}"
    );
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

/// A response whose request body has a recorded `End` declines when the replayed drain fails the
/// proof of the recorded frames. The request-body frames are stored outside the oplog, and the
/// replay reads a corrupt first frame. The repair readiness of such a drain is `Ok`, because
/// the HTTP owner completes the guest body with typed loss, so a recipe that read only the
/// readiness would record the response and allow a resend that replay refuses.
#[test]
#[timeout("4m")]
async fn a_response_whose_replayed_request_body_fails_its_proof_declines(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let http_peer = HttpPeer::start().await?;
    let context = TestContext::new(last_unique_id);
    let holder = Holder::start_with(
        deps,
        &context,
        host_api_tests,
        golem_common::agent_key!("HeldResources", "unproved"),
        "held",
        TestExecutorOverrides::configured(|config| config.oplog.max_payload_size = 0)
            .with_agent_sockets(),
    )
    .await?;
    let held: Result<(), String> = holder
        .call("hold_http", data_value!(http_peer.authority()))
        .await?;
    assert_eq!(held, Ok(()));

    let observed = holder
        .observe_prepared(
            |_| Vec::new(),
            |executor, worker_id| {
                Box::pin(async move {
                    let first_frame = executor
                        .stored_oplog(&worker_id.agent_id)
                        .await
                        .into_iter()
                        .find_map(|entry| match entry {
                            OplogEntry::HostStreamFrame {
                                kind: HostStreamKind::P3HttpRequestBody,
                                payload: OplogPayload::External { payload_id, .. },
                                ..
                            } => Some(payload_id),
                            _ => None,
                        })
                        .expect("the request body has a frame stored outside the oplog");
                    executor.set_oplog_download_corruption(&worker_id.agent_id, first_frame);
                    Ok(())
                })
            },
        )
        .await?;

    assert_eq!(
        observed.live_of("wasi:http/types.response").len(),
        1,
        "the live response records"
    );
    assert!(
        observed
            .replayed
            .iter()
            .all(|record| record.recipe != "wasi:http/types.response"),
        "the replayed response whose drain failed the proof declines"
    );
    assert!(
        observed
            .replayed_declines
            .iter()
            .any(|decline| decline.contains("did not prove its recording")),
        "the response declines because its drain failed the proof: {:?}",
        observed.replayed_declines
    );
    Ok(())
}
