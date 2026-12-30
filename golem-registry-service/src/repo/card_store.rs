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

//! The store of the 2.0 card model: stored card records with their full ancestor lists, the
//! wallets of people, accounts and tools, and tombstones. Every query reads by card ID or by
//! holder pair. No query lists the wallets that hold a card or the descendants of a card, and
//! a revocation writes one tombstone and deletes nothing.

use crate::repo::registry_change::{
    DbRegistryChangeRepo, NewRegistryChangeEvent, RequiresNotificationSignal, RequiresSignalExt,
};
use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::future::BoxFuture;
use golem_common::base_model::caller::Pair;
use golem_common::base_model::card::v2::{Card, CardId, EntityRef};
use golem_common::error_forwarding;
use golem_common::model::Timestamp;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{LabelledPoolApi, Pool, PoolApi};
use golem_service_base::repo::{Blob, RepoError, RepoResult, ResultExt, SqlDateTime};
use indoc::indoc;
use sha2::{Digest, Sha256};
use sqlx::QueryBuilder;
use std::fmt::Debug;
use tracing::{Instrument, info_span};
use uuid::Uuid;

/// The most IDs that one tombstone query binds. A longer list takes several queries, so an
/// ancestor list of any length is read in full.
const TOMBSTONE_QUERY_SIZE: usize = 500;

#[derive(Debug, thiserror::Error)]
pub enum CardStoreRepoError {
    #[error("Card {0} already exists")]
    CardAlreadyExists(CardId),
    #[error("Card {0} does not exist")]
    UnknownCard(CardId),
    #[error("Card {0} is not a stored card")]
    NotStored(CardId),
    #[error("Card {0} has no tombstone in the card store")]
    NoTombstoneHere(CardId),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(CardStoreRepoError, RepoError);

/// One row of `stored_cards`. The card's own `revoked_at` lives in its column, and the encoded
/// card always holds none, so a revocation changes only the column.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct StoredCardRecord {
    pub card_id: Uuid,
    pub data: Blob<Card>,
    pub created_at: SqlDateTime,
    pub revoked_at: Option<SqlDateTime>,
}

impl StoredCardRecord {
    pub fn new(card: Card, created_at: SqlDateTime) -> Result<Self, CardStoreRepoError> {
        let CardId::Stored(card_id) = card.id else {
            return Err(CardStoreRepoError::NotStored(card.id));
        };
        let revoked_at = card.revoked_at.map(sql_date_time).transpose()?;
        Ok(Self {
            card_id,
            data: Blob::new(Card {
                revoked_at: None,
                ..card
            }),
            created_at,
            revoked_at,
        })
    }

    pub fn into_card(self) -> Card {
        Card {
            revoked_at: self
                .revoked_at
                .map(|revoked_at| Timestamp::from(revoked_at.as_millisecond() as u64)),
            ..self.data.into_value()
        }
    }
}

fn sql_date_time(timestamp: Timestamp) -> Result<SqlDateTime, CardStoreRepoError> {
    let utc = jiff::Timestamp::from_millisecond(timestamp.to_millis() as i64)
        .map_err(anyhow::Error::from)?;
    Ok(SqlDateTime::new(utc))
}

/// The fixed-width index key of a text that has no size limit, such as a holder pair or an
/// initial card ID: its SHA-256. Every read also compares the text itself.
fn text_key(text: &str) -> Vec<u8> {
    Sha256::digest(text.as_bytes()).to_vec()
}

fn stored_id(card_id: &CardId) -> Result<Uuid, CardStoreRepoError> {
    match card_id {
        CardId::Stored(id) => Ok(*id),
        other => Err(CardStoreRepoError::NotStored(other.clone())),
    }
}

#[async_trait]
pub trait CardStoreRepo: Send + Sync {
    /// Writes the record of a stored card. A record is written once.
    async fn insert(&self, record: &StoredCardRecord) -> Result<(), CardStoreRepoError>;

    async fn get(&self, card_id: &CardId) -> Result<Option<StoredCardRecord>, CardStoreRepoError>;

