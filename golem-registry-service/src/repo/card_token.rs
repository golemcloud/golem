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

//! The card tokens of the 2.0 card model. A row holds the hash of the token value and never the
//! value. Every read is by token ID, by value hash or by card ID, and a revocation sets one
//! tombstone and deletes nothing. The token of a lent child also keeps the complete child card,
//! because the registry holds no record of that card.

use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use golem_common::base_model::authority::{CardTokenId, SessionRef};
use golem_common::base_model::caller::Pair;
use golem_common::base_model::card::v2::{Card, CardId, InvocationWallet, SourceNetwork, Token};
use golem_common::error_forwarding;
use golem_common::model::Timestamp;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::repo::{Blob, RepoError, RepoResult, ResultExt, SqlDateTime};
use indoc::indoc;
use sha2::{Digest, Sha256};
use tracing::{Instrument, info_span};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum CardTokenRepoError {
    #[error("Card token {0} or its value hash already exists")]
    TokenAlreadyExists(CardTokenId),
    #[error("Card token {0} has an invalid lent child copy: {1}")]
    InvalidLentChild(CardTokenId, &'static str),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(CardTokenRepoError, RepoError);

/// A token and, for a lent child, the complete child card. A lent child's token needs the copy,
/// whose ID is the token's card ID and which an invocation wallet of the invocation of that ID
/// accepts as its child: bound and confined to that invocation. No other token has a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardTokenRecord {
    token: Token,
    lent_child: Option<Card>,
}

impl CardTokenRecord {
    pub fn new(token: Token, lent_child: Option<Card>) -> Result<Self, CardTokenRepoError> {
        let refusal = match (&token.card, &lent_child) {
            (CardId::Lent { invocation, .. }, Some(child)) => {
                if child.id != token.card {
                    Some("the copy has another card ID")
                } else if InvocationWallet::new(
                    invocation.clone(),
                    Some(child.clone()),
                    Vec::new(),
                    Vec::new(),
                )
                .is_err()
                {
                    Some("the copy is not bound and confined to the invocation of its ID")
                } else {
                    None
                }
            }
            (CardId::Lent { .. }, None) => Some("the token of a lent child needs the copy"),
            (_, Some(_)) => Some("only the token of a lent child has a copy"),
            (_, None) => None,
        };
        match refusal {
            Some(reason) => Err(CardTokenRepoError::InvalidLentChild(token.id, reason)),
            None => Ok(Self { token, lent_child }),
        }
    }

    pub fn token(&self) -> &Token {
        &self.token
    }

    pub fn lent_child(&self) -> Option<&Card> {
        self.lent_child.as_ref()
    }
}

/// What a listing shows of a token: everything but the value hash and the lent child copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardTokenMetadata {
    pub id: CardTokenId,
    pub card: CardId,
    pub maker: Option<Pair>,
    pub expires_at: Option<Timestamp>,
    pub source_networks: Vec<SourceNetwork>,
    pub session: Option<SessionRef>,
    pub revoked_at: Option<Timestamp>,
}

#[derive(sqlx::FromRow)]
struct MetadataRow {
    token_id: Uuid,
    card_id: String,
    maker_issuer: Option<String>,
    maker_subject: Option<String>,
    expires_at: Option<SqlDateTime>,
    source_networks: Blob<Vec<SourceNetwork>>,
    session: Option<String>,
    revoked_at: Option<SqlDateTime>,
}

#[derive(sqlx::FromRow)]
struct TokenRow {
    value_hash: Vec<u8>,
    lent_child: Option<Blob<Card>>,
    #[sqlx(flatten)]
    metadata: MetadataRow,
}

impl TryFrom<MetadataRow> for CardTokenMetadata {
    type Error = RepoError;

    fn try_from(row: MetadataRow) -> Result<Self, Self::Error> {
        let card = row.card_id.parse().map_err(|error| {
            RepoError::InternalError(anyhow::anyhow!(
                "invalid card ID {} of card token {}: {error}",
                row.card_id,
                row.token_id
            ))
        })?;
        let maker = match (row.maker_issuer, row.maker_subject) {
            (Some(issuer), Some(subject)) => Some(Pair::new(issuer, subject)),
            (None, None) => None,
            _ => {
                return Err(RepoError::InternalError(anyhow::anyhow!(
                    "card token {} has half a maker",
                    row.token_id
                )));
            }
        };
        Ok(Self {
            id: CardTokenId(row.token_id),
            card,
            maker,
            expires_at: row.expires_at.map(timestamp),
            source_networks: row.source_networks.into_value(),
            session: row.session.map(SessionRef),
            revoked_at: row.revoked_at.map(timestamp),
        })
    }
}

