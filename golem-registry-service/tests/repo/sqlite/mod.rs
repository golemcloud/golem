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

use crate::Tracing;
use crate::repo::{Deps, TestDb};
use golem_registry_service::repo::account::DbAccountRepo;
use golem_registry_service::repo::account_resource_override::DbAccountResourceOverrideRepo;
use golem_registry_service::repo::account_tree::{DbAccountTreeRepo, preview_schema};
use golem_registry_service::repo::account_usage::DbAccountUsageRepo;
use golem_registry_service::repo::agent_secret::DbAgentSecretRepo;
use golem_registry_service::repo::application::DbApplicationRepo;
use golem_registry_service::repo::audit_staging::DbAuditStagingRepo;
use golem_registry_service::repo::component::DbComponentRepo;
use golem_registry_service::repo::deployment::DbDeploymentRepo;
use golem_registry_service::repo::environment::DbEnvironmentRepo;
use golem_registry_service::repo::environment_tool_grant::DbEnvironmentToolGrantRepo;
use golem_registry_service::repo::environment_tool_middleware_grant::DbEnvironmentToolMiddlewareGrantRepo;
use golem_registry_service::repo::http_api_deployment::DbHttpApiDeploymentRepo;
use golem_registry_service::repo::installation::DbInstallationRepo;
use golem_registry_service::repo::mcp_deployment::DbMcpDeploymentRepo;
use golem_registry_service::repo::model::new_repo_uuid;
use golem_registry_service::repo::plan::DbPlanRepo;
use golem_registry_service::repo::plan_storage::DbPlanStorageRepo;
use golem_registry_service::repo::plugin::DbPluginRepo;
use golem_registry_service::repo::registry_change::DbRegistryChangeRepo;
use golem_registry_service::repo::retry_policy::DbRetryPolicyRepo;
use golem_registry_service::repo::tool_middleware_release::DbToolMiddlewareReleaseRepo;
use golem_registry_service::repo::tool_release::DbToolReleaseRepo;
use golem_service_base::db;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::migration::{Migrations, MigrationsDir};
use golem_service_support::config::DbSqliteConfig;
use test_r::test;
use test_r::{inherit_test_dep, test_dep};
use tracing::info;

mod tests;

inherit_test_dep!(Tracing);

#[test]
async fn package_version_repository(deps: &Deps) {
    crate::repo::common::package_version_repository_contract(deps).await;
}

// Deps setup --------------------------------------------------------------------------------------

pub struct SqliteDb {
    pub db_path: String,
    pub pool: SqlitePool,
    _db_dir: tempfile::TempDir,
}

impl SqliteDb {
    pub async fn new() -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("golem-registry-");
        let db_dir = match std::env::var_os("RUST_TEST_TMPDIR") {
            Some(root) => builder.tempdir_in(root),
            None => builder.tempdir(),
        }
        .unwrap();
        let db_path = db_dir
            .path()
            .join(format!("{}.db", new_repo_uuid()))
            .to_string_lossy()
            .into_owned();
        let db_config = DbSqliteConfig {
            database: db_path.clone(),
            max_connections: 3,
            foreign_keys: true,
        };

        db::sqlite::migrate(
            &db_config,
            MigrationsDir::new("db/migration".into()).sqlite_migrations(),
        )
        .await
        .unwrap();
        {
            use sqlx::{ConnectOptions, Connection};
            let mut conn = db_config.connect_options().connect().await.unwrap();
            for script in preview_schema::SQLITE {
                sqlx::raw_sql(script).execute(&mut conn).await.unwrap();
            }
            conn.close().await.unwrap();
        }

        let pool = SqlitePool::configured(&db_config).await.unwrap();

        info!("Created sqlite database pool, database path: {}", db_path);

        Self {
            db_path,
            pool,
            _db_dir: db_dir,
        }
    }
}

#[test_dep(scope = PerWorker)]
async fn db_pool(_tracing: &Tracing) -> SqliteDb {
    SqliteDb::new().await
}

