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

use crate::Tracing;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::host_functions::{
    HostFunctionName, host_request_from_typed_schema_value,
};
use golem_common::model::oplog::payload::HostRequestGolemRdbmsRequest;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::{
    AgentStatus, IdempotencyKey, NamedRetryPolicy, OplogIndex, OwnedAgentId, Predicate,
    PredicateValue, PromiseId, RetryPolicy,
};
use golem_common::schema::{IntoSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{AgentResult, SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::services::rdbms::RdbmsType;
use golem_worker_executor::services::rdbms::mysql::MysqlType;
use golem_worker_executor::services::rdbms::postgres::PostgresType;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, assert_worker_error, start,
    start_with_overrides,
};
use pretty_assertions::assert_eq;
use sqlx::PgPool;
use std::collections::HashMap;
use std::fmt::Display;
use std::time::Duration;
use test_r::{inherit_test_dep, test, test_dep};
use tokio::task::JoinSet;
use tracing::Instrument;
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

/// The host function name of the durable call that spans an RDBMS transaction.
const TRANSACTION_SCOPE: &str = "<scope:transaction>";
const CRUD_ROWS: usize = 60;
const IDEMPOTENCY_ROWS: usize = 10;
const RECOVERY_ROWS: usize = 3;
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

#[test_dep(scope = Shared)]
async fn postgres() -> DockerPostgresRdb {
    let unique_network_id = Uuid::new_v4().to_string();
    DockerPostgresRdb::new(&unique_network_id, false).await
}

#[test_dep(scope = Shared)]
async fn mysql() -> DockerMysqlRdb {
    let unique_network_id = Uuid::new_v4().to_string();
    DockerMysqlRdb::new(&unique_network_id).await
}

/// A statement of the `postgres_executions`, `postgres_transaction`, `mysql_executions` and
/// `mysql_transaction` guest methods of `RelationalDatabases`.
#[derive(Clone, Debug, IntoSchema)]
pub(crate) struct Statement {
    pub statement: String,
    pub params: Vec<String>,
    pub action: StatementAction,
    pub sleep: Option<u64>,
}

#[repr(u8)]
#[derive(Clone, Copy, Eq, PartialEq, Debug, IntoSchema)]
pub(crate) enum StatementAction {
    Execute,
    Query,
    QueryStream,
}

impl Display for StatementAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StatementAction::Execute => write!(f, "execute"),
            StatementAction::Query => write!(f, "query"),
            StatementAction::QueryStream => write!(f, "query-stream"),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Eq, PartialEq, Debug, IntoSchema)]
enum TransactionEnd {
    Commit,
    Rollback,
    // no transaction end action, drop of transaction resource should do rollback
    None,
}

/// A guest statement, and whether the test expects a non-empty result from the method that
/// runs it.
#[derive(Debug, Clone)]
struct StatementTest {
    statement: Statement,
    expected: bool,
}

impl StatementTest {
    fn new(
        action: StatementAction,
        statement: String,
        params: Vec<String>,
        expected: bool,
    ) -> Self {
        Self {
            statement: Statement {
                statement,
                params,
                action,
                sleep: None,
            },
            expected,
        }
    }

    fn execute(statement: String, params: Vec<String>, expected: bool) -> Self {
        Self::new(StatementAction::Execute, statement, params, expected)
    }

    fn query(statement: String, params: Vec<String>, expected: bool) -> Self {
        Self::new(StatementAction::Query, statement, params, expected)
    }

    fn query_stream(statement: String, params: Vec<String>, expected: bool) -> Self {
        Self::new(StatementAction::QueryStream, statement, params, expected)
    }

    fn with_action(&self, action: StatementAction) -> Self {
        let mut test = self.clone();
        test.statement.action = action;
        test
    }
}

/// One call of a `{db_type}_executions` (no transaction end) or `{db_type}_transaction` guest
/// method.
#[derive(Debug, Clone)]
struct RdbmsTest {
    statements: Vec<StatementTest>,
    transaction_end: Option<TransactionEnd>,
}

impl RdbmsTest {
    fn new(statements: Vec<StatementTest>, transaction_end: Option<TransactionEnd>) -> Self {
        Self {
            statements,
            transaction_end,
        }
    }

    fn fn_name(&self) -> &'static str {
        match self.transaction_end {
            Some(_) => "transaction",
            None => "executions",
        }
    }

    fn has_expected(&self) -> bool {
        self.statements.iter().any(|s| s.expected)
    }

    fn params(&self) -> TypedSchemaValue {
        let statements: Vec<Statement> = self
            .statements
            .iter()
            .map(|s| s.statement.clone())
            .collect();
        match self.transaction_end {
            Some(end) => data_value!(statements, end),
            None => data_value!(statements),
        }
    }
}

/// The failure the guest asks the executor to inject; the guest parses the agent name suffix
/// that `name` produces.
#[derive(Clone, Eq, PartialEq, Debug)]
enum TransactionFailOn {
    OplogAdd(String, u8),
    OplogAddAndTx(String, u8, String, u8),
}

impl TransactionFailOn {
    fn loses_transaction(&self) -> bool {
        match self {
            Self::OplogAdd(entry, _) => {
                entry == "PreCommitRemoteTransaction" || entry == "PreRollbackRemoteTransaction"
            }
            Self::OplogAddAndTx(entry, _, _, _) => {
                entry == "PreCommitRemoteTransaction" || entry == "PreRollbackRemoteTransaction"
            }
        }
    }

    fn oplog_add(entry: &str, fail_count: u8) -> Self {
        Self::OplogAdd(entry.to_string(), fail_count)
    }

    fn oplog_add_and_tx(
        oplog_add_entry: &str,
        oplog_add_fail_count: u8,
        tx_entry: &str,
        tx_fail_count: u8,
    ) -> Self {
        Self::OplogAddAndTx(
            oplog_add_entry.to_string(),
            oplog_add_fail_count,
            tx_entry.to_string(),
            tx_fail_count,
        )
    }

    fn name(&self) -> String {
        match self {
            TransactionFailOn::OplogAdd(e, c) => format!("FailOplogAdd{c}On{e}"),
            TransactionFailOn::OplogAddAndTx(oe, oc, te, tc) => {
                format!("FailOplogAdd{oc}On{oe}-FailRdbmsTx{tc}On{te}")
            }
        }
    }
}

/// What differs between the Postgres and the MySQL copies of the shared test bodies.
trait TestDatabase: RdbmsType + 'static {
    /// The crud test's lookup of one `test_users` row by its first insert parameter.
    const SELECT_TEST_USER_BY_ID: &'static str;

    fn create_table_statement(table_name: &str) -> String;

    fn insert_statement(table_name: &str) -> String;

    fn select_statement(table_name: &str) -> String;

    /// The insert parameters of `count` fresh rows.
    fn row_values(count: usize) -> Vec<Vec<String>>;

    fn insert_statements(
        table_name: &str,
        rows: &[Vec<String>],
        expected: bool,
    ) -> Vec<StatementTest> {
        rows.iter()
            .map(|params| {
                StatementTest::execute(Self::insert_statement(table_name), params.clone(), expected)
            })
            .collect()
    }

    fn select_all_statements(table_name: &str) -> Vec<StatementTest> {
        vec![
            StatementTest::query_stream(Self::select_statement(table_name), vec![], true),
            StatementTest::query(Self::select_statement(table_name), vec![], true),
        ]
    }
}

impl TestDatabase for PostgresType {
    const SELECT_TEST_USER_BY_ID: &'static str = "SELECT user_id, name, tags FROM test_users WHERE user_id = $1::uuid ORDER BY created_on ASC";

    fn create_table_statement(table_name: &str) -> String {
        format!(
            r#"
            CREATE TABLE IF NOT EXISTS {table_name}
            (
                user_id             uuid    NOT NULL PRIMARY KEY,
                name                text    NOT NULL,
                tags                text[],
                created_on          timestamp DEFAULT NOW()
            );
        "#
        )
    }

    fn insert_statement(table_name: &str) -> String {
        format!(
            r#"
         INSERT INTO {table_name}
            (user_id, name, tags)
            VALUES
            ($1::uuid, $2, $3)
        "#
        )
    }

