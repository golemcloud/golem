use super::*;
use crate::bootstrap::Services;
use crate::config::{ComponentCompilationConfig, LoginConfig, RegistryServiceConfig};
use crate::services::account_usage::error::LimitExceededError;
use bytes::Bytes;
use golem_common::model::account::AccountEmail;
use golem_common::model::agent_secret::{
    AgentSecretCreation, AgentSecretOwner, AgentSecretPath, AgentSecretReadMode,
    AgentSecretRevisionSelector, AgentSecretUpdate, SecretSelector,
};
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    ClassPermissionPattern, EffectiveSurface, EnvironmentAgentSecretResourcePattern,
    EnvironmentAgentSecretVerb, PermissionPattern,
};
use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::model::plan::{PlanId, PlanName};
use golem_common::schema::{SchemaGraph, SchemaType};
use golem_schema::Empty;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::db::{PoolApi, sqlite::SqlitePool};
use golem_service_base::repo::SqlDateTime;
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use http::{Request, Response};
use http_body_util::Full;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use test_r::test;
use tokio::sync::Notify;
use tokio::task::JoinSet;

const ISSUER: &str = "https://login.example.com";
const RESOURCE: &str = "https://api.example.com/v1";
const REDIRECT: &str = "https://callback.example.com/complete";

fn definition() -> OAuthDefinition {
    OAuthDefinition {
        authorization_server: ISSUER.into(),
        client_id: "client".into(),
        client_secret: None,
        scopes: vec!["read".into()],
        resource: RESOURCE.into(),
    }
}

fn path(name: &str) -> CanonicalAgentSecretPath {
    CanonicalAgentSecretPath(vec![name.into()])
}

/// An authorization server that answers each request with the next queued response, and drops
/// the connection when there is none.
#[derive(Default)]
struct Server {
    requests: Vec<Request<Bytes>>,
    responses: VecDeque<(u16, Value)>,
    /// Fails before the server receives the request, as the real sender does when its policy
    /// refuses the request or it cannot connect.
    refusal: Option<OAuthSecretError>,
    /// Signals the arrival of a request and holds its response back.
    block: Option<(Arc<Notify>, Arc<Notify>)>,
}

type SharedServer = SharedSender<Server>;

impl HttpSend for Server {
    type Body = Full<Bytes>;
    type Error = OAuthSecretError;

    async fn send(&mut self, request: Request<Bytes>) -> Result<Response<Self::Body>, Self::Error> {
        let refusal = self.refusal.take();
        if refusal.is_none() {
            self.requests.push(request);
        }
        if let Some((entered, resume)) = &self.block {
            entered.notify_one();
            resume.notified().await;
        }
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        let (status, body) = self.responses.pop_front().ok_or(TransportError::Network)?;
        Ok(Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap())
    }
}

fn server<const N: usize>(responses: [Value; N]) -> SharedServer {
    Arc::new(Mutex::new(Server {
        responses: responses.map(|body| (200, body)).into(),
        ..Default::default()
    }))
}

