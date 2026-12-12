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

use crate::client::raw_reqwest_client_builder;
use crate::command_handler::agent::parse_worker_error;
use crate::command_handler::agent::stream_output::AgentStreamOutput;
use crate::config::HttpClientConfig;
use crate::context::Context as CliContext;
use crate::model::agent::AgentLogStreamOptions;
use crate::model::format::Format;
use anyhow::{Context, anyhow};
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt, future};
use golem_common::model::InvocationId;
use golem_common::model::auth::TokenSecret;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentEvent, AgentId, LogLevel, Timestamp};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::{task, time};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config, tungstenite,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace};
use url::Url;

#[derive(Clone, Debug)]
pub(crate) enum AgentStreamItem {
    Stdout {
        timestamp: Timestamp,
        message: String,
    },
    Stderr {
        timestamp: Timestamp,
        message: String,
    },
    Log {
        timestamp: Timestamp,
        level: LogLevel,
        context: String,
        message: String,
    },
    InvocationStarted {
        timestamp: Timestamp,
        function: String,
        invocation_id: InvocationId,
    },
    InvocationFinished {
        timestamp: Timestamp,
        function: String,
        invocation_id: InvocationId,
    },
    PluginError {
        timestamp: Timestamp,
        plugin_name: String,
        message: String,
    },
    SnapshotRecoverySucceeded {
        timestamp: Timestamp,
        snapshot_index: u64,
    },
    SnapshotRecoveryFailed {
        timestamp: Timestamp,
        snapshot_index: u64,
        error: String,
    },
    ServerLagged {
        timestamp: Timestamp,
        missed: u64,
    },
    StreamClosed {
        timestamp: Timestamp,
    },
    StreamError {
        timestamp: Timestamp,
        error: String,
    },
}

impl AgentStreamItem {
    pub(crate) fn timestamp(&self) -> Timestamp {
        match self {
            Self::Stdout { timestamp, .. }
            | Self::Stderr { timestamp, .. }
            | Self::Log { timestamp, .. }
            | Self::InvocationStarted { timestamp, .. }
            | Self::InvocationFinished { timestamp, .. }
            | Self::PluginError { timestamp, .. }
            | Self::SnapshotRecoverySucceeded { timestamp, .. }
            | Self::SnapshotRecoveryFailed { timestamp, .. }
            | Self::ServerLagged { timestamp, .. }
            | Self::StreamClosed { timestamp }
            | Self::StreamError { timestamp, .. } => *timestamp,
        }
    }
}

impl From<AgentEvent> for AgentStreamItem {
    fn from(event: AgentEvent) -> Self {
        match event {
            AgentEvent::StdOut {
                timestamp, bytes, ..
            } => Self::Stdout {
                timestamp,
                message: String::from_utf8_lossy(&bytes).into_owned(),
            },
            AgentEvent::StdErr {
                timestamp, bytes, ..
            } => Self::Stderr {
                timestamp,
                message: String::from_utf8_lossy(&bytes).into_owned(),
            },
            AgentEvent::Log {
                timestamp,
                level,
                context,
                message,
                ..
            } => Self::Log {
                timestamp,
                level,
                context,
                message,
            },
            AgentEvent::InvocationStart {
                timestamp,
                function,
                invocation_id,
            } => Self::InvocationStarted {
                timestamp,
                function,
                invocation_id,
            },
            AgentEvent::InvocationFinished {
                timestamp,
                function,
                invocation_id,
            } => Self::InvocationFinished {
                timestamp,
                function,
                invocation_id,
            },
            AgentEvent::PluginError {
                timestamp,
                plugin_name,
                message,
            } => Self::PluginError {
                timestamp,
                plugin_name,
                message,
            },
            AgentEvent::SnapshotRecoverySucceeded {
                timestamp,
                snapshot_index,
            } => Self::SnapshotRecoverySucceeded {
                timestamp,
                snapshot_index: snapshot_index.as_u64(),
            },
            AgentEvent::SnapshotRecoveryFailed {
                timestamp,
                snapshot_index,
                error,
            } => Self::SnapshotRecoveryFailed {
                timestamp,
                snapshot_index: snapshot_index.as_u64(),
                error,
            },
            AgentEvent::ClientLagged {
                number_of_missed_messages,
            } => Self::ServerLagged {
                timestamp: Timestamp::now_utc(),
                missed: number_of_missed_messages,
            },
        }
    }
}

