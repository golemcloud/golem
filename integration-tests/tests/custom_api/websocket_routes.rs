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

//! `webSocket` routes over real sockets, through the loss of the client, of the worker service
//! and of the worker executors.

use crate::http_test_context::HttpTestContext;
use anyhow::Context;
use futures::{SinkExt, StreamExt};
use golem_client::model::InvocationState;
use golem_common::model::durable_stream::STREAM_ATTACHMENT_LEASE_TTL_MILLIS;
use golem_common::model::{AgentId, AgentStatus, OwnedAgentId};
use golem_test_framework::components::worker_service::WorkerService;
use golem_test_framework::components::worker_service::relayed::RelayedWorkerService;
use golem_test_framework::components::worker_service::restartable::RestartableWorkerService;
use golem_test_framework::config::{
    EnvBasedTestDependencies, TestDependencies, WorkerExecutorClusterControl,
    WorkerExecutorClusterControlStub,
};
use golem_test_framework::dsl::TestDsl;
use reqwest::StatusCode;
use std::time::{Duration, Instant};
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(WorkerExecutorClusterControlStub);

/// The bound for a handshake and for one message, also while the executors restart.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the agent may take to read the end of an input whose client is gone.
const CLIENT_LOSS_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the input stays open after the worker service that held the connection is gone.
const CONNECTION_LEASE: Duration = Duration::from_millis(STREAM_ATTACHMENT_LEASE_TTL_MILLIS);
const BEFORE_LEASE_END: Duration = Duration::from_secs(45);

struct WebSocketContext {
    http: HttpTestContext,
}

#[test_dep(scope = PerWorker)]
async fn web_socket_context(deps: &EnvBasedTestDependencies) -> WebSocketContext {
    let http =
        HttpTestContext::builder("golem_it_agent_sdk_rust_release", "golem-it:agent-sdk-rust")
            .agents(["WebSocketAgent"])
            .build(deps)
            .await
            .unwrap();
    WebSocketContext { http }
}

/// One client connection, and the invocation that serves it.
struct Connection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    invocation_id: String,
    agent: AgentId,
}

impl Connection {
    async fn send(&mut self, number: u32) -> anyhow::Result<()> {
        Ok(self.socket.send(Message::text(number.to_string())).await?)
    }

    async fn next(&mut self) -> anyhow::Result<Message> {
        tokio::time::timeout(MESSAGE_TIMEOUT, async {
            loop {
                match self.socket.next().await.context("the socket ended")?? {
                    Message::Ping(_) | Message::Pong(_) => {}
                    message => return Ok(message),
                }
            }
        })
        .await
        .context("no message in time")?
    }

    async fn next_number(&mut self) -> anyhow::Result<u32> {
        match self.next().await? {
            Message::Text(text) => Ok(text.parse()?),
            other => anyhow::bail!("expected a number, got {other:?}"),
        }
    }

    /// Reads the close frame of the server.
    async fn closed(&mut self) -> anyhow::Result<CloseFrame> {
        match self.next().await? {
            Message::Close(Some(frame)) => Ok(frame),
            other => anyhow::bail!("expected a close frame, got {other:?}"),
        }
    }
}

impl WebSocketContext {
    fn shared_port(&self) -> u16 {
        self.http.base_url.port().expect("the base URL has a port")
    }

    async fn handshake(
        &self,
        port: u16,
        path: &str,
        headers: HeaderMap,
    ) -> Result<
        (
            WebSocketStream<MaybeTlsStream<TcpStream>>,
            tokio_tungstenite::tungstenite::handshake::client::Response,
        ),
        Error,
    > {
        let mut request = format!("ws://127.0.0.1:{port}{path}").into_client_request()?;
        request.headers_mut().extend(headers);
        request.headers_mut().insert(
            "Host",
            HeaderValue::from_bytes(self.http.host_header.as_bytes()).unwrap(),
        );
        connect_async(request).await
    }

    async fn connect(&self, port: u16, path: &str) -> anyhow::Result<Connection> {
        let (socket, response) = tokio::time::timeout(
            MESSAGE_TIMEOUT,
            self.handshake(port, path, HeaderMap::new()),
        )
        .await??;
        let header = |name: &str| -> anyhow::Result<String> {
            Ok(response
                .headers()
                .get(name)
                .with_context(|| format!("the handshake has no {name} header"))?
                .to_str()?
                .to_string())
        };
        assert_eq!(
            header("Golem-Environment-Id")?,
            self.http.env_id.0.to_string()
        );
        let invocation_id = header("Golem-Invocation-Id")?;
        let invocation = self.invocation(&invocation_id).await?;
        Ok(Connection {
            socket,
            agent: AgentId(invocation.summary.agent_id),
            invocation_id,
        })
    }

    async fn invocation(&self, id: &str) -> anyhow::Result<golem_client::model::Invocation> {
        let user = &self.http.user;
        Ok(golem_client::api::InvocationClient::get_invocation(
            &user
                .deps
                .worker_service()
                .invocation_http_client(&user.token)
                .await,
            &self.http.env_id.0,
            id,
            None,
        )
        .await?)
    }

