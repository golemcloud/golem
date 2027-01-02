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

use super::{Deps, NoopRegistryChangeNotifier, TestDb, common};
use golem_common::model::account::AccountId;
use golem_common::model::agent_secret::{
    AgentSecretCreation, AgentSecretId, AgentSecretOwner, AgentSecretPath, AgentSecretReadMode,
    AgentSecretRevisionSelector, AgentSecretUpdate, CanonicalAgentSecretPath, OAuthDefinition,
    OAuthSecretStatus, SecretDestination, SecretSelector,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::optional_field_update::OptionalFieldUpdate;
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
use golem_mcp_import::oauth::AuthorizationServerMetadata;
use golem_registry_service::repo::model::agent_secrets::{
    AgentSecretCreationRecord, AgentSecretDestinations, AgentSecretRepoError,
    AgentSecretRevisionData, AgentSecretRevisionRecord,
};
use golem_registry_service::repo::model::audit::DeletableRevisionAuditFields;
use golem_registry_service::repo::model::environment::{
    EnvironmentExtRevisionRecord, EnvironmentRevisionRecord,
};
use golem_registry_service::repo::model::oauth_secret::{
    OAuthSecretConsent, OAuthSecretGrant, OAuthSecretState, OAuthSecretToken,
};
use golem_registry_service::repo::registry_change::RequiresNotificationSignal;
use golem_registry_service::services::agent_secret::{AgentSecretError, AgentSecretService};
use golem_registry_service::services::registry_change_notifier::RequiresNotificationSignalExt;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::repo::{Blob, SqlDateTime};
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

const DESTINATION: &str = "https://api.example.com";

struct Fixture<'a> {
    deps: &'a Deps,
    env: EnvironmentExtRevisionRecord,
    owner: Uuid,
    id: Uuid,
}

fn signalled<T>(value: RequiresNotificationSignal<T>) -> T {
    value.signal_new_events_available(&NoopRegistryChangeNotifier::new())
}

fn definition(client: &str) -> OAuthDefinition {
    OAuthDefinition {
        authorization_server: "https://login.example.com".into(),
        client_id: client.into(),
        client_secret: None,
        scopes: vec!["read".into()],
        resource: "https://api.example.com/v1".into(),
    }
}

fn server() -> AuthorizationServerMetadata {
    AuthorizationServerMetadata {
        issuer: "https://login.example.com".into(),
        authorization_endpoint: "https://login.example.com/authorize".into(),
        token_endpoint: "https://login.example.com/token".into(),
        response_types_supported: vec!["code".into()],
        code_challenge_methods_supported: Some(vec!["S256".into()]),
        token_endpoint_auth_methods_supported: None,
        authorization_response_iss_parameter_supported: false,
    }
}

fn token(value: &str) -> OAuthSecretToken {
    OAuthSecretToken {
        access_token: value.into(),
        expires_at: Some(Timestamp::now() + SignedDuration::from_hours(1)),
    }
}

impl<'a> Fixture<'a> {
    async fn new(deps: &'a Deps) -> Self {
        let owner = deps.create_account().await.revision.account_id;
        let app = deps.create_application(owner).await;
        let env = deps.create_env(app.revision.application_id).await;
        let id = AgentSecretId::new();
        let record = AgentSecretCreationRecord::new(
            id,
            EnvironmentId(env.revision.environment_id),
            AgentSecretOwner::Environment,
            CanonicalAgentSecretPath(vec!["oauth".into()]),
            SchemaGraph::anonymous(SchemaType::string()),
            None,
            vec![DESTINATION.parse().unwrap()],
            AccountId(owner),
        );
        signalled(
            deps.oauth_secret_repo
                .create(record, definition("first"))
                .await
                .unwrap(),
        );
        Self {
            deps,
            env,
            owner,
            id: id.0,
        }
    }

    async fn granted(deps: &'a Deps) -> Self {
        let fixture = Self::new(deps).await;
        assert!(fixture.consent("access-0", "refresh-0").await);
        fixture
    }

    fn grant(&self, refresh_token: &str) -> OAuthSecretGrant {
        OAuthSecretGrant {
            authorized_by: self.owner,
            server: server(),
            scopes: vec!["read".into()],
            refresh_token: Some(refresh_token.into()),
        }
    }

    async fn state(&self) -> OAuthSecretState {
        let state = self.deps.oauth_secret_repo.load(self.id).await.unwrap();
        state.unwrap()
    }

    async fn begin(&self, definition_id: Uuid, state: &[u8], lifetime: SignedDuration) -> bool {
        let consent = OAuthSecretConsent {
            authorized_by: self.owner,
            server: server(),
            scopes: vec!["read".into()],
            redirect_url: "http://localhost/callback".into(),
            pkce_verifier: "verifier".into(),
        };
        self.deps
            .oauth_secret_repo
            .begin_consent(
                self.id,
                definition_id,
                state.to_vec(),
                (Timestamp::now() + lifetime).into(),
                consent,
            )
            .await
            .unwrap()
    }

