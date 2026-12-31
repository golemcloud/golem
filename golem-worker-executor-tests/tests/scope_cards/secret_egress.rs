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

//! Secret stand-ins in outgoing P3 HTTP requests: the value reaches only the secret's
//! destinations, in header values, the path and the query, and never in the body or a record.
//! Each server records what it received, so a refusal is checked at the server as well as in the
//! guest's error. Secret values carry a unique marker, so a search over records is unambiguous.

use super::*;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::{StreamExt, stream};
use golem_common::model::agent_secret::SecretDestination;
use golem_common::model::card::parse_permission;
use golem_common::model::oplog::payload::egress_auth::EgressAuthKind;
use golem_common::model::{NamedRetryPolicy, Predicate, RetryPolicy};
use golem_common::serialization::serialize;
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::services::golem_config::GolemConfig;
use golem_worker_executor_test_utils::agent_deployments_service::environment_secret_argument;
use std::sync::{Mutex, OnceLock};
use test_r::{test, timeout};
use tokio::sync::watch;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Record};
use tracing::{Event, Id, Subscriber};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// The prefix of every secret value in these tests. The leak layer keeps only the log and span
/// fields that contain it.
const MARKER_PREFIX: &str = "v-gol1141-";

/// Characters that a URL must percent-encode and a form parser would otherwise split on or
/// decode to something else.
const URL_SPECIAL: &str = "+/=&%";

/// The durable function of a P3 HTTP send.
const HTTP_SEND: &str = "http::client::send";

/// The durable function of one read of a P3 HTTP response body.
const CONSUME_BODY_CHUNK: &str = "http::types::response::consume-body-chunk";

/// The response body that the crash-mid-body server streams, and its prefix before the hold.
const STREAMED_BODY: &str = "chunk-0;chunk-1;chunk-2;chunk-3;chunk-4;chunk-5;";
const STREAMED_PREFIX: &str = "chunk-0;chunk-1;";

/// How long a resend after a restart may take, including the replay before it.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// The log and span fields, in any test, that contain [`MARKER_PREFIX`].
fn leaked_fields() -> &'static Mutex<Vec<String>> {
    static LEAKS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LEAKS.get_or_init(Default::default)
}

/// Checks captured log and span fields for a secret marked with [`MARKER_PREFIX`].
pub(crate) fn assert_no_logged_secret(id: &str) {
    let leaks = leaked_fields()
        .lock()
        .expect("leak list lock poisoned")
        .iter()
        .filter(|field| field.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        leaks.is_empty(),
        "no log or span field may contain the secret value: {leaks:?}"
    );
}

struct LeakVisitor(Vec<String>);

impl Visit for LeakVisitor {
    fn record_str(&mut self, _field: &Field, value: &str) {
        if value.contains(MARKER_PREFIX) {
            self.0.push(value.to_string());
        }
    }

    fn record_debug(&mut self, _field: &Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}");
        if value.contains(MARKER_PREFIX) {
            self.0.push(value);
        }
    }
}

struct LeakLayer;