fn blocked_server(response: Value) -> (SharedServer, Arc<Notify>, Arc<Notify>) {
    let (entered, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let server = Server {
        responses: [(200, response)].into(),
        block: Some((entered.clone(), resume.clone())),
        ..Default::default()
    };
    (Arc::new(Mutex::new(server)), entered, resume)
}

fn metadata() -> Value {
    json!({
        "issuer": ISSUER,
        "authorization_endpoint": format!("{ISSUER}/authorize"),
        "token_endpoint": format!("{ISSUER}/token"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_basic"],
        "authorization_response_iss_parameter_supported": true
    })
}

fn tokens(access: &str, refresh: &str) -> Value {
    json!({"access_token": access, "refresh_token": refresh, "token_type": "Bearer", "expires_in": 3600})
}

async fn request_count(server: &SharedServer) -> usize {
    server.lock().await.requests.len()
}

/// The fields of the token request at `index`.
async fn form(server: &SharedServer, index: usize) -> BTreeMap<String, String> {
    let server = server.lock().await;
    assert_eq!(
        server.requests[index].uri().to_string(),
        format!("{ISSUER}/token")
    );
    url::form_urlencoded::parse(server.requests[index].body())
        .into_owned()
        .collect()
}

fn callback(url: &Url) -> OAuthCallback {
    OAuthCallback {
        state: query(url, "state"),
        issuer: Some(ISSUER.into()),
        code: Some("private-code".into()),
        error: None,
    }
}

fn query(url: &Url, name: &str) -> String {
    let mut pairs = url.query_pairs();
    pairs.find(|(key, _)| key == name).unwrap().1.into_owned()
}

#[track_caller]
fn token(read: Option<AgentSecret>) -> (AgentSecretRevision, String) {
    match read {
        Some(AgentSecret {
            revision,
            secret_value: Some(SchemaValue::String(token)),
            oauth: Some(AgentSecretOAuth { refusal: None, .. }),
            ..
        }) => (revision, token),
        other => panic!("expected an access token, found {other:?}"),
    }
}

/// Why the read was refused. Such a read carries no token.
#[track_caller]
fn refusal(read: Option<AgentSecret>) -> OAuthSecretRefusal {
    let secret = read.unwrap();
    assert_eq!(secret.secret_value, None);
    secret.oauth.unwrap().refusal.unwrap()
}

struct Fixture {
    services: Services,
    service: Arc<OAuthSecretService>,
    pool: SqlitePool,
    environment: EnvironmentId,
    /// The secret at the path `oauth`.
    id: AgentSecretId,
    /// Not the owner of the environment, but may view and update its secrets.
    operator: AuthCtx,
    _tasks: JoinSet<anyhow::Result<()>>,
    _directory: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::configured(Duration::from_secs(2), 100).await
    }

    async fn configured(timeout: Duration, monthly_http_call_limit: u64) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("registry.db");
        let db = DbSqliteConfig {
            database: database.to_string_lossy().into_owned(),
            max_connections: 4,
            foreign_keys: true,
        };
        let mut config = RegistryServiceConfig {
            db: DbConfig::Sqlite(db.clone()),
            login: LoginConfig::Disabled(Empty {}),
            blob_storage: BlobStorageConfig::default_in_memory(),
            component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
            ..Default::default()
        };
        config.mcp_oauth.timeout = timeout;
        // Only the owner of the environment has this limit, not the operator.
        let mut plan = config.initial_plans["default"].clone();
        plan.plan_id = PlanId::new();
        plan.plan_name = PlanName("owner".into());
        plan.monthly_http_call_limit = monthly_http_call_limit;
        config.initial_accounts.get_mut("root").unwrap().plan_id = plan.plan_id;
        config.initial_plans.insert("owner".into(), plan);
        let mut tasks = JoinSet::new();
        let services = Services::new_without_component_builtins(&config, &mut tasks)
            .await
            .unwrap();
        let owner = &config.initial_accounts["root"];
        let application = ApplicationCreation {
            name: ApplicationName("app".into()),
        };
        let application = services
            .application_service
            .create(owner.id, application, &AuthCtx::System)
            .await
            .unwrap();
        let environment = EnvironmentCreation {
            name: EnvironmentName("env".into()),
            compatibility_check: false,
            tool_compatibility_mode: Default::default(),
            version_check: false,
            security_overrides: false,
        };
        let environment = services
            .environment_service
            .create(application.id, environment, &AuthCtx::System)
            .await
            .unwrap();

        let operator = &config.initial_accounts["marketing"];
        let recipient = RecipientPattern::Account {
            account: operator.email.clone(),
        };
        let grants = [
            EnvironmentAgentSecretVerb::View,
            EnvironmentAgentSecretVerb::Update,
        ]
        .map(|verb| {
            PermissionPattern::EnvironmentAgentSecret(ClassPermissionPattern {
                verb: Some(verb),
                owner: EnvironmentOwnerPattern::Environment {
                    account: owner.email.clone(),
                    application: ApplicationName("app".into()),
                    environment: EnvironmentName("env".into()),
                },
                recipient: recipient.clone(),
                resource: EnvironmentAgentSecretResourcePattern::Any,
            })
        });
        let operator = AuthCtx::agent_with_effective_surface(
            operator.id,
            operator.email.clone(),
            EffectiveSurface::from_grants(&grants, &[], &[], &[], &recipient).unwrap(),
        );
        let mut fixture = Self {
            service: services.oauth_secret_service.clone(),
            pool: SqlitePool::configured(&db).await.unwrap(),
            services,
            environment: environment.id,
            id: AgentSecretId::new(),
            operator,
            _tasks: tasks,
            _directory: directory,
        };
        fixture.id = fixture.create("oauth", definition()).await;
        fixture
    }

    /// A secret whose access token `access-0` came from a consent.
    async fn granted() -> Self {
        let fixture = Self::new().await;
        fixture.consent("access-0", "refresh-0").await;
        fixture
    }

    async fn expired() -> Self {
        let fixture = Self::granted().await;
        fixture.expire().await;
        fixture
    }

    async fn create(&self, name: &str, oauth: OAuthDefinition) -> AgentSecretId {
        self.create_secret(name, None, Some(oauth), "https://api.example.com")
            .await
    }

    async fn create_secret(
        &self,
        name: &str,
        value: Option<&str>,
        oauth: Option<OAuthDefinition>,
        destination: &str,
    ) -> AgentSecretId {
        let creation = AgentSecretCreation {
            path: AgentSecretPath(vec![name.into()]),
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: value.map(|value| SchemaValue::String(value.into())),
            oauth,
        };
        let destinations = vec![destination.parse().unwrap()];
        let secrets = &self.services.agent_secret_service;
        let secret = secrets
            .create(self.environment, creation, destinations, &AuthCtx::System)
            .await;
        secret.unwrap().id
    }

    async fn secret(&self, id: AgentSecretId) -> AgentSecret {
        let secrets = &self.services.agent_secret_service;
        secrets.get(id, &AuthCtx::System).await.unwrap()
    }

    async fn update(
        &self,
        id: AgentSecretId,
        secret_value: OptionalFieldUpdate<SchemaValue>,
        oauth: Option<OAuthDefinition>,
        destinations: Option<Vec<SecretDestination>>,
    ) {
        let update = AgentSecretUpdate {
            current_revision: self.secret(id).await.revision,
            secret_value,
            oauth,
        };
        let secrets = &self.services.agent_secret_service;
        secrets
            .update(id, update, destinations, &AuthCtx::System)
            .await
            .unwrap();
    }

    async fn redefine(&self) {
        let definition = OAuthDefinition {
            client_id: "other-client".into(),
            ..definition()
        };
        self.update(
            self.id,
            OptionalFieldUpdate::NoChange,
            Some(definition),
            None,
        )
        .await;
    }

    async fn delete(&self) {
        let revision = self.secret(self.id).await.revision;
        let secrets = &self.services.agent_secret_service;
        secrets
            .delete(self.id, revision, &AuthCtx::System)
            .await
            .unwrap();
    }

    async fn begin(
        &self,
        id: AgentSecretId,
        server: &SharedServer,
    ) -> Result<Url, OAuthSecretError> {
        let secret = self.secret(id).await;
        self.service
            .begin(&secret, REDIRECT, &self.operator, server.clone())
            .await
    }

    async fn started(&self) -> Url {
        self.begin(self.id, &server([metadata()])).await.unwrap()
    }

    async fn exchange(
        &self,
        callback: OAuthCallback,
        server: &SharedServer,
    ) -> Result<(), OAuthSecretError> {
        let secret = self.secret(self.id).await;
        self.service
            .exchange(&secret, callback, &self.operator, server.clone())
            .await
    }

    async fn consent(&self, access: &str, refresh: &str) {
        let url = self.started().await;
        self.exchange(callback(&url), &server([tokens(access, refresh)]))
            .await
            .unwrap();
    }

    /// Reads the current value for a new request.
    async fn read(&self, server: &SharedServer) -> Option<AgentSecret> {
        let service = self.service.clone();
        service
            .usable(self.id, self.service.deadline(), server.clone())
            .await
            .unwrap()
    }

    /// Reads a stored revision, as a resend or replay does.
    async fn read_fixed(
        &self,
        revision: AgentSecretRevision,
        mode: AgentSecretReadMode,
    ) -> Option<AgentSecret> {
        let secrets = &self.services.agent_secret_service;
        secrets
            .get_revision_unchecked(
                self.environment,
                AgentSecretOwner::Environment,
                self.id,
                path("oauth"),
                AgentSecretRevisionSelector::Fixed(revision),
                mode,
            )
            .await
            .unwrap()
    }

    async fn state(&self) -> crate::repo::model::oauth_secret::OAuthSecretState {
        let state = self.service.oauth_repo.load(self.id.0).await.unwrap();
        state.unwrap()
    }

    async fn status(&self) -> OAuthSecretStatus {
        self.state().await.status
    }

    async fn execute(&self, sql: &str, value: SqlDateTime) {
        let mut db = self.pool.with_rw("oauth-secret-test", "execute");
        db.execute(sqlx::query(sql).bind(value)).await.unwrap();
    }

    async fn expire(&self) {
        let past = Timestamp::now() - jiff::SignedDuration::from_secs(1);
        let sql = "UPDATE agent_secret_oauth SET access_expires_at = $1 WHERE status = 'granted'";
        self.execute(sql, past.into()).await;
    }

    /// The stored bytes of every secret revision in the registry.
    async fn revision_payloads(&self) -> Vec<Vec<u8>> {
        let sql = "SELECT agent_secret_revision_data FROM agent_secret_revisions";
        let mut db = self.pool.with_ro("oauth-secret-test", "payloads");
        let rows: Vec<(Vec<u8>,)> = db.fetch_all_as(sqlx::query_as(sql)).await.unwrap();
        rows.into_iter().map(|(payload,)| payload).collect()
    }
}

