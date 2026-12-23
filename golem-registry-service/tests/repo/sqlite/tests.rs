// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::{Deps, SqliteDb};
use crate::repo::{TestDb, common, volumes};
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use test_r::{inherit_test_dep, test};

inherit_test_dep!(Deps);
inherit_test_dep!(SqliteDb);

#[test]
async fn volume_catalog_revisions(deps: &Deps) {
    common::volume_catalog_revisions(deps).await;
}

#[test]
async fn volume_catalog_rest(db: &SqliteDb) {
    volumes::volume_catalog_rest(
        DbConfig::Sqlite(DbSqliteConfig {
            database: db.db_path.clone(),
            max_connections: 3,
            foreign_keys: true,
        }),
        TestDb::Sqlite(db.pool.clone()),
    )
    .await;
}

#[test]
async fn volume_catalog_rest_config_boundaries(db: &SqliteDb) {
    volumes::volume_catalog_rest_config_boundaries(DbConfig::Sqlite(DbSqliteConfig {
        database: db.db_path.clone(),
        max_connections: 3,
        foreign_keys: true,
    }))
    .await;
}

#[test]
async fn volume_catalog_rest_name_length(db: &SqliteDb) {
    volumes::volume_catalog_rest_name_length(
        DbConfig::Sqlite(DbSqliteConfig {
            database: db.db_path.clone(),
            max_connections: 3,
            foreign_keys: true,
        }),
        TestDb::Sqlite(db.pool.clone()),
    )
    .await;
}

#[test]
async fn card_store_install_refuses_an_unknown_card_without_foreign_keys(db: &SqliteDb) {
    use golem_common::base_model::caller::Pair;
    use golem_common::base_model::card::v2::CardId;
    use golem_common::model::golem_issuer::GolemIssuer;
    use golem_registry_service::repo::card_store::{CardStoreRepoError, DbCardStoreRepo};
    use golem_registry_service::services::card_store::{CardStoreError, CardStoreService};
    use golem_service_base::db::PoolApi;
    use golem_service_base::db::sqlite::SqlitePool;
    use std::sync::Arc;
    use uuid::Uuid;

    let pool = SqlitePool::configured(&DbSqliteConfig {
        database: db.db_path.clone(),
        max_connections: 1,
        foreign_keys: false,
    })
    .await
    .unwrap();
    let store = CardStoreService::new(
        Arc::new(DbCardStoreRepo::logged(pool.clone())),
        GolemIssuer::generate(),
        golem_registry_service::services::registry_change_notifier::RegistryChangeFence::new(
            Arc::new(crate::repo::NoopRegistryChangeNotifier::new()),
            &golem_registry_service::config::RegistryLeaseConfig::default(),
        ),
    );
    let holder = Pair::new("https://login.acme.example", Uuid::new_v4().to_string());

    assert!(matches!(
        store
            .install(&holder, &CardId::Stored(Uuid::new_v4()))
            .await,
        Err(CardStoreError::Store(CardStoreRepoError::UnknownCard(_)))
    ));
    let (rows,): (i64,) = pool
        .with_ro("test", "card_store_orphans")
        .fetch_one_as(
            sqlx::query_as("SELECT COUNT(*) FROM wallet_entries WHERE holder_subject = $1")
                .bind(&holder.subject),
        )
        .await
        .unwrap();
    assert_eq!(rows, 0);
}