impl LeakLayer {
    fn keep(visitor: LeakVisitor) {
        if !visitor.0.is_empty() {
            leaked_fields()
                .lock()
                .expect("leak list lock poisoned")
                .extend(visitor.0);
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for LeakLayer {
    fn on_new_span(&self, attributes: &Attributes<'_>, _id: &Id, _ctx: Context<'_, S>) {
        let mut visitor = LeakVisitor(Vec::new());
        attributes.record(&mut visitor);
        Self::keep(visitor);
    }

    fn on_record(&self, _id: &Id, values: &Record<'_>, _ctx: Context<'_, S>) {
        let mut visitor = LeakVisitor(Vec::new());
        values.record(&mut visitor);
        Self::keep(visitor);
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = LeakVisitor(Vec::new());
        event.record(&mut visitor);
        Self::keep(visitor);
    }
}

/// Records the executor's log and span fields that hold a secret marker of these tests.
pub fn layer() -> Box<dyn Layer<Registry> + Send + Sync> {
    LeakLayer
        .with_filter(crate::test_observer_filter(|_| true))
        .boxed()
}

/// A unique secret value, and the fresh id in it that marks it in records.
pub(super) struct MarkedValue {
    pub(super) value: String,
    pub(super) id: String,
}

/// The marker prefix, a fresh id and the URL-special characters.
pub(super) fn marked_value() -> MarkedValue {
    let id = Uuid::new_v4().to_string();
    MarkedValue {
        value: format!("{MARKER_PREFIX}{id}{URL_SPECIAL}"),
        id,
    }
}

/// One request that `SecretHandleAgent::send_requests` sends.
#[derive(Clone, Debug, IntoSchema)]
struct OutgoingRequest {
    method: String,
    authority: String,
    path_with_query: String,
    headers: Vec<(String, String)>,
    body: String,
    max_redirects: u8,
}

impl OutgoingRequest {
    fn get(authority: &str, path_with_query: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            authority: authority.into(),
            path_with_query: path_with_query.into(),
            headers: Vec::new(),
            body: String::new(),
            max_redirects: 0,
        }
    }

    fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    fn post(mut self, body: impl Into<String>) -> Self {
        self.method = "POST".into();
        self.body = body.into();
        self
    }

    fn redirects(mut self, max_redirects: u8) -> Self {
        self.max_redirects = max_redirects;
        self
    }
}

/// The final response to one request of `SecretHandleAgent::send_requests`.
#[derive(Clone, Debug, PartialEq, FromSchema)]
struct SentResponse {
    status: u16,
    body: String,
}

/// Why one request of `SecretHandleAgent::send_requests` failed.
#[derive(Clone, Debug, PartialEq, FromSchema)]
enum SendFailure {
    /// Golem refused the request's stand-ins; `kind` is the egress-auth kind.
    EgressAuth { kind: String },
    /// The agent has no network permission for the request.
    RequestDenied,
    /// The response body ended before it was complete.
    ResponseIncomplete,
    /// Any other error, as the debug text of its error code.
    Other { error: String },
}

type SendResult = Result<SentResponse, SendFailure>;

/// A `200` response with `body`.
fn ok(body: &str) -> SendResult {
    Ok(SentResponse {
        status: 200,
        body: body.to_string(),
    })
}

/// What a test server answers.
#[derive(Clone)]
enum Reply {
    Text(&'static str),
    /// Answers with the request body.
    Echo,
    /// A `302` to this location.
    Redirect(String),
    /// Holds the first request before its response head; answers later ones with `ok`.
    HoldFirst,
    /// Streams [`STREAMED_PREFIX`] to the first request and holds. A later request carrying a
    /// `Range` header gets the rest as a `206` when `range` is set, otherwise the full body.
    PrefixThenHold {
        range: bool,
    },
}

/// One request as a test server received it.
#[derive(Clone, Debug)]
pub(super) struct Received {
    pub(super) path_with_query: String,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

impl Received {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .map(|value| value.to_str().expect("test header values are ASCII"))
    }

    /// The query parameters as a form parser decodes them.
    pub(super) fn query(&self) -> Vec<(String, String)> {
        let query = self
            .path_with_query
            .split_once('?')
            .map_or("", |(_, query)| query);
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect()
    }

    /// The path, percent-decoded.
    pub(super) fn decoded_path(&self) -> String {
        let path = self
            .path_with_query
            .split_once('?')
            .map_or(self.path_with_query.as_str(), |(path, _)| path);
        percent_decode(path)
    }
}

fn percent_decode(text: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", text.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

struct ServerState {
    reply: Reply,
    received: Mutex<Vec<Received>>,
    count: watch::Sender<usize>,
}

/// An in-process HTTP server that records every request it receives.
struct RecordingServer {
    state: Arc<ServerState>,
    server: LocalHttpServer,
}

impl RecordingServer {
    async fn start(reply: Reply) -> anyhow::Result<Self> {
        let state = Arc::new(ServerState {
            reply,
            received: Mutex::new(Vec::new()),
            count: watch::Sender::new(0),
        });
        let router = Router::new()
            .fallback(Self::handle)
            .with_state(state.clone());
        let server = LocalHttpServer::serve(router).await?;
        Ok(Self { state, server })
    }

    async fn handle(State(state): State<Arc<ServerState>>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let range = parts.headers.contains_key("range");
        let index = {
            let mut received = state.received.lock().expect("received lock poisoned");
            received.push(Received {
                path_with_query: parts
                    .uri
                    .path_and_query()
                    .map_or_else(|| parts.uri.path().to_string(), ToString::to_string),
                headers: parts.headers,
                body: body.clone(),
            });
            received.len() - 1
        };
        state.count.send_replace(index + 1);
        match &state.reply {
            Reply::Text(text) => text.into_response(),
            Reply::Echo => body.into_response(),
            Reply::Redirect(location) => {
                (StatusCode::FOUND, [("location", location.clone())]).into_response()
            }
            Reply::HoldFirst if index == 0 => std::future::pending().await,
            Reply::HoldFirst => "ok".into_response(),
            Reply::PrefixThenHold { .. } if index == 0 => {
                let prefix = stream::once(async {
                    Ok::<_, std::convert::Infallible>(Bytes::from_static(
                        STREAMED_PREFIX.as_bytes(),
                    ))
                });
                let hold = stream::once(async {
                    std::future::pending::<()>().await;
                    Ok(Bytes::new())
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from_stream(prefix.chain(hold)))
                    .unwrap()
            }
            Reply::PrefixThenHold { range: true } if range => Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(
                    "content-range",
                    format!(
                        "bytes {}-{}/{}",
                        STREAMED_PREFIX.len(),
                        STREAMED_BODY.len() - 1,
                        STREAMED_BODY.len()
                    ),
                )
                .body(Body::from(&STREAMED_BODY[STREAMED_PREFIX.len()..]))
                .unwrap(),
            Reply::PrefixThenHold { .. } => STREAMED_BODY.into_response(),
        }
    }

    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.server.port())
    }

    fn destination(&self) -> SecretDestination {
        format!("http://127.0.0.1:{}", self.server.port())
            .parse()
            .expect("a loopback origin is a valid secret destination")
    }

    fn url(&self, path: &str) -> String {
        self.server.url(path)
    }

    fn received(&self) -> Vec<Received> {
        self.state
            .received
            .lock()
            .expect("received lock poisoned")
            .clone()
    }

    fn count(&self) -> usize {
        *self.state.count.borrow()
    }

    async fn wait_for_requests(&self, count: usize) -> anyhow::Result<()> {
        within(
            CALL_TIMEOUT,
            "the test server to receive the request",
            self.state
                .count
                .subscribe()
                .wait_for(|received| *received >= count),
        )
        .await?
        .map(|_| ())
        .map_err(anyhow::Error::from)
    }
}

/// The network grant that lets an agent reach the server at `authority`.
pub(super) fn network_grant(authority: &str) -> PolymorphicPermissionPattern {
    parse_polymorphic_permission(&format!("network() @ * : connect : {authority}"))
        .expect("valid test network grant")
}

/// The environment secret at `path` with `value` and `destinations`.
fn destined_secret(
    environment_id: EnvironmentId,
    path: &str,
    value: &str,
    destinations: Vec<SecretDestination>,
) -> AgentSecret {
    AgentSecret {
        destinations,
        path: CanonicalAgentSecretPath(vec![path.to_string()]),
        ..string_secret(environment_id, value)
    }
}

/// `SecretHandleAgent`s that hold the environment secret at `secretPath`, may hold every
/// secret, and reach the networks of their grants. The card service answers from `authority`,
/// and the environment state, which serves the secret, from `environments`.
pub(super) struct EgressFixture {
    pub(super) authority: Arc<ScopeCardAuthority>,
    pub(super) environments: Arc<TestEnvironmentStateService>,
    pub(super) executor: TestWorkerExecutor,
    pub(super) component: ComponentDto,
    pub(super) agent: ParsedAgentKey,
    pub(super) worker: OwnedAgentId,
    pub(super) secret: AgentSecret,
}

impl EgressFixture {
    pub(super) async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
        value: &str,
        destinations: Vec<SecretDestination>,
        network: Vec<PolymorphicPermissionPattern>,
    ) -> anyhow::Result<Self> {
        Self::start_configured(
            deps,
            last_unique_id,
            wasm,
            value,
            destinations,
            network,
            |_| {},
        )
        .await
    }

    /// Like [`Self::start`], with `configure` applied to the executor's configuration.
    pub(super) async fn start_configured(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
        value: &str,
        destinations: Vec<SecretDestination>,
        network: Vec<PolymorphicPermissionPattern>,
        configure: impl Fn(&mut GolemConfig) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let authority = Arc::new(ScopeCardAuthority::default());
        let environments = Arc::new(TestEnvironmentStateService::default());
        let secret = destined_secret(
            context.default_environment_id,
            "secretPath",
            value,
            destinations,
        );
        environments.set_agent_secret(secret.clone());
        // Recovery replays the oplog instead of loading a snapshot, so the replay of completed
        // sends runs.
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
                configure(config);
            })),
            ..scope_card_overrides(&authority)
        }
        .with_environment_state(&environments);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let mut grants = vec![config_permission("*"), secret_permission("hold", "*")];
        grants.extend(network);
        let component = executor
            .component_dep(&context.default_environment_id, wasm)
            .unique()
            .without_default_host_permissions("SecretHandleAgent")
            .grant("SecretHandleAgent", grants)
            .store()
            .await?;
        let agent = agent_key!("SecretHandleAgent", "secret-egress");
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        Ok(Self {
            authority,
            environments,
            executor,
            component,
            agent,
            worker,
            secret,
        })
    }

    pub(super) async fn restart(self) -> anyhow::Result<Self> {
        let executor = self.executor.restart(Teardown::Drop).await?;
        Ok(Self { executor, ..self })
    }

    /// Disguises the held secret and returns its stand-in.
    pub(super) async fn disguise(&self, agent: &ParsedAgentKey) -> anyhow::Result<String> {
        let mut stand_ins = self
            .executor
            .invoke_and_await_typed::<Vec<Result<String, String>>>(
                &self.component,
                agent,
                "disguise_secret_results",
                data_value!(1u32),
            )
            .await?;
        stand_ins.remove(0).map_err(anyhow::Error::msg)
    }

    async fn send(&self, requests: Vec<OutgoingRequest>) -> anyhow::Result<Vec<SendResult>> {
        self.send_as(&self.agent, requests).await
    }

    async fn send_one(&self, request: OutgoingRequest) -> anyhow::Result<SendResult> {
        Ok(self.send(vec![request]).await?.remove(0))
    }

    async fn send_as(
        &self,
        agent: &ParsedAgentKey,
        requests: Vec<OutgoingRequest>,
    ) -> anyhow::Result<Vec<SendResult>> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                agent,
                "send_requests",
                data_value!(requests),
            )
            .await
    }

    /// Starts `send_requests` with `key` without waiting for its result.
    async fn start_send(
        &self,
        key: &IdempotencyKey,
        requests: Vec<OutgoingRequest>,
    ) -> anyhow::Result<()> {
        self.executor
            .invoke_agent_with_key(
                &self.component,
                &self.agent,
                key,
                "send_requests",
                data_value!(requests),
            )
            .await?;
        Ok(())
    }

    /// Awaits the `send_requests` invocation started with `key`.
    async fn await_send(
        &self,
        key: &IdempotencyKey,
        requests: Vec<OutgoingRequest>,
    ) -> anyhow::Result<Vec<SendResult>> {
        within(
            RECOVERY_TIMEOUT,
            "the interrupted send invocation",
            self.executor.invoke_and_await_typed_with_key(
                &self.component,
                &self.agent,
                key,
                "send_requests",
                data_value!(requests),
            ),
        )
        .await?
    }

    /// Makes `value` the secret's next revision, as a rotation does.
    pub(super) fn rotate(&mut self, value: &str) -> anyhow::Result<()> {
        self.secret.secret_value = Some(SchemaValue::String(value.to_string()));
        self.publish_next_revision()
    }

    /// Makes `destinations` the destinations of the secret's next revision.
    pub(super) fn set_destinations(
        &mut self,
        destinations: Vec<SecretDestination>,
    ) -> anyhow::Result<()> {
        self.secret.destinations = destinations;
        self.publish_next_revision()
    }

    fn publish_next_revision(&mut self) -> anyhow::Result<()> {
        self.secret.revision = self.secret.revision.next()?;
        self.environments.set_agent_secret(self.secret.clone());
        Ok(())
    }

    /// Calls `method` in a tool and in a tool middleware that run the agent's component for the
    /// agent, and returns each entity with the method's output.
    pub(super) async fn invoke_in_entities(
        &self,
        method: &'static str,
        arguments: SchemaValue,
    ) -> anyhow::Result<Vec<(AgentEntity, SchemaValue)>> {
        let active = self
            .executor
            .active_agent(&self.worker)
            .await
            .expect("the holding agent is active");
        let metadata =
            owner_component_metadata(&active, self.component.id, self.component.revision).await?;
        let executable = ExecutableTarget::new(self.component.id, self.component.revision);
        let tool = ToolName::try_from("egress-probe").unwrap();
        let middleware = ToolMiddlewareName::try_from("egress-probe").unwrap();
        let entities = [
            (
                AgentEntity::Tool(tool.clone()),
                ToolActivation::new(
                    executable.clone(),
                    "test:egress-probe",
                    self.agent.agent_type.clone(),
                    tool,
                    self.executor.context.account_id,
                )
                .filesystem(FilesystemCapability::Incapable)
                .build(),
            ),
            (
                AgentEntity::ToolMiddleware(middleware.clone()),
                middleware_activation(executable, middleware),
            ),
        ];

        let mut outputs = Vec::new();
        for (entity, activation) in entities {
            let arguments = arguments.clone();
            let result = run_synchronous_entity_invocation(
                &active,
                metadata.clone(),
                &self.worker,
                &entity,
                Arc::new(activation),
                move |instance, store, caller| {
                    Box::pin(async move {
                        let agent = store.data().parsed_agent_id().unwrap();
                        initialize_entity(instance, store, &agent, caller.clone()).await?;
                        invoke_entity_method(instance, store, &agent, caller, method, arguments)
                            .await
                    })
                },
            )
            .await?;
            let AgentInvocationResult::AgentMethod { output } = result else {
                panic!("the entity guest did not return a method result: {result:?}");
            };
            outputs.push((entity, output));
        }
        Ok(outputs)
    }

    /// Installs a card that grants network access to the server at `authority` in the agent's
    /// wallet, so the test can revoke that grant alone. The next invocation applies the install.
    pub(super) async fn install_network_card(&self, authority: &str) -> anyhow::Result<CardId> {
        let card_id = CardId::new();
        let card = StoredCard::Concrete(Card {
            card_id,
            parent_ids: self.authority.root_card_id().into_iter().collect(),
            lower_positive: vec![parse_permission(&format!(
                "network() @ * : connect : {authority}"
            ))?],
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        });
        self.authority.add_card(card.clone());
        self.executor
            .queue_card_install(&self.worker.agent_id, card)
            .await?;
        Ok(card_id)
    }

    /// The public entries of the agent's HTTP send `Start`s, in oplog order, as JSON.
    async fn send_starts(&self) -> anyhow::Result<Vec<String>> {
        let history = self
            .executor
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await?;
        history
            .starts_of(HTTP_SEND)
            .into_iter()
            .map(|entry| Ok(serde_json::to_string(entry)?))
            .collect()
    }

    /// Checks that the agent's history is settled: every send that a crash interrupted was
    /// completed under its own `Start`.
    pub(super) async fn assert_settled_history(&self) -> anyhow::Result<()> {
        let oplog = self
            .executor
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await?;
        OplogShape::of(&oplog).assert_settled();
        Ok(())
    }

    /// Fails when the secret marker `id` appears in the agent's public or raw oplog, or in a
    /// captured log or span field.
    pub(super) async fn assert_marker_absent(&self, id: &str) -> anyhow::Result<()> {
        let public = self
            .executor
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await?;
        assert!(
            !serde_json::to_string(&public)?.contains(id),
            "the public oplog must not contain the secret value"
        );
        for entry in self.executor.stored_oplog(&self.worker.agent_id).await {
            let bytes = serialize(&entry).map_err(anyhow::Error::msg)?;
            assert!(
                !bytes
                    .windows(id.len())
                    .any(|window| window == id.as_bytes()),
                "the raw oplog entry {entry:?} must not contain the secret value"
            );
        }
        assert_no_logged_secret(id);
        Ok(())
    }
}

