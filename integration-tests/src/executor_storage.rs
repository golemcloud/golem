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

//! The key-value storage of the worker executors that the test framework starts, and the agent
//! status that the executors store in it.

use anyhow::anyhow;
use golem_common::config::DbPostgresConfig;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{AgentFingerprint, AgentStatusRecord, OwnedAgentId};
use golem_common::serialization::deserialize;
use golem_test_framework::components::rdb::DbInfo;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_worker_executor::services::golem_config::KeyValueStoragePostgresConfig;
use golem_worker_executor::storage::keyvalue::multi_sqlite::MultiSqliteKeyValueStorage;
use golem_worker_executor::storage::keyvalue::postgres::PostgresKeyValueStorage;
use golem_worker_executor::storage::keyvalue::{KeyValueStorage, KeyValueStorageNamespace};
use std::sync::Arc;
use std::time::Duration;

/// How many times [`wait_for_stored_status`] reads the stored status before it gives up.
const STORED_STATUS_READS: u32 = 300;
const STORED_STATUS_POLL: Duration = Duration::from_millis(100);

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

/// The namespace of the status that the worker executors store for the agent incarnation
/// `fingerprint`.
pub fn status_namespace(
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> KeyValueStorageNamespace {
    KeyValueStorageNamespace::AgentStatus {
        owned_agent_id: owned_agent_id.clone(),
        fingerprint,
    }
}

/// The last index of the status that the worker executors stored for the agent incarnation
/// `fingerprint`, or `None` when they stored no status.
pub async fn stored_status_index(
    storage: &Arc<dyn KeyValueStorage + Send + Sync>,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> anyhow::Result<Option<OplogIndex>> {
    // The field of the stored status that holds its last index.
    const CORE_FIELD: &str = "core";
    storage
        .get_all(
            "test",
            "stored_status_index",
            "agent_status",
            status_namespace(owned_agent_id, fingerprint),
        )
        .await?
        .into_iter()
        .find(|(name, _)| name == CORE_FIELD)
        .map(|(_, bytes)| {
            deserialize::<AgentStatusRecord>(&bytes)
                .map(|status| status.oplog_idx)
                .map_err(|error| anyhow!(error))
        })
        .transpose()
}

/// Waits until the status that the worker executors stored for the agent incarnation
/// `fingerprint` covers `last`, the last index of its oplog. The executors store the status in
/// the background.
pub async fn wait_for_stored_status(
    storage: &Arc<dyn KeyValueStorage + Send + Sync>,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    last: OplogIndex,
) -> anyhow::Result<()> {
    for attempt in 0..STORED_STATUS_READS {
        if attempt > 0 {
            tokio::time::sleep(STORED_STATUS_POLL).await;
        }
        let stored = stored_status_index(storage, owned_agent_id, fingerprint).await?;
        if stored.is_some_and(|index| index >= last) {
            return Ok(());
        }
    }
    Err(anyhow!(
        "the stored status of {owned_agent_id} did not reach {last} in {STORED_STATUS_READS} reads"
    ))
}
