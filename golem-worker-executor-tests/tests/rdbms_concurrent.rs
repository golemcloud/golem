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

//! Concurrent RDBMS operations, run by the `RdbmsConcurrency` and `RdbmsShared` agents of the
//! `host_api_tests` component. The test blocks a guest statement through the database: on
//! Postgres and MySQL it holds the row lock of `<table>_lock` in its own transaction and releases
//! it by committing. Ignite has no lock the test can hold, so a wrapper of the executor's Ignite
//! service holds the statements marked `/* gate */` instead.

use crate::Tracing;
use async_trait::async_trait;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{AgentId, IdempotencyKey, OwnedAgentId, RdbmsPoolKey, TransactionId};
use golem_common::{agent_key, data_value};
use golem_test_framework::components::rdb::docker_ignite::DockerIgniteRdb;
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::rdbms::RdbmsError;
use golem_worker_executor::services::rdbms::ignite::IgniteType;
use golem_worker_executor::services::rdbms::ignite::types::DbValue as IgniteValue;
use golem_worker_executor::services::rdbms::{
    DbResult, DbResultStream, DbTransaction, Rdbms, RdbmsService, RdbmsServiceDefault, RdbmsStatus,
    RdbmsTransactionStatus,
};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use tokio::sync::watch;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

#[test_dep(scope = Shared)]
async fn postgres() -> DockerPostgresRdb {
    DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await
}

#[test_dep(scope = Shared)]
async fn mysql() -> DockerMysqlRdb {
    DockerMysqlRdb::new(&Uuid::new_v4().to_string()).await
}

const SETTLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
/// Rows of `<table>_rows`: at least three batches of a result stream on every engine.
const STREAM_ROWS: i64 = 300;

/// Holds the Ignite statements marked `/* gate */` while the test keeps it closed, as the row
/// lock of `<table>_lock` holds them on Postgres and MySQL.
struct Gate {
    open: watch::Sender<bool>,
    waiting: AtomicI64,
    next_seq: AtomicI64,
}

impl Gate {
    fn new() -> Self {
        Self {
            open: watch::Sender::new(true),
            waiting: AtomicI64::new(0),
            next_seq: AtomicI64::new(0),
        }
    }

    /// Waits while the gate is closed if `statement` is gated. Ignite has no auto-increment
    /// column, so the gate numbers the guest's inserts in the order they reach the database.
    async fn pass(&self, statement: &str) -> String {
        if statement.contains("/* gate */") {
            self.waiting.fetch_add(1, Ordering::SeqCst);
            let _ = self.open.subscribe().wait_for(|open| *open).await;
            self.waiting.fetch_sub(1, Ordering::SeqCst);
        }
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        statement.replacen("(id) VALUES (", &format!("(seq, id) VALUES ({seq}, "), 1)
    }
}

struct GatedService {
    inner: Arc<dyn RdbmsService>,
    gate: Arc<Gate>,
}

impl RdbmsService for GatedService {
    fn ignite(&self) -> Arc<dyn Rdbms<IgniteType>> {
        Arc::new(GatedIgnite {
            inner: self.inner.ignite(),
            gate: self.gate.clone(),
        })
    }
    fn mysql(&self) -> Arc<dyn Rdbms<golem_worker_executor::services::rdbms::mysql::MysqlType>> {
        self.inner.mysql()
    }
    fn postgres(
        &self,
    ) -> Arc<dyn Rdbms<golem_worker_executor::services::rdbms::postgres::PostgresType>> {
        self.inner.postgres()
    }
}

struct GatedIgnite {
    inner: Arc<dyn Rdbms<IgniteType>>,
    gate: Arc<Gate>,
}