/// The public rendering of a recorded substitution of `revision` of `secretPath`.
pub(super) fn substitution_marker(revision: AgentSecretRevision) -> String {
    format!("‹secret secretPath r{}›", revision.get())
}

#[track_caller]
fn assert_refused(result: &SendResult, kind: EgressAuthKind, what: &str) {
    assert_eq!(
        result,
        &Err(SendFailure::EgressAuth {
            kind: kind.literal().to_string()
        }),
        "{what}"
    );
}

/// E1, E2 and L1 for one send: a whole header value, a mid-value cookie, the path and the
/// query carry the value to an allowed destination, the body and the response keep the stand-in,
/// and no record holds the value.
#[test]
#[timeout("3m")]
async fn stand_ins_in_headers_path_and_query_reach_an_allowed_destination(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = RecordingServer::start(Reply::Echo).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![server.destination()],
        vec![network_grant(&server.authority())],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let result = fixture
        .send_one(
            OutgoingRequest::get(
                &server.authority(),
                format!("/items/{stand_in}?token={stand_in}&page=2"),
            )
            .header("x-api-key", stand_in.clone())
            .header("cookie", format!("k={stand_in};x=1"))
            .post(format!("body-{stand_in}")),
        )
        .await?;

    // The server received the value in every supported location, and the stand-in in the body.
    let received = server.received();
    assert_eq!(received.len(), 1);
    let request = &received[0];
    assert_eq!(request.header("x-api-key"), Some(value.as_str()));
    assert_eq!(
        request.header("cookie"),
        Some(format!("k={value};x=1").as_str())
    );
    assert_eq!(request.decoded_path(), format!("/items/{value}"));
    assert_eq!(
        request.query(),
        vec![
            ("token".to_string(), value.clone()),
            ("page".to_string(), "2".to_string())
        ],
        "the query value decodes to exactly the secret and adds no parameter"
    );
    assert_eq!(
        request.body,
        format!("body-{stand_in}"),
        "bodies are never rewritten"
    );
    // Rule 4: the echoed body comes back to the guest as it was sent.
    assert_eq!(result, ok(&format!("body-{stand_in}")));

    // The Start records one substitution per location and keeps the stand-ins.
    let starts = fixture.send_starts().await?;
    assert_eq!(starts.len(), 1);
    assert_eq!(
        starts[0]
            .matches(&substitution_marker(AgentSecretRevision::INITIAL))
            .count(),
        4,
        "x-api-key, cookie, path and query each record a substitution: {}",
        starts[0]
    );
    assert!(starts[0].contains(&stand_in));
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// E3: a host outside the secret's destinations is refused before any connection.
#[test]
#[timeout("3m")]
async fn a_non_destination_host_is_refused_before_connecting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let allowed = RecordingServer::start(Reply::Text("ok")).await?;
    let other = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![allowed.destination()],
        vec![
            network_grant(&allowed.authority()),
            network_grant(&other.authority()),
        ],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let result = fixture
        .send_one(
            OutgoingRequest::get(&other.authority(), "/")
                .header("authorization", format!("Bearer {stand_in}")),
        )
        .await?;

    assert_refused(
        &result,
        EgressAuthKind::Destination,
        "a non-destination host must be refused",
    );
    assert_eq!(
        other.count(),
        0,
        "the refused request must not reach the server"
    );
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// E4: every redirect hop is a new send with its own checks.
#[test]
#[timeout("3m")]
async fn every_redirect_hop_is_checked_against_the_destinations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let target = RecordingServer::start(Reply::Text("landed")).await?;
    let outside = RecordingServer::start(Reply::Text("landed")).await?;
    let to_target = RecordingServer::start(Reply::Redirect(target.url("/next"))).await?;
    let to_outside = RecordingServer::start(Reply::Redirect(outside.url("/next"))).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![
            target.destination(),
            to_target.destination(),
            to_outside.destination(),
        ],
        [&target, &outside, &to_target, &to_outside]
            .into_iter()
            .map(|server| network_grant(&server.authority()))
            .collect(),
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let request = |server: &RecordingServer| {
        OutgoingRequest::get(&server.authority(), "/start")
            .header("authorization", format!("Bearer {stand_in}"))
            .redirects(1)
    };

    let results = fixture
        .send(vec![request(&to_target), request(&to_outside)])
        .await?;

    // Allowed to allowed: both hops carry the value.
    assert_eq!(results[0], ok("landed"));
    let expected = format!("Bearer {value}");
    assert_eq!(
        to_target.received()[0].header("authorization"),
        Some(expected.as_str())
    );
    assert_eq!(
        target.received()[0].header("authorization"),
        Some(expected.as_str())
    );
    // Allowed to a non-destination: the second hop is refused and never connects.
    assert_refused(
        &results[1],
        EgressAuthKind::Destination,
        "the second hop leaves the destinations",
    );
    assert_eq!(
        to_outside.count(),
        1,
        "the first hop is a destination and is sent"
    );
    assert_eq!(
        outside.count(),
        0,
        "the refused hop must not reach the server"
    );
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// E5: without network authority, a stand-in send is an egress-auth `network` refusal; the
/// same send without a stand-in keeps today's `HttpRequestDenied`.
#[test]
#[timeout("3m")]
async fn missing_network_authority_refuses_with_its_own_kind(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = RecordingServer::start(Reply::Text("ok")).await?;
    let value = marked_value().value;
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![server.destination()],
        Vec::new(),
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let results = fixture
        .send(vec![
            OutgoingRequest::get(&server.authority(), "/").header("x-api-key", stand_in),
            OutgoingRequest::get(&server.authority(), "/").header("x-api-key", "plain"),
        ])
        .await?;

    assert_refused(
        &results[0],
        EgressAuthKind::Network,
        "a stand-in send without a network grant",
    );
    assert_eq!(
        results[1],
        Err(SendFailure::RequestDenied),
        "a send without a stand-in keeps the plain network denial"
    );
    assert_eq!(
        server.count(),
        0,
        "neither send may reach the server without a network grant"
    );
    Ok(())
}

/// E7: a stand-in resolves only in the stand-in table of the agent that disguised it.
#[test]
#[timeout("3m")]
async fn another_agents_stand_in_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![server.destination()],
        vec![network_grant(&server.authority())],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let other = agent_key!("SecretHandleAgent", "other-holder");
    start_card_agent(
        &fixture.executor,
        &fixture.authority,
        &fixture.component,
        &other,
    )
    .await?;

    let result = fixture
        .send_as(
            &other,
            vec![OutgoingRequest::get(&server.authority(), "/").header("x-api-key", stand_in)],
        )
        .await?
        .remove(0);

    assert_refused(
        &result,
        EgressAuthKind::Hold,
        "a stand-in that this agent did not disguise",
    );
    assert_eq!(
        server.count(),
        0,
        "the refused request must not reach the server"
    );
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// The number of completed sends in the rotation test, half before and half after it.
const COMPLETED_SENDS: usize = 20;

/// The agent and server after [`send_before_and_after_a_rotation`].
struct RotatedSends {
    fixture: EgressFixture,
    server: RecordingServer,
    stand_in: String,
    first_id: String,
    second_id: String,
}

/// D1, D2 and D7 (live): each send takes the current revision, which the environment state
/// serves without a registry call, and replay of completed sends reads no secret.
#[test]
#[timeout("4m")]
async fn sends_take_the_current_revision_and_completed_replay_reads_no_secret(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let sent = send_before_and_after_a_rotation(deps, last_unique_id, wasm).await?;
    replay_the_completed_sends(sent).await
}

/// D1 and D7: half of the sends go before a rotation and half after it.
async fn send_before_and_after_a_rotation(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    wasm: &PrecompiledComponent,
) -> anyhow::Result<RotatedSends> {
    let server = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue {
        value: first,
        id: first_id,
    } = marked_value();
    let MarkedValue {
        value: second,
        id: second_id,
    } = marked_value();
    let mut fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &first,
        vec![server.destination()],
        vec![network_grant(&server.authority())],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let request =
        || OutgoingRequest::get(&server.authority(), "/").header("x-api-key", stand_in.clone());
    let lookups_before = fixture.environments.agent_secret_revision_calls();

    let before_rotation = fixture.send(vec![request(); COMPLETED_SENDS / 2]).await?;
    fixture.rotate(&second)?;
    let after_rotation = fixture.send(vec![request(); COMPLETED_SENDS / 2]).await?;

    // D1: the send after the rotation carries the new value, with no deploy.
    assert_eq!(
        [before_rotation, after_rotation].concat(),
        vec![ok("ok"); COMPLETED_SENDS]
    );
    let values = server
        .received()
        .iter()
        .map(|request| request.header("x-api-key").unwrap().to_string())
        .collect::<Vec<_>>();
    let expected = std::iter::repeat_n(first.clone(), COMPLETED_SENDS / 2)
        .chain(std::iter::repeat_n(second.clone(), COMPLETED_SENDS / 2))
        .collect::<Vec<_>>();
    assert_eq!(
        values, expected,
        "each send carries the revision that was current when it started"
    );
    // D7: a live send of the current revision is served by the environment state.
    assert_eq!(
        fixture.environments.agent_secret_revision_calls(),
        lookups_before,
        "a send at the current revision must not call the registry"
    );
    let initial_marker = substitution_marker(AgentSecretRevision::INITIAL);
    let rotated_marker = substitution_marker(AgentSecretRevision::INITIAL.next()?);
    let starts = fixture.send_starts().await?;
    assert_eq!(starts.len(), COMPLETED_SENDS);
    assert!(
        starts[..COMPLETED_SENDS / 2]
            .iter()
            .all(|start| start.contains(&initial_marker)),
        "the sends before the rotation record the initial revision"
    );
    assert!(
        starts[COMPLETED_SENDS / 2..]
            .iter()
            .all(|start| start.contains(&rotated_marker)),
        "the sends after the rotation record the rotated revision"
    );
    Ok(RotatedSends {
        fixture,
        server,
        stand_in,
        first_id,
        second_id,
    })
}

/// D2: after a real restart, replaying the completed sends reads no secret and sends nothing.
async fn replay_the_completed_sends(sent: RotatedSends) -> anyhow::Result<()> {
    let fixture = sent.fixture.restart().await?;
    let lookups_before_replay = fixture.environments.agent_secret_revision_calls();
    let saved = fixture
        .executor
        .invoke_and_await_typed::<Option<String>>(
            &fixture.component,
            &fixture.agent,
            "saved_secret_stand_in",
            data_value!(),
        )
        .await?;

    assert_eq!(
        saved,
        Some(sent.stand_in),
        "replay restores the guest's state"
    );
    assert_eq!(
        fixture.environments.agent_secret_revision_calls(),
        lookups_before_replay,
        "replay of a completed send must not read the secret"
    );
    assert_eq!(
        sent.server.count(),
        COMPLETED_SENDS,
        "replay must not send again"
    );
    fixture.assert_marker_absent(&sent.first_id).await?;
    fixture.assert_marker_absent(&sent.second_id).await?;
    Ok(())
}

/// What changes between the crash and the restart of a crash test.
#[derive(Clone, Copy, Debug)]
enum BetweenCrashAndRestart {
    /// The secret rotates, so a resend must still carry the recorded revision.
    Rotate,
    /// The secret is deleted with all its revisions.
    Delete,
    /// The agent loses the card that grants network access to the server.
    RevokeNetwork,
    /// The agent's root card, which grants `hold`, is revoked. The agent needs `hold` when it
    /// is created, so the grant cannot sit on a later card of its own.
    RevokeRootCard,
}

/// A send whose server holds it at a crash window, the executor restarted under a change, and
/// the result of the interrupted invocation.
struct CrashedSend {
    fixture: EgressFixture,
    server: RecordingServer,
    first: String,
    first_id: String,
    second: String,
    results: Vec<SendResult>,
    /// The `get_agent_secret_revision` calls that the recovery made.
    lookups: Vec<(AgentSecretRevisionSelector, AgentSecretReadMode)>,
}

/// Sends one request carrying a header stand-in to a server that answers with `reply`, waits
/// until `crash_window` holds for the committed oplog, applies `change`, restarts and awaits the
/// interrupted invocation.
async fn crash_a_send(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    wasm: &PrecompiledComponent,
    reply: Reply,
    crash_window: CrashWindow,
    change: BetweenCrashAndRestart,
) -> anyhow::Result<CrashedSend> {
    let server = RecordingServer::start(reply).await?;
    let MarkedValue {
        value: first,
        id: first_id,
    } = marked_value();
    let second = marked_value().value;
    let revokes_network = matches!(change, BetweenCrashAndRestart::RevokeNetwork);
    let mut fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &first,
        vec![server.destination()],
        if revokes_network {
            Vec::new()
        } else {
            vec![network_grant(&server.authority())]
        },
    )
    .await?;
    let network_card = if revokes_network {
        Some(fixture.install_network_card(&server.authority()).await?)
    } else {
        None
    };
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let requests =
        vec![OutgoingRequest::get(&server.authority(), "/stream").header("x-api-key", stand_in)];
    let key = IdempotencyKey::fresh();

    fixture.start_send(&key, requests.clone()).await?;
    server.wait_for_requests(1).await?;
    fixture
        .executor
        .wait_for_committed_oplog(
            &fixture.worker,
            CALL_TIMEOUT,
            crash_window.what,
            crash_window.reached,
        )
        .await?;
    match change {
        BetweenCrashAndRestart::Rotate => fixture.rotate(&second)?,
        BetweenCrashAndRestart::Delete => fixture
            .environments
            .remove_agent_secret(fixture.secret.environment_id, &fixture.secret.path),
        BetweenCrashAndRestart::RevokeNetwork => {
            fixture
                .authority
                .revoke_subtree(network_card.expect("the network card was installed"));
        }
        BetweenCrashAndRestart::RevokeRootCard => fixture.authority.revoke(),
    }
    let fixture = fixture.restart().await?;
    let lookups_before = fixture.environments.agent_secret_revision_lookups().len();
    let results = fixture.await_send(&key, requests).await?;
    let lookups = fixture.environments.agent_secret_revision_lookups()[lookups_before..].to_vec();
    fixture.assert_settled_history().await?;
    Ok(CrashedSend {
        fixture,
        server,
        first,
        first_id,
        second,
        results,
        lookups,
    })
}

