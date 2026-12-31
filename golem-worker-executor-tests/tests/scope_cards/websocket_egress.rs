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

//! Secret stand-ins in WebSocket handshakes: a new connect sends the current revision, a repaired
//! connect the recorded one, and an automatic reconnect the current one, each decided again.
//! The peer counts its TCP connections and records each handshake and message it receives, so a
//! refusal is checked at the peer as well as in the guest's error.

use super::secret_egress::{
    EgressFixture, MarkedValue, Received, basic_authorization, marked_value, network_grant,
    substitution_marker,
};
use super::*;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use futures::{SinkExt, StreamExt};
use golem_common::model::agent_secret::SecretDestination;
use golem_common::model::oplog::payload::egress_auth::EgressAuthKind;
use golem_common::model::oplog::payload::types::SecretSubstitutionLocation;
use golem_test_framework::local_http::read_request_headers;
use std::sync::Mutex;
use test_r::{test, timeout};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::task::AbortOnDropHandle;

/// The durable function of a WebSocket connect.
const WEBSOCKET_CONNECT: &str = "golem:websocket/client::connect";

/// How long an interrupted connect may take after a restart, including the replay before it.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Why a WebSocket call of `SecretHandleAgent` failed.
#[derive(Clone, Debug, PartialEq, FromSchema)]
enum WebsocketFailure {
    /// Golem refused the connection's stand-ins; `kind` is the egress-auth kind.
    EgressAuth {
        kind: String,
    },
    ConnectionFailure {
        reason: String,
    },
    SessionLost,
    /// The `other` case of the WebSocket error.
    Other {
        reason: String,
    },
    /// Any other error, as its debug text.
    Unexpected {
        error: String,
    },
}

fn refused<T>(kind: EgressAuthKind) -> Result<T, WebsocketFailure> {
    Err(WebsocketFailure::EgressAuth {
        kind: kind.literal().to_string(),
    })
}

fn permission_denied<T>() -> Result<T, WebsocketFailure> {
    Err(WebsocketFailure::Other {
        reason: "permission denied".to_string(),
    })
}

/// How a [`HandshakePeer`] answers handshakes.
#[derive(Clone, Copy)]
enum Answer {
    /// Accepts every handshake and echoes messages.
    Accept,
    /// Never answers the first handshake; accepts later ones and echoes messages.
    WithholdFirst,
    /// Rejects every handshake with a `401`.
    Unauthorized,
}

#[derive(Default)]
struct PeerRecord {
    connections: AtomicUsize,
    handshakes: Mutex<Vec<Received>>,
    messages: Mutex<Vec<String>>,
}

/// An in-process WebSocket server that records what it receives.
struct HandshakePeer {
    authority: String,
    record: Arc<PeerRecord>,
    handshake_count: watch::Receiver<usize>,
    _task: AbortOnDropHandle<()>,
}

impl HandshakePeer {
    async fn start(answer: Answer) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let authority = listener.local_addr()?.to_string();
        let record = Arc::new(PeerRecord::default());
        let (count, handshake_count) = watch::channel(0);
        let task = tokio::spawn({
            let record = record.clone();
            async move {
                // Dropping the peer aborts its handlers with it.
                let mut handlers = JoinSet::new();
                while let Ok((stream, _)) = listener.accept().await {
                    record.connections.fetch_add(1, Ordering::SeqCst);
                    handlers.spawn(Self::serve(stream, answer, record.clone(), count.clone()));
                }
            }
        });
        Ok(Self {
            authority,
            record,
            handshake_count,
            _task: AbortOnDropHandle::new(task),
        })
    }

    async fn serve(
        mut stream: TcpStream,
        answer: Answer,
        record: Arc<PeerRecord>,
        count: watch::Sender<usize>,
    ) -> anyhow::Result<()> {
        let head = String::from_utf8(read_request_headers(&mut stream).await?)?;
        if head.is_empty() {
            return Ok(());
        }
        let handshake = parse_handshake(&head)?;
        let key = handshake
            .header("sec-websocket-key")
            .expect("a handshake has a key")
            .to_string();
        let index = {
            let mut handshakes = record.handshakes.lock().unwrap();
            handshakes.push(handshake);
            handshakes.len() - 1
        };
        count.send_replace(index + 1);
        match answer {
            Answer::Unauthorized => {
                stream
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                    .await?;
                return Ok(());
            }
            Answer::WithholdFirst if index == 0 => {
                // Keeps the TCP connection open without an answer.
                return std::future::pending().await;
            }
            Answer::WithholdFirst | Answer::Accept => {}
        }
        let accept = derive_accept_key(key.as_bytes());
        stream
            .write_all(
                format!(
                    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                     Upgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let mut socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Text(text) = &message {
                record.messages.lock().unwrap().push(text.to_string());
                socket.send(message).await?;
            }
        }
        Ok(())
    }

    fn url(&self, path_with_query: &str) -> String {
        format!("ws://{}{path_with_query}", self.authority)
    }

    fn destination(&self) -> SecretDestination {
        self.url("")
            .parse()
            .expect("a loopback origin is a valid secret destination")
    }

    /// The TCP connections accepted so far, with or without a handshake.
    fn connections(&self) -> usize {
        self.record.connections.load(Ordering::SeqCst)
    }

    fn handshakes(&self) -> Vec<Received> {
        self.record.handshakes.lock().unwrap().clone()
    }

    /// The `authorization` header of each handshake, in order.
    fn credentials(&self) -> Vec<String> {
        self.handshakes()
            .iter()
            .map(|handshake| handshake.header("authorization").unwrap().to_string())
            .collect()
    }

    fn messages(&self) -> Vec<String> {
        self.record.messages.lock().unwrap().clone()
    }

    async fn wait_for_handshake(&self) -> anyhow::Result<()> {
        within(
            CALL_TIMEOUT,
            "the peer to receive the handshake",
            self.handshake_count.clone().wait_for(|count| *count >= 1),
        )
        .await??;
        Ok(())
    }
}