#[async_trait]
impl Rdbms<IgniteType> for GatedIgnite {
    async fn create(&self, address: &str, agent: &AgentId) -> Result<RdbmsPoolKey, RdbmsError> {
        self.inner.create(address, agent).await
    }
    async fn exists(&self, key: &RdbmsPoolKey, agent: &AgentId) -> bool {
        self.inner.exists(key, agent).await
    }
    async fn remove(&self, key: &RdbmsPoolKey, agent: &AgentId) -> bool {
        self.inner.remove(key, agent).await
    }
    async fn execute(
        &self,
        key: &RdbmsPoolKey,
        agent: &AgentId,
        statement: &str,
        params: Vec<IgniteValue>,
    ) -> Result<u64, RdbmsError> {
        let statement = self.gate.pass(statement).await;
        self.inner.execute(key, agent, &statement, params).await
    }
    async fn query_stream(
        &self,
        key: &RdbmsPoolKey,
        agent: &AgentId,
        statement: &str,
        params: Vec<IgniteValue>,
    ) -> Result<Arc<dyn DbResultStream<IgniteType> + Send + Sync>, RdbmsError> {
        self.inner.query_stream(key, agent, statement, params).await
    }
    async fn query(
        &self,
        key: &RdbmsPoolKey,
        agent: &AgentId,
        statement: &str,
        params: Vec<IgniteValue>,
    ) -> Result<DbResult<IgniteType>, RdbmsError> {
        self.inner.query(key, agent, statement, params).await
    }
    async fn begin_transaction(
        &self,
        key: &RdbmsPoolKey,
        agent: &AgentId,
    ) -> Result<Arc<dyn DbTransaction<IgniteType> + Send + Sync>, RdbmsError> {
        Ok(Arc::new(GatedTransaction {
            inner: self.inner.begin_transaction(key, agent).await?,
            gate: self.gate.clone(),
        }))
    }
    async fn get_transaction_status(
        &self,
        key: &RdbmsPoolKey,
        agent: &AgentId,
        transaction: &TransactionId,
    ) -> Result<RdbmsTransactionStatus, RdbmsError> {
        self.inner
            .get_transaction_status(key, agent, transaction)
            .await
    }
    async fn cleanup_transaction(
        &self,
        key: &RdbmsPoolKey,
        agent: &AgentId,
        transaction: &TransactionId,
    ) -> Result<(), RdbmsError> {
        self.inner
            .cleanup_transaction(key, agent, transaction)
            .await
    }
    async fn status(&self) -> RdbmsStatus {
        self.inner.status().await
    }
}

struct GatedTransaction {
    inner: Arc<dyn DbTransaction<IgniteType> + Send + Sync>,
    gate: Arc<Gate>,
}

#[async_trait]
impl DbTransaction<IgniteType> for GatedTransaction {
    fn transaction_id(&self) -> TransactionId {
        self.inner.transaction_id()
    }
    async fn execute(&self, statement: &str, params: Vec<IgniteValue>) -> Result<u64, RdbmsError> {
        let statement = self.gate.pass(statement).await;
        self.inner.execute(&statement, params).await
    }
    async fn query(
        &self,
        statement: &str,
        params: Vec<IgniteValue>,
    ) -> Result<DbResult<IgniteType>, RdbmsError> {
        self.inner.query(statement, params).await
    }
    async fn query_stream(
        &self,
        statement: &str,
        params: Vec<IgniteValue>,
    ) -> Result<Arc<dyn DbResultStream<IgniteType> + Send + Sync>, RdbmsError> {
        self.inner.query_stream(statement, params).await
    }
    async fn pre_commit(&self) -> Result<(), RdbmsError> {
        self.inner.pre_commit().await
    }
    async fn pre_rollback(&self) -> Result<(), RdbmsError> {
        self.inner.pre_rollback().await
    }
    async fn commit(&self) -> Result<(), RdbmsError> {
        self.inner.commit().await
    }
    async fn rollback(&self) -> Result<(), RdbmsError> {
        self.inner.rollback().await
    }
    async fn rollback_if_open(&self) -> Result<(), RdbmsError> {
        self.inner.rollback_if_open().await
    }
}

/// The test's own Ignite client, and the gate of the executor's Ignite service.
struct IgniteDatabase {
    rdbms: Arc<dyn Rdbms<IgniteType>>,
    key: RdbmsPoolKey,
    agent: AgentId,
    gate: Arc<Gate>,
}

impl IgniteDatabase {
    async fn ints(&self, statement: &str) -> anyhow::Result<Vec<i32>> {
        let result = self
            .rdbms
            .query(&self.key, &self.agent, statement, vec![])
            .await
            .map_err(|error| anyhow::anyhow!("{statement}: {error}"))?;
        result
            .rows
            .into_iter()
            .map(|row| match row.values.first() {
                Some(IgniteValue::Int(value)) => Ok(*value),
                Some(IgniteValue::Long(value)) => Ok(*value as i32),
                value => Err(anyhow::anyhow!("{statement}: not an integer: {value:?}")),
            })
            .collect()
    }
}