    /// Starts a consent and consumes its callback, up to the token exchange.
    async fn claim_consent(&self) -> Option<Uuid> {
        let state = Uuid::new_v4().as_bytes().to_vec();
        let definition_id = self.state().await.definition_id;
        if !self
            .begin(definition_id, &state, SignedDuration::from_mins(5))
            .await
        {
            return None;
        }
        self.callback(&state).await
    }

    async fn callback(&self, state: &[u8]) -> Option<Uuid> {
        self.deps
            .oauth_secret_repo
            .claim_consent(self.id, state, SqlDateTime::now())
            .await
            .unwrap()
            .map(|claim| claim.consent_id)
    }

    async fn complete(&self, consent: Uuid, access: &str, refresh: &str) -> bool {
        signalled(
            self.deps
                .oauth_secret_repo
                .complete_consent(self.id, consent, self.grant(refresh), token(access))
                .await
                .unwrap(),
        )
    }

    async fn consent(&self, access: &str, refresh: &str) -> bool {
        match self.claim_consent().await {
            Some(consent) => self.complete(consent, access, refresh).await,
            None => false,
        }
    }

    async fn claim(&self, generation: Uuid) -> Option<(Uuid, Option<String>)> {
        self.deps
            .oauth_secret_repo
            .claim_refresh(self.id, generation, SqlDateTime::now())
            .await
            .unwrap()
            .map(|claim| (claim.generation, claim.grant.refresh_token))
    }

    async fn claim_current(&self) -> Uuid {
        self.claim(self.state().await.generation).await.unwrap().0
    }

    async fn publish(&self, generation: Uuid, access: &str, refresh: &str) -> bool {
        signalled(
            self.deps
                .oauth_secret_repo
                .publish_refresh(self.id, generation, self.grant(refresh), token(access))
                .await
                .unwrap(),
        )
    }

    async fn fail(&self, generation: Uuid) -> bool {
        let repo = &self.deps.oauth_secret_repo;
        signalled(repo.fail_refresh(self.id, generation).await.unwrap())
    }

    async fn report(&self, revision: i64, generation: Uuid) -> bool {
        signalled(
            self.deps
                .oauth_secret_repo
                .report_unauthorized(self.id, revision, generation, SqlDateTime::now())
                .await
                .unwrap(),
        )
    }

    async fn disconnect(&self) -> bool {
        let repo = &self.deps.oauth_secret_repo;
        signalled(repo.disconnect(self.id).await.unwrap())
    }

    async fn current(&self) -> AgentSecretRevisionRecord {
        self.deps
            .agent_secret_repo
            .get_revision(
                self.env.revision.environment_id,
                &AgentSecretOwner::Environment,
                AgentSecretId(self.id),
                vec!["oauth".into()],
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Historical,
            )
            .await
            .unwrap()
            .unwrap()
            .revision
    }

    /// The (revision, access token) of the current revision.
    async fn current_token(&self) -> (i64, String) {
        let current = self.current().await;
        match current.agent_secret_revision_data.into_value() {
            AgentSecretRevisionData::OAuthToken(token) => (current.revision_id, token),
            other => panic!("expected an access token, found {other:?}"),
        }
    }

    async fn revision_payloads(&self) -> Vec<Vec<u8>> {
        let sql = "SELECT agent_secret_revision_data FROM agent_secret_revisions WHERE agent_secret_id = $1 ORDER BY revision_id";
        let rows: Vec<(Vec<u8>,)> = match &self.deps.test_db {
            TestDb::Postgres(pool) => pool
                .with_ro("test", "payloads")
                .fetch_all_as(sqlx::query_as(sql).bind(self.id))
                .await
                .unwrap(),
            TestDb::Sqlite(pool) => pool
                .with_ro("test", "payloads")
                .fetch_all_as(sqlx::query_as(sql).bind(self.id))
                .await
                .unwrap(),
        };
        rows.into_iter().map(|(payload,)| payload).collect()
    }

    async fn holds_consent(&self) -> bool {
        let sql =
            "SELECT COUNT(consent_secrets) FROM agent_secret_oauth WHERE agent_secret_id = $1";
        let (count,): (i64,) = match &self.deps.test_db {
            TestDb::Postgres(pool) => pool
                .with_ro("test", "holds_consent")
                .fetch_one_as(sqlx::query_as(sql).bind(self.id))
                .await
                .unwrap(),
            TestDb::Sqlite(pool) => pool
                .with_ro("test", "holds_consent")
                .fetch_one_as(sqlx::query_as(sql).bind(self.id))
                .await
                .unwrap(),
        };
        count > 0
    }

    /// The number of change events that make executors reload this environment.
    async fn changes(&self) -> i64 {
        let sql = "SELECT COUNT(*) FROM registry_change_events WHERE environment_id = $1";
        let id = self.env.revision.environment_id;
        let (count,): (i64,) = match &self.deps.test_db {
            TestDb::Postgres(pool) => pool
                .with_ro("test", "changes")
                .fetch_one_as(sqlx::query_as(sql).bind(id))
                .await
                .unwrap(),
            TestDb::Sqlite(pool) => pool
                .with_ro("test", "changes")
                .fetch_one_as(sqlx::query_as(sql).bind(id))
                .await
                .unwrap(),
        };
        count
    }

