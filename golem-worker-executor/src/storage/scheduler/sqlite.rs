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

use super::{
    ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError, datetime_to_millis,
    millis_to_datetime,
};
use async_trait::async_trait;

use futures::FutureExt;
use golem_common::config::DbSqliteConfig;
use golem_common::model::{ScheduleId, ShardAssignment, ShardId};
use golem_common::serialization::decode;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use include_dir::include_dir;
use std::time::Duration;
use uuid::Uuid;

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration/scheduler");

#[derive(Debug, Clone)]
pub struct SqliteSchedulerStorage {
    pool: SqlitePool,
}

#[derive(sqlx::FromRow, Clone)]
struct ScheduledActionRow {
    schedule_id: String,
    due_at_ms: i64,
    action: Vec<u8>,
    attempt_count: i32,
}

impl SqliteSchedulerStorage {
    pub async fn configured(config: &DbSqliteConfig) -> Result<Self, String> {
        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::sqlite::migrate(config, migrations.sqlite_migrations())
            .await
            .map_err(|err| format!("Sqlite scheduler storage migration failed: {err:?}"))?;

        let pool = SqlitePool::configured(config).await.map_err(|err| {
            format!("Sqlite scheduler storage pool initialization failed: {err:?}")
        })?;

        Ok(Self { pool })
    }

    pub async fn new(pool: SqlitePool) -> Result<Self, String> {
        Ok(Self { pool })
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl SchedulerStorage for SqliteSchedulerStorage {
    fn is_durable(&self) -> bool {
        true
    }

    async fn insert(
        &self,
        schedule_id: ScheduleId,
        due_at: jiff::Timestamp,
        shard_id: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        let due_at_ms = datetime_to_millis(due_at);
        let query = sqlx::query(
            "INSERT OR IGNORE INTO scheduled_actions (schedule_id, due_at_ms, available_at_ms, shard_id, action) VALUES (?, ?, ?, ?, ?);",
        )
        .bind(schedule_id.id.to_string())
        .bind(due_at_ms)
        .bind(due_at_ms)
        .bind(shard_id.value())
        .bind(action);

        self.pool
            .with_rw("scheduler_storage", "insert")
            .execute(query)
            .await
            .map(|_| ())
            .map_err(SchedulerStorageError::from)
    }

    async fn cancel(&self, schedule_id: &ScheduleId) -> Result<(), SchedulerStorageError> {
        let query = sqlx::query("DELETE FROM scheduled_actions WHERE schedule_id = ?;")
            .bind(schedule_id.id.to_string());

        self.pool
            .with_rw("scheduler_storage", "cancel")
            .execute(query)
            .await
            .map(|_| ())
            .map_err(SchedulerStorageError::from)
    }

    async fn get_action(
        &self,
        schedule_id: &ScheduleId,
    ) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
        let query = sqlx::query_as::<_, (Vec<u8>,)>(
            "SELECT action FROM scheduled_actions WHERE schedule_id = ?;",
        )
        .bind(schedule_id.id.to_string());
        self.pool
            .with_ro("scheduler_storage", "get_action")
            .fetch_optional_as(query)
            .await
            .map(|row| row.map(|(action,)| action))
            .map_err(SchedulerStorageError::from)
    }

    async fn replace_action(
        &self,
        schedule_id: &ScheduleId,
        expected_action: &[u8],
        action: &[u8],
        due_at: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let query = sqlx::query(
            "UPDATE scheduled_actions SET action = ?, due_at_ms = ?, available_at_ms = ?, lease_owner = NULL, lease_until_ms = NULL, attempt_count = 0 WHERE schedule_id = ? AND action = ?;",
        ).bind(action).bind(datetime_to_millis(due_at)).bind(datetime_to_millis(due_at))
            .bind(schedule_id.id.to_string()).bind(expected_action);
        self.pool
            .with_rw("scheduler_storage", "replace_action")
            .execute(query)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(SchedulerStorageError::from)
    }

    async fn claim_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        lease_ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        if limit == 0 || assignment.is_empty() {
            return Ok(Vec::new());
        }

        let now_ms = datetime_to_millis(now);
        let lease_owner = Uuid::now_v7();
        let lease_until_ms = datetime_to_millis(now + lease_ttl);
        let shard_ids: Vec<i64> = assignment.shard_ids().map(|shard| shard.value()).collect();

        let mut shard_placeholders = String::with_capacity(shard_ids.len() * 2);
        for i in 0..shard_ids.len() {
            if i > 0 {
                shard_placeholders.push(',');
            }
            shard_placeholders.push('?');
        }
        let select_sql = format!(
            r#"
            SELECT schedule_id, due_at_ms, action, attempt_count
              FROM scheduled_actions
             WHERE shard_id IN ({shard_placeholders})
               AND available_at_ms <= ?
             ORDER BY available_at_ms ASC, schedule_id ASC
             LIMIT ?;
            "#
        );

        let rows = self
            .pool
            .with_tx("scheduler_storage", "claim_due", |tx| {
                async move {
                    let mut select_query = sqlx::query_as::<_, ScheduledActionRow>(&select_sql);
                    for shard_id in &shard_ids {
                        select_query = select_query.bind(*shard_id);
                    }
                    select_query = select_query.bind(now_ms).bind(limit as i64);
                    let selected = tx.fetch_all_as::<ScheduledActionRow, _>(select_query).await?;

                    for row in &selected {
                        tx.execute(
                            sqlx::query(
                                "UPDATE scheduled_actions SET lease_owner = ?, lease_until_ms = ?, available_at_ms = ?, attempt_count = attempt_count + 1 WHERE schedule_id = ?;",
                            )
                            .bind(lease_owner.to_string())
                            .bind(lease_until_ms)
                            .bind(lease_until_ms)
                            .bind(&row.schedule_id),
                        )
                        .await?;
                    }

                    Ok(selected)
                }
                .boxed()
            })
            .await
            .map_err(SchedulerStorageError::from)?;

        rows.into_iter()
            .map(|row| {
                Ok(ClaimedScheduledAction {
                    schedule_id: ScheduleId {
                        id: Uuid::parse_str(&row.schedule_id).map_err(|err| err.to_string())?,
                    },
                    action: decode(&row.action).map_err(|error| error.to_string())?,
                    due_at: millis_to_datetime(row.due_at_ms)?,
                    lease_owner,
                    attempt_count: row.attempt_count as u32 + 1,
                })
            })
            .collect()
    }

