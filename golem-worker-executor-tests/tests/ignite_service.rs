// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source Available License v1.0 (the "License");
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

//! Service-layer tests for IgniteType / golem:rdbms/ignite2.
//!
//! An Apache Ignite 2.x container is started automatically via Docker
//! (testcontainers). No local Ignite installation or environment variables
//! are required.
//!
//! Run:
//!   cargo test -p golem-worker-executor-tests --test integration ignite_service \
//!     -- --nocapture

use golem_common::model::{AgentId, RdbmsPoolKey};
use golem_test_framework::components::rdb::docker_ignite::DockerIgniteRdb;
use golem_worker_executor::services::golem_config::{RdbmsConfig, RdbmsPoolConfig};
use golem_worker_executor::services::rdbms::ignite::IgniteType;
use golem_worker_executor::services::rdbms::ignite::types::DbValue;
use golem_worker_executor::services::rdbms::{
    Rdbms, RdbmsService, RdbmsServiceDefault, RdbmsTransactionStatus,
};
use std::sync::Arc;
use test_r::{test, test_dep};
use uuid::Uuid;

// ── test dependencies ─────────────────────────────────────────────────────────

#[test_dep(scope = Shared)]
async fn ignite_rdb() -> DockerIgniteRdb {
    DockerIgniteRdb::new().await
}

// ── helpers ───────────────────────────────────────────────────────────────────

fn make_rdbms_service() -> RdbmsServiceDefault {
    RdbmsServiceDefault::new(RdbmsConfig {
        pool: RdbmsPoolConfig {
            max_connections: 10,
            ..Default::default()
        },
        ..Default::default()
    })
}

fn new_worker_id() -> AgentId {
    crate::fresh_owned_agent_id().agent_id
}

fn ignite() -> Arc<dyn Rdbms<IgniteType> + Send + Sync> {
    make_rdbms_service().ignite()
}

const STREAM_ROWS: i32 = 20;

/// A connection to the Ignite container and a table, named with a fresh suffix, that it created.
struct IgniteTable {
    rdbms: Arc<dyn Rdbms<IgniteType> + Send + Sync>,
    key: RdbmsPoolKey,
    worker_id: AgentId,
    table: String,
}

impl IgniteTable {
    /// Connects and creates `{prefix}_{uuid}` with `columns` in a cache of the same name, with
    /// `cache_options` appended to the cache name.
    async fn create(
        ignite_rdb: &DockerIgniteRdb,
        prefix: &str,
        columns: &str,
        cache_options: &str,
    ) -> Self {
        let url = ignite_rdb.connection_url();
        let rdbms = ignite();
        let worker_id = new_worker_id();
        let key = rdbms
            .create(&url, &worker_id)
            .await
            .expect("connect to Ignite");
        let table = format!("{prefix}_{}", Uuid::new_v4().simple());
        rdbms
            .execute(
                &key,
                &worker_id,
                &format!(
                    "CREATE TABLE {table} {columns} WITH \"CACHE_NAME={table}{cache_options}\""
                ),
                vec![],
            )
            .await
            .expect("CREATE TABLE");
        Self {
            rdbms,
            key,
            worker_id,
            table,
        }
    }

    /// Drops the table, ignoring a failure, and removes the connection.
    async fn drop(self) {
        self.rdbms
            .execute(
                &self.key,
                &self.worker_id,
                &format!("DROP TABLE {}", self.table),
                vec![],
            )
            .await
            .ok();
        let _ = self.rdbms.remove(&self.key, &self.worker_id).await;
    }
}

// ── basic connection test ─────────────────────────────────────────────────────

#[test]
async fn ignite_connection_test(ignite_rdb: &DockerIgniteRdb) {
    let url = ignite_rdb.connection_url();
    let rdbms = ignite();
    let worker_id = new_worker_id();

    let key = rdbms
        .create(&url, &worker_id)
        .await
        .expect("connect to Ignite");

    let exists = rdbms.exists(&key, &worker_id).await;
    assert!(exists, "connection should exist after create()");

    let _ = rdbms.remove(&key, &worker_id).await;
    let exists = rdbms.exists(&key, &worker_id).await;
    assert!(!exists, "connection should be gone after remove()");
}

// ── bad URL → query error (IgniteClient connects lazily) ─────────────────────

#[test]
async fn ignite_connection_err_test() {
    let rdbms = ignite();
    let worker_id = new_worker_id();

    // IgniteClient::new() is lazy — create() always succeeds.
    // The TCP connection is made on the first query, so that is what must fail.
    let key = rdbms
        .create("ignite://127.0.0.1:19999", &worker_id)
        .await
        .expect("create() is lazy, always succeeds");

    let result = rdbms.query(&key, &worker_id, "SELECT 1", vec![]).await;
    assert!(result.is_err(), "query to closed port must fail");
}

// ── create / insert / select ──────────────────────────────────────────────────