    /// Adds one installation of a stored card to the holder's wallet, and records
    /// `WalletCardInstalled` in the same transaction. A wallet that already holds the card stays
    /// as it is, and records no event.
    async fn install(
        &self,
        holder: &Pair,
        card_id: &CardId,
    ) -> Result<RequiresNotificationSignal<()>, CardStoreRepoError>;

    /// Removes the card from this holder's wallet only, and returns whether the wallet held it.
    /// A removal records `WalletCardUninstalled` in the same transaction. The record, its
    /// tombstone and the card's other installations stay.
    async fn uninstall(
        &self,
        holder: &Pair,
        card_id: &CardId,
    ) -> Result<RequiresNotificationSignal<bool>, CardStoreRepoError>;

    /// The stored cards in the holder's wallet, revoked cards included.
    async fn wallet(&self, holder: &Pair) -> RepoResult<Vec<StoredCardRecord>>;

    /// Writes the tombstone of a stored card, an initial card, a narrowing or the creation card
    /// of an invocation, and returns whether the card was live before. A new tombstone records
    /// `CardTombstoned` in the same transaction. The creation card of any other entity keeps its
    /// tombstone with its entity.
    async fn revoke(
        &self,
        card_id: &CardId,
        revoked_at: &SqlDateTime,
    ) -> Result<RequiresNotificationSignal<bool>, CardStoreRepoError>;

    /// The cards of `card_ids` that have a tombstone in this store, read by ID.
    async fn revoked(&self, card_ids: &[CardId]) -> RepoResult<Vec<CardId>>;
}

pub struct LoggedCardStoreRepo<Repo: CardStoreRepo> {
    repo: Repo,
}

static SPAN_NAME: &str = "card store repository";

impl<Repo: CardStoreRepo> LoggedCardStoreRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: CardStoreRepo> CardStoreRepo for LoggedCardStoreRepo<Repo> {
    async fn insert(&self, record: &StoredCardRecord) -> Result<(), CardStoreRepoError> {
        self.repo
            .insert(record)
            .instrument(info_span!(SPAN_NAME, card_id = %record.card_id))
            .await
    }

    async fn get(&self, card_id: &CardId) -> Result<Option<StoredCardRecord>, CardStoreRepoError> {
        self.repo
            .get(card_id)
            .instrument(info_span!(SPAN_NAME, %card_id))
            .await
    }

    async fn install(
        &self,
        holder: &Pair,
        card_id: &CardId,
    ) -> Result<RequiresNotificationSignal<()>, CardStoreRepoError> {
        self.repo
            .install(holder, card_id)
            .instrument(info_span!(SPAN_NAME, %holder, %card_id))
            .await
    }

    async fn uninstall(
        &self,
        holder: &Pair,
        card_id: &CardId,
    ) -> Result<RequiresNotificationSignal<bool>, CardStoreRepoError> {
        self.repo
            .uninstall(holder, card_id)
            .instrument(info_span!(SPAN_NAME, %holder, %card_id))
            .await
    }

    async fn wallet(&self, holder: &Pair) -> RepoResult<Vec<StoredCardRecord>> {
        self.repo
            .wallet(holder)
            .instrument(info_span!(SPAN_NAME, %holder))
            .await
    }

    async fn revoke(
        &self,
        card_id: &CardId,
        revoked_at: &SqlDateTime,
    ) -> Result<RequiresNotificationSignal<bool>, CardStoreRepoError> {
        self.repo
            .revoke(card_id, revoked_at)
            .instrument(info_span!(SPAN_NAME, %card_id))
            .await
    }

    async fn revoked(&self, card_ids: &[CardId]) -> RepoResult<Vec<CardId>> {
        self.repo
            .revoked(card_ids)
            .instrument(info_span!(SPAN_NAME, count = card_ids.len()))
            .await
    }
}

pub struct DbCardStoreRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "card_store";

