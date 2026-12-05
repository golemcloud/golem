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

use crate::command_handler::agent::parse_worker_error;
use crate::command_handler::agent::stream_output::AgentStreamOutput;
use crate::model::agent::AgentLogStreamOptions;
use crate::model::format::Format;
use anyhow::{Context, anyhow};
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::ComponentId;
use golem_common::model::{AgentEvent, AgentId, IdempotencyKey, LogLevel, Timestamp};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config, tungstenite,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace};
use url::Url;
use uuid::Uuid;

#[derive(Debug)]
struct InsecureServerCertVerifier {
    signature_algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for InsecureServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.signature_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.signature_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.signature_algorithms.supported_schemes()
    }
}

pub(crate) fn insecure_connector() -> anyhow::Result<Connector> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = InsecureServerCertVerifier {
        signature_algorithms: provider.signature_verification_algorithms,
    };
    let tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(tls_config)))
}

pub struct AgentConnection {
    request: Request,
    connector: Option<Connector>,
    output: AgentStreamOutput,
    idempotency_key: Option<IdempotencyKey>,
    active_target_idempotency_key: Arc<Mutex<Option<IdempotencyKey>>>,
    goal_reached: Arc<AtomicBool>,
    ping_interval: Duration,
    stop: CancellationToken,
}

impl AgentConnection {
    /// Initializes a worker stream. Use `run_forever` to connect and output worker events.
    pub async fn new(
        worker_service_url: Url,
        auth_token: TokenSecret,
        component_id: &ComponentId,
        agent_id: String,
        connect_options: AgentLogStreamOptions,
        allow_insecure: bool,
        format: Format,
        ping_interval: Duration,
        idempotency_key: Option<IdempotencyKey>,
    ) -> anyhow::Result<AgentConnection> {
        let (request, connector) = Self::create_request(
            worker_service_url,
            auth_token.secret().to_string(),
            component_id.0,
            agent_id,
            allow_insecure,
        )?;
        let output = AgentStreamOutput::new(connect_options, format);

        let active_target_idempotency_key = Arc::new(Mutex::new(None));
        let goal_reached = Arc::new(AtomicBool::new(false));

        Ok(Self {
            request,
            connector,
            output,
            idempotency_key,
            active_target_idempotency_key,
            goal_reached,
            ping_interval,
            stop: CancellationToken::new(),
        })
    }

