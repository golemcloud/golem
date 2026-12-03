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

//! The shard count check of a shard manager in database mode, on SQLite.

use golem_common::config::DbSqliteConfig;
use golem_common::model::NUMBER_OF_SHARDS;
use golem_service_base::db::sqlite::{SqlitePool, migrate};
use golem_service_base::migration::{IncludedMigrationsDir, Migrations};
use golem_shard_manager::config::{GrpcApiConfig, PersistenceConfig, ShardManagerConfig};
use golem_shard_manager::{
    DB_MIGRATIONS, DbRoutingTablePersistence, Deployment, NO_REVISION, RoutingTablePersistence,
    ShardLeaseState,
};
use golem_test_framework::dsl::poll_until;
use std::time::Duration;
use tempfile::TempDir;
use test_r::test;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// A count that the stored state of these tests has and the cluster does not.
const OTHER_SHARD_COUNT: usize = 512;

struct SqliteStore {
    _dir: TempDir,
    config: DbSqliteConfig,
}

impl SqliteStore {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let config = DbSqliteConfig {
            database: dir.path().join("shard-manager.db").display().to_string(),
            max_connections: 4,
            foreign_keys: true,
        };
        migrate(
            &config,
            IncludedMigrationsDir::new(&DB_MIGRATIONS).sqlite_migrations(),
        )
        .await
        .expect("Cannot apply the sqlite migrations");
        Self { _dir: dir, config }
    }

    /// A reader whose default for an empty store is 0 shards, so that a read shows only what is
    /// stored.
    async fn persistence(&self) -> DbRoutingTablePersistence<SqlitePool> {
        let pool = SqlitePool::configured(&self.config)
            .await
            .expect("Cannot create the sqlite pool");
        DbRoutingTablePersistence::new(pool, 0)
    }

    fn shard_manager_config(&self) -> ShardManagerConfig {
        ShardManagerConfig {
            http_port: 0,
            grpc: GrpcApiConfig {
                port: 0,
                ..GrpcApiConfig::default()
            },
            persistence: PersistenceConfig::Sqlite(self.config.clone()),
            registry_service: crate::fake_registry::config(),
            ..ShardManagerConfig::default()
        }
    }
}

async fn start(config: &ShardManagerConfig) -> (anyhow::Result<()>, JoinSet<anyhow::Result<()>>) {
    let mut join_set = JoinSet::new();
    let result = timeout(
        STARTUP_TIMEOUT,
        golem_shard_manager::run(
            config,
            Deployment::Standalone {
                shutdown: CancellationToken::new(),
            },
            prometheus::Registry::new(),
            &mut join_set,
        ),
    )
    .await
    .expect("The shard manager neither started nor failed within the startup timeout");
    (result.map(|_| ()), join_set)
}

#[test]
async fn a_stored_state_with_another_shard_count_is_refused_on_sqlite() {
    let store = SqliteStore::new().await;
    let mut stored = ShardLeaseState::new(OTHER_SHARD_COUNT);
    stored.bump_revision().expect("The revision should advance");
    store
        .persistence()
        .await
        .write(&stored, NO_REVISION)
        .await
        .expect("Cannot store the shard lease state");

    let (result, mut join_set) = start(&store.shard_manager_config()).await;
    join_set.abort_all();

    let message = format!(
        "{:#}",
        result.expect_err("A stored state with another shard count must be refused at startup")
    );
    assert!(
        message.contains(&format!("written with {OTHER_SHARD_COUNT} shards")),
        "The refusal must name the stored count: {message}"
    );
    assert!(
        message.contains(&format!("has {NUMBER_OF_SHARDS} shards")),
        "The refusal must name the shard count of the cluster: {message}"
    );
}

#[test]
async fn an_empty_sqlite_store_starts_with_1024_shards() {
    let store = SqliteStore::new().await;

    let (result, mut join_set) = start(&store.shard_manager_config()).await;
    result.expect("A shard manager on an empty store must start");

    let persistence = store.persistence().await;
    let stored = poll_until(
        STARTUP_TIMEOUT,
        Duration::from_millis(50),
        "the shard manager to store its state",
        || async {
            let (state, revision) = persistence.read().await?;
            Ok(if revision != NO_REVISION {
                Ok(state)
            } else {
                Err("no stored revision".to_string())
            })
        },
    )
    .await
    .expect("The shard manager did not store its state");
    join_set.abort_all();

    assert_eq!(stored.number_of_shards, NUMBER_OF_SHARDS);
}