#[test_dep(scope = PerWorker)]
async fn deps(db: &SqliteDb) -> Deps {
    let second_pool = SqlitePool::configured(&DbSqliteConfig {
        database: db.db_path.clone(),
        max_connections: 1,
        foreign_keys: true,
    })
    .await
    .unwrap();
    let deps = Deps {
        account_repo: Box::new(DbAccountRepo::logged(db.pool.clone())),
        account_usage_repo: std::sync::Arc::new(DbAccountUsageRepo::logged(db.pool.clone())),
        account_resource_override_repo: std::sync::Arc::new(DbAccountResourceOverrideRepo::new(
            db.pool.clone(),
        )),
        account_tree_repo: std::sync::Arc::new(DbAccountTreeRepo::logged(db.pool.clone())),
        plan_storage_repo: std::sync::Arc::new(DbPlanStorageRepo::logged(db.pool.clone())),
        agent_secret_repo: Box::new(DbAgentSecretRepo::logged(db.pool.clone())),
        retry_policy_repo: Box::new(DbRetryPolicyRepo::logged(db.pool.clone())),
        audit_staging_repo: Box::new(DbAuditStagingRepo::logged(db.pool.clone())),
        application_repo: Box::new(DbApplicationRepo::logged(db.pool.clone())),
        environment_repo: std::sync::Arc::new(DbEnvironmentRepo::logged(db.pool.clone())),
        blob_storage: std::sync::Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ),
        environment_tool_grant_repo: Box::new(DbEnvironmentToolGrantRepo::logged(db.pool.clone())),
        environment_tool_middleware_grant_repo: Box::new(
            DbEnvironmentToolMiddlewareGrantRepo::logged(db.pool.clone()),
        ),
        plan_repo: Box::new(DbPlanRepo::logged(db.pool.clone())),
        component_repo: Box::new(DbComponentRepo::logged(db.pool.clone())),
        http_api_deployment_repo: Box::new(DbHttpApiDeploymentRepo::logged(db.pool.clone())),
        mcp_deployment_repo: Box::new(DbMcpDeploymentRepo::logged(db.pool.clone())),
        deployment_repo: Box::new(DbHttpApiDeploymentRepo::logged(db.pool.clone())),
        full_deployment_repo: Box::new(DbDeploymentRepo::logged(db.pool.clone())),
        plugin_repo: Box::new(DbPluginRepo::logged(db.pool.clone())),
        registry_change_repo: Box::new(DbRegistryChangeRepo::new(db.pool.clone())),
        tool_release_repo: Box::new(DbToolReleaseRepo::logged(db.pool.clone())),
        tool_middleware_release_repo: Box::new(DbToolMiddlewareReleaseRepo::logged(
            db.pool.clone(),
        )),
        test_db: TestDb::Sqlite(db.pool.clone()),
        routing_test_db: TestDb::Sqlite(second_pool),
    };
    deps.setup().await;
    deps
}

// Test cases --------------------------------------------------------------------------------------

#[test]
async fn permission_share_mutations_invalidate_target_authentication(deps: &Deps, db: &SqliteDb) {
    crate::repo::permission_share::mutations_invalidate_target_authentication(deps, db).await;
}

#[test]
async fn permission_share_invalidation_failure_rolls_back_mutations(deps: &Deps, db: &SqliteDb) {
    crate::repo::permission_share::invalidation_failure_rolls_back_mutations(deps, db).await;
}

#[test]
async fn permission_share_creation_signals_only_after_success(deps: &Deps, db: &SqliteDb) {
    crate::repo::permission_share::creation_signals_only_after_success(deps, db).await;
}

#[test]
async fn test_runtime_card_creation_is_idempotent_and_rejects_conflicts(deps: &Deps) {
    crate::repo::common::test_runtime_card_creation_is_idempotent_and_rejects_conflicts(deps).await;
}

#[test]
async fn test_runtime_card_creation_rejects_system_cards(deps: &Deps) {
    crate::repo::common::test_runtime_card_creation_rejects_system_cards(deps).await;
}

#[test]
async fn test_installation_golem_issuer_is_stored_once(_tracing: &Tracing) {
    let db = SqliteDb::new().await;
    crate::repo::common::test_installation_golem_issuer_is_stored_once(
        &DbInstallationRepo::logged(db.pool.clone()),
    )
    .await;
}

#[test]
async fn test_audit_staging_stores_a_record_once(deps: &Deps) {
    crate::repo::common::test_audit_staging_stores_a_record_once(deps).await;
}

#[test]
async fn test_audit_staging_insert_commits_with_its_transaction(deps: &Deps) {
    crate::repo::common::test_audit_staging_insert_commits_with_its_transaction(deps).await;
}

#[test]
async fn test_audit_staging_keeps_the_record_of_a_decision(deps: &Deps) {
    crate::repo::common::test_audit_staging_keeps_the_record_of_a_decision(deps).await;
}

#[test]
async fn test_audit_staging_fills_the_target_account_from_the_environment(deps: &Deps) {
    crate::repo::common::test_audit_staging_fills_the_target_account_from_the_environment(deps)
        .await;
}

#[test]
async fn test_audit_staging_keeps_the_target_account_of_the_record(deps: &Deps) {
    crate::repo::common::test_audit_staging_keeps_the_target_account_of_the_record(deps).await;
}

#[test]
async fn test_audit_staging_stores_a_record_of_an_unknown_environment_without_an_account(
    deps: &Deps,
) {
    crate::repo::common::test_audit_staging_stores_a_record_of_an_unknown_environment_without_an_account(deps).await;
}

#[test]
async fn test_an_api_token_revoke_writes_one_audit_record(deps: &Deps) {
    crate::repo::common::test_an_api_token_revoke_writes_one_audit_record(deps).await;
}

#[test]
async fn test_an_api_token_revoke_whose_record_cannot_be_written_is_unavailable(deps: &Deps) {
    crate::repo::common::test_an_api_token_revoke_whose_record_cannot_be_written_is_unavailable(
        deps,
    )
    .await;
}

#[test]
async fn test_a_token_listing_writes_one_listing_record(deps: &Deps) {
    crate::repo::common::test_a_token_listing_writes_one_listing_record(deps).await;
}