/// The test's own connection to the database of one engine.
enum Database {
    Postgres(sqlx::PgPool),
    Mysql(sqlx::MySqlPool),
    Ignite(IgniteDatabase),
}

/// A transaction of the test that holds the row lock of `<table>_lock`, or the closed gate.
enum LockHolder {
    Postgres(sqlx::Transaction<'static, sqlx::Postgres>),
    Mysql(sqlx::Transaction<'static, sqlx::MySql>),
    Ignite(Arc<Gate>),
}

impl LockHolder {
    async fn release(self) -> anyhow::Result<()> {
        match self {
            Self::Postgres(tx) => tx.commit().await?,
            Self::Mysql(tx) => tx.commit().await?,
            Self::Ignite(gate) => {
                gate.open.send_replace(true);
            }
        }
        Ok(())
    }
}

impl Database {
    fn engine(&self) -> &'static str {
        match self {
            Self::Postgres(_) => "postgres",
            Self::Mysql(_) => "mysql",
            Self::Ignite(_) => "ignite",
        }
    }

    /// The database that the permission of the agents names.
    fn permission_database(&self) -> &'static str {
        match self {
            Self::Postgres(_) => "postgres",
            Self::Mysql(_) => "mysql",
            Self::Ignite(_) => "default",
        }
    }

    async fn execute(&self, statement: &str) -> anyhow::Result<()> {
        match self {
            Self::Postgres(pool) => {
                sqlx::query(statement).execute(pool).await?;
            }
            Self::Mysql(pool) => {
                sqlx::query(statement).execute(pool).await?;
            }
            Self::Ignite(db) => {
                db.rdbms
                    .execute(&db.key, &db.agent, statement, vec![])
                    .await
                    .map_err(|error| anyhow::anyhow!("{statement}: {error}"))?;
            }
        }
        Ok(())
    }

    /// Creates `table` (the guest's inserts in order), `<table>_lock` (one row the test can
    /// lock) and `<table>_rows` (the rows a stream reads).
    async fn create_tables(&self, table: &str) -> anyhow::Result<()> {
        match self {
            Self::Postgres(_) => {
                self.execute(&format!("CREATE TABLE {table} (seq SERIAL, id INT)"))
                    .await?;
                self.execute(&format!(
                    "CREATE TABLE {table}_rows AS SELECT generate_series(1, {STREAM_ROWS}) AS id"
                ))
                .await?;
            }
            Self::Mysql(_) => {
                self.execute(&format!(
                    "CREATE TABLE {table} (seq INT AUTO_INCREMENT PRIMARY KEY, id INT)"
                ))
                .await?;
                self.execute(&format!("CREATE TABLE {table}_rows (id INT)"))
                    .await?;
                self.execute(&format!(
                    "INSERT INTO {table}_rows (id) WITH RECURSIVE s(n) AS \
                     (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < {STREAM_ROWS}) \
                     SELECT n FROM s"
                ))
                .await?;
            }
            Self::Ignite(_) => {
                let with =
                    |name: &str| format!("WITH \"CACHE_NAME={name},ATOMICITY=TRANSACTIONAL\"");
                self.execute(&format!(
                    "CREATE TABLE {table} (seq BIGINT PRIMARY KEY, id INT) {}",
                    with(table)
                ))
                .await?;
                self.execute(&format!(
                    "CREATE TABLE {table}_rows (id INT PRIMARY KEY, v INT) {}",
                    with(&format!("{table}_rows"))
                ))
                .await?;
                self.execute(&format!(
                    "INSERT INTO {table}_rows (id, v) SELECT x, x FROM system_range(1, {STREAM_ROWS})"
                ))
                .await?;
                self.execute(&format!(
                    "CREATE TABLE {table}_lock (k INT PRIMARY KEY, v INT) {}",
                    with(&format!("{table}_lock"))
                ))
                .await?;
                return self
                    .execute(&format!("INSERT INTO {table}_lock (k, v) VALUES (1, 0)"))
                    .await;
            }
        }
        self.execute(&format!(
            "CREATE TABLE {table}_lock (k INT PRIMARY KEY, v INT)"
        ))
        .await?;
        self.execute(&format!("INSERT INTO {table}_lock (k, v) VALUES (1, 0)"))
            .await
    }

