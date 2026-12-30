use golem_rust::bindings::golem::rdbms::ignite2::{
    DbConnection as IgniteDbConnection, DbValue as IgniteDbValue,
};
use golem_rust::bindings::golem::rdbms::mysql::{
    DbConnection as MysqlDbConnection, DbValue as MysqlDbValue,
};
use golem_rust::bindings::golem::rdbms::postgres::{
    DbColumnType as PostgresDbColumnType, DbConnection as PostgresDbConnection,
    DbRow as PostgresDbRow, DbValue as PostgresDbValue, Error as PostgresDbError,
    LazyDbValue as PostgresLazyDbValue,
};
use golem_rust::{FromSchema, IntoSchema, agent_definition, agent_implementation};
use serde::{Deserialize, Serialize};

#[derive(
    Clone,
    Debug,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
    Serialize,
    Deserialize,
)]
pub struct Statement {
    pub statement: String,
    pub params: Vec<String>,
    pub action: StatementAction,
    pub sleep: Option<u64>,
}

#[derive(
    Clone,
    Debug,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
    Serialize,
    Deserialize,
)]
pub enum StatementAction {
    Execute,
    Query,
    QueryStream,
}

#[derive(
    Clone,
    Debug,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
    Serialize,
    Deserialize,
)]
pub enum TransactionEnd {
    Commit,
    Rollback,
    None,
}

#[agent_definition(serial = true)]
pub trait RelationalDatabases {
    fn new(name: String) -> Self;
    fn check(&self) -> String;
    async fn postgres_executions(&self, statements: Vec<Statement>) -> Result<String, String>;
    async fn postgres_transaction(
        &self,
        statements: Vec<Statement>,
        end: TransactionEnd,
    ) -> Result<String, String>;
    async fn mysql_executions(&self, statements: Vec<Statement>) -> Result<String, String>;
    async fn mysql_transaction(
        &self,
        statements: Vec<Statement>,
        end: TransactionEnd,
    ) -> Result<String, String>;
    async fn postgres_operation_result(
        &self,
        operation: String,
        address: String,
        statement: String,
    ) -> Result<String, String>;
    async fn mysql_operation_result(
        &self,
        operation: String,
        address: String,
        statement: String,
    ) -> Result<String, String>;
    async fn ignite_operation_result(
        &self,
        operation: String,
        address: String,
        statement: String,
    ) -> Result<String, String>;
    async fn postgres_cancellation(
        &self,
        scenario: String,
        address: String,
        table: String,
    ) -> Result<String, String>;
    /// Creates a promise for the database concurrency scenarios.
    async fn create_gate(&self) -> golem_rust::PromiseId;
    /// A transaction statement waits behind a statement that blocks on the advisory lock
    /// `hashtext(table)`. Once `gate` completes, the guest awaits the first statement, inserts
    /// 1 and commits before awaiting the second statement's incomplete completion.
    async fn postgres_transaction_commit_before_child_completion(
        &self,
        address: String,
        table: String,
        gate: golem_rust::PromiseId,
    ) -> Result<String, String>;
    /// Three connection statements: one blocked on the advisory lock `hashtext(table)`, and
    /// independent inserts of 2 and 3. Once `gate` completes, the guest drops the insert
    /// of 2, writes a line to stdout and awaits the other two, with no other durable call.
    async fn postgres_cancelled_connection_statement(
        &self,
        address: String,
        table: String,
        gate: golem_rust::PromiseId,
    ) -> Result<String, String>;
    /// A transaction inserts 1 and opens a result stream, which holds its native connection.
    /// An insert of 2 waits behind the stream. The first gate releases the stream; the second
    /// lets the guest drop the pending insert completion, insert 3 under an advisory lock,
    /// and commit.
    async fn postgres_cancelled_statement_behind_stream(
        &self,
        address: String,
        table: String,
        release_stream: golem_rust::PromiseId,
        drop_statement: golem_rust::PromiseId,
    ) -> Result<String, String>;
}

/// Polls an import once, so the host issues it, and returns it while it is still pending.
async fn issued<F: std::future::Future>(future: F) -> std::pin::Pin<Box<F>> {
    use std::future::poll_fn;
    use std::task::Poll;
    let mut future = Box::pin(future);
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Pending => Poll::Ready(()),
        Poll::Ready(_) => panic!("the import completed before the guest dropped it"),
    })
    .await;
    future
}

/// Polls an import once, so the host issues it, and returns it.
async fn started<F: std::future::Future + Unpin>(
    mut future: F,
) -> impl std::future::Future<Output = F::Output> {
    use std::future::poll_fn;
    use std::task::Poll;
    let result = poll_fn(|cx| Poll::Ready(std::pin::Pin::new(&mut future).poll(cx))).await;
    async move {
        match result {
            Poll::Ready(result) => result,
            Poll::Pending => future.await,
        }
    }
}