fn parse_handshake(head: &str) -> anyhow::Result<Received> {
    let mut lines = head.trim_end().split("\r\n");
    let path_with_query = lines
        .next()
        .and_then(|request_line| request_line.split(' ').nth(1))
        .expect("a request line has a target")
        .to_string();
    let mut headers = HeaderMap::new();
    for line in lines {
        let (name, value) = line.split_once(": ").expect("a header line");
        headers.append(name.parse::<HeaderName>()?, value.parse::<HeaderValue>()?);
    }
    Ok(Received {
        path_with_query,
        headers,
        body: String::new(),
    })
}

/// What an agent does with its connection after a restart.
#[derive(Clone, Copy)]
enum AfterRestart {
    Reconnect,
    ReportLoss,
}

type Headers = Vec<(String, String)>;

fn authorization(value: &str) -> Headers {
    vec![("authorization".to_string(), value.to_string())]
}

impl EgressFixture {
    /// A fixture whose secret has `value` and whose only destination and network grant is `peer`.
    async fn start_for(
        peer: &HandshakePeer,
        value: &str,
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        Self::start(
            deps,
            last_unique_id,
            wasm,
            value,
            vec![peer.destination()],
            vec![network_grant(&peer.authority)],
        )
        .await
    }

    async fn connect(
        &self,
        url: String,
        headers: Headers,
        after_restart: AfterRestart,
    ) -> anyhow::Result<Result<(), WebsocketFailure>> {
        let reconnect = matches!(after_restart, AfterRestart::Reconnect);
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "connect_websocket",
                data_value!(url, headers, reconnect),
            )
            .await
    }

    /// Invokes `connect_websocket` with `key` without waiting for its result.
    async fn begin_connect(
        &self,
        key: &IdempotencyKey,
        arguments: TypedSchemaValue,
    ) -> anyhow::Result<()> {
        self.executor
            .invoke_agent_with_key(
                &self.component,
                &self.agent,
                key,
                "connect_websocket",
                arguments,
            )
            .await?;
        Ok(())
    }

    /// Awaits the `connect_websocket` invocation that began with `key`, and checks that it left
    /// one connect `Start` in a settled history.
    async fn finish_connect(
        &self,
        key: &IdempotencyKey,
        arguments: TypedSchemaValue,
    ) -> anyhow::Result<Result<(), WebsocketFailure>> {
        let result = within(
            RECOVERY_TIMEOUT,
            "the pending connect invocation",
            self.executor.invoke_and_await_typed_with_key(
                &self.component,
                &self.agent,
                key,
                "connect_websocket",
                arguments,
            ),
        )
        .await??;
        self.assert_settled_history().await?;
        assert_eq!(
            self.connect_starts().await?.len(),
            1,
            "the connect completes its original Start"
        );
        Ok(result)
    }

    async fn send_message(&self, message: &str) -> anyhow::Result<Result<(), WebsocketFailure>> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "send_websocket",
                data_value!(message),
            )
            .await
    }

    /// Sends `message` and receives the peer's echo.
    async fn echo(&self, message: &str) -> anyhow::Result<Result<String, WebsocketFailure>> {
        if let Err(error) = self.send_message(message).await? {
            return Ok(Err(error));
        }
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "receive_websocket",
                data_value!(),
            )
            .await
    }

    /// The public entries of the agent's WebSocket connect `Start`s, as JSON.
    async fn connect_starts(&self) -> anyhow::Result<Vec<String>> {
        let history = self
            .executor
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await?;
        history
            .starts_of(WEBSOCKET_CONNECT)
            .into_iter()
            .map(|entry| Ok(serde_json::to_string(entry)?))
            .collect()
    }
}