    async fn drop_tables(&self, table: &str) -> anyhow::Result<()> {
        for suffix in ["", "_lock", "_rows"] {
            self.execute(&format!("DROP TABLE {table}{suffix}")).await?;
        }
        Ok(())
    }

    async fn hold_lock(&self, table: &str) -> anyhow::Result<LockHolder> {
        let statement = format!("SELECT v FROM {table}_lock WHERE k = 1 FOR UPDATE");
        Ok(match self {
            Self::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(&statement).execute(&mut *tx).await?;
                LockHolder::Postgres(tx)
            }
            Self::Mysql(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(&statement).execute(&mut *tx).await?;
                LockHolder::Mysql(tx)
            }
            Self::Ignite(db) => {
                db.gate.open.send_replace(false);
                LockHolder::Ignite(db.gate.clone())
            }
        })
    }

    /// The number of statements that wait for the row lock of `<table>_lock`.
    async fn lock_waiters(&self, table: &str) -> anyhow::Result<i64> {
        let marker = format!("%{table}_lock%");
        Ok(match self {
            Self::Postgres(pool) => {
                sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE wait_event_type = 'Lock' AND query LIKE $1 \
                     AND pid <> pg_backend_pid()",
                )
                .bind(marker)
                .fetch_one(pool)
                .await?
            }
            // MySQL refreshes `INNODB_TRX` only after a pause in its reads, so the polls of two
            // tests can keep it stale. `data_locks` is live.
            Self::Mysql(pool) => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM performance_schema.data_locks \
                     WHERE lock_status = 'WAITING' AND object_name = ?",
                )
                .bind(format!("{table}_lock"))
                .fetch_one(pool)
                .await?
            }
            Self::Ignite(db) => db.gate.waiting.load(Ordering::SeqCst),
        })
    }

    async fn await_lock_waiter(&self, table: &str) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + SETTLE;
        while self.lock_waiters(table).await? == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no guest statement waits for the lock of {table}_lock"
            );
            tokio::time::sleep(POLL).await;
        }
        Ok(())
    }

    /// The ids the guest inserted into `table`, in insertion order.
    async fn inserted_ids(&self, table: &str) -> anyhow::Result<Vec<i32>> {
        let statement = format!("SELECT id FROM {table} ORDER BY seq");
        Ok(match self {
            Self::Postgres(pool) => sqlx::query_scalar(&statement).fetch_all(pool).await?,
            Self::Mysql(pool) => sqlx::query_scalar(&statement).fetch_all(pool).await?,
            Self::Ignite(db) => db.ints(&statement).await?,
        })
    }

    async fn await_inserted(&self, table: &str, ids: &[i32]) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let mut actual = self.inserted_ids(table).await?;
            actual.sort_unstable();
            if actual == ids {
                return Ok(());
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{table} holds {actual:?}, expected {ids:?}"
            );
            tokio::time::sleep(POLL).await;
        }
    }

    /// How many guest statements updated the locked row.
    async fn lock_updates(&self, table: &str) -> anyhow::Result<i32> {
        let statement = format!("SELECT v FROM {table}_lock WHERE k = 1");
        Ok(match self {
            Self::Postgres(pool) => sqlx::query_scalar(&statement).fetch_one(pool).await?,
            Self::Mysql(pool) => sqlx::query_scalar(&statement).fetch_one(pool).await?,
            Self::Ignite(db) => db.ints(&statement).await?[0],
        })
    }
}

struct Fixture {
    context: TestContext,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    database: Database,
    address: String,
    table: String,
}

impl Fixture {
    async fn new(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        database: Database,
        address: String,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let overrides = match &database {
            Database::Ignite(db) => {
                let gate = db.gate.clone();
                TestExecutorOverrides {
                    wrap_rdbms_service: Some(Arc::new(move |inner| {
                        Arc::new(GatedService {
                            inner,
                            gate: gate.clone(),
                        })
                    })),
                    ..Default::default()
                }
            }
            _ => TestExecutorOverrides::default(),
        };
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let database_name = database.permission_database();
        let table = format!("concurrent_{}", Uuid::new_v4().simple());
        let mut component = executor.component_dep(&context.default_environment_id, host_api_tests);
        for agent in ["RdbmsConcurrency", "RdbmsShared"] {
            // The `pg_stat_activity` and `INNODB_TRX` probes are not analyzable SQL.
            component = component.update_agent_provision_config(agent, |config| {
                config.initial_permissions.lower_bound.positive.push(
                    golem_common::model::card::parse_polymorphic_permission(&format!(
                        "rdbms(?env) @ * : unanalyzed : database({database_name})"
                    ))
                    .unwrap(),
                );
            });
        }
        let component = component
            .update_agent_provision_config("RdbmsConcurrency", |config| {
                for verb in ["query", "mutate"] {
                    config.initial_permissions.lower_bound.negative.push(
                        golem_common::model::card::parse_polymorphic_permission(&format!(
                            "rdbms(?env) @ * : {verb} : {database_name}.*.{table}_denied"
                        ))
                        .unwrap(),
                    );
                }
            })
            .store()
            .await?;
        database.create_tables(&table).await?;
        Ok(Self {
            context,
            executor,
            component,
            database,
            address,
            table,
        })
    }