    fn select_statement(table_name: &str) -> String {
        format!("SELECT user_id, name, tags FROM {table_name} ORDER BY created_on ASC")
    }

    fn row_values(count: usize) -> Vec<Vec<String>> {
        (0..count)
            .map(|i| {
                let user_id = Uuid::new_v4();
                let name = format!("name-{}", Uuid::new_v4());
                let vs: Vec<String> = (0..5).map(|v| format!("tag-{v}-{i}")).collect();
                let tags = format!("[{}]", vs.join(", "));
                vec![user_id.to_string(), name, tags]
            })
            .collect()
    }
}

impl TestDatabase for MysqlType {
    const SELECT_TEST_USER_BY_ID: &'static str =
        "SELECT user_id, name FROM test_users WHERE user_id = ? ORDER BY user_id ASC";

    fn create_table_statement(table_name: &str) -> String {
        format!(
            r#"
           CREATE TABLE IF NOT EXISTS {table_name}
             (
                user_id             varchar(25)    NOT NULL,
                name                varchar(255)    NOT NULL,
                created_on          timestamp NOT NULL DEFAULT NOW(),
                PRIMARY KEY (user_id)
            );
        "#
        )
    }

    fn insert_statement(table_name: &str) -> String {
        format!(
            r#"
            INSERT INTO {table_name}
            (user_id, name)
            VALUES
            (?, ?)
        "#
        )
    }

    fn select_statement(table_name: &str) -> String {
        format!("SELECT user_id, name FROM {table_name} ORDER BY user_id ASC")
    }

    fn row_values(count: usize) -> Vec<Vec<String>> {
        (0..count)
            .map(|i| vec![format!("{i:03}"), format!("name-{}", Uuid::new_v4())])
            .collect()
    }
}

/// A started `RelationalDatabases` agent.
#[derive(Clone, Debug)]
struct RdbmsAgent {
    worker_id: OwnedAgentId,
    key: ParsedAgentKey,
}

impl RdbmsAgent {
    /// Runs `test` with a fresh idempotency key.
    async fn run<T: RdbmsType>(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        test: &RdbmsTest,
    ) -> anyhow::Result<AgentResult> {
        self.run_with_key::<T>(executor, component, &IdempotencyKey::fresh(), test)
            .await
    }

    async fn run_with_key<T: RdbmsType>(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        idempotency_key: &IdempotencyKey,
        test: &RdbmsTest,
    ) -> anyhow::Result<AgentResult> {
        let method_name = format!("{}_{}", T::default(), test.fn_name());
        let params = test.params();
        executor
            .invoke_and_await_agent_with_key(
                component,
                &self.key,
                idempotency_key,
                &method_name,
                params,
            )
            .await
    }

    /// Runs `test` with a fresh idempotency key and checks its result with
    /// [`check_test_result`].
    async fn run_and_check<T: RdbmsType>(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        test: &RdbmsTest,
    ) -> anyhow::Result<()> {
        let result = self.run::<T>(executor, component, test).await?;
        check_test_result(&self.worker_id, result, test);
        Ok(())
    }
}

/// Starts `count` `RelationalDatabases` agents with the database address in their environment,
/// and calls `check` on each.
async fn start_rdbms_agents<T: RdbmsType>(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    db_address: &str,
    name_suffix: &str,
    count: u8,
) -> anyhow::Result<Vec<RdbmsAgent>> {
    let mut agents = Vec::new();
    let db_type = T::default().to_string();

    let mut env = HashMap::new();
    let db_env_var = format!("DB_{}_URL", db_type.to_uppercase());
    env.insert(db_env_var, db_address.to_string());

    for _ in 0..count {
        let worker_name = format!(
            "rdbms-service-{}-{}{}",
            db_type,
            Uuid::new_v4(),
            name_suffix
        );
        let key = agent_key!("RelationalDatabases", worker_name);
        let worker_id = executor
            .start_agent_with(&component.id, key.clone(), env.clone(), Vec::new())
            .await?;
        agents.push(RdbmsAgent {
            worker_id,
            key: key.clone(),
        });
        executor
            .invoke_and_await_agent(component, &key, "check", data_value!())
            .await?;
    }
    Ok(agents)
}

/// Runs `test` on every agent at the same time, each with a fresh idempotency key, then checks
/// that each oplog is queryable and each result passes [`check_test_result`].
async fn run_on_all<T: RdbmsType>(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agents: &[RdbmsAgent],
    test: &RdbmsTest,
) -> anyhow::Result<()> {
    let mut runs = JoinSet::<anyhow::Result<(OwnedAgentId, AgentResult)>>::new();
    for agent in agents {
        let agent = agent.clone();
        let executor = executor.clone();
        let component = component.clone();
        let test = test.clone();
        runs.spawn(
            async move {
                let result = agent.run::<T>(&executor, &component, &test).await?;
                Ok((agent.worker_id, result))
            }
            .in_current_span(),
        );
    }

    let mut results = Vec::new();
    while let Some(run) = runs.join_next().await {
        results.push(run??);
    }

    for (worker_id, _) in &results {
        executor.check_oplog_is_queryable(worker_id).await?;
    }

    for (worker_id, result) in results {
        check_test_result(&worker_id, result, test);
    }

    Ok(())
}

/// Interrupts every agent at the same time and checks that each becomes `Idle`.
async fn interrupt_all_and_wait_idle(
    executor: &TestWorkerExecutor,
    agents: &[RdbmsAgent],
) -> anyhow::Result<()> {
    let mut interrupts = JoinSet::<anyhow::Result<(OwnedAgentId, AgentStatus)>>::new();
    for agent in agents {
        let executor = executor.clone();
        let worker_id = agent.worker_id.clone();
        interrupts.spawn(
            async move {
                executor.interrupt(&worker_id).await?;
                let metadata = executor
                    .wait_for_status(&worker_id, AgentStatus::Idle, INTERRUPT_TIMEOUT)
                    .await?;
                Ok((worker_id, metadata.status))
            }
            .in_current_span(),
        );
    }

    let mut statuses = Vec::new();
    while let Some(interrupt) = interrupts.join_next().await {
        statuses.push(interrupt??);
    }

    for (worker_id, status) in statuses {
        assert_eq!(
            status,
            AgentStatus::Idle,
            "status for worker {worker_id} is Idle"
        );
    }

    Ok(())
}

/// The `Result<String, String>` an RDBMS guest method returns.
fn rdbms_result(result: AgentResult) -> Result<String, String> {
    result
        .into_typed()
        .expect("an RDBMS guest method returns Result<String, String>")
}

fn check_test_result(worker_id: &OwnedAgentId, result: AgentResult, test: &RdbmsTest) {
    let fn_name = test.fn_name();
    match rdbms_result(result) {
        Ok(value) => {
            if test.has_expected() {
                assert!(
                    !value.is_empty(),
                    "result {fn_name} for worker {worker_id} is non-empty"
                );
            }
        }
        Err(err) => panic!("result {fn_name} for worker {worker_id} is Err: {err:?}"),
    }
}

async fn assert_oplog_serializes(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert!(serde_json::to_string(&oplog).is_ok());
    Ok(())
}

async fn row_count(pool: &PgPool, table: &str) -> anyhow::Result<i64> {
    let count: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await?;
    Ok(count.0)
}

/// How the `TransactionDropTiming` guest treats its transaction around the restart. The agent
/// key carries the value as `u32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropMode {
    /// The transaction is dropped where `live_early`, `restored_early` and `incomplete` say.
    Plain = 0,
    /// The restored run keeps the transaction handle instead of dropping it.
    RetainAfterRestore = 1,
    /// The live run rolls the transaction back explicitly before it suspends.
    RollbackBeforeRestart = 2,
    /// The snapshot load opens a transaction of its own.
    TransactionInSnapshotLoad = 3,
}

#[derive(Clone, Copy, Debug)]
struct DropTimingCase {
    /// The live run drops the transaction before the connection's `SELECT 1`.
    live_early: bool,
    /// The restored run drops the transaction before the connection's `SELECT 1`.
    restored_early: bool,
    /// The run keeps the transaction open while it waits for the promise, unless it was
    /// dropped earlier.
    incomplete: bool,
    mode: DropMode,
}