#[async_trait::async_trait]
pub(crate) trait AgentStreamConsumer: Send + Sync {
    async fn connected(&self) {}
    async fn consume(&self, item: AgentStreamItem);
    async fn flush(&self) {}
}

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

/// The invocation that a connection shows and whose `InvocationFinished` ends it. The caller sets
/// the target when the server returns the accepted invocation ID, which can be after the
/// invocation finished. The target's `InvocationFinished` is shown only after the caller has
/// written its own output of the invocation, such as streamed result values.
#[derive(Clone)]
pub struct InvocationGoal {
    target: watch::Sender<Option<InvocationId>>,
    output_written: watch::Sender<bool>,
    reached: Arc<AtomicBool>,
}

impl InvocationGoal {
    fn new() -> Self {
        Self {
            target: watch::Sender::new(None),
            output_written: watch::Sender::new(false),
            reached: Arc::default(),
        }
    }

    pub fn set_target(&self, invocation_id: InvocationId) {
        self.target.send_replace(Some(invocation_id));
    }

    pub fn set_output_written(&self) {
        self.output_written.send_replace(true);
    }

    fn is_reached(&self) -> bool {
        self.reached.load(Ordering::Acquire)
    }
}

/// The live output of one invocation. The connection opens once the agent of the invocation is
/// known, such as when the server accepts the invocation. A new connection first receives the
/// agent's recent events, so a connection that opens at the acceptance still shows the output
/// of the invocation from its start.
pub struct LiveOutput {
    ctx: Arc<CliContext>,
    environment_id: EnvironmentId,
    options: AgentLogStreamOptions,
    goal: Option<InvocationGoal>,
    connection: std::sync::Mutex<Option<task::JoinHandle<anyhow::Result<()>>>>,
    stop: CancellationToken,
}

impl LiveOutput {
    /// With `wait_for_invocation`, the output ends with the invocation's `InvocationFinished`.
    pub fn new(
        ctx: Arc<CliContext>,
        environment_id: EnvironmentId,
        options: AgentLogStreamOptions,
        wait_for_invocation: bool,
    ) -> Self {
        Self {
            ctx,
            environment_id,
            options,
            goal: wait_for_invocation.then(InvocationGoal::new),
            connection: std::sync::Mutex::new(None),
            stop: CancellationToken::new(),
        }
    }

    pub fn invocation_goal(&self) -> Option<InvocationGoal> {
        self.goal.clone()
    }

    /// Targets the accepted invocation, and opens the connection to its agent unless it is open.
    pub async fn accepted(
        &self,
        agent_id: &AgentId,
        agent_name: &str,
        invocation_id: InvocationId,
    ) -> anyhow::Result<()> {
        if let Some(goal) = &self.goal {
            goal.set_target(invocation_id);
        }
        self.open(agent_id, agent_name).await
    }

    /// Opens the connection to `agent_id` unless it is open.
    pub async fn open(&self, agent_id: &AgentId, agent_name: &str) -> anyhow::Result<()> {
        if self.connection.lock().unwrap().is_some() {
            return Ok(());
        }
        let mut connection = AgentConnection::new(
            self.ctx.worker_service_url().clone(),
            self.ctx.auth_token().await?,
            &self.environment_id,
            agent_id,
            agent_name.to_string(),
            self.options.clone(),
            self.ctx.allow_insecure(),
            self.ctx.format(),
            self.ctx.agent_stream_ping_interval(),
            false,
        )
        .await?;
        connection.goal = self.goal.clone();
        connection.stop = self.stop.clone();
        let mut slot = self.connection.lock().unwrap();
        if slot.is_none() {
            *slot = Some(tokio::spawn(connection.run_forever()));
        }
        Ok(())
    }

