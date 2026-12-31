use golem_rust::agentic::{Config, Secret};
use golem_rust::bindings::golem::secrets::{disguise, reveal, types};
use golem_rust::secrets::{GuestSecretHandle, MacAlgorithm, MacSignature, verify_mac};
use golem_rust::websocket::{
    WebSocketError, WebSocketMessage, WebSocketReconstructionPolicy, WebsocketConnection,
};
use golem_rust::{
    ConfigSchema, FromSchema, FromWire, IntoSchema, IntoWire, Schema, WireSchema, agent_definition,
    agent_implementation, decode_schema_value, encode_schema_graph, read_only,
};
use golem_rust::{PromiseId, blocking_await_promise, create_promise};
use serde::Serialize;
use serde_json::json;

#[derive(Clone, Schema, Serialize)]
pub struct StaticDefaultSettings {
    pub label: String,
    pub count: u32,
}

#[derive(Clone, Schema, Serialize)]
#[schema(union)]
pub enum StaticDefaultChoice {
    #[schema(prefix = "selected:")]
    Text(String),
    #[schema(prefix = "other:")]
    Other(String),
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticDefaultFields {
    #[config_schema(default = r#"{"label":"code-default","count":31}"#)]
    pub settings: StaticDefaultSettings,
    #[config_schema(default = r#""selected:value""#)]
    pub choice: StaticDefaultChoice,
    #[config_schema(default = r#"[null,7,"retained"]"#)]
    pub slots: (Option<i32>, Option<i32>, String),
    pub omitted: Option<String>,
}

#[agent_definition(serial = true)]
pub trait StaticDefaultsAgent {
    fn new(name: String, #[agent_config] config: Config<StaticDefaultFields>) -> Self;

    fn read(&self) -> String;
}

struct StaticDefaultsAgentImpl {
    config: Config<StaticDefaultFields>,
}

#[agent_implementation]
impl StaticDefaultsAgent for StaticDefaultsAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<StaticDefaultFields>) -> Self {
        Self { config }
    }

    fn read(&self) -> String {
        serde_json::to_string(&self.config.get().expect("static config is stored")).unwrap()
    }
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Serialize)]
pub struct StaticMail {
    pub kind: String,
    pub address: String,
    pub attempts: u32,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Serialize)]
#[schema(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct StaticQueue {
    pub kind: String,
    pub queue_name: String,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Serialize)]
#[schema(union)]
#[serde(untagged)]
pub enum StaticDelivery {
    #[schema(rename = "mail", field_equals(field = "kind", literal = "mail"))]
    Mail(StaticMail),
    #[schema(rename = "queue", field_equals(field = "kind", literal = "queue"))]
    Queue(StaticQueue),
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticDeliveryFields {
    #[config_schema(default = r#"{"kind":"mail","address":"ops@example.test","attempts":3}"#)]
    pub delivery: StaticDelivery,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Serialize)]
#[schema(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct StaticNode {
    pub display_name: String,
    pub next: Option<Box<StaticNode>>,
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticRecursiveFields {
    #[config_schema(
        default = r#"{"displayName":"outer","next":{"displayName":"inner","next":null}}"#
    )]
    pub tree: StaticNode,
}

#[derive(ConfigSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticNamedFields {
    #[config_schema(default = "19")]
    pub max_chars: u32,
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticRequiredFields {
    pub required: String,
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticOptionalFields {
    #[config_schema(default = r#""from-code""#)]
    pub optional: Option<String>,
}

#[derive(ConfigSchema, Serialize)]
pub struct StaticEmptyFields {
    #[config_schema(default = "true")]
    pub enabled: bool,
    #[config_schema(default = r#"["from-code"]"#)]
    pub names: Vec<String>,
    #[config_schema(default = r#""from-code""#)]
    pub label: String,
}

#[derive(Schema, Serialize)]
#[schema(
    example = r#"{"display_name":"Keep_THIS","next":{"display_name":"Inner_VALUE","next":null}}"#
)]
pub struct StaticProjectedDetail {
    pub display_name: String,
    pub next: Option<Box<StaticProjectedDetail>>,
}

#[derive(Schema, Serialize)]
#[schema(kind = "enum", example = r#""HTTP_READY""#)]
pub enum StaticProjectedState {
    #[schema(rename = "HTTP_READY")]
    Ready,
    Stopped,
}

#[derive(Schema, Serialize)]
#[schema(example = r#"{"Queued_UP":{"display_name":"Keep_THIS","next":null}}"#)]
pub enum StaticProjectedChoice {
    #[schema(
        rename = "Queued_UP",
        example = r#"{"display_name":"Keep_THIS","next":null}"#
    )]
    Queued(StaticProjectedDetail),
    Done,
}