impl TryFrom<TokenRow> for CardTokenRecord {
    type Error = RepoError;

    fn try_from(row: TokenRow) -> Result<Self, Self::Error> {
        let value_hash: [u8; 32] = row.value_hash.try_into().map_err(|hash: Vec<u8>| {
            RepoError::InternalError(anyhow::anyhow!(
                "card token {} has a value hash of {} bytes",
                row.metadata.token_id,
                hash.len()
            ))
        })?;
        let metadata = CardTokenMetadata::try_from(row.metadata)?;
        let token = Token {
            id: metadata.id,
            value_hash,
            card: metadata.card,
            maker: metadata.maker,
            expires_at: metadata.expires_at,
            source_networks: metadata.source_networks,
            session: metadata.session,
            revoked_at: metadata.revoked_at,
        };
        Self::new(token, row.lent_child.map(Blob::into_value))
            .map_err(|error| RepoError::InternalError(error.into()))
    }
}

fn timestamp(value: SqlDateTime) -> Timestamp {
    Timestamp::from(value.as_utc().as_millisecond() as u64)
}

/// The fixed-width index key of a card ID, whose text has no size limit: its SHA-256.
fn card_key(card: &CardId) -> (Vec<u8>, String) {
    let text = card.to_string();
    (Sha256::digest(text.as_bytes()).to_vec(), text)
}

pub(crate) fn sql_date_time(timestamp: Timestamp) -> Result<SqlDateTime, anyhow::Error> {
    let utc = jiff::Timestamp::from_millisecond(timestamp.to_millis() as i64)?;
    Ok(SqlDateTime::new(utc))
}

#[async_trait]
pub trait CardTokenRepo: Send + Sync {
    /// Writes a new token. A token ID or a value hash that already exists fails the write.
    async fn insert(&self, record: &CardTokenRecord) -> Result<(), CardTokenRepoError>;

    async fn get(&self, id: CardTokenId) -> RepoResult<Option<CardTokenRecord>>;

    async fn get_by_value_hash(&self, value_hash: &[u8; 32])
    -> RepoResult<Option<CardTokenRecord>>;

    /// The tokens of one card, revoked and expired tokens included, ordered by token ID.
    async fn list_by_card(&self, card: &CardId) -> RepoResult<Vec<CardTokenMetadata>>;

    /// Writes the tombstone of a live token, and returns whether the token was live before. A
    /// revoked token keeps its first tombstone.
    async fn revoke(&self, id: CardTokenId, revoked_at: &SqlDateTime) -> RepoResult<bool>;
}

pub struct LoggedCardTokenRepo<Repo: CardTokenRepo> {
    repo: Repo,
}

static SPAN_NAME: &str = "card token repository";

impl<Repo: CardTokenRepo> LoggedCardTokenRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: CardTokenRepo> CardTokenRepo for LoggedCardTokenRepo<Repo> {
    async fn insert(&self, record: &CardTokenRecord) -> Result<(), CardTokenRepoError> {
        self.repo
            .insert(record)
            .instrument(info_span!(SPAN_NAME, token_id = %record.token.id))
            .await
    }

    async fn get(&self, id: CardTokenId) -> RepoResult<Option<CardTokenRecord>> {
        self.repo
            .get(id)
            .instrument(info_span!(SPAN_NAME, token_id = %id))
            .await
    }

    async fn get_by_value_hash(
        &self,
        value_hash: &[u8; 32],
    ) -> RepoResult<Option<CardTokenRecord>> {
        self.repo
            .get_by_value_hash(value_hash)
            .instrument(info_span!(SPAN_NAME))
            .await
    }

    async fn list_by_card(&self, card: &CardId) -> RepoResult<Vec<CardTokenMetadata>> {
        self.repo
            .list_by_card(card)
            .instrument(info_span!(SPAN_NAME, card_id = %card))
            .await
    }

