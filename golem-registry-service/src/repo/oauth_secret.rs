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

//! The unversioned state of OAuth-backed secrets: definition, consent and refresh token.
//!
//! Access tokens are ordinary revisions in `agent_secret_revisions`. Every transaction that
//! writes both tables or emits a change event locks the secret row first, after the environment
//! row if it needs that lock too. Change events take a
//! global lock, so another order can deadlock.

use super::agent_secret::DbAgentSecretRepo;
use super::environment::DbEnvironmentRepo;
use super::model::agent_secrets::{
    AgentSecretCreationRecord, AgentSecretDestinations, AgentSecretExtRevisionRecord,
    AgentSecretOAuthColumns, AgentSecretRepoError, AgentSecretRevisionData,
    AgentSecretRevisionRecord,
};
use super::model::audit::DeletableRevisionAuditFields;
use super::model::oauth_secret::{
    OAuthSecretConsent, OAuthSecretConsentClaim, OAuthSecretGrant, OAuthSecretRefreshClaim,
    OAuthSecretState, OAuthSecretToken,
};
use super::registry_change::{
    DbRegistryChangeRepo, NewRegistryChangeEvent, RequiresNotificationSignal, RequiresSignalExt,
};
use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::FutureExt;
use golem_common::model::agent_secret::OAuthDefinition;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::repo::{Blob, PoolLabelledTransaction, SqlDateTime};
use indoc::{formatdoc, indoc};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::FromRow;
use sqlx::types::Json;
use std::collections::HashMap;
use uuid::Uuid;

type RepoResult<T> = Result<T, AgentSecretRepoError>;

#[async_trait]
pub trait OAuthSecretRepo: Send + Sync {
    /// Creates a secret whose value is pending consent. Fails when the client secret leads back
    /// to this secret; a client secret that does not exist yet is accepted.
    async fn create(
        &self,
        record: AgentSecretCreationRecord,
        definition: OAuthDefinition,
    ) -> RepoResult<RequiresNotificationSignal<AgentSecretExtRevisionRecord>>;

    /// Replaces the definition, which ends the current grant and any started consent. Checks
    /// the client secret as `create` does.
    async fn redefine(
        &self,
        revision: AgentSecretRevisionRecord,
        definition: OAuthDefinition,
    ) -> RepoResult<RequiresNotificationSignal<AgentSecretExtRevisionRecord>>;

    async fn load(&self, agent_secret_id: Uuid) -> RepoResult<Option<OAuthSecretState>>;

    /// Stores a started consent and replaces an older one. A working grant is not affected.
    /// Returns `false` when the definition changed or the secret is deleted.
    async fn begin_consent(
        &self,
        agent_secret_id: Uuid,
        definition_id: Uuid,
        state_hash: Vec<u8>,
        expires_at: SqlDateTime,
        consent: OAuthSecretConsent,
    ) -> RepoResult<bool>;

    /// Consumes the callback state, so that a callback is exchanged at most once.
    async fn claim_consent(
        &self,
        agent_secret_id: Uuid,
        state_hash: &[u8],
        now: SqlDateTime,
    ) -> RepoResult<Option<OAuthSecretConsentClaim>>;

    /// Replaces the grant and saves the access token as a new revision. Returns `false` when
    /// the consent was superseded or the secret is deleted.
    async fn complete_consent(
        &self,
        agent_secret_id: Uuid,
        consent_id: Uuid,
        grant: OAuthSecretGrant,
        token: OAuthSecretToken,
    ) -> RepoResult<RequiresNotificationSignal<bool>>;

    async fn fail_consent(&self, agent_secret_id: Uuid, consent_id: Uuid) -> RepoResult<bool>;

    /// Takes the refresh token for one refresh. At most one caller succeeds per generation, and
    /// none does while the secret or one of its parents is deleted.
    async fn claim_refresh(
        &self,
        agent_secret_id: Uuid,
        expected_generation: Uuid,
        now: SqlDateTime,
    ) -> RepoResult<Option<OAuthSecretRefreshClaim>>;

