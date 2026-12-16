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

use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use golem_common::base_model::card::v2::{Limit, LimitTarget};
use golem_common::error_forwarding;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::repo::RepoError;
use indoc::indoc;
use tracing::{Instrument, info_span};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum LimitRepoError {
    #[error("Individual agent limits are kept in the agent's oplog")]
    AgentLimit,
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(LimitRepoError, RepoError);

#[async_trait]
pub trait LimitRepo: Send + Sync {
    async fn get(&self, target: &LimitTarget) -> Result<Option<Limit>, LimitRepoError>;
    async fn set(&self, limit: &Limit) -> Result<(), LimitRepoError>;
    async fn remove(&self, target: &LimitTarget) -> Result<bool, LimitRepoError>;
}

pub struct LoggedLimitRepo<R: LimitRepo> {
    repo: R,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<R: LimitRepo> LimitRepo for LoggedLimitRepo<R> {
    async fn get(&self, target: &LimitTarget) -> Result<Option<Limit>, LimitRepoError> {
        self.repo
            .get(target)
            .instrument(info_span!("limit repository", api = "get"))
            .await
    }

    async fn set(&self, limit: &Limit) -> Result<(), LimitRepoError> {
        self.repo
            .set(limit)
            .instrument(info_span!("limit repository", api = "set"))
            .await
    }

    async fn remove(&self, target: &LimitTarget) -> Result<bool, LimitRepoError> {
        self.repo
            .remove(target)
            .instrument(info_span!("limit repository", api = "remove"))
            .await
    }
}

pub struct DbLimitRepo<P: Pool> {
    db_pool: P,
}

impl<P: Pool> DbLimitRepo<P> {
    pub fn new(db_pool: P) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: P) -> LoggedLimitRepo<Self>
    where
        Self: LimitRepo,
    {
        LoggedLimitRepo {
            repo: Self::new(db_pool),
        }
    }
}

fn target_key(target: &LimitTarget) -> Result<(&'static str, Uuid, &str), LimitRepoError> {
    let key = match target {
        LimitTarget::Account(id) => ("account", id.0, ""),
        LimitTarget::AgentType {
            environment_id,
            agent_type,
        } => ("agent-type", environment_id.0, agent_type.0.as_str()),
        LimitTarget::Tool {
            environment_id,
            tool_name,
        } => ("tool", environment_id.0, tool_name.as_str()),
        LimitTarget::Agent { .. } => return Err(LimitRepoError::AgentLimit),
    };
    Ok(key)
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl LimitRepo for DbLimitRepo<PostgresPool> {
    async fn get(&self, target: &LimitTarget) -> Result<Option<Limit>, LimitRepoError> {
        let (kind, id, name) = target_key(target)?;
        let row: Option<(String,)> = self
            .db_pool
            .with_ro("limits", "get")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT data FROM limits
                    WHERE target_kind = $1 AND target_id = $2 AND target_name = $3
                "#})
                .bind(kind)
                .bind(id)
                .bind(name),
            )
            .await?;
        row.map(|(data,)| {
            let limit: Limit = serde_json::from_str(&data).map_err(anyhow::Error::from)?;
            anyhow::ensure!(
                &limit.target == target,
                "Stored limit target does not match its key"
            );
            Ok(limit)
        })
        .transpose()
        .map_err(LimitRepoError::InternalError)
    }

    async fn set(&self, limit: &Limit) -> Result<(), LimitRepoError> {
        let (kind, id, name) = target_key(&limit.target)?;
        let data = serde_json::to_string(limit).map_err(anyhow::Error::from)?;
        self.db_pool
            .with_rw("limits", "set")
            .execute(
                sqlx::query(indoc! { r#"
                    INSERT INTO limits (target_kind, target_id, target_name, data)
                    VALUES ($1, $2, $3, $4)
                    ON CONFLICT (target_kind, target_id, target_name)
                    DO UPDATE SET data = excluded.data
                "#})
                .bind(kind)
                .bind(id)
                .bind(name)
                .bind(data),
            )
            .await?;
        Ok(())
    }

    async fn remove(&self, target: &LimitTarget) -> Result<bool, LimitRepoError> {
        let (kind, id, name) = target_key(target)?;
        let result = self
            .db_pool
            .with_rw("limits", "remove")
            .execute(
                sqlx::query(indoc! { r#"
                    DELETE FROM limits
                    WHERE target_kind = $1 AND target_id = $2 AND target_name = $3
                "#})
                .bind(kind)
                .bind(id)
                .bind(name),
            )
            .await?;
        Ok(result.rows_affected() == 1)
    }
}