/// The point of the committed oplog at which a crash test restarts the executor.
struct CrashWindow {
    what: &'static str,
    reached: fn(&[PublicOplogEntryWithIndex]) -> bool,
}

/// The send's `Start` is committed and its response head has not arrived.
const BEFORE_HEADERS: CrashWindow = CrashWindow {
    what: "the incomplete HTTP send",
    reached: |oplog| oplog.starts_of(HTTP_SEND).len() == 1,
};

/// The guest has read a committed prefix of the response body.
const MID_BODY: CrashWindow = CrashWindow {
    what: "a committed response body chunk",
    reached: |oplog| {
        oplog
            .starts_of(CONSUME_BODY_CHUNK)
            .iter()
            .any(|start| !oplog.call(start.oplog_index).ends.is_empty())
    },
};

/// D3 and D7 (resend): a send interrupted before its response head is sent again with the
/// revision it recorded, read from the registry in live mode exactly once.
#[test]
#[timeout("4m")]
async fn a_resend_before_headers_carries_the_recorded_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let run = crash_a_send(
        deps,
        last_unique_id,
        wasm,
        Reply::HoldFirst,
        BEFORE_HEADERS,
        BetweenCrashAndRestart::Rotate,
    )
    .await?;

    assert_eq!(run.results, vec![ok("ok")]);
    let values = run
        .server
        .received()
        .iter()
        .map(|request| request.header("x-api-key").unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        values,
        vec![run.first.clone(), run.first.clone()],
        "the resend carries the recorded revision, not the rotated {}",
        run.second
    );
    assert_eq!(
        run.lookups,
        vec![(
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            AgentSecretReadMode::Live
        )],
        "the older recorded revision is read once, in live mode"
    );
    run.fixture.assert_marker_absent(&run.first_id).await?;
    Ok(())
}