#[test]
async fn test_a_narrowed_token_listing_hides_rows_without_a_record(deps: &Deps) {
    crate::repo::common::test_a_narrowed_token_listing_hides_rows_without_a_record(deps).await;
}

#[test]
async fn test_a_secret_listing_records_only_the_returned_rows(deps: &Deps) {
    crate::repo::common::test_a_secret_listing_records_only_the_returned_rows(deps).await;
}

#[test]
async fn test_a_listing_whose_record_cannot_be_written_is_unavailable(deps: &Deps) {
    crate::repo::common::test_a_listing_whose_record_cannot_be_written_is_unavailable(deps).await;
}

#[test]
async fn test_an_account_create_writes_one_audit_record(deps: &Deps) {
    crate::repo::common::test_an_account_create_writes_one_audit_record(deps).await;
}

#[test]
async fn test_card_revoke_whose_record_cannot_be_written_is_unavailable_and_keeps_the_card(
    deps: &Deps,
) {
    crate::repo::common::test_card_revoke_whose_record_cannot_be_written_is_unavailable_and_keeps_the_card(deps).await;
}

#[test]
async fn test_runtime_card_creation_requires_system_auth(deps: &Deps) {
    crate::repo::common::test_runtime_card_creation_requires_system_auth(deps).await;
}

#[test]
async fn test_card_store_reads_only_by_holder_or_card_id(deps: &Deps) {
    crate::repo::common::test_card_store_reads_only_by_holder_or_card_id(deps).await;
}

#[test]
async fn test_card_store_keeps_one_record_for_two_installations(deps: &Deps) {
    crate::repo::common::test_card_store_keeps_one_record_for_two_installations(deps).await;
}

#[test]
async fn test_card_store_tombstone_ends_descendants_through_ancestor_lists(deps: &Deps) {
    crate::repo::common::test_card_store_tombstone_ends_descendants_through_ancestor_lists(deps)
        .await;
}

#[test]
async fn test_card_store_keeps_the_full_ancestor_list(deps: &Deps) {
    crate::repo::common::test_card_store_keeps_the_full_ancestor_list(deps).await;
}

#[test]
async fn test_card_store_keeps_invocation_creation_tombstones(deps: &Deps) {
    crate::repo::common::test_card_store_keeps_invocation_creation_tombstones(deps).await;
}

#[test]
async fn test_card_store_revokes_through_a_chain_of_a_thousand_derivations(deps: &Deps) {
    crate::repo::common::test_card_store_revokes_through_a_chain_of_a_thousand_derivations(deps)
        .await;
}

#[test]
async fn test_card_store_writes_no_row_per_agent(deps: &Deps) {
    crate::repo::common::test_card_store_writes_no_row_per_agent(deps).await;
}

#[test]
async fn test_limit_store_roundtrip_and_target_isolation(deps: &Deps) {
    crate::repo::common::test_limit_store_roundtrip_and_target_isolation(deps).await;
}

#[test]
async fn test_limit_changes_require_owner_scope(deps: &Deps) {
    crate::repo::common::test_limit_changes_require_owner_scope(deps).await;
}

#[test]
async fn test_limit_changes_refuse_self_and_enclosing_targets(deps: &Deps) {
    crate::repo::common::test_limit_changes_refuse_self_and_enclosing_targets(deps).await;
}

#[test]
async fn test_limit_survives_redeployment(deps: &Deps) {
    crate::repo::common::test_limit_survives_redeployment(deps).await;
}

#[test]
async fn test_limit_store_refuses_agent_rows(deps: &Deps) {
    crate::repo::common::test_limit_store_refuses_agent_rows(deps).await;
}

#[test]
async fn test_limit_store_accepts_the_longest_deployable_names(deps: &Deps) {
    crate::repo::common::test_limit_store_accepts_the_longest_deployable_names(deps).await;
}

#[test]
async fn test_card_token_hash_only_and_metadata_listing(deps: &Deps) {
    crate::repo::common::test_card_token_hash_only_and_metadata_listing(deps).await;
}

#[test]
async fn test_card_token_format_and_checksum(deps: &Deps) {
    crate::repo::common::test_card_token_format_and_checksum(deps).await;
}

#[test]
async fn test_card_token_malformed_values_do_not_read(deps: &Deps) {
    crate::repo::common::test_card_token_malformed_values_do_not_read(deps).await;
}

#[test]
async fn test_card_token_unique_hash_and_id(deps: &Deps) {
    crate::repo::common::test_card_token_unique_hash_and_id(deps).await;
}

#[test]
async fn test_card_token_creation_rejects_invalid_card_or_expiry(deps: &Deps) {
    crate::repo::common::test_card_token_creation_rejects_invalid_card_or_expiry(deps).await;
}

#[test]
async fn test_card_token_revoke_preserves_card_and_first_time(deps: &Deps) {
    crate::repo::common::test_card_token_revoke_preserves_card_and_first_time(deps).await;
}

#[test]
async fn test_card_token_recovery_failure_prevents_revoke(deps: &Deps) {
    crate::repo::common::test_card_token_recovery_failure_prevents_revoke(deps).await;
}