#[derive(Schema, Serialize)]
#[schema(
    example = r#"{"http_detail":{"display_name":"Keep_THIS","next":null},"state":"HTTP_READY","choice":{"Queued_UP":{"display_name":"Keep_THIS","next":null}},"labels":[["Exact.Key/\"\\","Keep_THIS"]]}"#
)]
pub struct StaticProjectedSettings {
    #[schema(example = r#"{"display_name":"Keep_THIS","next":null}"#)]
    pub http_detail: StaticProjectedDetail,
    pub state: StaticProjectedState,
    pub choice: StaticProjectedChoice,
    pub labels: std::collections::BTreeMap<String, String>,
}

#[derive(ConfigSchema)]
pub struct StaticProjectedGroup {
    #[config_schema(default = "23")]
    pub http2_port: u32,
}

#[derive(ConfigSchema)]
pub struct StaticProjectedFields {
    #[config_schema(
        default = r#"{"httpDetail":{"displayName":"Keep_THIS","next":null},"state":"httpReady","choice":{"queuedUp":{"displayName":"Keep_THIS","next":null}},"labels":[["Exact.Key/\"\\","Keep_THIS"]]}"#
    )]
    pub whole_record: StaticProjectedSettings,
    #[config_schema(nested)]
    pub connection_group: StaticProjectedGroup,
}

#[agent_definition(serial = true)]
pub trait StaticProjectedAgent {
    fn new(name: String, #[agent_config] config: Config<StaticProjectedFields>) -> Self;
    fn echo(&self, settings: StaticProjectedSettings) -> StaticProjectedSettings;
    fn read(&self) -> String;
}

struct StaticProjectedAgentImpl {
    config: Config<StaticProjectedFields>,
}

#[agent_implementation]
impl StaticProjectedAgent for StaticProjectedAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<StaticProjectedFields>) -> Self {
        Self { config }
    }

    fn echo(&self, settings: StaticProjectedSettings) -> StaticProjectedSettings {
        settings
    }

    fn read(&self) -> String {
        let config = self.config.get().expect("static config is captured");
        json!({
            "wholeRecord": config.whole_record,
            "connectionGroup": { "http2Port": config.connection_group.http2_port }
        })
        .to_string()
    }
}

macro_rules! static_config_agent {
    ($agent:ident, $implementation:ident, $config:ty) => {
        #[agent_definition(serial = true)]
        pub trait $agent {
            fn new(name: String, #[agent_config] config: Config<$config>) -> Self;
            fn read(&self) -> String;
        }

        struct $implementation {
            config: Config<$config>,
        }

        #[agent_implementation]
        impl $agent for $implementation {
            fn new(_name: String, #[agent_config] config: Config<$config>) -> Self {
                Self { config }
            }

            fn read(&self) -> String {
                serde_json::to_string(&self.config.get().expect("static config is captured"))
                    .unwrap()
            }
        }
    };
}

static_config_agent!(
    StaticDeliveryAgent,
    StaticDeliveryAgentImpl,
    StaticDeliveryFields
);
static_config_agent!(
    StaticRecursiveAgent,
    StaticRecursiveAgentImpl,
    StaticRecursiveFields
);
static_config_agent!(StaticNamedAgent, StaticNamedAgentImpl, StaticNamedFields);
static_config_agent!(
    StaticRequiredAgent,
    StaticRequiredAgentImpl,
    StaticRequiredFields
);
static_config_agent!(
    StaticOptionalAgent,
    StaticOptionalAgentImpl,
    StaticOptionalFields
);
static_config_agent!(StaticEmptyAgent, StaticEmptyAgentImpl, StaticEmptyFields);

#[derive(ConfigSchema)]
pub struct NestedConfig {
    #[config_schema(secret)]
    pub nested_secret: Secret<i32>,
    pub a: bool,
    pub b: Vec<i32>,
}

#[derive(ConfigSchema, Serialize)]
pub struct AliasedNestedConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<i32>,
}

#[derive(ConfigSchema)]
pub struct ConfigAgentConfig {
    pub foo: i32,
    pub bar: String,
    #[config_schema(secret)]
    pub secret: Secret<String>,
    #[config_schema(nested)]
    pub nested: NestedConfig,
    #[config_schema(nested)]
    pub aliased_nested: AliasedNestedConfig,
}