/// D3 (deleted): a resend of a deleted secret is refused and sends nothing.
#[test]
#[timeout("4m")]
async fn a_resend_of_a_deleted_secret_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let run = crash_a_send(
        deps,
        last_unique_id,
        wasm,
        Reply::HoldFirst,
        BEFORE_HEADERS,
        BetweenCrashAndRestart::Delete,
    )
    .await?;

    assert_refused(
        &run.results[0],
        EgressAuthKind::DeletedRevision,
        "the recorded revision is gone",
    );
    assert_eq!(
        run.server.count(),
        1,
        "the refused resend must not reach the server"
    );
    Ok(())
}

/// D5: a resend decides network authority again against the current grants.
#[test]
#[timeout("4m")]
async fn a_resend_after_the_network_grant_is_revoked_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let run = crash_a_send(
        deps,
        last_unique_id,
        wasm,
        Reply::HoldFirst,
        BEFORE_HEADERS,
        BetweenCrashAndRestart::RevokeNetwork,
    )
    .await?;

    assert_refused(
        &run.results[0],
        EgressAuthKind::Network,
        "the network grant was revoked",
    );
    assert_eq!(
        run.server.count(),
        1,
        "the refused resend must not reach the server"
    );
    Ok(())
}

/// D4 (Range): the re-issue of a partly read response carries the recorded revision.
#[test]
#[timeout("4m")]
async fn a_range_resume_mid_body_carries_the_recorded_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_mid_body_reissue(
        crash_a_send(
            deps,
            last_unique_id,
            wasm,
            Reply::PrefixThenHold { range: true },
            MID_BODY,
            BetweenCrashAndRestart::Rotate,
        )
        .await?,
    )
    .await
}