#[test]
async fn test_card_token_keeps_typed_card_ids(deps: &Deps) {
    crate::repo::common::test_card_token_keeps_typed_card_ids(deps).await;
}

#[test]
async fn test_card_token_accepts_initial_cards_of_any_size(deps: &Deps) {
    crate::repo::common::test_card_token_accepts_initial_cards_of_any_size(deps).await;
}

#[test]
async fn test_card_token_lent_child_copy_and_ancestors(deps: &Deps) {
    crate::repo::common::test_card_token_lent_child_copy_and_ancestors(deps).await;
}

#[test]
async fn test_card_token_final_outcome_ends_only_child_tokens(deps: &Deps) {
    crate::repo::common::test_card_token_final_outcome_ends_only_child_tokens(deps).await;
}

#[test]
async fn test_card_store_accepts_holders_and_initial_cards_of_any_size(deps: &Deps) {
    crate::repo::common::test_card_store_accepts_holders_and_initial_cards_of_any_size(deps).await;
}

#[test]
async fn test_card_store_revoke_racing_store_leaves_a_tombstone(deps: &Deps) {
    crate::repo::common::test_card_store_revoke_racing_store_leaves_a_tombstone(deps).await;
}

#[test]
async fn test_card_store_install_racing_store_leaves_a_wallet_entry(deps: &Deps) {
    crate::repo::common::test_card_store_install_racing_store_leaves_a_wallet_entry(deps).await;
}

#[test]
async fn test_runtime_card_parent_integrity(deps: &Deps) {
    crate::repo::common::test_runtime_card_parent_integrity(deps).await;
}

#[test]
async fn test_card_dag_traversal_deduplicates_diamonds(deps: &Deps) {
    crate::repo::common::test_card_dag_traversal_deduplicates_diamonds(deps).await;
}

#[test]
async fn test_card_dag_revoke_transaction_rolls_back_atomically(deps: &Deps) {
    crate::repo::common::test_card_dag_revoke_transaction_rolls_back_atomically(deps).await;
}

#[test]
async fn test_account_deletion_holds(deps: &Deps) {
    crate::repo::common::test_account_deletion_holds(deps).await;
}

#[test]
async fn test_account_deletion_holds_are_hidden_from_other_users(deps: &Deps) {
    crate::repo::common::test_account_deletion_holds_are_hidden_from_other_users(deps).await;
}

#[test]
async fn test_oauth2_login_after_account_delete_creates_new_account(deps: &Deps) {
    crate::repo::common::test_oauth2_login_after_account_delete_creates_new_account(deps).await;
}

#[test]
async fn test_create_and_get_account(deps: &Deps) {
    crate::repo::common::test_create_and_get_account(deps).await;
}

#[test]
async fn test_application_create(deps: &Deps) {
    crate::repo::common::test_application_create(deps).await;
}

#[test]
async fn test_application_create_concurrent(deps: &Deps) {
    crate::repo::common::test_application_create_concurrent(deps).await;
}

#[test]
async fn test_application_delete(deps: &Deps) {
    crate::repo::common::test_application_delete(deps).await;
}

#[test]
async fn test_environment_create(deps: &Deps) {
    crate::repo::common::test_environment_create(deps).await;
}

#[test]
async fn test_environment_service_persists_and_updates_tool_compatibility_mode(deps: &Deps) {
    crate::repo::common::test_environment_service_persists_and_updates_tool_compatibility_mode(
        deps,
    )
    .await;
}

#[test]
async fn test_environment_list_visible_to_account_uses_visibility_filter(deps: &Deps) {
    crate::repo::common::test_environment_list_visible_to_account_uses_visibility_filter(deps)
        .await;
}

#[test]
async fn test_environment_create_concurrently(deps: &Deps) {
    crate::repo::common::test_environment_create_concurrently(deps).await;
}

#[test]
async fn test_environment_update(deps: &Deps) {
    crate::repo::common::test_environment_update(deps).await;
}

#[test]
async fn test_environment_update_concurrently(deps: &Deps) {
    crate::repo::common::test_environment_update_concurrently(deps).await;
}

#[test]
async fn test_environment_default_card_ids_by_account_excludes_deleted(deps: &Deps) {
    crate::repo::common::test_environment_default_card_ids_by_account_excludes_deleted(deps).await;
}

#[test]
async fn test_deleted_environment_default_card_revoke_returns_not_found(deps: &Deps) {
    crate::repo::common::test_deleted_environment_default_card_revoke_returns_not_found(deps).await;
}

#[test]
async fn test_environment_default_card_ref_names_its_owner_account(deps: &Deps) {
    crate::repo::common::test_environment_default_card_ref_names_its_owner_account(deps).await;
}

#[test]
async fn test_deleted_environment_default_card_is_not_reported_existing(deps: &Deps) {
    crate::repo::common::test_deleted_environment_default_card_is_not_reported_existing(deps).await;
}

#[test]
async fn test_runtime_descendants_of_deleted_environment_default_card_are_not_live(deps: &Deps) {
    crate::repo::common::test_runtime_descendants_of_deleted_environment_default_card_are_not_live(
        deps,
    )
    .await;
}

