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

//! The registry's audit staging table, read in the registry's database. A test can also make the
//! table refuse the records of one environment, so that the audit sink fails for the targets of
//! that environment only and the tests that run beside it keep their sink.

use golem_common::model::authority::CatalogOperation;
use golem_common::model::environment::EnvironmentId;
use golem_service_base::model::auth::audit::AuditRecord;
use golem_test_framework::components::rdb::DbInfo;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use uuid::Uuid;

/// A record that waits in the staging table, with the account that the registry stored for its
/// target.
pub struct StagedRow {
    pub record: AuditRecord,
    pub target_account_id: Option<Uuid>,
}

pub enum AuditStaging {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl AuditStaging {
    pub async fn connect(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        match deps.rdb().info() {
            DbInfo::Sqlite(root) => Ok(Self::Sqlite(
                SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_with(
                        SqliteConnectOptions::new()
                            .filename(root.join("registry.db"))
                            .journal_mode(SqliteJournalMode::Wal),
                    )
                    .await?,
            )),
            DbInfo::Postgres(postgres) => Ok(Self::Postgres(
                PgPoolOptions::new()
                    .max_connections(1)
                    .connect_with(postgres.to_connect_options())
                    .await?,
            )),
            DbInfo::Mysql(_) => anyhow::bail!("registry service does not support MySQL"),
        }
    }

    /// The rows for a target in `environment_id`.
    pub async fn rows(&self, environment_id: EnvironmentId) -> anyhow::Result<Vec<StagedRow>> {
        let rows: Vec<(String, Option<Uuid>)> =
            match self {
                Self::Sqlite(pool) => {
                    sqlx::query_as(
                        "SELECT record, target_account_id FROM audit_staging \
                     WHERE target_environment_id = $1",
                    )
                    .bind(environment_id.0)
                    .fetch_all(pool)
                    .await?
                }
                Self::Postgres(pool) => sqlx::query_as(
                    "SELECT record, target_account_id FROM golem_registry_service.audit_staging \
                     WHERE target_environment_id = $1",
                )
                .bind(environment_id.0)
                .fetch_all(pool)
                .await?,
            };
        rows.into_iter()
            .map(|(record, target_account_id)| {
                Ok(StagedRow {
                    record: serde_json::from_str(&record)?,
                    target_account_id,
                })
            })
            .collect()
    }

    /// The rows of `operation` for a target in `environment_id`.
    pub async fn rows_of(
        &self,
        environment_id: EnvironmentId,
        operation: CatalogOperation,
    ) -> anyhow::Result<Vec<StagedRow>> {
        Ok(self
            .rows(environment_id)
            .await?
            .into_iter()
            .filter(|row| row.record.operation == operation.name())
            .collect())
    }

    /// From now on the table refuses every record for a target in `environment_id`, until
    /// [`Self::accept`]. The registry's sink then cannot store such a record, as when its storage
    /// is down.
    pub async fn refuse(&self, environment_id: EnvironmentId) -> anyhow::Result<()> {
        let trigger = trigger_name(environment_id);
        match self {
            Self::Sqlite(pool) => {
                let environment = environment_id.0.simple();
                sqlx::raw_sql(&format!(
                    "CREATE TRIGGER {trigger} BEFORE INSERT ON audit_staging \
                     WHEN NEW.target_environment_id = X'{environment}' \
                     BEGIN SELECT RAISE(ABORT, 'the audit staging table refuses the record'); END"
                ))
                .execute(pool)
                .await?;
            }
            Self::Postgres(pool) => {
                let environment = environment_id.0;
                sqlx::raw_sql(&format!(
                    "CREATE FUNCTION golem_registry_service.{trigger}() RETURNS trigger \
                     LANGUAGE plpgsql AS $$ BEGIN \
                       IF NEW.target_environment_id = '{environment}'::uuid THEN \
                         RAISE EXCEPTION 'the audit staging table refuses the record'; \
                       END IF; \
                       RETURN NEW; \
                     END $$; \
                     CREATE TRIGGER {trigger} BEFORE INSERT \
                     ON golem_registry_service.audit_staging \
                     FOR EACH ROW EXECUTE FUNCTION golem_registry_service.{trigger}();"
                ))
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    /// The table stores the records for targets in `environment_id` again.
    pub async fn accept(&self, environment_id: EnvironmentId) -> anyhow::Result<()> {
        let trigger = trigger_name(environment_id);
        match self {
            Self::Sqlite(pool) => {
                sqlx::raw_sql(&format!("DROP TRIGGER {trigger}"))
                    .execute(pool)
                    .await?;
            }
            Self::Postgres(pool) => {
                sqlx::raw_sql(&format!(
                    "DROP TRIGGER {trigger} ON golem_registry_service.audit_staging; \
                     DROP FUNCTION golem_registry_service.{trigger}();"
                ))
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }
}

fn trigger_name(environment_id: EnvironmentId) -> String {
    format!("refuse_audit_{}", environment_id.0.simple())
}