    async fn completed(&self, id: &str) -> anyhow::Result<()> {
        let state = tokio::time::timeout(MESSAGE_TIMEOUT, async {
            loop {
                let state = self.invocation(id).await?.summary.state;
                if is_terminal(&state) {
                    return Ok::<_, anyhow::Error>(state);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("the invocation did not end")??;
        assert_eq!(state, InvocationState::Completed);
        Ok(())
    }

    /// The input that the agent read. The agent answers when no other invocation runs, so the
    /// input of the lost connection has ended by then.
    async fn input_log(&self, name: &str, bound: Duration) -> anyhow::Result<Vec<String>> {
        let response = tokio::time::timeout(
            bound,
            self.http
                .get(&format!("/web-socket-agents/{name}/input-log"))
                .send(),
        )
        .await
        .context("the input of the lost connection stayed open")??;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(response.json().await?)
    }
}

fn is_terminal(state: &InvocationState) -> bool {
    matches!(
        state,
        InvocationState::Completed
            | InvocationState::BackgroundFailed
            | InvocationState::Failed
            | InvocationState::Cancelled
    )
}

fn agent_name() -> String {
    Uuid::new_v4().to_string()
}

fn assert_interrupted(entry: &str) {
    assert!(
        entry.starts_with("error:") && entry.contains("Interrupted"),
        "the guest exposes the terminal only as text: {entry}"
    );
}

#[test]
#[timeout("2m")]
async fn a_handshake_names_the_invocation_and_binds_path_and_query(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    let mut connection = context
        .connect(
            context.shared_port(),
            &format!("/web-socket-agents/{}/scale/3?delay_ms=0", agent_name()),
        )
        .await?;

    connection.send(7).await?;

    assert_eq!(connection.next_number().await?, 21);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a_handshake_of_another_origin_starts_nothing(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    let name = agent_name();
    let error = context
        .handshake(
            context.shared_port(),
            &format!("/web-socket-agents/{name}/scale/3?delay_ms=0"),
            HeaderMap::from_iter([(
                "origin".parse()?,
                HeaderValue::from_static("https://attacker.example"),
            )]),
        )
        .await
        .err()
        .context("the handshake was accepted")?;

    let Error::Http(response) = error else {
        anyhow::bail!("expected an HTTP answer, got {error:?}");
    };
    assert_eq!(response.status().as_u16(), 403);
    assert!(!response.headers().contains_key("Golem-Invocation-Id"));
    Ok(())
}

#[test]
#[timeout("2m")]
async fn messages_keep_their_type_and_a_client_close_completes_the_invocation(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    let mut connection = context
        .connect(
            context.shared_port(),
            &format!("/web-socket-agents/{}/echo", agent_name()),
        )
        .await?;
    let messages = [
        Message::text("héllo 🌍"),
        Message::binary(vec![0u8, 255, 128]),
        Message::text(""),
        Message::binary(Vec::new()),
    ];

    for message in &messages {
        connection.socket.send(message.clone()).await?;
    }
    for message in &messages {
        assert_eq!(&connection.next().await?, message);
    }
    connection
        .socket
        .close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        }))
        .await?;

    assert_eq!(connection.closed().await?.code, CloseCode::Normal);
    context.completed(&connection.invocation_id).await
}

#[test]
#[timeout("3m")]
async fn a_slow_reader_gets_every_message_once_and_in_order(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    const MESSAGES: u32 = 400;
    let name = agent_name();
    let Connection {
        socket,
        invocation_id,
        ..
    } = context
        .connect(
            context.shared_port(),
            &format!("/web-socket-agents/{name}/scale/2?delay_ms=5"),
        )
        .await?;
    let (mut sink, mut stream) = socket.split();

    let send = async {
        for number in 1..=MESSAGES {
            sink.send(Message::text(number.to_string())).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let receive = async {
        let mut received = Vec::new();
        while received.len() < MESSAGES as usize {
            if let Message::Text(text) = stream.next().await.context("the socket ended")?? {
                received.push(text.parse::<u32>()?);
            }
        }
        Ok::<_, anyhow::Error>(received)
    };
    let ((), received) = tokio::try_join!(send, receive)?;
    sink.send(Message::Close(None)).await?;

    assert_eq!(received, (1..=MESSAGES).map(|n| n * 2).collect::<Vec<_>>());
    context.completed(&invocation_id).await?;
    let expected = (1..=MESSAGES)
        .map(|n| n.to_string())
        .chain(["end".to_string()])
        .collect::<Vec<_>>();
    assert_eq!(context.input_log(&name, MESSAGE_TIMEOUT).await?, expected);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a_reset_connection_interrupts_its_input_and_a_reconnection_is_a_new_invocation(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    let relayed = RelayedWorkerService::start(context.http.user.deps.worker_service()).await?;
    let name = agent_name();
    let path = format!("/web-socket-agents/{name}/scale/2?delay_ms=0");
    let mut lost = context
        .connect(relayed.custom_request_port(), &path)
        .await?;
    lost.send(1).await?;
    assert_eq!(lost.next_number().await?, 2);

    assert!(relayed.drop_connections().await > 0);
    let mut second = context
        .connect(relayed.custom_request_port(), &path)
        .await?;
    second.send(5).await?;

    assert_eq!(second.next_number().await?, 10);
    assert_ne!(second.invocation_id, lost.invocation_id);
    assert_eq!(second.agent, lost.agent);
    // The lost client cancels nothing: its invocation read the end of its input and completed.
    context.completed(&lost.invocation_id).await?;
    second.socket.close(None).await?;
    context.completed(&second.invocation_id).await?;
    let log = context.input_log(&name, CLIENT_LOSS_TIMEOUT).await?;
    let [first, interruption, after_reconnection, end] = log.as_slice() else {
        anyhow::bail!("unexpected input: {log:?}");
    };
    assert_eq!(first, "1");
    assert_interrupted(interruption);
    assert_eq!([after_reconnection.as_str(), end.as_str()], ["5", "end"]);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn a_failed_producer_closes_after_its_items_with_only_the_kind(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    let mut connection = context
        .connect(
            context.shared_port(),
            &format!("/web-socket-agents/{}/fail-after/3", agent_name()),
        )
        .await?;

    let mut items = Vec::new();
    for _ in 0..3 {
        items.push(connection.next_number().await?);
    }
    let close = connection.closed().await?;

    assert_eq!(items, [0, 1, 2]);
    assert_eq!(close.code, CloseCode::Error);
    assert_eq!(close.reason.as_str(), "trapped");
    // The invocation ID from the handshake still reads the outcome.
    let outcome = context.invocation(&connection.invocation_id).await?;
    assert_eq!(outcome.summary.invocation_id, connection.invocation_id);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn a_message_resumes_a_suspended_agent(context: &WebSocketContext) -> anyhow::Result<()> {
    let mut connection = context
        .connect(
            context.shared_port(),
            &format!("/web-socket-agents/{}/scale/2?delay_ms=0", agent_name()),
        )
        .await?;
    connection.send(1).await?;
    assert_eq!(connection.next_number().await?, 2);
    context
        .http
        .user
        .wait_for_status(
            &OwnedAgentId::new(context.http.env_id, &connection.agent),
            AgentStatus::Suspended,
            Duration::from_secs(60),
        )
        .await?;

    connection.send(4).await?;

    assert_eq!(connection.next_number().await?, 8);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn a_connection_survives_the_loss_of_the_executors(
    context: &WebSocketContext,
    cluster: &WorkerExecutorClusterControlStub,
) -> anyhow::Result<()> {
    let name = agent_name();
    let mut connection = context
        .connect(
            context.shared_port(),
            &format!("/web-socket-agents/{name}/scale/2?delay_ms=0"),
        )
        .await?;
    connection.send(1).await?;
    assert_eq!(connection.next_number().await?, 2);

    cluster
        .kill_all_and_wait(60_000)
        .await
        .map_err(anyhow::Error::msg)?;
    let sent_while_down = connection.send(2).await;
    cluster.restart_all().await;
    sent_while_down?;
    connection.send(3).await?;

    assert_eq!(connection.next_number().await?, 4);
    assert_eq!(connection.next_number().await?, 6);
    connection.socket.close(None).await?;
    context.completed(&connection.invocation_id).await?;
    assert_eq!(
        context.input_log(&name, MESSAGE_TIMEOUT).await?,
        ["1", "2", "3", "end"]
    );
    Ok(())
}

#[test]
#[timeout("5m")]
async fn the_loss_of_the_worker_service_interrupts_the_input_after_the_lease(
    context: &WebSocketContext,
) -> anyhow::Result<()> {
    let service = RestartableWorkerService::start(&context.http.user.deps).await?;
    let name = agent_name();
    let mut connection = context
        .connect(
            service.custom_request_port(),
            &format!("/web-socket-agents/{name}/scale/2?delay_ms=0"),
        )
        .await?;
    connection.send(1).await?;
    assert_eq!(connection.next_number().await?, 2);

    let lost_at = Instant::now();
    service.kill().await;
    context.completed_after_lease(&connection, lost_at).await?;

    let log = context.input_log(&name, MESSAGE_TIMEOUT).await?;
    let [first, interruption] = log.as_slice() else {
        anyhow::bail!("unexpected input: {log:?}");
    };
    assert_eq!(first, "1");
    assert_interrupted(interruption);
    Ok(())
}

impl WebSocketContext {
    /// Waits until the invocation of a connection that was lost at `lost_at` completes.
    async fn completed_after_lease(
        &self,
        connection: &Connection,
        lost_at: Instant,
    ) -> anyhow::Result<()> {
        tokio::time::sleep(BEFORE_LEASE_END.saturating_sub(lost_at.elapsed())).await;
        let early = self.invocation(&connection.invocation_id).await?;
        assert!(
            !is_terminal(&early.summary.state),
            "the input ended before the lease"
        );
        tokio::time::sleep(CONNECTION_LEASE.saturating_sub(lost_at.elapsed())).await;
        self.completed(&connection.invocation_id).await
    }
}