#[test]
async fn test_environment_deletion_revokes_component_card_runtime_descendants(deps: &Deps) {
    crate::repo::common::test_environment_deletion_revokes_component_card_runtime_descendants(deps)
        .await;
}

#[test]
async fn test_environment_default_card_tracks_environment_rename(deps: &Deps) {
    crate::repo::common::test_environment_default_card_tracks_environment_rename(deps).await;
}

#[test]
async fn test_environment_default_card_tracks_application_rename(deps: &Deps) {
    crate::repo::common::test_environment_default_card_tracks_application_rename(deps).await;
}

#[test]
async fn test_agent_secret_get_revision_include_deleted(deps: &Deps) {
    crate::repo::common::test_agent_secret_get_revision_include_deleted(deps).await;
}

#[test]
async fn test_agent_secret_owner_identity(deps: &Deps) {
    crate::repo::common::test_agent_secret_owner_identity(deps).await;
}

#[test]
async fn test_agent_secret_owner_constraints(deps: &Deps) {
    crate::repo::common::test_agent_secret_owner_constraints(deps).await;
}

#[test]
async fn test_agent_secret_principal_destinations(deps: &Deps) {
    crate::repo::common::test_agent_secret_principal_destinations(deps).await;
}

#[test]
async fn test_agent_secret_revision_destinations(deps: &Deps) {
    crate::repo::common::test_agent_secret_revision_destinations(deps).await;
}

#[test]
async fn test_agent_secret_owner_lookups(deps: &Deps) {
    crate::repo::common::test_agent_secret_owner_lookups(deps).await;
}

#[test]
async fn test_agent_secret_environment_restore(deps: &Deps) {
    crate::repo::common::test_agent_secret_environment_restore(deps).await;
}

#[test]
async fn test_retry_policy_and_agent_secret_natural_key_lookups(deps: &Deps) {
    crate::repo::common::test_retry_policy_and_agent_secret_natural_key_lookups(deps).await;
}

#[test]
async fn test_component_upload_reference_lifetime(deps: &Deps) {
    crate::repo::common::test_component_upload_reference_lifetime(deps).await;
}

#[test]
async fn test_component_stage(deps: &Deps) {
    crate::repo::common::test_component_stage(deps).await;
}

#[test]
async fn test_component_executable_revision(deps: &Deps) {
    crate::repo::common::test_component_executable_revision(deps).await;
}

#[test]
async fn test_http_agent_metadata_blob_roundtrip(deps: &Deps) {
    crate::repo::common::test_http_agent_metadata_blob_roundtrip(deps).await;
}

#[test]
async fn test_initial_permission_card_ids_by_account_are_unique(deps: &Deps) {
    crate::repo::common::test_initial_permission_card_ids_by_account_are_unique(deps).await;
}

#[test]
async fn test_agent_initial_card_from_older_component_revision_remains_live(deps: &Deps) {
    crate::repo::common::test_agent_initial_card_from_older_component_revision_remains_live(deps)
        .await;
}

#[test]
async fn test_initial_permission_card_ids_by_account_excludes_deleted_components(deps: &Deps) {
    crate::repo::common::test_initial_permission_card_ids_by_account_excludes_deleted_components(
        deps,
    )
    .await;
}

#[test]
async fn test_deleted_component_agent_initial_card_is_not_reported_existing(deps: &Deps) {
    crate::repo::common::test_deleted_component_agent_initial_card_is_not_reported_existing(deps)
        .await;
}

#[test]
async fn test_component_delete_does_not_revoke_reused_agent_initial_card_id(deps: &Deps) {
    crate::repo::common::test_component_delete_does_not_revoke_reused_agent_initial_card_id(deps)
        .await;
}

#[test]
async fn test_component_delete_rejects_retained_source_references(deps: &Deps) {
    crate::repo::common::test_component_delete_rejects_retained_source_references(deps).await;
}

#[test]
async fn test_initial_permission_card_ids_by_account_excludes_pre_recreate_revisions(deps: &Deps) {
    crate::repo::common::test_initial_permission_card_ids_by_account_excludes_pre_recreate_revisions(
        deps,
    )
    .await;
}

#[test]
async fn test_http_api_deployment_stage(deps: &Deps) {
    crate::repo::common::test_http_api_deployment_stage(deps).await;
}

#[test]
async fn test_deployment_tool_snapshot_and_rollback(deps: &Deps) {
    crate::repo::common::test_deployment_tool_snapshot_and_rollback(deps).await;
}

#[test]
async fn test_account_usage(deps: &Deps) {
    crate::repo::common::test_account_usage(deps).await;
}

#[test]
async fn test_account_usage_history(deps: &Deps) {
    crate::repo::common::test_account_usage_history(deps).await;
}

#[test]
async fn test_monthly_usage_mode_transitions(deps: &Deps) {
    crate::repo::common::test_monthly_usage_mode_transitions(deps).await;
}

#[test]
async fn test_monthly_usage_attribution_uses_accrual_revision(deps: &Deps) {
    crate::repo::common::test_monthly_usage_attribution_uses_accrual_revision(deps).await;
}