    async fn set_environment_deleted(&self, deleted_at: Option<SqlDateTime>) {
        let sql = "UPDATE environments SET deleted_at = $2 WHERE environment_id = $1";
        let id = self.env.revision.environment_id;
        match &self.deps.test_db {
            TestDb::Postgres(pool) => {
                pool.with_rw("test", "set_environment_deleted")
                    .execute(sqlx::query(sql).bind(id).bind(deleted_at))
                    .await
                    .unwrap();
            }
            TestDb::Sqlite(pool) => {
                pool.with_rw("test", "set_environment_deleted")
                    .execute(sqlx::query(sql).bind(id).bind(deleted_at))
                    .await
                    .unwrap();
            }
        }
    }

    fn next_revision(&self, current: AgentSecretRevisionRecord) -> AgentSecretRevisionRecord {
        AgentSecretRevisionRecord {
            revision_id: current.revision_id + 1,
            audit: DeletableRevisionAuditFields::new(self.owner),
            ..current
        }
    }
}

pub async fn consent_is_single_use_and_keeps_a_working_grant(deps: &Deps) {
    let fixture = Fixture::new(deps).await;
    let pending = fixture.current().await;
    assert_eq!(
        pending.agent_secret_revision_data.value(),
        &AgentSecretRevisionData::OAuthPending
    );
    let initial = fixture.state().await;
    assert_eq!(initial.status, OAuthSecretStatus::PendingConsent);
    assert_eq!(initial.definition, definition("first"));
    let definition_id = initial.definition_id;

    let minute = SignedDuration::from_mins(1);
    assert!(!fixture.begin(Uuid::new_v4(), b"other", minute).await);
    assert!(fixture.begin(definition_id, b"expired", -minute).await);
    assert!(fixture.callback(b"expired").await.is_none());
    assert!(fixture.begin(definition_id, b"replaced", minute).await);
    assert!(
        fixture
            .begin(definition_id, fixture.id.as_bytes(), minute)
            .await
    );
    assert!(fixture.callback(b"replaced").await.is_none());
    let consent = fixture.callback(fixture.id.as_bytes()).await.unwrap();
    assert!(fixture.callback(fixture.id.as_bytes()).await.is_none());
    assert!(fixture.complete(consent, "access-0", "refresh-0").await);
    assert!(!fixture.complete(consent, "again", "again").await);
    let (first, access) = fixture.current_token().await;
    assert_eq!(
        (first, access.as_str()),
        (pending.revision_id + 1, "access-0")
    );
    let granted = fixture.state().await;
    assert_eq!(granted.status, OAuthSecretStatus::Granted);
    assert_eq!(granted.usable_from_revision, Some(first));
    assert!(granted.access_expires_at.unwrap() > Timestamp::now());

    // Neither an abandoned nor a failed consent touches the grant.
    let failed = fixture.claim_consent().await.unwrap();
    let repo = &deps.oauth_secret_repo;
    assert!(repo.fail_consent(fixture.id, failed).await.unwrap());
    assert!(!fixture.complete(failed, "late", "late").await);
    assert_eq!(fixture.state().await, granted);

    // A second consent keeps the older revisions usable for resends.
    assert!(fixture.consent("access-1", "refresh-1").await);
    assert_eq!(
        fixture.current_token().await,
        (first + 1, "access-1".into())
    );
    let renewed = fixture.state().await;
    assert_eq!(renewed.usable_from_revision, Some(first));
    assert_ne!(renewed.generation, granted.generation);
}

