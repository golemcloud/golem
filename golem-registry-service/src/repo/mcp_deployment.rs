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

use crate::repo::model::BindFields;
use crate::repo::model::mcp_deployment::{
    McpDeploymentAuthExtRevisionRecord, McpDeploymentExtRevisionRecord, McpDeploymentRepoError,
    McpDeploymentRevisionIdentityRecord, McpDeploymentRevisionRecord,
};
use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::FutureExt;
use futures::future::BoxFuture;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction, Pool, PoolApi};
use golem_service_base::repo::SqlDateTime;
use golem_service_base::repo::{RepoError, RepoResult, ResultExt};
use indoc::indoc;
use sqlx::Database;
use std::fmt::Debug;
use tracing::{Instrument, Span, info_span};
use uuid::Uuid;

#[async_trait]
pub trait McpDeploymentRepo: Send + Sync {
    async fn create(
        &self,
        environment_id: Uuid,
        domain: &str,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentExtRevisionRecord, McpDeploymentRepoError>;

    async fn update(
        &self,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentExtRevisionRecord, McpDeploymentRepoError>;

    async fn delete(
        &self,
        user_account_id: Uuid,
        mcp_deployment_id: Uuid,
        revision_id: i64,
    ) -> Result<(), McpDeploymentRepoError>;

    async fn get_staged_by_id(
        &self,
        mcp_deployment_id: Uuid,
    ) -> RepoResult<Option<McpDeploymentAuthExtRevisionRecord>>;

    async fn get_staged_by_domain(
        &self,
        environment_id: Uuid,
        domain: &str,
    ) -> RepoResult<Option<McpDeploymentExtRevisionRecord>>;

    async fn get_by_id_and_revision(
        &self,
        mcp_deployment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<McpDeploymentAuthExtRevisionRecord>>;

    async fn list_staged(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<McpDeploymentExtRevisionRecord>>;

    async fn list_by_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<McpDeploymentExtRevisionRecord>>;

    async fn get_in_deployment_by_domain(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        domain: &str,
    ) -> RepoResult<Option<McpDeploymentExtRevisionRecord>>;
}

pub struct LoggedMcpDeploymentRepo<Repo: McpDeploymentRepo> {
    repo: Repo,
}

static SPAN_NAME: &str = "mcp_deployment repository";

impl<Repo: McpDeploymentRepo> LoggedMcpDeploymentRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }

    fn span_name(environment_id: Uuid, domain: &str) -> Span {
        info_span!(SPAN_NAME, environment_id = %environment_id, domain)
    }

    fn span_env(environment_id: Uuid) -> Span {
        info_span!(SPAN_NAME, environment_id = %environment_id)
    }

    fn span_env_and_deployment(environment_id: Uuid, deployment_revision_id: i64) -> Span {
        info_span!(SPAN_NAME, environment_id = %environment_id, deployment_revision_id)
    }

    fn span_id(mcp_deployment_id: Uuid) -> Span {
        info_span!(SPAN_NAME, mcp_deployment_id = %mcp_deployment_id)
    }

    fn span_id_and_revision(mcp_deployment_id: Uuid, revision_id: i64) -> Span {
        info_span!(SPAN_NAME, mcp_deployment_id = %mcp_deployment_id, revision_id)
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: McpDeploymentRepo> McpDeploymentRepo for LoggedMcpDeploymentRepo<Repo> {
    async fn create(
        &self,
        environment_id: Uuid,
        domain: &str,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentExtRevisionRecord, McpDeploymentRepoError> {
        self.repo
            .create(environment_id, domain, revision)
            .instrument(Self::span_name(environment_id, domain))
            .await
    }

    async fn update(
        &self,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentExtRevisionRecord, McpDeploymentRepoError> {
        let span = Self::span_id(revision.mcp_deployment_id);
        self.repo.update(revision).instrument(span).await
    }

    async fn delete(
        &self,
        user_account_id: Uuid,
        mcp_deployment_id: Uuid,
        revision_id: i64,
    ) -> Result<(), McpDeploymentRepoError> {
        self.repo
            .delete(user_account_id, mcp_deployment_id, revision_id)
            .instrument(Self::span_id(mcp_deployment_id))
            .await
    }

    async fn get_staged_by_id(
        &self,
        mcp_deployment_id: Uuid,
    ) -> RepoResult<Option<McpDeploymentAuthExtRevisionRecord>> {
        self.repo
            .get_staged_by_id(mcp_deployment_id)
            .instrument(Self::span_id(mcp_deployment_id))
            .await
    }

    async fn get_staged_by_domain(
        &self,
        environment_id: Uuid,
        domain: &str,
    ) -> RepoResult<Option<McpDeploymentExtRevisionRecord>> {
        self.repo
            .get_staged_by_domain(environment_id, domain)
            .instrument(Self::span_name(environment_id, domain))
            .await
    }

    async fn get_by_id_and_revision(
        &self,
        mcp_deployment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<McpDeploymentAuthExtRevisionRecord>> {
        self.repo
            .get_by_id_and_revision(mcp_deployment_id, revision_id)
            .instrument(Self::span_id_and_revision(mcp_deployment_id, revision_id))
            .await
    }

    async fn list_staged(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<McpDeploymentExtRevisionRecord>> {
        self.repo
            .list_staged(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn list_by_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<McpDeploymentExtRevisionRecord>> {
        self.repo
            .list_by_deployment(environment_id, deployment_revision_id)
            .instrument(Self::span_env_and_deployment(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }

    async fn get_in_deployment_by_domain(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        domain: &str,
    ) -> RepoResult<Option<McpDeploymentExtRevisionRecord>> {
        self.repo
            .get_in_deployment_by_domain(environment_id, deployment_revision_id, domain)
            .instrument(Self::span_env_and_deployment(
                environment_id,
                deployment_revision_id,
            ))
            .await
    }
}

pub struct DbMcpDeploymentRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "mcp_deployment_repo";

impl<DBP: Pool> DbMcpDeploymentRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: DBP) -> LoggedMcpDeploymentRepo<Self>
    where
        Self: McpDeploymentRepo,
    {
        LoggedMcpDeploymentRepo::new(Self::new(db_pool))
    }

    fn with_ro(&self, api_name: &'static str) -> DBP::LabelledApi {
        self.db_pool.with_ro(METRICS_SVC_NAME, api_name)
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
#[async_trait]
#[golem_async_trait::region_simple]
impl McpDeploymentRepo for DbMcpDeploymentRepo<PostgresPool> {
    async fn create(
        &self,
        environment_id: Uuid,
        domain: &str,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentExtRevisionRecord, McpDeploymentRepoError> {
        let opt_deleted_revision: Option<McpDeploymentRevisionIdentityRecord> = self
            .with_ro("create - get opt deleted")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.mcp_deployment_id, m.domain, mr.revision_id, mr.hash
                    FROM mcp_deployments m
                    JOIN mcp_deployment_revisions mr
                        ON m.mcp_deployment_id = mr.mcp_deployment_id
                            AND m.current_revision_id = mr.revision_id
                    WHERE m.environment_id = $1 AND m.domain = $2 AND m.deleted_at IS NOT NULL
                "#})
                .bind(environment_id)
                .bind(domain),
            )
            .await?;

        if let Some(deleted_revision) = opt_deleted_revision {
            let recreated_revision = revision.for_recreation(
                deleted_revision.mcp_deployment_id,
                deleted_revision.revision_id,
            )?;
            return self.update(recreated_revision).await;
        }

        let domain = domain.to_owned();

        self.with_tx_err("create", |tx| {
            async move {
                tx
                    .execute(
                        sqlx::query(indoc! { r#"
                            INSERT INTO mcp_deployments
                            (mcp_deployment_id, environment_id, domain, created_at, deleted_at, modified_by, current_revision_id)
                            VALUES ($1, $2, $3, $4, NULL, $5, 0)
                        "# })
                        .bind(revision.mcp_deployment_id)
                        .bind(environment_id)
                        .bind(&domain)
                        .bind(&revision.audit.created_at)
                        .bind(revision.audit.created_by),
                    )
                    .await
                    .to_error_on_unique_violation(McpDeploymentRepoError::McpDeploymentViolatesUniqueness)?;

                let revision = Self::insert_revision(tx, revision).await?;

                Ok(McpDeploymentExtRevisionRecord {
                    environment_id,
                    domain,
                    entity_created_at: revision.audit.created_at.clone(),
                    revision,
                })
            }
            .boxed()
        })
        .await
    }

    async fn update(
        &self,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentExtRevisionRecord, McpDeploymentRepoError> {
        self.with_tx_err("update", |tx| {
            async move {
                let revision = Self::insert_revision(tx, revision).await?;

                let mcp_deployment: (Uuid, SqlDateTime, String) = tx
                    .fetch_one_as(
                        sqlx::query_as(indoc! { r#"
                            UPDATE mcp_deployments
                            SET current_revision_id = $1, modified_by = $2, deleted_at = NULL
                            WHERE mcp_deployment_id = $3
                            RETURNING environment_id, created_at, domain
                        "# })
                        .bind(revision.revision_id)
                        .bind(revision.audit.created_by)
                        .bind(revision.mcp_deployment_id),
                    )
                    .await?;

                Ok(McpDeploymentExtRevisionRecord {
                    environment_id: mcp_deployment.0,
                    domain: mcp_deployment.2,
                    entity_created_at: mcp_deployment.1,
                    revision,
                })
            }
            .boxed()
        })
        .await
    }

    async fn delete(
        &self,
        user_account_id: Uuid,
        mcp_deployment_id: Uuid,
        revision_id: i64,
    ) -> Result<(), McpDeploymentRepoError> {
        self.with_tx_err("delete", |tx| {
            async move {
                let revision: McpDeploymentRevisionRecord = Self::insert_revision(
                    tx,
                    McpDeploymentRevisionRecord::deletion(
                        user_account_id,
                        mcp_deployment_id,
                        revision_id,
                    )?,
                )
                .await?;

                tx.execute(
                    sqlx::query(indoc! { r#"
                        UPDATE mcp_deployments
                        SET deleted_at = $1, modified_by = $2, current_revision_id = $3
                        WHERE mcp_deployment_id = $4
                    "# })
                    .bind(&revision.audit.created_at)
                    .bind(revision.audit.created_by)
                    .bind(revision.revision_id)
                    .bind(revision.mcp_deployment_id),
                )
                .await?;

                Ok(())
            }
            .boxed()
        })
        .await
    }

    async fn get_staged_by_id(
        &self,
        mcp_deployment_id: Uuid,
    ) -> RepoResult<Option<McpDeploymentAuthExtRevisionRecord>> {
        self.with_ro("get_staged_by_id")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.environment_id, m.domain, mr.mcp_deployment_id,
                        mr.revision_id, mr.hash, mr.data,
                        mr.created_at, mr.created_by, mr.deleted,
                        m.created_at as entity_created_at,
                        er.name AS environment_name,
                        ap.application_id,
                        ap.name AS application_name,
                        ap.account_id AS owner_account_id,
                        a.email AS owner_account_email
                    FROM mcp_deployments m
                    JOIN environments e
                        ON e.environment_id = m.environment_id
                    JOIN environment_revisions er
                        ON er.environment_id = e.environment_id
                            AND er.revision_id = e.current_revision_id
                    JOIN applications ap
                        ON ap.application_id = e.application_id
                    JOIN accounts a
                        ON a.account_id = ap.account_id
                    JOIN mcp_deployment_revisions mr
                        ON m.mcp_deployment_id = mr.mcp_deployment_id
                            AND m.current_revision_id = mr.revision_id
                    WHERE m.mcp_deployment_id = $1
                        AND m.deleted_at IS NULL
                        AND e.deleted_at IS NULL
                        AND ap.deleted_at IS NULL
                        AND a.deleted_at IS NULL
                "# })
                .bind(mcp_deployment_id),
            )
            .await
    }

    async fn get_staged_by_domain(
        &self,
        environment_id: Uuid,
        domain: &str,
    ) -> RepoResult<Option<McpDeploymentExtRevisionRecord>> {
        self.with_ro("get_staged_by_domain")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.environment_id, m.domain, mr.mcp_deployment_id,
                        mr.revision_id, mr.hash, mr.data,
                        mr.created_at, mr.created_by, mr.deleted,
                        m.created_at as entity_created_at
                    FROM mcp_deployments m
                    JOIN mcp_deployment_revisions mr
                        ON m.mcp_deployment_id = mr.mcp_deployment_id
                            AND m.current_revision_id = mr.revision_id
                    WHERE m.environment_id = $1 AND m.domain = $2 AND m.deleted_at IS NULL
                "# })
                .bind(environment_id)
                .bind(domain),
            )
            .await
    }

    async fn get_by_id_and_revision(
        &self,
        mcp_deployment_id: Uuid,
        revision_id: i64,
    ) -> RepoResult<Option<McpDeploymentAuthExtRevisionRecord>> {
        self.with_ro("get_by_id_and_revision")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.environment_id, m.domain, mr.mcp_deployment_id,
                        mr.revision_id, mr.hash, mr.data,
                        mr.created_at, mr.created_by, mr.deleted,
                        m.created_at as entity_created_at,
                        er.name AS environment_name,
                        ap.application_id,
                        ap.name AS application_name,
                        ap.account_id AS owner_account_id,
                        a.email AS owner_account_email
                    FROM mcp_deployments m
                    JOIN environments e
                        ON e.environment_id = m.environment_id
                    JOIN environment_revisions er
                        ON er.environment_id = e.environment_id
                            AND er.revision_id = e.current_revision_id
                    JOIN applications ap
                        ON ap.application_id = e.application_id
                    JOIN accounts a
                        ON a.account_id = ap.account_id
                    JOIN mcp_deployment_revisions mr
                        ON m.mcp_deployment_id = mr.mcp_deployment_id
                    WHERE m.mcp_deployment_id = $1
                        AND mr.revision_id = $2
                        AND e.deleted_at IS NULL
                        AND ap.deleted_at IS NULL
                        AND a.deleted_at IS NULL
                "# })
                .bind(mcp_deployment_id)
                .bind(revision_id),
            )
            .await
    }

    async fn list_staged(
        &self,
        environment_id: Uuid,
    ) -> RepoResult<Vec<McpDeploymentExtRevisionRecord>> {
        self.with_ro("list_staged")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.environment_id, m.domain, mr.mcp_deployment_id,
                        mr.revision_id, mr.hash, mr.data,
                        mr.created_at, mr.created_by, mr.deleted,
                        m.created_at as entity_created_at
                    FROM mcp_deployments m
                    JOIN mcp_deployment_revisions mr
                        ON m.mcp_deployment_id = mr.mcp_deployment_id
                            AND m.current_revision_id = mr.revision_id
                    WHERE m.environment_id = $1 AND m.deleted_at IS NULL
                    ORDER BY m.domain
                "# })
                .bind(environment_id),
            )
            .await
    }

    async fn list_by_deployment(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
    ) -> RepoResult<Vec<McpDeploymentExtRevisionRecord>> {
        self.with_ro("list_by_deployment")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.environment_id, m.domain, mr.mcp_deployment_id,
                        mr.revision_id, mr.hash, mr.data,
                        mr.created_at, mr.created_by, mr.deleted,
                        m.created_at as entity_created_at
                    FROM mcp_deployments m
                    JOIN mcp_deployment_revisions mr ON m.mcp_deployment_id = mr.mcp_deployment_id
                    JOIN deployment_mcp_deployment_revisions dmdr
                        ON dmdr.mcp_deployment_id = mr.mcp_deployment_id
                            AND dmdr.mcp_deployment_revision_id = mr.revision_id
                    WHERE dmdr.environment_id = $1 AND dmdr.deployment_revision_id = $2
                    ORDER BY m.domain
                "# })
                .bind(environment_id)
                .bind(deployment_revision_id),
            )
            .await
    }

    async fn get_in_deployment_by_domain(
        &self,
        environment_id: Uuid,
        deployment_revision_id: i64,
        domain: &str,
    ) -> RepoResult<Option<McpDeploymentExtRevisionRecord>> {
        self.with_ro("get_in_deployment_by_domain")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT m.environment_id, m.domain, mr.mcp_deployment_id,
                        mr.revision_id, mr.hash, mr.data,
                        mr.created_at, mr.created_by, mr.deleted,
                        m.created_at as entity_created_at
                    FROM mcp_deployments m
                    JOIN mcp_deployment_revisions mr ON m.mcp_deployment_id = mr.mcp_deployment_id
                    JOIN deployment_mcp_deployment_revisions dmdr
                        ON dmdr.mcp_deployment_id = mr.mcp_deployment_id
                            AND dmdr.mcp_deployment_revision_id = mr.revision_id
                    WHERE dmdr.environment_id = $1 AND dmdr.deployment_revision_id = $2 AND m.domain = $3
                "# })
                .bind(environment_id)
                .bind(deployment_revision_id)
                .bind(domain),
            )
            .await
    }
}

#[async_trait]
trait McpDeploymentRepoInternal: McpDeploymentRepo {
    type Db: Database;
    type Tx: LabelledPoolTransaction;

    async fn insert_revision(
        tx: &mut Self::Tx,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentRevisionRecord, McpDeploymentRepoError>;
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl McpDeploymentRepoInternal for DbMcpDeploymentRepo<PostgresPool> {
    type Db = <PostgresPool as Pool>::Db;
    type Tx = <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction;

    async fn insert_revision(
        tx: &mut Self::Tx,
        revision: McpDeploymentRevisionRecord,
    ) -> Result<McpDeploymentRevisionRecord, McpDeploymentRepoError> {
        let revision = revision.with_updated_hash()?;
        tx.fetch_one_as(
            sqlx::query_as(indoc! { r#"
                    INSERT INTO mcp_deployment_revisions
                    (mcp_deployment_id, revision_id, data,
                        hash, created_at, created_by, deleted)
                    VALUES ($1, $2, $3, $4, $5, $6, $7)
                    RETURNING mcp_deployment_id, revision_id, hash,
                        created_at, created_by, deleted, data
                "# })
            .bind(revision.mcp_deployment_id)
            .bind(revision.revision_id)
            .bind(&revision.data)
            .bind(revision.hash)
            .bind_deletable_revision_audit(revision.audit),
        )
        .await
        .to_error_on_unique_violation(McpDeploymentRepoError::ConcurrentModification)
    }
}