#[test]
async fn test_all_off_resource_reads_do_not_create_monthly_billing_rows(deps: &Deps) {
    crate::repo::common::test_all_off_resource_reads_do_not_create_monthly_billing_rows(deps).await;
}

#[test]
async fn committed_usage_with_failed_reload_reports_unavailable_and_recovers(deps: &Deps) {
    crate::repo::resource_usage_reload::committed_usage_with_failed_reload_reports_unavailable_and_recovers(deps).await;
}

#[test]
async fn test_resource_reads_exclude_disabled_monthly_usage_and_baselines(deps: &Deps) {
    crate::repo::common::test_resource_reads_exclude_disabled_monthly_usage_and_baselines(deps)
        .await;
}

#[test]
async fn test_monthly_policy_revision_tracks_allowance_changes(deps: &Deps) {
    crate::repo::common::test_monthly_policy_revision_tracks_allowance_changes(deps).await;
}

#[test]
async fn test_billable_excess_preserves_fractional_usage_and_refunds(deps: &Deps) {
    crate::repo::common::test_billable_excess_preserves_fractional_usage_and_refunds(deps).await;
}

#[test]
async fn test_fractional_memory_attribution_reduces_available_capacity(deps: &Deps) {
    crate::repo::common::test_fractional_memory_attribution_reduces_available_capacity(deps).await;
}

#[test]
async fn test_total_grouped_usage_reads_monthly_remainders(deps: &Deps) {
    crate::repo::common::test_total_grouped_usage_reads_monthly_remainders(deps).await;
}

#[test]
async fn test_fractional_storage_attribution_reduces_separate_capacities(deps: &Deps) {
    crate::repo::common::test_fractional_storage_attribution_reduces_separate_capacities(deps)
        .await;
}

#[test]
async fn test_resource_usage_update_uses_declared_period(deps: &Deps) {
    crate::repo::common::test_resource_usage_update_uses_declared_period(deps).await;
}

#[test]
async fn test_monthly_usage_mode_consent_invariants(deps: &Deps) {
    crate::repo::common::test_monthly_usage_mode_consent_invariants(deps).await;
}

#[test]
async fn test_account_resource_override_resolution(deps: &Deps) {
    crate::repo::common::test_account_resource_override_resolution(deps).await;
}

#[test]
async fn test_account_resource_override_clear_falls_back_to_plan(deps: &Deps) {
    crate::repo::common::test_account_resource_override_clear_falls_back_to_plan(deps).await;
}

#[test]
async fn test_admin_resource_grants_resolve_all_dimensions_and_preserve_owner_values(deps: &Deps) {
    crate::repo::common::test_admin_resource_grants_resolve_all_dimensions_and_preserve_owner_values(deps).await;
}

#[test]
async fn test_owner_override_mutations_include_active_admin_grant_metadata(deps: &Deps) {
    crate::repo::common::test_owner_override_mutations_include_active_admin_grant_metadata(deps)
        .await;
}

#[test]
async fn test_replacing_admin_grant_must_raise_current_grant(deps: &Deps) {
    crate::repo::common::test_replacing_admin_grant_must_raise_current_grant(deps).await;
}

#[test]
async fn test_admin_resource_grant_expiry_is_immediate_and_cleanup_is_idempotent(deps: &Deps) {
    crate::repo::common::test_admin_resource_grant_expiry_is_immediate_and_cleanup_is_idempotent(
        deps,
    )
    .await;
}

#[test]
async fn test_replacing_expired_admin_grant_records_expiry_before_new_grant(deps: &Deps) {
    crate::repo::common::test_replacing_expired_admin_grant_records_expiry_before_new_grant(deps)
        .await;
}

#[test]
async fn test_cleanup_removes_expired_admin_grant_for_soft_deleted_account(deps: &Deps) {
    crate::repo::common::test_cleanup_removes_expired_admin_grant_for_soft_deleted_account(deps)
        .await;
}

#[test]
async fn test_plan_update_preserves_active_grants(deps: &Deps) {
    crate::repo::common::test_plan_update_preserves_active_grants(deps).await;
}

#[test]
async fn test_account_plan_change_preserves_active_grants(deps: &Deps) {
    crate::repo::common::test_account_plan_change_preserves_active_grants(deps).await;
}

#[test]
async fn test_admin_grant_cleanup_rejects_zero_interval(deps: &Deps) {
    crate::repo::common::test_admin_grant_cleanup_rejects_zero_interval(deps).await;
}

#[test]
async fn test_storage_limit_discards_out_of_range_override_after_plan_update(deps: &Deps) {
    crate::repo::common::test_storage_limit_discards_out_of_range_override_after_plan_update(deps)
        .await;
}

#[test]
async fn test_plan_reseed_deletes_nonconfigurable_overrides_before_reenable(deps: &Deps) {
    crate::repo::common::test_plan_reseed_deletes_nonconfigurable_overrides_before_reenable(deps)
        .await;
}

#[test]
async fn test_plan_monthly_amounts_are_upserted(deps: &Deps) {
    crate::repo::common::test_plan_monthly_amounts_are_upserted(deps).await;
}