    fn agent(&self, agent_type: &str) -> ParsedAgentKey {
        match agent_type {
            "RdbmsShared" => agent_key!("RdbmsShared", self.table.clone()),
            _ => agent_key!("RdbmsConcurrency", self.table.clone()),
        }
    }

    /// Starts `scenario` in a separate task; the returned handle resolves to its outcome.
    fn spawn_scenario(
        &self,
        scenario: &str,
    ) -> tokio::task::JoinHandle<anyhow::Result<Result<String, String>>> {
        let executor = self.executor.clone();
        let component = self.component.clone();
        let agent = self.agent("RdbmsConcurrency");
        let input = data_value!(
            self.database.engine().to_string(),
            scenario.to_string(),
            self.address.clone(),
            self.table.clone()
        );
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, "run", input)
                .await?
                .into_typed::<Result<String, String>>()
        })
    }

    async fn run_scenario(&self, scenario: &str) -> anyhow::Result<Result<String, String>> {
        tokio::time::timeout(Duration::from_secs(120), self.spawn_scenario(scenario)).await??
    }

    async fn agent_id(&self, agent_type: &str) -> anyhow::Result<OwnedAgentId> {
        self.executor
            .start_agent(&self.component.id, self.agent(agent_type))
            .await
    }

    async fn finish(self) -> anyhow::Result<()> {
        self.database.drop_tables(&self.table).await?;
        drop(self.executor);
        drop(self.context);
        Ok(())
    }
}

async fn postgres_database(postgres: &DockerPostgresRdb) -> anyhow::Result<(Database, String)> {
    let address = postgres.public_connection_string();
    Ok((
        Database::Postgres(sqlx::PgPool::connect(&address).await?),
        address,
    ))
}

async fn ignite_database(ignite: &DockerIgniteRdb) -> anyhow::Result<(Database, String)> {
    let address = ignite.connection_url();
    let key = RdbmsPoolKey::from(&address).map_err(|error| anyhow::anyhow!(error))?;
    Ok((
        Database::Ignite(IgniteDatabase {
            rdbms: RdbmsServiceDefault::default().ignite(),
            key,
            agent: crate::fresh_owned_agent_id().agent_id,
            gate: Arc::new(Gate::new()),
        }),
        address,
    ))
}

async fn mysql_database(mysql: &DockerMysqlRdb) -> anyhow::Result<(Database, String)> {
    let address = mysql.public_connection_string();
    Ok((
        Database::Mysql(sqlx::MySqlPool::connect(&address).await?),
        address,
    ))
}

/// One invocation: task A is blocked on connection A; task B makes another host call and a
/// statement on connection B, which completes while A is still blocked.
async fn independent_connections(fixture: Fixture) -> anyhow::Result<()> {
    let Fixture {
        ref database,
        ref table,
        ..
    } = fixture;
    let lock = database.hold_lock(table).await?;
    let invocation = fixture.spawn_scenario("independent");
    database.await_lock_waiter(table).await?;

    database.await_inserted(table, &[2]).await?;
    assert!(
        !invocation.is_finished(),
        "task A is still blocked on connection A"
    );

    lock.release().await?;
    assert_eq!(invocation.await??, Ok("b-before-a".to_string()));
    assert_eq!(database.lock_updates(table).await?, 1);
    fixture.finish().await
}