    /// Marks the caller's own output as written, then gives the connection a short time to show
    /// the rest of the invocation's output.
    pub async fn finish(&self) {
        if let Some(goal) = &self.goal {
            goal.set_output_written();
        }
        let handle = self.connection.lock().unwrap().take();
        if let Some(handle) = handle {
            Self::finish_listener(handle, &self.stop).await;
        }
    }

    async fn finish_listener(
        mut handle: task::JoinHandle<anyhow::Result<()>>,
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
}

/// The most bytes of events the filter holds while the target is unknown. Past it the oldest
/// held events are dropped.
const HELD_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// Selects the events of one invocation. A new connection first receives the agent's recent
/// event history, and the target is known only when the server has accepted the invocation, so
/// until then the filter holds events, at most `HELD_EVENT_BYTES` of them. When the target
/// loses held events to that bound, a `ClientLagged` notice stands in for them.
#[derive(Default)]
struct TargetFilter {
    target: Option<InvocationId>,
    held: VecDeque<(InvocationId, AgentEvent, usize)>,
    held_bytes: usize,
    dropped: HashMap<InvocationId, u64>,
}

impl TargetFilter {
    /// Returns the events to show now.
    fn accept(&mut self, event: AgentEvent) -> Vec<AgentEvent> {
        if let AgentEvent::ClientLagged { .. } = event {
            return vec![event];
        }
        let Some(invocation_id) = event_invocation_id(&event) else {
            return Vec::new();
        };
        match self.target {
            Some(target) if target == invocation_id => vec![event],
            Some(_) => Vec::new(),
            None => {
                let size = held_size(&event);
                self.held.push_back((invocation_id, event, size));
                self.held_bytes += size;
                while self.held_bytes > HELD_EVENT_BYTES
                    && let Some((dropped, _, size)) = self.held.pop_front()
                {
                    self.held_bytes -= size;
                    *self.dropped.entry(dropped).or_default() += 1;
                }
                Vec::new()
            }
        }
    }

    /// Sets the target and returns its held events.
    fn set_target(&mut self, target: InvocationId) -> Vec<AgentEvent> {
        self.target = Some(target);
        let lagged = self
            .dropped
            .remove(&target)
            .map(|number_of_missed_messages| AgentEvent::ClientLagged {
                number_of_missed_messages,
            });
        let events = lagged
            .into_iter()
            .chain(
                self.held
                    .drain(..)
                    .filter(|(invocation_id, _, _)| *invocation_id == target)
                    .map(|(_, event, _)| event),
            )
            .collect();
        self.held_bytes = 0;
        self.dropped.clear();
        events
    }
}

/// The bytes a held event counts against `HELD_EVENT_BYTES`: its text and a fixed share, so
/// many small events are bounded as well.
fn held_size(event: &AgentEvent) -> usize {
    let text = match event {
        AgentEvent::StdOut { bytes, .. } | AgentEvent::StdErr { bytes, .. } => bytes.len(),
        AgentEvent::Log {
            context, message, ..
        } => context.len() + message.len(),
        AgentEvent::InvocationStart { function, .. }
        | AgentEvent::InvocationFinished { function, .. } => function.len(),
        AgentEvent::PluginError { .. }
        | AgentEvent::SnapshotRecoverySucceeded { .. }
        | AgentEvent::SnapshotRecoveryFailed { .. }
        | AgentEvent::ClientLagged { .. } => 0,
    };
    std::mem::size_of::<AgentEvent>() + text
}

fn event_invocation_id(event: &AgentEvent) -> Option<InvocationId> {
    match event {
        AgentEvent::StdOut { invocation_id, .. }
        | AgentEvent::StdErr { invocation_id, .. }
        | AgentEvent::Log { invocation_id, .. } => *invocation_id,
        AgentEvent::InvocationStart { invocation_id, .. }
        | AgentEvent::InvocationFinished { invocation_id, .. } => Some(*invocation_id),
        AgentEvent::PluginError { .. }
        | AgentEvent::SnapshotRecoverySucceeded { .. }
        | AgentEvent::SnapshotRecoveryFailed { .. }
        | AgentEvent::ClientLagged { .. } => None,
    }
}

pub struct AgentConnection {
    request: Request,
    connector: Option<Connector>,
    http_client: reqwest::Client,
    output: AgentStreamOutput,
    consumer: Option<Arc<dyn AgentStreamConsumer>>,
    agent_name: String,
    goal: Option<InvocationGoal>,
    ping_interval: Duration,
    stop: CancellationToken,
}

impl AgentConnection {
    /// Initializes a worker stream. Use `run_forever` to connect and output worker events.
    /// `agent_name` is the agent's display form, which the events show.
    pub async fn new(
        worker_service_url: Url,
        auth_token: TokenSecret,
        environment_id: &EnvironmentId,
        agent_id: &AgentId,
        agent_name: String,
        connect_options: AgentLogStreamOptions,
        allow_insecure: bool,
        format: Format,
        ping_interval: Duration,
        wait_for_invocation: bool,
    ) -> anyhow::Result<AgentConnection> {
        let (request, connector) = Self::create_request(
            worker_service_url,
            auth_token.secret().to_string(),
            environment_id,
            agent_id,
            allow_insecure,
        )?;
        let output = AgentStreamOutput::new(connect_options, format);

        Ok(Self {
            request,
            connector,
            http_client: raw_reqwest_client_builder(&HttpClientConfig::new_for_service_calls(
                allow_insecure,
            ))
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
            output,
            consumer: None,
            agent_name,
            goal: wait_for_invocation.then(InvocationGoal::new),
            ping_interval,
            stop: CancellationToken::new(),
        })
    }

