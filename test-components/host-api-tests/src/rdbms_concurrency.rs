//! Concurrent RDBMS operations of one invocation, and of overlapping invocations, on the three
//! databases. The test blocks the first statement of a scenario: it holds the row lock of
//! `<table>_lock` on Postgres and MySQL, and gates statements marked `/* gate */` on Ignite.

use futures_concurrency::future::Join;
use golem_rust::bindings::golem::rdbms::ignite2::{
    DbConnection as IgniteConnection, DbResultStream as IgniteStream,
    DbTransaction as IgniteTransaction,
};
use golem_rust::bindings::golem::rdbms::mysql::{
    DbConnection as MysqlConnection, DbResultStream as MysqlStream,
    DbTransaction as MysqlTransaction,
};
use golem_rust::bindings::golem::rdbms::postgres::{
    DbConnection as PostgresConnection, DbResultStream as PostgresStream,
    DbTransaction as PostgresTransaction,
};
use golem_rust::{agent_definition, agent_implementation};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

#[agent_definition(serial = true)]
pub trait RdbmsConcurrency {
    fn new(name: String) -> Self;

    /// Runs `scenario` on `engine` (`postgres`, `mysql` or `ignite`) against `table`.
    async fn run(
        &self,
        engine: String,
        scenario: String,
        address: String,
        table: String,
    ) -> Result<String, String>;
}

/// An agent whose invocations overlap.
#[agent_definition(serial = false)]
pub trait RdbmsShared {
    fn new(name: String) -> Self;

    /// Opens a connection and executes `statement` on it.
    async fn execute(
        &self,
        engine: String,
        address: String,
        statement: String,
    ) -> Result<u64, String>;
}

enum Connection {
    Postgres(PostgresConnection),
    Mysql(MysqlConnection),
    Ignite(IgniteConnection),
}

enum Transaction {
    Postgres(PostgresTransaction),
    Mysql(MysqlTransaction),
    Ignite(IgniteTransaction),
}

enum Stream {
    Postgres(PostgresStream),
    Mysql(MysqlStream),
    Ignite(IgniteStream),
}

impl Connection {
    async fn open(engine: &str, address: &str) -> Result<Self, String> {
        let address = address.to_string();
        Ok(match engine {
            "postgres" => Self::Postgres(
                PostgresConnection::open(address)
                    .await
                    .map_err(|e| format!("{e:?}"))?,
            ),
            "mysql" => Self::Mysql(
                MysqlConnection::open(address)
                    .await
                    .map_err(|e| format!("{e:?}"))?,
            ),
            "ignite" => Self::Ignite(
                IgniteConnection::open(address)
                    .await
                    .map_err(|e| format!("{e:?}"))?,
            ),
            engine => return Err(format!("unknown engine: {engine}")),
        })
    }

    fn execute(
        &self,
        statement: String,
    ) -> Pin<Box<dyn Future<Output = Result<u64, String>> + '_>> {
        match self {
            Self::Postgres(c) => {
                let f = c.execute(statement, vec![]);
                Box::pin(async move { f.await.map_err(|e| format!("{e:?}")) })
            }
            Self::Mysql(c) => {
                let f = c.execute(statement, vec![]);
                Box::pin(async move { f.await.map_err(|e| format!("{e:?}")) })
            }
            Self::Ignite(c) => {
                let f = c.execute(statement, vec![]);
                Box::pin(async move { f.await.map(|n| n as u64).map_err(|e| format!("{e:?}")) })
            }
        }
    }

    /// The number of rows of a query.
    async fn count(&self, statement: String) -> Result<usize, String> {
        Ok(match self {
            Self::Postgres(c) => c
                .query(statement, vec![])
                .await
                .map_err(|e| format!("{e:?}"))?
                .rows
                .len(),
            Self::Mysql(c) => c
                .query(statement, vec![])
                .await
                .map_err(|e| format!("{e:?}"))?
                .rows
                .len(),
            Self::Ignite(c) => c
                .query(statement, vec![])
                .await
                .map_err(|e| format!("{e:?}"))?
                .rows
                .len(),
        })
    }

    async fn begin(&self) -> Result<Transaction, String> {
        Ok(match self {
            Self::Postgres(c) => {
                Transaction::Postgres(c.begin_transaction().await.map_err(|e| format!("{e:?}"))?)
            }
            Self::Mysql(c) => {
                Transaction::Mysql(c.begin_transaction().await.map_err(|e| format!("{e:?}"))?)
            }
            Self::Ignite(c) => {
                Transaction::Ignite(c.begin_transaction().await.map_err(|e| format!("{e:?}"))?)
            }
        })
    }
}