/// Independent statements on one connection complete while the first is blocked. Concurrent
/// statements on one transaction all succeed through the adapter mutex. Neither case requires
/// issue ordering, and each statement has its effect exactly once.
async fn concurrent_statements(fixture: Fixture, scenario: &str) -> anyhow::Result<()> {
    let Fixture {
        ref database,
        ref table,
        ..
    } = fixture;
    let lock = database.hold_lock(table).await?;
    let invocation = fixture.spawn_scenario(scenario);
    database.await_lock_waiter(table).await?;

    let expected = if scenario == "connection-statements" {
        // The guest inserts 4 only after it has awaited both independent statements.
        database.await_inserted(table, &[2, 3, 4]).await?;
        assert!(
            !invocation.is_finished(),
            "the first statement is still blocked when the independent statements complete"
        );
        assert_eq!(database.lock_waiters(table).await?, 1);
        vec![2, 3, 4]
    } else {
        vec![2, 3]
    };

    lock.release().await?;
    assert_eq!(
        invocation.await??,
        Ok("Ok(1);Ok(1);Ok(1)".to_string()),
        "{scenario}: every statement succeeds, without a busy error"
    );
    let mut actual = database.inserted_ids(table).await?;
    actual.sort_unstable();
    assert_eq!(actual, expected);
    assert_eq!(database.lock_updates(table).await?, 1);
    fixture.finish().await
}

/// A transaction stream is read across awaits while a sibling connection works between the
/// batches. A statement on the transaction waits for the end of the stream on Postgres and
/// MySQL. On Ignite it runs after the first batch, and the stream still returns every row.
async fn transaction_stream_across_awaits(fixture: Fixture) -> anyhow::Result<()> {
    let outcome = fixture.run_scenario("transaction-stream").await?;
    assert_eq!(outcome, Ok(format!("rows={STREAM_ROWS};batches=many")));
    let mut ids = fixture.database.inserted_ids(&fixture.table).await?;
    let statement = ids
        .iter()
        .position(|id| *id == 1)
        .expect("the statement ran");
    ids.remove(statement);
    assert!(
        ids.iter().all(|id| *id == 2) && ids.len() > 1,
        "the sibling inserted between the batches: {ids:?}"
    );
    if matches!(fixture.database, Database::Ignite(_)) {
        assert_eq!(statement, 0, "the statement ran between the batches");
    } else {
        assert_eq!(
            statement,
            ids.len(),
            "the transaction's statement ran after every sibling insert"
        );
    }
    fixture.finish().await
}

/// Two overlapping invocations of a `serial = false` agent: B finishes while A's statement is
/// blocked.
async fn overlapping_invocations(fixture: Fixture) -> anyhow::Result<()> {
    let Fixture {
        ref executor,
        ref component,
        ref database,
        ref table,
        ref address,
        ..
    } = fixture;
    let agent = fixture.agent("RdbmsShared");
    let engine = database.engine().to_string();
    let lock = database.hold_lock(table).await?;
    let a = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let input = data_value!(
            engine.clone(),
            address.clone(),
            format!("UPDATE {table}_lock SET v = v + 1 WHERE k = 1 /* gate */")
        );
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, "execute", input)
                .await
        })
    };
    database.await_lock_waiter(table).await?;

    executor
        .invoke_and_await_agent(
            component,
            &agent,
            "execute",
            data_value!(
                engine.clone(),
                address.clone(),
                format!("INSERT INTO {table} (id) VALUES (2)")
            ),
        )
        .await?;
    assert!(!a.is_finished(), "A is still blocked when B finishes");
    lock.release().await?;
    a.await??;

    let agent_id = fixture.agent_id("RdbmsShared").await?;
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let mut started = Vec::new();
    let mut finished = Vec::new();
    for entry in &oplog {
        match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => {
                if let PublicAgentInvocation::AgentMethodInvocation(call) = &params.invocation
                    && call.method_name == "execute"
                {
                    started.push((call.invocation_id, entry.oplog_index));
                }
            }
            PublicOplogEntry::AgentInvocationFinished(params) => {
                finished.push((params.invocation_id, entry.oplog_index));
            }
            _ => {}
        }
    }
    let finished_at = |invocation| {
        finished
            .iter()
            .find(|(id, _)| *id == invocation)
            .map(|(_, index)| *index)
            .expect("the invocation finished")
    };
    let [(a_id, a_started), (b_id, b_started)] = started[..] else {
        panic!("two execute invocations: {started:?}");
    };
    assert!(
        a_started < b_started
            && b_started < finished_at(b_id)
            && finished_at(b_id) < finished_at(a_id),
        "A started < B started < B finished < A finished"
    );
    assert_eq!(database.inserted_ids(table).await?, vec![2]);
    assert_eq!(database.lock_updates(table).await?, 1);
    fixture.finish().await
}