    async fn revoke(&self, id: CardTokenId, revoked_at: &SqlDateTime) -> RepoResult<bool> {
        self.repo
            .revoke(id, revoked_at)
            .instrument(info_span!(SPAN_NAME, token_id = %id))
            .await
    }
}

pub struct DbCardTokenRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "card_token";

impl<DBP: Pool> DbCardTokenRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: DBP) -> LoggedCardTokenRepo<Self>
    where
        Self: CardTokenRepo,
    {
        LoggedCardTokenRepo::new(Self::new(db_pool))
    }

    fn with_ro(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_ro(METRICS_SVC_NAME, api_name)
    }

    fn with_rw(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_rw(METRICS_SVC_NAME, api_name)
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl CardTokenRepo for DbCardTokenRepo<PostgresPool> {
    async fn insert(&self, record: &CardTokenRecord) -> Result<(), CardTokenRepoError> {
        let token = &record.token;
        let expires_at = token.expires_at.map(sql_date_time).transpose()?;
        let revoked_at = token.revoked_at.map(sql_date_time).transpose()?;
        let (card_key, card_id) = card_key(&token.card);
        self.with_rw("insert")
            .execute(
                sqlx::query(indoc! { r#"
                    INSERT INTO card_tokens (
                        token_id, value_hash, card_key, card_id, maker_issuer, maker_subject,
                        expires_at, source_networks, session, revoked_at, lent_child
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                "#})
                .bind(token.id.0)
                .bind(token.value_hash.as_slice())
                .bind(card_key)
                .bind(card_id)
                .bind(token.maker.as_ref().map(|maker| maker.issuer.as_str()))
                .bind(token.maker.as_ref().map(|maker| maker.subject.as_str()))
                .bind(expires_at)
                .bind(Blob::new(token.source_networks.clone()))
                .bind(token.session.as_ref().map(|session| session.0.as_str()))
                .bind(revoked_at)
                .bind(record.lent_child.clone().map(Blob::new)),
            )
            .await
            .to_error_on_unique_violation(CardTokenRepoError::TokenAlreadyExists(token.id))?;
        Ok(())
    }

    async fn get(&self, id: CardTokenId) -> RepoResult<Option<CardTokenRecord>> {
        let row: Option<TokenRow> = self
            .with_ro("get")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT token_id, value_hash, card_id, maker_issuer, maker_subject, expires_at,
                           source_networks, session, revoked_at, lent_child
                    FROM card_tokens
                    WHERE token_id = $1
                "#})
                .bind(id.0),
            )
            .await?;
        row.map(CardTokenRecord::try_from).transpose()
    }

    async fn get_by_value_hash(
        &self,
        value_hash: &[u8; 32],
    ) -> RepoResult<Option<CardTokenRecord>> {
        let row: Option<TokenRow> = self
            .with_ro("get_by_value_hash")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT token_id, value_hash, card_id, maker_issuer, maker_subject, expires_at,
                           source_networks, session, revoked_at, lent_child
                    FROM card_tokens
                    WHERE value_hash = $1
                "#})
                .bind(value_hash.as_slice()),
            )
            .await?;
        row.map(CardTokenRecord::try_from).transpose()
    }

    async fn list_by_card(&self, card: &CardId) -> RepoResult<Vec<CardTokenMetadata>> {
        let (card_key, card_id) = card_key(card);
        let rows: Vec<MetadataRow> = self
            .with_ro("list_by_card")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT token_id, card_id, maker_issuer, maker_subject, expires_at,
                           source_networks, session, revoked_at
                    FROM card_tokens
                    WHERE card_key = $1 AND card_id = $2
                    ORDER BY token_id
                "#})
                .bind(card_key)
                .bind(card_id),
            )
            .await?;
        rows.into_iter().map(CardTokenMetadata::try_from).collect()
    }

    async fn revoke(&self, id: CardTokenId, revoked_at: &SqlDateTime) -> RepoResult<bool> {
        let result = self
            .with_rw("revoke")
            .execute(
                sqlx::query(indoc! { r#"
                    UPDATE card_tokens SET revoked_at = $2
                    WHERE token_id = $1 AND revoked_at IS NULL
                "#})
                .bind(id.0)
                .bind(revoked_at),
            )
            .await?;
        Ok(result.rows_affected() == 1)
    }
}