#[agent_definition(serial = true)]
pub trait ConfigAgent {
    fn new(name: String, #[agent_config] config: Config<ConfigAgentConfig>) -> Self;

    async fn echo_local_config(&self) -> String;
    async fn probe_secret_reveal(&self, secret: GuestSecretHandle) -> Result<(), String>;
}

struct ConfigAgentImpl {
    config: Config<ConfigAgentConfig>,
}

#[agent_implementation]
impl ConfigAgent for ConfigAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<ConfigAgentConfig>) -> Self {
        Self { config }
    }

    async fn probe_secret_reveal(&self, secret: GuestSecretHandle) -> Result<(), String> {
        let graph = golem_rust::schema::try_into_schema_graph::<String>().unwrap();
        let expected = encode_schema_graph(&graph).unwrap();
        let borrowed = secret.borrow_handle().expect("secret handle must be owned");
        reveal::reveal(&borrowed, expected)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "foo": config.foo,
            "bar": config.bar,
            "secret": config.secret.get().await.expect("secret reveal should be allowed"),
            "nested": {
              "nestedSecret": config.nested.nested_secret.get().await.expect("secret reveal should be allowed"),
              "a": config.nested.a,
              "b": config.nested.b,
            },
            "aliasedNested": config.aliased_nested
        });

        serde_json::to_string(&result_json).unwrap()
    }
}

#[derive(ConfigSchema, Serialize)]
pub struct NestedLocalAgentConfig {
    pub a: bool,
    pub b: Vec<i32>,
}

#[derive(ConfigSchema)]
pub struct LocalConfigAgentConfig {
    pub foo: i32,
    pub bar: String,
    #[config_schema(nested)]
    pub nested: NestedLocalAgentConfig,
    #[config_schema(nested)]
    pub aliased_nested: AliasedNestedConfig,
}

#[agent_definition(serial = true)]
pub trait LocalConfigAgent {
    fn new(name: String, #[agent_config] config: Config<LocalConfigAgentConfig>) -> Self;

    fn echo_local_config(&self) -> String;
}

struct LocalConfigAgentImpl {
    config: Config<LocalConfigAgentConfig>,
}

#[agent_implementation]
impl LocalConfigAgent for LocalConfigAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<LocalConfigAgentConfig>) -> Self {
        Self { config }
    }

    fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "foo": config.foo,
            "bar": config.bar,
            "nested": config.nested,
            "aliasedNested": config.aliased_nested
        });

        serde_json::to_string(&result_json).unwrap()
    }
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema, Serialize)]
pub struct ComplexSecret {
    foo: String,
    bar: u32,
}

#[derive(ConfigSchema)]
pub struct SharedConfigAgentConfig {
    #[config_schema(secret)]
    pub secret: Secret<String>,
    #[config_schema(secret)]
    pub complex_secret: Secret<ComplexSecret>,
}

#[agent_definition(serial = true)]
pub trait SharedConfigAgent {
    fn new(name: String, #[agent_config] config: Config<SharedConfigAgentConfig>) -> Self;

    async fn echo_local_config(&self) -> String;

    async fn create_replay_gate(&self) -> PromiseId;

    async fn reveal_secret_then_await_replay_gate(&self, promise_id: PromiseId) -> String;

    async fn reveal_held_secret_across_replay_gates(
        &self,
        before_delete: PromiseId,
        after_delete: PromiseId,
    ) -> String;
}

struct SharedConfigAgentImpl {
    config: Config<SharedConfigAgentConfig>,
}

#[agent_implementation]
impl SharedConfigAgent for SharedConfigAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<SharedConfigAgentConfig>) -> Self {
        Self { config }
    }

    async fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "secret": config.secret.get().await.expect("secret reveal should be allowed"),
            "complexSecret": config.complex_secret.get().await.expect("secret reveal should be allowed"),
        });

        serde_json::to_string(&result_json).unwrap()
    }

    async fn create_replay_gate(&self) -> PromiseId {
        create_promise().await
    }

    async fn reveal_secret_then_await_replay_gate(&self, promise_id: PromiseId) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let secret = config
            .secret
            .get()
            .await
            .expect("secret reveal should be allowed");
        blocking_await_promise(&promise_id);
        secret
    }

    async fn reveal_held_secret_across_replay_gates(
        &self,
        before_delete: PromiseId,
        after_delete: PromiseId,
    ) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let secret = config
            .secret
            .handle()
            .expect("secret handle access should be allowed");
        let graph = golem_rust::schema::try_into_schema_graph::<String>().unwrap();
        let expected = encode_schema_graph(&graph).unwrap();
        let borrowed = secret.borrow_handle().unwrap();
        let before = reveal::reveal(&borrowed, expected.clone())
            .await
            .expect("first reveal should succeed");
        let before = String::from_value(&decode_schema_value(before).unwrap()).unwrap();
        blocking_await_promise(&before_delete);
        let error = reveal::reveal(&borrowed, expected)
            .await
            .expect_err("held handle must fail after deletion");
        assert!(matches!(error, types::SecretError::Unavailable(_)));
        blocking_await_promise(&after_delete);
        json!({"before": before, "error": "unavailable"}).to_string()
    }
}