/// A `TransactionDropTiming` agent suspended in `run` on its promise.
struct SuspendedRun {
    worker_id: OwnedAgentId,
    promise: PromiseId,
    /// The idempotency key of the `run` invocation.
    key: IdempotencyKey,
    transaction_start: OplogIndex,
    /// The oplog at the suspension.
    before: Vec<PublicOplogEntryWithIndex>,
    pool: PgPool,
}

async fn run_drop_timing_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    host_api_tests: &PrecompiledComponent,
    case: DropTimingCase,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let table = format!("drop_timing_{}", Uuid::new_v4().simple());
    let address = postgres.public_connection_string();
    let agent = agent_key!(
        "TransactionDropTiming",
        address.clone(),
        table.clone(),
        case.live_early,
        case.restored_early,
        case.incomplete,
        case.mode as u32
    );

    let run = suspend_with_open_transaction(
        &executor,
        &component,
        &agent,
        &address,
        &table,
        case.incomplete,
    )
    .await?;
    let executor = restart_and_release(executor, &context, &run.promise).await?;

    if case.mode == DropMode::RollbackBeforeRestart {
        return check_rollback_is_rejected(&executor, &component, &agent, &table, &run).await;
    }

    let inspected: (bool, u64) = within(
        SETTLE_TIMEOUT,
        "inspect after the restart",
        executor.invoke_and_await_agent(&component, &agent, "inspect", data_value!()),
    )
    .await??
    .into_typed()?;
    assert_eq!(inspected, (true, 0));

    if case.incomplete && case.mode == DropMode::RetainAfterRestore {
        check_retained_incomplete_transaction(&executor, &component, &agent, &run).await?;
    }

    check_replay_drops_once(&executor, &table, &run).await
}

/// Prepares the table and the promise, then runs `run` until the agent suspends on the promise
/// with its transaction written but not committed.
async fn suspend_with_open_transaction(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    address: &str,
    table: &str,
    incomplete: bool,
) -> anyhow::Result<SuspendedRun> {
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    let promise: PromiseId = executor
        .invoke_and_await_agent(component, agent, "prepare", data_value!())
        .await?
        .into_typed()?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(component, agent, &key, "run", data_value!(promise.clone()))
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    // The suspension snapshots the agent and records the transaction terminal only when the
    // live run dropped it.
    assert!(!before.snapshot_indexes().is_empty());
    let transaction_start = before
        .starts_of(TRANSACTION_SCOPE)
        .first()
        .expect("transaction Start")
        .oplog_index;
    assert_eq!(
        before.call(transaction_start).ends.len(),
        usize::from(!incomplete)
    );

    let pool = PgPool::connect(address).await?;
    assert_eq!(
        row_count(&pool, table).await?,
        0,
        "an abandoned transaction must not commit"
    );

    Ok(SuspendedRun {
        worker_id,
        promise,
        key,
        transaction_start,
        before,
        pool,
    })
}

/// Restarts the executor with the same overrides and completes the promise the agent waits for.
async fn restart_and_release(
    executor: TestWorkerExecutor,
    context: &TestContext,
    promise: &PromiseId,
) -> anyhow::Result<TestWorkerExecutor> {
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .complete_promise(&context.default_environment_id, promise, vec![])
        .await?;
    Ok(executor)
}

/// The restored run drops a transaction whose recorded terminal is the live run's `Rollback`.
async fn check_rollback_is_rejected(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    table: &str,
    run: &SuspendedRun,
) -> anyhow::Result<()> {
    let error = within(
        SETTLE_TIMEOUT,
        "the replayed run",
        executor.invoke_and_await_agent_with_key(
            component,
            agent,
            &run.key,
            "run",
            data_value!(run.promise.clone()),
        ),
    )
    .await?
    .expect_err("Drop must not accept the recorded Rollback terminal");
    assert_worker_error!(
        error,
        WorkerExecutorError::FailedToResumeAgent { reason, .. }
            if matches!(
                reason.as_ref(),
                WorkerExecutorError::Runtime { details }
                    | WorkerExecutorError::InvocationFailed {
                        error: golem_common::model::oplog::AgentError::Unknown(details),
                        ..
                    }
                    if details.contains("Transaction terminal does not match recorded Drop outcome")
            ),
        "replay must reject Drop where the oplog recorded Rollback"
    );
    assert_eq!(row_count(&run.pool, table).await?, 0);
    Ok(())
}

/// The restored run retained the still-open transaction, so the executor must neither drop it
/// nor take a snapshot until the guest rolls it back.
async fn check_retained_incomplete_transaction(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    run: &SuspendedRun,
) -> anyhow::Result<()> {
    let retained = executor
        .get_oplog(&run.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        retained.call(run.transaction_start).ends.len(),
        0,
        "retaining an incomplete transaction does not authorize a synthetic Drop"
    );
    assert_eq!(
        retained.snapshot_indexes().len(),
        run.before.snapshot_indexes().len(),
        "a genuinely open transaction still excludes snapshots"
    );

    let lost: bool = executor
        .invoke_and_await_agent(component, agent, "close_retained", data_value!())
        .await?
        .into_typed()?;
    assert!(
        lost,
        "explicit rollback must retain nonresumable loss semantics"
    );
    executor
        .invoke_and_await_agent(component, agent, "inspect", data_value!())
        .await?;
    Ok(())
}

/// The replay records one transaction terminal, takes the next snapshot and commits nothing.
async fn check_replay_drops_once(
    executor: &TestWorkerExecutor,
    table: &str,
    run: &SuspendedRun,
) -> anyhow::Result<()> {
    executor
        .wait_for_snapshot_after(
            &run.worker_id,
            run.before.last().unwrap().oplog_index,
            SETTLE_TIMEOUT,
        )
        .await?;
    let after = executor
        .get_oplog(&run.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(
        after.snapshot_indexes().len() > run.before.snapshot_indexes().len(),
        "a reconstructed transaction must not prevent the next snapshot, even without a destructor"
    );
    assert_eq!(
        after.call(run.transaction_start).ends.len(),
        1,
        "replay must consume the recorded Drop or repair an absent terminal exactly once"
    );
    assert_eq!(
        row_count(&run.pool, table).await?,
        0,
        "replay must not commit the abandoned write"
    );
    Ok(())
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_restored_early(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: false,
            restored_early: true,
            incomplete: false,
            mode: DropMode::Plain,
        },
    )
    .await
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_live_early(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: true,
            restored_early: false,
            incomplete: false,
            mode: DropMode::Plain,
        },
    )
    .await
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_restored_early_incomplete(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: false,
            restored_early: true,
            incomplete: true,
            mode: DropMode::Plain,
        },
    )
    .await
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_live_early_retained_after_restore(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: true,
            restored_early: false,
            incomplete: false,
            mode: DropMode::RetainAfterRestore,
        },
    )
    .await
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_rollback_rejected_on_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: false,
            restored_early: true,
            incomplete: false,
            mode: DropMode::RollbackBeforeRestart,
        },
    )
    .await
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_transaction_in_snapshot_load(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: false,
            restored_early: false,
            incomplete: false,
            mode: DropMode::TransactionInSnapshotLoad,
        },
    )
    .await
}

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_drop_incomplete_retained_after_restore(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_drop_timing_case(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        DropTimingCase {
            live_early: false,
            restored_early: false,
            incomplete: true,
            mode: DropMode::RetainAfterRestore,
        },
    )
    .await
}