impl<DBP: Pool> DbCardStoreRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: DBP) -> LoggedCardStoreRepo<Self>
    where
        Self: CardStoreRepo,
    {
        LoggedCardStoreRepo::new(Self::new(db_pool))
    }

    fn with_ro(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_ro(METRICS_SVC_NAME, api_name)
    }

    fn with_rw(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_rw(METRICS_SVC_NAME, api_name)
    }

    async fn with_tx_err<R, E, F>(&self, api_name: &'static str, f: F) -> Result<R, E>
    where
        R: Send,
        E: Debug + Send + From<RepoError>,
        F: for<'f> FnOnce(
                &'f mut <DBP::LabelledApi as LabelledPoolApi>::LabelledTransaction,
            ) -> BoxFuture<'f, Result<R, E>>
            + Send,
    {
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, api_name, f)
            .await
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
impl DbCardStoreRepo<PostgresPool> {
    /// Writes a tombstone row of a card that is not stored, and returns whether it is new.
    async fn insert_tombstone(
        tx: &mut <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        table: &'static str,
        card_id: &CardId,
        revoked_at: &SqlDateTime,
    ) -> RepoResult<bool> {
        let statement = format!(
            "INSERT INTO {table} (card_key, card_id, revoked_at) VALUES ($1, $2, $3) ON CONFLICT (card_key) DO NOTHING"
        );
        let text = card_id.to_string();
        let result = tx
            .execute(
                sqlx::query(&statement)
                    .bind(text_key(&text))
                    .bind(text)
                    .bind(revoked_at),
            )
            .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Writes the tombstone of a stored card, and returns whether the card was live. The update
    /// may find no live record: the card is unknown, already revoked, or stored after the update
    /// ran. A record is never deleted and its revoked_at only goes from null to set, so after the
    /// read finds a live record, a second update decides.
    async fn revoke_stored(
        tx: &mut <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        card_id: &CardId,
        revoked_at: &SqlDateTime,
    ) -> Result<bool, CardStoreRepoError> {
        let stored = stored_id(card_id)?;
        if Self::set_revoked_at(tx, stored, revoked_at).await? {
            return Ok(true);
        }
        let record: Option<(Option<SqlDateTime>,)> = tx
            .fetch_optional_as(
                sqlx::query_as("SELECT revoked_at FROM stored_cards WHERE card_id = $1")
                    .bind(stored),
            )
            .await?;
        match record {
            None => Err(CardStoreRepoError::UnknownCard(card_id.clone())),
            Some((Some(_),)) => Ok(false),
            Some((None,)) => Ok(Self::set_revoked_at(tx, stored, revoked_at).await?),
        }
    }

    /// Sets the tombstone of a live stored card, and returns whether it was live.
    async fn set_revoked_at(
        tx: &mut <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        card_id: Uuid,
        revoked_at: &SqlDateTime,
    ) -> RepoResult<bool> {
        let result = tx
            .execute(
                sqlx::query(indoc! { r#"
                    UPDATE stored_cards SET revoked_at = $2
                    WHERE card_id = $1 AND revoked_at IS NULL
                "#})
                .bind(card_id)
                .bind(revoked_at),
            )
            .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn revoked_texts(
        &self,
        table: &'static str,
        card_ids: &[String],
    ) -> RepoResult<Vec<String>> {
        let mut revoked = Vec::new();
        for chunk in card_ids.chunks(TOMBSTONE_QUERY_SIZE) {
            let mut query = QueryBuilder::<<PostgresPool as Pool>::Db>::new(format!(
                "SELECT card_id FROM {table} WHERE card_key IN ("
            ));
            let mut keys = query.separated(", ");
            for card_id in chunk {
                keys.push_bind(text_key(card_id));
            }
            query.push(")");
            let rows: Vec<(String,)> = self
                .with_ro("revoked")
                .fetch_all_as(query.build_query_as())
                .await?;
            revoked.extend(
                rows.into_iter()
                    .map(|(card_id,)| card_id)
                    .filter(|card_id| chunk.contains(card_id)),
            );
        }
        Ok(revoked)
    }

    async fn revoked_stored(&self, card_ids: &[Uuid]) -> RepoResult<Vec<Uuid>> {
        let mut revoked = Vec::new();
        for chunk in card_ids.chunks(TOMBSTONE_QUERY_SIZE) {
            let mut query = QueryBuilder::<<PostgresPool as Pool>::Db>::new(
                "SELECT card_id FROM stored_cards WHERE revoked_at IS NOT NULL AND card_id IN (",
            );
            let mut ids = query.separated(", ");
            for card_id in chunk {
                ids.push_bind(*card_id);
            }
            query.push(")");
            let rows: Vec<(Uuid,)> = self
                .with_ro("revoked")
                .fetch_all_as(query.build_query_as())
                .await?;
            revoked.extend(rows.into_iter().map(|(card_id,)| card_id));
        }
        Ok(revoked)
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl CardStoreRepo for DbCardStoreRepo<PostgresPool> {
    async fn insert(&self, record: &StoredCardRecord) -> Result<(), CardStoreRepoError> {
        self.with_rw("insert")
            .execute(
                sqlx::query(indoc! { r#"
                    INSERT INTO stored_cards (card_id, data, created_at, revoked_at)
                    VALUES ($1, $2, $3, $4)
                "#})
                .bind(record.card_id)
                .bind(&record.data)
                .bind(&record.created_at)
                .bind(&record.revoked_at),
            )
            .await
            .to_error_on_unique_violation(CardStoreRepoError::CardAlreadyExists(CardId::Stored(
                record.card_id,
            )))?;
        Ok(())
    }

    async fn get(&self, card_id: &CardId) -> Result<Option<StoredCardRecord>, CardStoreRepoError> {
        let card_id = stored_id(card_id)?;
        Ok(self
            .with_ro("get")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT card_id, data, created_at, revoked_at
                    FROM stored_cards
                    WHERE card_id = $1
                "#})
                .bind(card_id),
            )
            .await?)
    }

    /// Reads the card's record before the insert, so an unknown card adds no row even when the
    /// database does not enforce foreign keys. A record is never deleted, so once the read finds
    /// it, an insert that adds no row means the wallet already holds the card.
    async fn install(
        &self,
        holder: &Pair,
        card_id: &CardId,
    ) -> Result<RequiresNotificationSignal<()>, CardStoreRepoError> {
        let stored = stored_id(card_id)?;
        let holder = holder.clone();
        let card_id = card_id.clone();
        self.with_tx_err("install", |tx| {
            Box::pin(async move {
                let record: Option<(Uuid,)> = tx
                    .fetch_optional_as(
                        sqlx::query_as("SELECT card_id FROM stored_cards WHERE card_id = $1")
                            .bind(stored),
                    )
                    .await?;
                if record.is_none() {
                    return Err(CardStoreRepoError::UnknownCard(card_id));
                }
                let result = tx
                    .execute(
                        sqlx::query(indoc! { r#"
                            INSERT INTO wallet_entries (holder_key, holder_issuer, holder_subject, card_id)
                            VALUES ($1, $2, $3, $4)
                            ON CONFLICT (holder_key, card_id) DO NOTHING
                        "#})
                        .bind(text_key(&holder.to_string()))
                        .bind(&holder.issuer)
                        .bind(&holder.subject)
                        .bind(stored),
                    )
                    .await?;
                if result.rows_affected() == 1 {
                    DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                        tx,
                        &NewRegistryChangeEvent::wallet_card_installed(holder, card_id),
                    )
                    .await?;
                }
                Ok(())
            })
        })
        .await
        .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn uninstall(
        &self,
        holder: &Pair,
        card_id: &CardId,
    ) -> Result<RequiresNotificationSignal<bool>, CardStoreRepoError> {
        let stored = stored_id(card_id)?;
        let holder = holder.clone();
        let card_id = card_id.clone();
        self.with_tx_err("uninstall", |tx| {
            Box::pin(async move {
                let result = tx
                    .execute(
                        sqlx::query(indoc! { r#"
                            DELETE FROM wallet_entries
                            WHERE holder_key = $1 AND holder_issuer = $2 AND holder_subject = $3
                                AND card_id = $4
                        "#})
                        .bind(text_key(&holder.to_string()))
                        .bind(&holder.issuer)
                        .bind(&holder.subject)
                        .bind(stored),
                    )
                    .await?;
                let removed = result.rows_affected() == 1;
                if removed {
                    DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                        tx,
                        &NewRegistryChangeEvent::wallet_card_uninstalled(holder, card_id),
                    )
                    .await?;
                }
                Ok::<_, CardStoreRepoError>(removed)
            })
        })
        .await
        .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn wallet(&self, holder: &Pair) -> RepoResult<Vec<StoredCardRecord>> {
        self.with_ro("wallet")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT c.card_id, c.data, c.created_at, c.revoked_at
                    FROM wallet_entries w
                    JOIN stored_cards c ON c.card_id = w.card_id
                    WHERE w.holder_key = $1 AND w.holder_issuer = $2 AND w.holder_subject = $3
                    ORDER BY c.card_id
                "#})
                .bind(text_key(&holder.to_string()))
                .bind(&holder.issuer)
                .bind(&holder.subject),
            )
            .await
    }

    async fn revoke(
        &self,
        card_id: &CardId,
        revoked_at: &SqlDateTime,
    ) -> Result<RequiresNotificationSignal<bool>, CardStoreRepoError> {
        let tombstone_table = match card_id {
            CardId::Stored(_) => None,
            CardId::Initial { .. } => Some("initial_card_revocations"),
            CardId::Narrowing { .. } => Some("narrowing_revocations"),
            CardId::Creation {
                entity: EntityRef::Invocation(_),
                ..
            } => Some("invocation_creation_revocations"),
            CardId::Creation { .. } | CardId::Lent { .. } => {
                return Err(CardStoreRepoError::NoTombstoneHere(card_id.clone()));
            }
        };
        let card_id = card_id.clone();
        let revoked_at = revoked_at.clone();
        self.with_tx_err("revoke", |tx| {
            Box::pin(async move {
                let tombstoned = match tombstone_table {
                    Some(table) => Self::insert_tombstone(tx, table, &card_id, &revoked_at).await?,
                    None => Self::revoke_stored(tx, &card_id, &revoked_at).await?,
                };
                if tombstoned {
                    DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                        tx,
                        &NewRegistryChangeEvent::card_tombstoned(card_id),
                    )
                    .await?;
                }
                Ok::<_, CardStoreRepoError>(tombstoned)
            })
        })
        .await
        .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn revoked(&self, card_ids: &[CardId]) -> RepoResult<Vec<CardId>> {
        let mut stored = Vec::new();
        let mut initial = Vec::new();
        let mut narrowings = Vec::new();
        let mut invocation_creations = Vec::new();
        for card_id in card_ids {
            match card_id {
                CardId::Stored(id) => stored.push(*id),
                CardId::Initial { .. } => initial.push(card_id.to_string()),
                CardId::Narrowing { .. } => narrowings.push(card_id.to_string()),
                CardId::Creation {
                    entity: EntityRef::Invocation(_),
                    ..
                } => invocation_creations.push(card_id.to_string()),
                CardId::Creation { .. } | CardId::Lent { .. } => {}
            }
        }
        let mut revoked: Vec<CardId> = self
            .revoked_stored(&stored)
            .await?
            .into_iter()
            .map(CardId::Stored)
            .collect();
        for text in self
            .revoked_texts("initial_card_revocations", &initial)
            .await?
            .into_iter()
            .chain(
                self.revoked_texts("narrowing_revocations", &narrowings)
                    .await?,
            )
            .chain(
                self.revoked_texts("invocation_creation_revocations", &invocation_creations)
                    .await?,
            )
        {
            revoked.push(text.parse().map_err(|error| {
                RepoError::InternalError(anyhow::anyhow!("invalid card ID {text}: {error}"))
            })?);
        }
        Ok(revoked)
    }
}