/// Issues a statement and returns it, still pending, once the database runs it. The observer
/// polls `pg_stat_activity` on its own connection for a statement that names `marker`.
async fn running<F: std::future::Future>(
    statement: F,
    observer: &PostgresDbConnection,
    marker: &str,
) -> Result<std::pin::Pin<Box<F>>, String> {
    use std::task::Poll;
    let mut statement = Box::pin(statement);
    let query = format!(
        "SELECT pid FROM pg_stat_activity WHERE query LIKE '%{marker}%' AND pid <> pg_backend_pid()"
    );
    let mut watch = Box::pin(async {
        loop {
            let result = observer
                .query(query.clone(), vec![])
                .await
                .map_err(|error| format!("{error:?}"))?;
            if !result.rows.is_empty() {
                return Ok::<_, String>(());
            }
        }
    });
    std::future::poll_fn(|cx| {
        if statement.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(
                "the statement completed before it was seen running".to_string()
            ));
        }
        watch.as_mut().poll(cx)
    })
    .await?;
    drop(watch);
    Ok(statement)
}

pub struct RelationalDatabasesImpl {
    _name: String,
}

#[agent_definition(snapshotting = "enabled", serial = true)]
pub trait TransactionDropTiming {
    fn new(
        address: String,
        table: String,
        live_early: bool,
        restored_early: bool,
        incomplete: bool,
        mode: u32,
    ) -> Self;
    async fn prepare(&self) -> golem_rust::PromiseId;
    async fn run(&self, promise: golem_rust::PromiseId);
    async fn inspect(&self) -> (bool, u64);
    async fn close_retained(&self) -> bool;
}

#[derive(Serialize, Deserialize)]
pub struct TransactionDropTimingImpl {
    address: String,
    table: String,
    live_early: bool,
    restored_early: bool,
    incomplete: bool,
    mode: u32,
    restored: bool,
    #[serde(skip)]
    snapshot_transaction:
        std::cell::RefCell<Option<golem_rust::bindings::golem::rdbms::postgres::DbTransaction>>,
    #[serde(skip)]
    retained: std::cell::RefCell<Vec<golem_rust::bindings::golem::rdbms::postgres::DbTransaction>>,
}

#[agent_implementation]
impl TransactionDropTiming for TransactionDropTimingImpl {
    fn new(
        address: String,
        table: String,
        live_early: bool,
        restored_early: bool,
        incomplete: bool,
        mode: u32,
    ) -> Self {
        Self {
            address,
            table,
            live_early,
            restored_early,
            incomplete,
            mode,
            restored: false,
            snapshot_transaction: Default::default(),
            retained: Default::default(),
        }
    }

    async fn prepare(&self) -> golem_rust::PromiseId {
        let connection = PostgresDbConnection::open(self.address.clone())
            .await
            .unwrap();
        connection
            .execute(format!("CREATE TABLE {} (id INTEGER)", self.table), vec![])
            .await
            .unwrap();
        golem_rust::create_promise().await
    }

    async fn run(&self, promise: golem_rust::PromiseId) {
        drop(self.snapshot_transaction.borrow_mut().take());
        let connection = PostgresDbConnection::open(self.address.clone())
            .await
            .unwrap();
        let transaction = connection.begin_transaction().await.unwrap();
        transaction
            .execute(format!("INSERT INTO {} VALUES (1)", self.table), vec![])
            .await
            .unwrap();
        let early = if self.restored {
            self.restored_early
        } else {
            self.live_early
        };
        let mut transaction = Some(transaction);
        if early {
            drop(transaction.take());
        }
        // A positional call between the two release points forces the destructor to return
        // before its recorded terminal is available when the restored heap drops early.
        connection
            .query("SELECT 1".to_string(), vec![])
            .await
            .unwrap();
        if self.mode == 1 && self.restored {
            self.retained.borrow_mut().push(transaction.take().unwrap());
        }
        if self.mode == 2 && !self.restored {
            transaction.as_ref().unwrap().rollback().await.unwrap();
        }
        if !self.incomplete {
            drop(transaction.take());
        }
        golem_rust::await_promise(&promise).await;
        drop(transaction);
    }

    async fn inspect(&self) -> (bool, u64) {
        let connection = PostgresDbConnection::open(self.address.clone())
            .await
            .unwrap();
        let rows = connection
            .query(format!("SELECT id FROM {}", self.table), vec![])
            .await
            .unwrap();
        (self.restored, rows.rows.len() as u64)
    }

    async fn close_retained(&self) -> bool {
        let transaction = self.retained.borrow_mut().pop().unwrap();
        matches!(
            transaction.rollback().await,
            Err(golem_rust::bindings::golem::rdbms::postgres::Error::ResourceLost(_))
        )
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|error| error.to_string())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let mut state: Self = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        state.restored = true;
        if state.mode == 3 {
            let connection = PostgresDbConnection::open(state.address.clone())
                .await
                .map_err(|error| error.to_string())?;
            let transaction = connection
                .begin_transaction()
                .await
                .map_err(|error| error.to_string())?;
            *state.snapshot_transaction.borrow_mut() = Some(transaction);
        }
        Ok(state)
    }
}

