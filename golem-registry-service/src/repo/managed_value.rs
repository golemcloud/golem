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

use super::model::BindFields;
use super::model::audit::DeletableRevisionAuditFields;
use super::model::managed_values::{
    ManagedValueCreationRecord, ManagedValueKind, ManagedValueRecord, ManagedValueRepoError,
};
use conditional_trait_gen::trait_gen;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::db::{Pool, PoolApi};
use golem_service_base::repo::{PoolLabelledTransaction, ResultExt};
use indoc::indoc;
use std::marker::PhantomData;
use uuid::Uuid;

/// The lifecycle that secrets and public config values have in common: identity, revisions and
/// tombstones. It never touches a payload. The typed repositories write and read the payload of
/// their own kind in the same transaction.
pub struct DbManagedValueRepo<DBP: Pool> {
    _pool: PhantomData<DBP>,
}

#[trait_gen(PostgresPool -> PostgresPool, SqlitePool)]
impl DbManagedValueRepo<PostgresPool> {
    /// Inserts the identity and its initial revision.
    pub async fn create_within_transaction(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        record: ManagedValueCreationRecord,
    ) -> Result<ManagedValueRecord, ManagedValueRepoError> {
        let created: ManagedValueRecord = tx
            .fetch_one_as(
                sqlx::query_as(indoc! {r#"
                    INSERT INTO managed_values (managed_value_id, kind, environment_id, path, schema_data, created_at, updated_at, deleted_at, modified_by, current_revision_id, owner_kind, agent_id, agent_fingerprint, agent_type, tool_name)
                    VALUES ($1, $2, $3, $4, $5, $6, $6, NULL, $7, $8, $9, $10, $11, $12, $13)
                    RETURNING managed_value_id, environment_id, path, schema_data, created_at, updated_at, deleted_at, modified_by, current_revision_id, owner_kind, agent_id, agent_fingerprint, agent_type, tool_name
                "#})
                    .bind(record.managed_value_id)
                    .bind(record.kind.as_str())
                    .bind(record.environment_id)
                    .bind(record.path)
                    .bind(record.schema_data)
                    .bind(record.audit.created_at.clone())
                    .bind(record.audit.created_by)
                    .bind(record.revision_id)
                    .bind(record.owner.owner_kind)
                    .bind(record.owner.agent_id)
                    .bind(record.owner.agent_fingerprint)
                    .bind(record.owner.agent_type)
                    .bind(record.owner.tool_name),
            )
            .await
            .to_error_on_unique_violation(ManagedValueRepoError::PathViolatesUniqueness)?;

        Self::insert_revision(
            tx,
            created.managed_value_id,
            record.revision_id,
            record.audit,
        )
        .await?;

        Ok(created)
    }

    /// Moves a live value from the revision before `revision_id` to `revision_id`, and records the
    /// new revision. A deletion audit also marks the identity as deleted.
    ///
    /// The conditional update is the expected-revision check. It takes the row lock first, so of
    /// two writers that expect the same revision, the second one finds no row.
    pub async fn advance_within_transaction(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        kind: ManagedValueKind,
        managed_value_id: Uuid,
        revision_id: i64,
        audit: DeletableRevisionAuditFields,
    ) -> Result<ManagedValueRecord, ManagedValueRepoError> {
        let deleted_at = audit.deleted.then(|| audit.created_at.clone());

        let advanced: ManagedValueRecord = tx
            .fetch_optional_as(
                sqlx::query_as(indoc! {r#"
                    UPDATE managed_values
                    SET updated_at = $1, deleted_at = $2, modified_by = $3, current_revision_id = $4
                    WHERE managed_value_id = $5 AND kind = $6 AND current_revision_id = $7 AND deleted_at IS NULL
                    RETURNING managed_value_id, environment_id, path, schema_data, created_at, updated_at, deleted_at, modified_by, current_revision_id, owner_kind, agent_id, agent_fingerprint, agent_type, tool_name
                "#})
                    .bind(audit.created_at.clone())
                    .bind(deleted_at)
                    .bind(audit.created_by)
                    .bind(revision_id)
                    .bind(managed_value_id)
                    .bind(kind.as_str())
                    .bind(revision_id - 1),
            )
            .await?
            .ok_or(ManagedValueRepoError::ConcurrentModification)?;

        Self::insert_revision(tx, managed_value_id, revision_id, audit).await?;

        Ok(advanced)
    }

    async fn insert_revision(
        tx: &mut PoolLabelledTransaction<PostgresPool>,
        managed_value_id: Uuid,
        revision_id: i64,
        audit: DeletableRevisionAuditFields,
    ) -> Result<(), ManagedValueRepoError> {
        tx.execute(
            sqlx::query(indoc! {r#"
                INSERT INTO managed_value_revisions (managed_value_id, revision_id, created_at, created_by, deleted)
                VALUES ($1, $2, $3, $4, $5)
            "#})
                .bind(managed_value_id)
                .bind(revision_id)
                .bind_deletable_revision_audit(audit),
        )
        .await
        .to_error_on_unique_violation(ManagedValueRepoError::ConcurrentModification)?;

        Ok(())
    }
}