/// W1, W2 and W9: a header, the path and the query carry the value to the peer, a message keeps
/// the stand-in, and the `Start` records each substitution without the value.
#[test]
#[timeout("3m")]
async fn a_handshake_carries_the_value_and_a_message_keeps_the_stand_in(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start_for(&peer, &value, deps, last_unique_id, wasm).await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let connected = fixture
        .connect(
            peer.url(&format!("/feeds/{stand_in}?token={stand_in}&page=2")),
            authorization(&format!("Bearer {stand_in}")),
            AfterRestart::ReportLoss,
        )
        .await?;
    let echoed = fixture.echo(&stand_in).await?;

    assert_eq!(connected, Ok(()));
    let handshakes = peer.handshakes();
    assert_eq!(handshakes.len(), 1);
    assert_eq!(
        handshakes[0].header("authorization"),
        Some(format!("Bearer {value}").as_str())
    );
    assert_eq!(handshakes[0].decoded_path(), format!("/feeds/{value}"));
    assert_eq!(
        handshakes[0].query(),
        vec![
            ("token".to_string(), value.clone()),
            ("page".to_string(), "2".to_string())
        ],
        "the query value decodes to exactly the secret and adds no parameter"
    );
    assert_eq!(
        peer.messages(),
        vec![stand_in.clone()],
        "messages are never rewritten"
    );
    assert_eq!(echoed, Ok(stand_in.clone()));

    let starts = fixture.connect_starts().await?;
    assert_eq!(starts.len(), 1);
    assert_eq!(
        starts[0]
            .matches(&substitution_marker(AgentSecretRevision::INITIAL))
            .count(),
        3,
        "authorization, path and query each record a substitution: {}",
        starts[0]
    );
    assert!(starts[0].contains(&stand_in));
    fixture.assert_marker_absent(&id).await
}

#[test]
#[timeout("4m")]
async fn basic_credentials_reconnect_with_the_current_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let first = marked_value();
    let second = marked_value();
    let first_header = basic_authorization("literal-user", &format!("{}:suffix", first.value));
    let second_header = basic_authorization("literal-user", &format!("{}:suffix", second.value));
    let mut fixture =
        EgressFixture::start_for(&peer, &first.value, deps, last_unique_id, wasm).await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let original_header = basic_authorization("literal-user", &format!("{stand_in}:suffix"));
    let headers = authorization(&original_header);
    let url = peer.url("/basic?literal=1");

    let connected = fixture
        .connect(url.clone(), headers.clone(), AfterRestart::Reconnect)
        .await?;

    assert_eq!(connected, Ok(()));
    assert_eq!(peer.credentials(), vec![first_header.clone()]);
    let first_starts = fixture.connect_starts().await?;
    assert_eq!(first_starts.len(), 1);
    let mut recorded = Vec::new();
    for entry in fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await
    {
        if let OplogEntry::Start {
            function_name,
            request: Some(request),
            ..
        } = entry
            && function_name.to_string() == WEBSOCKET_CONNECT
        {
            let HostRequest::WebsocketConnect(connect) = fixture
                .executor
                .stored_payload(&fixture.worker.agent_id, request)
                .await?
            else {
                panic!("a connect must retain its typed request");
            };
            recorded.push(connect);
        }
    }
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].url, url);
    assert_eq!(recorded[0].headers.as_ref(), Some(&headers));
    assert_eq!(recorded[0].substitutions.len(), 1);
    let substitution = &recorded[0].substitutions[0];
    assert_eq!(
        substitution.location,
        SecretSubstitutionLocation::BasicHeader
    );
    assert_eq!(substitution.revision, AgentSecretRevision::INITIAL);
    assert_eq!(substitution.secret_id, fixture.secret.id.0);
    assert_eq!(substitution.environment_id, fixture.secret.environment_id);
    assert_eq!(substitution.owner, SecretOwner::Environment);
    assert_eq!(substitution.path, vec!["secretPath"]);

    fixture.rotate(&second.value)?;
    let fixture = fixture.restart().await?;
    let echoed = fixture.echo("after the Basic reconnect").await?;

    assert_eq!(echoed, Ok("after the Basic reconnect".to_string()));
    assert_eq!(peer.connections(), 2);
    assert_eq!(
        peer.credentials(),
        vec![first_header.clone(), second_header.clone()]
    );
    for handshake in peer.handshakes() {
        assert_eq!(handshake.header("host"), Some(peer.authority.as_str()));
        assert_eq!(handshake.path_with_query, "/basic?literal=1");
    }
    assert_eq!(
        fixture.connect_starts().await?,
        first_starts,
        "the reconnect must not change the original connect's recorded revision"
    );
    fixture.assert_settled_history().await?;
    for needle in [&first.id, &second.id, &first_header, &second_header] {
        fixture
            .assert_marker_absent(needle.strip_prefix("Basic ").unwrap_or(needle))
            .await?;
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn basic_credentials_outside_the_destinations_open_no_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec!["ws://allowed.example.com".parse()?],
        vec![network_grant(&peer.authority)],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let connected = fixture
        .connect(
            peer.url("/basic"),
            authorization(&basic_authorization("literal-user", &stand_in)),
            AfterRestart::Reconnect,
        )
        .await?;

    assert_eq!(connected, refused(EgressAuthKind::Destination));
    assert_eq!(peer.connections(), 0);
    assert!(peer.handshakes().is_empty());
    fixture.assert_settled_history().await?;
    fixture.assert_marker_absent(&id).await
}