fn get_mysql_db_url() -> Result<String, String> {
    std::env::var("DB_MYSQL_URL").map_err(|_| "DB_MYSQL_URL is not set".to_string())
}

fn get_postgres_db_url() -> Result<String, String> {
    std::env::var("DB_POSTGRES_URL").map_err(|_| "DB_POSTGRES_URL is not set".to_string())
}

fn get_postgres_db_column_type(value: PostgresDbColumnType) -> PostgresDbColumnType {
    if let PostgresDbColumnType::Array(v) = value {
        v.get()
    } else {
        value
    }
}

fn get_postgres_db_value(value: PostgresDbValue) -> PostgresDbValue {
    if let PostgresDbValue::Array(es) = value {
        let mut elements: Vec<String> = Vec::with_capacity(es.len());
        for e in es {
            let v = e.get();
            if let PostgresDbValue::Text(v) = v {
                elements.push(v);
            } else {
                elements.push(format!("{:?}", v));
            }
        }
        PostgresDbValue::Text(format!("[{}]", elements.join(", ")))
    } else {
        value
    }
}

fn get_postgres_db_row(row: PostgresDbRow) -> PostgresDbRow {
    let mut values: Vec<PostgresDbValue> = Vec::with_capacity(row.values.len());
    for v in row.values {
        let value = get_postgres_db_value(v);
        values.push(value);
    }
    PostgresDbRow { values }
}

fn get_postgres_db_param(value: String) -> PostgresDbValue {
    if value.starts_with('[') && value.ends_with(']') {
        let mut elements: Vec<PostgresLazyDbValue> = vec![];
        let vs = value
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(',');
        for v in vs {
            let element = PostgresLazyDbValue::new(PostgresDbValue::Text(v.trim().to_string()));
            elements.push(element)
        }
        PostgresDbValue::Array(elements)
    } else {
        PostgresDbValue::Text(value)
    }
}

fn do_sleep(sleep_ms: u64) {
    let c = 10;
    let s = std::time::Duration::from_millis(sleep_ms / c);
    for i in 0..c {
        println!("sleeping {i}/{c} for {s:?}");
        std::thread::sleep(s);
    }
}