/// The guest traps while a transaction statement waits on the database for a lock that the
/// test holds. A guest panic fails the agent permanently. Cleaning up the trapped transaction
/// rolls it back: nothing it wrote is visible, and it holds no lock once its statement ends.
async fn trap_while_dispatched(fixture: Fixture) -> anyhow::Result<()> {
    let Fixture {
        ref database,
        ref table,
        ..
    } = fixture;
    let lock = database.hold_lock(table).await?;
    let invocation = fixture.spawn_scenario("trap-while-dispatched");
    database.await_lock_waiter(table).await?;

    let outcome = tokio::time::timeout(Duration::from_secs(120), invocation).await??;
    assert!(outcome.is_err(), "the invocation traps: {outcome:?}");
    lock.release().await?;

    let relocked = tokio::time::timeout(SETTLE, database.hold_lock(table))
        .await
        .expect("the trapped transaction releases its row lock")?;
    relocked.release().await?;
    assert_eq!(
        database.inserted_ids(table).await?,
        Vec::<i32>::new(),
        "the trapped transaction's insert is rolled back"
    );
    assert_eq!(
        database.lock_updates(table).await?,
        0,
        "the trapped transaction's update is rolled back"
    );
    fixture.finish().await
}

/// A constraint violation, an unreachable server and a permission denial, issued concurrently,
/// each reach the guest as their own typed error.
async fn typed_errors(fixture: Fixture) -> anyhow::Result<()> {
    assert_eq!(
        fixture.run_scenario("typed-errors").await?,
        Ok("QueryExecutionFailure;ConnectionFailure;denied".to_string())
    );
    fixture.finish().await
}

/// The `Start` entries of the calls whose function name ends with `suffix`.
fn starts_of(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    suffix: &str,
) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(call) if call.function_name.ends_with(suffix) => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

fn ends_of(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    start: OplogIndex,
) -> usize {
    oplog
        .iter()
        .filter(
            |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start),
        )
        .count()
}

/// A statement that violates a constraint retries in the host. The executor restarts during
/// the in-function retries, while the call has no `End`; replay repairs the call at its own
/// `Start`, which ends once with the typed error.
async fn restart_during_in_function_retries(
    deps: &WorkerExecutorTestDependencies,
    fixture: Fixture,
) -> anyhow::Result<()> {
    let Fixture {
        context,
        executor,
        component,
        database,
        address,
        table,
    } = fixture;
    let agent = agent_key!("RdbmsConcurrency", table.clone());
    let key = IdempotencyKey::fresh();
    let input = data_value!(
        database.engine().to_string(),
        "duplicate-key".to_string(),
        address.clone(),
        table.clone()
    );
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let key = key.clone();
        let input = input.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &agent, &key, "run", input)
                .await
        })
    };
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let deadline = tokio::time::Instant::now() + SETTLE;
    loop {
        // The entries of a running call stay in the oplog buffer until a commit.
        executor.commit_oplog(&agent_id.agent_id).await?;
        let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
        if let [start] = starts_of(&oplog, "db-connection::execute")[..] {
            let retrying = oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Error(error)
                    if error.retrying_start_index == Some(start))
            });
            if retrying {
                assert_eq!(ends_of(&oplog, start), 0, "the call is still retrying");
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the statement retries"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    invocation.abort();
    drop(executor);

    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    let outcome = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "run", input)
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok("QueryExecutionFailure".to_string()));

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let starts = starts_of(&oplog, "db-connection::execute");
    assert_eq!(starts.len(), 1, "the call is repaired at its own Start");
    assert_eq!(ends_of(&oplog, starts[0]), 1, "the call ends once");
    database.drop_tables(&table).await?;
    drop(executor);
    drop(context);
    Ok(())
}

async fn postgres_database_fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
) -> anyhow::Result<Fixture> {
    let (database, address) = postgres_database(postgres).await?;
    Fixture::new(last_unique_id, deps, host_api_tests, database, address).await
}