    pub(super) fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }

    pub(super) async fn finish_invocation<T>(
        result: anyhow::Result<T>,
        listener: Option<(
            tokio::task::JoinHandle<anyhow::Result<()>>,
            CancellationToken,
        )>,
    ) -> anyhow::Result<T> {
        if let Some((handle, stop)) = listener {
            Self::finish_listener(handle, &stop).await;
        }
        result
    }

    pub(super) async fn finish_listener(
        mut handle: tokio::task::JoinHandle<anyhow::Result<()>>,
        stop: &CancellationToken,
    ) {
        if time::timeout(Duration::from_secs(3), &mut handle)
            .await
            .is_err()
        {
            stop.cancel();
            if time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    /// Creates a new worker connection and every time the connection is dropped tries to
    /// reconnect. If there was an idempotency_key goal, and it has been reached, the loop
    /// exits.
    pub async fn run_forever(self) -> anyhow::Result<()> {
        while !self.stop.is_cancelled() && !self.goal_reached.load(Ordering::Acquire) {
            if let Err(error) = self.run().await
                && error
                    .downcast_ref::<crate::error::service::ServiceError>()
                    .is_some_and(|error| error.is_previous_invocation_failed())
            {
                return Err(error);
            }
            self.output.flush().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        Ok(())
    }

    /// Connects to the worker event stream and outputs incoming messages until the connection is dropped
    async fn run(&self) -> anyhow::Result<()> {
        let (ws_stream, _) = connect_async_tls_with_config(
            self.request.clone(),
            None,
            false,
            self.connector.clone(),
        )
        .await
        .map_err(|e| match e {
            tungstenite::error::Error::Http(http_error_response) => {
                let status = http_error_response.status().as_u16();
                match http_error_response.body().clone() {
                    Some(body) => anyhow!(parse_worker_error(status, body)),
                    None => anyhow!("Websocket connect failed, HTTP error: {}", status),
                }
            }
            _ => anyhow!("Websocket connect failed, error: {}", e),
        })?;

        let (mut write, mut read) = ws_stream.split();
        // Poll both halves in this task, so neither can outlive the connection or keep sending
        // pings after the invocation finishes.
        let result = tokio::select! {
            () = self.stop.cancelled() => Ok(()),
            error = Self::ping_loop(&mut write, self.ping_interval) => Err(error),
            () = Self::read_loop(
                &mut read, self.output.clone(), self.active_target_idempotency_key.clone(),
                self.idempotency_key.clone(), self.goal_reached.clone(),
            ) => Ok(()),
        };
        // A missing peer close must not delay a completed invocation indefinitely.
        let _ = time::timeout(Duration::from_secs(1), async {
            write.close().await?;
            while let Some(message) = read.next().await {
                if let message @ Message::Close(_) = message? {
                    let _ = Self::parse_websocket_message(message);
                    break;
                }
            }
            Ok::<_, tungstenite::Error>(())
        })
        .await;
        result
    }

    fn create_request(
        worker_service_url: Url,
        auth_token: String,
        component_id: Uuid,
        agent_id: String,
        allow_insecure: bool,
    ) -> anyhow::Result<(Request, Option<Connector>)> {
        AgentId::validate_length(&agent_id).map_err(|err| anyhow!(err))?;

        let mut url = worker_service_url;

        let ws_schema = if url.scheme() == "http" { "ws" } else { "wss" };

        url.set_scheme(ws_schema)
            .map_err(|()| anyhow!("Failed to set ws url schema".to_string()))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("Failed to get url path for ws url".to_string()))?
            .push("v1")
            .push("components")
            .push(&component_id.to_string())
            .push("workers")
            .push(&agent_id)
            .push("connect");

        debug!(url = url.as_str(), "Worker stream connect");

        let mut request = url
            .to_string()
            .into_client_request()
            .context("Failed to create request")?;

        {
            let headers = request.headers_mut();
            headers.insert("Authorization", format!("Bearer {auth_token}").parse()?);
        }

        let connector = if allow_insecure {
            Some(insecure_connector()?)
        } else {
            None
        };
        let connector = golem_client::tls::connector_for(request.uri(), connector)?;

        Ok((request, connector))
    }

    async fn ping_loop(
        write: &mut SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>,
        ping_interval: Duration,
    ) -> anyhow::Error {
        let mut interval = time::interval(ping_interval);
        let mut cnt: i64 = 1;

        loop {
            interval.tick().await;

            let ping_result = write
                .send(Message::Ping(Bytes::from(cnt.to_ne_bytes().to_vec())))
                .await
                .context("Failed to send ping");

            if let Err(err) = ping_result {
                break err;
            }

            cnt += 1;
        }
    }

    async fn read_loop(
        read: &mut SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
        output: AgentStreamOutput,
        active_target_idempotency_key: Arc<Mutex<Option<IdempotencyKey>>>,
        idempotency_key_to_look_for: Option<IdempotencyKey>,
        goal_reached: Arc<AtomicBool>,
    ) {
        let result = read
            .try_for_each(|message| {
                let output = output.clone();
                let idempotency_key_to_look_for = idempotency_key_to_look_for.clone();
                let active_target_idempotency_key = active_target_idempotency_key.clone();
                let goal_reached = goal_reached.clone();
                async move {
                    if matches!(message, Message::Close(_)) {
                        let _ = Self::parse_websocket_message(message);
                        return Err(tungstenite::error::Error::ConnectionClosed);
                    }
                    let mut active_target_idempotency_key = active_target_idempotency_key.lock().await;
                    let matching = match &idempotency_key_to_look_for {
                        Some(idempotency_key_to_look_for) => {
                            if let Some(active_target_idempotency_key) = &*active_target_idempotency_key {
                                idempotency_key_to_look_for == active_target_idempotency_key
                            } else {
                                false
                            }
                        }
                        None => true,
                    };

                    let worker_event = Self::parse_websocket_message(message);
                    match worker_event {
                        None => {}
                        Some(msg) => match msg {
                            AgentEvent::StdOut { timestamp, bytes } => {
                                if matching {
                                    output
                                        .emit_stdout(
                                            timestamp,
                                            String::from_utf8_lossy(&bytes).to_string(),
                                        )
                                        .await;
                                }
                            }
                            AgentEvent::StdErr { timestamp, bytes } => {
                                if matching {
                                    output
                                        .emit_stderr(
                                            timestamp,
                                            String::from_utf8_lossy(&bytes).to_string(),
                                        )
                                        .await;
                                }
                            }
                            AgentEvent::Log {
                                timestamp,
                                level,
                                context,
                                message,
                            } => {
                                if matching {
                                    output.emit_log(timestamp, level, context, message).await;
                                }
                            }
                            AgentEvent::InvocationStart {
                                timestamp,
                                function,
                                idempotency_key,
                            } => {
                                if matching
                                    || idempotency_key_to_look_for.as_ref()
                                        == Some(&idempotency_key)
                                {
                                    if idempotency_key_to_look_for.as_ref() == Some(&idempotency_key) {
                                        *active_target_idempotency_key = Some(idempotency_key.clone());
                                    }
                                    output
                                        .emit_invocation_start(timestamp, function, idempotency_key)
                                        .await;
                                }
                            }
                            AgentEvent::InvocationFinished {
                                timestamp,
                                function,
                                idempotency_key,
                            } => {
                                if matching {
                                    output
                                        .emit_invocation_finished(
                                            timestamp,
                                            function,
                                            idempotency_key.clone(),
                                        )
                                        .await;

                                    if idempotency_key_to_look_for == Some(idempotency_key) {
                                        active_target_idempotency_key.take();
                                        goal_reached.store(true, Ordering::Release);
                                    }
                                }
                            }
                            AgentEvent::PluginError {
                                timestamp,
                                plugin_name,
                                message,
                            } => {
                                if matching {
                                    output
                                        .emit_log(
                                            timestamp,
                                            LogLevel::Error,
                                            format!("plugin:{plugin_name}"),
                                            message,
                                        )
                                        .await;
                                }
                            }
                            AgentEvent::SnapshotRecoverySucceeded {
                                timestamp,
                                snapshot_index,
                            } => {
                                if matching {
                                    output
                                        .emit_log(
                                            timestamp,
                                            LogLevel::Info,
                                            "snapshot-recovery".to_string(),
                                            format!("loaded snapshot from oplog index {snapshot_index}"),
                                        )
                                        .await;
                                }
                            }
                            AgentEvent::SnapshotRecoveryFailed {
                                timestamp,
                                snapshot_index,
                                error,
                            } => {
                                if matching {
                                    output
                                        .emit_log(
                                            timestamp,
                                            LogLevel::Error,
                                            "snapshot-recovery".to_string(),
                                            format!(
                                                "failed to load snapshot from oplog index {snapshot_index}: {error}"
                                            ),
                                        )
                                        .await;
                                }
                            }
                            AgentEvent::ClientLagged {
                                number_of_missed_messages,
                            } => {
                                output
                                    .emit_missed_messages(
                                        Timestamp::now_utc(),
                                        number_of_missed_messages,
                                    )
                                    .await;
                            }
                        },
                    }

                    if goal_reached.load(Ordering::Acquire) {
                        // Early return from the stream as the goal of observing a given idempotency key has been reached
                        Err(tungstenite::error::Error::ConnectionClosed)
                    } else {
                        Ok(())
                    }
                }
            })
            .await;

        match result {
            Ok(()) | Err(tungstenite::error::Error::ConnectionClosed) => {
                // successful exit
                output.emit_stream_closed(Timestamp::now_utc()).await;
            }
            Err(error) => {
                output.emit_stream_error(Timestamp::now_utc(), error).await;
            }
        }
    }

    fn parse_websocket_message(message: Message) -> Option<AgentEvent> {
        match message {
            Message::Text(str) => {
                let parsed: serde_json::Result<AgentEvent> = serde_json::from_str(str.as_str());

                match parsed {
                    Ok(parsed) => Some(parsed),
                    Err(err) => {
                        error!("Failed to parse worker connect message: {err}");
                        None
                    }
                }
            }
            Message::Binary(data) => {
                let parsed: serde_json::Result<AgentEvent> = serde_json::from_slice(data.as_ref());
                match parsed {
                    Ok(parsed) => Some(parsed),
                    Err(err) => {
                        error!("Failed to parse worker connect message: {err}");
                        None
                    }
                }
            }
            Message::Ping(_) => {
                trace!("Ignore ping");
                None
            }
            Message::Pong(_) => {
                trace!("Ignore pong");
                None
            }
            Message::Close(details) => {
                match details {
                    Some(closed_frame) => {
                        info!("Connection Closed: {}", closed_frame);
                    }
                    None => {
                        info!("Connection Closed");
                    }
                }
                None
            }
            Message::Frame(f) => {
                debug!("Ignored unexpected frame {f:?}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[test]
    async fn failed_invocation_sends_a_close_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let connection = AgentConnection::new(
            url,
            TokenSecret::new(),
            &ComponentId(Uuid::new_v4()),
            "test-agent".into(),
            AgentLogStreamOptions {
                colors: false,
                show_timestamp: false,
                show_level: false,
                logs_only: false,
            },
            false,
            Format::Json,
            Duration::from_secs(60),
            None,
        )
        .await
        .unwrap();
        let stop = connection.stop_token();
        let run = tokio::spawn(connection.run_forever());
        let (connected, wait_for_connection) = tokio::sync::oneshot::channel();
        let (result, ()) = time::timeout(Duration::from_secs(6), async {
            tokio::join!(
                async {
                    wait_for_connection.await.unwrap();
                    AgentConnection::finish_invocation(
                        Err::<(), _>(anyhow!("invocation request failed")),
                        Some((run, stop.clone())),
                    )
                    .await
                },
                async {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut websocket = accept_async(socket).await.unwrap();
                    connected.send(()).unwrap();
                    loop {
                        match websocket.next().await {
                            Some(Ok(Message::Close(_))) => break,
                            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                            other => {
                                panic!("expected a close after invocation failure, got {other:?}")
                            }
                        }
                    }
                    websocket.flush().await.unwrap();
                }
            )
        })
        .await
        .expect("a failed invocation must close the connected socket before returning");
        assert_eq!(result.unwrap_err().to_string(), "invocation request failed");
        assert!(stop.is_cancelled());
    }

    #[test]
    async fn trigger_stream_timeout_sends_a_close_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let connection = AgentConnection::new(
            url,
            TokenSecret::new(),
            &ComponentId(Uuid::new_v4()),
            "test-agent".into(),
            AgentLogStreamOptions {
                colors: false,
                show_timestamp: false,
                show_level: false,
                logs_only: false,
            },
            false,
            Format::Json,
            Duration::from_secs(60),
            None,
        )
        .await
        .unwrap();
        let stop = connection.stop_token();
        let run = tokio::spawn(connection.run_forever());
        time::timeout(Duration::from_secs(6), async {
            tokio::join!(AgentConnection::finish_listener(run, &stop), async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut websocket = accept_async(socket).await.unwrap();
                loop {
                    match websocket.next().await {
                        Some(Ok(Message::Close(_))) => break,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        other => {
                            panic!("expected the trigger listener close handshake, got {other:?}")
                        }
                    }
                }
                websocket.flush().await.unwrap();
            });
        })
        .await
        .expect("the trigger timeout must close the socket and finish the listener");
        assert!(stop.is_cancelled());
    }

    #[test]
    async fn peer_initiated_close_is_acknowledged() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let connection = AgentConnection::new(
            url,
            TokenSecret::new(),
            &ComponentId(Uuid::new_v4()),
            "test-agent".into(),
            AgentLogStreamOptions {
                colors: false,
                show_timestamp: false,
                show_level: false,
                logs_only: false,
            },
            false,
            Format::Json,
            Duration::from_secs(60),
            None,
        )
        .await
        .unwrap();

        time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(connection.run(), async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut websocket = accept_async(socket).await.unwrap();
                websocket.close(None).await.unwrap();
                loop {
                    match websocket.next().await {
                        Some(Ok(Message::Close(_))) => break,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        other => panic!("expected the peer close acknowledgement, got {other:?}"),
                    }
                }
            });
            result.unwrap();
        })
        .await
        .expect("the client must flush its reply to a peer-initiated close");
    }

    #[test]
    async fn invocation_stream_waits_for_target_finish_after_nested_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let target = IdempotencyKey::fresh();
        let child = IdempotencyKey::fresh();
        let grandchild = IdempotencyKey::fresh();
        let unrelated = IdempotencyKey::fresh();
        let timestamp = Timestamp::now_utc();
        let events = [
            AgentEvent::InvocationStart {
                timestamp,
                function: "unrelated".into(),
                idempotency_key: unrelated.clone(),
            },
            AgentEvent::StdOut {
                timestamp,
                bytes: b"unrelated output must be filtered\n".to_vec(),
            },
            AgentEvent::InvocationFinished {
                timestamp,
                function: "unrelated".into(),
                idempotency_key: unrelated,
            },
            AgentEvent::InvocationStart {
                timestamp,
                function: "hello".into(),
                idempotency_key: target.clone(),
            },
            AgentEvent::InvocationStart {
                timestamp,
                function: "child".into(),
                idempotency_key: child.clone(),
            },
            AgentEvent::InvocationStart {
                timestamp,
                function: "grandchild".into(),
                idempotency_key: grandchild,
            },
            AgentEvent::StdOut {
                timestamp,
                bytes: b"nested stdout\n".to_vec(),
            },
            AgentEvent::StdErr {
                timestamp,
                bytes: b"nested stderr\n".to_vec(),
            },
            AgentEvent::InvocationFinished {
                timestamp,
                function: "child".into(),
                idempotency_key: child,
            },
            AgentEvent::Log {
                timestamp,
                level: LogLevel::Info,
                context: "hello".into(),
                message: "summary after nested calls".into(),
            },
            // Terminal events can use a different function name from the start.
            AgentEvent::InvocationFinished {
                timestamp,
                function: "interrupted during retry".into(),
                idempotency_key: target.clone(),
            },
        ];
        let server = async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(socket).await.unwrap();
            for event in events {
                websocket
                    .send(Message::Text(serde_json::to_string(&event).unwrap().into()))
                    .await
                    .unwrap();
            }
            loop {
                match websocket.next().await {
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                    other => panic!("expected the client close handshake, got {other:?}"),
                }
            }
            websocket.flush().await.unwrap();
        };
        let connection = AgentConnection::new(
            url,
            TokenSecret::new(),
            &ComponentId(Uuid::new_v4()),
            "test-agent".into(),
            AgentLogStreamOptions {
                colors: false,
                show_timestamp: false,
                show_level: false,
                logs_only: false,
            },
            false,
            Format::Json,
            Duration::from_secs(60),
            Some(target),
        )
        .await
        .unwrap();

        time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(connection.run_forever(), server);
            result.unwrap();
        })
        .await
        .expect("the stream must exit after the target finish, even with unfinished nested calls");
    }
}
