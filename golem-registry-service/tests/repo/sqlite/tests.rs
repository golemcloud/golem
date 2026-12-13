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