/// D4 (full response): a full-response continuation carries the recorded revision.
#[test]
#[timeout("4m")]
async fn a_full_response_continuation_mid_body_carries_the_recorded_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_mid_body_reissue(
        crash_a_send(
            deps,
            last_unique_id,
            wasm,
            Reply::PrefixThenHold { range: false },
            MID_BODY,
            BetweenCrashAndRestart::Rotate,
        )
        .await?,
    )
    .await
}

async fn assert_mid_body_reissue(run: CrashedSend) -> anyhow::Result<()> {
    assert_eq!(run.results, vec![ok(STREAMED_BODY)]);
    let received = run.server.received();
    assert_eq!(received.len(), 2);
    assert_eq!(
        received[1].header("x-api-key"),
        Some(run.first.as_str()),
        "the re-issue carries the recorded revision, not the rotated {}",
        run.second
    );
    run.fixture.assert_marker_absent(&run.first_id).await
}

/// D4 (revoked `hold`): the re-issue is decided again; refused, it ends the body with the
/// refused-rebuild error and sends nothing (N5). Revoking the root card revokes `hold`.
#[test]
#[timeout("4m")]
async fn a_mid_body_reissue_after_hold_is_revoked_sends_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let run = crash_a_send(
        deps,
        last_unique_id,
        wasm,
        Reply::PrefixThenHold { range: true },
        MID_BODY,
        BetweenCrashAndRestart::RevokeRootCard,
    )
    .await?;

    assert_eq!(
        run.results,
        vec![Err(SendFailure::ResponseIncomplete)],
        "the guest already holds the response head, so the refused re-issue ends the body"
    );
    assert_eq!(
        run.server.count(),
        1,
        "the refused re-issue must not reach the server"
    );
    Ok(())
}