#[test]
async fn pending_secret_becomes_usable_by_consent() {
    let fixture = Fixture::new().await;
    let idle = server([]);
    assert_eq!(
        refusal(fixture.read(&idle).await),
        OAuthSecretRefusal::ConsentPending
    );
    let pending = fixture.secret(fixture.id).await.revision;
    fixture.consent("access-0", "refresh-0").await;
    assert_eq!(
        token(fixture.read(&idle).await),
        (pending.next().unwrap(), "access-0".into())
    );
    assert_eq!(request_count(&idle).await, 0);
}

#[test]
async fn callback_is_bound_to_its_secret() {
    let fixture = Fixture::new().await;
    let other = fixture.create("other", definition()).await;
    let url = fixture.begin(other, &server([metadata()])).await.unwrap();
    let provider = server([tokens("access-0", "refresh-0")]);
    assert!(matches!(
        fixture.exchange(callback(&url), &provider).await,
        Err(OAuthSecretError::InvalidCallback)
    ));
    assert_eq!(request_count(&provider).await, 0);
}

#[test]
async fn consent_binds_actor_pkce_and_saved_metadata() {
    let fixture = Fixture::new().await;
    let discovery = server([metadata()]);
    let url = fixture.begin(fixture.id, &discovery).await.unwrap();
    {
        // Only the metadata of the configured server is read, not the resource.
        let discovery = discovery.lock().await;
        let [request] = &discovery.requests[..] else {
            panic!("expected one request, found {:?}", discovery.requests)
        };
        assert_eq!(
            request.uri().to_string(),
            format!("{ISSUER}/.well-known/oauth-authorization-server")
        );
    }
    assert_eq!(query(&url, "scope"), "read");
    assert_eq!(query(&url, "resource"), RESOURCE);

    let before = fixture.secret(fixture.id).await.revision;
    let provider = server([tokens("access-0", "refresh-0")]);
    fixture.exchange(callback(&url), &provider).await.unwrap();
    let form = form(&provider, 0).await;
    assert_eq!(form["code"], "private-code");
    assert_eq!(form["resource"], RESOURCE);
    assert_eq!(form["redirect_uri"], REDIRECT);
    let verifier = PkceCodeVerifier::new(form["code_verifier"].clone());
    let challenge = oauth2::PkceCodeChallenge::from_code_verifier_sha256(&verifier);
    assert_eq!(query(&url, "code_challenge"), challenge.as_str());

    let secret = fixture.secret(fixture.id).await;
    assert_eq!(secret.revision, before.next().unwrap());
    assert_eq!(
        secret.destinations,
        ["https://api.example.com".parse().unwrap()]
    );
    let claim = fixture
        .service
        .oauth_repo
        .claim_refresh(
            fixture.id.0,
            fixture.state().await.generation,
            SqlDateTime::now(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.grant.authorized_by,
        fixture.operator.actor_account_id().0
    );
    assert_eq!(claim.grant.scopes, ["read"]);

    assert!(matches!(
        fixture.exchange(callback(&url), &provider).await,
        Err(OAuthSecretError::InvalidCallback)
    ));
    assert_eq!(request_count(&provider).await, 1);
}

#[test]
async fn callback_errors_validate_the_issuer_and_never_exchange_or_leak() {
    let fixture = Fixture::granted().await;
    for issuer in [None, Some("https://wrong.example.com"), Some(ISSUER)] {
        let url = fixture.started().await;
        let callback = OAuthCallback {
            issuer: issuer.map(str::to_string),
            code: None,
            error: Some("private-provider-error".into()),
            ..callback(&url)
        };
        let provider = server([]);
        let error = fixture.exchange(callback, &provider).await.unwrap_err();
        if issuer == Some(ISSUER) {
            assert!(matches!(error, OAuthSecretError::ConsentDenied));
        } else {
            assert!(matches!(
                error,
                OAuthSecretError::Transport(TransportError::Configuration(_))
            ));
        }
        assert!(!error.to_safe_string().contains("private-provider-error"));
        assert_eq!(request_count(&provider).await, 0);
    }
    // The denied consents leave the working grant in use.
    assert_eq!(token(fixture.read(&server([])).await).1, "access-0");
}

#[test]
async fn ambiguous_exchange_and_refresh_are_not_repeated() {
    let fixture = Fixture::new().await;
    let url = fixture.started().await;
    let lost = server([]);
    assert!(matches!(
        fixture.exchange(callback(&url), &lost).await,
        Err(OAuthSecretError::Transport(TransportError::Network))
    ));
    assert!(matches!(
        fixture.exchange(callback(&url), &lost).await,
        Err(OAuthSecretError::InvalidCallback)
    ));
    assert_eq!(request_count(&lost).await, 1);

    fixture.consent("access-0", "refresh-0").await;
    fixture.expire().await;
    let before = fixture.secret(fixture.id).await.revision;
    let lost = server([]);
    assert_eq!(
        refusal(fixture.read(&lost).await),
        OAuthSecretRefusal::TokenEndpoint
    );
    assert_eq!(
        refusal(fixture.read(&lost).await),
        OAuthSecretRefusal::ConsentPending
    );
    assert_eq!(request_count(&lost).await, 1);
    assert_eq!(
        fixture.status().await,
        OAuthSecretStatus::ReauthorizationRequired
    );
    assert_eq!(fixture.secret(fixture.id).await.revision, before);
    // A resend may still use the token that its request recorded.
    let resent = fixture.read_fixed(before, AgentSecretReadMode::Live).await;
    assert_eq!(token(resent), (before, "access-0".into()));

    // The server received the request but did not answer in time.
    let fixture = Fixture::expired().await;
    let (silent, _entered, _resume) = blocked_server(tokens("access-1", "refresh-1"));
    refusal(fixture.read(&silent).await);
    refusal(fixture.read(&silent).await);
    assert_eq!(request_count(&silent).await, 1);
    assert_eq!(
        fixture.status().await,
        OAuthSecretStatus::ReauthorizationRequired
    );
}

#[test]
async fn refresh_refused_before_it_is_sent_keeps_the_refresh_token() {
    let refusals = [
        OAuthSecretError::Transport(TransportError::Denied),
        OAuthSecretError::Transport(TransportError::NotSent("admission".into())),
        OAuthSecretError::Transport(TransportError::Unreachable),
        OAuthSecretError::AccountUsage(AccountUsageError::LimitExceeded(LimitExceededError {
            limit_name: "http calls".into(),
            limit_value: 1,
            current_value: 2,
        })),
    ];
    for error in refusals {
        let fixture = Fixture::expired().await;
        let provider = server([tokens("access-1", "refresh-1")]);
        provider.lock().await.refusal = Some(error);
        assert_eq!(
            refusal(fixture.read(&provider).await),
            OAuthSecretRefusal::TokenEndpoint
        );
        assert_eq!(fixture.status().await, OAuthSecretStatus::Granted);
        assert_eq!(request_count(&provider).await, 0);
        assert_eq!(token(fixture.read(&provider).await).1, "access-1");
        assert_eq!(form(&provider, 0).await["refresh_token"], "refresh-0");
    }

    // The refresh token fits into the consent response, but not into a request.
    let fixture = Fixture::new().await;
    let long = "r".repeat(fixture.service.limits.request_bytes);
    fixture.consent("access-0", &long).await;
    fixture.expire().await;
    let provider = server([tokens("access-1", "refresh-1")]);
    assert_eq!(
        refusal(fixture.read(&provider).await),
        OAuthSecretRefusal::TokenEndpoint
    );
    assert_eq!(request_count(&provider).await, 0);
    assert_eq!(fixture.status().await, OAuthSecretStatus::Granted);

    // Too little time is left to tell a failed connection from a lost response.
    let fixture = Fixture::expired().await;
    let provider = server([tokens("access-1", "refresh-1")]);
    let deadline = Instant::now() + 2 * fixture.service.connect_timeout();
    let service = fixture.service.clone();
    let read = service.usable(fixture.id, deadline, provider.clone()).await;
    assert_eq!(refusal(read.unwrap()), OAuthSecretRefusal::TokenEndpoint);
    assert_eq!(request_count(&provider).await, 0);
    assert_eq!(fixture.status().await, OAuthSecretStatus::Granted);

    // The kept refresh token does not bring back a grant that ended meanwhile.
    let fixture = Fixture::expired().await;
    let (provider, entered, resume) = blocked_server(tokens("access-1", "refresh-1"));
    provider.lock().await.refusal = Some(TransportError::Unreachable.into());
    let disconnect = async {
        entered.notified().await;
        let service = &fixture.service;
        service
            .disconnect(fixture.id, &fixture.operator)
            .await
            .unwrap();
        resume.notify_one();
    };
    let (read, ()) = tokio::join!(fixture.read(&provider), disconnect);
    refusal(read);
    assert_eq!(fixture.status().await, OAuthSecretStatus::Disconnected);
}

#[test]
#[test_r::timeout("20s")]
async fn refresh_token_is_kept_when_the_database_fails_once() {
    let fixture = Fixture::expired().await;
    let mut db = fixture.pool.with_rw("oauth-secret-test", "fault");
    // `FAIL` keeps the inserted row, so only the first write that ends the claim fails.
    for sql in [
        "CREATE TABLE fault (hit INTEGER)",
        "CREATE TRIGGER fault_once BEFORE UPDATE ON agent_secret_oauth
         WHEN OLD.status = 'refreshing' AND NEW.status = 'granted'
            AND NOT EXISTS (SELECT 1 FROM fault)
         BEGIN
            INSERT INTO fault VALUES (1);
            SELECT RAISE(FAIL, 'write failed');
         END",
    ] {
        db.execute(sqlx::query(sql)).await.unwrap();
    }
    let provider = server([tokens("access-1", "refresh-1")]);
    provider.lock().await.refusal = Some(TransportError::Unreachable.into());
    assert_eq!(
        refusal(fixture.read(&provider).await),
        OAuthSecretRefusal::TokenEndpoint
    );
    let (faults,): (i64,) = db
        .fetch_one_as(sqlx::query_as("SELECT COUNT(*) FROM fault"))
        .await
        .unwrap();
    assert_eq!(faults, 1);
    assert_eq!(token(fixture.read(&provider).await).1, "access-1");
    assert_eq!(form(&provider, 0).await["refresh_token"], "refresh-0");
}

#[test]
#[test_r::timeout("20s")]
async fn requests_to_internal_addresses_are_refused_before_they_are_sent() {
    let fixture = Fixture::new().await;
    for (name, host) in [
        ("loopback", "127.0.0.1"),
        ("name", "localhost"),
        ("private", "10.0.0.1"),
        ("metadata", "169.254.169.254"),
        ("mapped", "[::ffff:10.0.0.1]"),
    ] {
        let internal = OAuthDefinition {
            authorization_server: format!("https://{host}:1"),
            ..definition()
        };
        let id = fixture.create(name, internal).await;
        let started = fixture.service.authorize(id, REDIRECT, &fixture.operator);
        assert!(
            matches!(
                started.await,
                Err(OAuthSecretError::Transport(TransportError::Denied))
            ),
            "{host}"
        );
    }

    // The saved token endpoint is checked again for each refresh.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let internal = format!("https://{}", listener.local_addr().unwrap());
    let url = fixture.started().await;
    let sql = "UPDATE agent_secret_oauth SET consent_secrets = $1";
    let consent = crate::repo::model::oauth_secret::OAuthSecretConsent {
        authorized_by: fixture.operator.actor_account_id().0,
        server: serde_json::from_value(json!({
            "issuer": internal,
            "authorization_endpoint": format!("{internal}/authorize"),
            "token_endpoint": format!("{internal}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"]
        }))
        .unwrap(),
        scopes: vec!["read".into()],
        redirect_url: REDIRECT.into(),
        pkce_verifier: "verifier".repeat(8),
    };
    let mut db = fixture.pool.with_rw("oauth-secret-test", "consent");
    let consent = serde_json::to_vec(&consent).unwrap();
    db.execute(sqlx::query(sql).bind(consent)).await.unwrap();
    let callback = OAuthCallback {
        issuer: None,
        ..callback(&url)
    };
    let provider = server([tokens("access-0", "refresh-0")]);
    fixture.exchange(callback, &provider).await.unwrap();
    fixture.expire().await;
    let read = fixture.service.current(fixture.id).await.unwrap();
    assert_eq!(refusal(read), OAuthSecretRefusal::TokenEndpoint);
    assert_eq!(fixture.status().await, OAuthSecretStatus::Granted);
    let connection = tokio::time::timeout(Duration::from_millis(50), listener.accept());
    assert!(connection.await.is_err());
}

#[test]
async fn rejected_or_missing_refresh_token_needs_a_new_consent() {
    let fixture = Fixture::expired().await;
    let before = fixture.secret(fixture.id).await.revision;
    let provider = server([]);
    let rejection = (400, json!({"error": "invalid_grant"}));
    provider.lock().await.responses.push_back(rejection);
    for _ in 0..2 {
        assert_eq!(
            refusal(fixture.read(&provider).await),
            OAuthSecretRefusal::ConsentPending
        );
    }
    assert_eq!(request_count(&provider).await, 1);
    assert_eq!(
        fixture.status().await,
        OAuthSecretStatus::ReauthorizationRequired
    );
    assert_eq!(fixture.secret(fixture.id).await.revision, before);

    let url = fixture.started().await;
    let without_refresh_token =
        json!({"access_token": "access-1", "token_type": "Bearer", "expires_in": 3600});
    fixture
        .exchange(callback(&url), &server([without_refresh_token]))
        .await
        .unwrap();
    let idle = server([]);
    assert_eq!(token(fixture.read(&idle).await).1, "access-1");
    fixture.expire().await;
    assert_eq!(
        refusal(fixture.read(&idle).await),
        OAuthSecretRefusal::ConsentPending
    );
    assert_eq!(request_count(&idle).await, 0);
    assert_eq!(
        fixture.status().await,
        OAuthSecretStatus::ReauthorizationRequired
    );
}

#[test]
async fn requests_count_against_the_owner_of_the_environment() {
    let fixture = Fixture::configured(Duration::from_secs(2), 0).await;
    // The owner has no HTTP calls left, so the real sender refuses the request before it
    // connects. An address needs no DNS lookup.
    let address = OAuthDefinition {
        authorization_server: "https://8.8.8.8".into(),
        ..definition()
    };
    let id = fixture.create("address", address).await;
    assert!(matches!(
        fixture
            .service
            .authorize(id, REDIRECT, &fixture.operator)
            .await,
        Err(OAuthSecretError::AccountUsage(
            AccountUsageError::LimitExceeded(_)
        ))
    ));
}

#[test]
#[test_r::timeout("60s")]
async fn concurrent_reads_share_one_refresh_and_changes_fence_it() {
    #[derive(Clone, Copy, PartialEq)]
    enum Change {
        None,
        Consent,
        Disconnect,
        Redefine,
        Delete,
    }
    for change in [
        Change::None,
        Change::Consent,
        Change::Disconnect,
        Change::Redefine,
        Change::Delete,
    ] {
        let fixture = Fixture::expired().await;
        let before = fixture.secret(fixture.id).await.revision;
        let (provider, entered, resume) = blocked_server(tokens("access-1", "refresh-1"));
        let idle = server([]);
        let changed = async {
            entered.notified().await;
            match change {
                Change::None => {}
                Change::Consent => fixture.consent("access-2", "refresh-2").await,
                Change::Disconnect => {
                    let service = &fixture.service;
                    let secret = service.disconnect(fixture.id, &fixture.operator).await;
                    let status = secret.unwrap().oauth.unwrap().status;
                    assert_eq!(status, OAuthSecretStatus::Disconnected);
                }
                Change::Redefine => fixture.redefine().await,
                Change::Delete => fixture.delete().await,
            }
            resume.notify_one();
            fixture.read(&idle).await
        };
        let (refreshed, waited) = tokio::join!(fixture.read(&provider), changed);
        assert_eq!(request_count(&provider).await, 1);
        assert_eq!(request_count(&idle).await, 0);
        match change {
            Change::None | Change::Consent => {
                let expected = if change == Change::None {
                    "access-1"
                } else {
                    "access-2"
                };
                let expected = (before.next().unwrap(), expected.to_string());
                assert_eq!(token(refreshed), expected);
                assert_eq!(token(waited), expected);
            }
            Change::Disconnect | Change::Redefine => {
                assert_eq!(refusal(refreshed), OAuthSecretRefusal::ConsentPending);
                assert_eq!(refusal(waited), OAuthSecretRefusal::ConsentPending);
            }
            Change::Delete => {
                assert!(refreshed.is_none());
                assert!(waited.is_none());
            }
        }
    }
}

#[test]
#[test_r::timeout("20s")]
async fn abandoned_refresh_is_not_repeated_and_new_consent_recovers() {
    let fixture = Fixture::expired().await;
    let generation = fixture.state().await.generation;
    let claim = fixture
        .service
        .oauth_repo
        .claim_refresh(fixture.id.0, generation, SqlDateTime::now())
        .await
        .unwrap();
    assert!(claim.is_some());
    let shown = async || {
        let secret = fixture.secret(fixture.id).await;
        let secret = fixture.service.for_operator(secret).await.unwrap();
        secret.oauth.unwrap().status
    };
    assert_eq!(shown().await, OAuthSecretStatus::Refreshing);
    let idle = server([]);
    // The holder of a recent claim may still save, so a read waits for its whole deadline.
    let started = Instant::now();
    assert_eq!(
        refusal(fixture.read(&idle).await),
        OAuthSecretRefusal::TokenEndpoint
    );
    assert!(started.elapsed() >= Duration::from_secs(2));

    let longest = fixture.service.limits.timeout + SAVE_TIMEOUT + Duration::from_secs(1);
    let past = Timestamp::now() - jiff::SignedDuration::try_from(longest).unwrap();
    let sql = "UPDATE agent_secret_oauth SET refresh_claimed_at = $1";
    fixture.execute(sql, past.into()).await;
    let started = Instant::now();
    assert_eq!(
        refusal(fixture.read(&idle).await),
        OAuthSecretRefusal::ConsentPending
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(request_count(&idle).await, 0);
    assert_eq!(shown().await, OAuthSecretStatus::ReauthorizationRequired);
    assert_eq!(fixture.status().await, OAuthSecretStatus::Refreshing);

    fixture.consent("access-1", "refresh-1").await;
    assert_eq!(token(fixture.read(&idle).await).1, "access-1");
}

#[test]
async fn unexpired_token_needs_no_time() {
    let fixture = Fixture::granted().await;
    let provider = server([]);
    let service = fixture.service.clone();
    let read = service
        .usable(fixture.id, Instant::now(), provider.clone())
        .await
        .unwrap();
    assert_eq!(token(read).1, "access-0");
    assert_eq!(request_count(&provider).await, 0);
}

#[test]
#[test_r::timeout("20s")]
async fn refresh_after_waiting_uses_the_remaining_time() {
    let fixture = Fixture::configured(Duration::from_secs(4), 100).await;
    fixture.consent("access-0", "refresh-0").await;
    fixture.expire().await;
    let repo = &fixture.service.oauth_repo;
    let generation = fixture.state().await.generation;
    let claim = repo
        .claim_refresh(fixture.id.0, generation, SqlDateTime::now())
        .await
        .unwrap()
        .unwrap();
    let (provider, _entered, _resume) = blocked_server(tokens("access-1", "refresh-1"));
    let started = Instant::now();
    let restore = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        // The other caller's request was refused before it was sent.
        let restored = repo.restore_refresh(fixture.id.0, claim.generation).await;
        assert!(restored.unwrap());
    };
    let (read, ()) = tokio::join!(fixture.read(&provider), restore);
    assert_eq!(refusal(read), OAuthSecretRefusal::TokenEndpoint);
    assert!(started.elapsed() < Duration::from_millis(4500));
    assert_eq!(request_count(&provider).await, 1);
    assert_eq!(
        fixture.status().await,
        OAuthSecretStatus::ReauthorizationRequired
    );
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_read_still_saves_the_refresh() {
    let fixture = Fixture::expired().await;
    let (provider, entered, resume) = blocked_server(tokens("access-1", "refresh-1"));
    {
        let read = fixture.read(&provider);
        tokio::pin!(read);
        tokio::select! {
            () = entered.notified() => {}
            _ = &mut read => panic!("the token response is still held back"),
        }
    }
    resume.notify_one();
    let idle = server([]);
    assert_eq!(token(fixture.read(&idle).await).1, "access-1");
    assert_eq!(request_count(&idle).await, 0);
    assert_eq!(request_count(&provider).await, 1);
}

#[test]
async fn consent_rechecks_operator_and_definition_before_exchange() {
    let fixture = Fixture::new().await;
    let mut powerless = fixture.operator.clone();
    let AuthCtx::Agent(agent) = &mut powerless else {
        unreachable!()
    };
    agent.effective_surface = EffectiveSurface {
        source_card_ids: vec![],
        lower: vec![],
        upper: vec![],
    };
    let url = fixture.started().await;
    let service = &fixture.service;
    // A caller who may not view the secret does not learn that it exists.
    let hidden = |error: OAuthSecretError| {
        matches!(
            error,
            OAuthSecretError::Secret(AgentSecretError::AgentSecretNotFound(_))
        )
    };
    let id = fixture.id;
    assert!(hidden(
        service
            .authorize(id, REDIRECT, &powerless)
            .await
            .unwrap_err()
    ));
    assert!(hidden(
        service
            .complete(id, callback(&url), &powerless)
            .await
            .unwrap_err()
    ));
    assert!(hidden(
        service.disconnect(id, &powerless).await.unwrap_err()
    ));

    // None of the rejected calls consumed the callback, so another actor can still try it.
    let provider = server([tokens("access-0", "refresh-0")]);
    let secret = fixture.secret(id).await;
    assert!(matches!(
        service
            .exchange(&secret, callback(&url), &AuthCtx::System, provider.clone())
            .await,
        Err(OAuthSecretError::InvalidCallback)
    ));
    let url = fixture.started().await;
    fixture.redefine().await;
    assert!(matches!(
        fixture.exchange(callback(&url), &provider).await,
        Err(OAuthSecretError::InvalidCallback)
    ));
    assert_eq!(request_count(&provider).await, 0);
    assert_eq!(fixture.status().await, OAuthSecretStatus::PendingConsent);
}

#[test]
async fn view_permission_does_not_allow_consent_or_disconnect() {
    let fixture = Fixture::granted().await;
    let mut viewer = fixture.operator.clone();
    let AuthCtx::Agent(agent) = &mut viewer else {
        unreachable!()
    };
    let recipient = RecipientPattern::Account {
        account: AccountEmail::new("marketing@user"),
    };
    let view = PermissionPattern::EnvironmentAgentSecret(ClassPermissionPattern {
        verb: Some(EnvironmentAgentSecretVerb::View),
        owner: EnvironmentOwnerPattern::Environment {
            account: AccountEmail::new("initial@user"),
            application: ApplicationName("app".into()),
            environment: EnvironmentName("env".into()),
        },
        recipient: recipient.clone(),
        resource: EnvironmentAgentSecretResourcePattern::Any,
    });
    agent.effective_surface =
        EffectiveSurface::from_grants(&[view], &[], &[], &[], &recipient).unwrap();
    let secrets = &fixture.services.agent_secret_service;
    secrets.get(fixture.id, &viewer).await.unwrap();
    let url = fixture.started().await;
    let service = &fixture.service;
    let errors = [
        service
            .authorize(fixture.id, REDIRECT, &viewer)
            .await
            .unwrap_err(),
        service
            .complete(fixture.id, callback(&url), &viewer)
            .await
            .unwrap_err(),
        service.disconnect(fixture.id, &viewer).await.unwrap_err(),
    ];
    for error in errors {
        assert!(matches!(
            error,
            OAuthSecretError::Secret(AgentSecretError::Unauthorized(_))
        ));
    }
    assert_eq!(fixture.status().await, OAuthSecretStatus::Granted);
}

#[test]
async fn each_refresh_uses_the_latest_refresh_token_and_keeps_it_out_of_revisions() {
    let fixture = Fixture::expired().await;
    let first = fixture.secret(fixture.id).await.revision;
    let without_refresh_token =
        json!({"access_token": "access-2", "token_type": "Bearer", "expires_in": 3600});
    let without_expiry =
        json!({"access_token": "access-3", "refresh_token": "refresh-3", "token_type": "Bearer"});
    let mut narrower = tokens("access-1", "refresh-1");
    narrower["scope"] = "narrower".into();
    let provider = server([narrower, without_refresh_token, without_expiry]);
    let mut revision = first;
    for access in ["access-1", "access-2", "access-3"] {
        revision = revision.next().unwrap();
        let expected = (revision, access.to_string());
        assert_eq!(token(fixture.read(&provider).await), expected);
        fixture.expire().await;
    }
    for (index, refresh) in ["refresh-0", "refresh-1", "refresh-1"].iter().enumerate() {
        let form = form(&provider, index).await;
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], *refresh);
        assert_eq!(form["resource"], RESOURCE);
    }
    // The responses without scopes keep the scopes of the first one.
    let generation = fixture.state().await.generation;
    let repo = &fixture.service.oauth_repo;
    let claim = repo.claim_refresh(fixture.id.0, generation, SqlDateTime::now());
    assert_eq!(claim.await.unwrap().unwrap().grant.scopes, ["narrower"]);
    let payloads = fixture.revision_payloads().await;
    let contains = |text: &str| {
        let text = text.as_bytes();
        payloads
            .iter()
            .any(|payload| payload.windows(text.len()).any(|window| window == text))
    };
    assert!(contains("access-3"));
    assert!(!contains("refresh-"));
    // Every earlier token stays readable for a resend and for replay.
    for mode in [AgentSecretReadMode::Live, AgentSecretReadMode::Historical] {
        let read = fixture.read_fixed(first, mode).await;
        assert_eq!(token(read), (first, "access-0".into()));
    }
}