pub async fn refresh_claims_are_fenced_and_save_once(deps: &Deps) {
    let fixture = Fixture::granted(deps).await;
    let (first, _) = fixture.current_token().await;
    let obsolete = fixture.state().await.generation;
    let (left, right) = tokio::join!(fixture.claim(obsolete), fixture.claim(obsolete));
    assert_eq!(left.is_some() as u8 + right.is_some() as u8, 1);
    let (claim, refresh) = left.or(right).unwrap();
    assert_eq!(refresh.as_deref(), Some("refresh-0"));
    assert_eq!(fixture.state().await.status, OAuthSecretStatus::Refreshing);

    assert!(fixture.publish(claim, "access-1", "refresh-1").await);
    assert!(fixture.publish(claim, "access-1", "refresh-1").await);
    assert_eq!(
        fixture.current_token().await,
        (first + 1, "access-1".into())
    );
    assert_eq!(
        fixture.current().await.destinations,
        AgentSecretDestinations::Set(vec![DESTINATION.parse().unwrap()])
    );
    assert!(fixture.claim(obsolete).await.is_none());

    // An unused refresh token goes back unchanged.
    let restored = fixture.claim_current().await;
    let repo = &deps.oauth_secret_repo;
    assert!(repo.restore_refresh(fixture.id, restored).await.unwrap());
    assert!(!fixture.publish(restored, "late", "late").await);
    let (second, refresh) = fixture
        .claim(fixture.state().await.generation)
        .await
        .unwrap();
    assert_eq!(refresh.as_deref(), Some("refresh-1"));
    assert!(!fixture.publish(claim, "late", "late").await);
    assert!(!fixture.fail(claim).await);

    // The same access token overwrites the refresh token and the expiry without a revision.
    let before = fixture.changes().await;
    let renewed = OAuthSecretToken {
        access_token: "access-1".into(),
        expires_at: Some("2100-01-01T00:00:00Z".parse().unwrap()),
    };
    let saved = repo.publish_refresh(fixture.id, second, fixture.grant("refresh-2"), renewed);
    assert!(signalled(saved.await.unwrap()));
    assert_eq!(
        fixture.state().await.access_expires_at,
        Some("2100-01-01T00:00:00Z".parse().unwrap())
    );
    assert_eq!(fixture.changes().await, before + 1);
    assert_eq!(fixture.current_token().await.0, first + 1);
    let (third, refresh) = fixture.claim(second).await.unwrap();
    assert_eq!(refresh.as_deref(), Some("refresh-2"));

    let before = fixture.changes().await;
    assert!(fixture.fail(third).await);
    assert_eq!(fixture.changes().await, before + 1);
    let failed = fixture.state().await;
    assert_eq!(failed.status, OAuthSecretStatus::ReauthorizationRequired);
    assert_eq!(failed.usable_from_revision, Some(first));
    assert!(fixture.claim(failed.generation).await.is_none());

    let payloads = fixture.revision_payloads().await;
    assert_eq!(payloads.len(), 3);
    let holds = |needle: &str| {
        payloads.iter().any(|payload| {
            payload
                .windows(needle.len())
                .any(|w| w == needle.as_bytes())
        })
    };
    assert!(holds("access-1"));
    assert!(!holds("refresh-"));
}

pub async fn reports_expire_only_the_current_unexpired_revision(deps: &Deps) {
    let fixture = Fixture::granted(deps).await;
    let (first, _) = fixture.current_token().await;
    let granted = fixture.state().await.generation;
    let claim = fixture.claim_current().await;
    assert!(!fixture.report(first, granted).await);
    assert!(!fixture.report(first, claim).await);
    assert!(fixture.publish(claim, "access-1", "refresh-1").await);
    let refreshed = fixture.state().await;
    // A resend reads the older revision together with the current generation.
    assert!(!fixture.report(first, refreshed.generation).await);
    assert_eq!(fixture.state().await, refreshed);

    let before = fixture.changes().await;
    assert!(fixture.report(first + 1, refreshed.generation).await);
    assert_eq!(fixture.changes().await, before + 1);
    let expired = fixture.state().await;
    assert!(expired.access_expires_at.unwrap() <= Timestamp::now());
    assert_ne!(expired.generation, refreshed.generation);
    for generation in [refreshed.generation, expired.generation] {
        assert!(!fixture.report(first + 1, generation).await);
    }
    assert_eq!(fixture.state().await, expired);

    // The refresh returns the same access token, so only the generation tells a late report on
    // the token before the refresh from a report on the token after it.
    let claim = fixture.claim_current().await;
    assert!(fixture.publish(claim, "access-1", "refresh-2").await);
    let renewed = fixture.state().await;
    assert_eq!(fixture.current_token().await.0, first + 1);
    assert!(!fixture.report(first + 1, refreshed.generation).await);
    assert_eq!(fixture.state().await, renewed);
    assert!(fixture.report(first + 1, renewed.generation).await);
}