/// D6: two concurrent sends with different secrets, the second completing first; after a crash
/// each keeps the substitutions its own `Start` recorded.
#[test]
#[timeout("4m")]
async fn concurrent_sends_keep_their_own_recorded_secrets_after_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let held = RecordingServer::start(Reply::HoldFirst).await?;
    let answering = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue {
        value: first,
        id: first_id,
    } = marked_value();
    let MarkedValue {
        value: other,
        id: other_id,
    } = marked_value();
    let mut fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &first,
        vec![held.destination(), answering.destination()],
        vec![
            network_grant(&held.authority()),
            network_grant(&answering.authority()),
        ],
    )
    .await?;
    let first_stand_in = fixture.disguise(&fixture.agent).await?;
    let other_secret = destined_secret(
        fixture.secret.environment_id,
        "otherSecret",
        &other,
        vec![held.destination(), answering.destination()],
    );
    fixture.environments.set_agent_secret(other_secret.clone());
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.component,
            &fixture.agent,
            "set_secret",
            environment_secret_argument(&other_secret),
        )
        .await?;
    let other_stand_in = fixture.disguise(&fixture.agent).await?;
    let requests = vec![
        OutgoingRequest::get(&held.authority(), "/").header("x-api-key", first_stand_in),
        OutgoingRequest::get(&answering.authority(), "/").header("x-api-key", other_stand_in),
    ];
    let key = IdempotencyKey::fresh();

    fixture.start_send(&key, requests.clone()).await?;
    held.wait_for_requests(1).await?;
    fixture
        .executor
        .wait_for_committed_oplog(
            &fixture.worker,
            CALL_TIMEOUT,
            "the completed second send next to the held first one",
            |oplog| {
                let starts = oplog.starts_of(HTTP_SEND);
                starts.len() == 2
                    && starts
                        .iter()
                        .filter(|start| oplog.call(start.oplog_index).ends.is_empty())
                        .count()
                        == 1
            },
        )
        .await?;
    fixture.rotate(&format!("{first}-rotated"))?;
    let fixture = fixture.restart().await?;
    let results = fixture.await_send(&key, requests).await?;

    assert_eq!(results, vec![ok("ok"), ok("ok")]);
    assert_eq!(held.received()[1].header("x-api-key"), Some(first.as_str()));
    assert_eq!(
        answering.count(),
        1,
        "the completed send replays without sending"
    );
    assert_eq!(
        answering.received()[0].header("x-api-key"),
        Some(other.as_str())
    );
    fixture.assert_settled_history().await?;
    // The concurrent sends record their `Start`s in either order, so each is found by its server.
    let starts = fixture.send_starts().await?;
    let start_to = |server: &RecordingServer| {
        let url = format!("{}/", server.authority());
        starts
            .iter()
            .find(|start| start.contains(&url))
            .unwrap_or_else(|| panic!("no send Start to {url}: {starts:?}"))
    };
    assert!(start_to(&held).contains(&substitution_marker(AgentSecretRevision::INITIAL)));
    assert!(start_to(&answering).contains("‹secret otherSecret r0›"));
    fixture.assert_marker_absent(&first_id).await?;
    fixture.assert_marker_absent(&other_id).await?;
    Ok(())
}