    /// Saves a refresh. It makes a revision only when the access token changed. Repeating a
    /// committed save returns `true` without another change. `false` means that the state has
    /// moved on, also after an earlier commit of this save: load it again. A deleted environment
    /// does not block a save, because the server may already have replaced the refresh token.
    async fn publish_refresh(
        &self,
        agent_secret_id: Uuid,
        generation: Uuid,
        grant: OAuthSecretGrant,
        token: OAuthSecretToken,
    ) -> RepoResult<RequiresNotificationSignal<bool>>;

    /// Returns a refresh token that was not sent to the server.
    async fn restore_refresh(&self, agent_secret_id: Uuid, generation: Uuid) -> RepoResult<bool>;

    /// Ends the grant of a refresh that was rejected or whose outcome is unknown.
    async fn fail_refresh(
        &self,
        agent_secret_id: Uuid,
        generation: Uuid,
    ) -> RepoResult<RequiresNotificationSignal<bool>>;

    /// Marks the access token expired when `revision` is current and not yet expired, and
    /// `generation` still is the one that the reported token was read with. A refresh that
    /// returned the same access token changes only the generation. The generation alone is not
    /// enough, because a read of an older revision carries the current one.
    async fn report_unauthorized(
        &self,
        agent_secret_id: Uuid,
        revision: i64,
        generation: Uuid,
        now: SqlDateTime,
    ) -> RepoResult<RequiresNotificationSignal<bool>>;

    /// Removes the grant and any started consent. No existing revision stays usable.
    async fn disconnect(
        &self,
        agent_secret_id: Uuid,
    ) -> RepoResult<RequiresNotificationSignal<bool>>;
}

pub struct DbOAuthSecretRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "oauth-secret";

impl<DBP: Pool> DbOAuthSecretRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }
}

#[derive(FromRow)]
struct StateRow {
    definition_id: Uuid,
    definition: Json<OAuthDefinition>,
    status: String,
    generation: Uuid,
    access_expires_at: Option<SqlDateTime>,
    refresh_claimed_at: Option<SqlDateTime>,
    usable_from_revision: Option<i64>,
}

impl TryFrom<StateRow> for OAuthSecretState {
    type Error = AgentSecretRepoError;

    fn try_from(row: StateRow) -> Result<Self, Self::Error> {
        Ok(Self {
            definition: row.definition.0,
            definition_id: row.definition_id,
            status: row.status.parse().map_err(anyhow::Error::from)?,
            generation: row.generation,
            access_expires_at: row.access_expires_at.map(SqlDateTime::into_utc),
            refresh_claimed_at: row.refresh_claimed_at.map(SqlDateTime::into_utc),
            usable_from_revision: row.usable_from_revision,
        })
    }
}

#[derive(FromRow)]
struct CurrentRevisionRow {
    revision_id: i64,
    agent_secret_revision_data: Blob<AgentSecretRevisionData>,
}

fn encode<T: Serialize>(value: &T) -> RepoResult<Vec<u8>> {
    Ok(serde_json::to_vec(value).map_err(anyhow::Error::from)?)
}

/// The decoding error is dropped, because it can quote the private payload.
fn decode<T: DeserializeOwned>(value: &[u8]) -> RepoResult<T> {
    serde_json::from_slice(value)
        .map_err(|_| anyhow::anyhow!("invalid private OAuth payload").into())
}