#[test]
async fn refresh_that_returns_the_same_access_token_makes_no_revision() {
    let fixture = Fixture::expired().await;
    let before = fixture.secret(fixture.id).await;
    let provider = server([
        tokens("access-0", "refresh-1"),
        tokens("access-1", "refresh-2"),
    ]);
    let expected = (before.revision, "access-0".to_string());
    assert_eq!(token(fixture.read(&provider).await), expected);
    let after = fixture.secret(fixture.id).await;
    assert_eq!(after.revision, before.revision);
    assert!(after.oauth.unwrap().access_expires_at.unwrap() > Timestamp::now());
    fixture.expire().await;
    fixture.read(&provider).await;
    assert_eq!(form(&provider, 1).await["refresh_token"], "refresh-1");
}

#[test]
async fn failed_discovery_keeps_a_working_grant_and_starts_no_consent() {
    let fixture = Fixture::granted().await;
    let before = fixture.state().await;
    let wrong_issuer = json!({
        "issuer": "https://wrong.example.com",
        "authorization_endpoint": "https://wrong.example.com/authorize",
        "token_endpoint": "https://wrong.example.com/token",
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"]
    });
    for provider in [server([]), server([wrong_issuer])] {
        assert!(matches!(
            fixture.begin(fixture.id, &provider).await,
            Err(OAuthSecretError::Transport(_))
        ));
    }
    assert_eq!(fixture.state().await, before);
    assert_eq!(token(fixture.read(&server([])).await).1, "access-0");

    let provider = server([]);
    let secret = fixture.secret(fixture.id).await;
    let started = fixture
        .service
        .begin(
            &secret,
            "http://callback.example.com",
            &fixture.operator,
            provider.clone(),
        )
        .await;
    assert!(matches!(
        started,
        Err(OAuthSecretError::Transport(TransportError::Configuration(
            _
        )))
    ));
    assert_eq!(request_count(&provider).await, 0);
}