    pub(crate) fn with_consumer(mut self, consumer: Arc<dyn AgentStreamConsumer>) -> Self {
        self.consumer = Some(consumer);
        self
    }

    pub(crate) async fn run_once(&self) -> anyhow::Result<()> {
        self.run().await
    }

    /// The goal of a connection created with `wait_for_invocation`.
    #[cfg(test)]
    pub fn invocation_goal(&self) -> Option<InvocationGoal> {
        self.goal.clone()
    }

    /// Creates a new worker connection and every time the connection is dropped tries to
    /// reconnect. The loop exits when the invocation goal is reached.
    pub async fn run_forever(self) -> anyhow::Result<()> {
        while !self.stop.is_cancelled()
            && !self.goal.as_ref().is_some_and(InvocationGoal::is_reached)
        {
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
        let (ws_stream, _) = match connect_async_tls_with_config(
            self.request.clone(),
            None,
            false,
            self.connector.clone(),
        )
        .await
        {
            Ok(connection) => connection,
            Err(tungstenite::error::Error::Http(response)) => {
                if let Some(body) = response.body() {
                    let error = parse_worker_error(response.status().as_u16(), body.clone());
                    if matches!(
                        error.kind,
                        crate::error::service::ServiceErrorKind::ErrorResponse(_)
                    ) {
                        return Err(error.into());
                    }
                }
                // Tungstenite retains only the body bytes read with the handshake headers.
                // Repeat the read-only request with an HTTP client to read the complete error.
                let mut url = Url::parse(&self.request.uri().to_string())?;
                let scheme = if url.scheme() == "ws" {
                    "http"
                } else {
                    "https"
                };
                url.set_scheme(scheme)
                    .map_err(|()| anyhow!("Failed to set HTTP url scheme"))?;
                let response = self
                    .http_client
                    .get(url)
                    .headers(self.request.headers().clone())
                    .send()
                    .await?;
                let status = response.status().as_u16();
                return Err(parse_worker_error(status, response.bytes().await?.to_vec()).into());
            }
            Err(error) => return Err(anyhow!("Websocket connect failed, error: {}", error)),
        };

        let (mut write, mut read) = ws_stream.split();
        if let Some(consumer) = &self.consumer {
            consumer.connected().await;
        }
        // Poll both halves in this task, so neither can outlive the connection or keep sending
        // pings after the invocation finishes.
        let result = tokio::select! {
            () = self.stop.cancelled() => Ok(()),
            error = Self::ping_loop(&mut write, self.ping_interval) => Err(error),
            () = Self::read_loop(
                &mut read,
                self.output.clone(),
                self.consumer.clone(),
                self.agent_name.clone(),
                self.goal.clone(),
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

    async fn emit(output: &AgentStreamOutput, agent_name: &str, event: AgentEvent) {
        let display_id = |invocation_id: InvocationId| format!("{agent_name}.{invocation_id}");
        match event {
            AgentEvent::StdOut {
                timestamp,
                bytes,
                invocation_id,
            } => {
                output
                    .emit_stdout(
                        timestamp,
                        String::from_utf8_lossy(&bytes).to_string(),
                        invocation_id.map(display_id),
                    )
                    .await;
            }
            AgentEvent::StdErr {
                timestamp,
                bytes,
                invocation_id,
            } => {
                output
                    .emit_stderr(
                        timestamp,
                        String::from_utf8_lossy(&bytes).to_string(),
                        invocation_id.map(display_id),
                    )
                    .await;
            }
            AgentEvent::Log {
                timestamp,
                level,
                context,
                message,
                invocation_id,
            } => {
                output
                    .emit_log(
                        timestamp,
                        level,
                        context,
                        message,
                        invocation_id.map(display_id),
                    )
                    .await;
            }
            AgentEvent::InvocationStart {
                timestamp,
                function,
                invocation_id,
            } => {
                output
                    .emit_invocation_start(timestamp, function, display_id(invocation_id))
                    .await;
            }
            AgentEvent::InvocationFinished {
                timestamp,
                function,
                invocation_id,
            } => {
                output
                    .emit_invocation_finished(timestamp, function, display_id(invocation_id))
                    .await;
            }
            AgentEvent::PluginError {
                timestamp,
                plugin_name,
                message,
            } => {
                output
                    .emit_log(
                        timestamp,
                        LogLevel::Error,
                        format!("plugin:{plugin_name}"),
                        message,
                        None,
                    )
                    .await;
            }
            AgentEvent::SnapshotRecoverySucceeded {
                timestamp,
                snapshot_index,
            } => {
                output
                    .emit_log(
                        timestamp,
                        LogLevel::Info,
                        "snapshot-recovery".to_string(),
                        format!("loaded snapshot from oplog index {snapshot_index}"),
                        None,
                    )
                    .await;
            }
            AgentEvent::SnapshotRecoveryFailed {
                timestamp,
                snapshot_index,
                error,
            } => {
                output
                    .emit_log(
                        timestamp,
                        LogLevel::Error,
                        "snapshot-recovery".to_string(),
                        format!(
                            "failed to load snapshot from oplog index {snapshot_index}: {error}"
                        ),
                        None,
                    )
                    .await;
            }
            AgentEvent::ClientLagged {
                number_of_missed_messages,
            } => {
                output
                    .emit_missed_messages(Timestamp::now_utc(), number_of_missed_messages)
                    .await;
            }
        }
    }

    fn create_request(
        worker_service_url: Url,
        auth_token: String,
        environment_id: &EnvironmentId,
        agent_id: &AgentId,
        allow_insecure: bool,
    ) -> anyhow::Result<(Request, Option<Connector>)> {
        let mut url = worker_service_url;

        let ws_schema = if url.scheme() == "http" { "ws" } else { "wss" };

        url.set_scheme(ws_schema)
            .map_err(|()| anyhow!("Failed to set ws url schema".to_string()))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("Failed to get url path for ws url".to_string()))?
            .push("v1")
            .push("runtime")
            .push("envs")
            .push(&environment_id.to_string())
            .push("agents")
            .push(&agent_id.to_string())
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
        consumer: Option<Arc<dyn AgentStreamConsumer>>,
        agent_name: String,
        goal: Option<InvocationGoal>,
    ) {
        let mut filter = TargetFilter::default();
        let mut target = goal.as_ref().map(|goal| goal.target.subscribe());
        let result = loop {
            let events = if let Some(target_rx) = target.as_mut()
                && filter.target.is_none()
                && let Some(invocation_id) = *target_rx.borrow_and_update()
            {
                filter.set_target(invocation_id)
            } else {
                let message = tokio::select! {
                    message = read.next() => message,
                    _ = async {
                        match target.as_mut() {
                            Some(target_rx) if filter.target.is_none() => {
                                let _ = target_rx.changed().await;
                            }
                            _ => future::pending::<()>().await,
                        }
                    } => continue,
                };
                let message = match message {
                    None => break Ok(()),
                    Some(Err(error)) => break Err(error),
                    Some(Ok(message @ Message::Close(_))) => {
                        let _ = Self::parse_websocket_message(message);
                        break Ok(());
                    }
                    Some(Ok(message)) => message,
                };
                match Self::parse_websocket_message(message) {
                    None => continue,
                    Some(event) if goal.is_some() => filter.accept(event),
                    Some(event) => vec![event],
                }
            };
            let mut target_finished = false;
            for event in events {
                let is_target_finish = matches!(
                    &event,
                    AgentEvent::InvocationFinished { invocation_id, .. }
                        if filter.target == Some(*invocation_id)
                );
                if is_target_finish && let Some(goal) = &goal {
                    let _ = goal
                        .output_written
                        .subscribe()
                        .wait_for(|written| *written)
                        .await;
                }
                target_finished |= is_target_finish;
                if let Some(consumer) = &consumer {
                    consumer.consume(event.into()).await;
                } else {
                    Self::emit(&output, &agent_name, event).await;
                }
            }
            if target_finished && let Some(goal) = &goal {
                goal.reached.store(true, Ordering::Release);
                break Ok(());
            }
        };

        match result {
            Ok(()) | Err(tungstenite::error::Error::ConnectionClosed) => {
                // successful exit
                if let Some(consumer) = &consumer {
                    consumer
                        .consume(AgentStreamItem::StreamClosed {
                            timestamp: Timestamp::now_utc(),
                        })
                        .await;
                } else {
                    output.emit_stream_closed(Timestamp::now_utc()).await;
                }
            }
            Err(error) => {
                if let Some(consumer) = &consumer {
                    consumer
                        .consume(AgentStreamItem::StreamError {
                            timestamp: Timestamp::now_utc(),
                            error: error.to_string(),
                        })
                        .await;
                } else {
                    output.emit_stream_error(Timestamp::now_utc(), error).await;
                }
            }
        }
        if let Some(consumer) = &consumer {
            consumer.flush().await;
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
    use tokio_util::task::AbortOnDropHandle;
    use uuid::Uuid;

    async fn connection(url: Url) -> anyhow::Result<AgentConnection> {
        AgentConnection::new(
            url,
            TokenSecret::new(),
            &EnvironmentId(Uuid::new_v4()),
            &AgentId::from_parts(7, 1),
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
            true,
        )
        .await
    }

    /// An unrelated invocation finishes before the target, and nested calls of the target
    /// never finish.
    fn events(target: InvocationId) -> Vec<AgentEvent> {
        let child = InvocationId(Uuid::new_v4());
        let unrelated = InvocationId(Uuid::new_v4());
        let timestamp = Timestamp::now_utc();
        vec![
            AgentEvent::InvocationStart {
                timestamp,
                function: "unrelated".into(),
                invocation_id: unrelated,
            },
            AgentEvent::StdOut {
                timestamp,
                bytes: b"unrelated output\n".to_vec(),
                invocation_id: Some(unrelated),
            },
            AgentEvent::InvocationFinished {
                timestamp,
                function: "unrelated".into(),
                invocation_id: unrelated,
            },
            AgentEvent::InvocationStart {
                timestamp,
                function: "hello".into(),
                invocation_id: target,
            },
            AgentEvent::InvocationStart {
                timestamp,
                function: "child".into(),
                invocation_id: child,
            },
            AgentEvent::StdOut {
                timestamp,
                bytes: b"nested stdout\n".to_vec(),
                invocation_id: Some(child),
            },
            AgentEvent::Log {
                timestamp,
                level: LogLevel::Info,
                context: "hello".into(),
                message: "summary after nested calls".into(),
                invocation_id: Some(target),
            },
            // Terminal events can use a different function name from the start.
            AgentEvent::InvocationFinished {
                timestamp,
                function: "interrupted during retry".into(),
                invocation_id: target,
            },
        ]
    }

    async fn send_events(listener: TcpListener, events: Vec<AgentEvent>, close: bool) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut websocket = accept_async(socket).await.unwrap();
        for event in events {
            websocket
                .send(Message::Text(serde_json::to_string(&event).unwrap().into()))
                .await
                .unwrap();
        }
        if close {
            websocket.close(None).await.unwrap();
        } else {
            loop {
                match websocket.next().await {
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                    other => panic!("expected the client close handshake, got {other:?}"),
                }
            }
            websocket.flush().await.unwrap();
        }
    }

    #[test]
    fn target_filter_shows_only_the_target_after_replayed_history() {
        let target = InvocationId(Uuid::new_v4());
        let earlier = InvocationId(Uuid::new_v4());
        let timestamp = Timestamp::now_utc();
        let stdout = |text: &str, invocation_id| AgentEvent::StdOut {
            timestamp,
            bytes: text.as_bytes().to_vec(),
            invocation_id,
        };
        let mut filter = TargetFilter::default();

        let lagged = AgentEvent::ClientLagged {
            number_of_missed_messages: 3,
        };
        assert_eq!(filter.accept(lagged.clone()), vec![lagged]);

        // Replayed history and early target output are held until the target is known.
        for event in [
            stdout("initialization", None),
            stdout("earlier", Some(earlier)),
            AgentEvent::InvocationFinished {
                timestamp,
                function: "run".into(),
                invocation_id: earlier,
            },
            stdout("target 1", Some(target)),
        ] {
            assert_eq!(filter.accept(event), vec![]);
        }
        assert_eq!(
            filter.set_target(target),
            vec![stdout("target 1", Some(target))]
        );

        assert_eq!(filter.accept(stdout("later", Some(earlier))), vec![]);
        assert_eq!(filter.accept(stdout("no invocation", None)), vec![]);
        assert_eq!(
            filter.accept(stdout("target 2", Some(target))),
            vec![stdout("target 2", Some(target))]
        );
    }

    #[test]
    fn target_filter_drops_the_oldest_held_events_past_its_bound() {
        let target = InvocationId(Uuid::new_v4());
        let earlier = InvocationId(Uuid::new_v4());
        let timestamp = Timestamp::now_utc();
        let mebibyte = |byte: u8, invocation_id| AgentEvent::StdOut {
            timestamp,
            bytes: vec![byte; 1024 * 1024],
            invocation_id: Some(invocation_id),
        };
        let mut filter = TargetFilter::default();

        // The target's first output is the oldest held event, so the bound drops it before the
        // newer output of the earlier invocation.
        for event in [
            mebibyte(1, target),
            mebibyte(2, earlier),
            mebibyte(3, earlier),
            mebibyte(4, earlier),
            mebibyte(5, earlier),
            mebibyte(6, target),
        ] {
            assert_eq!(filter.accept(event), vec![]);
            assert!(filter.held_bytes <= HELD_EVENT_BYTES);
        }
        assert_eq!(
            filter.set_target(target),
            vec![
                AgentEvent::ClientLagged {
                    number_of_missed_messages: 1,
                },
                mebibyte(6, target),
            ]
        );
        assert_eq!(filter.held_bytes, 0);
    }

    #[test]
    async fn stream_returns_fatal_errors_with_complete_or_fragmented_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for fragmented in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let connection = connection(url).await.unwrap();
            let body = serde_json::to_vec(&golem_client::model::ErrorBodyWithOptionalWorkerError {
                error: "Previous Invocation Failed".into(),
                code: "INTERNAL_PREVIOUS_INVOCATION_FAILED".into(),
                worker_error: Some(golem_client::model::WorkerErrorDetails {
                    cause: "intentional invocation failure".into(),
                    stderr: "failure details".repeat(if fragmented { 1024 } else { 1 }),
                }),
            })
            .unwrap();
            let server = AbortOnDropHandle::new(tokio::spawn(async move {
                let mut responses = tokio::task::JoinSet::new();
                for attempt in 0..100 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let (status, body) =
                        if (fragmented && attempt < 2) || (!fragmented && attempt > 0) {
                            ("503 Service Unavailable", b"server starting".to_vec())
                        } else {
                            ("500 Internal Server Error", body.clone())
                        };
                    responses.spawn(async move {
                        let mut request = Vec::new();
                        loop {
                            let byte = socket.read_u8().await.unwrap();
                            request.push(byte);
                            if request.ends_with(b"\r\n\r\n") {
                                break;
                            }
                        }
                        let headers = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        if fragmented {
                            socket.write_all(headers.as_bytes()).await.unwrap();
                            time::sleep(Duration::from_millis(50)).await;
                            // The websocket client can close as soon as it sees the headers.
                            let _ = socket.write_all(&body).await;
                        } else {
                            socket
                                .write_all(&[headers.as_bytes(), &body].concat())
                                .await
                                .unwrap();
                        }
                    });
                }
            }));

            let error = time::timeout(Duration::from_secs(5), connection.run_forever())
                .await
                .expect("a fatal HTTP response must not reconnect forever")
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<crate::error::service::ServiceError>()
                    .unwrap()
                    .is_previous_invocation_failed()
            );
            assert!(error.to_string().contains("intentional invocation failure"));
            drop(server);
        }
    }