#[agent_implementation]
impl RelationalDatabases for RelationalDatabasesImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    fn check(&self) -> String {
        let mysql_address = get_mysql_db_url().unwrap_or("N/A".to_string());
        let postgres_address = get_postgres_db_url().unwrap_or("N/A".to_string());
        println!(
            "check - postgres address: {}, mysql address: {}",
            postgres_address, mysql_address
        );
        "Ok".to_string()
    }

    async fn postgres_operation_result(
        &self,
        operation: String,
        address: String,
        statement: String,
    ) -> Result<String, String> {
        let connection = PostgresDbConnection::open(address.clone())
            .await
            .map_err(|error| format!("{error:?}"))?;
        match operation.as_str() {
            "open" => Ok("open"),
            "connection-query" => connection
                .query(statement.clone(), vec![])
                .await
                .map(|_| "query"),
            "connection-query-stream" => connection
                .query_stream(statement.clone(), vec![])
                .await
                .map(|_| "query-stream"),
            "connection-execute" => connection
                .execute(statement.clone(), vec![])
                .await
                .map(|_| "execute"),
            "connection-begin-transaction" => connection
                .begin_transaction()
                .await
                .map(|_| "begin-transaction"),
            operation => {
                let transaction = connection
                    .begin_transaction()
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                match operation {
                    "transaction-query" => transaction
                        .query(statement.clone(), vec![])
                        .await
                        .map(|_| "query"),
                    "transaction-query-stream" => transaction
                        .query_stream(statement.clone(), vec![])
                        .await
                        .map(|_| "query-stream"),
                    "transaction-execute" => transaction
                        .execute(statement.clone(), vec![])
                        .await
                        .map(|_| "execute"),
                    "transaction-commit" => transaction.commit().await.map(|_| "commit"),
                    "transaction-rollback" => transaction.rollback().await.map(|_| "rollback"),
                    _ => return Err(format!("unknown PostgreSQL operation: {operation}")),
                }
            }
        }
        .map(str::to_string)
        .map_err(|error| format!("{error:?}"))
    }

    async fn mysql_operation_result(
        &self,
        operation: String,
        address: String,
        statement: String,
    ) -> Result<String, String> {
        let connection = MysqlDbConnection::open(address.clone())
            .await
            .map_err(|error| format!("{error:?}"))?;
        match operation.as_str() {
            "open" => Ok("open".to_string()),
            "connection-query" => connection
                .query(statement.clone(), vec![])
                .await
                .map(|_| "query".to_string()),
            "connection-query-stream" => connection
                .query_stream(statement.clone(), vec![])
                .await
                .map(|_| "query-stream".to_string()),
            "connection-execute" => connection
                .execute(statement.clone(), vec![])
                .await
                .map(|_| "execute".to_string()),
            "connection-begin-transaction" => connection
                .begin_transaction()
                .await
                .map(|_| "begin-transaction".to_string()),
            operation => {
                let transaction = connection
                    .begin_transaction()
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                match operation {
                    "transaction-query" => transaction
                        .query(statement.clone(), vec![])
                        .await
                        .map(|_| "query"),
                    "transaction-query-stream" => transaction
                        .query_stream(statement.clone(), vec![])
                        .await
                        .map(|_| "query-stream"),
                    "transaction-execute" => transaction
                        .execute(statement.clone(), vec![])
                        .await
                        .map(|_| "execute"),
                    "transaction-commit" => transaction.commit().await.map(|_| "commit"),
                    "transaction-rollback" => transaction.rollback().await.map(|_| "rollback"),
                    _ => return Err(format!("unknown MySQL operation: {operation}")),
                }
                .map(str::to_string)
            }
        }
        .map_err(|error| format!("{error:?}"))
    }

    async fn ignite_operation_result(
        &self,
        operation: String,
        address: String,
        statement: String,
    ) -> Result<String, String> {
        let connection = IgniteDbConnection::open(address.clone())
            .await
            .map_err(|error| format!("{error:?}"))?;
        let params: &[IgniteDbValue] = &[];
        match operation.as_str() {
            "open" => Ok("open"),
            "connection-query" => connection
                .query(statement.clone(), params.to_vec())
                .await
                .map(|_| "query"),
            "connection-query-stream" => connection
                .query_stream(statement.clone(), params.to_vec())
                .await
                .map(|_| "query-stream"),
            "connection-execute" => connection
                .execute(statement.clone(), params.to_vec())
                .await
                .map(|_| "execute"),
            "connection-begin-transaction" => connection
                .begin_transaction()
                .await
                .map(|_| "begin-transaction"),
            operation => {
                let transaction = connection
                    .begin_transaction()
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                match operation {
                    "transaction-query" => transaction
                        .query(statement.clone(), params.to_vec())
                        .await
                        .map(|_| "query"),
                    "transaction-query-stream" => transaction
                        .query_stream(statement.clone(), params.to_vec())
                        .await
                        .map(|_| "query-stream"),
                    "transaction-execute" => transaction
                        .execute(statement.clone(), params.to_vec())
                        .await
                        .map(|_| "execute"),
                    "transaction-commit" => transaction.commit().await.map(|_| "commit"),
                    "transaction-rollback" => transaction.rollback().await.map(|_| "rollback"),
                    _ => return Err(format!("unknown Ignite operation: {operation}")),
                }
            }
        }
        .map(str::to_string)
        .map_err(|error| format!("{error:?}"))
    }

    async fn postgres_cancellation(
        &self,
        scenario: String,
        address: String,
        table: String,
    ) -> Result<String, String> {
        let error = |error: PostgresDbError| format!("{error:?}");
        let insert = |id: u32| format!("INSERT INTO {table} (id) VALUES ({id})");
        // The table name marks the statement in `pg_stat_activity`. A `-running` scenario keeps
        // its dropped statement running long enough for the test to restart the executor.
        let seconds = if scenario.ends_with("-running") { 5 } else { 1 };
        let slow_insert =
            |id: u32| format!("INSERT INTO {table} (id) SELECT {id} FROM pg_sleep({seconds})");
        let connection = PostgresDbConnection::open(address.clone())
            .await
            .map_err(error)?;
        let observer = PostgresDbConnection::open(address).await.map_err(error)?;
        let outcome = match scenario.as_str() {
            "commit-then-rollback" | "rollback-then-commit" => {
                let transaction = connection.begin_transaction().await.map_err(error)?;
                transaction
                    .execute(insert(1), vec![])
                    .await
                    .map_err(error)?;
                if scenario == "commit-then-rollback" {
                    let selected = started(Box::pin(transaction.commit())).await;
                    if !matches!(transaction.rollback().await, Err(PostgresDbError::Other(_))) {
                        return Err("the second terminal was not refused".to_string());
                    }
                    selected.await.map_err(error)?;
                } else {
                    let selected = started(Box::pin(transaction.rollback())).await;
                    if !matches!(transaction.commit().await, Err(PostgresDbError::Other(_))) {
                        return Err("the second terminal was not refused".to_string());
                    }
                    selected.await.map_err(error)?;
                }
                String::new()
            }
            // The Store retains a selected commit when the guest drops its future.
            "commit-dropped" => {
                let transaction = connection.begin_transaction().await.map_err(error)?;
                transaction
                    .execute(insert(1), vec![])
                    .await
                    .map_err(error)?;
                drop(issued(transaction.commit()).await);
                drop(transaction);
                String::new()
            }
            "execute-dropped" | "execute-dropped-running" => {
                let transaction = connection.begin_transaction().await.map_err(error)?;
                drop(
                    running(
                        transaction.execute(slow_insert(1), vec![]),
                        &observer,
                        &table,
                    )
                    .await?,
                );
                drop(transaction);
                String::new()
            }
            "connection-dropped" | "connection-dropped-running" => {
                drop(
                    running(
                        connection.execute(slow_insert(1), vec![]),
                        &observer,
                        &table,
                    )
                    .await?,
                );
                drop(connection);
                String::new()
            }
            // Dispatched pool statements do not wait for a sibling call on this resource.
            "waiting-dropped" => {
                let first =
                    issued(connection.execute("SELECT pg_sleep(1)".to_string(), vec![])).await;
                drop(
                    running(
                        connection.execute(slow_insert(1), vec![]),
                        &observer,
                        &table,
                    )
                    .await?,
                );
                first.await.map_err(error)?;
                String::new()
            }
            "waiting-dropped-then-begin" => {
                let first =
                    issued(connection.execute("SELECT pg_sleep(1)".to_string(), vec![])).await;
                drop(
                    running(
                        connection.execute(slow_insert(2), vec![]),
                        &observer,
                        &table,
                    )
                    .await?,
                );
                let transaction = connection.begin_transaction().await.map_err(error)?;
                first.await.map_err(error)?;
                transaction
                    .execute(insert(1), vec![])
                    .await
                    .map_err(error)?;
                transaction.commit().await.map_err(error)?;
                String::new()
            }
            "begin-dropped" => {
                drop(issued(connection.begin_transaction()).await);
                connection
                    .execute("SELECT 1".to_string(), vec![])
                    .await
                    .map_err(error)?;
                String::new()
            }
            // Drops the begin after its admission, unless it completes first.
            "begin-dropped-late" => {
                let mut begin = Box::pin(connection.begin_transaction());
                let mut probes = Box::pin(async {
                    for _ in 0..3 {
                        observer.execute("SELECT 1".to_string(), vec![]).await?;
                    }
                    Ok::<_, PostgresDbError>(())
                });
                let completed = std::future::poll_fn(|cx| {
                    use std::task::Poll;
                    if let Poll::Ready(result) = begin.as_mut().poll(cx) {
                        return Poll::Ready(Some(result));
                    }
                    match probes.as_mut().poll(cx) {
                        Poll::Ready(_) => Poll::Ready(None),
                        Poll::Pending => Poll::Pending,
                    }
                })
                .await;
                drop(begin);
                match completed {
                    Some(result) => {
                        drop(result.map_err(error)?);
                        "completed".to_string()
                    }
                    None => "dropped".to_string(),
                }
            }
            // The pool statement can complete independently of transaction scope creation.
            "begin-with-queued" => {
                let begin = issued(connection.begin_transaction()).await;
                let queued = issued(connection.execute(insert(1), vec![])).await;
                let transaction = begin.await.map_err(error)?;
                transaction
                    .execute(insert(2), vec![])
                    .await
                    .map_err(error)?;
                transaction.commit().await.map_err(error)?;
                queued.await.map_err(error)?;
                String::new()
            }
            // Both statements are issued before either is awaited; the first one is a query.
            "issue-order" => {
                let first =
                    issued(connection.query(format!("{} RETURNING id", slow_insert(1)), vec![]))
                        .await;
                let second = issued(connection.execute(insert(2), vec![])).await;
                let first = first.await.map(|_| ()).map_err(error);
                let second = second.await.map(|_| ()).map_err(error);
                format!("{first:?};{second:?}")
            }
            // Dropping a dispatched insert does not affect its independent successor.
            "cancelled-then-incomplete" => {
                let cancelled = issued(connection.execute(insert(1), vec![])).await;
                while observer
                    .execute(format!("SELECT id FROM {table} WHERE id = 1"), vec![])
                    .await
                    .map_err(error)?
                    == 0
                {}
                drop(cancelled);
                let successor =
                    issued(connection.query(format!("{} RETURNING id", insert(2)), vec![])).await;
                let successor = successor.await.map(|_| ()).map_err(error);
                format!("{successor:?}")
            }
            "stream-read-after-transaction-drop" | "stream-read-after-transaction-replaced" => {
                let transaction = connection.begin_transaction().await.map_err(error)?;
                let lock = format!("SELECT pg_advisory_xact_lock(hashtext('{table}'))");
                transaction
                    .execute(lock.clone(), vec![])
                    .await
                    .map_err(error)?;
                let stream = transaction
                    .query_stream("SELECT generate_series(1, 10)".to_string(), vec![])
                    .await
                    .map_err(error)?;
                drop(transaction);
                // This lock is released by the background rollback, after the transaction's
                // table entry has been deleted. No timing assumption decides the read's order.
                observer.execute(lock, vec![]).await.map_err(error)?;
                let next = match stream.get_next().await {
                    Err(PostgresDbError::ResourceLost(_)) => "resource-lost",
                    outcome => return Err(format!("unexpected get-next outcome: {outcome:?}")),
                };
                // The read waited behind the old drop, including removal of its retained
                // entry. Its rep is now free for the replacement transaction.
                let replacement = if scenario == "stream-read-after-transaction-replaced" {
                    Some(connection.begin_transaction().await.map_err(error)?)
                } else {
                    None
                };
                let columns = match stream.get_columns().await {
                    Err(PostgresDbError::ResourceLost(_)) => "resource-lost",
                    outcome => return Err(format!("unexpected get-columns outcome: {outcome:?}")),
                };
                drop(stream);
                if let Some(replacement) = replacement {
                    replacement
                        .execute(insert(1), vec![])
                        .await
                        .map_err(error)?;
                    replacement.commit().await.map_err(error)?;
                }
                format!("{next};{columns}")
            }
            // The native cursor can outlive the transaction resource until it is dropped.
            "stream-outlives-transaction" => {
                let transaction = connection.begin_transaction().await.map_err(error)?;
                transaction
                    .execute(insert(1), vec![])
                    .await
                    .map_err(error)?;
                let stream = transaction
                    .query_stream("SELECT generate_series(1, 1000)".to_string(), vec![])
                    .await
                    .map_err(error)?;
                stream.get_next().await.map_err(error)?;
                drop(transaction);
                drop(stream);
                String::new()
            }
            scenario => return Err(format!("unknown scenario: {scenario}")),
        };
        Ok(format!("{scenario}:{outcome}"))
    }

    async fn create_gate(&self) -> golem_rust::PromiseId {
        golem_rust::create_promise().await
    }

    async fn postgres_transaction_commit_before_child_completion(
        &self,
        address: String,
        table: String,
        gate: golem_rust::PromiseId,
    ) -> Result<String, String> {
        let error = |error: PostgresDbError| format!("{error:?}");
        let insert = |id: u32| format!("INSERT INTO {table} (id) VALUES ({id})");
        let connection = PostgresDbConnection::open(address.clone())
            .await
            .map_err(error)?;
        let observer = PostgresDbConnection::open(address).await.map_err(error)?;
        let transaction = connection.begin_transaction().await.map_err(error)?;
        let first = running(
            transaction.execute(
                format!("SELECT pg_advisory_xact_lock(hashtext('{table}'))"),
                vec![],
            ),
            &observer,
            &table,
        )
        .await?;
        let waiting = issued(transaction.execute(insert(2), vec![])).await;
        golem_rust::await_promise(&gate).await;
        first.await.map_err(error)?;
        transaction
            .execute(insert(1), vec![])
            .await
            .map_err(error)?;
        transaction.commit().await.map_err(error)?;
        match waiting.await {
            Err(PostgresDbError::ResourceLost(_)) => Ok("resource-lost".to_string()),
            outcome => Err(format!(
                "unexpected incomplete statement outcome: {outcome:?}"
            )),
        }
    }

    async fn postgres_cancelled_connection_statement(
        &self,
        address: String,
        table: String,
        gate: golem_rust::PromiseId,
    ) -> Result<String, String> {
        let error = |error: PostgresDbError| format!("{error:?}");
        let insert = |id: u32| format!("INSERT INTO {table} (id) VALUES ({id})");
        let connection = PostgresDbConnection::open(address).await.map_err(error)?;
        let first = issued(connection.execute(
            format!("SELECT pg_advisory_xact_lock(hashtext('{table}'))"),
            vec![],
        ))
        .await;
        let dropped = issued(connection.execute(insert(2), vec![])).await;
        let next = issued(connection.execute(insert(3), vec![])).await;
        golem_rust::await_promise(&gate).await;
        drop(dropped);
        println!("dropped the waiting statement");
        first.await.map_err(error)?;
        next.await.map_err(error)?;
        Ok(String::new())
    }

    async fn postgres_cancelled_statement_behind_stream(
        &self,
        address: String,
        table: String,
        release_stream: golem_rust::PromiseId,
        drop_statement: golem_rust::PromiseId,
    ) -> Result<String, String> {
        let error = |error: PostgresDbError| format!("{error:?}");
        let insert = |id: u32| format!("INSERT INTO {table} (id) VALUES ({id})");
        let connection = PostgresDbConnection::open(address).await.map_err(error)?;
        let transaction = connection.begin_transaction().await.map_err(error)?;
        transaction
            .execute(insert(1), vec![])
            .await
            .map_err(error)?;
        let stream = transaction
            .query_stream("SELECT generate_series(1, 1000)".to_string(), vec![])
            .await
            .map_err(error)?;
        stream.get_next().await.map_err(error)?;
        let dropped = issued(transaction.execute(insert(2), vec![])).await;
        golem_rust::await_promise(&release_stream).await;
        drop(stream);
        golem_rust::await_promise(&drop_statement).await;
        drop(dropped);
        let next = issued(transaction.execute(
            format!(
                "INSERT INTO {table} (id) SELECT 3 \
                 FROM (SELECT pg_advisory_xact_lock(hashtext('{table}'))) AS lock"
            ),
            vec![],
        ))
        .await;
        next.await.map_err(error)?;
        transaction.commit().await.map_err(error)?;
        Ok(String::new())
    }

    async fn postgres_executions(&self, statements: Vec<Statement>) -> Result<String, String> {
        let address = get_postgres_db_url()?;
        let connection = PostgresDbConnection::open(address.clone())
            .await
            .map_err(|e| e.to_string())?;

        println!(
            "postgres - address: {}, statements: {}",
            address,
            statements.len()
        );

        let mut results: Vec<String> = Vec::with_capacity(statements.len());

        for statement in statements.into_iter() {
            let params = statement
                .params
                .into_iter()
                .map(get_postgres_db_param)
                .collect::<Vec<PostgresDbValue>>();
            match statement.action {
                StatementAction::Execute => {
                    let count = connection
                        .execute(statement.statement.clone(), params)
                        .await
                        .map_err(|e| e.to_string())?;
                    results.push(format!("execute:{count}"));
                }
                StatementAction::Query => {
                    let result = connection
                        .query(statement.statement.clone(), params)
                        .await
                        .map_err(|e| e.to_string())?;
                    let columns: Vec<_> = result
                        .columns
                        .into_iter()
                        .map(|c| {
                            let db_type = get_postgres_db_column_type(c.db_type);
                            format!("{}:{:?}", c.name, db_type)
                        })
                        .collect();
                    let rows: Vec<_> = result
                        .rows
                        .into_iter()
                        .map(|r| {
                            let row = get_postgres_db_row(r);
                            format!("{:?}", row.values)
                        })
                        .collect();
                    results.push(format!(
                        "query:columns=[{}],rows=[{}]",
                        columns.join(","),
                        rows.join(",")
                    ));
                }
                StatementAction::QueryStream => {
                    let result_set = connection
                        .query_stream(statement.statement.clone(), params)
                        .await
                        .map_err(|e| e.to_string())?;
                    let columns: Vec<_> = result_set
                        .get_columns()
                        .await
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .map(|c| {
                            let db_type = get_postgres_db_column_type(c.db_type);
                            format!("{}:{:?}", c.name, db_type)
                        })
                        .collect();
                    let mut rows: Vec<String> = vec![];
                    while let Some(vs) = result_set.get_next().await.map_err(|e| e.to_string())? {
                        for r in vs {
                            let row = get_postgres_db_row(r);
                            rows.push(format!("{:?}", row.values));
                        }
                    }
                    results.push(format!(
                        "query_stream:columns=[{}],rows=[{}]",
                        columns.join(","),
                        rows.join(",")
                    ));
                }
            }

            if let Some(s) = statement.sleep {
                do_sleep(s);
            }
        }
        Ok(results.join(";"))
    }

    async fn postgres_transaction(
        &self,
        statements: Vec<Statement>,
        end: TransactionEnd,
    ) -> Result<String, String> {
        let address = get_postgres_db_url()?;
        let connection = PostgresDbConnection::open(address.clone())
            .await
            .map_err(|e| e.to_string())?;

        println!(
            "postgres transaction - address: {}, statements: {}, end: {:?}",
            address,
            statements.len(),
            end
        );

        let transaction = connection
            .begin_transaction()
            .await
            .map_err(|e| e.to_string())?;
        // An agent whose name ends with `-sibling` runs a statement on a second connection
        // concurrently with each statement of the transaction.
        let sibling = if self._name.ends_with("-sibling") {
            Some(
                PostgresDbConnection::open(address.clone())
                    .await
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        let mut results: Vec<String> = Vec::with_capacity(statements.len());

        for statement in statements.into_iter() {
            let concurrent = match &sibling {
                Some(sibling) => {
                    Some(started(Box::pin(sibling.execute("SELECT 1".to_string(), vec![]))).await)
                }
                None => None,
            };
            let params = statement
                .params
                .into_iter()
                .map(get_postgres_db_param)
                .collect::<Vec<PostgresDbValue>>();
            match statement.action {
                StatementAction::Execute => {
                    let count = transaction
                        .execute(statement.statement.clone(), params)
                        .await
                        .map_err(|e| e.to_string())?;
                    results.push(format!("execute:{count}"));
                }
                StatementAction::Query => {
                    let result = transaction
                        .query(statement.statement.clone(), params)
                        .await
                        .map_err(|e| e.to_string())?;
                    let columns: Vec<_> = result
                        .columns
                        .into_iter()
                        .map(|c| {
                            let db_type = get_postgres_db_column_type(c.db_type);
                            format!("{}:{:?}", c.name, db_type)
                        })
                        .collect();
                    let rows: Vec<_> = result
                        .rows
                        .into_iter()
                        .map(|r| {
                            let row = get_postgres_db_row(r);
                            format!("{:?}", row.values)
                        })
                        .collect();
                    results.push(format!(
                        "query:columns=[{}],rows=[{}]",
                        columns.join(","),
                        rows.join(",")
                    ));
                }
                StatementAction::QueryStream => {
                    let result_set = transaction
                        .query_stream(statement.statement.clone(), params)
                        .await
                        .map_err(|e| e.to_string())?;
                    let columns: Vec<_> = result_set
                        .get_columns()
                        .await
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .map(|c| {
                            let db_type = get_postgres_db_column_type(c.db_type);
                            format!("{}:{:?}", c.name, db_type)
                        })
                        .collect();
                    let mut rows: Vec<String> = vec![];
                    while let Some(vs) = result_set.get_next().await.map_err(|e| e.to_string())? {
                        for r in vs {
                            let row = get_postgres_db_row(r);
                            rows.push(format!("{:?}", row.values));
                        }
                    }
                    results.push(format!(
                        "query_stream:columns=[{}],rows=[{}]",
                        columns.join(","),
                        rows.join(",")
                    ));
                }
            }

            if let Some(concurrent) = concurrent {
                concurrent.await.map_err(|e| e.to_string())?;
            }
            if let Some(s) = statement.sleep {
                do_sleep(s);
            }
        }

        match end {
            TransactionEnd::Commit => transaction.commit().await.map_err(|e| e.to_string())?,
            TransactionEnd::Rollback => transaction.rollback().await.map_err(|e| e.to_string())?,
            TransactionEnd::None => (),
        }

        Ok(results.join(";"))
    }

    async fn mysql_executions(&self, statements: Vec<Statement>) -> Result<String, String> {
        let address = get_mysql_db_url().unwrap_or("N/A".to_string());
        let connection = MysqlDbConnection::open(address.clone())
            .await
            .map_err(|e| e.to_string())?;

        println!(
            "mysql - address: {}, statements: {}",
            address,
            statements.len()
        );

        let mut results: Vec<String> = Vec::with_capacity(statements.len());

        for statement in statements.into_iter() {
            let params = statement
                .params
                .into_iter()
                .map(MysqlDbValue::Text)
                .collect::<Vec<MysqlDbValue>>();
            match statement.action {
                StatementAction::Execute => {
                    let count = connection
                        .execute(statement.statement.clone(), params.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    results.push(format!("execute:{count}"));
                }
                StatementAction::Query => {
                    let result = connection
                        .query(statement.statement.clone(), params.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    results.push(format!(
                        "query:columns={},rows={}",
                        result.columns.len(),
                        result.rows.len()
                    ));
                }
                StatementAction::QueryStream => {
                    let result_set = connection
                        .query_stream(statement.statement.clone(), params.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    let columns = result_set.get_columns().await.map_err(|e| e.to_string())?;
                    let mut row_count = 0;
                    while let Some(rs) = result_set.get_next().await.map_err(|e| e.to_string())? {
                        row_count += rs.len();
                    }
                    results.push(format!(
                        "query_stream:columns={},rows={}",
                        columns.len(),
                        row_count
                    ));
                }
            }

            if let Some(s) = statement.sleep {
                do_sleep(s);
            }
        }

        Ok(results.join(";"))
    }

    async fn mysql_transaction(
        &self,
        statements: Vec<Statement>,
        end: TransactionEnd,
    ) -> Result<String, String> {
        let address = get_mysql_db_url().unwrap_or("N/A".to_string());
        let connection = MysqlDbConnection::open(address.clone())
            .await
            .map_err(|e| e.to_string())?;

        println!(
            "mysql transaction - address: {}, statements: {}, end: {:?}",
            address,
            statements.len(),
            end
        );

        let transaction = connection
            .begin_transaction()
            .await
            .map_err(|e| e.to_string())?;
        // An agent whose name ends with `-sibling` runs a statement on a second connection
        // concurrently with each statement of the transaction.
        let sibling = if self._name.ends_with("-sibling") {
            Some(
                MysqlDbConnection::open(address.clone())
                    .await
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        let mut results: Vec<String> = Vec::with_capacity(statements.len());

        for statement in statements.into_iter() {
            let concurrent = match &sibling {
                Some(sibling) => {
                    Some(started(Box::pin(sibling.execute("SELECT 1".to_string(), vec![]))).await)
                }
                None => None,
            };
            let params = statement
                .params
                .into_iter()
                .map(MysqlDbValue::Text)
                .collect::<Vec<MysqlDbValue>>();
            match statement.action {
                StatementAction::Execute => {
                    let count = transaction
                        .execute(statement.statement.clone(), params.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    results.push(format!("execute:{count}"));
                }
                StatementAction::Query => {
                    let result = transaction
                        .query(statement.statement.clone(), params.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    results.push(format!(
                        "query:columns={},rows={}",
                        result.columns.len(),
                        result.rows.len()
                    ));
                }
                StatementAction::QueryStream => {
                    let result_set = transaction
                        .query_stream(statement.statement.clone(), params.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    let columns = result_set.get_columns().await.map_err(|e| e.to_string())?;
                    let mut row_count = 0;
                    while let Some(rs) = result_set.get_next().await.map_err(|e| e.to_string())? {
                        row_count += rs.len();
                    }
                    results.push(format!(
                        "query_stream:columns={},rows={}",
                        columns.len(),
                        row_count
                    ));
                }
            }

            if let Some(concurrent) = concurrent {
                concurrent.await.map_err(|e| e.to_string())?;
            }
            if let Some(s) = statement.sleep {
                do_sleep(s);
            }
        }

        match end {
            TransactionEnd::Commit => transaction.commit().await.map_err(|e| e.to_string())?,
            TransactionEnd::Rollback => transaction.rollback().await.map_err(|e| e.to_string())?,
            TransactionEnd::None => (),
        }

        Ok(results.join(";"))
    }
}