async fn crud_test<T: TestDatabase>(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    db_address: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agents_1 = start_rdbms_agents::<T>(&executor, &component, db_address, "", 1).await?;
    let agents_3 = start_rdbms_agents::<T>(&executor, &component, db_address, "", 3).await?;
    let table_name = "test_users";
    let rows = T::row_values(CRUD_ROWS);

    let mut inserts = vec![StatementTest::execute(
        T::create_table_statement(table_name),
        vec![],
        false,
    )];
    inserts.extend(T::insert_statements(table_name, &rows, true));
    run_on_all::<T>(
        &executor,
        &component,
        &agents_1,
        &RdbmsTest::new(inserts, Some(TransactionEnd::Commit)),
    )
    .await?;

    let select_stream = StatementTest::query_stream(T::select_statement(table_name), vec![], true);
    let select_by_id = StatementTest::query(
        T::SELECT_TEST_USER_BY_ID.to_string(),
        vec![rows[0][0].clone()],
        true,
    );
    run_on_all::<T>(
        &executor,
        &component,
        &agents_3,
        &RdbmsTest::new(
            vec![select_stream.clone(), select_by_id],
            Some(TransactionEnd::Commit),
        ),
    )
    .await?;

    let delete = StatementTest::execute(format!("DELETE FROM {table_name}"), vec![], false);
    run_on_all::<T>(
        &executor,
        &component,
        &agents_1,
        &RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::Rollback)),
    )
    .await?;
    run_on_all::<T>(
        &executor,
        &component,
        &agents_1,
        &RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::None)),
    )
    .await?;

    let select = RdbmsTest::new(
        vec![select_stream.with_action(StatementAction::Query)],
        Some(TransactionEnd::Commit),
    );
    run_on_all::<T>(&executor, &component, &agents_3, &select).await?;
    run_on_all::<T>(
        &executor,
        &component,
        &agents_1,
        &RdbmsTest::new(vec![delete], Some(TransactionEnd::Commit)),
    )
    .await?;
    run_on_all::<T>(&executor, &component, &agents_1, &select).await?;

    assert_oplog_serializes(&executor, &agents_1[0].worker_id).await?;
    interrupt_all_and_wait_idle(&executor, &agents_1).await?;
    interrupt_all_and_wait_idle(&executor, &agents_3).await?;

    // The agents work after reconstruction.
    let executor = executor.restart(Teardown::Drop).await?;
    run_on_all::<T>(&executor, &component, &agents_1, &select).await?;
    run_on_all::<T>(&executor, &component, &agents_3, &select).await?;

    Ok(())
}

/// Runs each test twice with one idempotency key: the second call must return the recorded
/// result of the first.
async fn idempotency_test<T: TestDatabase>(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    db_address: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agents = start_rdbms_agents::<T>(&executor, &component, db_address, "", 1).await?;
    let agent = &agents[0];
    let table_name = "test_users_idem";

    let mut inserts = vec![StatementTest::execute(
        T::create_table_statement(table_name),
        vec![],
        false,
    )];
    inserts.extend(T::insert_statements(
        table_name,
        &T::row_values(IDEMPOTENCY_ROWS),
        true,
    ));
    let select_all = T::select_all_statements(table_name);
    let delete = StatementTest::execute(format!("DELETE FROM {table_name}"), vec![], false);

    for test in [
        RdbmsTest::new(inserts, Some(TransactionEnd::Commit)),
        RdbmsTest::new(select_all.clone(), None),
        RdbmsTest::new(
            [select_all.clone(), vec![delete]].concat(),
            Some(TransactionEnd::Commit),
        ),
    ] {
        let key = IdempotencyKey::fresh();
        let result1 = agent
            .run_with_key::<T>(&executor, &component, &key, &test)
            .await?;
        let result2 = agent
            .run_with_key::<T>(&executor, &component, &key, &test)
            .await?;
        check_test_result(&agent.worker_id, result1.clone(), &test);
        assert_eq!(result2, result1);
    }

    let executor = executor.restart(Teardown::Drop).await?;
    agent
        .run_and_check::<T>(&executor, &component, &RdbmsTest::new(select_all, None))
        .await?;
    assert_oplog_serializes(&executor, &agent.worker_id).await?;

    Ok(())
}

/// Injects `fail_on` into an insert transaction, then checks that the agent reads the table,
/// before and after a restart, and deletes the rows.
/// Runs both without and with concurrent statements on a sibling connection.
async fn transaction_recovery_test<T: TestDatabase>(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    db_address: &str,
    fail_on: TransactionFailOn,
    transaction_end: TransactionEnd,
) -> anyhow::Result<()> {
    for sibling in [false, true] {
        transaction_recovery_run::<T>(
            last_unique_id,
            deps,
            host_api_tests,
            db_address,
            fail_on.clone(),
            transaction_end,
            sibling,
        )
        .await?;
    }
    Ok(())
}

async fn transaction_recovery_run<T: TestDatabase>(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    db_address: &str,
    fail_on: TransactionFailOn,
    transaction_end: TransactionEnd,
    sibling: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agents = start_rdbms_agents::<T>(
        &executor,
        &component,
        db_address,
        &format!(
            "-{}{}",
            fail_on.name(),
            if sibling { "-sibling" } else { "" }
        ),
        1,
    )
    .await?;
    let agent = &agents[0];
    let table_name = format!(
        "test_users_{}",
        Uuid::new_v4().to_string().replace("-", "_")
    );
    agent
        .run_and_check::<T>(
            &executor,
            &component,
            &RdbmsTest::new(
                vec![StatementTest::execute(
                    T::create_table_statement(&table_name),
                    vec![],
                    false,
                )],
                None,
            ),
        )
        .await?;

    let insert_test = RdbmsTest::new(
        T::insert_statements(&table_name, &T::row_values(RECOVERY_ROWS), false),
        Some(transaction_end),
    );
    let result = agent.run::<T>(&executor, &component, &insert_test).await?;
    if fail_on.loses_transaction() {
        // The guest formats the RDBMS error as text.
        assert!(
            rdbms_result(result)
                .expect_err("a lost transaction fails the guest method")
                .contains("ResourceLost")
        );
    } else {
        check_test_result(&agent.worker_id, result, &insert_test);
    }

    let select_test = RdbmsTest::new(T::select_all_statements(&table_name), None);
    let result = agent.run::<T>(&executor, &component, &select_test).await?;
    executor.check_oplog_is_queryable(&agent.worker_id).await?;
    check_test_result(&agent.worker_id, result, &select_test);
    assert_oplog_serializes(&executor, &agent.worker_id).await?;
    interrupt_all_and_wait_idle(&executor, &agents).await?;

    // The agent works after reconstruction.
    let executor = executor.restart(Teardown::Drop).await?;
    agent
        .run_and_check::<T>(&executor, &component, &select_test)
        .await?;
    agent
        .run_and_check::<T>(
            &executor,
            &component,
            &RdbmsTest::new(
                vec![StatementTest::execute(
                    format!("DELETE FROM {table_name}"),
                    vec![],
                    false,
                )],
                None,
            ),
        )
        .await?;
    assert_oplog_serializes(&executor, &agent.worker_id).await?;

    Ok(())
}

async fn select1_test<T: TestDatabase>(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    db_address: &str,
    agent_count: u8,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agents =
        start_rdbms_agents::<T>(&executor, &component, db_address, "", agent_count).await?;

    run_on_all::<T>(
        &executor,
        &component,
        &agents,
        &RdbmsTest::new(
            vec![
                StatementTest::execute("SELECT 1".to_string(), vec![], true),
                StatementTest::query("SELECT 1".to_string(), vec![], true),
            ],
            None,
        ),
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_crud(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    crud_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_idempotency(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    idempotency_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_select1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    select1_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        3,
    )
    .await
}

/// The two retry policies of the status give-up test: give up at once on a transaction status
/// lookup, and retry every other failure.
fn status_give_up_policies() -> Vec<NamedRetryPolicy> {
    vec![
        NamedRetryPolicy {
            name: "status-give-up".to_string(),
            priority: 100,
            predicate: Predicate::PropEq {
                property: "verb".to_string(),
                value: PredicateValue::Text("transaction-status".to_string()),
            },
            policy: RetryPolicy::Never,
        },
        NamedRetryPolicy {
            name: "permissive-trap".to_string(),
            priority: 0,
            predicate: Predicate::True,
            policy: RetryPolicy::CountBox {
                max_retries: 5,
                inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(1))),
            },
        },
    ]
}