#[test]
#[test_r::timeout("20s")]
async fn unauthorized_report_causes_one_refresh_of_the_reported_token() {
    let fixture = Fixture::granted().await;
    let first = fixture.secret(fixture.id).await;
    let report = async |secret: &AgentSecret| {
        let generation = secret.oauth.as_ref().unwrap().grant_generation;
        fixture
            .service
            .report_unauthorized(secret.id, secret.revision, generation)
            .await
            .unwrap();
    };
    report(&first).await;
    let reported = fixture.state().await;
    assert!(reported.access_expires_at.unwrap() <= Timestamp::now());
    report(&first).await;
    assert_eq!(fixture.state().await, reported);

    let provider = server([
        tokens("access-1", "refresh-1"),
        tokens("access-1", "refresh-2"),
    ]);
    let reads = futures::future::join_all((0..5).map(|_| fixture.read(&provider))).await;
    let second = first.revision.next().unwrap();
    for read in reads {
        assert_eq!(token(read), (second, "access-1".into()));
    }
    assert_eq!(request_count(&provider).await, 1);

    // A late report on the replaced token does not expire its successor.
    let refreshed = fixture.state().await;
    report(&first).await;
    assert_eq!(fixture.state().await, refreshed);

    // Neither does a late duplicate after a refresh that returned the same token.
    let before = fixture.secret(fixture.id).await;
    report(&before).await;
    assert_eq!(
        token(fixture.read(&provider).await),
        (second, "access-1".into())
    );
    let refreshed = fixture.state().await;
    report(&before).await;
    assert_eq!(fixture.state().await, refreshed);
    assert_eq!(
        token(fixture.read(&provider).await),
        (second, "access-1".into())
    );
    assert_eq!(request_count(&provider).await, 2);
}