/// W3 (destination): a peer outside the secret's destinations is refused before connecting.
#[test]
#[timeout("3m")]
async fn a_connect_outside_the_destinations_opens_no_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let allowed = HandshakePeer::start(Answer::Accept).await?;
    let other = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![allowed.destination()],
        vec![
            network_grant(&allowed.authority),
            network_grant(&other.authority),
        ],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let connected = fixture
        .connect(
            other.url("/"),
            authorization(&stand_in),
            AfterRestart::Reconnect,
        )
        .await?;

    assert_eq!(connected, refused(EgressAuthKind::Destination));
    assert_eq!(other.connections(), 0);
    fixture.assert_marker_absent(&id).await
}

/// W3 (network): without a network grant, a connect with a stand-in is an egress-auth `network`
/// refusal, and a connect without one keeps the plain denial.
#[test]
#[timeout("3m")]
async fn a_connect_without_a_network_grant_opens_no_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &marked_value().value,
        vec![peer.destination()],
        Vec::new(),
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let with_stand_in = fixture
        .connect(
            peer.url("/"),
            authorization(&stand_in),
            AfterRestart::Reconnect,
        )
        .await?;
    let plain = fixture
        .connect(
            peer.url("/"),
            authorization("plain"),
            AfterRestart::Reconnect,
        )
        .await?;

    assert_eq!(with_stand_in, refused(EgressAuthKind::Network));
    assert_eq!(plain, permission_denied());
    assert_eq!(peer.connections(), 0);
    Ok(())
}

/// W3 (`Host`): a guest `Host` that names another server is refused next to a stand-in, because a
/// shared front end routes by it. Without a stand-in it is sent as before.
#[test]
#[timeout("3m")]
async fn a_foreign_host_header_is_refused_only_with_a_stand_in(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start_for(&peer, &value, deps, last_unique_id, wasm).await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let with_host = |credential: &str, host: &str| {
        let mut headers = authorization(credential);
        headers.push(("Host".to_string(), host.to_string()));
        headers
    };

    let foreign = fixture
        .connect(
            peer.url("/"),
            with_host(&stand_in, "tenant.example.com"),
            AfterRestart::Reconnect,
        )
        .await?;
    assert_eq!(foreign, refused(EgressAuthKind::Destination));
    assert_eq!(peer.connections(), 0);

    let foreign_without_stand_in = fixture
        .connect(
            peer.url("/"),
            with_host("plain", "tenant.example.com"),
            AfterRestart::Reconnect,
        )
        .await?;
    let same = fixture
        .connect(
            peer.url("/"),
            with_host(&stand_in, &peer.authority),
            AfterRestart::Reconnect,
        )
        .await?;
    assert_eq!(foreign_without_stand_in, Ok(()));
    assert_eq!(same, Ok(()));
    let hosts = peer
        .handshakes()
        .iter()
        .map(|handshake| handshake.header("host").unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        hosts,
        vec!["tenant.example.com".to_string(), peer.authority.clone()]
    );
    assert_eq!(peer.credentials(), vec!["plain".to_string(), value]);
    fixture.assert_marker_absent(&id).await
}

/// W3 (value): a value that would split its header fails the connect before connecting, and the
/// error names the header.
#[test]
#[timeout("3m")]
async fn a_value_that_splits_its_header_opens_no_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start_for(
        &peer,
        &format!("{value}\r\nx-injected: 1"),
        deps,
        last_unique_id,
        wasm,
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let connected = fixture
        .connect(
            peer.url("/"),
            authorization(&stand_in),
            AfterRestart::Reconnect,
        )
        .await?;

    assert_eq!(connected, invalid_authorization());
    assert_eq!(peer.connections(), 0);
    fixture.assert_marker_absent(&id).await
}