#[test]
#[tracing::instrument]
async fn rdbms_transaction_status_give_up_does_not_fall_back_to_trap_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(status_give_up_policies()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let fail_on = TransactionFailOn::oplog_add_and_tx(
        "CommittedRemoteTransaction",
        1,
        "GetTransactionStatusError",
        1,
    );
    let agents = start_rdbms_agents::<PostgresType>(
        &executor,
        &component,
        &postgres.public_connection_string(),
        &fail_on.name(),
        1,
    )
    .await?;
    let agent = &agents[0];

    let error = agent
        .run::<PostgresType>(
            &executor,
            &component,
            &RdbmsTest::new(
                vec![StatementTest::execute(
                    "SELECT 1".to_string(),
                    vec![],
                    false,
                )],
                Some(TransactionEnd::Commit),
            ),
        )
        .await
        .expect_err("status give-up must not retry under the permissive trap policy");

    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed { error, .. }
            if error.message().contains("transaction status resolution exhausted"),
        "status give-up fails the invocation permanently"
    );
    // The uncertain outcome stays unrecorded.
    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    let transaction_start = oplog
        .starts_of(TRANSACTION_SCOPE)
        .first()
        .expect("the uncertain transaction must retain its Start")
        .oplog_index;
    assert!(
        oplog.call(transaction_start).ends.is_empty(),
        "status give-up must not record a terminal transaction outcome"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_recovery_fail_begin(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("BeginRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_recovery_fail_committed_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_recovery_fail_committed_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 2),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_recovery_status_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusError",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_recovery_status_in_progress(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusInProgress",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_pre_commit_recovery_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_pre_commit_recovery_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 2),
        TransactionEnd::Commit,
    )
    .await
}

/// The ids of the table's rows, in insertion order.
async fn inserted_ids(pool: &sqlx::PgPool, table: &str) -> anyhow::Result<Vec<i32>> {
    Ok(
        sqlx::query_scalar(&format!("SELECT id FROM {table} ORDER BY seq"))
            .fetch_all(pool)
            .await?,
    )
}

/// The oplog indexes of the `Start`s whose function name ends with `suffix`.
fn starts_of(oplog: &[PublicOplogEntryWithIndex], suffix: &str) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name.ends_with(suffix) => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

/// The `Start` of the only statement with the given function suffix whose SQL contains `text`.
/// Statements that the guest issues together can record their `Start`s in any order, so a test
/// selects one by its text and not by its position.
fn statement_start(
    oplog: &[PublicOplogEntryWithIndex],
    suffix: &str,
    text: &str,
) -> anyhow::Result<OplogIndex> {
    let mut selected = Vec::new();
    for entry in oplog {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            continue;
        };
        if !start.function_name.ends_with(suffix) {
            continue;
        }
        let request = host_request_from_typed_schema_value(
            &start.function_name,
            start.request.clone().expect("the statement's request"),
        )
        .map_err(anyhow::Error::msg)?;
        let request =
            HostRequestGolemRdbmsRequest::try_from(request).map_err(anyhow::Error::msg)?;
        if request
            .request
            .is_some_and(|request| request.statement.contains(text))
        {
            selected.push(entry.oplog_index);
        }
    }
    let [start] = selected[..] else {
        anyhow::bail!(
            "expected one statement with {text:?}, found {selected:?}\n{}",
            describe_calls(oplog)
        );
    };
    Ok(start)
}

/// One line per call-related oplog entry, for assertion messages.
fn describe_calls(oplog: &[PublicOplogEntryWithIndex]) -> String {
    oplog
        .iter()
        .filter_map(|entry| {
            let kind = match &entry.entry {
                PublicOplogEntry::Start(start) => format!("Start {}", start.function_name),
                PublicOplogEntry::End(end) => format!("End of {}", end.start_index),
                PublicOplogEntry::Cancelled(cancelled) => {
                    format!("Cancelled {}", cancelled.start_index)
                }
                PublicOplogEntry::CompletionDiscarded(discarded) => {
                    format!("CompletionDiscarded {}", discarded.start_index)
                }
                PublicOplogEntry::Error(_) => "Error".to_string(),
                _ => return None,
            };
            Some(format!("{}: {kind}", entry.oplog_index))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn end_of(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> Option<OplogIndex> {
    oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::End(end) if end.start_index == start => Some(entry.oplog_index),
        _ => None,
    })
}

fn has_end(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> bool {
    oplog
        .iter()
        .any(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start))
}

fn is_discarded(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> bool {
    oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::CompletionDiscarded(discarded) if discarded.start_index == start)
    })
}

fn is_cancelled(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> bool {
    oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == start)
    })
}

/// The number of terminals of each transaction scope.
fn scope_terminals(oplog: &[PublicOplogEntryWithIndex]) -> Vec<usize> {
    starts_of(oplog, "<scope:transaction>")
        .into_iter()
        .map(|scope| {
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == scope))
                .count()
        })
        .collect()
}

/// Starts an executor with a fresh `RelationalDatabases` agent and an empty table.
async fn cancellation_fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    host_api_tests: &PrecompiledComponent,
    scenario: &str,
) -> anyhow::Result<(
    TestContext,
    TestWorkerExecutor,
    ComponentDto,
    OwnedAgentId,
    ParsedAgentKey,
    sqlx::PgPool,
    String,
)> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    // The slow statements and the `pg_stat_activity` probe are not analyzable SQL.
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("RelationalDatabases", |config| {
            config.initial_permissions.lower_bound.positive.push(
                golem_common::model::card::parse_polymorphic_permission(
                    "rdbms(?env) @ * : unanalyzed : database(postgres)",
                )
                .unwrap(),
            );
        })
        .store()
        .await?;
    let address = postgres.public_connection_string();
    let pool = sqlx::PgPool::connect(&address).await?;
    let table = format!("dropped_calls_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE TABLE {table} (seq SERIAL, id INT)"))
        .execute(&pool)
        .await?;
    let mut agents =
        start_rdbms_agents::<PostgresType>(&executor, &component, &address, scenario, 1).await?;
    let agent = agents.remove(0);
    Ok((
        context,
        executor,
        component,
        agent.worker_id,
        agent.key,
        pool,
        table,
    ))
}

async fn run_cancellation_scenario(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    address: String,
    scenario: &str,
    table: &str,
) -> anyhow::Result<String> {
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent(
            component,
            agent,
            "postgres_cancellation",
            data_value!(scenario, address, table.to_string()),
        ),
    )
    .await??
    .into_typed::<Result<String, String>>()?;
    let outcome = result.map_err(|error| anyhow::anyhow!("{scenario}: {error}"))?;
    Ok(outcome
        .strip_prefix(&format!("{scenario}:"))
        .expect("the scenario echoes its name")
        .to_string())
}