#[test]
async fn disconnect_ends_live_use_of_every_earlier_token() {
    let fixture = Fixture::granted().await;
    let first = fixture.secret(fixture.id).await.revision;
    fixture
        .service
        .disconnect(fixture.id, &fixture.operator)
        .await
        .unwrap();
    let live = AgentSecretReadMode::Live;
    let replay = AgentSecretReadMode::Historical;
    let idle = server([]);
    assert_eq!(
        refusal(fixture.read(&idle).await),
        OAuthSecretRefusal::ConsentPending
    );
    assert!(fixture.read_fixed(first, live).await.is_none());
    let old = fixture.read_fixed(first, replay).await;
    assert_eq!(token(old).1, "access-0");

    fixture.consent("access-1", "refresh-1").await;
    let second = first.next().unwrap();
    assert_eq!(
        token(fixture.read(&idle).await),
        (second, "access-1".into())
    );
    assert!(fixture.read_fixed(first, live).await.is_none());
    assert!(fixture.read_fixed(second, live).await.is_some());
    assert!(fixture.read_fixed(first, replay).await.is_some());
}

#[test]
async fn restored_environment_continues_with_its_refresh_token() {
    let fixture = Fixture::expired().await;
    let revision = fixture.secret(fixture.id).await.revision;
    let before = fixture.state().await;
    let set_deleted = async |value: Option<SqlDateTime>| {
        let mut db = fixture.pool.with_rw("oauth-secret-test", "delete");
        let sql = "UPDATE environments SET deleted_at = $1";
        db.execute(sqlx::query(sql).bind(value)).await.unwrap();
    };
    set_deleted(Some(SqlDateTime::now())).await;
    let provider = server([tokens("access-1", "refresh-1")]);
    assert!(fixture.read(&provider).await.is_none());
    fixture
        .service
        .report_unauthorized(fixture.id, revision, before.generation)
        .await
        .unwrap();
    assert_eq!(fixture.state().await, before);
    assert_eq!(request_count(&provider).await, 0);

    set_deleted(None).await;
    let expected = (revision.next().unwrap(), "access-1".to_string());
    assert_eq!(token(fixture.read(&provider).await), expected);
    assert_eq!(token(fixture.read(&provider).await), expected);
    assert_eq!(request_count(&provider).await, 1);
    assert_eq!(form(&provider, 0).await["refresh_token"], "refresh-0");
}