#[test]
async fn ignite_create_insert_select_test(ignite_rdb: &DockerIgniteRdb) {
    let fixture = IgniteTable::create(
        ignite_rdb,
        "test_users",
        "(id INT PRIMARY KEY, name VARCHAR(200), score DOUBLE)",
        "",
    )
    .await;
    let IgniteTable {
        rdbms,
        key,
        worker_id,
        table,
    } = &fixture;

    for (id, name, score) in [(1i32, "Alice", 9.5_f64), (2, "Bob", 7.0_f64)] {
        rdbms
            .execute(
                key,
                worker_id,
                &format!("INSERT INTO {table} (id, name, score) VALUES (?, ?, ?)"),
                vec![
                    DbValue::Int(id),
                    DbValue::String(name.to_string()),
                    DbValue::Double(score),
                ],
            )
            .await
            .expect("INSERT");
    }

    let all_rows = rdbms
        .query(
            key,
            worker_id,
            &format!("SELECT id, name, score FROM {table} ORDER BY id"),
            vec![],
        )
        .await
        .expect("SELECT");
    let by_id = rdbms
        .query(
            key,
            worker_id,
            &format!("SELECT name FROM {table} WHERE id = ?"),
            vec![DbValue::Int(2)],
        )
        .await
        .expect("SELECT with param");

    assert_eq!(all_rows.rows.len(), 2, "expected 2 rows");
    assert_eq!(
        all_rows.rows[0].values[..3],
        [
            DbValue::Int(1),
            DbValue::String("Alice".to_string()),
            DbValue::Double(9.5)
        ],
        "the first row holds the values inserted for id 1"
    );

    assert_eq!(by_id.rows.len(), 1);
    assert_eq!(by_id.rows[0].values[0], DbValue::String("Bob".to_string()));

    fixture.drop().await;
}

// ── transaction: commit ───────────────────────────────────────────────────────

#[test]
async fn ignite_transaction_commit_test(ignite_rdb: &DockerIgniteRdb) {
    let fixture = IgniteTable::create(
        ignite_rdb,
        "txn_test",
        "(id INT PRIMARY KEY, val VARCHAR(100))",
        ",ATOMICITY=TRANSACTIONAL",
    )
    .await;
    let IgniteTable {
        rdbms,
        key,
        worker_id,
        table,
    } = &fixture;

    let txn = rdbms
        .begin_transaction(key, worker_id)
        .await
        .expect("begin transaction");
    let txn_id = txn.transaction_id();
    txn.execute(
        &format!("INSERT INTO {table} (id, val) VALUES (?, ?)"),
        vec![DbValue::Int(42), DbValue::String("committed".to_string())],
    )
    .await
    .expect("INSERT in txn");
    txn.pre_commit().await.expect("pre_commit");
    txn.commit().await.expect("commit");

    let status = rdbms
        .get_transaction_status(key, worker_id, &txn_id)
        .await
        .expect("get_transaction_status");
    assert_eq!(status, RdbmsTransactionStatus::Committed);

    let result = rdbms
        .query(
            key,
            worker_id,
            &format!("SELECT val FROM {table} WHERE id = ?"),
            vec![DbValue::Int(42)],
        )
        .await
        .expect("SELECT after commit");
    assert_eq!(result.rows.len(), 1, "the committed row is visible");
    assert_eq!(
        result.rows[0].values[0],
        DbValue::String("committed".to_string())
    );

    fixture.drop().await;
}

// ── transaction: rollback ─────────────────────────────────────────────────────

#[test]
async fn ignite_transaction_rollback_test(ignite_rdb: &DockerIgniteRdb) {
    let fixture = IgniteTable::create(
        ignite_rdb,
        "txn_rb",
        "(id INT PRIMARY KEY, val VARCHAR(100))",
        ",ATOMICITY=TRANSACTIONAL",
    )
    .await;
    let IgniteTable {
        rdbms,
        key,
        worker_id,
        table,
    } = &fixture;

    let txn = rdbms
        .begin_transaction(key, worker_id)
        .await
        .expect("begin transaction");
    let txn_id = txn.transaction_id();
    txn.execute(
        &format!("INSERT INTO {table} (id, val) VALUES (?, ?)"),
        vec![
            DbValue::Int(99),
            DbValue::String("should_rollback".to_string()),
        ],
    )
    .await
    .expect("INSERT in txn");
    txn.pre_rollback().await.expect("pre_rollback");
    txn.rollback().await.expect("rollback");

    let status = rdbms
        .get_transaction_status(key, worker_id, &txn_id)
        .await
        .expect("get_transaction_status");
    assert_eq!(status, RdbmsTransactionStatus::RolledBack);

    let result = rdbms
        .query(
            key,
            worker_id,
            &format!("SELECT val FROM {table} WHERE id = ?"),
            vec![DbValue::Int(99)],
        )
        .await
        .expect("SELECT after rollback");
    assert_eq!(result.rows.len(), 0, "rolled-back row must not be visible");

    fixture.drop().await;
}

// ── query stream ──────────────────────────────────────────────────────────────

#[test]
async fn ignite_query_stream_test(ignite_rdb: &DockerIgniteRdb) {
    let fixture = IgniteTable::create(
        ignite_rdb,
        "stream_test",
        "(id INT PRIMARY KEY, val INT)",
        "",
    )
    .await;
    let IgniteTable {
        rdbms,
        key,
        worker_id,
        table,
    } = &fixture;

    for i in 0..STREAM_ROWS {
        rdbms
            .execute(
                key,
                worker_id,
                &format!("INSERT INTO {table} (id, val) VALUES (?, ?)"),
                vec![DbValue::Int(i), DbValue::Int(i * 10)],
            )
            .await
            .expect("INSERT");
    }

    let stream = rdbms
        .query_stream(
            key,
            worker_id,
            &format!("SELECT id, val FROM {table} ORDER BY id"),
            vec![],
        )
        .await
        .expect("query_stream");
    let mut total = 0usize;
    while let Some(rows) = stream.get_next().await.expect("get_next") {
        total += rows.len();
    }

    assert_eq!(
        total, STREAM_ROWS as usize,
        "stream should yield all 20 rows"
    );

    fixture.drop().await;
}