    #[test]
    async fn peer_initiated_close_is_acknowledged() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let connection = connection(url).await.unwrap();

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
    async fn trigger_stream_timeout_sends_a_close_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let mut connection = connection(url).await.unwrap();
        connection.goal = None;
        let stop = connection.stop.clone();
        let run = tokio::spawn(connection.run_forever());
        time::timeout(Duration::from_secs(6), async {
            let ((), ()) = tokio::join!(
                LiveOutput::finish_listener(run, &stop),
                send_events(listener, Vec::new(), false),
            );
        })
        .await
        .expect("the trigger timeout must close the socket and finish the listener");
        assert!(stop.is_cancelled());
    }

    #[test]
    async fn invocation_stream_waits_for_target_finish_after_nested_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let target = InvocationId(Uuid::new_v4());
        let connection = connection(url).await.unwrap();
        let goal = connection.invocation_goal().unwrap();
        goal.set_target(target);
        goal.set_output_written();

        time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(
                connection.run_forever(),
                send_events(listener, events(target), true)
            );
            result.unwrap();
        })
        .await
        .expect("the stream must exit after the target finish, even with unfinished nested calls");
    }

    #[test]
    async fn invocation_stream_ends_after_the_target_finish_and_the_callers_output() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let target = InvocationId(Uuid::new_v4());
        let connection = connection(url).await.unwrap();
        let goal = connection.invocation_goal().unwrap();
        // The socket stays open, so only the goal can end the connection.
        let server = tokio::spawn(send_events(listener, events(target), false));
        let run = tokio::spawn(connection.run_forever());

        time::sleep(Duration::from_millis(200)).await;
        assert!(
            !run.is_finished(),
            "an unrelated finish must not end the stream"
        );
        goal.set_target(target);
        time::sleep(Duration::from_millis(200)).await;
        assert!(
            !run.is_finished(),
            "the target finish must wait for the caller's own output"
        );
        goal.set_output_written();

        time::timeout(Duration::from_secs(5), run)
            .await
            .expect("setting an already finished target must end the stream")
            .unwrap()
            .unwrap();
        time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the client must send a close frame")
            .unwrap();
    }
}