fn invalid_authorization<T>() -> Result<T, WebsocketFailure> {
    Err(WebsocketFailure::ConnectionFailure {
        reason: "secret value is not valid in header authorization".to_string(),
    })
}

/// W9 (errors): the error of a handshake that the peer or the transport fails never holds the
/// value, whether the peer rejects it, nothing listens, or the value is not visible ASCII.
#[test]
#[timeout("3m")]
async fn a_failed_handshake_does_not_echo_the_value(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let rejecting = HandshakePeer::start(Answer::Unauthorized).await?;
    let accepting = HandshakePeer::start(Answer::Accept).await?;
    let closed = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let MarkedValue { value, id } = marked_value();
    let mut fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![
            rejecting.destination(),
            accepting.destination(),
            format!("ws://{closed}").parse()?,
        ],
        vec![
            network_grant(&rejecting.authority),
            network_grant(&accepting.authority),
            network_grant(&closed),
        ],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let path = format!("/?token={stand_in}");
    let connect = async |fixture: &EgressFixture, url: String| {
        fixture
            .connect(url, authorization(&stand_in), AfterRestart::Reconnect)
            .await
    };

    let rejected = connect(&fixture, rejecting.url(&path)).await?;
    let unreachable = connect(&fixture, format!("ws://{closed}{path}")).await?;
    fixture.rotate(&format!("{value}-pässword"))?;
    let not_ascii = connect(&fixture, accepting.url("/")).await?;

    assert_eq!(rejecting.credentials(), vec![value]);
    for failed in [rejected, unreachable, not_ascii] {
        let Err(WebsocketFailure::ConnectionFailure { reason }) = failed else {
            panic!("the handshake must fail: {failed:?}");
        };
        assert!(
            !reason.contains(&id),
            "the error must not hold the value: {reason}"
        );
    }
    assert!(accepting.handshakes().is_empty());
    fixture.assert_marker_absent(&id).await
}

/// W4: a rotation does not touch an open connection.
#[test]
#[timeout("3m")]
async fn an_open_connection_survives_a_rotation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let first = marked_value().value;
    let mut fixture = EgressFixture::start_for(&peer, &first, deps, last_unique_id, wasm).await?;
    connect_with_the_secret(&fixture, &peer, AfterRestart::Reconnect).await?;

    fixture.rotate(&marked_value().value)?;
    let echoed = fixture.echo("after the rotation").await?;

    assert_eq!(echoed, Ok("after the rotation".to_string()));
    assert_eq!(peer.credentials(), vec![first]);
    Ok(())
}

/// Connects to `peer` with the secret as the whole `authorization` header.
async fn connect_with_the_secret(
    fixture: &EgressFixture,
    peer: &HandshakePeer,
    after_restart: AfterRestart,
) -> anyhow::Result<()> {
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let connected = fixture
        .connect(peer.url("/"), authorization(&stand_in), after_restart)
        .await?;
    assert_eq!(connected, Ok(()));
    assert_eq!(peer.handshakes().len(), 1);
    Ok(())
}

/// W5 and W8: after a restart, an automatic reconnect sends the current revision, which the
/// environment state serves without a registry call.
#[test]
#[timeout("4m")]
async fn an_automatic_reconnect_sends_the_rotated_value(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let first = marked_value();
    let second = marked_value();
    let mut fixture =
        EgressFixture::start_for(&peer, &first.value, deps, last_unique_id, wasm).await?;
    connect_with_the_secret(&fixture, &peer, AfterRestart::Reconnect).await?;

    fixture.rotate(&second.value)?;
    let fixture = fixture.restart().await?;
    let lookups_before = fixture.environments.agent_secret_revision_calls();
    let echoed = fixture.echo("after the restart").await?;

    assert_eq!(echoed, Ok("after the restart".to_string()));
    assert_eq!(peer.credentials(), vec![first.value, second.value]);
    assert_eq!(
        fixture.environments.agent_secret_revision_calls(),
        lookups_before,
        "neither the replayed connect nor the reconnect may call the registry"
    );
    fixture.assert_marker_absent(&first.id).await?;
    fixture.assert_marker_absent(&second.id).await?;
    fixture.assert_settled_history().await
}

/// W8: with the default policy, a restart loses the session and reads no secret, so a deleted
/// secret does not matter.
#[test]
#[timeout("4m")]
async fn a_lost_session_reads_no_secret(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let fixture =
        EgressFixture::start_for(&peer, &marked_value().value, deps, last_unique_id, wasm).await?;
    connect_with_the_secret(&fixture, &peer, AfterRestart::ReportLoss).await?;

    fixture
        .environments
        .remove_agent_secret(fixture.secret.environment_id, &fixture.secret.path);
    let fixture = fixture.restart().await?;
    let lookups_before = fixture.environments.agent_secret_revision_calls();
    let sent = fixture.send_message("lost").await?;

    assert_eq!(sent, Err(WebsocketFailure::SessionLost));
    assert_eq!(peer.connections(), 1);
    assert_eq!(
        fixture.environments.agent_secret_revision_calls(),
        lookups_before
    );
    Ok(())
}

