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
use crate::services::golem_config::SchedulerStoragePostgresConfig;
use async_trait::async_trait;

use golem_common::model::{ScheduleId, ShardAssignment, ShardId};
use golem_common::serialization::decode;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use include_dir::include_dir;
use std::time::Duration;
use uuid::Uuid;

static DB_MIGRATIONS: include_dir::Dir = include_dir!("$CARGO_MANIFEST_DIR/db/migration/scheduler");

#[derive(Debug, Clone)]
pub struct PostgresSchedulerStorage {
    pool: PostgresPool,
}

#[derive(sqlx::FromRow)]
struct ScheduledActionRow {
    schedule_id: Uuid,
    due_at_ms: i64,
    action: Vec<u8>,
    attempt_count: i32,
}

impl PostgresSchedulerStorage {
    pub async fn configured(config: &SchedulerStoragePostgresConfig) -> Result<Self, String> {
        let migrations = IncludedMigrationsDir::new(&DB_MIGRATIONS);
        golem_service_base::db::postgres::migrate(
            &config.postgres,
            migrations.postgres_migrations(),
        )
        .await
        .map_err(|err| format!("Postgres scheduler storage migration failed: {err:?}"))?;

        let pool = PostgresPool::configured(&config.postgres)
            .await
            .map_err(|err| {
                format!("Postgres scheduler storage pool initialization failed: {err:?}")
            })?;

        Ok(Self { pool })
    }

    pub async fn new(pool: PostgresPool) -> Result<Self, String> {
        Ok(Self { pool })
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl SchedulerStorage for PostgresSchedulerStorage {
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
            "INSERT INTO scheduled_actions (schedule_id, due_at_ms, available_at_ms, shard_id, action) VALUES ($1, $2, $2, $3, $4) ON CONFLICT (schedule_id) DO NOTHING;",
        )
        .bind(schedule_id.id)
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
        let query = sqlx::query("DELETE FROM scheduled_actions WHERE schedule_id = $1;")
            .bind(schedule_id.id);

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
            "SELECT action FROM scheduled_actions WHERE schedule_id = $1;",
        )
        .bind(schedule_id.id);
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
            "UPDATE scheduled_actions SET action = $1, due_at_ms = $2, available_at_ms = $2, lease_owner = NULL, lease_until_ms = NULL, attempt_count = 0 WHERE schedule_id = $3 AND action = $4;",
        ).bind(action).bind(datetime_to_millis(due_at))
            .bind(schedule_id.id).bind(expected_action);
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

        let query = sqlx::query_as::<_, ScheduledActionRow>(
            r#"
              WITH picked AS (
                  SELECT schedule_id
                    FROM scheduled_actions
                   WHERE shard_id = ANY($1)
                     AND available_at_ms <= $2
                   ORDER BY available_at_ms ASC, schedule_id ASC
                   LIMIT $3
                   FOR UPDATE SKIP LOCKED
              )
              UPDATE scheduled_actions s
                 SET lease_owner = $4,
                     lease_until_ms = $5,
                     available_at_ms = $5,
                     attempt_count = attempt_count + 1
                FROM picked
               WHERE s.schedule_id = picked.schedule_id
            RETURNING s.schedule_id, s.due_at_ms, s.action, s.attempt_count;
            "#,
        )
        .bind(shard_ids)
        .bind(now_ms)
        .bind(limit as i64)
        .bind(lease_owner)
        .bind(lease_until_ms);

        let rows = self
            .pool
            .with_rw("scheduler_storage", "claim_due")
            .fetch_all_as::<ScheduledActionRow, _>(query)
            .await
            .map_err(SchedulerStorageError::from)?;

        rows.into_iter()
            .map(|row| {
                Ok(ClaimedScheduledAction {
                    schedule_id: ScheduleId {
                        id: row.schedule_id,
                    },
                    action: decode(&row.action).map_err(|error| error.to_string())?,
                    due_at: millis_to_datetime(row.due_at_ms)?,
                    lease_owner,
                    attempt_count: row.attempt_count as u32,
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

        let shard_ids: Vec<i64> = assignment.shard_ids().map(|shard| shard.value()).collect();
        let query = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM scheduled_actions WHERE shard_id = ANY($1) AND due_at_ms <= $2;",
        )
        .bind(shard_ids)
        .bind(datetime_to_millis(now));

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
        let query = sqlx::query(
            "UPDATE scheduled_actions SET lease_until_ms = GREATEST(lease_until_ms, $3), available_at_ms = GREATEST(lease_until_ms, $3) WHERE schedule_id = $1 AND lease_owner = $2 AND lease_until_ms > $4 AND $3 > $4;",
        )
        .bind(schedule_id.id)
        .bind(lease_owner)
        .bind(datetime_to_millis(lease_until))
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
        let query = sqlx::query("UPDATE scheduled_actions SET due_at_ms = $3, available_at_ms = $3, lease_owner = NULL, lease_until_ms = NULL WHERE schedule_id = $1 AND lease_owner = $2 AND lease_until_ms > $4;")
            .bind(schedule_id.id)
            .bind(lease_owner)
            .bind(datetime_to_millis(due_at))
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
        let query = sqlx::query(
            "DELETE FROM scheduled_actions WHERE schedule_id = $1 AND lease_owner = $2 AND lease_until_ms > $3;",
        )
        .bind(schedule_id.id)
        .bind(lease_owner)
        .bind(datetime_to_millis(now));

        self.pool
            .with_rw("scheduler_storage", "ack")
            .execute(query)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(SchedulerStorageError::from)
    }
}