/// L2: a transport error of a send with a query stand-in carries neither the value nor the
/// substituted URL, to the guest or into the oplog.
#[test]
#[timeout("3m")]
async fn a_transport_error_does_not_echo_the_substituted_url(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let peer = super::socket_policy::CountingPeer::start("127.0.0.1:0").await?;
    let authority = peer.address.to_string();
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![format!("http://{authority}").parse()?],
        vec![network_grant(&authority)],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let result = fixture
        .send_one(OutgoingRequest::get(
            &authority,
            format!("/reset?token={stand_in}"),
        ))
        .await?;

    let Err(SendFailure::Other { error }) = result else {
        panic!("the peer closes the connection without a response: {result:?}");
    };
    assert!(
        !error.contains(&id),
        "the returned error must not hold the value: {error}"
    );
    assert!(peer.accepted() >= 1, "the send reached the peer");
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// A CONNECT request sends only its authority, and the transport logs the path that it strips,
/// so a stand-in in its path fails the send before it connects, and no log holds the value.
#[test]
#[timeout("3m")]
async fn a_connect_path_stand_in_is_refused_before_connecting(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![server.destination()],
        vec![network_grant(&server.authority())],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let result = fixture
        .send_one(OutgoingRequest {
            method: "CONNECT".into(),
            ..OutgoingRequest::get(&server.authority(), format!("/{stand_in}"))
        })
        .await?;

    let Err(SendFailure::Other { error }) = &result else {
        panic!("a CONNECT path cannot carry a secret: {result:?}");
    };
    assert!(
        error.contains("secret value is not valid in path"),
        "the error names the location: {error}"
    );
    assert_eq!(server.count(), 0, "nothing reaches the server");
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// A value that is not a valid header value fails the send once. The failure does not depend on
/// the network, so a retry policy that matches every failure records no retry, and nothing
/// reaches the server.
#[test]
#[timeout("3m")]
async fn an_invalid_header_value_fails_without_a_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &format!("{value}\r\nx-injected: 1"),
        vec![server.destination()],
        vec![network_grant(&server.authority())],
    )
    .await?;
    fixture
        .environments
        .set_retry_policies(vec![NamedRetryPolicy {
            name: "quick-send-retries".to_string(),
            priority: 100,
            predicate: Predicate::True,
            policy: RetryPolicy::CountBox {
                max_retries: 3,
                inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(10))),
            },
        }]);
    let stand_in = fixture.disguise(&fixture.agent).await?;

    let result = fixture
        .send_one(OutgoingRequest::get(&server.authority(), "/").header("x-api-key", stand_in))
        .await?;

    let Err(SendFailure::Other { error }) = &result else {
        panic!("a value with a line break is not a header value: {result:?}");
    };
    assert!(
        error.contains("secret value is not valid in header x-api-key"),
        "the error names the header: {error}"
    );
    assert_eq!(server.count(), 0, "nothing reaches the server");
    let oplog = fixture
        .executor
        .get_oplog(&fixture.worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "no retry is recorded: {}",
        oplog.describe()
    );
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}

/// E8: a tool or middleware guest of the holder fails closed on a stand-in, and the holder's
/// own authority is never used for it (O12).
#[test]
#[timeout("3m")]
async fn tool_and_middleware_sends_with_a_stand_in_fail_closed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = RecordingServer::start(Reply::Text("ok")).await?;
    let MarkedValue { value, id } = marked_value();
    let fixture = EgressFixture::start(
        deps,
        last_unique_id,
        wasm,
        &value,
        vec![server.destination()],
        vec![network_grant(&server.authority())],
    )
    .await?;
    let stand_in = fixture.disguise(&fixture.agent).await?;
    let requests =
        vec![OutgoingRequest::get(&server.authority(), "/").header("x-api-key", stand_in)];
    let outputs = fixture
        .invoke_in_entities("send_requests", data_value!(requests).value().clone())
        .await?;

    for (entity, output) in outputs {
        let results = Vec::<SendResult>::from_value(&output)?;
        assert_refused(
            &results[0],
            EgressAuthKind::Hold,
            &format!("{entity:?} sends with a stand-in"),
        );
    }

    assert_eq!(server.count(), 0, "no entity send may reach the server");
    fixture.assert_marker_absent(&id).await?;
    Ok(())
}