fn with_client_secret() -> OAuthDefinition {
    OAuthDefinition {
        client_secret: Some(SecretSelector {
            path: "client-secret".into(),
        }),
        ..definition()
    }
}

/// The credentials of the token request at `index`.
async fn sent_credentials(server: &SharedServer, index: usize) -> String {
    let server = server.lock().await;
    let header = &server.requests[index].headers()["authorization"];
    header.to_str().unwrap().to_string()
}

#[test]
async fn client_secret_must_exist_and_allow_the_token_endpoint() {
    let fixture = Fixture::new().await;
    let id = fixture.create("with-secret", with_client_secret()).await;
    let read = async |provider: &SharedServer| {
        let service = fixture.service.clone();
        let deadline = service.deadline();
        service
            .usable(id, deadline, provider.clone())
            .await
            .unwrap()
    };
    let provider = server([metadata(), metadata(), tokens("access-0", "refresh-0")]);
    assert!(matches!(
        fixture.begin(id, &provider).await,
        Err(OAuthSecretError::ClientSecretUnavailable(missing)) if missing == path("client-secret")
    ));
    assert_eq!(request_count(&provider).await, 0);

    let client_secret = fixture
        .create_secret(
            "client-secret",
            Some("first"),
            None,
            "https://api.example.com",
        )
        .await;
    assert!(matches!(
        fixture.begin(id, &provider).await,
        Err(OAuthSecretError::ClientSecretDestination(denied)) if denied == path("client-secret")
    ));
    let allow = |destination: &str| Some(vec![destination.parse().unwrap()]);
    let keep = || OptionalFieldUpdate::NoChange;
    fixture
        .update(client_secret, keep(), None, allow(ISSUER))
        .await;
    let url = fixture.begin(id, &provider).await.unwrap();
    let secret = fixture.secret(id).await;
    fixture
        .service
        .exchange(&secret, callback(&url), &fixture.operator, provider.clone())
        .await
        .unwrap();
    // client:first
    assert_eq!(
        sent_credentials(&provider, 2).await,
        "Basic Y2xpZW50OmZpcnN0"
    );

    // A removed destination stops the refresh before it is sent, and the grant survives.
    fixture.expire().await;
    fixture
        .update(
            client_secret,
            keep(),
            None,
            allow("https://api.example.com"),
        )
        .await;
    let provider = server([tokens("access-1", "refresh-1")]);
    assert_eq!(
        refusal(read(&provider).await),
        OAuthSecretRefusal::TokenEndpoint
    );
    assert_eq!(request_count(&provider).await, 0);

    // The next refresh uses the rotated client secret.
    let rotated = OptionalFieldUpdate::Set(SchemaValue::String("second".into()));
    fixture
        .update(client_secret, rotated, None, allow(ISSUER))
        .await;
    assert_eq!(token(read(&provider).await).1, "access-1");
    // client:second
    assert_eq!(
        sent_credentials(&provider, 0).await,
        "Basic Y2xpZW50OnNlY29uZA=="
    );
}