pub async fn ended_grants_fence_running_refreshes(deps: &Deps) {
    // Disconnect: no revision, nothing usable, and a later consent starts a new usable range.
    let fixture = Fixture::granted(deps).await;
    let (first, _) = fixture.current_token().await;
    let claim = fixture.claim_current().await;
    let consent = fixture.claim_consent().await.unwrap();
    let before = fixture.changes().await;
    assert!(fixture.disconnect().await);
    assert_eq!(fixture.changes().await, before + 1);
    assert!(!fixture.publish(claim, "late", "late").await);
    assert!(!fixture.complete(consent, "late", "late").await);
    let state = fixture.state().await;
    assert_eq!(state.status, OAuthSecretStatus::Disconnected);
    assert_eq!(state.usable_from_revision, None);
    assert!(!fixture.report(first, state.generation).await);
    assert_eq!(fixture.state().await, state);
    assert_eq!(fixture.current_token().await, (first, "access-0".into()));
    assert!(fixture.consent("access-1", "refresh-1").await);
    assert_eq!(fixture.state().await.usable_from_revision, Some(first + 1));

    // Redefinition: a pending revision, and the old definition cannot start a consent.
    let old = fixture.state().await;
    let claim = fixture.claim_current().await;
    let revision = fixture.next_revision(fixture.current().await);
    signalled(
        deps.oauth_secret_repo
            .redefine(revision, definition("second"))
            .await
            .unwrap(),
    );
    assert!(!fixture.publish(claim, "late", "late").await);
    let current = fixture.current().await;
    assert_eq!(current.revision_id, first + 2);
    assert_eq!(
        current.agent_secret_revision_data.value(),
        &AgentSecretRevisionData::OAuthPending
    );
    let state = fixture.state().await;
    assert_eq!(state.status, OAuthSecretStatus::PendingConsent);
    assert_eq!(state.definition, definition("second"));
    assert_eq!(state.usable_from_revision, None);
    let minute = SignedDuration::from_mins(1);
    assert!(!fixture.begin(old.definition_id, b"old", minute).await);

    // A consent that completes during a refresh wins over it.
    let fixture = Fixture::granted(deps).await;
    let (first, _) = fixture.current_token().await;
    let claim = fixture.claim_current().await;
    assert!(fixture.consent("access-1", "refresh-1").await);
    assert!(!fixture.publish(claim, "late", "late").await);
    assert!(!fixture.fail(claim).await);
    assert_eq!(
        fixture.current_token().await,
        (first + 1, "access-1".into())
    );
    let (_, refresh) = fixture
        .claim(fixture.state().await.generation)
        .await
        .unwrap();
    assert_eq!(refresh.as_deref(), Some("refresh-1"));
}

pub async fn refresh_races_with_secret_changes(deps: &Deps) {
    for _ in 0..10 {
        let fixture = Fixture::granted(deps).await;
        let (first, _) = fixture.current_token().await;
        let claim = fixture.claim_current().await;
        let destination: SecretDestination = "https://b.example.com".parse().unwrap();
        let mut edit = fixture.next_revision(fixture.current().await);
        edit.destinations = AgentSecretDestinations::Set(vec![destination.clone()]);
        let (published, edited) = tokio::join!(
            fixture.publish(claim, "access-1", "refresh-1"),
            deps.agent_secret_repo.update(edit)
        );
        assert!(published, "an edit must not lose a rotated refresh token");
        let expected = match edited {
            Ok(edited) => {
                let _ = signalled(edited);
                (first + 2, vec![destination])
            }
            Err(AgentSecretRepoError::ConcurrentModification) => {
                (first + 1, vec![DESTINATION.parse().unwrap()])
            }
            Err(error) => panic!("unexpected edit failure: {error}"),
        };
        let current = fixture.current().await;
        assert_eq!(
            (current.revision_id, current.destinations),
            (expected.0, AgentSecretDestinations::Set(expected.1))
        );
        assert_eq!(fixture.current_token().await.1, "access-1");
    }

    for _ in 0..10 {
        let fixture = Fixture::granted(deps).await;
        let (first, _) = fixture.current_token().await;
        let claim = fixture.claim_current().await;
        let consent = fixture.claim_consent().await.unwrap();
        let (published, completed) = tokio::join!(
            fixture.publish(claim, "refreshed", "refresh-1"),
            fixture.complete(consent, "consented", "refresh-2")
        );
        assert!(completed);
        let expected = (first + 1 + i64::from(published), "consented".to_string());
        assert_eq!(fixture.current_token().await, expected);
        let (_, refresh) = fixture
            .claim(fixture.state().await.generation)
            .await
            .unwrap();
        assert_eq!(refresh.as_deref(), Some("refresh-2"));
    }

    for _ in 0..10 {
        let fixture = Fixture::granted(deps).await;
        let (first, _) = fixture.current_token().await;
        let claim = fixture.claim_current().await;
        let definition_id = fixture.state().await.definition_id;
        let deletion = AgentSecretRevisionRecord {
            revision_id: first + 1,
            agent_secret_revision_data: Blob::new(AgentSecretRevisionData::Value(None)),
            audit: DeletableRevisionAuditFields::deletion(fixture.owner),
            ..fixture.current().await
        };
        let state = fixture.id.as_bytes();
        let (published, deleted, _) = tokio::join!(
            fixture.publish(claim, "access-1", "refresh-1"),
            deps.agent_secret_repo.delete(deletion),
            fixture.begin(definition_id, state, SignedDuration::from_mins(5))
        );
        // The delete expects the revision before the save, so exactly one of the two wins.
        assert_eq!(published, deleted.is_err());
        match deleted {
            Ok(deleted) => {
                let _ = signalled(deleted);
                assert!(!fixture.holds_consent().await);
                assert_eq!(
                    fixture.state().await.status,
                    OAuthSecretStatus::Disconnected
                );
                assert_eq!(fixture.revision_payloads().await.len(), 3);
            }
            Err(AgentSecretRepoError::ConcurrentModification) => {
                assert_eq!(fixture.current_token().await.1, "access-1");
            }
            Err(error) => panic!("unexpected delete failure: {error}"),
        }
    }
}

