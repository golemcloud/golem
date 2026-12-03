// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::FutureExt;
use golem_common::base_model::volume::{Volume, VolumeConfig, VolumeId, VolumeRevision};
use golem_common::model::{account::AccountId, environment::EnvironmentId};
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{LabelledPoolApi, Pool, PoolApi};
use golem_service_base::repo::{RepoError, ResultExt, SqlDateTime};
use indoc::indoc;
use tracing::{Instrument, info_span};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum VolumeRepoError {
    #[error("A volume already exists with this name")]
    NameConflict,
    #[error("The volume changed or was deleted")]
    RevisionConflict,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<RepoError> for VolumeRepoError {
    fn from(value: RepoError) -> Self {
        Self::Internal(value.into())
    }
}

#[async_trait]
pub trait VolumeRepo: Send + Sync {
    async fn create(
        &self,
        env: EnvironmentId,
        name: &str,
        config: &VolumeConfig,
        actor: AccountId,
    ) -> Result<Volume, VolumeRepoError>;
    async fn update(
        &self,
        env: EnvironmentId,
        id: VolumeId,
        expected: VolumeRevision,
        config: &VolumeConfig,
        actor: AccountId,
    ) -> Result<Volume, VolumeRepoError>;
    async fn delete(
        &self,
        env: EnvironmentId,
        id: VolumeId,
        expected: VolumeRevision,
        actor: AccountId,
    ) -> Result<(), VolumeRepoError>;
    async fn get(&self, env: EnvironmentId, name: &str) -> Result<Option<Volume>, VolumeRepoError>;
    async fn get_by_id(&self, id: VolumeId) -> Result<Option<Volume>, VolumeRepoError>;
    async fn list(&self, env: EnvironmentId) -> Result<Vec<Volume>, VolumeRepoError>;
}

pub struct LoggedVolumeRepo<Repo: VolumeRepo>(Repo);

impl<Repo: VolumeRepo> LoggedVolumeRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self(repo)
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: VolumeRepo> VolumeRepo for LoggedVolumeRepo<Repo> {
    async fn create(
        &self,
        env: EnvironmentId,
        name: &str,
        config: &VolumeConfig,
        actor: AccountId,
    ) -> Result<Volume, VolumeRepoError> {
        self.0
            .create(env, name, config, actor)
            .instrument(info_span!("volume repository", environment_id = %env))
            .await
    }

    async fn update(
        &self,
        env: EnvironmentId,
        id: VolumeId,
        expected: VolumeRevision,
        config: &VolumeConfig,
        actor: AccountId,
    ) -> Result<Volume, VolumeRepoError> {
        self.0
            .update(env, id, expected, config, actor)
            .instrument(info_span!("volume repository", environment_id = %env, volume_id = %id))
            .await
    }

    async fn delete(
        &self,
        env: EnvironmentId,
        id: VolumeId,
        expected: VolumeRevision,
        actor: AccountId,
    ) -> Result<(), VolumeRepoError> {
        self.0
            .delete(env, id, expected, actor)
            .instrument(info_span!("volume repository", environment_id = %env, volume_id = %id))
            .await
    }

    async fn get(&self, env: EnvironmentId, name: &str) -> Result<Option<Volume>, VolumeRepoError> {
        self.0
            .get(env, name)
            .instrument(info_span!("volume repository", environment_id = %env))
            .await
    }

    async fn get_by_id(&self, id: VolumeId) -> Result<Option<Volume>, VolumeRepoError> {
        self.0
            .get_by_id(id)
            .instrument(info_span!("volume repository", volume_id = %id))
            .await
    }

    async fn list(&self, env: EnvironmentId) -> Result<Vec<Volume>, VolumeRepoError> {
        self.0
            .list(env)
            .instrument(info_span!("volume repository", environment_id = %env))
            .await
    }
}

pub struct DbVolumeRepo<P: Pool>(P);

impl<P: Pool> DbVolumeRepo<P> {
    pub fn new(pool: P) -> Self {
        Self(pool)
    }
}

enum VolumePhase {
    Absent,
    Active(VolumeRevision),
    Retired(VolumeRevision),
}

enum VolumeChange {
    Create,
    Advance {
        expected: VolumeRevision,
        changed: bool,
    },
    Retire(VolumeRevision),
}

fn transition(phase: VolumePhase, change: VolumeChange) -> Result<VolumePhase, VolumeRepoError> {
    match (phase, change) {
        (VolumePhase::Absent, VolumeChange::Create) => {
            Ok(VolumePhase::Active(VolumeRevision::INITIAL))
        }
        (VolumePhase::Active(current), VolumeChange::Advance { expected, changed })
            if current == expected =>
        {
            Ok(VolumePhase::Active(if changed {
                current.next()?
            } else {
                current
            }))
        }
        (VolumePhase::Active(current), VolumeChange::Retire(expected)) if current == expected => {
            Ok(VolumePhase::Retired(current))
        }
        _ => Err(VolumeRepoError::RevisionConflict),
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
impl DbVolumeRepo<PostgresPool> {
    async fn phase(
        tx: &mut <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction,
        env: EnvironmentId,
        id: VolumeId,
    ) -> Result<VolumePhase, VolumeRepoError> {
        let row: Option<(i64, bool)> = tx
            .fetch_optional_as(
                sqlx::query_as(indoc! {"
                    SELECT current_revision_id, deleted_at IS NOT NULL
                    FROM volumes
                    WHERE environment_id = $1 AND volume_id = $2
                "})
                .bind(env.0)
                .bind(id.0),
            )
            .await?;
        Ok(match row {
            None => VolumePhase::Absent,
            Some((revision, true)) => VolumePhase::Retired(revision.try_into()?),
            Some((revision, false)) => VolumePhase::Active(revision.try_into()?),
        })
    }
}

#[derive(sqlx::FromRow)]
struct VolumeRow {
    volume_id: Uuid,
    environment_id: Uuid,
    name: String,
    current_revision_id: i64,
    config: String,
}

impl TryFrom<VolumeRow> for Volume {
    type Error = VolumeRepoError;

    fn try_from(row: VolumeRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: VolumeId(row.volume_id),
            environment_id: EnvironmentId(row.environment_id),
            name: row.name,
            revision: row.current_revision_id.try_into()?,
            config: serde_json::from_str(&row.config).map_err(anyhow::Error::from)?,
        })
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl VolumeRepo for DbVolumeRepo<PostgresPool> {
    async fn create(
        &self,
        env: EnvironmentId,
        name: &str,
        config: &VolumeConfig,
        actor: AccountId,
    ) -> Result<Volume, VolumeRepoError> {
        let id = VolumeId::new();
        let VolumePhase::Active(revision) = transition(VolumePhase::Absent, VolumeChange::Create)?
        else {
            unreachable!("create transitions to active");
        };
        let config_json = serde_json::to_string(config).map_err(anyhow::Error::from)?;
        let name = name.to_owned();
        let name = self
            .0
            .with_tx_err("volume", "create", |tx| {
                async move {
                    tx.execute(
                        sqlx::query(indoc! {"
                            INSERT INTO volumes (volume_id, environment_id, name, current_revision_id, modified_by)
                            VALUES ($1, $2, $3, $4, $5)
                        "})
                        .bind(id.0)
                        .bind(env.0)
                        .bind(&name)
                        .bind(i64::from(revision))
                        .bind(actor.0),
                    )
                    .await
                    .to_error_on_unique_violation(VolumeRepoError::NameConflict)?;
                    tx.execute(
                        sqlx::query(indoc! {"
                            INSERT INTO volume_revisions (volume_id, revision_id, config, created_at, created_by)
                            VALUES ($1, $2, $3, $4, $5)
                        "})
                        .bind(id.0)
                        .bind(i64::from(revision))
                        .bind(config_json)
                        .bind(SqlDateTime::now())
                        .bind(actor.0),
                    )
                    .await?;
                    Ok::<_, VolumeRepoError>(name)
                }
                .boxed()
            })
            .await?;
        Ok(Volume {
            id,
            environment_id: env,
            name,
            revision,
            config: config.clone(),
        })
    }

    async fn update(
        &self,
        env: EnvironmentId,
        id: VolumeId,
        expected: VolumeRevision,
        config: &VolumeConfig,
        actor: AccountId,
    ) -> Result<Volume, VolumeRepoError> {
        let config = config.clone();
        self.0
            .with_tx_err("volume", "update", |tx| {
                async move {
                    let row: VolumeRow = tx
                        .fetch_optional_as(
                            sqlx::query_as(indoc! {"
                                SELECT v.volume_id, v.environment_id, v.name, v.current_revision_id, r.config
                                FROM volumes v
                                JOIN volume_revisions r ON r.volume_id = v.volume_id AND r.revision_id = v.current_revision_id
                                WHERE v.environment_id = $1 AND v.volume_id = $2 AND v.deleted_at IS NULL
                            "})
                            .bind(env.0)
                            .bind(id.0),
                        )
                        .await?
                        .ok_or(VolumeRepoError::RevisionConflict)?;
                    let current = Volume::try_from(row)?;
                    let VolumePhase::Active(revision) = transition(
                        VolumePhase::Active(current.revision),
                        VolumeChange::Advance { expected, changed: current.config != config },
                    )? else {
                        unreachable!("advance keeps the volume active");
                    };
                    if revision == current.revision {
                        return Ok(current);
                    }
                    let config_json = serde_json::to_string(&config).map_err(anyhow::Error::from)?;
                    let (name,): (String,) = tx
                        .fetch_optional_as(
                            sqlx::query_as(indoc! {"
                                UPDATE volumes
                                SET current_revision_id = $1, modified_by = $2
                                WHERE volume_id = $3 AND environment_id = $4
                                  AND current_revision_id = $5 AND deleted_at IS NULL
                                RETURNING name
                            "})
                            .bind(i64::from(revision))
                            .bind(actor.0)
                            .bind(id.0)
                            .bind(env.0)
                            .bind(i64::from(expected)),
                        )
                        .await?
                        .ok_or(VolumeRepoError::RevisionConflict)?;
                    tx.execute(
                        sqlx::query(indoc! {"
                            INSERT INTO volume_revisions (volume_id, revision_id, config, created_at, created_by)
                            VALUES ($1, $2, $3, $4, $5)
                        "})
                        .bind(id.0)
                        .bind(i64::from(revision))
                        .bind(config_json)
                        .bind(SqlDateTime::now())
                        .bind(actor.0),
                    )
                    .await?;
                    Ok(Volume { id, environment_id: env, name, revision, config })
                }
                .boxed()
            })
            .await
    }

    async fn delete(
        &self,
        env: EnvironmentId,
        id: VolumeId,
        expected: VolumeRevision,
        actor: AccountId,
    ) -> Result<(), VolumeRepoError> {
        self.0
            .with_tx_err("volume", "delete", |tx| {
                async move {
                    let phase = Self::phase(tx, env, id).await?;
                    let VolumePhase::Retired(revision) =
                        transition(phase, VolumeChange::Retire(expected))?
                    else {
                        unreachable!("retire transitions to retired");
                    };
                    tx.fetch_optional_as::<(Uuid,), _>(
                        sqlx::query_as(indoc! {"
                            UPDATE volumes
                            SET deleted_at = $1, modified_by = $2
                            WHERE volume_id = $3 AND environment_id = $4
                              AND current_revision_id = $5 AND deleted_at IS NULL
                            RETURNING volume_id
                        "})
                        .bind(SqlDateTime::now())
                        .bind(actor.0)
                        .bind(id.0)
                        .bind(env.0)
                        .bind(i64::from(revision)),
                    )
                    .await?
                    .ok_or(VolumeRepoError::RevisionConflict)?;
                    Ok::<_, VolumeRepoError>(())
                }
                .boxed()
            })
            .await
    }

    async fn get(&self, env: EnvironmentId, name: &str) -> Result<Option<Volume>, VolumeRepoError> {
        let row: Option<VolumeRow> = self
            .0
            .with_ro("volume", "get")
            .fetch_optional_as(
                sqlx::query_as(indoc! {"
                    SELECT v.volume_id, v.environment_id, v.name, v.current_revision_id, r.config
                    FROM volumes v
                    JOIN volume_revisions r ON r.volume_id = v.volume_id AND r.revision_id = v.current_revision_id
                    WHERE v.environment_id = $1 AND v.name = $2 AND v.deleted_at IS NULL
                "})
                .bind(env.0)
                .bind(name),
            )
            .await?;
        row.map(Volume::try_from).transpose()
    }

    async fn get_by_id(&self, id: VolumeId) -> Result<Option<Volume>, VolumeRepoError> {
        let row: Option<VolumeRow> = self
            .0
            .with_ro("volume", "get_by_id")
            .fetch_optional_as(
                sqlx::query_as(indoc! {"
                    SELECT v.volume_id, v.environment_id, v.name, v.current_revision_id, r.config
                    FROM volumes v
                    JOIN volume_revisions r ON r.volume_id = v.volume_id AND r.revision_id = v.current_revision_id
                    WHERE v.volume_id = $1 AND v.deleted_at IS NULL
                "})
                .bind(id.0),
            )
            .await?;
        row.map(Volume::try_from).transpose()
    }

    async fn list(&self, env: EnvironmentId) -> Result<Vec<Volume>, VolumeRepoError> {
        let rows: Vec<VolumeRow> = self
            .0
            .with_ro("volume", "list")
            .fetch_all_as(
                sqlx::query_as(indoc! {"
                    SELECT v.volume_id, v.environment_id, v.name, v.current_revision_id, r.config
                    FROM volumes v
                    JOIN volume_revisions r ON r.volume_id = v.volume_id AND r.revision_id = v.current_revision_id
                    WHERE v.environment_id = $1 AND v.deleted_at IS NULL
                    ORDER BY v.name
                "})
                .bind(env.0),
            )
            .await?;
        rows.into_iter().map(Volume::try_from).collect()
    }
}