/// What the oplog records for the statements with the given function suffix.
#[derive(Clone, Copy, Debug)]
enum DroppedStatement {
    /// The statement ran: its `End` is recorded and its completion discarded, never cancelled.
    Dispatched(&'static str),
    /// The guest dropped the call as soon as it issued it. The oplog holds one `Start` and its
    /// `Cancelled`, however far the host was with the admission at the drop. A `Start` that
    /// depends on that progress can be missing in the live run or unclaimed in replay.
    Issued(&'static str),
    Unchecked,
}

/// Waits until the oplog and the database reach the expected final state: every transaction
/// scope has exactly one terminal, the table holds `ids`, and the dropped statement is recorded
/// as `dropped` says. Background drops and dispatched statements may finish after the
/// invocation returns.
async fn await_settled(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    pool: &sqlx::PgPool,
    table: &str,
    scenario: &str,
    ids: &[i32],
    dropped: DroppedStatement,
) -> anyhow::Result<()> {
    use DroppedStatement::*;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
        let terminals = scope_terminals(&oplog);
        assert!(
            terminals.iter().all(|n| *n <= 1),
            "{scenario}: a transaction scope has more than one terminal: {terminals:?}"
        );
        let mut actual = inserted_ids(pool, table).await?;
        actual.sort_unstable();
        let statements = match dropped {
            Dispatched(suffix) => {
                let target = statement_start(&oplog, suffix, " FROM pg_sleep(")?;
                assert!(
                    !is_cancelled(&oplog, target),
                    "{scenario}: a dispatched call is not cancelled"
                );
                has_end(&oplog, target) && is_discarded(&oplog, target)
            }
            Issued(suffix) => {
                matches!(starts_of(&oplog, suffix)[..], [start] if is_cancelled(&oplog, start))
            }
            Unchecked => true,
        };
        if terminals.iter().all(|n| *n == 1) && actual == ids && statements {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{scenario}: scope terminals {terminals:?}, ids {actual:?}, statement recorded {statements}\n{}",
            describe_calls(&oplog)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

#[test]
#[test_r::timeout("600s")]
async fn rdbms_postgres_dropped_calls_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use DroppedStatement::*;
    // (scenario, the ids the database holds in insertion order, the dropped statement)
    for (scenario, ids, dropped) in [
        ("commit-then-rollback", vec![1], Unchecked),
        ("rollback-then-commit", vec![], Unchecked),
        ("commit-dropped", vec![1], Unchecked),
        (
            "execute-dropped",
            vec![],
            Dispatched("db-transaction::execute"),
        ),
        (
            "connection-dropped",
            vec![1],
            Dispatched("db-connection::execute"),
        ),
        (
            "waiting-dropped",
            vec![1],
            Dispatched("db-connection::execute"),
        ),
        (
            "waiting-dropped-then-begin",
            vec![1, 2],
            Dispatched("db-connection::execute"),
        ),
        (
            "begin-dropped",
            vec![],
            Issued("db-connection::begin-transaction"),
        ),
        ("begin-dropped-late", vec![], Unchecked),
        ("stream-outlives-transaction", vec![], Unchecked),
    ] {
        let (context, executor, component, worker, agent, pool, table) =
            cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
        let outcome = run_cancellation_scenario(
            &executor,
            &component,
            &agent,
            postgres.public_connection_string(),
            scenario,
            &table,
        )
        .await?;
        tracing::info!("{scenario}: {outcome}");

        await_settled(&executor, &worker, &pool, &table, scenario, &ids, dropped).await?;
        drop(executor);
        let executor = start(deps, &context).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "check", data_value!())
            .await?;

        await_settled(&executor, &worker, &pool, &table, scenario, &ids, dropped).await?;
        sqlx::query(&format!("DROP TABLE {table}"))
            .execute(&pool)
            .await?;
    }
    Ok(())
}

#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_stream_read_after_transaction_drop_returns_typed_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (scenario, expected_ids) in [
        ("stream-read-after-transaction-drop", vec![]),
        ("stream-read-after-transaction-replaced", vec![1]),
    ] {
        let (_context, executor, component, worker, agent, pool, table) =
            cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
        let outcome = run_cancellation_scenario(
            &executor,
            &component,
            &agent,
            postgres.public_connection_string(),
            scenario,
            &table,
        )
        .await?;
        assert_eq!(outcome, "resource-lost;resource-lost");
        assert_eq!(inserted_ids(&pool, &table).await?, expected_ids);

        // A fresh call proves that the typed failures left the agent usable and lets the
        // preceding invocation settle before the oplog checks and the reconstruction.
        executor
            .invoke_and_await_agent(&component, &agent, "check", data_value!())
            .await?;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogShape::of(&oplog).assert_settled();
        for suffix in [
            "db-result-stream::get-next",
            "db-result-stream::get-columns",
        ] {
            let starts = starts_of(&oplog, suffix);
            assert_eq!(starts.len(), 1, "{scenario}: {suffix} records its Start");
            assert!(
                has_end(&oplog, starts[0]),
                "{scenario}: {suffix} records its End"
            );
        }

        let executor = executor.restart(Teardown::Drop).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "check", data_value!())
            .await?;
        assert_eq!(inserted_ids(&pool, &table).await?, expected_ids);
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        OplogShape::of(&oplog).assert_settled();
        sqlx::query(&format!("DROP TABLE {table}"))
            .execute(&pool)
            .await?;
    }
    Ok(())
}

/// The guest drops a dispatched statement, and the executor restarts while the database still
/// runs it. Its `Start` stays without a terminal: replay parks the dropped call, as live
/// execution would have. A transaction statement's effect does not survive the transaction's
/// drop; a connection statement's effect stays unknown, and nothing observes it.
#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_dropped_statement_interrupted_by_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (scenario, suffix, transactional) in [
        ("execute-dropped-running", "db-transaction::execute", true),
        (
            "connection-dropped-running",
            "db-connection::execute",
            false,
        ),
    ] {
        let (context, executor, component, worker, agent, pool, table) =
            cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
        run_cancellation_scenario(
            &executor,
            &component,
            &agent,
            postgres.public_connection_string(),
            scenario,
            &table,
        )
        .await?;
        let running: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM pg_stat_activity WHERE query LIKE 'INSERT INTO {table}%'"
        ))
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            running, 1,
            "{scenario}: the statement still runs at the restart"
        );
        drop(executor);

        for _ in 0..2 {
            let executor = start(deps, &context).await?;
            executor
                .invoke_and_await_agent(&component, &agent, "check", data_value!())
                .await?;
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let calls = describe_calls(&oplog);
            let starts = starts_of(&oplog, suffix);
            assert_eq!(starts.len(), 1, "{scenario}\n{calls}");
            assert!(!has_end(&oplog, starts[0]), "{scenario}\n{calls}");
            assert!(!is_cancelled(&oplog, starts[0]), "{scenario}\n{calls}");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let terminals = scope_terminals(&oplog);
                assert!(
                    terminals.iter().all(|n| *n <= 1),
                    "{scenario}\n{}",
                    describe_calls(&oplog)
                );
                if terminals.len() == usize::from(transactional)
                    && terminals.iter().all(|n| *n == 1)
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{scenario}: scope terminals {terminals:?}\n{}",
                    describe_calls(&oplog)
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            drop(executor);
        }
        if transactional {
            // Let the interrupted statement finish in the database before checking it.
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(
                inserted_ids(&pool, &table).await?,
                Vec::<i32>::new(),
                "{scenario}"
            );
        }
    }
    Ok(())
}

/// A crash after the begin's admission `End` but before its transaction scope `Start`, while a
/// connection statement waits behind the begin.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_crash_before_transaction_scope_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::host_functions::HostFunctionName;

    let scenario = "begin-with-queued";
    let (_context, executor, component, worker, agent, pool, table) =
        cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
    executor.fail_next_oplog_start(
        &worker.agent_id,
        HostFunctionName::Custom("<scope:transaction>".to_string()),
    );
    run_cancellation_scenario(
        &executor,
        &component,
        &agent,
        postgres.public_connection_string(),
        scenario,
        &table,
    )
    .await?;

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let begins = starts_of(&oplog, "db-connection::begin-transaction");
    let scopes = starts_of(&oplog, "<scope:transaction>");
    assert_eq!(begins.len(), 1, "the recorded admission replays");
    assert_eq!(scopes.len(), 1, "the failed scope Start is not durable");
    assert!(has_end(&oplog, begins[0]));
    assert!(begins[0] < scopes[0]);
    assert_eq!(scope_terminals(&oplog), vec![1]);
    // Pool statements do not wait for transaction scope creation. Both writes survive.
    let queued = starts_of(&oplog, "db-connection::execute");
    let in_transaction = starts_of(&oplog, "db-transaction::execute");
    assert_eq!((queued.len(), in_transaction.len()), (1, 1));
    let calls = describe_calls(&oplog);
    assert!(has_end(&oplog, queued[0]), "{calls}");
    assert!(has_end(&oplog, in_transaction[0]), "{calls}");
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2], "{calls}");
    Ok(())
}

