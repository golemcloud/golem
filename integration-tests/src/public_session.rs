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

//! A client of the public WebSocket invocation session of the worker service.

use futures::{SinkExt, StreamExt};
use golem_common::model::auth::TokenSecret;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_SUBPROTOCOL, PublicClientMessage, PublicServerMessage, decode_server_text,
    encode_client_text,
};
use golem_test_framework::config::TestDependencies;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type PublicWebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// A WebSocket connection to the public invocation session endpoint of an environment.
#[derive(Debug)]
pub struct PublicInvocationSocket {
    socket: PublicWebSocket,
}

impl PublicInvocationSocket {
    /// Connects with the invocation session subprotocol, and checks that the server accepts it.
    pub async fn connect<Deps: TestDependencies>(
        deps: &Deps,
        environment_id: EnvironmentId,
        token: Option<&TokenSecret>,
    ) -> Result<Self, WebSocketError> {
        Self::connect_with_subprotocol(
            deps,
            environment_id,
            token,
            Some(INVOCATION_SESSION_SUBPROTOCOL),
        )
        .await
    }

    /// Connects with `subprotocol`, or with no subprotocol header for `None`. Only for the
    /// invocation session subprotocol it checks that the server accepts it.
    pub async fn connect_with_subprotocol<Deps: TestDependencies>(
        deps: &Deps,
        environment_id: EnvironmentId,
        token: Option<&TokenSecret>,
        subprotocol: Option<&str>,
    ) -> Result<Self, WebSocketError> {
        let worker_service = deps.worker_service();
        let url = format!(
            "ws://{}:{}/v1/runtime/envs/{environment_id}/invoke-agent-session",
            worker_service.http_host(),
            worker_service.http_port()
        );
        let mut request = url.into_client_request()?;
        if let Some(token) = token {
            request.headers_mut().insert(
                AUTHORIZATION,
                format!("Bearer {}", token.secret()).parse().unwrap(),
            );
        }
        if let Some(subprotocol) = subprotocol {
            request
                .headers_mut()
                .insert(SEC_WEBSOCKET_PROTOCOL, subprotocol.parse().unwrap());
        }
        let (socket, response) = tokio_tungstenite::connect_async(request).await?;
        if subprotocol == Some(INVOCATION_SESSION_SUBPROTOCOL) {
            assert_eq!(
                response
                    .headers()
                    .get(SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|value| value.to_str().ok()),
                Some(INVOCATION_SESSION_SUBPROTOCOL)
            );
        }
        Ok(Self { socket })
    }

    /// The underlying WebSocket, for raw frames and the close handshake.
    pub fn socket(&mut self) -> &mut PublicWebSocket {
        &mut self.socket
    }

    pub async fn send(&mut self, request: &PublicClientMessage) -> anyhow::Result<()> {
        self.socket
            .send(Message::Text(encode_client_text(request)?.into()))
            .await?;
        Ok(())
    }

    /// The next session message. It answers pings, skips pongs and raw frames, and fails on a
    /// binary frame, a close frame or the end of the connection.
    pub async fn receive(&mut self) -> anyhow::Result<PublicServerMessage> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    return decode_server_text(text.as_bytes()).map_err(Into::into);
                }
                Some(Ok(Message::Ping(payload))) => {
                    self.socket.send(Message::Pong(payload)).await?
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                Some(Ok(Message::Binary(_))) => {
                    anyhow::bail!("public invocation returned an unexpected binary frame")
                }
                Some(Ok(Message::Close(close))) => {
                    anyhow::bail!("public invocation closed before its next response: {close:?}")
                }
                Some(Err(error)) => return Err(error.into()),
                None => {
                    anyhow::bail!("public invocation connection ended before its next response")
                }
            }
        }
    }

    /// The message that makes the invocation's streams ready: an `InvocationAccepted` with
    /// mappings, or the `InvocationReady` that follows an `InvocationAccepted` without them.
    pub async fn receive_stream_readiness(&mut self) -> anyhow::Result<PublicServerMessage> {
        let response = self.receive().await?;
        match response {
            PublicServerMessage::InvocationAccepted { ref mappings, .. } if mappings.is_empty() => {
                let ready = self.receive().await?;
                anyhow::ensure!(
                    matches!(ready, PublicServerMessage::InvocationReady { .. }),
                    "expected stream readiness, got {ready:?}"
                );
                Ok(ready)
            }
            PublicServerMessage::InvocationAccepted { .. } => Ok(response),
            other => anyhow::bail!("invocation was not accepted: {other:?}"),
        }
    }

    /// Sends `start` on a new connection and returns every message up to and including the
    /// `InvocationRejected` or `InvocationFinished`, after which the server must close the
    /// connection cleanly.
    pub async fn run_to_terminal<Deps: TestDependencies>(
        deps: &Deps,
        environment_id: EnvironmentId,
        token: &TokenSecret,
        start: PublicClientMessage,
    ) -> anyhow::Result<Vec<PublicServerMessage>> {
        let mut socket = Self::connect(deps, environment_id, Some(token)).await?;
        socket.send(&start).await?;

        let mut responses = Vec::new();
        loop {
            let response = socket.receive().await?;
            let terminal = matches!(
                response,
                PublicServerMessage::InvocationRejected { .. }
                    | PublicServerMessage::InvocationFinished { .. }
            );
            responses.push(response);
            if terminal {
                break;
            }
        }
        match socket.socket.next().await {
            Some(Ok(Message::Close(_))) => {}
            other => {
                anyhow::bail!("completed public invocation must close cleanly, got {other:?}")
            }
        }
        Ok(responses)
    }
}