pub async fn redefinition_races_with_ended_grants(deps: &Deps) {
    for round in 0..20 {
        let fixture = Fixture::granted(deps).await;
        let claim = fixture.claim_current().await;
        let revision = fixture.next_revision(fixture.current().await);
        let redefine = async {
            let repo = &deps.oauth_secret_repo;
            let _ = signalled(repo.redefine(revision, definition("second")).await.unwrap());
        };
        let end = async {
            if round % 2 == 0 {
                assert!(fixture.disconnect().await);
            } else {
                fixture.fail(claim).await;
            }
        };
        tokio::join!(redefine, end);
        let state = fixture.state().await;
        assert_eq!(state.definition, definition("second"));
        assert_eq!(state.usable_from_revision, None);
        if round % 2 == 1 {
            assert_eq!(state.status, OAuthSecretStatus::PendingConsent);
        }
    }
}

pub async fn secret_reads_carry_the_oauth_state(deps: &Deps) {
    let fixture = Fixture::new(deps).await;
    let environment_id = fixture.env.revision.environment_id;
    let read = async || -> AgentSecret {
        let repo = &deps.agent_secret_repo;
        let by_id = repo.get_by_id(fixture.id).await.unwrap().unwrap();
        let by_id: AgentSecret = by_id.agent_secret.try_into().unwrap();
        let listed = repo.get_for_environment(environment_id).await.unwrap();
        let [listed] = <[_; 1]>::try_from(listed).unwrap();
        let listed: AgentSecret = listed.try_into().unwrap();
        let by_path = repo.get_for_environment_and_path(environment_id, vec!["oauth".into()]);
        let by_path: AgentSecret = by_path.await.unwrap().unwrap().try_into().unwrap();
        for other in [&listed, &by_path] {
            assert_eq!(by_id.oauth, other.oauth);
            assert_eq!(by_id.secret_value, other.secret_value);
        }
        by_id
    };
    let pending = read().await;
    assert_eq!(pending.secret_value, None);
    let oauth = pending.oauth.unwrap();
    assert_eq!(oauth.definition, definition("first"));
    assert_eq!(oauth.status, OAuthSecretStatus::PendingConsent);
    assert_eq!(oauth.access_expires_at, None);

    assert!(fixture.consent("access-0", "refresh-0").await);
    let granted = read().await;
    let access = Some(SchemaValue::String("access-0".into()));
    assert_eq!(granted.secret_value, access);
    let state = granted.oauth.clone().unwrap();
    assert_eq!(state.status, OAuthSecretStatus::Granted);
    assert_eq!(
        state.access_expires_at,
        fixture.state().await.access_expires_at
    );

    // An edit through the model keeps the access token typed.
    let first = granted.revision;
    let edit = AgentSecret {
        revision: granted.revision.next().unwrap(),
        ..granted
    };
    let audit = DeletableRevisionAuditFields::new(fixture.owner);
    let edit = AgentSecretRevisionRecord::from_model(edit, audit).unwrap();
    let edited = signalled(deps.agent_secret_repo.update(edit).await.unwrap());
    assert_eq!(
        edited.revision.agent_secret_revision_data.value(),
        &AgentSecretRevisionData::OAuthToken("access-0".into())
    );
    let edited: AgentSecret = edited.try_into().unwrap();
    assert_eq!(edited.oauth.as_ref(), Some(&state));

    // An older revision carries its own value and the state of the secret now.
    let read_first = async |mode| -> Option<AgentSecret> {
        let read = deps
            .agent_secret_repo
            .get_revision(
                environment_id,
                &AgentSecretOwner::Environment,
                AgentSecretId(fixture.id),
                vec!["oauth".into()],
                AgentSecretRevisionSelector::Fixed(first),
                mode,
            )
            .await
            .unwrap();
        read.map(|read| read.try_into().unwrap())
    };
    for mode in [AgentSecretReadMode::Live, AgentSecretReadMode::Historical] {
        let read = read_first(mode).await.unwrap();
        assert_eq!((read.revision, &read.secret_value), (first, &access));
        assert_eq!(read.oauth.as_ref(), Some(&state));
    }

    // A disconnect ends live use of the older revision, also after a new consent.
    assert!(fixture.disconnect().await);
    for _ in 0..2 {
        assert!(read_first(AgentSecretReadMode::Live).await.is_none());
        let read = read_first(AgentSecretReadMode::Historical).await.unwrap();
        assert_eq!(read.secret_value, access);
        assert!(fixture.consent("access-1", "refresh-1").await);
    }
}

fn secret_service(deps: &Deps) -> AgentSecretService {
    let decisions = match &deps.test_db {
        TestDb::Postgres(pool) => super::test_decisions(pool.clone()),
        TestDb::Sqlite(pool) => super::test_decisions(pool.clone()),
    };
    common::agent_secret_service(deps, &common::environment_service_deps(deps), decisions)
}

fn creation(path: &str, oauth: Option<OAuthDefinition>) -> AgentSecretCreation {
    AgentSecretCreation {
        path: AgentSecretPath(vec![path.into()]),
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: None,
        oauth,
    }
}