/// The second statement appends its `Start` before the first, then the first crashes at its
/// `End`. The independent second statement finishes before the first is repaired.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_repairs_statement_with_an_independent_completed_successor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::host_functions::HostFunctionName;
    use golem_worker_executor_test_utils::ReplayAdmissionStage;

    let scenario = "issue-order";
    let (_context, executor, component, worker, agent, pool, table) =
        cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
    let mut first_start = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        "db-connection::query",
        ReplayAdmissionStage::BeforeLiveStart,
    );
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::RdbmsPostgresDbConnectionQuery,
        true,
    );
    let invocation = run_cancellation_scenario(
        &executor,
        &component,
        &agent,
        postgres.public_connection_string(),
        scenario,
        &table,
    );
    let coordinate = async {
        tokio::time::timeout(Duration::from_secs(30), first_start.entered())
            .await
            .expect("the first statement reaches its Start");
        loop {
            executor.commit_oplog(&worker.agent_id).await?;
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            if starts_of(&oplog, "db-connection::execute")
                .first()
                .is_some_and(|start| has_end(&oplog, *start))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        first_start.release();
        tokio::time::timeout(Duration::from_secs(30), entered)
            .await
            .expect("the first statement reaches its End in time")
            .expect("the first statement reaches its End");
        release.send(()).expect("the End is still waiting");
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, coordinated) = tokio::join!(invocation, coordinate);
    coordinated?;
    let outcome = outcome?;
    tracing::info!("{scenario}: {outcome}");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let first = starts_of(&oplog, "db-connection::query");
    let second = starts_of(&oplog, "db-connection::execute");
    let calls = describe_calls(&oplog);
    assert!(
        second[0] < first[0],
        "the second statement started first: {outcome}\n{calls}"
    );
    // The first Start is held until the second Start is durable. The second statement is
    // independent and finishes while the first query sleeps in the database.
    let trap = oplog
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::Error(_)).then_some(entry.oplog_index)
        })
        .expect("the injected End failure traps");
    assert!(
        end_of(&oplog, second[0]).is_some_and(|end| end < trap),
        "the second statement completes before the trap\n{calls}"
    );
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 1, 2], "{outcome}\n{calls}");
    Ok(())
}

/// A dispatched statement is dropped, then its independent successor crashes at its `End`.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_dropped_statement_before_incomplete_successor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::host_functions::HostFunctionName;

    let scenario = "cancelled-then-incomplete";
    let (_context, executor, component, worker, agent, pool, table) =
        cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::RdbmsPostgresDbConnectionQuery,
        true,
    );
    let invocation = run_cancellation_scenario(
        &executor,
        &component,
        &agent,
        postgres.public_connection_string(),
        scenario,
        &table,
    );
    let crash = async {
        tokio::time::timeout(Duration::from_secs(30), entered)
            .await
            .expect("the successor reaches its End in time")
            .expect("the successor reaches its End");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            executor.commit_oplog(&worker.agent_id).await?;
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let insert = statement_start(&oplog, "db-connection::execute", "INSERT INTO")?;
            if has_end(&oplog, insert) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the insert records its End"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        release.send(()).expect("the End is still waiting");
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, crash) = tokio::join!(invocation, crash);
    crash?;
    let outcome = outcome?;
    tracing::info!("{scenario}: {outcome}");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let calls = describe_calls(&oplog);
    let insert = statement_start(&oplog, "db-connection::execute", "INSERT INTO")?;
    assert!(
        !is_cancelled(&oplog, insert),
        "the dispatched insert is not cancelled\n{calls}"
    );
    assert!(has_end(&oplog, insert), "{calls}");
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 2], "{outcome}\n{calls}");
    Ok(())
}

/// A transaction commits after its child's SQL completes but before the child's End append
/// fails. Reconstruction repairs the child with typed loss under its original Start, after
/// the parent's End. Neither recovery nor an additional restart repeats the SQL effect.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_transaction_end_precedes_incomplete_child_repair(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    let scenario = "transaction-end-before-child-repair";
    let (context, executor, component, worker, agent, pool, table) =
        cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
    let mut lock = pool.begin().await?;
    sqlx::query(&format!(
        "SELECT pg_advisory_xact_lock(hashtext('{table}'))"
    ))
    .execute(&mut *lock)
    .await?;
    let gate: PromiseId = executor
        .invoke_and_await_agent(&component, &agent, "create_gate", data_value!())
        .await?
        .into_typed()?;
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let input = data_value!(
            postgres.public_connection_string(),
            table.clone(),
            gate.clone()
        );
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_transaction_commit_before_child_completion",
                    input,
                )
                .await
        })
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while starts_of(
        &executor.get_oplog(&worker, OplogIndex::INITIAL).await?,
        "db-transaction::execute",
    )
    .len()
        < 2
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the waiting statement starts"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let child = starts_of(&oplog, "db-transaction::execute")[1];
    let (child_ended, release_child) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::RdbmsPostgresDbTransactionExecute,
        child,
        true,
    );
    lock.commit().await?;
    within(
        SETTLE_TIMEOUT,
        "the dispatched statement reaches its refused End append",
        child_ended,
    )
    .await??;
    executor
        .complete_promise(&context.default_environment_id, &gate, vec![])
        .await?;
    let transaction_end = within(
        SETTLE_TIMEOUT,
        "the transaction ends before its child",
        async {
            loop {
                executor.commit_oplog(&worker.agent_id).await?;
                let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let begin = starts_of(&oplog, TRANSACTION_SCOPE)[0];
                if let Some(end) = end_of(&oplog, begin) {
                    assert!(!has_end(&oplog, child), "the child End was not accepted");
                    return Ok::<_, anyhow::Error>(end);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        },
    )
    .await??;
    release_child
        .send(())
        .expect("the child End is still waiting");
    let outcome = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await???
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok("resource-lost".to_string()));

    let check = |oplog: &[PublicOplogEntryWithIndex]| {
        let calls = describe_calls(oplog);
        let starts = starts_of(oplog, "db-transaction::execute");
        assert_eq!(starts.len(), 3, "{calls}");
        let cancelled = starts.iter().filter(|s| is_cancelled(oplog, **s)).count();
        assert_eq!(
            cancelled, 0,
            "no dispatched statement is Cancelled\n{calls}"
        );
        assert!(has_end(oplog, starts[1]), "{calls}");
        assert!(
            end_of(oplog, starts[1]).unwrap() > transaction_end,
            "{calls}"
        );
        assert_eq!(scope_terminals(oplog), vec![1], "{calls}");
    };
    check(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "check", data_value!())
        .await?;
    check(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&pool)
        .await?;
    Ok(())
}

/// Three pool statements share one connection resource. B and C finish while A is blocked;
/// dropping B's future does not undo its already dispatched database effect. Its host
/// completion may already have reached the guest before the Rust future is dropped.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_dropped_pool_statement_does_not_wait_for_its_sibling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    let scenario = "cancelled-connection-statement";
    let (context, executor, component, worker, agent, pool, table) =
        cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
    let mut lock = pool.begin().await?;
    sqlx::query(&format!(
        "SELECT pg_advisory_xact_lock(hashtext('{table}'))"
    ))
    .execute(&mut *lock)
    .await?;
    let gate: PromiseId = executor
        .invoke_and_await_agent(&component, &agent, "create_gate", data_value!())
        .await?
        .into_typed()?;
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let input = data_value!(
            postgres.public_connection_string(),
            table.clone(),
            gate.clone()
        );
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_cancelled_connection_statement",
                    input,
                )
                .await
        })
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let dropped = loop {
        executor.commit_oplog(&worker.agent_id).await?;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        if starts_of(&oplog, "db-connection::execute").len() == 3 {
            break statement_start(&oplog, "db-connection::execute", "VALUES (2)")?;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the three statements start\n{}",
            describe_calls(&oplog)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let mut ids = inserted_ids(&pool, &table).await?;
        ids.sort_unstable();
        if ids == vec![2, 3] {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "B and C finish while A is blocked: {ids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    executor
        .complete_promise(&context.default_environment_id, &gate, vec![])
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        executor.commit_oplog(&worker.agent_id).await?;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let logged = oplog.iter().any(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Log(log)
                if log.message.contains("dropped the waiting statement"))
        });
        if logged {
            assert!(
                !is_cancelled(&oplog, dropped),
                "a dispatched statement is not cancelled\n{}",
                describe_calls(&oplog)
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the guest drops the waiting statement"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !invocation.is_finished(),
        "A still waits on the database lock"
    );
    lock.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await???
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok(String::new()));

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "check", data_value!())
        .await?;
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![2, 3], "replay repeats neither effect");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(has_end(&oplog, dropped), "{}", describe_calls(&oplog));
    let consumption_markers = oplog
        .iter()
        .filter(|entry| match &entry.entry {
            PublicOplogEntry::CompletionDelivered(delivered) => delivered.start_index == dropped,
            PublicOplogEntry::CompletionDiscarded(discarded) => discarded.start_index == dropped,
            _ => false,
        })
        .count();
    assert_eq!(consumption_markers, 1, "{}", describe_calls(&oplog));
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&pool)
        .await?;
    Ok(())
}