    async fn count_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
    ) -> Result<u64, SchedulerStorageError> {
        if assignment.is_empty() {
            return Ok(0);
        }

        let mut shard_placeholders = String::with_capacity(assignment.len() * 2);
        for index in 0..assignment.len() {
            if index > 0 {
                shard_placeholders.push(',');
            }
            shard_placeholders.push('?');
        }
        let query_sql = format!(
            "SELECT COUNT(*) FROM scheduled_actions WHERE shard_id IN ({shard_placeholders}) AND due_at_ms <= ?;"
        );
        let mut query = sqlx::query_as::<_, (i64,)>(&query_sql);
        for shard_id in assignment.shard_ids() {
            query = query.bind(shard_id.value());
        }
        query = query.bind(datetime_to_millis(now));

        self.pool
            .with_ro("scheduler_storage", "count_due")
            .fetch_one_as(query)
            .await
            .map(|(count,)| count as u64)
            .map_err(SchedulerStorageError::from)
    }

    async fn extend_lease(
        &self,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        lease_until: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let lease_until_ms = datetime_to_millis(lease_until);
        let query = sqlx::query(
            "UPDATE scheduled_actions SET lease_until_ms = MAX(lease_until_ms, ?), available_at_ms = MAX(lease_until_ms, ?) WHERE schedule_id = ? AND lease_owner = ? AND lease_until_ms > ? AND ? > ?;",
        )
        .bind(lease_until_ms)
        .bind(lease_until_ms)
        .bind(schedule_id.id.to_string())
        .bind(lease_owner.to_string())
        .bind(datetime_to_millis(now))
        .bind(lease_until_ms)
        .bind(datetime_to_millis(now));

        self.pool
            .with_rw("scheduler_storage", "extend_lease")
            .execute(query)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(SchedulerStorageError::from)
    }

    async fn reschedule(
        &self,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        due_at: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let query = sqlx::query("UPDATE scheduled_actions SET due_at_ms = ?, available_at_ms = ?, lease_owner = NULL, lease_until_ms = NULL WHERE schedule_id = ? AND lease_owner = ? AND lease_until_ms > ?;")
            .bind(datetime_to_millis(due_at))
            .bind(datetime_to_millis(due_at))
            .bind(schedule_id.id.to_string())
            .bind(lease_owner.to_string())
            .bind(datetime_to_millis(now));
        self.pool
            .with_rw("scheduler_storage", "reschedule")
            .execute(query)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(SchedulerStorageError::from)
    }

    async fn ack(
        &self,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let query =
            sqlx::query("DELETE FROM scheduled_actions WHERE schedule_id = ? AND lease_owner = ? AND lease_until_ms > ?;")
                .bind(schedule_id.id.to_string())
                .bind(lease_owner.to_string())
                .bind(datetime_to_millis(now));

        self.pool
            .with_rw("scheduler_storage", "ack")
            .execute(query)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(SchedulerStorageError::from)
    }
}