fn redefinition(secret: &AgentSecret, definition: OAuthDefinition) -> AgentSecretUpdate {
    AgentSecretUpdate {
        current_revision: secret.revision,
        secret_value: OptionalFieldUpdate::NoChange,
        oauth: Some(definition),
    }
}

pub async fn service_manages_definitions(deps: &Deps) {
    let mut fixture = Fixture::new(deps).await;
    let environment = EnvironmentId(fixture.env.revision.environment_id);
    let service = secret_service(deps);
    let auth = AuthCtx::system();
    let access = SchemaValue::String("mine".into());
    let valid = || OAuthDefinition {
        scopes: vec!["read".into(), "write".into()],
        ..definition("client")
    };

    for invalid in [
        AgentSecretCreation {
            secret_value: Some(access.clone()),
            ..creation("github", Some(valid()))
        },
        AgentSecretCreation {
            secret_type: SchemaGraph::anonymous(SchemaType::bool()),
            ..creation("github", Some(valid()))
        },
        creation(
            "github",
            Some(OAuthDefinition {
                resource: "http://api.example.com".into(),
                ..valid()
            }),
        ),
        creation(
            "github",
            Some(OAuthDefinition {
                authorization_server: "login.example.com".into(),
                ..valid()
            }),
        ),
        creation(
            "github",
            Some(OAuthDefinition {
                client_secret: Some(SecretSelector {
                    path: "not a path".into(),
                }),
                ..valid()
            }),
        ),
        creation(
            "github",
            Some(OAuthDefinition {
                scopes: vec!["read write".into()],
                ..valid()
            }),
        ),
    ] {
        let error = service.create(environment, invalid, vec![], &auth).await;
        assert!(matches!(
            error,
            Err(AgentSecretError::InvalidOAuthSecret(_))
        ));
    }

    let a: SecretDestination = "https://a.example.com".parse().unwrap();
    let b: SecretDestination = "https://b.example.com".parse().unwrap();
    let created = service
        .create(
            environment,
            creation("github", Some(valid())),
            vec![a.clone()],
            &auth,
        )
        .await
        .unwrap();
    assert_eq!(created.secret_value, None);
    let state = created.oauth.as_ref().unwrap();
    assert_eq!(state.status, OAuthSecretStatus::PendingConsent);
    assert_eq!(state.definition, valid());

    fixture.id = created.id.0;
    assert!(fixture.consent("access-0", "refresh-0").await);
    let granted = service.get(created.id, &auth).await.unwrap();
    for secret_value in [
        OptionalFieldUpdate::Set(access.clone()),
        OptionalFieldUpdate::Unset,
    ] {
        let update = AgentSecretUpdate {
            current_revision: granted.revision,
            secret_value,
            oauth: None,
        };
        let error = service.update(created.id, update, None, &auth).await;
        assert!(matches!(
            error,
            Err(AgentSecretError::InvalidOAuthSecret(_))
        ));
    }

    // The order of scopes has no meaning, so this must not end the grant.
    let reordered = OAuthDefinition {
        scopes: vec!["write".into(), "read".into()],
        ..valid()
    };
    let same = service
        .update(created.id, redefinition(&granted, reordered), None, &auth)
        .await
        .unwrap();
    assert_eq!(
        (same.revision, &same.oauth),
        (granted.revision, &granted.oauth)
    );

    let edited = service
        .update_destinations(created.id, granted.revision, vec![b.clone()], &auth)
        .await
        .unwrap();
    assert_eq!(edited.revision, granted.revision.next().unwrap());
    assert_eq!(edited.destinations, std::slice::from_ref(&b));
    assert_eq!(
        edited.secret_value,
        Some(SchemaValue::String("access-0".into()))
    );
    assert_eq!(edited.oauth, granted.oauth);

    let before = fixture.state().await;
    let insecure = OAuthDefinition {
        resource: "http://api.example.com".into(),
        ..valid()
    };
    let joined_scopes = OAuthDefinition {
        scopes: vec!["read write".into()],
        ..valid()
    };
    for invalid in [insecure, joined_scopes] {
        let error = service.update(created.id, redefinition(&edited, invalid), None, &auth);
        assert!(matches!(
            error.await,
            Err(AgentSecretError::InvalidOAuthSecret(_))
        ));
    }
    assert_eq!(before.status, OAuthSecretStatus::Granted);
    assert_eq!(fixture.state().await, before);
    let current = service.get(created.id, &auth).await.unwrap();
    assert_eq!(current.revision, edited.revision);

    let redefined = service
        .update(
            created.id,
            redefinition(&edited, definition("other")),
            Some(vec![a.clone()]),
            &auth,
        )
        .await
        .unwrap();
    assert_eq!(redefined.revision, edited.revision.next().unwrap());
    assert_eq!(redefined.destinations, [a]);
    assert_eq!(redefined.secret_value, None);
    let state = redefined.oauth.unwrap();
    assert_eq!(state.status, OAuthSecretStatus::PendingConsent);
    assert_eq!(state.definition, definition("other"));

    let plain = AgentSecretCreation {
        secret_value: Some(access),
        ..creation("plain", None)
    };
    let plain = service
        .create(environment, plain, vec![], &auth)
        .await
        .unwrap();
    let error = service.update(plain.id, redefinition(&plain, valid()), None, &auth);
    assert!(matches!(
        error.await,
        Err(AgentSecretError::InvalidOAuthSecret(_))
    ));
}