#[test]
async fn test_plan_reseed_clamps_overrides_before_range_expansion(deps: &Deps) {
    crate::repo::common::test_plan_reseed_clamps_overrides_before_range_expansion(deps).await;
}

#[test]
async fn test_atomic_user_override_set_validates_current_policy(deps: &Deps) {
    crate::repo::common::test_atomic_user_override_set_validates_current_policy(deps).await;
}

#[test]
async fn test_plan_change_clamps_disk_override(deps: &Deps) {
    crate::repo::common::test_plan_change_clamps_disk_override(deps).await;
}

#[test]
async fn test_plan_change_clears_forbidden_disk_override(deps: &Deps) {
    crate::repo::common::test_plan_change_clears_forbidden_disk_override(deps).await;
}

#[test]
async fn test_update_http_call_counts(deps: &Deps) {
    crate::repo::common::test_update_http_call_counts(deps).await;
}

#[test]
async fn test_mcp_http_policy(deps: &Deps) {
    crate::repo::common::test_mcp_http_policy(deps).await;
}

#[test]
async fn test_update_rpc_call_counts(deps: &Deps) {
    crate::repo::common::test_update_rpc_call_counts(deps).await;
}

#[test]
async fn test_update_call_counts_batch(deps: &Deps) {
    crate::repo::common::test_update_call_counts_batch(deps).await;
}

#[test]
async fn test_resolve_agent_type_owner_no_email(deps: &Deps) {
    crate::repo::common::test_resolve_agent_type_owner_no_email(deps).await;
}

#[test]
async fn test_resolve_agent_type_no_deployment_returns_none(deps: &Deps) {
    crate::repo::common::test_resolve_agent_type_no_deployment_returns_none(deps).await;
}

#[test]
async fn missing_security_retains_active_route_barrier(deps: &Deps) {
    crate::repo::common::missing_security_retains_active_route_barrier(deps).await;
}

#[test]
async fn test_security_scheme_login_persistence(deps: &Deps) {
    crate::repo::common::test_security_scheme_login_persistence(deps).await;
}

#[test]
async fn test_http_routing_mutation_epoch_serializes_scheme_and_deployment_writes(deps: &Deps) {
    crate::repo::common::test_http_routing_mutation_epoch_serializes_scheme_and_deployment_writes(
        deps,
    )
    .await;
}

#[test]
async fn test_resolve_agent_type_nonexistent_revision_returns_none(deps: &Deps) {
    crate::repo::common::test_resolve_agent_type_nonexistent_revision_returns_none(deps).await;
}

#[test]
async fn test_resolve_agent_type_unknown_email_returns_none(deps: &Deps) {
    crate::repo::common::test_resolve_agent_type_unknown_email_returns_none(deps).await;
}

#[test]
async fn test_mcp_deployment_create_and_update(deps: &Deps) {
    crate::repo::common::test_mcp_deployment_create_and_update(deps).await;
}

#[test]
async fn test_mcp_deployment_list_and_delete(deps: &Deps) {
    crate::repo::common::test_mcp_deployment_list_and_delete(deps).await;
}

#[test]
async fn test_registry_change_record_and_query(deps: &Deps) {
    crate::repo::common::test_registry_change_record_and_query(deps).await;
}

#[test]
async fn test_registry_change_cleanup(deps: &Deps) {
    crate::repo::common::test_registry_change_cleanup(deps).await;
}

#[test]
async fn test_registry_change_rollback_leaves_no_gap(deps: &Deps) {
    crate::repo::common::test_registry_change_rollback_leaves_no_gap(deps).await;
}

#[test]
async fn test_registry_change_concurrent_writers_take_consecutive_numbers(deps: &Deps) {
    crate::repo::common::test_registry_change_concurrent_writers_take_consecutive_numbers(deps)
        .await;
}

#[test]
async fn test_registry_change_lease_policy_is_stored_once(deps: &Deps) {
    crate::repo::common::test_registry_change_lease_policy_is_stored_once(deps).await;
}

#[test]
async fn test_registry_change_cleanup_keeps_committed_and_removal_numbers(deps: &Deps) {
    crate::repo::common::test_registry_change_cleanup_keeps_committed_and_removal_numbers(deps)
        .await;
}

#[test]
async fn test_registry_change_card_events_round_trip(deps: &Deps) {
    crate::repo::common::test_registry_change_card_events_round_trip(deps).await;
}

#[test]
async fn test_registry_change_lease_card_store_writes_its_events(deps: &Deps) {
    crate::repo::common::test_registry_change_lease_card_store_writes_its_events(deps).await;
}

#[test]
async fn test_registry_change_lease_card_store_keeps_no_change_without_its_event(deps: &Deps) {
    crate::repo::common::test_registry_change_lease_card_store_keeps_no_change_without_its_event(
        deps,
    )
    .await;
}

#[test]
async fn test_registry_change_lease_card_store_removals_wait_for_the_fence(deps: &Deps) {
    crate::repo::common::test_registry_change_lease_card_store_removals_wait_for_the_fence(deps)
        .await;
}