/// Connects, removes the peer from the secret's destinations and restarts, so that the next
/// call's reconnect is refused. Returns after that refusal.
async fn refuse_a_reconnect(
    peer: &HandshakePeer,
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    wasm: &PrecompiledComponent,
) -> anyhow::Result<EgressFixture> {
    let mut fixture =
        EgressFixture::start_for(peer, &marked_value().value, deps, last_unique_id, wasm).await?;
    connect_with_the_secret(&fixture, peer, AfterRestart::Reconnect).await?;
    fixture.set_destinations(vec!["ws://elsewhere.example.com".parse()?])?;
    let fixture = fixture.restart().await?;

    let sent = fixture.send_message("refused").await?;

    assert_eq!(sent, refused(EgressAuthKind::Destination));
    assert_eq!(
        peer.connections(),
        1,
        "the refused reconnect must not connect"
    );
    Ok(fixture)
}

/// Allows the peer again and checks that the next call reconnects once.
async fn reconnect_when_allowed_again(
    mut fixture: EgressFixture,
    peer: &HandshakePeer,
) -> anyhow::Result<()> {
    fixture.set_destinations(vec![peer.destination()])?;

    let echoed = fixture.echo("allowed again").await?;

    assert_eq!(echoed, Ok("allowed again".to_string()));
    assert_eq!(peer.connections(), 2, "exactly one new handshake");
    fixture.assert_settled_history().await
}

/// W6 (live): a refused reconnect is decided again by the next call.
#[test]
#[timeout("4m")]
async fn a_refused_reconnect_is_decided_again_by_the_next_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let fixture = refuse_a_reconnect(&peer, deps, last_unique_id, wasm).await?;

    reconnect_when_allowed_again(fixture, &peer).await
}

/// W6 (replayed): replay of a refused reconnect leaves the connection in the same state as the
/// live refusal, so the next call decides it again.
#[test]
#[timeout("4m")]
async fn a_replayed_refused_reconnect_is_decided_again_by_the_next_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let fixture = refuse_a_reconnect(&peer, deps, last_unique_id, wasm).await?;

    reconnect_when_allowed_again(fixture.restart().await?, &peer).await
}

/// W6 (`hold`): a reconnect needs the current `hold`. The network grant sits on its own card, so
/// revoking the root card revokes only `hold`.
#[test]
#[timeout("4m")]
async fn a_reconnect_after_hold_is_revoked_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &marked_value().value,
        vec![peer.destination()],
        Vec::new(),
    )
    .await?;
    fixture.install_network_card(&peer.authority).await?;
    connect_with_the_secret(&fixture, &peer, AfterRestart::Reconnect).await?;

    fixture.authority.revoke();
    let fixture = fixture.restart().await?;
    let sent = fixture.send_message("refused").await?;

    assert_eq!(sent, refused(EgressAuthKind::Hold));
    assert_eq!(peer.connections(), 1);
    Ok(())
}

/// W6 (value): a reconnect whose value cannot go into its header is terminal, live and replayed,
/// even when the secret has a valid value again.
#[test]
#[timeout("4m")]
async fn a_reconnect_with_an_invalid_value_is_terminal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let mut fixture =
        EgressFixture::start_for(&peer, &marked_value().value, deps, last_unique_id, wasm).await?;
    connect_with_the_secret(&fixture, &peer, AfterRestart::Reconnect).await?;
    fixture.rotate(&format!("{value}\r\nx-injected: 1"))?;
    let mut fixture = fixture.restart().await?;

    let failed = fixture.send_message("invalid").await?;
    fixture.rotate(&marked_value().value)?;
    let failed_live = fixture.send_message("live").await?;
    let fixture = fixture.restart().await?;
    let failed_after_replay = fixture.send_message("replayed").await?;

    assert_eq!(failed, invalid_authorization());
    assert_eq!(failed_live, invalid_authorization());
    assert_eq!(failed_after_replay, invalid_authorization());
    assert_eq!(peer.connections(), 1);
    fixture.assert_marker_absent(&id).await
}