pub async fn client_secret_cycles_are_rejected(deps: &Deps) {
    let fixture = Fixture::new(deps).await;
    let environment = EnvironmentId(fixture.env.revision.environment_id);
    let service = secret_service(deps);
    let auth = AuthCtx::system();
    let with_secret = |path: &str| OAuthDefinition {
        client_secret: Some(SecretSelector { path: path.into() }),
        ..definition("client")
    };
    let create = async |path: &str, client_secret: &str| {
        let creation = creation(path, Some(with_secret(client_secret)));
        service.create(environment, creation, vec![], &auth).await
    };
    let is_cycle = |result: Result<AgentSecret, AgentSecretError>| {
        matches!(result, Err(AgentSecretError::OAuthClientSecretCycle { .. }))
    };

    assert!(is_cycle(create("a", "a").await));
    // A client secret that does not exist yet is accepted, also with a chain behind it.
    let a = create("a", "b").await.unwrap();
    assert!(is_cycle(create("b", "a").await));
    let b = create("b", "c").await.unwrap();
    assert!(is_cycle(create("c", "a").await));
    let plain = AgentSecretCreation {
        secret_value: Some(SchemaValue::String("client secret".into())),
        ..creation("c", None)
    };
    let c = service
        .create(environment, plain, vec![], &auth)
        .await
        .unwrap();
    create("d", "a").await.unwrap();

    let update = async |secret: &AgentSecret, client_secret: &str| {
        let update = redefinition(secret, with_secret(client_secret));
        service.update(secret.id, update, None, &auth).await
    };
    assert!(is_cycle(update(&b, "b").await));
    assert!(is_cycle(update(&b, "d").await));
    assert_eq!(service.get(b.id, &auth).await.unwrap().oauth, b.oauth);
    update(&a, "c").await.unwrap();
    // `a` no longer leads to `b`, so the chain `b`, `d`, `a`, `c` is valid.
    update(&b, "d").await.unwrap();

    // A deleted secret does not take part, and another environment has its own paths.
    service.delete(c.id, c.revision, &auth).await.unwrap();
    assert!(is_cycle(create("c", "b").await));
    let p = create("p", "q").await.unwrap();
    service.delete(p.id, p.revision, &auth).await.unwrap();
    create("q", "p").await.unwrap();
    let other = Fixture::new(deps).await;
    let other = EnvironmentId(other.env.revision.environment_id);
    let elsewhere = creation("c", Some(with_secret("b")));
    service
        .create(other, elsewhere, vec![], &auth)
        .await
        .unwrap();

    for round in 0..10 {
        let (x, y) = (format!("x{round}"), format!("y{round}"));
        let (left, right) = tokio::join!(create(&x, &y), create(&y, &x));
        assert_ne!(left.is_ok(), right.is_ok());
        assert!(is_cycle(if left.is_ok() { right } else { left }));
    }
}

pub async fn deleted_environment_keeps_the_grant(deps: &Deps) {
    let fixture = Fixture::granted(deps).await;
    let (first, _) = fixture.current_token().await;
    let before = fixture.state().await;
    let _ = deps
        .environment_repo
        .delete(EnvironmentRevisionRecord {
            revision_id: fixture.env.revision.revision_id + 1,
            ..fixture.env.revision.clone()
        })
        .await
        .unwrap();
    assert!(fixture.claim(before.generation).await.is_none());
    assert!(!fixture.report(first, before.generation).await);
    assert!(fixture.claim_consent().await.is_none());
    assert_eq!(fixture.state().await, before);
    assert_eq!(fixture.current_token().await.0, first);
    // Without the environment lock, two such writes could form a client secret cycle.
    let current = fixture.current().await;
    let redefined = deps
        .oauth_secret_repo
        .redefine(fixture.next_revision(current), definition("second"))
        .await;
    assert!(matches!(
        redefined,
        Err(AgentSecretRepoError::ConcurrentModification)
    ));
    assert_eq!(fixture.state().await, before);

    fixture.set_environment_deleted(None).await;
    let (claim, refresh) = fixture.claim(before.generation).await.unwrap();
    assert_eq!(refresh.as_deref(), Some("refresh-0"));

    // A refresh that was already sent may still save its result.
    fixture
        .set_environment_deleted(Some(SqlDateTime::now()))
        .await;
    assert!(fixture.publish(claim, "access-1", "refresh-1").await);
    assert_eq!(
        fixture.current_token().await,
        (first + 1, "access-1".into())
    );
}
