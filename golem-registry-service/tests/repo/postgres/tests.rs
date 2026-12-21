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

use super::{Deps, PostgresDb, PostgresTlsDb, test_r_get_dep_tags_postgres_variant};
use crate::repo::{TestDb, common, volumes};
use golem_service_support::config::DbConfig;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(PostgresDb);
inherit_test_dep!(PostgresTlsDb);

#[test]
async fn volume_catalog_revisions(#[dimension(postgres_variant)] deps: &Deps) {
    common::volume_catalog_revisions(deps).await;
}

#[test]
async fn volume_catalog_rest(db: &PostgresDb) {
    volumes::volume_catalog_rest(
        DbConfig::Postgres(db.config.clone()),
        TestDb::Postgres(db.pool.clone()),
    )
    .await;
}

#[test]
async fn volume_catalog_rest_tls(db: &PostgresTlsDb) {
    volumes::volume_catalog_rest(
        DbConfig::Postgres(db.config.clone()),
        TestDb::Postgres(db.pool.clone()),
    )
    .await;
}

#[test]
async fn volume_catalog_rest_config_boundaries(db: &PostgresDb) {
    volumes::volume_catalog_rest_config_boundaries(DbConfig::Postgres(db.config.clone())).await;
}

#[test]
async fn volume_catalog_rest_name_length(db: &PostgresDb) {
    volumes::volume_catalog_rest_name_length(
        DbConfig::Postgres(db.config.clone()),
        TestDb::Postgres(db.pool.clone()),
    )
    .await;
}
