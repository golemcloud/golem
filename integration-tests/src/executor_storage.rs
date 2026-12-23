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

//! The key-value storage of the worker executors that the test framework starts.

use anyhow::anyhow;
use golem_service_support::config::DbPostgresConfig;
use golem_test_framework::components::rdb::DbInfo;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_worker_executor::services::golem_config::KeyValueStoragePostgresConfig;
use golem_worker_executor::storage::keyvalue::KeyValueStorage;
use golem_worker_executor::storage::keyvalue::multi_sqlite::MultiSqliteKeyValueStorage;
use golem_worker_executor::storage::keyvalue::postgres::PostgresKeyValueStorage;
use std::sync::Arc;

/// The key-value storage that the worker executors of `deps` keep their records in.
pub async fn executor_key_value_storage(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<Arc<dyn KeyValueStorage + Send + Sync>> {
    // The PostgreSQL schema that the test framework gives the worker executors.
    const NAMESPACE: &str = "golem_worker_executor";
    match deps.rdb().info() {
        // A SQLite state store keeps the key-values of the worker executors in one database
        // per namespace under `kv-store` in the data directory.
        DbInfo::Sqlite(path) => Ok(Arc::new(MultiSqliteKeyValueStorage::new(
            &path.join("kv-store"),
            1,
            false,
        ))),
        DbInfo::Postgres(postgres) => Ok(Arc::new(
            PostgresKeyValueStorage::configured(&KeyValueStoragePostgresConfig {
                postgres: DbPostgresConfig {
                    host: postgres.public_host.clone(),
                    database: postgres.database_name.clone(),
                    username: postgres.username.clone(),
                    password: postgres.password.clone(),
                    port: postgres.public_port,
                    max_connections: 1,
                    schema: Some(NAMESPACE.to_string()),
                    acquire_timeout: None,
                },
            })
            .await
            .map_err(|error| anyhow!(error))?,
        )),
        DbInfo::Mysql(_) => anyhow::bail!("worker executors do not store key-values in MySQL"),
    }
}