#[test]
async fn test_registry_change_lease_removal_fences_a_stopped_subscriber_on_one_node(deps: &Deps) {
    crate::repo::notifier_reconnect::test_registry_change_lease_removal_fences_a_stopped_subscriber_on_one_node(deps)
        .await;
}

#[test]
async fn test_registry_change_replay_and_broadcast(deps: &Deps) {
    crate::repo::common::test_registry_change_replay_and_broadcast(deps).await;
}

#[test]
async fn test_registry_change_events_since_and_latest_id(deps: &Deps) {
    crate::repo::common::test_registry_change_events_since_and_latest_id(deps).await;
}

#[test]
async fn test_registry_change_mixed_event_types(deps: &Deps) {
    crate::repo::common::test_registry_change_mixed_event_types(deps).await;
}

#[test]
async fn test_tool_release_and_grant_repository_contracts(deps: &Deps) {
    crate::repo::common::test_tool_release_and_grant_repository_contracts(deps).await;
}

#[test]
async fn test_tool_middleware_release_and_grant_repository_contracts(deps: &Deps) {
    crate::repo::common::test_tool_middleware_release_and_grant_repository_contracts(deps).await;
}

#[test]
async fn test_tool_declaration_revisions(deps: &Deps) {
    crate::repo::common::test_tool_declaration_revisions(deps).await;
}

#[test]
async fn test_environment_type_ids_survive_removal_and_readdition(deps: &Deps) {
    crate::repo::common::test_environment_type_ids_survive_removal_and_readdition(deps).await;
}

#[test]
async fn test_environment_discovered_tool_type_ids(deps: &Deps) {
    crate::repo::common::test_environment_discovered_tool_type_ids(deps).await;
}

#[test]
async fn test_environment_type_ids_rollback_and_environment_isolation(deps: &Deps) {
    crate::repo::common::test_environment_type_ids_rollback_and_environment_isolation(deps).await;
}

#[test]
async fn test_account_tree_has_one_root(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_has_one_root(deps).await;
}

#[test]
async fn test_account_tree_sibling_keys(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_sibling_keys(deps).await;
}

#[test]
async fn test_account_tree_failed_writes_leave_no_partial_state(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_failed_writes_leave_no_partial_state(deps).await;
}

#[test]
async fn test_account_tree_maximum_bounds_and_rename(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_maximum_bounds_and_rename(deps).await;
}

#[test]
async fn test_account_tree_grace_reserves_name_until_purge(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_grace_reserves_name_until_purge(deps).await;
}

#[test]
async fn test_account_tree_cache_follows_ancestor_changes(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_follows_ancestor_changes(deps).await;
}

#[test]
async fn test_account_tree_cache_rejects_delayed_load(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_rejects_delayed_load(deps).await;
}

#[test]
async fn test_account_tree_cache_expiry_backup(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_expiry_backup(deps).await;
}

#[test]
async fn test_account_tree_cache_eviction_and_reload(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_eviction_and_reload(deps).await;
}

#[test]
async fn test_account_tree_cache_reads_through_without_lease(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_reads_through_without_lease(deps).await;
}

#[test]
async fn test_plan_definitions_are_versioned_and_owner_scoped(deps: &Deps) {
    crate::repo::plan_storage::test_plan_definitions_are_versioned_and_owner_scoped(deps).await;
}

#[test]
async fn test_plan_assignment_follows_owner_and_latest_revision(deps: &Deps) {
    crate::repo::plan_storage::test_plan_assignment_follows_owner_and_latest_revision(deps).await;
}

#[test]
async fn test_plan_writes_refuse_impossible_ranges(deps: &Deps) {
    crate::repo::plan_storage::test_plan_writes_refuse_impossible_ranges(deps).await;
}

#[test]
async fn test_plan_opposing_writes_cannot_commit_impossible_range(deps: &Deps) {
    crate::repo::plan_storage::test_plan_opposing_writes_cannot_commit_impossible_range(deps).await;
}

#[test]
async fn test_plan_retire_races_assignment(deps: &Deps) {
    crate::repo::plan_storage::test_plan_retire_races_assignment(deps).await;
}

#[test]
async fn test_plan_seed_keeps_later_edits(deps: &Deps) {
    crate::repo::plan_storage::test_plan_seed_keeps_later_edits(deps).await;
}

#[test]
async fn test_plan_operating_defaults_are_validated(deps: &Deps) {
    crate::repo::plan_storage::test_plan_operating_defaults_are_validated(deps).await;
}

#[test]
async fn test_plan_bounds_round_trip_above_i64_max(deps: &Deps) {
    crate::repo::plan_storage::test_plan_bounds_round_trip_above_i64_max(deps).await;
}

#[test]
async fn test_plan_edit_scales_with_members(deps: &Deps) {
    crate::repo::plan_storage::test_plan_edit_scales_with_members(deps).await;
}

#[test]
async fn test_tree_purge_releases_plan_records(deps: &Deps) {
    crate::repo::plan_storage::test_tree_purge_releases_plan_records(deps).await;
}

#[test]
async fn test_account_tree_cache_keeps_newer_install_over_delayed_load(deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_keeps_newer_install_over_delayed_load(deps)
        .await;
}