/// The secret and all its parents exist.
const LIVE_SECRET: &str = indoc! {"
    EXISTS (
        SELECT 1 FROM agent_secrets sec
        JOIN environments e ON e.environment_id = sec.environment_id
        JOIN applications ap ON ap.application_id = e.application_id
        JOIN accounts a ON a.account_id = ap.account_id
        WHERE sec.agent_secret_id = agent_secret_oauth.agent_secret_id
            AND sec.deleted_at IS NULL AND e.deleted_at IS NULL
            AND ap.deleted_at IS NULL AND a.deleted_at IS NULL
    )
"};

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
impl DbOAuthSecretRepo<PostgresPool> {
    /// Ends the grant and the consent of a deleted secret. The new generation fences a refresh
    /// that is still running.
    pub(crate) async fn clear_within_transaction(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        agent_secret_id: Uuid,
    ) -> RepoResult<bool> {
        let cleared = tx
            .fetch_optional(
                sqlx::query(indoc! {"
                    UPDATE agent_secret_oauth
                    SET status = 'disconnected', generation = $2, grant_secrets = NULL,
                        access_expires_at = NULL, refresh_claimed_at = NULL,
                        usable_from_revision = NULL, consent_id = NULL,
                        consent_state_hash = NULL, consent_expires_at = NULL,
                        consent_secrets = NULL
                    WHERE agent_secret_id = $1
                    RETURNING agent_secret_id
                "})
                .bind(agent_secret_id)
                .bind(Uuid::new_v4()),
            )
            .await?;
        Ok(cleared.is_some())
    }

    pub(crate) async fn columns_in_tx(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        agent_secret_id: Uuid,
    ) -> RepoResult<AgentSecretOAuthColumns> {
        let columns: Option<AgentSecretOAuthColumns> = tx
            .fetch_optional_as(
                sqlx::query_as(indoc! {"
                    SELECT definition AS oauth_definition, status AS oauth_status,
                        generation AS oauth_generation,
                        access_expires_at AS oauth_access_expires_at
                    FROM agent_secret_oauth WHERE agent_secret_id = $1
                "})
                .bind(agent_secret_id),
            )
            .await?;
        Ok(columns.unwrap_or_default())
    }

    /// Rejects a definition whose client secret leads back to the secret itself. The lock on
    /// the environment stops two concurrent writes from each missing the other's definition.
    async fn reject_client_secret_cycle(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        environment_id: Uuid,
        path: &[String],
        definition: &OAuthDefinition,
    ) -> RepoResult<()> {
        if !DbEnvironmentRepo::<PostgresPool>::lock_in_tx(tx, environment_id).await? {
            return Err(AgentSecretRepoError::ConcurrentModification);
        }
        let stored: Vec<(Json<Vec<String>>, Json<OAuthDefinition>)> = tx
            .fetch_all_as(
                sqlx::query_as(indoc! {"
                    SELECT sec.path, oa.definition
                    FROM agent_secret_oauth oa
                    JOIN agent_secrets sec ON sec.agent_secret_id = oa.agent_secret_id
                    WHERE sec.environment_id = $1 AND sec.deleted_at IS NULL
                        AND sec.owner_kind = 'environment'
                "})
                .bind(environment_id),
            )
            .await?;
        let stored: HashMap<Vec<String>, OAuthDefinition> = stored
            .into_iter()
            .map(|(path, definition)| (path.0, definition.0))
            .collect();
        // The stored definitions have no cycle, so the walk ends unless it reaches `path`.
        let mut definition = Some(definition);
        while let Some(current) = definition {
            let next = current.client_secret_path().map_err(anyhow::Error::msg)?;
            if next.as_ref().is_some_and(|next| next.0 == path) {
                return Err(AgentSecretRepoError::OAuthClientSecretCycle);
            }
            definition = next.and_then(|next| stored.get(&next.0));
        }
        Ok(())
    }

    async fn current_revision(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        agent_secret_id: Uuid,
    ) -> RepoResult<CurrentRevisionRow> {
        Ok(tx
            .fetch_one_as(
                sqlx::query_as(indoc! {"
                    SELECT cur.revision_id, cur.agent_secret_revision_data
                    FROM agent_secrets sec
                    JOIN agent_secret_revisions cur
                        ON cur.agent_secret_id = sec.agent_secret_id
                        AND cur.revision_id = sec.current_revision_id
                    WHERE sec.agent_secret_id = $1
                "})
                .bind(agent_secret_id),
            )
            .await?)
    }

    async fn insert_token(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        agent_secret_id: Uuid,
        revision_id: i64,
        access_token: String,
        actor: Uuid,
    ) -> RepoResult<()> {
        DbAgentSecretRepo::<PostgresPool>::update_within_transaction(
            tx,
            AgentSecretRevisionRecord {
                agent_secret_id,
                revision_id,
                agent_secret_revision_data: Blob::new(AgentSecretRevisionData::OAuthToken(
                    access_token,
                )),
                destinations: AgentSecretDestinations::Copy,
                audit: DeletableRevisionAuditFields::new(actor),
            },
        )
        .await?;
        Ok(())
    }

    async fn emit_changed(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        agent_secret_id: Uuid,
    ) -> RepoResult<()> {
        let (environment_id,): (Uuid,) = tx
            .fetch_one_as(
                sqlx::query_as(
                    "SELECT environment_id FROM agent_secrets WHERE agent_secret_id = $1",
                )
                .bind(agent_secret_id),
            )
            .await?;
        DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
            tx,
            &NewRegistryChangeEvent::agent_secret_changed(environment_id),
        )
        .await?;
        Ok(())
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl OAuthSecretRepo for DbOAuthSecretRepo<PostgresPool> {
    async fn create(
        &self,
        mut record: AgentSecretCreationRecord,
        definition: OAuthDefinition,
    ) -> RepoResult<RequiresNotificationSignal<AgentSecretExtRevisionRecord>> {
        record.revision.agent_secret_revision_data =
            Blob::new(AgentSecretRevisionData::OAuthPending);
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "create", |tx| {
                async move {
                    Self::reject_client_secret_cycle(
                        tx,
                        record.environment_id,
                        &record.path.0,
                        &definition,
                    )
                    .await?;
                    let mut secret =
                        DbAgentSecretRepo::<PostgresPool>::create_within_transaction(tx, record)
                            .await?;
                    tx.execute(
                        sqlx::query(indoc! {"
                            INSERT INTO agent_secret_oauth
                                (agent_secret_id, definition_id, definition, status, generation)
                            VALUES ($1, $2, $3, 'pending-consent', $4)
                        "})
                        .bind(secret.revision.agent_secret_id)
                        .bind(Uuid::new_v4())
                        .bind(Json(definition))
                        .bind(Uuid::new_v4()),
                    )
                    .await?;
                    secret.oauth = Self::columns_in_tx(tx, secret.revision.agent_secret_id).await?;
                    Ok(secret)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn redefine(
        &self,
        mut revision: AgentSecretRevisionRecord,
        definition: OAuthDefinition,
    ) -> RepoResult<RequiresNotificationSignal<AgentSecretExtRevisionRecord>> {
        revision.agent_secret_revision_data = Blob::new(AgentSecretRevisionData::OAuthPending);
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "redefine", |tx| {
                async move {
                    let (environment_id, path): (Uuid, Json<Vec<String>>) = tx
                        .fetch_one_as(
                            sqlx::query_as(
                                "SELECT environment_id, path FROM agent_secrets WHERE agent_secret_id = $1",
                            )
                            .bind(revision.agent_secret_id),
                        )
                        .await?;
                    Self::reject_client_secret_cycle(tx, environment_id, &path.0, &definition)
                        .await?;
                    let mut secret =
                        DbAgentSecretRepo::<PostgresPool>::update_within_transaction(tx, revision)
                            .await?;
                    let id = secret.revision.agent_secret_id;
                    if !Self::clear_within_transaction(tx, id).await? {
                        return Err(anyhow::anyhow!("secret has no OAuth definition").into());
                    }
                    tx.execute(
                        sqlx::query(indoc! {"
                            UPDATE agent_secret_oauth
                            SET definition_id = $2, definition = $3, status = 'pending-consent'
                            WHERE agent_secret_id = $1
                        "})
                        .bind(id)
                        .bind(Uuid::new_v4())
                        .bind(Json(definition)),
                    )
                    .await?;
                    secret.oauth = Self::columns_in_tx(tx, id).await?;
                    Ok(secret)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn load(&self, agent_secret_id: Uuid) -> RepoResult<Option<OAuthSecretState>> {
        let row: Option<StateRow> = self
            .db_pool
            .with_ro(METRICS_SVC_NAME, "load")
            .fetch_optional_as(
                sqlx::query_as(indoc! {"
                    SELECT definition_id, definition, status, generation, access_expires_at,
                        refresh_claimed_at, usable_from_revision
                    FROM agent_secret_oauth WHERE agent_secret_id = $1
                "})
                .bind(agent_secret_id),
            )
            .await?;
        row.map(TryInto::try_into).transpose()
    }

    async fn begin_consent(
        &self,
        agent_secret_id: Uuid,
        definition_id: Uuid,
        state_hash: Vec<u8>,
        expires_at: SqlDateTime,
        consent: OAuthSecretConsent,
    ) -> RepoResult<bool> {
        let consent = encode(&consent)?;
        let sql = formatdoc! {"
            UPDATE agent_secret_oauth
            SET consent_id = $3, consent_state_hash = $4, consent_expires_at = $5,
                consent_secrets = $6
            WHERE agent_secret_id = $1 AND definition_id = $2 AND {LIVE_SECRET}
            RETURNING agent_secret_id
        "};
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "begin_consent", |tx| {
                async move {
                    // Waits for a concurrent delete, which the check in the update would miss.
                    DbAgentSecretRepo::<PostgresPool>::lock_in_tx(tx, agent_secret_id).await?;
                    let started = tx
                        .fetch_optional(
                            sqlx::query(&sql)
                                .bind(agent_secret_id)
                                .bind(definition_id)
                                .bind(Uuid::new_v4())
                                .bind(state_hash)
                                .bind(expires_at)
                                .bind(consent),
                        )
                        .await?;
                    Ok(started.is_some())
                }
                .boxed()
            })
            .await
    }

    async fn claim_consent(
        &self,
        agent_secret_id: Uuid,
        state_hash: &[u8],
        now: SqlDateTime,
    ) -> RepoResult<Option<OAuthSecretConsentClaim>> {
        let sql = formatdoc! {"
            UPDATE agent_secret_oauth SET consent_state_hash = NULL
            WHERE agent_secret_id = $1 AND consent_state_hash = $2 AND consent_expires_at > $3
                AND {LIVE_SECRET}
            RETURNING consent_id, consent_secrets
        "};
        let row: Option<(Uuid, Vec<u8>)> = self
            .db_pool
            .with_rw(METRICS_SVC_NAME, "claim_consent")
            .fetch_optional_as(
                sqlx::query_as(&sql)
                    .bind(agent_secret_id)
                    .bind(state_hash)
                    .bind(now),
            )
            .await?;
        row.map(|(consent_id, consent)| {
            Ok(OAuthSecretConsentClaim {
                consent_id,
                consent: decode(&consent)?,
            })
        })
        .transpose()
    }

    async fn complete_consent(
        &self,
        agent_secret_id: Uuid,
        consent_id: Uuid,
        grant: OAuthSecretGrant,
        token: OAuthSecretToken,
    ) -> RepoResult<RequiresNotificationSignal<bool>> {
        let actor = grant.authorized_by;
        let grant = encode(&grant)?;
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "complete_consent", |tx| {
                async move {
                    DbAgentSecretRepo::<PostgresPool>::lock_in_tx(tx, agent_secret_id).await?;
                    let revision_id = Self::current_revision(tx, agent_secret_id)
                        .await?
                        .revision_id
                        + 1;
                    let sql = formatdoc! {"
                        UPDATE agent_secret_oauth
                        SET status = 'granted', generation = $3, grant_secrets = $4,
                            access_expires_at = $5, refresh_claimed_at = NULL,
                            usable_from_revision = COALESCE(usable_from_revision, $6),
                            consent_id = NULL, consent_state_hash = NULL,
                            consent_expires_at = NULL, consent_secrets = NULL
                        WHERE agent_secret_id = $1 AND consent_id = $2
                            AND consent_state_hash IS NULL AND {LIVE_SECRET}
                        RETURNING agent_secret_id
                    "};
                    let completed = tx
                        .fetch_optional(
                            sqlx::query(&sql)
                                .bind(agent_secret_id)
                                .bind(consent_id)
                                .bind(Uuid::new_v4())
                                .bind(grant)
                                .bind(token.expires_at.map(SqlDateTime::from))
                                .bind(revision_id),
                        )
                        .await?;
                    if completed.is_none() {
                        return Ok(false);
                    }
                    Self::insert_token(tx, agent_secret_id, revision_id, token.access_token, actor)
                        .await?;
                    Ok(true)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn fail_consent(&self, agent_secret_id: Uuid, consent_id: Uuid) -> RepoResult<bool> {
        let failed = self
            .db_pool
            .with_rw(METRICS_SVC_NAME, "fail_consent")
            .fetch_optional(
                sqlx::query(indoc! {"
                    UPDATE agent_secret_oauth
                    SET consent_id = NULL, consent_state_hash = NULL, consent_expires_at = NULL,
                        consent_secrets = NULL
                    WHERE agent_secret_id = $1 AND consent_id = $2
                    RETURNING agent_secret_id
                "})
                .bind(agent_secret_id)
                .bind(consent_id),
            )
            .await?;
        Ok(failed.is_some())
    }

    async fn claim_refresh(
        &self,
        agent_secret_id: Uuid,
        expected_generation: Uuid,
        now: SqlDateTime,
    ) -> RepoResult<Option<OAuthSecretRefreshClaim>> {
        let sql = formatdoc! {"
            UPDATE agent_secret_oauth
            SET status = 'refreshing', generation = $3, refresh_claimed_at = $4
            WHERE agent_secret_id = $1 AND generation = $2 AND status = 'granted'
                AND {LIVE_SECRET}
            RETURNING generation, grant_secrets
        "};
        let row: Option<(Uuid, Vec<u8>)> = self
            .db_pool
            .with_rw(METRICS_SVC_NAME, "claim_refresh")
            .fetch_optional_as(
                sqlx::query_as(&sql)
                    .bind(agent_secret_id)
                    .bind(expected_generation)
                    .bind(Uuid::new_v4())
                    .bind(now),
            )
            .await?;
        row.map(|(generation, grant)| {
            Ok(OAuthSecretRefreshClaim {
                generation,
                grant: decode(&grant)?,
            })
        })
        .transpose()
    }

    async fn publish_refresh(
        &self,
        agent_secret_id: Uuid,
        generation: Uuid,
        grant: OAuthSecretGrant,
        token: OAuthSecretToken,
    ) -> RepoResult<RequiresNotificationSignal<bool>> {
        let actor = grant.authorized_by;
        let grant = encode(&grant)?;
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "publish_refresh", |tx| {
                async move {
                    DbAgentSecretRepo::<PostgresPool>::lock_in_tx(tx, agent_secret_id).await?;
                    let published = tx
                        .fetch_optional(
                            sqlx::query(indoc! {"
                                UPDATE agent_secret_oauth
                                SET status = 'granted', grant_secrets = $3,
                                    access_expires_at = $4, refresh_claimed_at = NULL
                                WHERE agent_secret_id = $1 AND generation = $2
                                    AND status = 'refreshing'
                                RETURNING agent_secret_id
                            "})
                            .bind(agent_secret_id)
                            .bind(generation)
                            .bind(grant)
                            .bind(token.expires_at.map(SqlDateTime::from)),
                        )
                        .await?;
                    if published.is_none() {
                        // Only this claim's own save leaves its generation granted.
                        let already_saved = tx
                            .fetch_optional(
                                sqlx::query(indoc! {"
                                    SELECT agent_secret_id FROM agent_secret_oauth
                                    WHERE agent_secret_id = $1 AND generation = $2
                                        AND status = 'granted'
                                "})
                                .bind(agent_secret_id)
                                .bind(generation),
                            )
                            .await?;
                        return Ok(already_saved.is_some());
                    }
                    let current = Self::current_revision(tx, agent_secret_id).await?;
                    let unchanged = matches!(
                        current.agent_secret_revision_data.value(),
                        AgentSecretRevisionData::OAuthToken(access) if *access == token.access_token
                    );
                    if unchanged {
                        // Readers cache the expiry, which changed without a revision.
                        Self::emit_changed(tx, agent_secret_id).await?;
                    } else {
                        Self::insert_token(
                            tx,
                            agent_secret_id,
                            current.revision_id + 1,
                            token.access_token,
                            actor,
                        )
                        .await?;
                    }
                    Ok(true)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn restore_refresh(&self, agent_secret_id: Uuid, generation: Uuid) -> RepoResult<bool> {
        let restored = self
            .db_pool
            .with_rw(METRICS_SVC_NAME, "restore_refresh")
            .fetch_optional(
                sqlx::query(indoc! {"
                    UPDATE agent_secret_oauth
                    SET status = 'granted', generation = $3, refresh_claimed_at = NULL
                    WHERE agent_secret_id = $1 AND generation = $2 AND status = 'refreshing'
                    RETURNING agent_secret_id
                "})
                .bind(agent_secret_id)
                .bind(generation)
                .bind(Uuid::new_v4()),
            )
            .await?;
        Ok(restored.is_some())
    }

    async fn fail_refresh(
        &self,
        agent_secret_id: Uuid,
        generation: Uuid,
    ) -> RepoResult<RequiresNotificationSignal<bool>> {
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "fail_refresh", |tx| {
                async move {
                    DbAgentSecretRepo::<PostgresPool>::lock_in_tx(tx, agent_secret_id).await?;
                    let failed = tx
                        .fetch_optional(
                            sqlx::query(indoc! {"
                                UPDATE agent_secret_oauth
                                SET status = 'reauthorization-required', grant_secrets = NULL,
                                    access_expires_at = NULL, refresh_claimed_at = NULL
                                WHERE agent_secret_id = $1 AND generation = $2
                                    AND status = 'refreshing'
                                RETURNING agent_secret_id
                            "})
                            .bind(agent_secret_id)
                            .bind(generation),
                        )
                        .await?
                        .is_some();
                    if failed {
                        Self::emit_changed(tx, agent_secret_id).await?;
                    }
                    Ok(failed)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn report_unauthorized(
        &self,
        agent_secret_id: Uuid,
        revision: i64,
        generation: Uuid,
        now: SqlDateTime,
    ) -> RepoResult<RequiresNotificationSignal<bool>> {
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "report_unauthorized", |tx| {
                async move {
                    let sql = formatdoc! {"
                        UPDATE agent_secret_oauth SET generation = $3, access_expires_at = $4
                        WHERE agent_secret_id = $1 AND generation = $5 AND status = 'granted'
                            AND (access_expires_at IS NULL OR access_expires_at > $4)
                            AND EXISTS (
                                SELECT 1 FROM agent_secrets cur
                                WHERE cur.agent_secret_id = agent_secret_oauth.agent_secret_id
                                    AND cur.current_revision_id = $2
                            )
                            AND {LIVE_SECRET}
                        RETURNING agent_secret_id
                    "};
                    // The lock keeps the current revision fixed between the check and the write.
                    DbAgentSecretRepo::<PostgresPool>::lock_in_tx(tx, agent_secret_id).await?;
                    let expired = tx
                        .fetch_optional(
                            sqlx::query(&sql)
                                .bind(agent_secret_id)
                                .bind(revision)
                                .bind(Uuid::new_v4())
                                .bind(now)
                                .bind(generation),
                        )
                        .await?
                        .is_some();
                    if expired {
                        Self::emit_changed(tx, agent_secret_id).await?;
                    }
                    Ok(expired)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn disconnect(
        &self,
        agent_secret_id: Uuid,
    ) -> RepoResult<RequiresNotificationSignal<bool>> {
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "disconnect", |tx| {
                async move {
                    DbAgentSecretRepo::<PostgresPool>::lock_in_tx(tx, agent_secret_id).await?;
                    let disconnected = Self::clear_within_transaction(tx, agent_secret_id).await?;
                    if disconnected {
                        Self::emit_changed(tx, agent_secret_id).await?;
                    }
                    Ok(disconnected)
                }
                .boxed()
            })
            .await
            .map(RequiresSignalExt::requires_notification_signal)
    }
}
