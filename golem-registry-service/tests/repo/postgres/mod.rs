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
use golem_common::base_model::component_metadata::KnownExports;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::tool::TOOL_METADATA_WIT_VERSION;
use golem_common::model::tool::ToolProvisionConfig;
use golem_common::model::tool_middleware::{RegisteredToolMiddleware, ToolMiddlewareSource};
use golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId;
use golem_common::schema::SchemaGraph;
use golem_common::schema::tool::{Doc, ToolMiddleware, ToolMiddlewareScope};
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
use golem_registry_service::repo::environment_tool_middleware_grant::{
    DbEnvironmentToolMiddlewareGrantRepo, EnvironmentToolMiddlewareGrantRepo,
};
use golem_registry_service::repo::http_api_deployment::DbHttpApiDeploymentRepo;
use golem_registry_service::repo::installation::DbInstallationRepo;
use golem_registry_service::repo::mcp_deployment::DbMcpDeploymentRepo;
use golem_registry_service::repo::model::audit::DeletableRevisionAuditFields;
use golem_registry_service::repo::model::component::ComponentRevisionRecord;
use golem_registry_service::repo::model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantRecord;
use golem_registry_service::repo::model::hash::SqlBlake3Hash;
use golem_registry_service::repo::model::new_repo_uuid;
use golem_registry_service::repo::model::tool_middleware_release::ToolMiddlewareReleaseRecord;
use golem_registry_service::repo::plan::DbPlanRepo;
use golem_registry_service::repo::plan_storage::DbPlanStorageRepo;
use golem_registry_service::repo::plugin::DbPluginRepo;
use golem_registry_service::repo::registry_change::{
    DbRegistryChangeRepo, NewRegistryChangeEvent, RegistryChangeEvent, RegistryChangeRepo,
};
use golem_registry_service::repo::retry_policy::DbRetryPolicyRepo;
use golem_registry_service::repo::tool_middleware_release::{
    DbToolMiddlewareReleaseRepo, ToolMiddlewareReleaseRepo,
};
use golem_registry_service::repo::tool_release::DbToolReleaseRepo;
use golem_registry_service::services::registry_change_notifier::{
    PostgresRegistryChangeNotifier, RegistryChangeNotifier,
};
use golem_service_base::db;
use golem_service_base::db::postgres::PostgresPool;
use golem_service_base::db::{LabelledPoolApi, LabelledPoolTransaction, Pool, PoolApi};
use golem_service_base::migration::{Migrations, MigrationsDir};
use golem_service_base::repo::Blob;
use golem_service_support::config::DbPostgresConfig;
use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::postgres::PgConnectOptions;
use std::time::{Duration, Instant};
use test_r::{define_matrix_dimension, inherit_test_dep, test, test_dep};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::postgres::Postgres;
use tokio::sync::broadcast::error::RecvError;
use tracing::{error, info};

inherit_test_dep!(Tracing);

define_matrix_dimension!(postgres_variant: Deps -> "postgres", "postgres_tls");

mod tests;

#[test]
async fn package_version_repository(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::package_version_repository_contract(deps).await;
}

const SERVER_CERT_PEM: &[u8] = include_bytes!("../tls/server.crt");
const SERVER_KEY_PEM: &[u8] = include_bytes!("../tls/server.key");

const SSL_INIT_SCRIPT: &str = r#"#!/bin/bash
set -euo pipefail

PGDATA="${PGDATA:-/var/lib/postgresql/data}"

cp /tmp/golem_test_server.crt "$PGDATA/server.crt"
cp /tmp/golem_test_server.key "$PGDATA/server.key"
chmod 600 "$PGDATA/server.key"
chown postgres:postgres "$PGDATA/server.key" "$PGDATA/server.crt"

cat >> "$PGDATA/postgresql.conf" <<'PGCONF'
ssl = on
ssl_cert_file = 'server.crt'
ssl_key_file  = 'server.key'
PGCONF

sed -i 's/^host /hostssl /g' "$PGDATA/pg_hba.conf"
"#;

pub struct PostgresDb {
    _container: ContainerAsync<Postgres>,
    pub pool: PostgresPool,
    pub config: DbPostgresConfig,
}

pub struct PostgresTlsDb {
    _container: ContainerAsync<Postgres>,
    pub pool: PostgresPool,
    pub config: DbPostgresConfig,
}

async fn start_plain_postgres() -> (DbPostgresConfig, ContainerAsync<Postgres>) {
    let container = tryhard::retry_fn(|| Postgres::default().with_tag("17.7").start())
        .retries(5)
        .exponential_backoff(Duration::from_millis(10))
        .max_delay(Duration::from_secs(10))
        .await
        .expect("Failed to start postgres container");

    let config = DbPostgresConfig {
        host: "localhost".to_string(),
        port: container
            .get_host_port_ipv4(5432)
            .await
            .expect("Failed to get port"),
        database: "postgres".to_string(),
        username: "postgres".to_string(),
        password: "postgres".to_string(),
        schema: Some("test".to_string()),
        acquire_timeout: None,
        max_connections: 10,
    };

    (config, container)
}

async fn start_tls_postgres() -> (DbPostgresConfig, ContainerAsync<Postgres>) {
    let container = tryhard::retry_fn(|| {
        Postgres::default()
            .with_tag("17.7")
            .with_copy_to("/tmp/golem_test_server.crt", SERVER_CERT_PEM.to_vec())
            .with_copy_to("/tmp/golem_test_server.key", SERVER_KEY_PEM.to_vec())
            .with_copy_to(
                "/docker-entrypoint-initdb.d/00_setup_ssl.sh",
                SSL_INIT_SCRIPT.as_bytes().to_vec(),
            )
            .start()
    })
    .retries(5)
    .exponential_backoff(Duration::from_millis(10))
    .max_delay(Duration::from_secs(10))
    .await
    .expect("Failed to start TLS postgres container");

    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get host port");

    info!("TLS Postgres container started on port {port}");

    let config = DbPostgresConfig {
        host: "localhost".to_string(),
        port,
        database: "postgres".to_string(),
        username: "postgres".to_string(),
        password: "postgres".to_string(),
        schema: Some("test_tls".to_string()),
        acquire_timeout: None,
        max_connections: 10,
    };

    (config, container)
}