impl Transaction {
    fn execute(
        &self,
        statement: String,
    ) -> Pin<Box<dyn Future<Output = Result<u64, String>> + '_>> {
        match self {
            Self::Postgres(t) => {
                let f = t.execute(statement, vec![]);
                Box::pin(async move { f.await.map_err(|e| format!("{e:?}")) })
            }
            Self::Mysql(t) => {
                let f = t.execute(statement, vec![]);
                Box::pin(async move { f.await.map_err(|e| format!("{e:?}")) })
            }
            Self::Ignite(t) => {
                let f = t.execute(statement, vec![]);
                Box::pin(async move { f.await.map(|n| n as u64).map_err(|e| format!("{e:?}")) })
            }
        }
    }

    async fn query_stream(&self, statement: String) -> Result<Stream, String> {
        Ok(match self {
            Self::Postgres(t) => Stream::Postgres(
                t.query_stream(statement, vec![])
                    .await
                    .map_err(|e| format!("{e:?}"))?,
            ),
            Self::Mysql(t) => Stream::Mysql(
                t.query_stream(statement, vec![])
                    .await
                    .map_err(|e| format!("{e:?}"))?,
            ),
            Self::Ignite(t) => Stream::Ignite(
                t.query_stream(statement, vec![])
                    .await
                    .map_err(|e| format!("{e:?}"))?,
            ),
        })
    }

    async fn commit(self) -> Result<(), String> {
        match self {
            Self::Postgres(t) => t.commit().await.map_err(|e| format!("{e:?}")),
            Self::Mysql(t) => t.commit().await.map_err(|e| format!("{e:?}")),
            Self::Ignite(t) => t.commit().await.map_err(|e| format!("{e:?}")),
        }
    }
}

impl Stream {
    /// The number of rows of the next batch, or `None` at the end of the stream.
    async fn next_batch(&self) -> Result<Option<usize>, String> {
        Ok(match self {
            Self::Postgres(s) => s
                .get_next()
                .await
                .map_err(|e| format!("{e:?}"))?
                .map(|rows| rows.len()),
            Self::Mysql(s) => s
                .get_next()
                .await
                .map_err(|e| format!("{e:?}"))?
                .map(|rows| rows.len()),
            Self::Ignite(s) => s
                .get_next()
                .await
                .map_err(|e| format!("{e:?}"))?
                .map(|rows| rows.len()),
        })
    }
}

/// Polls an import once, so the host issues it, and returns it while it is still pending.
async fn issued<F: Future>(future: F) -> Pin<Box<F>> {
    let mut future = Box::pin(future);
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Pending => Poll::Ready(()),
        Poll::Ready(_) => panic!("the blocked statement completed before the test released it"),
    })
    .await;
    future
}

/// Polls an import once, so the host issues it, and returns it.
async fn started<F: Future + Unpin>(mut future: F) -> impl Future<Output = F::Output> {
    let result = poll_fn(|cx| Poll::Ready(Pin::new(&mut future).poll(cx))).await;
    async move {
        match result {
            Poll::Ready(result) => result,
            Poll::Pending => future.await,
        }
    }
}

/// The name of the `db-error` case of a failed call.
fn error_case<T>(result: Result<T, String>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(error) => error
            .trim_start_matches("Error::")
            .split('(')
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

/// The address of a server that does not listen, for `engine`.
fn unreachable(engine: &str) -> String {
    match engine {
        "mysql" => "mysql://root:mysql@127.0.0.1:9/mysql".to_string(),
        _ => "postgres://postgres:postgres@127.0.0.1:9/postgres".to_string(),
    }
}

/// Polls a pending import once and tells whether it has completed.
async fn is_ready<F: Future + Unpin>(future: &mut F) -> bool {
    poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx).is_ready())).await
}

/// The statement that the test blocks.
fn blocked(table: &str) -> String {
    format!("UPDATE {table}_lock SET v = v + 1 WHERE k = 1 /* gate */")
}

fn insert(table: &str, id: u32) -> String {
    format!("INSERT INTO {table} (id) VALUES ({id})")
}

/// A host call that is not an RDBMS call.
fn other_host_call() {
    let _ = std::time::SystemTime::now();
}

struct RdbmsConcurrencyImpl {
    _name: String,
}