#[derive(ConfigSchema)]
pub struct LocalCasingSharedConfigAgentConfig {
    #[config_schema(secret)]
    pub secret_path: Secret<String>,
}

#[agent_definition(serial = true)]
pub trait LocalCasingSharedConfigAgent {
    fn new(
        name: String,
        #[agent_config] config: Config<LocalCasingSharedConfigAgentConfig>,
    ) -> Self;

    async fn echo_local_config(&self) -> String;
}

struct LocalCasingSharedConfigAgentImpl {
    config: Config<LocalCasingSharedConfigAgentConfig>,
}

#[agent_implementation]
impl LocalCasingSharedConfigAgent for LocalCasingSharedConfigAgentImpl {
    fn new(
        _name: String,
        #[agent_config] config: Config<LocalCasingSharedConfigAgentConfig>,
    ) -> Self {
        Self { config }
    }

    async fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        let result_json = json!({
            "secretPath": config.secret_path.get().await.expect("secret reveal should be allowed"),
        });

        serde_json::to_string(&result_json).unwrap()
    }
}

#[derive(ConfigSchema)]
pub struct MacVerifierConfig {
    #[config_schema(secret)]
    pub secret: Secret<String>,
}

#[agent_definition]
pub trait MacVerifierAgent {
    fn new(name: String, #[agent_config] config: Config<MacVerifierConfig>) -> Self;

    /// Checks the hexadecimal HMAC-SHA256 signature of `message` with the configured key.
    async fn verify(&self, message: String, signature: String) -> bool;
}

struct MacVerifierAgentImpl {
    config: Config<MacVerifierConfig>,
}

#[agent_implementation]
impl MacVerifierAgent for MacVerifierAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<MacVerifierConfig>) -> Self {
        Self { config }
    }

    async fn verify(&self, message: String, signature: String) -> bool {
        self.config
            .get()
            .expect("config access should be allowed")
            .secret
            .verify_mac(
                MacAlgorithm::HmacSha256,
                message,
                MacSignature::Hex(&signature),
            )
            .await
            .expect("the key should be usable")
    }
}

#[derive(ConfigSchema)]
pub struct SecretHandleAgentConfig {
    #[config_schema(secret)]
    pub secret_path: Secret<String>,
}

#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait SecretHandleAgent {
    fn new(name: String, #[agent_config] config: Config<SecretHandleAgentConfig>) -> Self;

    fn secret_id_result(&self) -> Result<String, String>;

    fn secret_metadata_result(&self) -> Result<String, String>;

    async fn reveal_secret_result(&self) -> Result<String, String>;

    async fn reveal_secret_digest(&self) -> Result<String, String>;

    async fn reveal_secret_digests_concurrently(&self) -> Vec<Result<String, String>>;

    async fn reveal_across_rotation(&self, release: PromiseId) -> Vec<Result<String, String>>;

    async fn disguise_secret_results(&mut self, count: u32) -> Vec<Result<String, String>>;

    async fn disguise_cancellation_promise(&self) -> PromiseId;

    async fn disguise_cancel_creator(
        &mut self,
        release: PromiseId,
        with_waiter: bool,
    ) -> (bool, Option<Result<String, String>>);

    #[read_only(cache = "no_cache")]
    async fn disguise_secret_read_only(&mut self) -> Vec<Result<String, String>>;

    fn saved_secret_stand_in(&self) -> Option<String>;

    /// Checks a raw HMAC-SHA256 signature with the held secret, and saves the result. The caller
    /// masks both arguments with [`MASK`], so that the recorded arguments hold neither value.
    async fn verify_masked_mac(
        &mut self,
        message: Vec<u8>,
        signature: Vec<u8>,
    ) -> Result<bool, String>;

    /// The results of the `verify_masked_mac` calls, in call order.
    fn saved_mac_results(&self) -> Vec<Result<bool, String>>;

    fn check_disguise_during_snapshots(&mut self);

    fn check_reveal_during_snapshots(&mut self);

    fn set_secret(&mut self, secret: GuestSecretHandle);

    fn secret_handles(&self, additional: Vec<GuestSecretHandle>) -> Vec<GuestSecretHandle>;

    /// Sends the requests concurrently, each with exactly its headers and body, following up to
    /// its `max_redirects` redirects with the same headers. Returns each final response, or the
    /// failure.
    async fn send_requests(
        &self,
        requests: Vec<OutgoingRequest>,
    ) -> Vec<Result<SentResponse, SendFailure>>;

    async fn send_url(&self, url: String) -> Result<SentResponse, SendFailure>;

    /// Opens a WebSocket connection and keeps it in agent state. The connection reconnects
    /// automatically after a restart when `reconnect` is set, and is lost otherwise.
    async fn connect_websocket(
        &mut self,
        url: String,
        headers: Vec<(String, String)>,
        reconnect: bool,
    ) -> Result<(), WebsocketFailure>;

    /// Sends a text message on the kept WebSocket connection.
    async fn send_websocket(&self, message: String) -> Result<(), WebsocketFailure>;

    /// Receives the next text message from the kept WebSocket connection.
    async fn receive_websocket(&self) -> Result<String, WebsocketFailure>;
}