async fn wait_for_postgres(info: &DbPostgresConfig, timeout: Duration) {
    info!(
        "Waiting for Postgres start on host {}:{}, timeout: {}s",
        info.host,
        info.port,
        timeout.as_secs()
    );
    let start = Instant::now();
    loop {
        let running = check_if_postgres_ready(info).await;
        match running {
            Ok(_) => break,
            Err(e) => {
                if start.elapsed() > timeout {
                    error!(
                        "Failed to verify that Postgres host {}:{} is running: {}",
                        info.host, info.port, e
                    );
                    std::panic!(
                        "Failed to verify that Postgres host {}:{} is running",
                        info.host,
                        info.port
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn check_if_postgres_ready(info: &DbPostgresConfig) -> Result<(), sqlx::Error> {
    use sqlx::Executor;
    let connection_options = PgConnectOptions::new()
        .username(&info.username)
        .password(&info.password)
        .database(&info.database)
        .host(&info.host)
        .port(info.port);

    let mut conn = connection_options.connect().await?;

    let r = conn.execute(sqlx::query("SELECT 1;")).await;
    if let Err(e) = r {
        error!("Postgres connection error: {}", e);
    }

    Ok(())
}

pub async fn make_pool(config: &DbPostgresConfig) -> PostgresPool {
    db::postgres::migrate(
        config,
        MigrationsDir::new("db/migration".into()).postgres_migrations(),
    )
    .await
    .unwrap();
    apply_preview_schema(config).await;

    PostgresPool::configured(config).await.unwrap()
}

async fn apply_preview_schema(config: &DbPostgresConfig) {
    use sqlx::{Connection, Executor};
    let mut conn = sqlx::PgConnection::connect_with(&config.connect_options())
        .await
        .unwrap();
    let schema = config.schema.clone().unwrap_or("public".to_string());
    conn.execute(sqlx::query(&format!("SET SCHEMA '{schema}';")))
        .await
        .unwrap();
    for script in preview_schema::POSTGRES {
        sqlx::raw_sql(script).execute(&mut conn).await.unwrap();
    }
    conn.close().await.unwrap();
}

async fn make_deps(pool: PostgresPool, routing_test_pool: PostgresPool) -> Deps {
    let deps = Deps {
        account_repo: Box::new(DbAccountRepo::logged(pool.clone())),
        account_usage_repo: std::sync::Arc::new(DbAccountUsageRepo::logged(pool.clone())),
        account_resource_override_repo: std::sync::Arc::new(DbAccountResourceOverrideRepo::new(
            pool.clone(),
        )),
        account_tree_repo: std::sync::Arc::new(DbAccountTreeRepo::logged(pool.clone())),
        plan_storage_repo: std::sync::Arc::new(DbPlanStorageRepo::logged(pool.clone())),
        agent_secret_repo: Box::new(DbAgentSecretRepo::logged(pool.clone())),
        retry_policy_repo: Box::new(DbRetryPolicyRepo::logged(pool.clone())),
        audit_staging_repo: Box::new(DbAuditStagingRepo::logged(pool.clone())),
        application_repo: Box::new(DbApplicationRepo::logged(pool.clone())),
        environment_repo: std::sync::Arc::new(DbEnvironmentRepo::logged(pool.clone())),
        blob_storage: std::sync::Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        ),
        environment_tool_grant_repo: Box::new(DbEnvironmentToolGrantRepo::logged(pool.clone())),
        environment_tool_middleware_grant_repo: Box::new(
            DbEnvironmentToolMiddlewareGrantRepo::logged(pool.clone()),
        ),
        plan_repo: Box::new(DbPlanRepo::logged(pool.clone())),
        component_repo: Box::new(DbComponentRepo::logged(pool.clone())),
        http_api_deployment_repo: Box::new(DbHttpApiDeploymentRepo::logged(pool.clone())),
        mcp_deployment_repo: Box::new(DbMcpDeploymentRepo::logged(pool.clone())),
        deployment_repo: Box::new(DbHttpApiDeploymentRepo::logged(pool.clone())),
        full_deployment_repo: Box::new(DbDeploymentRepo::logged(pool.clone())),
        plugin_repo: Box::new(DbPluginRepo::logged(pool.clone())),
        registry_change_repo: Box::new(DbRegistryChangeRepo::new(pool.clone())),
        tool_release_repo: Box::new(DbToolReleaseRepo::logged(pool.clone())),
        tool_middleware_release_repo: Box::new(DbToolMiddlewareReleaseRepo::logged(pool.clone())),
        test_db: TestDb::Postgres(pool.clone()),
        routing_test_db: TestDb::Postgres(routing_test_pool),
    };
    deps.setup().await;
    deps
}

#[test_dep(scope = Shared)]
async fn postgres_db(_tracing: &Tracing) -> PostgresDb {
    let (config, container) = start_plain_postgres().await;
    wait_for_postgres(&config, Duration::from_secs(30)).await;
    let pool = make_pool(&config).await;
    PostgresDb {
        _container: container,
        pool,
        config,
    }
}

#[test_dep(scope = Shared, tagged_as = "postgres")]
async fn postgres_deps(db: &PostgresDb) -> Deps {
    make_deps(
        db.pool.clone(),
        PostgresPool::configured(&db.config).await.unwrap(),
    )
    .await
}

#[test_dep(scope = Shared)]
async fn postgres_tls_db(_tracing: &Tracing) -> PostgresTlsDb {
    let (config, container) = start_tls_postgres().await;
    let pool = make_pool(&config).await;
    PostgresTlsDb {
        _container: container,
        pool,
        config,
    }
}

#[test_dep(scope = Shared, tagged_as = "postgres_tls")]
async fn postgres_tls_deps(db: &PostgresTlsDb) -> Deps {
    make_deps(
        db.pool.clone(),
        PostgresPool::configured(&db.config).await.unwrap(),
    )
    .await
}

#[test]
async fn test_runtime_card_creation_is_idempotent_and_rejects_conflicts(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_runtime_card_creation_is_idempotent_and_rejects_conflicts(deps).await;
}

#[test]
async fn test_runtime_card_creation_rejects_system_cards(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_runtime_card_creation_rejects_system_cards(deps).await;
}

#[test]
async fn test_an_api_token_revoke_writes_one_audit_record(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_an_api_token_revoke_writes_one_audit_record(deps).await;
}

#[test]
async fn test_an_api_token_revoke_whose_record_cannot_be_written_is_unavailable(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_an_api_token_revoke_whose_record_cannot_be_written_is_unavailable(
        deps,
    )
    .await;
}

#[test]
async fn test_a_token_listing_writes_one_listing_record(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_a_token_listing_writes_one_listing_record(deps).await;
}

#[test]
async fn test_a_narrowed_token_listing_hides_rows_without_a_record(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_a_narrowed_token_listing_hides_rows_without_a_record(deps).await;
}

#[test]
async fn test_a_secret_listing_records_only_the_returned_rows(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_a_secret_listing_records_only_the_returned_rows(deps).await;
}

#[test]
async fn test_a_listing_whose_record_cannot_be_written_is_unavailable(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_a_listing_whose_record_cannot_be_written_is_unavailable(deps).await;
}

#[test]
async fn test_an_account_create_writes_one_audit_record(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_an_account_create_writes_one_audit_record(deps).await;
}

#[test]
async fn test_card_revoke_whose_record_cannot_be_written_is_unavailable_and_keeps_the_card(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_revoke_whose_record_cannot_be_written_is_unavailable_and_keeps_the_card(deps).await;
}

#[test]
async fn test_installation_golem_issuer_is_stored_once_postgres(db: &PostgresDb) {
    installation_golem_issuer_is_stored_once(&db.config).await;
}

#[test]
async fn test_installation_golem_issuer_is_stored_once_postgres_tls(db: &PostgresTlsDb) {
    installation_golem_issuer_is_stored_once(&db.config).await;
}

async fn installation_golem_issuer_is_stored_once(server: &DbPostgresConfig) {
    let pool = make_pool(&DbPostgresConfig {
        schema: Some("test_installation".to_string()),
        ..server.clone()
    })
    .await;
    crate::repo::common::test_installation_golem_issuer_is_stored_once(
        &DbInstallationRepo::logged(pool),
    )
    .await;
}

#[test]
async fn test_audit_staging_stores_a_record_once(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_audit_staging_stores_a_record_once(deps).await;
}

#[test]
async fn test_audit_staging_insert_commits_with_its_transaction(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_audit_staging_insert_commits_with_its_transaction(deps).await;
}

#[test]
async fn test_audit_staging_keeps_the_record_of_a_decision(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_audit_staging_keeps_the_record_of_a_decision(deps).await;
}

#[test]
async fn test_audit_staging_fills_the_target_account_from_the_environment(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_audit_staging_fills_the_target_account_from_the_environment(deps)
        .await;
}

#[test]
async fn test_audit_staging_keeps_the_target_account_of_the_record(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_audit_staging_keeps_the_target_account_of_the_record(deps).await;
}

#[test]
async fn test_audit_staging_stores_a_record_of_an_unknown_environment_without_an_account(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_audit_staging_stores_a_record_of_an_unknown_environment_without_an_account(deps).await;
}

#[test]
async fn test_card_store_reads_only_by_holder_or_card_id(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_reads_only_by_holder_or_card_id(deps).await;
}

#[test]
async fn test_card_store_keeps_one_record_for_two_installations(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_keeps_one_record_for_two_installations(deps).await;
}

#[test]
async fn test_card_store_tombstone_ends_descendants_through_ancestor_lists(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_tombstone_ends_descendants_through_ancestor_lists(deps)
        .await;
}

#[test]
async fn test_card_store_keeps_the_full_ancestor_list(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_store_keeps_the_full_ancestor_list(deps).await;
}

#[test]
async fn test_card_store_keeps_invocation_creation_tombstones(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_keeps_invocation_creation_tombstones(deps).await;
}

#[test]
async fn test_card_store_revokes_through_a_chain_of_a_thousand_derivations(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_revokes_through_a_chain_of_a_thousand_derivations(deps)
        .await;
}

#[test]
async fn test_card_store_writes_no_row_per_agent(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_store_writes_no_row_per_agent(deps).await;
}

#[test]
async fn test_limit_store_roundtrip_and_target_isolation(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_limit_store_roundtrip_and_target_isolation(deps).await;
}

#[test]
async fn test_limit_changes_require_owner_scope(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_limit_changes_require_owner_scope(deps).await;
}

#[test]
async fn test_limit_changes_refuse_self_and_enclosing_targets(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_limit_changes_refuse_self_and_enclosing_targets(deps).await;
}

#[test]
async fn test_limit_survives_redeployment(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_limit_survives_redeployment(deps).await;
}

#[test]
async fn test_limit_store_refuses_agent_rows(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_limit_store_refuses_agent_rows(deps).await;
}

#[test]
async fn test_limit_store_accepts_the_longest_deployable_names(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_limit_store_accepts_the_longest_deployable_names(deps).await;
}

#[test]
async fn test_card_token_hash_only_and_metadata_listing(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_token_hash_only_and_metadata_listing(deps).await;
}

#[test]
async fn test_card_token_format_and_checksum(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_token_format_and_checksum(deps).await;
}

#[test]
async fn test_card_token_malformed_values_do_not_read(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_token_malformed_values_do_not_read(deps).await;
}

#[test]
async fn test_card_token_unique_hash_and_id(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_token_unique_hash_and_id(deps).await;
}

#[test]
async fn test_card_token_creation_rejects_invalid_card_or_expiry(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_token_creation_rejects_invalid_card_or_expiry(deps).await;
}

#[test]
async fn test_card_token_revoke_preserves_card_and_first_time(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_token_revoke_preserves_card_and_first_time(deps).await;
}

#[test]
async fn test_card_token_recovery_failure_prevents_revoke(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_token_recovery_failure_prevents_revoke(deps).await;
}

#[test]
async fn test_card_token_keeps_typed_card_ids(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_token_keeps_typed_card_ids(deps).await;
}

#[test]
async fn test_card_token_accepts_initial_cards_of_any_size(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_token_accepts_initial_cards_of_any_size(deps).await;
}

#[test]
async fn test_card_token_lent_child_copy_and_ancestors(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_token_lent_child_copy_and_ancestors(deps).await;
}

#[test]
async fn test_card_token_final_outcome_ends_only_child_tokens(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_token_final_outcome_ends_only_child_tokens(deps).await;
}

#[test]
async fn test_card_store_accepts_holders_and_initial_cards_of_any_size(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_accepts_holders_and_initial_cards_of_any_size(deps).await;
}

#[test]
async fn test_card_store_revoke_racing_store_leaves_a_tombstone(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_revoke_racing_store_leaves_a_tombstone(deps).await;
}

#[test]
async fn test_card_store_install_racing_store_leaves_a_wallet_entry(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_store_install_racing_store_leaves_a_wallet_entry(deps).await;
}

#[test]
async fn test_runtime_card_parent_integrity(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_runtime_card_parent_integrity(deps).await;
}

#[test]
async fn test_card_dag_traversal_deduplicates_diamonds(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_card_dag_traversal_deduplicates_diamonds(deps).await;
}

#[test]
async fn test_card_dag_revoke_transaction_rolls_back_atomically(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_card_dag_revoke_transaction_rolls_back_atomically(deps).await;
}

#[test]
async fn test_component_deletion_racing_runtime_derivation(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_component_deletion_racing_runtime_derivation(deps).await;
}

#[test]
async fn test_component_deletion_racing_multi_parent_runtime_derivation(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_component_deletion_racing_multi_parent_runtime_derivation(deps).await;
}

#[test]
async fn test_component_deletion_racing_runtime_derivation_from_descendant(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_component_deletion_racing_runtime_derivation_from_descendant(deps)
        .await;
}

#[test]
async fn test_environment_deletion_racing_runtime_derivation_from_descendant(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_deletion_racing_runtime_derivation_from_descendant(deps)
        .await;
}

#[test]
async fn test_account_deletion_holds(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_account_deletion_holds(deps).await;
}

#[test]
async fn test_account_deletion_holds_are_hidden_from_other_users(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_account_deletion_holds_are_hidden_from_other_users(deps).await;
}

#[test]
async fn test_oauth2_login_after_account_delete_creates_new_account(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_oauth2_login_after_account_delete_creates_new_account(deps).await;
}

#[test]
async fn test_create_and_get_account(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_create_and_get_account(deps).await;
}

#[test]
async fn test_application_create(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_application_create(deps).await;
}

#[test]
async fn test_application_create_concurrent(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_application_create_concurrent(deps).await;
}

#[test]
async fn test_application_delete(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_application_delete(deps).await;
}

#[test]
async fn test_environment_create(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_environment_create(deps).await;
}

#[test]
async fn test_environment_service_persists_and_updates_tool_compatibility_mode(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_service_persists_and_updates_tool_compatibility_mode(
        deps,
    )
    .await;
}

#[test]
async fn test_environment_list_visible_to_account_uses_visibility_filter(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_list_visible_to_account_uses_visibility_filter(deps)
        .await;
}

#[test]
async fn test_environment_create_concurrently(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_environment_create_concurrently(deps).await;
}

#[test]
async fn test_environment_update(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_environment_update(deps).await;
}

#[test]
async fn test_environment_update_concurrently(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_environment_update_concurrently(deps).await;
}

#[test]
async fn test_environment_default_card_ids_by_account_excludes_deleted(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_default_card_ids_by_account_excludes_deleted(deps).await;
}

#[test]
async fn test_deleted_environment_default_card_revoke_returns_not_found(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_deleted_environment_default_card_revoke_returns_not_found(deps).await;
}

#[test]
async fn test_environment_default_card_ref_names_its_owner_account(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_default_card_ref_names_its_owner_account(deps).await;
}

#[test]
async fn test_deleted_environment_default_card_is_not_reported_existing(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_deleted_environment_default_card_is_not_reported_existing(deps).await;
}

#[test]
async fn test_runtime_descendants_of_deleted_environment_default_card_are_not_live(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_runtime_descendants_of_deleted_environment_default_card_are_not_live(
        deps,
    )
    .await;
}

#[test]
async fn test_environment_deletion_revokes_component_card_runtime_descendants(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_deletion_revokes_component_card_runtime_descendants(deps)
        .await;
}

#[test]
async fn test_environment_default_card_tracks_environment_rename(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_default_card_tracks_environment_rename(deps).await;
}

#[test]
async fn test_environment_default_card_tracks_application_rename(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_default_card_tracks_application_rename(deps).await;
}

#[test]
async fn test_agent_secret_get_revision_include_deleted(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_agent_secret_get_revision_include_deleted(deps).await;
}

#[test]
async fn test_agent_secret_owner_identity(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_agent_secret_owner_identity(deps).await;
}

#[test]
async fn test_agent_secret_owner_constraints(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_agent_secret_owner_constraints(deps).await;
}

#[test]
async fn test_agent_secret_principal_destinations(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_agent_secret_principal_destinations(deps).await;
}

#[test]
async fn test_agent_secret_revision_destinations(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_agent_secret_revision_destinations(deps).await;
}

#[test]
async fn test_agent_secret_owner_lookups(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_agent_secret_owner_lookups(deps).await;
}

#[test]
async fn test_agent_secret_environment_restore(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_agent_secret_environment_restore(deps).await;
}

#[test]
async fn test_retry_policy_and_agent_secret_natural_key_lookups(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_retry_policy_and_agent_secret_natural_key_lookups(deps).await;
}

#[test]
async fn test_component_upload_reference_lifetime(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_component_upload_reference_lifetime(deps).await;
}

#[test]
async fn test_component_upload_attachment_races_collection(db: &PostgresDb) {
    use golem_registry_service::repo::model::environment::EnvironmentRevisionRecord;
    use golem_registry_service::services::component_object_store::ComponentObjectStore;
    use golem_service_base::repo::SqlDateTime;
    use golem_service_base::storage::blob::{BlobStorageLabelledApi, BlobStorageNamespace};
    use std::path::Path;

    let mut config = db.config.clone();
    config.schema = Some("upload_attachment_race".to_string());
    let pool = make_pool(&config).await;
    let deps = make_deps(pool.clone(), pool.clone()).await;
    let mut sql = pool.with("test", "upload_attachment_race");
    let repo = deps.component_repo.as_ref();
    let store = ComponentObjectStore::new(deps.blob_storage.clone());
    let bytes: &[u8] = b"identical upload bytes";

    sql.execute(sqlx::query(
        "CREATE FUNCTION pause_upload_race() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock(1512); RETURN NEW; END; $$",
    ))
    .await
    .unwrap();

    for attachment_wins in [true, false] {
        let owner = deps.create_account().await;
        let account = AccountId(owner.revision.account_id);
        let app = deps.create_application(account.0).await;
        let old_env = deps.create_env(app.revision.application_id).await;
        let new_env = deps.create_env(app.revision.application_id).await;

        let (hash, old_upload) = store.stage(repo, account, bytes.into()).await.unwrap();
        let old_key = old_upload.object_key.clone();
        let record = |id, key| {
            ComponentRevisionRecord::creation(
                id,
                bytes.len() as u64,
                ComponentMetadata::default(),
                hash,
                None,
                key,
                account,
            )
        };
        repo.create_with_upload(
            old_env.revision.environment_id,
            "upload-race",
            record(ComponentId(new_repo_uuid()), old_key.clone()),
            vec![],
            Some(old_upload),
        )
        .await
        .unwrap();
        let _ = deps
            .environment_repo
            .delete(EnvironmentRevisionRecord {
                revision_id: old_env.revision.revision_id + 1,
                audit: DeletableRevisionAuditFields::deletion(account.0),
                ..old_env.revision
            })
            .await
            .unwrap();

        let (_, new_upload) = store.stage(repo, account, bytes.into()).await.unwrap();
        let new_key = new_upload.object_key.clone();
        let new_id = ComponentId(new_repo_uuid());
        let (table, event, key_column) = if attachment_wins {
            ("component_revisions", "INSERT", "object_store_key")
        } else {
            ("account_component_digests", "UPDATE", "object_key")
        };
        // Pause the winner after it has the mapping lock but before it can commit.
        sql.execute(sqlx::query(&format!(
            "CREATE TRIGGER pause_upload_race AFTER {event} ON {table} FOR EACH ROW \
             WHEN (NEW.{key_column} = '{old_key}') \
             EXECUTE FUNCTION pause_upload_race()"
        )))
        .await
        .unwrap();
        let mut gate = sql.begin().await.unwrap();
        let gate_pid = gate
            .fetch_one(sqlx::query(
                "SELECT pg_backend_pid() AS pid, pg_advisory_xact_lock(1512)",
            ))
            .await
            .unwrap()
            .get::<i32, _>("pid");
        let wait_for_blocked_backend =
            |blocker| {
                let mut sql = pool.with("test", "observe_upload_attachment_race");
                async move {
                    loop {
                        if let Some(row) = sql
                        .fetch_optional(sqlx::query(
                            "SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                             AND $1 = ANY(pg_blocking_pids(pid))",
                        ).bind(blocker))
                        .await
                        .unwrap()
                    {
                        break row.get::<i32, _>("pid");
                    }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            };
        let attach = || async {
            repo.create_with_upload(
                new_env.revision.environment_id,
                "upload-race",
                record(new_id, new_key.clone()),
                vec![],
                Some(new_upload),
            )
            .await
            .unwrap()
        };
        let collect = || async {
            repo.collect_uploads(SqlDateTime::now(), "")
                .await
                .unwrap()
                .1
        };
        let (attached, retired) = tokio::time::timeout(Duration::from_secs(10), async {
            if attachment_wins {
                let collect = async {
                    let winner = wait_for_blocked_backend(gate_pid).await;
                    let release = async {
                        wait_for_blocked_backend(winner).await;
                        gate.commit().await.unwrap();
                    };
                    tokio::join!(collect(), release).0
                };
                tokio::join!(attach(), collect)
            } else {
                let attach = async {
                    let winner = wait_for_blocked_backend(gate_pid).await;
                    let release = async {
                        wait_for_blocked_backend(winner).await;
                        gate.commit().await.unwrap();
                    };
                    tokio::join!(attach(), release).0
                };
                tokio::join!(attach, collect())
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("PostgreSQL lock contention not observed: attachment_wins={attachment_wins}")
        });
        sql.execute(sqlx::query(&format!(
            "DROP TRIGGER pause_upload_race ON {table}"
        )))
        .await
        .unwrap();

        assert_eq!(
            retired.contains(&(account.0, old_key.clone())),
            !attachment_wins
        );
        assert_eq!(
            attached.revision.object_store_key,
            if attachment_wins { &old_key } else { &new_key }.as_str()
        );
        for (account_id, key) in retired {
            deps.blob_storage
                .with("test", "retire_upload")
                .delete(
                    BlobStorageNamespace::ComponentUploads {
                        account_id: AccountId(account_id),
                    },
                    Path::new(&key),
                )
                .await
                .unwrap();
            repo.confirm_upload_deleted(&key).await.unwrap();
        }
        let actual = repo
            .get_by_id_and_revision(new_id.0, attached.revision.revision_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .get(account, &actual.record.component.revision.object_store_key)
                .await
                .unwrap(),
            bytes
        );
    }
}

#[test]
async fn test_component_stage(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_component_stage(deps).await;
}

#[test]
async fn test_component_executable_revision(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_component_executable_revision(deps).await;
}

#[test]
async fn test_http_agent_metadata_blob_roundtrip(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_http_agent_metadata_blob_roundtrip(deps).await;
}

#[test]
async fn test_initial_permission_card_ids_by_account_are_unique(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_initial_permission_card_ids_by_account_are_unique(deps).await;
}

#[test]
async fn test_agent_initial_card_from_older_component_revision_remains_live(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_agent_initial_card_from_older_component_revision_remains_live(deps)
        .await;
}

#[test]
async fn test_initial_permission_card_ids_by_account_excludes_deleted_components(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_initial_permission_card_ids_by_account_excludes_deleted_components(
        deps,
    )
    .await;
}

#[test]
async fn test_deleted_component_agent_initial_card_is_not_reported_existing(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_deleted_component_agent_initial_card_is_not_reported_existing(deps)
        .await;
}

#[test]
async fn test_component_delete_does_not_revoke_reused_agent_initial_card_id(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_component_delete_does_not_revoke_reused_agent_initial_card_id(deps)
        .await;
}

#[test]
async fn test_component_delete_rejects_retained_source_references(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_component_delete_rejects_retained_source_references(deps).await;
}

#[test]
async fn test_initial_permission_card_ids_by_account_excludes_pre_recreate_revisions(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_initial_permission_card_ids_by_account_excludes_pre_recreate_revisions(
        deps,
    )
    .await;
}

#[test]
async fn test_http_api_deployment_stage(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_http_api_deployment_stage(deps).await;
}

#[test]
async fn test_deployment_tool_snapshot_and_rollback(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_deployment_tool_snapshot_and_rollback(deps).await;
}

#[test]
async fn test_account_usage(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_account_usage(deps).await;
}

#[test]
async fn test_account_usage_history(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_account_usage_history(deps).await;
}

#[test]
async fn test_monthly_usage_mode_transitions(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_monthly_usage_mode_transitions(deps).await;
}

#[test]
async fn test_plan_eligibility_downgrade_serializes_with_account_assignment(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_plan_eligibility_downgrade_serializes_with_account_assignment(deps)
        .await;
}

#[test]
async fn test_monthly_usage_attribution_uses_accrual_revision(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_monthly_usage_attribution_uses_accrual_revision(deps).await;
}

#[test]
async fn test_all_off_resource_reads_do_not_create_monthly_billing_rows(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_all_off_resource_reads_do_not_create_monthly_billing_rows(deps).await;
}

#[test]
async fn committed_usage_with_failed_reload_reports_unavailable_and_recovers(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::resource_usage_reload::committed_usage_with_failed_reload_reports_unavailable_and_recovers(deps).await;
}

#[test]
async fn test_resource_reads_exclude_disabled_monthly_usage_and_baselines(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_resource_reads_exclude_disabled_monthly_usage_and_baselines(deps)
        .await;
}

#[test]
async fn test_monthly_policy_revision_tracks_allowance_changes(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_monthly_policy_revision_tracks_allowance_changes(deps).await;
}

#[test]
async fn test_billable_excess_preserves_fractional_usage_and_refunds(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_billable_excess_preserves_fractional_usage_and_refunds(deps).await;
}

#[test]
async fn test_fractional_memory_attribution_reduces_available_capacity(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_fractional_memory_attribution_reduces_available_capacity(deps).await;
}

#[test]
async fn test_total_grouped_usage_reads_monthly_remainders(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_total_grouped_usage_reads_monthly_remainders(deps).await;
}

#[test]
async fn test_fractional_storage_attribution_reduces_separate_capacities(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_fractional_storage_attribution_reduces_separate_capacities(deps)
        .await;
}

#[test]
async fn test_monthly_usage_mode_consent_invariants(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_monthly_usage_mode_consent_invariants(deps).await;
}

#[test]
async fn test_monthly_usage_mode_baseline_serializes_with_usage_updates(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_monthly_usage_mode_baseline_serializes_with_usage_updates(deps).await;
}

#[test]
async fn test_resource_usage_response_uses_fresh_post_write_policy(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_resource_usage_response_uses_fresh_post_write_policy(deps).await;
}

#[test]
async fn test_live_policy_excludes_grant_expired_while_waiting_for_account_lock(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_live_policy_excludes_grant_expired_while_waiting_for_account_lock(
        deps,
    )
    .await;
}

#[test]
async fn test_monthly_policy_revision_resolves_policy_after_account_lock(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_monthly_policy_revision_resolves_policy_after_account_lock(deps)
        .await;
}

#[test]
async fn test_resource_usage_update_uses_declared_period(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_resource_usage_update_uses_declared_period(deps).await;
}

#[test]
async fn test_account_resource_override_resolution(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_account_resource_override_resolution(deps).await;
}

#[test]
async fn test_account_resource_override_clear_falls_back_to_plan(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_account_resource_override_clear_falls_back_to_plan(deps).await;
}

#[test]
async fn test_admin_resource_grants_resolve_all_dimensions_and_preserve_owner_values(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_admin_resource_grants_resolve_all_dimensions_and_preserve_owner_values(deps).await;
}

#[test]
async fn test_owner_override_mutations_include_active_admin_grant_metadata(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_owner_override_mutations_include_active_admin_grant_metadata(deps)
        .await;
}

#[test]
async fn test_replacing_admin_grant_must_raise_current_grant(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_replacing_admin_grant_must_raise_current_grant(deps).await;
}

#[test]
async fn test_admin_resource_grant_expiry_is_immediate_and_cleanup_is_idempotent(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_admin_resource_grant_expiry_is_immediate_and_cleanup_is_idempotent(
        deps,
    )
    .await;
}

#[test]
async fn test_replacing_expired_admin_grant_records_expiry_before_new_grant(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_replacing_expired_admin_grant_records_expiry_before_new_grant(deps)
        .await;
}

#[test]
async fn test_admin_grant_operations_observe_time_after_locks(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_admin_grant_operations_observe_time_after_locks(deps).await;
}

#[test]
async fn test_cleanup_removes_expired_admin_grant_for_soft_deleted_account(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_cleanup_removes_expired_admin_grant_for_soft_deleted_account(deps)
        .await;
}

#[test]
async fn test_plan_update_preserves_active_grants(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_plan_update_preserves_active_grants(deps).await;
}

#[test]
async fn test_account_plan_change_preserves_active_grants(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_account_plan_change_preserves_active_grants(deps).await;
}

#[test]
async fn test_self_service_clear_serializes_with_account_plan_change(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_self_service_clear_serializes_with_account_plan_change(deps).await;
}

#[test]
async fn test_multi_account_expiry_cleanup_uses_deadlock_safe_lock_order(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_multi_account_expiry_cleanup_uses_deadlock_safe_lock_order(deps)
        .await;
}

#[test]
async fn test_admin_grant_cleanup_rejects_zero_interval(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_admin_grant_cleanup_rejects_zero_interval(deps).await;
}

#[test]
async fn test_storage_limit_discards_out_of_range_override_after_plan_update(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_storage_limit_discards_out_of_range_override_after_plan_update(deps)
        .await;
}

#[test]
async fn test_plan_reseed_deletes_nonconfigurable_overrides_before_reenable(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_plan_reseed_deletes_nonconfigurable_overrides_before_reenable(deps)
        .await;
}

#[test]
async fn test_plan_monthly_amounts_are_upserted(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_plan_monthly_amounts_are_upserted(deps).await;
}

#[test]
async fn test_plan_reseed_clamps_overrides_before_range_expansion(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_plan_reseed_clamps_overrides_before_range_expansion(deps).await;
}

#[test]
async fn test_atomic_user_override_set_validates_current_policy(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_atomic_user_override_set_validates_current_policy(deps).await;
}

#[test]
async fn test_atomic_user_override_set_racing_account_plan_change(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_atomic_user_override_set_racing_account_plan_change(deps).await;
}

#[test]
async fn test_atomic_user_override_set_racing_range_shrink(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_atomic_user_override_set_racing_range_shrink(deps).await;
}

#[test]
async fn test_plan_change_clamps_disk_override(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_plan_change_clamps_disk_override(deps).await;
}

#[test]
async fn test_plan_change_clears_forbidden_disk_override(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_plan_change_clears_forbidden_disk_override(deps).await;
}

#[test]
async fn test_update_http_call_counts(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_update_http_call_counts(deps).await;
}

#[test]
async fn test_mcp_http_policy(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_mcp_http_policy(deps).await;
}

#[test]
async fn test_update_rpc_call_counts(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_update_rpc_call_counts(deps).await;
}

#[test]
async fn test_update_call_counts_batch(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_update_call_counts_batch(deps).await;
}

#[test]
async fn test_resolve_agent_type_owner_no_email(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_resolve_agent_type_owner_no_email(deps).await;
}

#[test]
async fn test_resolve_agent_type_no_deployment_returns_none(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_resolve_agent_type_no_deployment_returns_none(deps).await;
}

#[test]
async fn missing_security_retains_active_route_barrier(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::missing_security_retains_active_route_barrier(deps).await;
}

#[test]
async fn test_security_scheme_login_persistence(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_security_scheme_login_persistence(deps).await;
}

#[test]
async fn test_http_routing_mutation_epoch_serializes_scheme_and_deployment_writes(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_http_routing_mutation_epoch_serializes_scheme_and_deployment_writes(
        deps,
    )
    .await;
}

#[test]
async fn test_resolve_agent_type_nonexistent_revision_returns_none(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_resolve_agent_type_nonexistent_revision_returns_none(deps).await;
}

#[test]
async fn test_resolve_agent_type_unknown_email_returns_none(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_resolve_agent_type_unknown_email_returns_none(deps).await;
}

#[test]
async fn test_mcp_deployment_create_and_update(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_mcp_deployment_create_and_update(deps).await;
}

#[test]
async fn test_mcp_deployment_list_and_delete(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_mcp_deployment_list_and_delete(deps).await;
}

#[test]
async fn test_registry_change_record_and_query(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_registry_change_record_and_query(deps).await;
}

#[test]
async fn test_registry_change_cleanup(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_registry_change_cleanup(deps).await;
}

#[test]
async fn test_registry_change_rollback_leaves_no_gap(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_registry_change_rollback_leaves_no_gap(deps).await;
}

#[test]
async fn test_registry_change_concurrent_writers_take_consecutive_numbers(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_concurrent_writers_take_consecutive_numbers(deps)
        .await;
}

#[test]
async fn test_registry_change_lease_policy_is_stored_once(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_lease_policy_is_stored_once(deps).await;
}

#[test]
async fn test_registry_change_cleanup_keeps_committed_and_removal_numbers(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_cleanup_keeps_committed_and_removal_numbers(deps)
        .await;
}

#[test]
async fn test_registry_change_card_events_round_trip(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_registry_change_card_events_round_trip(deps).await;
}

#[test]
async fn test_registry_change_lease_card_store_writes_its_events(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_lease_card_store_writes_its_events(deps).await;
}

#[test]
async fn test_registry_change_lease_card_store_keeps_no_change_without_its_event(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_lease_card_store_keeps_no_change_without_its_event(
        deps,
    )
    .await;
}

#[test]
async fn test_registry_change_lease_card_store_removals_wait_for_the_fence(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_lease_card_store_removals_wait_for_the_fence(deps)
        .await;
}

#[test]
async fn test_registry_change_replay_and_broadcast(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_registry_change_replay_and_broadcast(deps).await;
}

#[test]
async fn test_registry_change_events_since_and_latest_id(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_registry_change_events_since_and_latest_id(deps).await;
}

#[test]
async fn test_registry_change_mixed_event_types(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_registry_change_mixed_event_types(deps).await;
}

#[test]
async fn test_tool_release_and_grant_repository_contracts(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_tool_release_and_grant_repository_contracts(deps).await;
}

#[test]
async fn test_tool_middleware_release_and_grant_repository_contracts(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_tool_middleware_release_and_grant_repository_contracts(deps).await;
}

#[test]
async fn test_tool_depublication_waits_for_grant_eligibility_lock(db: &PostgresDb) {
    let deps = make_deps(db.pool.clone(), db.pool.clone()).await;
    let owner = deps.create_account().await;
    let actor = AccountId(owner.revision.account_id);
    let app = deps.create_application(actor.0).await;
    let environment = deps.create_env(app.revision.application_id).await;
    let component_name = format!("lock-test-middleware-{}", new_repo_uuid());
    let component_id = new_repo_uuid();
    let component = deps
        .component_repo
        .create(
            environment.revision.environment_id,
            &component_name,
            ComponentRevisionRecord {
                component_id,
                revision_id: 0,
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(actor.0),
                size: 0.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    Vec::new(),
                    Vec::new(),
                    Default::default(),
                )),
                object_store_key: String::new(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let definition = ToolMiddleware {
        name: format!("lock-test-{}", new_repo_uuid()),
        version: "1.0.0".to_string(),
        aliases: Vec::new(),
        doc: Doc::default(),
        skip_on_cache_hit: false,
        parameter_schema: SchemaGraph::empty(),
        scope: ToolMiddlewareScope::Universal,
    };
    let release = ToolMiddlewareReleaseRecord::from_registered_tool_middleware(
        &RegisteredToolMiddleware {
            deployment_revision: DeploymentRevision::INITIAL,
            release_id: None,
            definition,
            provision: ToolProvisionConfig::default(),
            source: ToolMiddlewareSource::Component {
                component_id: ComponentId(component.revision.component_id),
                component_revision: ComponentRevision::try_from(component.revision.revision_id)
                    .unwrap(),
                component_name: golem_common::model::component::ComponentName(component_name),
            },
            owner_account_id: actor,
            owner_account_email: AccountEmail::new(owner.revision.email),
            metadata_version: TOOL_METADATA_WIT_VERSION.to_string(),
            metadata_digest: Default::default(),
        },
        true,
        actor,
    )
    .unwrap();
    let release_id = release.tool_middleware_release_id;
    deps.tool_middleware_release_repo
        .create(release)
        .await
        .unwrap();
    let grant = EnvironmentToolMiddlewareGrantRecord::creation(
        EnvironmentId(environment.revision.environment_id),
        ToolMiddlewareReleaseId(release_id),
        false,
        false,
        false,
        actor,
    );

    let mut environment_blocker = db
        .pool
        .with("test", "environment_grant_insert_blocker")
        .begin()
        .await
        .unwrap();
    let blocker_pid: i32 = environment_blocker
        .fetch_one(
            sqlx::query("SELECT pg_backend_pid() AS pid FROM environments WHERE environment_id = $1 FOR UPDATE")
                .bind(environment.revision.environment_id),
        )
        .await
        .unwrap()
        .get("pid");

    let grant_repo = DbEnvironmentToolMiddlewareGrantRepo::new(db.pool.clone());
    let grant_creation = tokio::spawn(async move { grant_repo.create(grant).await });

    let grant_pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(row) = db
                .pool
                .with("test", "inspect_blocked_grant_insert")
                .fetch_optional(
                    sqlx::query(
                        "SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                     AND query LIKE '%INSERT INTO environment_tool_middleware_grants%' \
                     AND $1 = ANY(pg_blocking_pids(pid))",
                    )
                    .bind(blocker_pid),
                )
                .await
                .unwrap()
            {
                break row.get::<i32, _>("pid");
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real middleware grant create did not block on the environment foreign key");

    let release_repo = DbToolMiddlewareReleaseRepo::new(db.pool.clone());
    let depublication =
        tokio::spawn(async move { release_repo.de_publish(release_id, actor.0).await });
    let depublication_blocked = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked = db.pool.with("test", "inspect_blocked_depublication")
                .fetch_optional(sqlx::query(
                    "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                     AND query LIKE '%UPDATE tool_middleware_releases%' \
                     AND $1 = ANY(pg_blocking_pids(pid))",
                ).bind(grant_pid))
                .await
                .unwrap()
                .is_some();
            if blocked {
                break;
            }
            if depublication.is_finished() {
                panic!("depublication completed instead of waiting for the real grant's eligibility lock");
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        depublication_blocked.is_ok(),
        "Postgres did not report depublication blocked by the grant backend"
    );

    environment_blocker.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), grant_creation)
        .await
        .expect("grant creation did not resume after releasing the environment lock")
        .unwrap()
        .unwrap();
    let de_published = tokio::time::timeout(Duration::from_secs(5), depublication)
        .await
        .expect("depublication did not resume after grant creation committed")
        .unwrap()
        .unwrap();
    assert!(de_published.is_some());
}

/// Tests that Postgres LISTEN/NOTIFY propagates events through the
/// `PostgresRegistryChangeNotifier` background PgListener task.
/// This validates the cross-node broadcast path used in multi-registry deployments.
#[test]
async fn test_pg_notify_propagates_through_notifier(db: &PostgresDb) {
    use std::sync::Arc;
    use uuid::Uuid;

    let repo: Arc<dyn RegistryChangeRepo> = Arc::new(DbRegistryChangeRepo::new(db.pool.clone()));

    let notifier = PostgresRegistryChangeNotifier::new(64, repo.clone(), &db.config);

    let mut join_set = tokio::task::JoinSet::new();
    notifier.start_background_tasks(&mut join_set);

    // Subscribe to the broadcast channel BEFORE writing the event
    let mut rx = notifier.subscribe();

    // Give the PgListener background task time to connect and LISTEN
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Record an event via the repo — this INSERT triggers pg_notify('registry_change', ...)
    let env_id = Uuid::new_v4();
    let event_id = db
        .pool
        .with_tx_err("registry_change", "record_change_event_test", |tx| {
            Box::pin(async move {
                DbRegistryChangeRepo::<PostgresPool>::create_change_event_in_tx(
                    tx,
                    &NewRegistryChangeEvent::deployment_changed(env_id, 42, 42),
                )
                .await
            })
        })
        .await
        .unwrap();
    // The PgListener should pick up the NOTIFY, read the event from the DB,
    // and broadcast it through the sender.
    let received = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(event) if event.event_id() == event_id => break event,
                // The notifier replays the events of all tests on this database, and the channel
                // keeps the newest ones.
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("broadcast channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for event via PgListener");

    assert!(matches!(
        received,
        RegistryChangeEvent::DeploymentChanged {
            environment_id,
            deployment_revision_id: 42,
            ..
        } if environment_id == env_id
    ));

    join_set.abort_all();
}

#[test]
async fn test_environment_discovered_tool_type_ids(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_environment_discovered_tool_type_ids(deps).await;
}

#[test]
async fn test_tool_declaration_revisions(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::common::test_tool_declaration_revisions(deps).await;
}

#[test]
async fn test_environment_type_ids_survive_removal_and_readdition(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_type_ids_survive_removal_and_readdition(deps).await;
}

#[test]
async fn test_environment_type_ids_rollback_and_environment_isolation(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_type_ids_rollback_and_environment_isolation(deps).await;
}

#[test]
async fn test_environment_type_ids_concurrent_deployments(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::common::test_environment_type_ids_concurrent_deployments(deps).await;
}

#[test]
async fn test_account_tree_has_one_root(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::account_tree::test_account_tree_has_one_root(deps).await;
}

#[test]
async fn test_account_tree_sibling_keys(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::account_tree::test_account_tree_sibling_keys(deps).await;
}

#[test]
async fn test_account_tree_failed_writes_leave_no_partial_state(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::account_tree::test_account_tree_failed_writes_leave_no_partial_state(deps).await;
}

#[test]
async fn test_account_tree_maximum_bounds_and_rename(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::account_tree::test_account_tree_maximum_bounds_and_rename(deps).await;
}

#[test]
async fn test_account_tree_grace_reserves_name_until_purge(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::account_tree::test_account_tree_grace_reserves_name_until_purge(deps).await;
}

#[test]
async fn test_account_tree_cache_follows_ancestor_changes(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::account_tree::test_account_tree_cache_follows_ancestor_changes(deps).await;
}

#[test]
async fn test_account_tree_cache_rejects_delayed_load(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_rejects_delayed_load(deps).await;
}

#[test]
async fn test_account_tree_cache_expiry_backup(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_expiry_backup(deps).await;
}

#[test]
async fn test_account_tree_cache_eviction_and_reload(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::account_tree::test_account_tree_cache_eviction_and_reload(deps).await;
}

#[test]
async fn test_account_tree_cache_reads_through_without_lease(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::account_tree::test_account_tree_cache_reads_through_without_lease(deps).await;
}

#[test]
async fn test_plan_definitions_are_versioned_and_owner_scoped(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::plan_storage::test_plan_definitions_are_versioned_and_owner_scoped(deps).await;
}

#[test]
async fn test_plan_assignment_follows_owner_and_latest_revision(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::plan_storage::test_plan_assignment_follows_owner_and_latest_revision(deps).await;
}

#[test]
async fn test_plan_writes_refuse_impossible_ranges(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_writes_refuse_impossible_ranges(deps).await;
}

#[test]
async fn test_plan_opposing_writes_cannot_commit_impossible_range(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::plan_storage::test_plan_opposing_writes_cannot_commit_impossible_range(deps).await;
}

#[test]
async fn test_plan_retire_races_assignment(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_retire_races_assignment(deps).await;
}

#[test]
async fn test_plan_seed_keeps_later_edits(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_seed_keeps_later_edits(deps).await;
}

#[test]
async fn test_plan_operating_defaults_are_validated(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_operating_defaults_are_validated(deps).await;
}

#[test]
async fn test_plan_bounds_round_trip_above_i64_max(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_bounds_round_trip_above_i64_max(deps).await;
}

#[test]
async fn test_plan_edit_scales_with_members(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_edit_scales_with_members(deps).await;
}

#[test]
async fn test_tree_purge_releases_plan_records(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_tree_purge_releases_plan_records(deps).await;
}

#[test]
async fn test_plan_edit_rediscovers_members_after_wait(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_edit_rediscovers_members_after_wait(deps).await;
}

#[test]
async fn test_plan_guard_scope_timeout_and_cancellation(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::plan_storage::test_plan_guard_scope_timeout_and_cancellation(deps).await;
}

#[test]
async fn test_tree_writes_retry_guard_timeouts(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_tree_writes_retry_guard_timeouts(deps).await;
}

#[test]
async fn test_tree_purge_rediscovers_plan_links(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_tree_purge_rediscovers_plan_links(deps).await;
}

#[test]
async fn test_plan_guard_key_collisions(#[dimension(postgres_variant)] deps: &Deps) {
    crate::repo::plan_storage::test_plan_guard_key_collisions(deps).await;
}

#[test]
async fn test_account_tree_cache_keeps_newer_install_over_delayed_load(
    #[dimension(postgres_variant)] deps: &Deps,
) {
    crate::repo::account_tree::test_account_tree_cache_keeps_newer_install_over_delayed_load(deps)
        .await;
}

#[test]
async fn test_notifier_replays_after_listener_reconnect(db: &PostgresDb) {
    crate::repo::notifier_reconnect::test_notifier_replays_after_listener_reconnect(db).await;
}

#[test]
async fn test_notifier_resets_cache_after_journal_gap(db: &PostgresDb) {
    crate::repo::notifier_reconnect::test_notifier_resets_cache_after_journal_gap(db).await;
}

#[test]
async fn test_notifier_resets_cache_after_journal_expiry(db: &PostgresDb) {
    crate::repo::notifier_reconnect::test_notifier_resets_cache_after_journal_expiry(db).await;
}

#[test]
async fn test_registry_change_lease_removal_fences_the_subscribers_of_every_replica(
    db: &PostgresDb,
) {
    crate::repo::notifier_reconnect::test_registry_change_lease_removal_fences_the_subscribers_of_every_replica(db).await;
}