/// 5.3 Rule 24: a reconnect without a stand-in needs the current network grant too.
#[test]
#[timeout("4m")]
async fn a_plain_reconnect_after_the_network_grant_is_revoked_is_denied(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &marked_value().value,
        vec![peer.destination()],
        Vec::new(),
    )
    .await?;
    let network_card = fixture.install_network_card(&peer.authority).await?;
    let connected = fixture
        .connect(
            peer.url("/"),
            authorization("plain"),
            AfterRestart::Reconnect,
        )
        .await?;
    assert_eq!(connected, Ok(()));

    fixture.authority.revoke_subtree(network_card);
    let fixture = fixture.restart().await?;
    let sent = fixture.send_message("denied").await?;

    assert_eq!(sent, permission_denied());
    assert_eq!(peer.connections(), 1);
    Ok(())
}

/// A connect that has not finished, ready for a change to the secret or the authority.
struct PendingConnect {
    fixture: EgressFixture,
    peer: HandshakePeer,
    network_card: CardId,
    key: IdempotencyKey,
    arguments: TypedSchemaValue,
    value: String,
}

impl PendingConnect {
    /// Prepares a connect to a peer that answers with `answer`, on an executor whose pool has one
    /// slot. The network grant sits on its own card, so a test can revoke it alone.
    async fn prepare(
        answer: Answer,
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let peer = HandshakePeer::start(answer).await?;
        let value = marked_value().value;
        let fixture = EgressFixture::start_configured(
            deps,
            last_unique_id,
            wasm,
            &value,
            vec![peer.destination()],
            Vec::new(),
            |config| config.max_websocket_connections = 1,
        )
        .await?;
        let network_card = fixture.install_network_card(&peer.authority).await?;
        let stand_in = fixture.disguise(&fixture.agent).await?;
        let arguments = data_value!(peer.url("/"), authorization(&stand_in), true);
        Ok(Self {
            fixture,
            peer,
            network_card,
            key: IdempotencyKey::fresh(),
            arguments,
            value,
        })
    }

    /// Begins the connect and waits until its `Start` is committed.
    async fn begin(&self) -> anyhow::Result<()> {
        self.fixture
            .begin_connect(&self.key, self.arguments.clone())
            .await?;
        self.fixture
            .executor
            .wait_for_committed_oplog(
                &self.fixture.worker,
                CALL_TIMEOUT,
                "the incomplete connect",
                |oplog| oplog.starts_of(WEBSOCKET_CONNECT).len() == 1,
            )
            .await?;
        Ok(())
    }

    /// Starts a connect whose peer has its handshake and withholds the answer.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let pending = Self::prepare(Answer::WithholdFirst, deps, last_unique_id, wasm).await?;
        pending.begin().await?;
        pending.peer.wait_for_handshake().await?;
        Ok(pending)
    }

    async fn finish(self) -> anyhow::Result<FinishedConnect> {
        let result = self
            .fixture
            .finish_connect(&self.key, self.arguments)
            .await?;
        Ok(FinishedConnect {
            peer: self.peer,
            value: self.value,
            result,
        })
    }

    /// Restarts the executor and awaits the interrupted connect.
    async fn restart_and_finish(self) -> anyhow::Result<FinishedConnect> {
        let fixture = self.fixture.restart().await?;
        Self { fixture, ..self }.finish().await
    }
}

struct FinishedConnect {
    peer: HandshakePeer,
    value: String,
    result: Result<(), WebsocketFailure>,
}

/// A new connect that was allowed when it started and waits for the only slot of the pool.
struct QueuedConnect {
    pending: PendingConnect,
    slot: OwnedSemaphorePermit,
}

impl QueuedConnect {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let pending = PendingConnect::prepare(Answer::Accept, deps, last_unique_id, wasm).await?;
        let slot = pending
            .fixture
            .executor
            .websocket_connection_pool()
            .expect("the executor has a WebSocket pool")
            .acquire()
            .await?;
        pending.begin().await?;
        let starts = pending.fixture.connect_starts().await?;
        assert!(
            starts[0].contains(&substitution_marker(AgentSecretRevision::INITIAL)),
            "the connect was allowed when it started: {}",
            starts[0]
        );
        Ok(Self { pending, slot })
    }

    /// Frees the slot and awaits the connect.
    async fn admit(self) -> anyhow::Result<FinishedConnect> {
        assert_eq!(self.pending.peer.connections(), 0);
        drop(self.slot);
        self.pending.finish().await
    }
}

/// 5.3 Rule 24: a new connect that loses its network grant while it waits for the pool sends
/// nothing.
#[test]
#[timeout("3m")]
async fn a_queued_connect_after_the_network_grant_is_revoked_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let queued = QueuedConnect::start(deps, last_unique_id, wasm).await?;

    let PendingConnect {
        fixture,
        network_card,
        ..
    } = &queued.pending;
    fixture.authority.revoke_subtree(*network_card);
    fixture
        .executor
        .queue_card_revocation(&fixture.worker.agent_id, *network_card)
        .await?;
    let finished = queued.admit().await?;

    assert_eq!(finished.result, refused(EgressAuthKind::Network));
    assert_eq!(finished.peer.connections(), 0);
    Ok(())
}