/// Why a WebSocket call of `SecretHandleAgent` failed.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum WebsocketFailure {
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

impl From<WebSocketError> for WebsocketFailure {
    fn from(error: WebSocketError) -> Self {
        use types::EgressAuthKind;
        match error {
            WebSocketError::EgressAuth(kind) => Self::EgressAuth {
                kind: match kind {
                    EgressAuthKind::Destination => "destination",
                    EgressAuthKind::Hold => "hold",
                    EgressAuthKind::Network => "network",
                    EgressAuthKind::DeletedRevision => "deleted-revision",
                    EgressAuthKind::ConsentPending => "consent-pending",
                    EgressAuthKind::BodyTooLarge => "body-too-large",
                    EgressAuthKind::TokenEndpoint => "token-endpoint",
                }
                .to_string(),
            },
            WebSocketError::ConnectionFailure(reason) => Self::ConnectionFailure { reason },
            WebSocketError::SessionLost => Self::SessionLost,
            WebSocketError::Other(reason) => Self::Other { reason },
            error => Self::Unexpected {
                error: format!("{error:?}"),
            },
        }
    }
}

/// The final response to one request of `SecretHandleAgent::send_requests`.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct SentResponse {
    pub status: u16,
    pub body: String,
}

/// Why one request of `SecretHandleAgent::send_requests` failed.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub enum SendFailure {
    /// Golem refused the request's stand-ins; `kind` is the egress-auth kind.
    EgressAuth { kind: String },
    /// The agent has no network permission for the request.
    RequestDenied,
    /// The response body ended before it was complete.
    ResponseIncomplete,
    /// Any other error, as the debug text of its error code.
    Other { error: String },
}

impl SendFailure {
    fn of(error: &golem_rust::wasip3::http::types::ErrorCode) -> Self {
        use golem_rust::wasip3::http::types::ErrorCode;
        match error {
            ErrorCode::InternalError(Some(text)) if text.starts_with(EGRESS_AUTH_PREFIX) => {
                let kind = text[EGRESS_AUTH_PREFIX.len()..]
                    .split(": ")
                    .next()
                    .unwrap_or_default();
                Self::EgressAuth {
                    kind: kind.to_string(),
                }
            }
            ErrorCode::HttpRequestDenied => Self::RequestDenied,
            ErrorCode::HttpResponseIncomplete => Self::ResponseIncomplete,
            error => Self::Other {
                error: format!("{error:?}"),
            },
        }
    }
}

/// One plain-HTTP request that `SecretHandleAgent::send_requests` sends.
#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct OutgoingRequest {
    pub method: String,
    pub authority: String,
    pub path_with_query: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub max_redirects: u8,
}

/// Every byte of a masked argument of `SecretHandleAgent::verify_masked_mac` is XORed with this.
const MASK: u8 = 0x5a;

fn unmask(bytes: Vec<u8>) -> Vec<u8> {
    bytes.into_iter().map(|byte| byte ^ MASK).collect()
}

struct SecretHandleAgentImpl {
    secret: GuestSecretHandle,
    websocket: Option<WebsocketConnection>,
    stand_in: Option<String>,
    mac_results: Vec<Result<bool, String>>,
    snapshot_disguise: bool,
    snapshot_reveal: bool,
}

