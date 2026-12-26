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

use super::managed_value::DbManagedValueRepo;
use super::model::managed_values::{ManagedValueCreationRecord, ManagedValueKind};
use super::model::shared_config::{
    SharedConfigCreationRecord, SharedConfigRecord, SharedConfigRepoError,
};
use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::FutureExt;
use golem_common::model::agent_secret::AgentSecretOwner;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::repo::PoolLabelledTransaction;
use indoc::indoc;
use tracing::{Instrument, Span, info_span};
use uuid::Uuid;

#[async_trait]
pub trait SharedConfigRepo: Send + Sync {
    async fn create(
        &self,
        record: SharedConfigCreationRecord,
    ) -> Result<SharedConfigRecord, SharedConfigRepoError>;

    async fn get_by_id(
        &self,
        shared_config_id: Uuid,
    ) -> Result<Option<SharedConfigRecord>, SharedConfigRepoError>;

    async fn get_for_environment_and_path(
        &self,
        environment_id: Uuid,
        path: Vec<String>,
    ) -> Result<Option<SharedConfigRecord>, SharedConfigRepoError>;
}

pub struct LoggedSharedConfigRepo<Repo: SharedConfigRepo> {
    repo: Repo,
}

static SPAN_NAME: &str = "shared config repository";

impl<Repo: SharedConfigRepo> LoggedSharedConfigRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }

    fn span_environment_id(environment_id: Uuid) -> Span {
        info_span!(SPAN_NAME, environment_id=%environment_id)
    }

    fn span_shared_config_id(shared_config_id: Uuid) -> Span {
        info_span!(SPAN_NAME, shared_config_id=%shared_config_id)
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: SharedConfigRepo> SharedConfigRepo for LoggedSharedConfigRepo<Repo> {
    async fn create(
        &self,
        record: SharedConfigCreationRecord,
    ) -> Result<SharedConfigRecord, SharedConfigRepoError> {
        let span = Self::span_environment_id(record.environment_id);
        self.repo.create(record).instrument(span).await
    }

    async fn get_by_id(
        &self,
        shared_config_id: Uuid,
    ) -> Result<Option<SharedConfigRecord>, SharedConfigRepoError> {
        self.repo
            .get_by_id(shared_config_id)
            .instrument(Self::span_shared_config_id(shared_config_id))
            .await
    }

    async fn get_for_environment_and_path(
        &self,
        environment_id: Uuid,
        path: Vec<String>,
    ) -> Result<Option<SharedConfigRecord>, SharedConfigRepoError> {
        self.repo
            .get_for_environment_and_path(environment_id, path)
            .instrument(Self::span_environment_id(environment_id))
            .await
    }
}

pub struct DbSharedConfigRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "shared-config";

impl<DBP: Pool> DbSharedConfigRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: DBP) -> LoggedSharedConfigRepo<Self>
    where
        Self: SharedConfigRepo,
    {
        LoggedSharedConfigRepo::new(Self::new(db_pool))
    }

    fn with_ro(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_ro(METRICS_SVC_NAME, api_name)
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
impl DbSharedConfigRepo<PostgresPool> {
    async fn create_within_transaction(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        record: SharedConfigCreationRecord,
    ) -> Result<SharedConfigRecord, SharedConfigRepoError> {
        let created = DbManagedValueRepo::<PostgresPool>::create_within_transaction(
            tx,
            ManagedValueCreationRecord {
                managed_value_id: record.shared_config_id,
                kind: ManagedValueKind::Public,
                environment_id: record.environment_id,
                path: record.path,
                owner: (&AgentSecretOwner::Environment).into(),
                schema_data: record.schema_data,
                revision_id: record.revision_id,
                audit: record.audit,
            },
        )
        .await?;

        tx.execute(
            sqlx::query(indoc! {r#"
                INSERT INTO public_config_revision_values (managed_value_id, revision_id, value_data)
                VALUES ($1, $2, $3)
            "#})
                .bind(created.managed_value_id)
                .bind(created.current_revision_id)
                .bind(record.value.clone()),
        )
        .await?;

        Ok(SharedConfigRecord {
            shared_config_id: created.managed_value_id,
            environment_id: created.environment_id,
            path: created.path,
            schema_data: created.schema_data,
            revision_id: created.current_revision_id,
            value: record.value,
        })
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl SharedConfigRepo for DbSharedConfigRepo<PostgresPool> {
    async fn create(
        &self,
        record: SharedConfigCreationRecord,
    ) -> Result<SharedConfigRecord, SharedConfigRepoError> {
        self.db_pool
            .with_tx_err(METRICS_SVC_NAME, "create", |tx| {
                Self::create_within_transaction(tx, record).boxed()
            })
            .await
    }

    async fn get_by_id(
        &self,
        shared_config_id: Uuid,
    ) -> Result<Option<SharedConfigRecord>, SharedConfigRepoError> {
        Ok(self.with_ro("get_by_id")
            .fetch_optional_as(
                sqlx::query_as(indoc! {r#"
                    SELECT v.managed_value_id AS shared_config_id, v.environment_id, v.path, v.schema_data, val.revision_id, val.value_data AS value
                    FROM managed_values v
                    JOIN public_config_revision_values val ON val.managed_value_id = v.managed_value_id AND val.revision_id = v.current_revision_id
                    WHERE v.managed_value_id = $1 AND v.deleted_at IS NULL
                "#})
                    .bind(shared_config_id),
            )
            .await?)
    }

    async fn get_for_environment_and_path(
        &self,
        environment_id: Uuid,
        path: Vec<String>,
    ) -> Result<Option<SharedConfigRecord>, SharedConfigRepoError> {
        Ok(self.with_ro("get_for_environment_and_path")
            .fetch_optional_as(
                sqlx::query_as(indoc! {r#"
                    SELECT v.managed_value_id AS shared_config_id, v.environment_id, v.path, v.schema_data, val.revision_id, val.value_data AS value
                    FROM managed_values v
                    JOIN public_config_revision_values val ON val.managed_value_id = v.managed_value_id AND val.revision_id = v.current_revision_id
                    WHERE v.environment_id = $1 AND v.path = $2 AND v.deleted_at IS NULL AND v.owner_kind = 'environment'
                "#})
                    .bind(environment_id)
                    .bind(sqlx::types::Json(path)),
            )
            .await?)
    }
}