async fn mysql_database_fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
) -> anyhow::Result<Fixture> {
    let (database, address) = mysql_database(mysql).await?;
    Fixture::new(last_unique_id, deps, host_api_tests, database, address).await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_independent_connections(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    independent_connections(
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_connection_statements_complete_while_first_blocked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    concurrent_statements(
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
        "connection-statements",
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_transaction_statements_succeed_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    concurrent_statements(
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
        "transaction-statements",
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_transaction_stream_holds_its_transaction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_stream_across_awaits(
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_overlapping_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    overlapping_invocations(
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_trap_while_dispatched(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    trap_while_dispatched(
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_independent_connections(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    independent_connections(
        mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_connection_statements_complete_while_first_blocked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    concurrent_statements(
        mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?,
        "connection-statements",
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_transaction_statements_succeed_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    concurrent_statements(
        mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?,
        "transaction-statements",
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_transaction_stream_holds_its_transaction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_stream_across_awaits(
        mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_overlapping_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    overlapping_invocations(
        mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?,
    )
    .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_trap_while_dispatched(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    trap_while_dispatched(
        mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?,
    )
    .await
}

/// The Ignite tests share one Ignite node and run one at a time. A `CREATE TABLE` or `DROP TABLE`
/// starts a partition map exchange on the node. The exchange waits for every transaction that
/// has written, and it holds back new statements until it completes. A scenario whose
/// transaction has written and then waits for a statement on another connection, such as
/// `transaction-stream`, thus deadlocks with the tables that a concurrent test creates or drops,
/// until the client's request timeout fails both.
#[test_r::sequential]
mod ignite {
    use super::*;
    use test_r::{inherit_test_dep, test, test_dep, timeout};

    inherit_test_dep!(WorkerExecutorTestDependencies);
    inherit_test_dep!(LastUniqueId);
    inherit_test_dep!(Tracing);
    inherit_test_dep!(
        #[tagged_as("host_api_tests")]
        PrecompiledComponent
    );

    #[test_dep(scope = Shared)]
    async fn ignite() -> DockerIgniteRdb {
        DockerIgniteRdb::new().await
    }

    async fn ignite_database_fixture(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        ignite: &DockerIgniteRdb,
    ) -> anyhow::Result<Fixture> {
        let (database, address) = ignite_database(ignite).await?;
        Fixture::new(last_unique_id, deps, host_api_tests, database, address).await
    }

    #[test]
    #[timeout("300s")]
    async fn rdbms_ignite_independent_connections(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        ignite: &DockerIgniteRdb,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        independent_connections(
            ignite_database_fixture(last_unique_id, deps, host_api_tests, ignite).await?,
        )
        .await
    }

    #[test]
    #[timeout("300s")]
    async fn rdbms_ignite_connection_statements_complete_while_first_blocked(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        ignite: &DockerIgniteRdb,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        concurrent_statements(
            ignite_database_fixture(last_unique_id, deps, host_api_tests, ignite).await?,
            "connection-statements",
        )
        .await
    }

    #[test]
    #[timeout("300s")]
    async fn rdbms_ignite_transaction_statements_succeed_once(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        ignite: &DockerIgniteRdb,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        concurrent_statements(
            ignite_database_fixture(last_unique_id, deps, host_api_tests, ignite).await?,
            "transaction-statements",
        )
        .await
    }

    #[test]
    #[timeout("300s")]
    async fn rdbms_ignite_transaction_stream_lets_statements_run_between_batches(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        ignite: &DockerIgniteRdb,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        transaction_stream_across_awaits(
            ignite_database_fixture(last_unique_id, deps, host_api_tests, ignite).await?,
        )
        .await
    }

    #[test]
    #[timeout("300s")]
    async fn rdbms_ignite_overlapping_invocations(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        ignite: &DockerIgniteRdb,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        overlapping_invocations(
            ignite_database_fixture(last_unique_id, deps, host_api_tests, ignite).await?,
        )
        .await
    }
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_typed_errors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    typed_errors(postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?)
        .await
}

#[test]
#[timeout("300s")]
async fn rdbms_mysql_typed_errors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    typed_errors(mysql_database_fixture(last_unique_id, deps, host_api_tests, mysql).await?).await
}

#[test]
#[timeout("300s")]
async fn rdbms_postgres_restart_during_in_function_retries(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    restart_during_in_function_retries(
        deps,
        postgres_database_fixture(last_unique_id, deps, host_api_tests, postgres).await?,
    )
    .await
}