#[agent_implementation]
impl SecretHandleAgent for SecretHandleAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<SecretHandleAgentConfig>) -> Self {
        Self {
            secret: config
                .get()
                .expect("config access should be allowed")
                .secret_path
                .handle()
                .expect("secret handle access should be allowed"),
            websocket: None,
            stand_in: None,
            mac_results: Vec::new(),
            snapshot_disguise: false,
            snapshot_reveal: false,
        }
    }

    fn secret_id_result(&self) -> Result<String, String> {
        self.secret
            .with_handle(types::id)
            .map(|id| format!("{:02x?}", id.bytes))
            .ok_or_else(|| "secret handle has already been transferred".to_string())
    }

    fn secret_metadata_result(&self) -> Result<String, String> {
        self.secret
            .with_handle(types::metadata)
            .map(|metadata| format!("{metadata:?}"))
            .ok_or_else(|| "secret handle has already been transferred".to_string())
    }

    async fn reveal_secret_result(&self) -> Result<String, String> {
        let inner_graph = golem_rust::schema::try_into_schema_graph::<String>()
            .map_err(|error| error.to_string())?;
        let expected_type = encode_schema_graph(&inner_graph).map_err(|error| error.to_string())?;
        let borrowed = self
            .secret
            .borrow_handle()
            .ok_or_else(|| "secret handle has already been transferred".to_string())?;
        let value = reveal::reveal(&borrowed, expected_type)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let value = decode_schema_value(value).map_err(|error| error.to_string())?;
        String::from_value(&value).map_err(|error| error.to_string())
    }

    async fn reveal_secret_digest(&self) -> Result<String, String> {
        self.reveal_secret_result()
            .await
            .map(|value| blake3::hash(value.as_bytes()).to_hex().to_string())
    }

    async fn reveal_secret_digests_concurrently(&self) -> Vec<Result<String, String>> {
        let (first, second) =
            futures::join!(self.reveal_secret_digest(), self.reveal_secret_digest(),);
        vec![first, second]
    }

    async fn reveal_across_rotation(&self, release: PromiseId) -> Vec<Result<String, String>> {
        let first = self.reveal_secret_result().await;
        blocking_await_promise(&release);
        vec![first, self.reveal_secret_result().await]
    }

    async fn disguise_secret_results(&mut self, count: u32) -> Vec<Result<String, String>> {
        let secret = self.secret.take().expect("secret handle is held");
        let results = futures::future::join_all((0..count).map(|_| async {
            let result = disguise::disguise(&secret).await;
            println!("disguise call completed");
            result
        }))
        .await
        .into_iter()
        .map(|result| result.map_err(|error| format!("{error:?}")))
        .collect::<Vec<_>>();
        self.secret = GuestSecretHandle::new(secret);
        if let Some(Ok(stand_in)) = results.first() {
            self.stand_in = Some(stand_in.clone());
        }
        results
    }

    async fn disguise_secret_read_only(&mut self) -> Vec<Result<String, String>> {
        self.disguise_secret_results(1).await
    }

    async fn disguise_cancellation_promise(&self) -> PromiseId {
        create_promise().await
    }

    async fn disguise_cancel_creator(
        &mut self,
        release: PromiseId,
        with_waiter: bool,
    ) -> (bool, Option<Result<String, String>>) {
        let secret = self.secret.take().expect("secret handle is held");
        let creator = async {
            match futures::future::select(
                Box::pin(disguise::disguise(&secret)),
                Box::pin(golem_rust::await_promise(&release)),
            )
            .await
            {
                futures::future::Either::Left(_) => false,
                futures::future::Either::Right((_, pending)) => {
                    drop(pending);
                    println!("disguise creator canceled");
                    true
                }
            }
        };
        let waiter = async {
            if with_waiter {
                Some(
                    disguise::disguise(&secret)
                        .await
                        .map_err(|error| format!("{error:?}")),
                )
            } else {
                None
            }
        };
        let result = futures::join!(creator, waiter);
        self.secret = GuestSecretHandle::new(secret);
        result
    }

    fn saved_secret_stand_in(&self) -> Option<String> {
        self.stand_in.clone()
    }

    async fn verify_masked_mac(
        &mut self,
        message: Vec<u8>,
        signature: Vec<u8>,
    ) -> Result<bool, String> {
        let result = verify_mac(
            &self.secret,
            MacAlgorithm::HmacSha256,
            unmask(message),
            MacSignature::Raw(&unmask(signature)),
        )
        .await
        .map_err(|error| format!("{error:?}"));
        self.mac_results.push(result.clone());
        result
    }

    fn saved_mac_results(&self) -> Vec<Result<bool, String>> {
        self.mac_results.clone()
    }

    fn check_disguise_during_snapshots(&mut self) {
        self.snapshot_disguise = true;
    }

    fn check_reveal_during_snapshots(&mut self) {
        self.snapshot_reveal = true;
    }

    fn set_secret(&mut self, secret: GuestSecretHandle) {
        self.secret = secret;
    }

    fn secret_handles(&self, additional: Vec<GuestSecretHandle>) -> Vec<GuestSecretHandle> {
        std::iter::once(self.secret.clone())
            .chain(additional)
            .collect()
    }

    async fn send_requests(
        &self,
        requests: Vec<OutgoingRequest>,
    ) -> Vec<Result<SentResponse, SendFailure>> {
        futures::future::join_all(requests.into_iter().map(send_http_request)).await
    }

    async fn send_url(&self, url: String) -> Result<SentResponse, SendFailure> {
        use golem_rust::http;
        let request = http::Request::get(url).body(Vec::new()).unwrap();
        let result = async {
            let response = http::send(request).await?;
            let status = response.status().as_u16();
            let body = http::response_text(response).await?;
            Ok::<_, http::Error>(SentResponse { status, body })
        }
        .await;
        result.map_err(|error| match error {
            http::Error::Wasi(error) => SendFailure::of(&error),
            error => SendFailure::Other {
                error: format!("{error:?}"),
            },
        })
    }

    async fn connect_websocket(
        &mut self,
        url: String,
        headers: Vec<(String, String)>,
        reconnect: bool,
    ) -> Result<(), WebsocketFailure> {
        let policy = reconnect.then_some(WebSocketReconstructionPolicy::ReconnectAutomatically);
        let connection = WebsocketConnection::connect(&url, Some(headers), policy).await?;
        self.websocket = Some(connection);
        Ok(())
    }

    async fn send_websocket(&self, message: String) -> Result<(), WebsocketFailure> {
        let connection = self.websocket.as_ref().expect("a websocket is connected");
        connection.send(&WebSocketMessage::Text(message)).await?;
        Ok(())
    }

    async fn receive_websocket(&self) -> Result<String, WebsocketFailure> {
        let connection = self.websocket.as_ref().expect("a websocket is connected");
        match connection.receive().await? {
            WebSocketMessage::Text(text) => Ok(text),
            WebSocketMessage::Binary(_) => panic!("the test peer sends only text"),
        }
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        if self.snapshot_reveal {
            self.reveal_secret_result().await?;
            println!("snapshot save reveal completed");
        }
        if self.snapshot_disguise {
            let config = Config::<SecretHandleAgentConfig>::new();
            let secret = config
                .get()
                .map_err(|error| format!("{error:?}"))?
                .secret_path
                .handle()
                .map_err(|error| format!("{error:?}"))?
                .take()
                .expect("snapshot config handle is held");
            let result = disguise::disguise(&secret).await;
            match (&self.stand_in, result) {
                (
                    None,
                    Err(types::SecretError::EgressAuth(types::EgressAuthError::StandInUnavailable)),
                ) => {}
                (Some(expected), Ok(actual)) if expected == &actual => {}
                _ => {
                    return Err("unexpected snapshot disguise result".into());
                }
            }
        }
        serde_json::to_vec(&(&self.stand_in, self.snapshot_disguise, self.snapshot_reveal))
            .map_err(|error| error.to_string())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let config = Config::<SecretHandleAgentConfig>::new();
        let (stand_in, snapshot_disguise, snapshot_reveal): (Option<String>, bool, bool) =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if snapshot_disguise {
            let secret = config
                .get()
                .map_err(|error| format!("{error:?}"))?
                .secret_path
                .handle()
                .map_err(|error| format!("{error:?}"))?
                .take()
                .expect("snapshot config handle is held");
            let result = disguise::disguise(&secret).await;
            match (&stand_in, result) {
                (
                    None,
                    Err(types::SecretError::EgressAuth(types::EgressAuthError::StandInUnavailable)),
                ) => {}
                (Some(expected), Ok(actual)) if expected == &actual => {}
                _ => {
                    return Err("unexpected restore disguise result".into());
                }
            }
        }
        let restored = Self {
            secret: config
                .get()
                .expect("config access should be allowed")
                .secret_path
                .handle()
                .expect("secret handle access should be allowed"),
            websocket: None,
            stand_in,
            mac_results: Vec::new(),
            snapshot_disguise,
            snapshot_reveal,
        };
        if restored.snapshot_reveal {
            restored.reveal_secret_result().await?;
            println!("snapshot load reveal completed");
        }
        Ok(restored)
    }
}