/// A statement issued behind a native cursor executes once the cursor is released. Dropping
/// its pending completion at a gated End preserves its effect and later replay.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_dropped_statement_behind_stream_completes_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    let scenario = "cancelled-statement-behind-stream";
    let (context, executor, component, worker, agent, pool, table) =
        cancellation_fixture(last_unique_id, deps, postgres, host_api_tests, scenario).await?;
    let mut lock = pool.begin().await?;
    sqlx::query(&format!(
        "SELECT pg_advisory_xact_lock(hashtext('{table}'))"
    ))
    .execute(&mut *lock)
    .await?;
    let gate: PromiseId = executor
        .invoke_and_await_agent(&component, &agent, "create_gate", data_value!())
        .await?
        .into_typed()?;
    let drop_statement: PromiseId = executor
        .invoke_and_await_agent(&component, &agent, "create_gate", data_value!())
        .await?
        .into_typed()?;
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let input = data_value!(
            postgres.public_connection_string(),
            table.clone(),
            gate.clone(),
            drop_statement.clone()
        );
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "postgres_cancelled_statement_behind_stream",
                    input,
                )
                .await
        })
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let executes = loop {
        executor.commit_oplog(&worker.agent_id).await?;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let executes = starts_of(&oplog, "db-transaction::execute");
        if executes.len() == 2 {
            break executes;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cursor and waiting statement start\n{}",
            describe_calls(&oplog)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let dropped = executes[1];
    let (child_ended, release_child) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::RdbmsPostgresDbTransactionExecute,
        dropped,
        false,
    );
    executor
        .complete_promise(&context.default_environment_id, &gate, vec![])
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the insert executes after cursor release",
        child_ended,
    )
    .await??;
    executor
        .complete_promise(&context.default_environment_id, &drop_statement, vec![])
        .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
             AND query LIKE $1 AND pid <> pg_backend_pid()",
        )
        .bind(format!("%SELECT 3%{table}%"))
        .fetch_one(&pool)
        .await?;
        if waiting > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the next statement waits in the database"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let next = starts_of(&oplog, "db-transaction::execute")[2];
    assert!(
        !is_cancelled(&oplog, dropped) && !has_end(&oplog, next),
        "the dispatched call is not cancelled while its sibling waits\n{}",
        describe_calls(&oplog)
    );
    release_child.send(()).expect("the child End is waiting");
    lock.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await???
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok(String::new()));
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3]);

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "check", data_value!())
        .await?;
    let mut ids = inserted_ids(&pool, &table).await?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3], "replay repeats no effect");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let cancelled = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == dropped))
        .count();
    assert!(
        cancelled == 0
            && has_end(&oplog, dropped)
            && is_discarded(&oplog, dropped)
            && has_end(&oplog, next),
        "{}",
        describe_calls(&oplog)
    );
    assert_eq!(
        scope_terminals(&oplog),
        vec![1],
        "{}",
        describe_calls(&oplog)
    );
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&pool)
        .await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_rollback_recovery_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("RolledBackRemoteTransaction", 1),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_rollback_recovery_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("RolledBackRemoteTransaction", 2),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_pre_rollback_recovery_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 1),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_pre_rollback_recovery_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 2),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_and_tx_status_not_found_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusNotFound",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await
}

/// Fails the oplog write of the `End` of the host call `function` after its database effect, so
/// the call is incomplete when the agent is reconstructed. The guest must see a typed loss, and
/// the effect must not run again.
async fn incomplete_call_reports_typed_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    host_api_tests: &PrecompiledComponent,
    suffix: &str,
    function: HostFunctionName,
    transactional: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .grant(
            "RelationalDatabases",
            [
                parse_polymorphic_permission("rdbms(?env) @ * : unanalyzed : database(postgres)")
                    .unwrap(),
            ],
        )
        .store()
        .await?;
    let address = postgres.public_connection_string();
    let pool = PgPool::connect(&address).await?;
    let sequence = format!("recovery_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SEQUENCE {sequence}"))
        .execute(&pool)
        .await?;
    let agents =
        start_rdbms_agents::<PostgresType>(&executor, &component, &address, suffix, 1).await?;
    let agent = &agents[0];
    let (entered, release) =
        executor.gate_next_oplog_function_end(&agent.worker_id.agent_id, function, true);
    let statement = format!("SELECT nextval('{sequence}')");
    let test = RdbmsTest::new(
        vec![
            StatementTest::query(statement.clone(), vec![], false),
            if transactional {
                StatementTest::execute(statement, vec![], false)
            } else {
                StatementTest::query_stream(statement, vec![], false)
            },
        ],
        transactional.then_some(TransactionEnd::Commit),
    );

    let invocation = agent.run::<PostgresType>(&executor, &component, &test);
    let fail_after_effect = async {
        entered
            .await
            .expect("target database effect must reach its End");
        release.send(()).expect("target End must still be waiting");
    };
    let (result, ()) = tokio::join!(invocation, fail_after_effect);

    // The guest formats the RDBMS error as text.
    assert!(
        rdbms_result(result?)
            .expect_err("the incomplete call reports a typed loss")
            .contains("ResourceLost")
    );
    // Sequences are not rolled back with the transaction. Both the completed query and
    // the incomplete call must execute once, even though the runtime was reconstructed.
    let count: i64 = sqlx::query_scalar(&format!("SELECT last_value FROM {sequence}"))
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 2);
    sqlx::query(&format!("DROP SEQUENCE {sequence}"))
        .execute(&pool)
        .await?;
    Ok(())
}

#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_incomplete_statement_reports_typed_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    incomplete_call_reports_typed_loss(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        "statement",
        HostFunctionName::RdbmsPostgresDbTransactionExecute,
        true,
    )
    .await
}

#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_incomplete_stream_reports_typed_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    incomplete_call_reports_typed_loss(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        "stream",
        HostFunctionName::RdbmsPostgresDbResultStreamGetNext,
        false,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_crud(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    crud_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_idempotency(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    idempotency_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_select1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    select1_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        1,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_recovery_fail_begin(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("BeginRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_recovery_fail_committed_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_recovery_fail_committed_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 2),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_recovery_status_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusError",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_recovery_status_in_progress(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusInProgress",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_pre_commit_recovery_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_pre_commit_recovery_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 2),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_rollback_recovery_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("RolledBackRemoteTransaction", 1),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_rollback_recovery_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("RolledBackRemoteTransaction", 2),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_pre_rollback_recovery_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 1),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_pre_rollback_recovery_twice(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 2),
        TransactionEnd::Rollback,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_and_tx_status_not_found_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    transaction_recovery_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusNotFound",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_transaction_repo_create_table_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let admin_pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&mysql.public_connection_string())
        .await?;
    sqlx::query("CREATE USER 'global_reader'@'%' IDENTIFIED BY 'SomeSecurePass!'")
        .execute(&admin_pool)
        .await?;
    sqlx::query("GRANT SELECT ON *.* TO 'global_reader'@'%'")
        .execute(&admin_pool)
        .await?;
    let db_address = mysql.public_connection_string_with_user("global_reader", "SomeSecurePass!");
    let agents = start_rdbms_agents::<MysqlType>(&executor, &component, &db_address, "", 1).await?;

    let result = agents[0]
        .run::<MysqlType>(
            &executor,
            &component,
            &RdbmsTest::new(
                vec![StatementTest::execute("SELECT 1".to_string(), vec![], true)],
                None,
            ),
        )
        .await?;

    // The guest formats the RDBMS error as text.
    let error = rdbms_result(result).expect_err("a read-only user cannot create the table");
    assert!(error.contains("There was a problem to create 'golem_transactions' table"));

    Ok(())
}