/// A new connect whose secret rotates while it waits for the pool sends the revision that its
/// `Start` recorded.
#[test]
#[timeout("3m")]
async fn a_queued_connect_sends_the_recorded_value(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut queued = QueuedConnect::start(deps, last_unique_id, wasm).await?;

    queued.pending.fixture.rotate(&marked_value().value)?;
    let finished = queued.admit().await?;

    assert_eq!(finished.result, Ok(()));
    assert_eq!(finished.peer.credentials(), vec![finished.value]);
    Ok(())
}

/// A refused connect that a crash leaves without an `End` keeps the refusal that its `Start`
/// recorded, even when the secret allows the peer after the crash.
#[test]
#[timeout("4m")]
async fn a_refused_connect_keeps_its_error_after_a_crash_before_its_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let mut fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &marked_value().value,
        vec!["ws://elsewhere.example.com".parse()?],
        vec![network_grant(&peer.authority)],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let arguments = data_value!(peer.url("/"), authorization(&stand_in), true);
    let key = IdempotencyKey::fresh();
    let mut gate = fixture
        .executor
        .gate_next_call_end(&fixture.worker.agent_id, false)
        .await;
    fixture.begin_connect(&key, arguments.clone()).await?;
    within(
        GATE_TIMEOUT,
        "the End of the refused connect",
        gate.entered(),
    )
    .await?;
    assert_eq!(
        fixture.connect_starts().await?.len(),
        1,
        "the gated End belongs to the connect"
    );

    fixture.set_destinations(vec![peer.destination()])?;
    let fixture = EgressFixture {
        executor: fixture.executor.crash_at_gate(gate).await?,
        ..fixture
    };
    let connected = fixture.finish_connect(&key, arguments).await?;

    assert_eq!(connected, refused(EgressAuthKind::Destination));
    assert_eq!(peer.connections(), 0);
    Ok(())
}

/// W7 (rotated): a repaired connect sends the revision that its `Start` recorded.
#[test]
#[timeout("4m")]
async fn a_repaired_connect_sends_the_recorded_value(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut pending = PendingConnect::start(deps, last_unique_id, wasm).await?;

    pending.fixture.rotate(&marked_value().value)?;
    let repaired = pending.restart_and_finish().await?;

    assert_eq!(repaired.result, Ok(()));
    assert_eq!(
        repaired.peer.credentials(),
        vec![repaired.value.clone(), repaired.value]
    );
    Ok(())
}

/// W7 (deleted): a repaired connect of a deleted secret is refused.
#[test]
#[timeout("4m")]
async fn a_repaired_connect_of_a_deleted_secret_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let pending = PendingConnect::start(deps, last_unique_id, wasm).await?;

    let secret = &pending.fixture.secret;
    pending
        .fixture
        .environments
        .remove_agent_secret(secret.environment_id, &secret.path);
    let repaired = pending.restart_and_finish().await?;

    assert_eq!(repaired.result, refused(EgressAuthKind::DeletedRevision));
    assert_eq!(repaired.peer.connections(), 1);
    Ok(())
}

/// W7 (network): a repaired connect needs the current network grant.
#[test]
#[timeout("4m")]
async fn a_repaired_connect_after_the_network_grant_is_revoked_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let pending = PendingConnect::start(deps, last_unique_id, wasm).await?;

    pending
        .fixture
        .authority
        .revoke_subtree(pending.network_card);
    let repaired = pending.restart_and_finish().await?;

    assert_eq!(repaired.result, refused(EgressAuthKind::Network));
    assert_eq!(repaired.peer.connections(), 1);
    Ok(())
}

/// W10: a tool or middleware guest of the holder fails closed on a stand-in.
#[test]
#[timeout("3m")]
async fn tool_and_middleware_connects_with_a_stand_in_fail_closed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = HandshakePeer::start(Answer::Accept).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start_for(&peer, &value, deps, last_unique_id, wasm).await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let outputs = fixture
        .invoke_in_entities(
            "connect_websocket",
            data_value!(peer.url("/"), authorization(&stand_in), true)
                .value()
                .clone(),
        )
        .await?;

    assert_eq!(outputs.len(), 2);
    for (entity, output) in outputs {
        assert_eq!(
            Result::<(), WebsocketFailure>::from_value(&output)?,
            refused(EgressAuthKind::Hold),
            "{entity:?} connects with a stand-in"
        );
    }
    assert_eq!(peer.connections(), 0);
    fixture.assert_marker_absent(&id).await
}
