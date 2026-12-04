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

use super::model::environment::{EnvironmentRepoError, EnvironmentWithDetailsRecord};
use crate::repo::card::DbCardRepo;
use crate::repo::model::BindFields;
use crate::repo::model::card::CardRecord;
pub use crate::repo::model::environment::{
    EnvironmentDefaultCardRef, EnvironmentDefaultCardRefRow, EnvironmentExtRecord,
    EnvironmentExtRevisionRecord, EnvironmentRestoreTargetRecord, EnvironmentRevisionRecord,
    EnvironmentScopedExtRevisionRecord, EnvironmentScopedRecord,
};
use crate::repo::model::environment_plugin_grant::EnvironmentPluginGrantRecord;
use crate::repo::model::tool_release::{
    TOOL_RELEASE_LIFECYCLE_PUBLISHED, TOOL_RELEASE_LIFECYCLE_SUPERSEDED,
};
use crate::repo::registry_change::{
    DbRegistryChangeRepo, NewRegistryChangeEvent, RequiresNotificationSignal, RequiresSignalExt,
};
use async_trait::async_trait;
use conditional_trait_gen::trait_gen;
use futures::FutureExt;
use futures::future::BoxFuture;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction, Pool, PoolApi};
use golem_service_base::repo::{
    BindingsStack, PoolLabelledTransaction, RepoError, RepoResult, ResultExt, SqlDateTime,
};
use indoc::{formatdoc, indoc};
use sqlx::{Database, Encode, Row, Type};
use std::collections::BTreeSet;
use std::fmt::Debug;
use tracing::{Instrument, Span, info_span};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvironmentVisibilityFilter {
    All,
    None,
    Scopes(Vec<EnvironmentVisibilityScope>),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EnvironmentVisibilityScope {
    pub account_email: Option<String>,
    pub app_name: Option<String>,
    pub env_name: Option<String>,
}

impl EnvironmentVisibilityScope {
    pub fn account(account_email: impl Into<String>) -> Self {
        Self {
            account_email: Some(account_email.into()),
            app_name: None,
            env_name: None,
        }
    }

    pub fn application(
        account_email: impl Into<String>,
        app_name: impl Into<String>,
        env_name: Option<String>,
    ) -> Self {
        Self {
            account_email: Some(account_email.into()),
            app_name: Some(app_name.into()),
            env_name,
        }
    }

    pub fn any_owner(env_name: Option<String>) -> Self {
        Self {
            account_email: None,
            app_name: None,
            env_name,
        }
    }

    fn subsumes(&self, other: &Self) -> bool {
        optional_field_subsumes(&self.account_email, &other.account_email)
            && optional_field_subsumes(&self.app_name, &other.app_name)
            && optional_field_subsumes(&self.env_name, &other.env_name)
    }

    fn is_all(&self) -> bool {
        self.account_email.is_none() && self.app_name.is_none() && self.env_name.is_none()
    }
}

impl EnvironmentVisibilityFilter {
    pub fn from_scopes(scopes: impl IntoIterator<Item = EnvironmentVisibilityScope>) -> Self {
        let mut normalized: BTreeSet<EnvironmentVisibilityScope> = BTreeSet::new();

        for scope in scopes {
            if scope.is_all() {
                return Self::All;
            }

            if normalized.iter().any(|existing| existing.subsumes(&scope)) {
                continue;
            }

            normalized.retain(|existing| !scope.subsumes(existing));
            normalized.insert(scope);
        }

        if normalized.is_empty() {
            Self::None
        } else {
            Self::Scopes(normalized.into_iter().collect())
        }
    }
}

fn optional_field_subsumes<T: Eq>(left: &Option<T>, right: &Option<T>) -> bool {
    match left {
        Some(left) => right.as_ref().is_some_and(|right| left == right),
        None => true,
    }
}

#[async_trait]
pub trait EnvironmentRepo: Send + Sync {
    async fn get_by_name(
        &self,
        application_id: Uuid,
        name: &str,
    ) -> Result<Option<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError>;

    async fn get_by_id(
        &self,
        environment_id: Uuid,
        include_deleted: bool,
    ) -> Result<Option<EnvironmentExtRevisionRecord>, EnvironmentRepoError>;

    async fn list_by_app(
        &self,
        application_id: Uuid,
    ) -> Result<Vec<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError>;

    async fn create(
        &self,
        application_id: Uuid,
        revision: EnvironmentRevisionRecord,
        default_card: CardRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError>;

    async fn create_with_plugin_grants(
        &self,
        application_id: Uuid,
        revision: EnvironmentRevisionRecord,
        default_card: CardRecord,
        plugin_grants: Vec<EnvironmentPluginGrantRecord>,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError>;

    async fn list_default_card_refs_by_account(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<EnvironmentDefaultCardRef>, EnvironmentRepoError>;

    async fn list_ids_by_account_including_deleted(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<Uuid>, EnvironmentRepoError>;

    async fn get_default_card_ref_by_environment(
        &self,
        environment_id: Uuid,
    ) -> Result<Option<EnvironmentDefaultCardRef>, EnvironmentRepoError>;

    async fn update(
        &self,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError>;

    /// Marks the environment deleted and stores `restore_deadline`, the time until which a restore
    /// can bring it back.
    async fn delete(
        &self,
        revision: EnvironmentRevisionRecord,
        restore_deadline: SqlDateTime,
    ) -> Result<RequiresNotificationSignal<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError>;

    /// The environment, also when it, its application or its account is deleted, with the
    /// deleted state of the application and the account.
    async fn get_restore_target(
        &self,
        environment_id: Uuid,
    ) -> Result<Option<EnvironmentRestoreTargetRecord>, EnvironmentRepoError>;

    /// Clears the deletion and the restore deadline of a deleted environment and writes
    /// `revision` as its next revision. Fails with `ConcurrentModification` when the environment
    /// is not deleted, when the time of the revision is not before the restore deadline, or when
    /// the environment already has a revision with the ID of `revision`. Fails with
    /// `EnvironmentViolatesUniqueness` when a live environment of the application has the same
    /// name.
    async fn restore(
        &self,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError>;

    async fn list_visible_to_account(
        &self,
        account_id: Uuid,
        visibility_filter: &EnvironmentVisibilityFilter,
        account_email: Option<&str>,
        app_name: Option<&str>,
        env_name: Option<&str>,
        include_deleted: bool,
    ) -> Result<Vec<EnvironmentWithDetailsRecord>, EnvironmentRepoError>;
}

pub struct LoggedEnvironmentRepo<Repo: EnvironmentRepo> {
    repo: Repo,
}

static SPAN_NAME: &str = "environment repository";

impl<Repo: EnvironmentRepo> LoggedEnvironmentRepo<Repo> {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }

    fn span_name(application_id: Uuid, name: &str) -> Span {
        info_span!(SPAN_NAME, application_id = %application_id, name)
    }

    fn span_env(environment_id: Uuid) -> Span {
        info_span!(SPAN_NAME, environment_id = %environment_id)
    }

    fn span_app_id(application_id: Uuid) -> Span {
        info_span!(SPAN_NAME, application_id = %application_id)
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Repo: EnvironmentRepo> EnvironmentRepo for LoggedEnvironmentRepo<Repo> {
    async fn get_by_name(
        &self,
        application_id: Uuid,
        name: &str,
    ) -> Result<Option<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError> {
        self.repo
            .get_by_name(application_id, name)
            .instrument(Self::span_name(application_id, name))
            .await
    }

    async fn get_by_id(
        &self,
        environment_id: Uuid,
        include_deleted: bool,
    ) -> Result<Option<EnvironmentExtRevisionRecord>, EnvironmentRepoError> {
        self.repo
            .get_by_id(environment_id, include_deleted)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn list_by_app(
        &self,
        application_id: Uuid,
    ) -> Result<Vec<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError> {
        self.repo
            .list_by_app(application_id)
            .instrument(Self::span_env(application_id))
            .await
    }

    async fn create(
        &self,
        application_id: Uuid,
        revision: EnvironmentRevisionRecord,
        default_card: CardRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        self.repo
            .create(application_id, revision, default_card)
            .instrument(Self::span_app_id(application_id))
            .await
    }

    async fn create_with_plugin_grants(
        &self,
        application_id: Uuid,
        revision: EnvironmentRevisionRecord,
        default_card: CardRecord,
        plugin_grants: Vec<EnvironmentPluginGrantRecord>,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        let span = Self::span_app_id(application_id);
        self.repo
            .create_with_plugin_grants(application_id, revision, default_card, plugin_grants)
            .instrument(span)
            .await
    }

    async fn list_default_card_refs_by_account(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<EnvironmentDefaultCardRef>, EnvironmentRepoError> {
        self.repo
            .list_default_card_refs_by_account(account_id)
            .instrument(info_span!(SPAN_NAME, account_id = %account_id))
            .await
    }

    async fn list_ids_by_account_including_deleted(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<Uuid>, EnvironmentRepoError> {
        self.repo
            .list_ids_by_account_including_deleted(account_id)
            .instrument(info_span!(SPAN_NAME, account_id = %account_id))
            .await
    }

    async fn get_default_card_ref_by_environment(
        &self,
        environment_id: Uuid,
    ) -> Result<Option<EnvironmentDefaultCardRef>, EnvironmentRepoError> {
        self.repo
            .get_default_card_ref_by_environment(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn update(
        &self,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        let span = Self::span_env(revision.environment_id);
        self.repo.update(revision).instrument(span).await
    }

    async fn delete(
        &self,
        revision: EnvironmentRevisionRecord,
        restore_deadline: SqlDateTime,
    ) -> Result<RequiresNotificationSignal<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError>
    {
        let span = Self::span_env(revision.environment_id);
        self.repo
            .delete(revision, restore_deadline)
            .instrument(span)
            .await
    }

    async fn get_restore_target(
        &self,
        environment_id: Uuid,
    ) -> Result<Option<EnvironmentRestoreTargetRecord>, EnvironmentRepoError> {
        self.repo
            .get_restore_target(environment_id)
            .instrument(Self::span_env(environment_id))
            .await
    }

    async fn restore(
        &self,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        let span = Self::span_env(revision.environment_id);
        self.repo.restore(revision).instrument(span).await
    }

    async fn list_visible_to_account(
        &self,
        account_id: Uuid,
        visibility_filter: &EnvironmentVisibilityFilter,
        account_email: Option<&str>,
        app_name: Option<&str>,
        env_name: Option<&str>,
        include_deleted: bool,
    ) -> Result<Vec<EnvironmentWithDetailsRecord>, EnvironmentRepoError> {
        self.repo
            .list_visible_to_account(
                account_id,
                visibility_filter,
                account_email,
                app_name,
                env_name,
                include_deleted,
            )
            .instrument(info_span!(
                SPAN_NAME,
                account_id = %account_id,
                visibility_filter = ?visibility_filter,
                account_email = ?account_email,
                app_name = ?app_name,
                env_name = ?env_name
            ))
            .await
    }
}

pub struct DbEnvironmentRepo<DBP: Pool> {
    db_pool: DBP,
}

static METRICS_SVC_NAME: &str = "environment";

impl<DBP: Pool> DbEnvironmentRepo<DBP> {
    pub fn new(db_pool: DBP) -> Self {
        Self { db_pool }
    }

    pub fn logged(db_pool: DBP) -> LoggedEnvironmentRepo<Self>
    where
        Self: EnvironmentRepo,
    {
        LoggedEnvironmentRepo::new(Self::new(db_pool))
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

impl DbEnvironmentRepo<PostgresPool> {
    pub(crate) async fn lock_in_tx(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        environment_id: Uuid,
    ) -> RepoResult<bool> {
        Ok(tx
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT environment_id
                    FROM environments
                    WHERE environment_id = $1
                        AND deleted_at IS NULL
                    FOR NO KEY UPDATE
                "#})
                .bind(environment_id),
            )
            .await?
            .is_some())
    }
}

impl DbEnvironmentRepo<SqlitePool> {
    pub(crate) async fn lock_in_tx(
        tx: &mut PoolLabelledTransaction<SqlitePool>,
        environment_id: Uuid,
    ) -> RepoResult<bool> {
        // SQLite serializes write transactions, so no explicit row lock is needed.
        Ok(tx
            .fetch_optional(
                sqlx::query(indoc! { r#"
                    SELECT environment_id
                    FROM environments
                    WHERE environment_id = $1
                        AND deleted_at IS NULL
                "#})
                .bind(environment_id),
            )
            .await?
            .is_some())
    }
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl EnvironmentRepo for DbEnvironmentRepo<PostgresPool> {
    async fn get_by_name(
        &self,
        application_id: Uuid,
        name: &str,
    ) -> Result<Option<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError> {
        let result = self
            .with_ro("get_by_name")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        e.application_id, e.restore_deadline,
                        r.environment_id, r.revision_id, r.name, r.hash,
                        r.created_at, r.created_by, r.deleted,
                        r.compatibility_check, r.tool_compatibility_mode, r.version_check, r.security_overrides,

                        cdr.revision_id as current_deployment_revision,
                        dr.revision_id as current_deployment_deployment_revision,
                        dr.version as current_deployment_deployment_version,
                        dr.hash as current_deployment_deployment_hash
                    FROM environments e
                    JOIN environment_revisions r
                        ON r.environment_id = e.environment_id
                        AND r.revision_id = e.current_revision_id

                    LEFT JOIN current_deployments cd
                        ON cd.environment_id = e.environment_id
                    LEFT JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id
                        AND cdr.revision_id = cd.current_revision_id
                    LEFT JOIN deployment_revisions dr
                        ON dr.environment_id = cdr.environment_id
                        AND dr.revision_id = cdr.deployment_revision_id

                    WHERE
                        e.application_id = $1
                        AND e.name = $2
                        AND e.deleted_at IS NULL
                "# })
                .bind(application_id)
                .bind(name),
            )
            .await?;

        Ok(result)
    }

    async fn get_by_id(
        &self,
        environment_id: Uuid,
        include_deleted: bool,
    ) -> Result<Option<EnvironmentExtRevisionRecord>, EnvironmentRepoError> {
        let result = self
            .with_ro("get_by_id")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        e.name, e.application_id, ap.name AS application_name, e.restore_deadline,
                        r.environment_id, r.revision_id, r.hash,
                        r.created_at, r.created_by, r.deleted,
                        r.compatibility_check, r.tool_compatibility_mode, r.version_check, r.security_overrides,

                        a.account_id as owner_account_id,
                        a.email as owner_account_email,

                        cdr.revision_id as current_deployment_revision,
                        dr.revision_id as current_deployment_deployment_revision,
                        dr.version as current_deployment_deployment_version,
                        dr.hash as current_deployment_deployment_hash
                    FROM accounts a
                    JOIN applications ap
                        ON ap.account_id = a.account_id
                    JOIN environments e
                        ON e.application_id = ap.application_id
                    JOIN environment_revisions r
                        ON r.environment_id = e.environment_id
                        AND r.revision_id = e.current_revision_id

                    LEFT JOIN current_deployments cd
                        ON cd.environment_id = e.environment_id
                    LEFT JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id
                        AND cdr.revision_id = cd.current_revision_id
                    LEFT JOIN deployment_revisions dr
                        ON dr.environment_id = cdr.environment_id
                        AND dr.revision_id = cdr.deployment_revision_id

                    WHERE
                        e.environment_id = $1
                        AND a.deleted_at IS NULL
                        AND ap.deleted_at IS NULL
                        AND ($2 OR e.deleted_at IS NULL)
                "# })
                .bind(environment_id)
                .bind(include_deleted),
            )
            .await?;

        Ok(result)
    }

    async fn list_by_app(
        &self,
        application_id: Uuid,
    ) -> Result<Vec<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError> {
        let result = self
            .with_ro("list_by_owner")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        e.application_id, e.restore_deadline,
                        r.environment_id, r.revision_id, r.name, r.hash,
                        r.created_at, r.created_by, r.deleted,
                        r.compatibility_check, r.tool_compatibility_mode, r.version_check, r.security_overrides,

                        cdr.revision_id as current_deployment_revision,
                        dr.revision_id as current_deployment_deployment_revision,
                        dr.version as current_deployment_deployment_version,
                        dr.hash as current_deployment_deployment_hash
                    FROM environments e
                    JOIN environment_revisions r
                        ON r.environment_id = e.environment_id
                        AND r.revision_id = e.current_revision_id

                    LEFT JOIN current_deployments cd
                        ON cd.environment_id = e.environment_id
                    LEFT JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id
                        AND cdr.revision_id = cd.current_revision_id
                    LEFT JOIN deployment_revisions dr
                        ON dr.environment_id = cdr.environment_id
                        AND dr.revision_id = cdr.deployment_revision_id

                    WHERE
                        e.application_id = $1
                        AND e.deleted_at IS NULL
                    ORDER BY e.name
                "#})
                .bind(application_id),
            )
            .await?;

        Ok(result)
    }

    async fn list_default_card_refs_by_account(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<EnvironmentDefaultCardRef>, EnvironmentRepoError> {
        let rows: Vec<EnvironmentDefaultCardRefRow> = self
            .with_ro("list_default_card_refs_by_account")
            .fetch_all_as(
                sqlx::query_as(indoc! { r#"
                    SELECT e.environment_default_card_id AS card_id,
                           e.environment_id,
                           a.email AS account_email,
                           a.account_id AS account_id,
                           ap.name AS application_name,
                           er.name AS environment_name,
                           c.created_at AS card_created_at,
                           c.expires_at AS card_expires_at,
                           c.system_card AS card_system_card
                    FROM environments e
                    JOIN applications ap ON ap.application_id = e.application_id
                    JOIN accounts a ON a.account_id = ap.account_id
                    JOIN environment_revisions er
                        ON er.environment_id = e.environment_id
                        AND er.revision_id = e.current_revision_id
                    LEFT JOIN cards c ON c.card_id = e.environment_default_card_id
                    WHERE ap.account_id = $1
                        AND e.deleted_at IS NULL
                        AND ap.deleted_at IS NULL
                        AND a.deleted_at IS NULL
                    ORDER BY e.created_at, e.environment_id
                "#})
                .bind(account_id),
            )
            .await?;

        rows.into_iter()
            .map(EnvironmentDefaultCardRef::try_from)
            .collect()
    }

    async fn list_ids_by_account_including_deleted(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<Uuid>, EnvironmentRepoError> {
        let rows = self
            .with_ro("list_ids_by_account_including_deleted")
            .fetch_all(
                sqlx::query(indoc! { r#"
                    SELECT e.environment_id
                    FROM environments e
                    JOIN applications ap ON ap.application_id = e.application_id
                    JOIN accounts a ON a.account_id = ap.account_id
                    WHERE ap.account_id = $1
                      AND a.deleted_at IS NULL
                    ORDER BY e.created_at, e.environment_id
                "#})
                .bind(account_id),
            )
            .await?;

        rows.iter()
            .map(|row| {
                row.try_get("environment_id")
                    .map_err(|error| EnvironmentRepoError::InternalError(error.into()))
            })
            .collect()
    }

    async fn get_default_card_ref_by_environment(
        &self,
        environment_id: Uuid,
    ) -> Result<Option<EnvironmentDefaultCardRef>, EnvironmentRepoError> {
        let row: Option<EnvironmentDefaultCardRefRow> = self
            .with_ro("get_default_card_ref_by_environment")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT e.environment_default_card_id AS card_id,
                           e.environment_id,
                           a.email AS account_email,
                           a.account_id AS account_id,
                           ap.name AS application_name,
                           er.name AS environment_name,
                           c.created_at AS card_created_at,
                           c.expires_at AS card_expires_at,
                           c.system_card AS card_system_card
                    FROM environments e
                    JOIN applications ap ON ap.application_id = e.application_id
                    JOIN accounts a ON a.account_id = ap.account_id
                    JOIN environment_revisions er
                        ON er.environment_id = e.environment_id
                        AND er.revision_id = e.current_revision_id
                    LEFT JOIN cards c ON c.card_id = e.environment_default_card_id
                    WHERE e.environment_id = $1
                        AND e.deleted_at IS NULL
                        AND ap.deleted_at IS NULL
                        AND a.deleted_at IS NULL
                "#})
                .bind(environment_id),
            )
            .await?;

        row.map(EnvironmentDefaultCardRef::try_from).transpose()
    }

    async fn create(
        &self,
        application_id: Uuid,
        revision: EnvironmentRevisionRecord,
        default_card: CardRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        // Note no {access,deletion}-based filtering is done here. That needs to be handled in higher layer before ever calling this function
        self.with_tx_err("create", |tx| async move {
            let default_card = DbCardRepo::<PostgresPool>::create_in_tx(tx, default_card).await?;
            let environment_record: EnvironmentScopedRecord = tx.fetch_one_as(
                sqlx::query_as(indoc! { r#"
                    INSERT INTO environments
                      (environment_id, name, application_id, created_at, updated_at, deleted_at, modified_by, current_revision_id, environment_default_card_id)
                    VALUES
                      ($1, $2, $3, $4, $4, NULL, $5, 0, $6)
                    RETURNING
                      environment_id,
                      name,
                      application_id,
                      created_at,
                      updated_at,
                      deleted_at,
                      modified_by,
                      current_revision_id,
                      restore_deadline,
                      NULL AS current_deployment_revision,
                      NULL AS current_deployment_deployment_revision,
                      NULL AS current_deployment_deployment_version,
                      NULL AS current_deployment_deployment_hash;
                "# })
                    .bind(revision.environment_id)
                    .bind(&revision.name)
                    .bind(application_id)
                    .bind(&revision.audit.created_at)
                    .bind(revision.audit.created_by)
                    .bind(default_card.card_id)
            ).await
            .to_error_on_unique_violation(EnvironmentRepoError::EnvironmentViolatesUniqueness)?;

            let revision = Self::insert_revision(tx, revision).await?;

            Ok(EnvironmentScopedExtRevisionRecord {
                application_id,
                restore_deadline: environment_record.restore_deadline,
                revision,
                current_deployment_revision: environment_record.current_deployment_revision,
                current_deployment_deployment_revision: environment_record.current_deployment_deployment_revision,
                current_deployment_deployment_version: environment_record.current_deployment_deployment_version,
                current_deployment_deployment_hash: environment_record.current_deployment_deployment_hash
            })
        }.boxed()).await
    }

    async fn create_with_plugin_grants(
        &self,
        application_id: Uuid,
        revision: EnvironmentRevisionRecord,
        default_card: CardRecord,
        plugin_grants: Vec<EnvironmentPluginGrantRecord>,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        self.with_tx_err("create_with_plugin_grants", |tx| async move {
            let default_card = DbCardRepo::<PostgresPool>::create_in_tx(tx, default_card).await?;
            let environment_record: EnvironmentScopedRecord = tx.fetch_one_as(
                sqlx::query_as(indoc! { r#"
                    INSERT INTO environments
                      (environment_id, name, application_id, created_at, updated_at, deleted_at, modified_by, current_revision_id, environment_default_card_id)
                    VALUES
                      ($1, $2, $3, $4, $4, NULL, $5, 0, $6)
                    RETURNING
                      environment_id,
                      name,
                      application_id,
                      created_at,
                      updated_at,
                      deleted_at,
                      modified_by,
                      current_revision_id,
                      restore_deadline,
                      NULL AS current_deployment_revision,
                      NULL AS current_deployment_deployment_revision,
                      NULL AS current_deployment_deployment_version,
                      NULL AS current_deployment_deployment_hash;
                "# })
                    .bind(revision.environment_id)
                    .bind(&revision.name)
                    .bind(application_id)
                    .bind(&revision.audit.created_at)
                    .bind(revision.audit.created_by)
                    .bind(default_card.card_id)
            ).await
            .to_error_on_unique_violation(EnvironmentRepoError::EnvironmentViolatesUniqueness)?;

            let revision = Self::insert_revision(tx, revision).await?;

            for grant in plugin_grants {
                tx.execute(
                    sqlx::query(indoc! {r#"
                        INSERT INTO environment_plugin_grants (
                            environment_plugin_grant_id, environment_id, plugin_id,
                            created_at, created_by, deleted_at, deleted_by
                        )
                        VALUES ($1, $2, $3, $4, $5, $6, $7)
                        ON CONFLICT (environment_id, plugin_id) WHERE deleted_at IS NULL DO NOTHING
                    "#})
                    .bind(grant.environment_plugin_grant_id)
                    .bind(grant.environment_id)
                    .bind(grant.plugin_id)
                    .bind_immutable_audit(grant.audit),
                ).await
                .map_err(|e| EnvironmentRepoError::InternalError(e.into()))?;
            }

            Ok(EnvironmentScopedExtRevisionRecord {
                application_id,
                restore_deadline: environment_record.restore_deadline,
                revision,
                current_deployment_revision: environment_record.current_deployment_revision,
                current_deployment_deployment_revision: environment_record.current_deployment_deployment_revision,
                current_deployment_deployment_version: environment_record.current_deployment_deployment_version,
                current_deployment_deployment_hash: environment_record.current_deployment_deployment_hash
            })
        }.boxed()).await
    }

    async fn update(
        &self,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        self.with_tx_err("update", |tx| {
            async move {
                if revision.version_check
                    && (tx
                        .fetch_optional(
                            sqlx::query(indoc! { r#"
                                SELECT etg.environment_tool_grant_id
                                FROM environment_tool_grants etg
                                JOIN tool_releases tr
                                    ON tr.tool_release_id = etg.tool_release_id
                                WHERE etg.environment_id = $1
                                    AND etg.deleted_at IS NULL
                                    AND NOT tr.immutable
                                    AND tr.lifecycle IN ($2, $3)
                                LIMIT 1
                            "#})
                            .bind(revision.environment_id)
                            .bind(TOOL_RELEASE_LIFECYCLE_PUBLISHED)
                            .bind(TOOL_RELEASE_LIFECYCLE_SUPERSEDED),
                        )
                        .await?
                        .is_some()
                        || tx
                            .fetch_optional(
                                sqlx::query(indoc! { r#"
                                    SELECT etmg.environment_tool_middleware_grant_id
                                    FROM environment_tool_middleware_grants etmg
                                    JOIN tool_middleware_releases tmr
                                        ON tmr.tool_middleware_release_id = etmg.tool_middleware_release_id
                                    WHERE etmg.environment_id = $1
                                        AND etmg.deleted_at IS NULL
                                        AND NOT tmr.immutable
                                        AND tmr.lifecycle IN ($2, $3)
                                    LIMIT 1
                                "#})
                                .bind(revision.environment_id)
                                .bind(TOOL_RELEASE_LIFECYCLE_PUBLISHED)
                                .bind(TOOL_RELEASE_LIFECYCLE_SUPERSEDED),
                            )
                            .await?
                            .is_some())
                {
                    return Err(EnvironmentRepoError::MutableToolGrantsInVersionCheckedEnvironment);
                }

                let revision: EnvironmentRevisionRecord =
                    Self::insert_revision(tx, revision).await?;

                // TODO: atomic:
                //       should use something like:
                //         WITH updated AS (
                //            UPDATE..
                //            RETURNING..
                //         )
                //         SELECT -- with joins...
                //       so we avoid selecting the same tables multiple times, same goes for logical DELETE

                // Note no {access,deletion}-based filtering is done here. That needs to be handled in higher layer before ever calling this function
                let environment_record: EnvironmentScopedRecord = tx
                    .fetch_optional_as(
                        sqlx::query_as(indoc! { r#"
                        UPDATE environments
                        SET name = $1,
                            updated_at = $2,
                            modified_by = $3,
                            current_revision_id = $4
                        WHERE environment_id = $5
                        RETURNING
                            environment_id,
                            name,
                            application_id,
                            created_at,
                            updated_at,
                            deleted_at,
                            modified_by,
                            current_revision_id,
                            restore_deadline,

                            -- Current deployment info
                            (
                                SELECT cd.current_revision_id
                                FROM current_deployments cd
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_revision,

                            (
                                SELECT cdr.deployment_revision_id
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_revision,

                            (
                                SELECT dr.version
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                JOIN deployment_revisions dr
                                    ON dr.environment_id = cdr.environment_id
                                    AND dr.revision_id = cdr.deployment_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_version,

                            (
                                SELECT dr.hash
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                JOIN deployment_revisions dr
                                    ON dr.environment_id = cdr.environment_id
                                    AND dr.revision_id = cdr.deployment_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_hash;
                    "#})
                        .bind(&revision.name)
                        .bind(&revision.audit.created_at)
                        .bind(revision.audit.created_by)
                        .bind(revision.revision_id)
                        .bind(revision.environment_id),
                    )
                    .await
                    .to_error_on_unique_violation(
                        EnvironmentRepoError::EnvironmentViolatesUniqueness,
                    )?
                    .ok_or(EnvironmentRepoError::ConcurrentModification)?;

                Ok(EnvironmentScopedExtRevisionRecord {
                    application_id: environment_record.application_id,
                    restore_deadline: environment_record.restore_deadline,
                    revision,
                    current_deployment_revision: environment_record.current_deployment_revision,
                    current_deployment_deployment_revision: environment_record
                        .current_deployment_deployment_revision,
                    current_deployment_deployment_version: environment_record
                        .current_deployment_deployment_version,
                    current_deployment_deployment_hash: environment_record
                        .current_deployment_deployment_hash,
                })
            }
            .boxed()
        })
        .await
    }

    async fn delete(
        &self,
        revision: EnvironmentRevisionRecord,
        restore_deadline: SqlDateTime,
    ) -> Result<RequiresNotificationSignal<EnvironmentScopedExtRevisionRecord>, EnvironmentRepoError>
    {
        self.with_tx_err("delete", |tx| {
            async move {
                let revision: EnvironmentRevisionRecord =
                    Self::insert_revision(tx, revision).await?;

                let environment_record: EnvironmentScopedRecord = tx
                    .fetch_optional_as(
                        sqlx::query_as(indoc! { r#"
                        UPDATE environments
                        SET name = $1,
                            updated_at = $2,
                            deleted_at = $2,
                            modified_by = $3,
                            current_revision_id = $4,
                            restore_deadline = $6
                        WHERE environment_id = $5
                        RETURNING
                            environment_id,
                            name,
                            application_id,
                            created_at,
                            updated_at,
                            deleted_at,
                            modified_by,
                            current_revision_id,
                            restore_deadline,

                            -- Current deployment info
                            (
                                SELECT cd.current_revision_id
                                FROM current_deployments cd
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_revision,

                            (
                                SELECT cdr.deployment_revision_id
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_revision,

                            (
                                SELECT dr.version
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                JOIN deployment_revisions dr
                                    ON dr.environment_id = cdr.environment_id
                                    AND dr.revision_id = cdr.deployment_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_version,

                            (
                                SELECT dr.hash
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                JOIN deployment_revisions dr
                                    ON dr.environment_id = cdr.environment_id
                                    AND dr.revision_id = cdr.deployment_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_hash;

                    "#})
                        .bind(&revision.name)
                        .bind(&revision.audit.created_at)
                        .bind(revision.audit.created_by)
                        .bind(revision.revision_id)
                        .bind(revision.environment_id)
                        .bind(restore_deadline),
                    )
                    .await?
                    .ok_or(EnvironmentRepoError::ConcurrentModification)?;

                // Emit an EnvironmentDeleted invalidation event carrying the
                // human-readable app_name and env_name so subscribers can perform
                // targeted cache invalidation without a full flush.
                let app_name_row = tx
                    .fetch_optional(
                        sqlx::query(indoc! { r#"
                            SELECT name FROM applications
                            WHERE application_id = $1
                        "#})
                        .bind(environment_record.application_id),
                    )
                    .await?;
                let app_name: String = app_name_row
                    .as_ref()
                    .and_then(|row| row.try_get::<String, _>("name").ok())
                    .unwrap_or_default();
                let change_event = NewRegistryChangeEvent::environment_deleted(
                    revision.environment_id,
                    app_name,
                    revision.name.clone(),
                );
                DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(tx, &change_event)
                    .await?;

                Ok(EnvironmentScopedExtRevisionRecord {
                    application_id: environment_record.application_id,
                    restore_deadline: environment_record.restore_deadline,
                    revision,
                    current_deployment_revision: environment_record.current_deployment_revision,
                    current_deployment_deployment_revision: environment_record
                        .current_deployment_deployment_revision,
                    current_deployment_deployment_version: environment_record
                        .current_deployment_deployment_version,
                    current_deployment_deployment_hash: environment_record
                        .current_deployment_deployment_hash,
                })
            }
            .boxed()
        })
        .await
        .map(RequiresSignalExt::requires_notification_signal)
    }

    async fn get_restore_target(
        &self,
        environment_id: Uuid,
    ) -> Result<Option<EnvironmentRestoreTargetRecord>, EnvironmentRepoError> {
        let result = self
            .with_ro("get_restore_target")
            .fetch_optional_as(
                sqlx::query_as(indoc! { r#"
                    SELECT
                        e.name, e.application_id, ap.name AS application_name, e.restore_deadline,
                        r.environment_id, r.revision_id, r.hash,
                        r.created_at, r.created_by, r.deleted,
                        r.compatibility_check, r.tool_compatibility_mode, r.version_check, r.security_overrides,

                        a.account_id as owner_account_id,
                        a.email as owner_account_email,

                        cdr.revision_id as current_deployment_revision,
                        dr.revision_id as current_deployment_deployment_revision,
                        dr.version as current_deployment_deployment_version,
                        dr.hash as current_deployment_deployment_hash,

                        e.deleted_at AS environment_deleted_at,
                        ap.deleted_at IS NOT NULL AS application_deleted,
                        a.deleted_at IS NOT NULL AS account_deleted
                    FROM accounts a
                    JOIN applications ap
                        ON ap.account_id = a.account_id
                    JOIN environments e
                        ON e.application_id = ap.application_id
                    JOIN environment_revisions r
                        ON r.environment_id = e.environment_id
                        AND r.revision_id = e.current_revision_id

                    LEFT JOIN current_deployments cd
                        ON cd.environment_id = e.environment_id
                    LEFT JOIN current_deployment_revisions cdr
                        ON cdr.environment_id = cd.environment_id
                        AND cdr.revision_id = cd.current_revision_id
                    LEFT JOIN deployment_revisions dr
                        ON dr.environment_id = cdr.environment_id
                        AND dr.revision_id = cdr.deployment_revision_id

                    WHERE e.environment_id = $1
                "# })
                .bind(environment_id),
            )
            .await?;

        Ok(result)
    }

    async fn restore(
        &self,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentScopedExtRevisionRecord, EnvironmentRepoError> {
        self.with_tx_err("restore", |tx| {
            async move {
                let revision: EnvironmentRevisionRecord =
                    Self::insert_revision(tx, revision).await?;

                // The update checks the deleted state and the deadline again, so that a restore
                // that races another restore, or that reaches the deadline, changes nothing.
                let environment_record: EnvironmentScopedRecord = tx
                    .fetch_optional_as(
                        sqlx::query_as(indoc! { r#"
                        UPDATE environments
                        SET name = $1,
                            updated_at = $2,
                            deleted_at = NULL,
                            restore_deadline = NULL,
                            modified_by = $3,
                            current_revision_id = $4
                        WHERE environment_id = $5
                            AND deleted_at IS NOT NULL
                            AND restore_deadline > $2
                        RETURNING
                            environment_id,
                            name,
                            application_id,
                            created_at,
                            updated_at,
                            deleted_at,
                            modified_by,
                            current_revision_id,
                            restore_deadline,

                            -- Current deployment info
                            (
                                SELECT cd.current_revision_id
                                FROM current_deployments cd
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_revision,

                            (
                                SELECT cdr.deployment_revision_id
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_revision,

                            (
                                SELECT dr.version
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                JOIN deployment_revisions dr
                                    ON dr.environment_id = cdr.environment_id
                                    AND dr.revision_id = cdr.deployment_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_version,

                            (
                                SELECT dr.hash
                                FROM current_deployments cd
                                JOIN current_deployment_revisions cdr
                                    ON cdr.environment_id = cd.environment_id
                                    AND cdr.revision_id = cd.current_revision_id
                                JOIN deployment_revisions dr
                                    ON dr.environment_id = cdr.environment_id
                                    AND dr.revision_id = cdr.deployment_revision_id
                                WHERE cd.environment_id = environments.environment_id
                            ) AS current_deployment_deployment_hash;
                    "#})
                        .bind(&revision.name)
                        .bind(&revision.audit.created_at)
                        .bind(revision.audit.created_by)
                        .bind(revision.revision_id)
                        .bind(revision.environment_id),
                    )
                    .await
                    .to_error_on_unique_violation(
                        EnvironmentRepoError::EnvironmentViolatesUniqueness,
                    )?
                    .ok_or(EnvironmentRepoError::ConcurrentModification)?;

                Ok(EnvironmentScopedExtRevisionRecord {
                    application_id: environment_record.application_id,
                    restore_deadline: environment_record.restore_deadline,
                    revision,
                    current_deployment_revision: environment_record.current_deployment_revision,
                    current_deployment_deployment_revision: environment_record
                        .current_deployment_deployment_revision,
                    current_deployment_deployment_version: environment_record
                        .current_deployment_deployment_version,
                    current_deployment_deployment_hash: environment_record
                        .current_deployment_deployment_hash,
                })
            }
            .boxed()
        })
        .await
    }

    async fn list_visible_to_account(
        &self,
        _account_id: Uuid,
        visibility_filter: &EnvironmentVisibilityFilter,
        account_email: Option<&str>,
        app_name: Option<&str>,
        env_name: Option<&str>,
        include_deleted: bool,
    ) -> Result<Vec<EnvironmentWithDetailsRecord>, EnvironmentRepoError> {
        let mut binding_stack = BindingsStack::new(1);

        let visibility_filter = visibility_filter_sql(visibility_filter, &mut binding_stack);

        let account_email_filter = if let Some(account_email) = account_email {
            let i = binding_stack.push(account_email);
            format!("AND a.email = ${i}")
        } else {
            "".to_string()
        };

        let app_name_filter = if let Some(app_name) = app_name {
            let i = binding_stack.push(app_name);
            format!("AND ap.name = ${i}")
        } else {
            "".to_string()
        };

        let env_name_filter = if let Some(env_name) = env_name {
            let i = binding_stack.push(env_name);
            format!("AND e.name = ${i}")
        } else {
            "".to_string()
        };

        let include_deleted = if include_deleted { "TRUE" } else { "FALSE" };

        let query = formatdoc! { r#"
            SELECT
                -- Environment
                e.environment_id,
                r.revision_id AS environment_revision_id,
                e.name AS environment_name,
                r.compatibility_check AS environment_compatibility_check,
                r.tool_compatibility_mode AS environment_tool_compatibility_mode,
                r.version_check AS environment_version_check,
                r.security_overrides AS environment_security_overrides,
                r.deleted AS environment_deleted,
                e.restore_deadline AS environment_restore_deadline,

                -- Current deployment (optional)
                cdr.revision_id AS current_deployment_revision,
                dr.revision_id AS current_deployment_deployment_revision,
                dr.version AS current_deployment_deployment_version,
                dr.hash AS current_deployment_deployment_hash,

                -- Parent application
                ap.application_id,
                ap.name AS application_name,

                -- Parent account (owner of the application)
                a.account_id,
                ar.name AS account_name,
                ar.email AS account_email

            FROM accounts a
            INNER JOIN account_revisions ar
                ON ar.account_id = a.account_id
                AND ar.revision_id = a.current_revision_id

            INNER JOIN applications ap
                ON ap.account_id = a.account_id
                AND ap.deleted_at IS NULL

            INNER JOIN environments e
                ON e.application_id = ap.application_id
                AND ({include_deleted} OR e.deleted_at IS NULL)

            INNER JOIN environment_revisions r
                ON r.environment_id = e.environment_id
                AND r.revision_id = e.current_revision_id

            -- Current deployment
            LEFT JOIN current_deployments cd
                ON cd.environment_id = e.environment_id
            LEFT JOIN current_deployment_revisions cdr
                ON cdr.environment_id = cd.environment_id
                AND cdr.revision_id = cd.current_revision_id
            LEFT JOIN deployment_revisions dr
                ON dr.environment_id = cdr.environment_id
                AND dr.revision_id = cdr.deployment_revision_id

            WHERE
                a.deleted_at IS NULL
                {visibility_filter}
                {account_email_filter}
                {app_name_filter}
                {env_name_filter}
            ORDER BY a.email, ap.name, e.name
        "#};

        let query_as = binding_stack.apply(sqlx::query_as(&query));

        let result = self
            .with_ro("list_visible_to_account")
            .fetch_all_as(query_as)
            .await?;

        Ok(result)
    }
}

fn visibility_filter_sql<'q, DB: Database, R>(
    visibility_filter: &EnvironmentVisibilityFilter,
    binding_stack: &mut BindingsStack<'q, DB, R>,
) -> String
where
    String: Encode<'q, DB> + Type<DB>,
{
    match visibility_filter {
        EnvironmentVisibilityFilter::All => "".to_string(),
        EnvironmentVisibilityFilter::None => "AND 1 = 0".to_string(),
        EnvironmentVisibilityFilter::Scopes(scopes) => {
            let clauses = scopes
                .iter()
                .map(|scope| visibility_scope_sql(scope, binding_stack))
                .collect::<Vec<_>>()
                .join(" OR ");

            format!("AND ({clauses})")
        }
    }
}

fn visibility_scope_sql<'q, DB: Database, R>(
    scope: &EnvironmentVisibilityScope,
    binding_stack: &mut BindingsStack<'q, DB, R>,
) -> String
where
    String: Encode<'q, DB> + Type<DB>,
{
    let mut conditions = Vec::new();

    if let Some(account_email) = &scope.account_email {
        let i = binding_stack.push(account_email.clone());
        conditions.push(format!("a.email = ${i}"));
    }

    if let Some(app_name) = &scope.app_name {
        let i = binding_stack.push(app_name.clone());
        conditions.push(format!("ap.name = ${i}"));
    }

    if let Some(env_name) = &scope.env_name {
        let i = binding_stack.push(env_name.clone());
        conditions.push(format!("e.name = ${i}"));
    }

    if conditions.is_empty() {
        "1 = 1".to_string()
    } else {
        format!("({})", conditions.join(" AND "))
    }
}

#[async_trait]
trait EnvironmentRepoInternal: EnvironmentRepo {
    type Db: Database;
    type Tx: LabelledPoolTransaction;

    async fn insert_revision(
        tx: &mut Self::Tx,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentRevisionRecord, EnvironmentRepoError>;
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
#[async_trait]
#[golem_async_trait::region_simple]
impl EnvironmentRepoInternal for DbEnvironmentRepo<PostgresPool> {
    type Db = <PostgresPool as Pool>::Db;
    type Tx = <<PostgresPool as Pool>::LabelledApi as LabelledPoolApi>::LabelledTransaction;

    async fn insert_revision(
        tx: &mut Self::Tx,
        revision: EnvironmentRevisionRecord,
    ) -> Result<EnvironmentRevisionRecord, EnvironmentRepoError> {
        let revision = revision.with_updated_hash()?;

        let revision = tx.fetch_one_as(sqlx::query_as(indoc! { r#"
            INSERT INTO environment_revisions
            (environment_id, revision_id, name, hash, created_at, created_by, deleted, compatibility_check, tool_compatibility_mode, version_check, security_overrides)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            RETURNING environment_id, revision_id, name, hash, created_at, created_by, deleted, compatibility_check, tool_compatibility_mode, version_check, security_overrides
        "# })
            .bind(revision.environment_id)
            .bind(revision.revision_id)
            .bind(revision.name)
            .bind(revision.hash)
            .bind_deletable_revision_audit(revision.audit)
            .bind(revision.compatibility_check)
            .bind(revision.tool_compatibility_mode)
            .bind(revision.version_check)
            .bind(revision.security_overrides))
            .await
            .to_error_on_unique_violation(EnvironmentRepoError::ConcurrentModification)?;

        Ok(revision)
    }
}