#[test]
async fn oauth_backed_client_secret_is_refreshed_first() {
    let mut fixture = Fixture::new().await;
    let client_secret = fixture
        .create_secret("client-secret", None, Some(definition()), ISSUER)
        .await;
    let outer = fixture.create("with-secret", with_client_secret()).await;
    fixture.id = client_secret;
    fixture.consent("client-0", "client-refresh-0").await;
    fixture.id = outer;
    fixture.consent("access-0", "refresh-0").await;
    fixture.expire().await;

    let provider = server([
        tokens("client-1", "client-refresh-1"),
        tokens("access-1", "refresh-1"),
    ]);
    assert_eq!(token(fixture.read(&provider).await).1, "access-1");
    assert_eq!(
        form(&provider, 0).await["refresh_token"],
        "client-refresh-0"
    );
    assert_eq!(form(&provider, 1).await["refresh_token"], "refresh-0");
    // client:client-1
    assert_eq!(
        sent_credentials(&provider, 1).await,
        "Basic Y2xpZW50OmNsaWVudC0x"
    );

    // Without a usable client secret, the refresh is not attempted and its token is kept.
    fixture.expire().await;
    fixture
        .service
        .disconnect(client_secret, &fixture.operator)
        .await
        .unwrap();
    let provider = server([]);
    assert_eq!(
        refusal(fixture.read(&provider).await),
        OAuthSecretRefusal::TokenEndpoint
    );
    assert_eq!(request_count(&provider).await, 0);
    assert_eq!(fixture.status().await, OAuthSecretStatus::Granted);
}