#[agent_implementation]
impl RdbmsConcurrency for RdbmsConcurrencyImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn run(
        &self,
        engine: String,
        scenario: String,
        address: String,
        table: String,
    ) -> Result<String, String> {
        let outcome = match scenario.as_str() {
            // Task A is blocked on connection A. Task B makes another host call and a statement
            // on connection B, and completes while A is still blocked.
            "independent" => {
                let a = Connection::open(&engine, &address).await?;
                let b = Connection::open(&engine, &address).await?;
                let first = issued(a.execute(blocked(&table))).await;
                other_host_call();
                b.execute(insert(&table, 2)).await?;
                other_host_call();
                first.await?;
                "b-before-a".to_string()
            }
            // Independent pool statements complete on the same connection while the first
            // statement is blocked. The last insert witnesses both completed guest awaits.
            "connection-statements" => {
                let connection = Connection::open(&engine, &address).await?;
                let first = issued(connection.execute(blocked(&table))).await;
                let (second, third) = (
                    connection.execute(insert(&table, 2)),
                    connection.execute(insert(&table, 3)),
                )
                    .join()
                    .await;
                connection.execute(insert(&table, 4)).await?;
                format!("{:?};{:?};{:?}", first.await, second, third)
            }
            // Concurrent statements share the adapter's transaction mutex. Their execution
            // order is unspecified; each statement must succeed exactly once.
            "transaction-statements" => {
                let connection = Connection::open(&engine, &address).await?;
                let transaction = connection.begin().await?;
                let first = issued(transaction.execute(blocked(&table))).await;
                let (first, second, third) = (
                    first,
                    transaction.execute(insert(&table, 2)),
                    transaction.execute(insert(&table, 3)),
                )
                    .join()
                    .await;
                let results = format!("{first:?};{second:?};{third:?}");
                transaction.commit().await?;
                results
            }
            // A transaction stream is read across awaits while another connection works between
            // the batches. A statement issued on the transaction after the first batch waits for
            // the end of the stream on Postgres and MySQL, and runs between batches on Ignite.
            "transaction-stream" => {
                let connection = Connection::open(&engine, &address).await?;
                let sibling = Connection::open(&engine, &address).await?;
                let transaction = connection.begin().await?;
                let stream = transaction
                    .query_stream(format!("SELECT id FROM {table}_rows ORDER BY id"))
                    .await?;
                let (rows, batches) = {
                    let mut rows = stream.next_batch().await?.unwrap_or(0);
                    let mut batches = 1;
                    let mut statement = transaction.execute(insert(&table, 1));
                    // The first poll issues the statement.
                    let mut done = is_ready(&mut statement).await;
                    let waits = engine != "ignite";
                    if done && waits {
                        return Err("the statement ran while the stream was open".to_string());
                    }
                    if !waits && !done {
                        (&mut statement).await?;
                        done = true;
                    }
                    while let Some(batch) = stream.next_batch().await? {
                        other_host_call();
                        sibling.execute(insert(&table, 2)).await?;
                        if !done && is_ready(&mut statement).await {
                            return Err(format!(
                                "the statement ran while the stream was open, after {batches} batches"
                            ));
                        }
                        rows += batch;
                        batches += 1;
                    }
                    drop(stream);
                    if !done {
                        statement.await?;
                    }
                    (rows, batches)
                };
                transaction.commit().await?;
                format!(
                    "rows={rows};batches={}",
                    if batches > 1 { "many" } else { "one" }
                )
            }
            // A constraint violation, an unreachable server and a denied database, concurrently.
            "typed-errors" => {
                let connection = Connection::open(&engine, &address).await?;
                let broken = Connection::open(&engine, &unreachable(&engine)).await?;
                let duplicate = started(
                    connection.execute(format!("INSERT INTO {table}_lock (k, v) VALUES (1, 0)")),
                )
                .await;
                let unreachable = started(broken.execute("SELECT 1".to_string())).await;
                // The agent has no permission for `<table>_denied`.
                let denial =
                    started(connection.execute(format!("DELETE FROM {table}_denied"))).await;
                let denial = match denial.await {
                    Err(error) if error.contains("RDBMS permission denied") => "denied".to_string(),
                    other => format!("{other:?}"),
                };
                format!(
                    "{};{};{denial}",
                    error_case(duplicate.await),
                    error_case(unreachable.await)
                )
            }
            // A constraint violation, retried in the host until the retries run out.
            "duplicate-key" => {
                let connection = Connection::open(&engine, &address).await?;
                error_case(
                    connection
                        .execute(format!("INSERT INTO {table}_lock (k, v) VALUES (1, 0)"))
                        .await,
                )
            }
            // The guest traps while a transaction statement runs.
            "trap-while-dispatched" => {
                let connection = Connection::open(&engine, &address).await?;
                let transaction = connection.begin().await?;
                let sibling = Connection::open(&engine, &address).await?;
                transaction.execute(insert(&table, 1)).await?;
                let _blocked = issued(transaction.execute(blocked(&table))).await;
                // Waits until the blocked statement waits for its lock in the database.
                let (waiters, pause) = if engine == "mysql" {
                    (
                        format!(
                            "SELECT 1 FROM information_schema.INNODB_TRX \
                             WHERE trx_state = 'LOCK WAIT' AND trx_query LIKE '%{table}_lock%'"
                        ),
                        // InnoDB refreshes `INNODB_TRX` only when nobody read it for 0.1 s.
                        "SELECT SLEEP(0.2)",
                    )
                } else {
                    (
                        format!(
                            "SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                             AND query LIKE '%{table}_lock%' AND pid <> pg_backend_pid()"
                        ),
                        "SELECT pg_sleep(0.05)",
                    )
                };
                while sibling.count(waiters.clone()).await? == 0 {
                    sibling.execute(pause.to_string()).await?;
                }
                panic!("trap while a transaction statement runs");
            }
            scenario => return Err(format!("unknown scenario: {scenario}")),
        };
        Ok(outcome)
    }
}

struct RdbmsSharedImpl {
    _name: String,
}

#[agent_implementation]
impl RdbmsShared for RdbmsSharedImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn execute(
        &self,
        engine: String,
        address: String,
        statement: String,
    ) -> Result<u64, String> {
        Connection::open(&engine, &address)
            .await?
            .execute(statement)
            .await
    }
}