#[derive(ConfigSchema)]
pub struct RpcLocalConfigAgentConfig {
    pub foo: i32,
    pub nested_a: Option<bool>,
}

#[agent_definition(serial = true)]
pub trait RpcLocalConfigAgent {
    fn new(name: String, #[agent_config] config: Config<RpcLocalConfigAgentConfig>) -> Self;

    async fn echo_local_config(&self) -> String;
}

struct RpcLocalConfigAgentImpl {
    name: String,
    config: Config<RpcLocalConfigAgentConfig>,
}

#[agent_implementation]
impl RpcLocalConfigAgent for RpcLocalConfigAgentImpl {
    fn new(name: String, #[agent_config] config: Config<RpcLocalConfigAgentConfig>) -> Self {
        Self { name, config }
    }

    async fn echo_local_config(&self) -> String {
        let config = self.config.get().expect("config access should be allowed");
        // A keyed create sets the overrides on a new agent; an existing agent keeps its
        // configuration and is reused.
        let created = LocalConfigAgentClient::create(
            self.name.clone(),
            golem_rust::CreateOptions {
                keyed: true,
                config: LocalConfigAgentConfigRpc {
                    foo: Some(config.foo),
                    nested: NestedLocalAgentConfigRpc {
                        a: config.nested_a,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                env: Vec::new(),
            },
        )
        .await;
        let client = match created {
            Ok(client) => client,
            Err(golem_rust::GolemReflectError::Conflict(_)) => {
                LocalConfigAgentClient::upsert(self.name.clone()).await
            }
            Err(error) => panic!("failed to create the LocalConfigAgent: {error}"),
        };
        client.echo_local_config().await
    }
}

/// The prefix of the `internal-error` text by which Golem reports an egress-auth refusal.
const EGRESS_AUTH_PREFIX: &str = "golem-egress-auth: ";

async fn send_http_request(request: OutgoingRequest) -> Result<SentResponse, SendFailure> {
    let OutgoingRequest {
        method,
        mut authority,
        mut path_with_query,
        headers,
        body,
        max_redirects,
    } = request;
    use golem_rust::wasip3::http::{client, types};
    use golem_rust::wasip3::wit_bindgen::StreamResult;
    use golem_rust::wasip3::{wit_future, wit_stream};

    let mut hops = 0;
    loop {
        let fields = types::Fields::from_list(
            &headers
                .iter()
                .map(|(name, value)| (name.clone(), value.as_bytes().to_vec()))
                .collect::<Vec<_>>(),
        )
        .map_err(|error| SendFailure::Other {
            error: format!("headers:{error:?}"),
        })?;
        let (mut body_tx, body_rx) = wit_stream::new();
        let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));
        let (request, transmit) = types::Request::new(fields, Some(body_rx), trailers_rx, None);
        let method = match method.as_str() {
            "GET" => types::Method::Get,
            "POST" => types::Method::Post,
            "PUT" => types::Method::Put,
            other => types::Method::Other(other.to_string()),
        };
        request.set_method(&method).unwrap();
        request.set_scheme(Some(&types::Scheme::Http)).unwrap();
        request.set_authority(Some(&authority)).unwrap();
        request.set_path_with_query(Some(&path_with_query)).unwrap();
        let bytes = body.clone().into_bytes();
        let (sent, _transmitted, ()) =
            futures::join!(client::send(request), async { transmit.await }, async {
                let _ = body_tx.write_all(bytes).await;
                drop(body_tx);
                let _ = trailers_tx.write(Ok(None)).await;
            });
        let response = sent.map_err(|error| SendFailure::of(&error))?;
        let status = response.get_status_code();
        let location = response
            .get_headers()
            .get("location")
            .into_iter()
            .next()
            .and_then(|location| String::from_utf8(location).ok());
        let (response_done_tx, response_done_rx) = wit_future::new(|| Ok(()));
        let (mut stream, trailers) = types::Response::consume_body(response, response_done_rx);
        let mut bytes = Vec::new();
        let mut buffer = Vec::with_capacity(1024);
        loop {
            let (result, next) = stream.read(buffer).await;
            buffer = next;
            match result {
                StreamResult::Complete(n) => {
                    bytes.extend_from_slice(&buffer[..n]);
                    buffer.clear();
                }
                StreamResult::Dropped | StreamResult::Cancelled => break,
            }
        }
        drop(stream);
        let trailers = trailers.await;
        let _ = response_done_tx.write(Ok(())).await;
        if let Err(error) = trailers {
            return Err(SendFailure::of(&error));
        }
        if (300..400).contains(&status)
            && hops < max_redirects
            && let Some(location) = location
            && let Some(rest) = location.strip_prefix("http://")
        {
            let (next_authority, next_path) = match rest.find('/') {
                Some(slash) => (&rest[..slash], &rest[slash..]),
                None => (rest, "/"),
            };
            authority = next_authority.to_string();
            path_with_query = next_path.to_string();
            hops += 1;
            continue;
        }
        return Ok(SentResponse {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
}
