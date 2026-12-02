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
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::{
    AgentStatus, IdempotencyKey, NamedRetryPolicy, OplogIndex, Predicate, PredicateValue,
    RetryPolicy,
};
use golem_common::schema::SchemaValue;
use golem_common::schema::schema_value::ResultValuePayload;
use golem_common::{agent_key, data_value};
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{AgentResult, TestDsl};
use golem_worker_executor::services::rdbms::RdbmsType;
use golem_worker_executor::services::rdbms::mysql::MysqlType;
use golem_worker_executor::services::rdbms::postgres::PostgresType;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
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

#[test]
#[test_r::timeout("300s")]
async fn rdbms_postgres_snapshot_changes_transaction_drop_schedule(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    use golem_worker_executor::services::golem_config::SnapshotPolicy;
    use std::sync::Arc;

    for (live_early, restored_early, incomplete, mode) in [
        (false, true, false, 0u32),
        (true, false, false, 0),
        (false, true, true, 0),
        (true, false, false, 1),
        (false, true, false, 2),
        (false, false, false, 3),
        (false, false, true, 1),
    ] {
        let context = TestContext::new(last_unique_id);
        let overrides = || TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let table = format!("drop_timing_{}", Uuid::new_v4().simple());
        let address = postgres.public_connection_string();
        let id = agent_key!(
            "TransactionDropTiming",
            address.clone(),
            table.clone(),
            live_early,
            restored_early,
            incomplete,
            mode
        );
        let worker = executor.start_agent(&component.id, id.clone()).await?;
        let promise: PromiseId = executor
            .invoke_and_await_agent(&component, &id, "prepare", data_value!())
            .await?
            .into_typed()?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(&component, &id, &key, "run", data_value!(promise.clone()))
            .await?;
        executor
            .wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(30))
            .await?;
        let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert!(
            before
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
        );
        let transaction = before
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) if start.function_name == "<scope:transaction>" => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .expect("transaction Start");
        assert_eq!(before.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == transaction)).count(), usize::from(!incomplete));
        let pool = sqlx::PgPool::connect(&address).await?;
        let count: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(count.0, 0, "an abandoned transaction must not commit");
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides()).await?;
        executor
            .complete_promise(&context.default_environment_id, &promise, vec![])
            .await?;
        if mode == 2 {
            let error = tokio::time::timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent_with_key(
                    &component,
                    &id,
                    &key,
                    "run",
                    data_value!(promise.clone()),
                ),
            )
            .await?
            .expect_err("Drop must not accept the recorded Rollback terminal");
            assert!(
                format!("{error:#}")
                    .contains("Transaction terminal does not match recorded Drop outcome"),
                "{error:#}"
            );
            let count: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await?;
            assert_eq!(count.0, 0);
            continue;
        }
        let result: (bool, u64) = tokio::time::timeout(
            Duration::from_secs(30),
            executor.invoke_and_await_agent(&component, &id, "inspect", data_value!()),
        )
        .await??
        .into_typed()?;
        assert_eq!(result, (true, 0));
        if incomplete && mode == 1 {
            let retained = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert_eq!(retained.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == transaction)).count(), 0,
                "retaining an incomplete transaction does not authorize a synthetic Drop");
            assert_eq!(
                retained
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                    .count(),
                before
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                    .count(),
                "a genuinely open transaction still excludes snapshots"
            );
            let lost: bool = executor
                .invoke_and_await_agent(&component, &id, "close_retained", data_value!())
                .await?
                .into_typed()?;
            assert!(
                lost,
                "explicit rollback must retain nonresumable loss semantics"
            );
            executor
                .invoke_and_await_agent(&component, &id, "inspect", data_value!())
                .await?;
        }
        crate::hot_update::wait_for_snapshot_after(
            &executor,
            &worker,
            before.last().unwrap().oplog_index,
        )
        .await?;
        let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert!(
            after
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                .count()
                > before
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                    .count(),
            "a reconstructed transaction must not prevent the next snapshot, even without a destructor"
        );
        assert_eq!(after.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == transaction)).count(), 1,
            "replay must consume the recorded Drop or repair an absent terminal exactly once");
        let count: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(count.0, 0, "replay must not commit the abandoned write");
    }
    Ok(())
}

#[repr(u8)]
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum StatementAction {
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
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum TransactionEnd {
    Commit,
    Rollback,
    // no transaction end action, drop of transaction resource should do rollback
    None,
}

#[derive(Debug, Clone)]
struct StatementTest {
    pub action: StatementAction,
    pub statement: String,
    pub params: Vec<String>,
    pub sleep: Option<u64>,
    pub expected: Option<bool>,
}

impl StatementTest {
    fn execute_test(statement: String, params: Vec<String>, expected: Option<u64>) -> Self {
        Self {
            action: StatementAction::Execute,
            statement,
            params,
            sleep: None,
            expected: expected.map(|_| true),
        }
    }

    fn query_test(statement: String, params: Vec<String>, expected: Option<bool>) -> Self {
        Self {
            action: StatementAction::Query,
            statement,
            params,
            sleep: None,
            expected,
        }
    }

    fn query_stream_test(statement: String, params: Vec<String>, expected: Option<bool>) -> Self {
        Self {
            action: StatementAction::QueryStream,
            statement,
            params,
            sleep: None,
            expected,
        }
    }

    fn with_action(&self, action: StatementAction) -> Self {
        Self {
            action,
            ..self.clone()
        }
    }

    fn with_expected(&self, expected: Option<bool>) -> Self {
        Self {
            expected,
            ..self.clone()
        }
    }
}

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
        for s in &self.statements {
            if s.expected.is_some() {
                return true;
            }
        }
        false
    }
}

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

    fn fails_before_commit(&self) -> bool {
        matches!(self, Self::OplogAdd(entry, _) if entry == "PreCommitRemoteTransaction")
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

#[test]
#[tracing::instrument]
async fn rdbms_postgres_crud(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let db_address = postgres.public_connection_string();

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let workers_1 =
        start_workers::<PostgresType>(&executor, &component, &db_address, "", 1).await?;

    let workers_3 =
        start_workers::<PostgresType>(&executor, &component, &db_address, "", 3).await?;

    let table_name = "test_users";

    let count = 60;

    let mut insert_tests: Vec<StatementTest> = Vec::with_capacity(count + 1);

    insert_tests.push(StatementTest::execute_test(
        postgres_create_table_statement(table_name),
        vec![],
        None,
    ));

    let expected_values: Vec<(Uuid, String, String)> = postgres_get_values(count);
    insert_tests.append(&mut postgres_insert_statements(
        table_name,
        expected_values.clone(),
        Some(1),
    ));

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(insert_tests, Some(TransactionEnd::Commit)),
    )
    .await?;

    let select_test1 =
        StatementTest::query_stream_test(postgres_select_statement(table_name), vec![], Some(true));

    let select_test2 = StatementTest::query_test(
        "SELECT user_id, name, tags FROM test_users WHERE user_id = $1::uuid ORDER BY created_on ASC".to_string(),
        vec![expected_values[0].0.to_string()],
        Some(true),
    );

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_3.clone(),
        RdbmsTest::new(
            vec![select_test1.clone(), select_test2],
            Some(TransactionEnd::Commit),
        ),
    )
    .await?;

    let delete = StatementTest::execute_test("DELETE FROM test_users".to_string(), vec![], None);

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::Rollback)),
    )
    .await?;

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::None)),
    )
    .await?;

    let select_test = select_test1.with_action(StatementAction::Query);

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_3.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    let select_test = select_test.with_expected(Some(true));

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    let worker_id = workers_1[0].0.clone();
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    let worker_ids_1: Vec<OwnedAgentId> = workers_1.iter().map(|(w, _)| w.clone()).collect();
    let worker_ids_3: Vec<OwnedAgentId> = workers_3.iter().map(|(w, _)| w.clone()).collect();

    workers_interrupt_test(&executor, worker_ids_1.clone()).await?;
    workers_interrupt_test(&executor, worker_ids_3.clone()).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    rdbms_workers_test::<PostgresType>(
        &executor,
        &component,
        workers_3.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    Ok(())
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
    let db_address = postgres.public_connection_string();

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let workers = start_workers::<PostgresType>(&executor, &component, &db_address, "", 1).await?;

    let (worker_id, agent_id) = workers[0].clone();

    let table_name = "test_users_idem";

    let count = 10;

    let mut insert_tests: Vec<StatementTest> = Vec::with_capacity(count + 1);

    insert_tests.push(StatementTest::execute_test(
        postgres_create_table_statement(table_name),
        vec![],
        None,
    ));

    let expected_values: Vec<(Uuid, String, String)> = postgres_get_values(count);
    insert_tests.append(&mut postgres_insert_statements(
        table_name,
        expected_values.clone(),
        Some(1),
    ));

    let test = RdbmsTest::new(insert_tests, Some(TransactionEnd::Commit));

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    let result2 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    assert_eq!(result2, result1);

    let select_tests = postgres_select_statements(table_name, expected_values);

    let test = RdbmsTest::new(select_tests.clone(), None);

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    let result2 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    assert_eq!(result2, result1);

    let delete =
        StatementTest::execute_test("DELETE FROM test_users_idem".to_string(), vec![], None);

    let test = RdbmsTest::new(
        [select_tests, vec![delete]].concat(),
        Some(TransactionEnd::Commit),
    );

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    let result2 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    assert_eq!(result2, result1);

    drop(executor);
    let executor = start(deps, &context).await?;

    let select_tests = postgres_select_statements(table_name, vec![]);
    let test = RdbmsTest::new(select_tests.clone(), None);

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    Ok(())
}

/// Runs the recovery scenario without and with a sibling connection whose statements run
/// concurrently with the statements of the transaction.
async fn postgres_transaction_recovery_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    host_api_tests: &PrecompiledComponent,
    fail_on: TransactionFailOn,
    transaction_end: TransactionEnd,
) -> anyhow::Result<()> {
    for sibling in [false, true] {
        postgres_transaction_recovery_run(
            last_unique_id,
            deps,
            postgres,
            host_api_tests,
            fail_on.clone(),
            transaction_end,
            sibling,
        )
        .await?;
    }
    Ok(())
}

async fn postgres_transaction_recovery_run(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    host_api_tests: &PrecompiledComponent,
    fail_on: TransactionFailOn,
    transaction_end: TransactionEnd,
    sibling: bool,
) -> anyhow::Result<()> {
    let db_address = postgres.public_connection_string();
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let workers = start_workers::<PostgresType>(
        &executor,
        &component,
        &db_address,
        format!(
            "-{}{}",
            fail_on.name(),
            if sibling { "-sibling" } else { "" }
        )
        .as_str(),
        1,
    )
    .await?;

    let (worker_id, agent_id) = workers[0].clone();

    let table_name = format!(
        "test_users_{}",
        Uuid::new_v4().to_string().replace("-", "_")
    );

    let create_test = RdbmsTest::new(
        vec![StatementTest::execute_test(
            postgres_create_table_statement(&table_name),
            vec![],
            None,
        )],
        None,
    );

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        create_test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), create_test.clone());

    let count = 3;

    let expected_values: Vec<(Uuid, String, String)> = postgres_get_values(count);

    let insert_test = RdbmsTest::new(
        postgres_insert_statements(&table_name, expected_values.clone(), None),
        Some(transaction_end),
    );

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        insert_test.clone(),
    )
    .await?;

    if fail_on.loses_transaction() {
        assert!(
            get_test_result_error(result1).contains("transaction was lost during reconstruction")
        );
    } else {
        check_test_result(&worker_id, result1.clone(), insert_test.clone());
    }

    let select_test = if transaction_end == TransactionEnd::Commit && !fail_on.fails_before_commit()
    {
        RdbmsTest::new(
            postgres_select_statements(&table_name, expected_values),
            None,
        )
    } else {
        RdbmsTest::new(postgres_select_statements(&table_name, vec![]), None)
    };

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        select_test.clone(),
    )
    .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    check_test_result(&worker_id, result1.clone(), select_test.clone());

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    let worker_ids: Vec<OwnedAgentId> = workers.iter().map(|(w, _)| w.clone()).collect();
    workers_interrupt_test(&executor, worker_ids).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        select_test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), select_test.clone());

    let delete = StatementTest::execute_test(format!("DELETE FROM {table_name}"), vec![], None);

    let test = RdbmsTest::new(vec![delete], None);

    let result1 = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    Ok(())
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
            retry_policies: Some(vec![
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
            ]),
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
    let workers = start_workers::<PostgresType>(
        &executor,
        &component,
        &postgres.public_connection_string(),
        &fail_on.name(),
        1,
    )
    .await?;
    let (worker_id, agent_id) = &workers[0];
    let error = execute_worker_test::<PostgresType>(
        &executor,
        &component,
        agent_id,
        &IdempotencyKey::fresh(),
        RdbmsTest::new(
            vec![StatementTest::execute_test(
                "SELECT 1".to_string(),
                vec![],
                None,
            )],
            Some(TransactionEnd::Commit),
        ),
    )
    .await
    .expect_err("status give-up must not retry under the permissive trap policy");
    assert!(
        error
            .to_string()
            .contains("transaction status resolution exhausted")
    );
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let transaction_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == "<scope:transaction>" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the uncertain transaction must retain its Start");
    assert!(
        !oplog.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::End(end) if end.start_index == transaction_start
        )),
        "status give-up must not record a terminal transaction outcome"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_commit_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for fail_on in [
        TransactionFailOn::oplog_add("BeginRemoteTransaction", 1),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 1),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 2),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusError",
            1,
        ),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusInProgress",
            1,
        ),
    ] {
        postgres_transaction_recovery_test(
            last_unique_id,
            deps,
            postgres,
            host_api_tests,
            fail_on,
            TransactionEnd::Commit,
        )
        .await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_pre_commit_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    postgres_transaction_recovery_test(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await?;

    postgres_transaction_recovery_test(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 2),
        TransactionEnd::Commit,
    )
    .await?;

    Ok(())
}

#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_incomplete_statement_and_stream_report_typed_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::card::parse_polymorphic_permission;
    use golem_common::model::oplog::host_functions::HostFunctionName;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .update_agent_provision_config("RelationalDatabases", |config| {
            config.initial_permissions.lower_bound.positive.push(
                parse_polymorphic_permission("rdbms(?env) @ * : unanalyzed : database(postgres)")
                    .unwrap(),
            );
        })
        .store()
        .await?;
    let address = postgres.public_connection_string();
    let pool = sqlx::PgPool::connect(&address).await?;
    for (suffix, function, transactional) in [
        (
            "statement",
            HostFunctionName::RdbmsPostgresDbTransactionExecute,
            true,
        ),
        (
            "stream",
            HostFunctionName::RdbmsPostgresDbResultStreamGetNext,
            false,
        ),
    ] {
        let sequence = format!("recovery_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SEQUENCE {sequence}"))
            .execute(&pool)
            .await?;
        let workers =
            start_workers::<PostgresType>(&executor, &component, &address, suffix, 1).await?;
        let (worker, agent) = &workers[0];
        let (entered, release) =
            executor.gate_next_oplog_function_end(&worker.agent_id, function, true);
        let statement = format!("SELECT nextval('{sequence}')");
        let test = RdbmsTest::new(
            vec![
                StatementTest::query_test(statement.clone(), vec![], None),
                if transactional {
                    StatementTest::execute_test(statement, vec![], None)
                } else {
                    StatementTest::query_stream_test(statement, vec![], None)
                },
            ],
            transactional.then_some(TransactionEnd::Commit),
        );
        let key = IdempotencyKey::fresh();
        let invocation =
            execute_worker_test::<PostgresType>(&executor, &component, agent, &key, test);
        let fail_after_effect = async {
            entered
                .await
                .expect("target database effect must reach its End");
            release.send(()).expect("target End must still be waiting");
        };
        let (result, ()) = tokio::join!(invocation, fail_after_effect);
        assert!(get_test_result_error(result?).contains("ResourceLost"));
        // Sequences are not rolled back with the transaction. Both the completed query and
        // the incomplete call must execute once, even though the runtime was reconstructed.
        let count: i64 = sqlx::query_scalar(&format!("SELECT last_value FROM {sequence}"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 2);
        sqlx::query(&format!("DROP SEQUENCE {sequence}"))
            .execute(&pool)
            .await?;
    }
    Ok(())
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
    let mut workers =
        start_workers::<PostgresType>(&executor, &component, &address, scenario, 1).await?;
    let (worker, agent) = workers.remove(0);
    Ok((context, executor, component, worker, agent, pool, table))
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
    /// `completed` statements complete. The dropped one has neither an `End` nor a discarded
    /// completion; it has no `Start` either when the guest dropped it before its `Start` was
    /// appended.
    Waiting(&'static str, usize),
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
        let actual = inserted_ids(pool, table).await?;
        let statements = match dropped {
            Dispatched(suffix) => {
                let starts = starts_of(&oplog, suffix);
                let target = *starts.last().expect("the dropped statement's Start");
                assert!(
                    !is_cancelled(&oplog, target),
                    "{scenario}: a dispatched call is not cancelled"
                );
                has_end(&oplog, target) && is_discarded(&oplog, target)
            }
            Waiting(suffix, completed) => {
                let starts = starts_of(&oplog, suffix);
                let (ended, open): (Vec<&OplogIndex>, Vec<&OplogIndex>) =
                    starts.iter().partition(|start| has_end(&oplog, **start));
                assert!(
                    open.len() <= 1,
                    "{scenario}: only the dropped statement has no End"
                );
                assert!(
                    open.iter().all(|start| !is_discarded(&oplog, **start)),
                    "{scenario}: nothing was delivered to discard"
                );
                ended.len() == completed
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
            vec![],
            Waiting("db-connection::execute", 1),
        ),
        (
            "waiting-dropped-then-begin",
            vec![1],
            Waiting("db-connection::execute", 1),
        ),
        ("begin-dropped", vec![], Unchecked),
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
    // The connection statement runs after the begin's turn, and the database order of the two
    // inserts is the order of their `Start`s.
    let queued = starts_of(&oplog, "db-connection::execute");
    let in_transaction = starts_of(&oplog, "db-transaction::execute");
    assert_eq!((queued.len(), in_transaction.len()), (1, 1));
    let calls = describe_calls(&oplog);
    let queued_end = end_of(&oplog, queued[0]).expect("the queued statement completes");
    let in_transaction_end =
        end_of(&oplog, in_transaction[0]).expect("the transaction statement completes");
    assert!(
        scopes[0] < queued_end,
        "the queued statement waits for the scope\n{calls}"
    );
    let expected = if queued_end < in_transaction_end {
        vec![1, 2]
    } else {
        vec![2, 1]
    };
    assert_eq!(inserted_ids(&pool, &table).await?, expected, "{calls}");
    Ok(())
}

/// The second statement appends its `Start` before the first, then the first crashes at its
/// `End`. Recovery resolves the statements in issue order, not in `Start` order.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_repairs_statements_in_issue_order(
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
            if !starts_of(&oplog, "db-connection::execute").is_empty() {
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
    // The failed `End` keeps the lane closed: the second statement completes only after the
    // trap, behind the repaired first one.
    let trap = oplog
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::Error(_)).then_some(entry.oplog_index)
        })
        .expect("the injected End failure traps");
    assert!(
        end_of(&oplog, second[0]).is_some_and(|end| end > trap),
        "the second statement has no End before the trap\n{calls}"
    );
    // The incomplete first statement runs again, as an incomplete connection statement always
    // does, and only then does the second one run.
    assert_eq!(
        inserted_ids(&pool, &table).await?,
        vec![1, 1, 2],
        "{outcome}\n{calls}"
    );
    Ok(())
}

/// A waiting statement recorded as `Cancelled`, then its successor crashes at its `End`.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_cancelled_statement_before_incomplete_successor(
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
        release.send(()).expect("the End is still waiting");
    };
    let (outcome, ()) = tokio::join!(invocation, crash);
    let outcome = outcome?;
    tracing::info!("{scenario}: {outcome}");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let calls = describe_calls(&oplog);
    let executes = starts_of(&oplog, "db-connection::execute");
    assert_eq!(
        executes.len(),
        2,
        "the slow statement and the cancelled insert\n{calls}"
    );
    assert!(
        is_cancelled(&oplog, executes[1]),
        "the waiting insert is recorded as Cancelled\n{calls}"
    );
    assert!(!has_end(&oplog, executes[1]), "{calls}");
    // The incomplete successor runs again, after the cancelled insert released its place.
    assert_eq!(
        inserted_ids(&pool, &table).await?,
        vec![2, 2],
        "{outcome}\n{calls}"
    );
    Ok(())
}

/// A transaction statement waits behind a statement that blocks on an advisory lock the test
/// holds. The guest drops it after its `Start` is appended, so it is recorded as `Cancelled`
/// and never reaches the database. The commit succeeds, and replay after a real restart accepts
/// the cancelled child of the transaction.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_cancelled_transaction_statement_then_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    let scenario = "cancelled-transaction-statement";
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
                    "postgres_cancelled_transaction_statement",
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
    executor
        .complete_promise(&context.default_environment_id, &gate, vec![])
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        // The worker waits on its blocked statement, so nothing else commits the oplog buffer.
        executor.commit_oplog(&worker.agent_id).await?;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let starts = starts_of(&oplog, "db-transaction::execute");
        if is_cancelled(&oplog, starts[1]) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dropped statement is cancelled\n{}",
            describe_calls(&oplog)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    lock.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await???
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok(String::new()));

    let check = |oplog: &[PublicOplogEntryWithIndex]| {
        let calls = describe_calls(oplog);
        let starts = starts_of(oplog, "db-transaction::execute");
        assert_eq!(starts.len(), 3, "{calls}");
        let cancelled = starts.iter().filter(|s| is_cancelled(oplog, **s)).count();
        assert_eq!(cancelled, 1, "exactly one Cancelled\n{calls}");
        assert!(is_cancelled(oplog, starts[1]), "{calls}");
        assert!(!has_end(oplog, starts[1]), "{calls}");
        assert_eq!(scope_terminals(oplog), vec![1], "{calls}");
    };
    check(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);
    assert_eq!(inserted_ids(&pool, &table).await?, vec![1]);

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "check", data_value!())
        .await?;
    check(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);
    assert_eq!(inserted_ids(&pool, &table).await?, vec![1]);
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&pool)
        .await?;
    Ok(())
}

/// Three connection statements: A blocks on an advisory lock the test holds, B and C wait
/// behind it. The guest drops B and makes no other durable call, so B's `Cancelled` stays queued
/// until A's terminal records it: by the time C's `End` is appended, the committed oplog holds
/// `Cancelled(B)`. After a restart, replay never runs B.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_cancelled_statement_is_durable_before_the_next_effect(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    use golem_common::model::oplog::host_functions::HostFunctionName;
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
    let executes = loop {
        executor.commit_oplog(&worker.agent_id).await?;
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let executes = starts_of(&oplog, "db-connection::execute");
        if executes.len() == 3 {
            break executes;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the three statements start\n{}",
            describe_calls(&oplog)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (dropped, next) = (executes[1], executes[2]);
    let (entered, release) = executor.gate_oplog_function_end_at(
        &worker.agent_id,
        HostFunctionName::RdbmsPostgresDbConnectionExecute,
        next,
        false,
    );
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
                "the Cancelled stays queued while A holds the turn\n{}",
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
    lock.commit().await?;

    tokio::time::timeout(Duration::from_secs(30), entered)
        .await
        .expect("the next statement reaches its End in time")
        .expect("the next statement reaches its End");
    assert_eq!(inserted_ids(&pool, &table).await?, vec![3]);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        is_cancelled(&oplog, dropped),
        "Cancelled is committed before the next statement's End is appended\n{}",
        describe_calls(&oplog)
    );
    release.send(()).expect("the End is still waiting");
    let outcome = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await???
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok(String::new()));

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "check", data_value!())
        .await?;
    assert_eq!(inserted_ids(&pool, &table).await?, vec![3], "B never runs");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(!has_end(&oplog, dropped), "{}", describe_calls(&oplog));
    sqlx::query(&format!("DROP TABLE {table}"))
        .execute(&pool)
        .await?;
    Ok(())
}

/// A transaction's result stream holds the turn; B and C wait behind it. The guest drops B and
/// then the stream, which gives the turn up without recording anything, so only C can make B's
/// queued `Cancelled` durable. C does that at its turn: while C waits in the database for an
/// advisory lock the test holds, the committed oplog already holds `Cancelled(B)`. After a
/// restart, replay never runs B.
#[test]
#[test_r::timeout("120s")]
async fn rdbms_postgres_cancelled_statement_behind_stream_is_durable_before_the_next_effect(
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
        if executes.len() == 3 {
            break executes;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the three transaction statements start\n{}",
            describe_calls(&oplog)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (dropped, next) = (executes[1], executes[2]);
    executor
        .complete_promise(&context.default_environment_id, &gate, vec![])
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
    assert!(
        is_cancelled(&oplog, dropped) && !has_end(&oplog, next),
        "Cancelled is committed before the next statement takes effect\n{}",
        describe_calls(&oplog)
    );
    lock.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await???
        .into_typed::<Result<String, String>>()?;
    assert_eq!(outcome, Ok(String::new()));
    assert_eq!(inserted_ids(&pool, &table).await?, vec![1, 3]);

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "check", data_value!())
        .await?;
    assert_eq!(
        inserted_ids(&pool, &table).await?,
        vec![1, 3],
        "B never runs"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let cancelled = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == dropped))
        .count();
    assert!(
        cancelled == 1 && !has_end(&oplog, dropped) && has_end(&oplog, next),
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
async fn rdbms_postgres_rollback_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for fail_count in 1..=2 {
        postgres_transaction_recovery_test(
            last_unique_id,
            deps,
            postgres,
            host_api_tests,
            TransactionFailOn::oplog_add("RolledBackRemoteTransaction", fail_count),
            TransactionEnd::Rollback,
        )
        .await?;
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_postgres_pre_rollback_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    postgres_transaction_recovery_test(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 1),
        TransactionEnd::Rollback,
    )
    .await?;

    postgres_transaction_recovery_test(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 2),
        TransactionEnd::Rollback,
    )
    .await?;

    Ok(())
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
    postgres_transaction_recovery_test(
        last_unique_id,
        deps,
        postgres,
        host_api_tests,
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusNotFound",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await?;

    Ok(())
}

fn postgres_create_table_statement(table_name: &str) -> String {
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

fn postgres_insert_statement(table_name: &str) -> String {
    format!(
        r#"
         INSERT INTO {table_name}
            (user_id, name, tags)
            VALUES
            ($1::uuid, $2, $3)
        "#
    )
}

fn postgres_select_statement(table_name: &str) -> String {
    format!("SELECT user_id, name, tags FROM {table_name} ORDER BY created_on ASC")
}

fn postgres_get_values(count: usize) -> Vec<(Uuid, String, String)> {
    let mut values: Vec<(Uuid, String, String)> = Vec::with_capacity(count);

    for i in 0..count {
        let user_id = Uuid::new_v4();
        let name = format!("name-{}", Uuid::new_v4());
        let vs: Vec<String> = (0..5).map(|v| format!("tag-{v}-{i}")).collect();
        let tags = format!("[{}]", vs.join(", "));

        values.push((user_id, name, tags));
    }
    values
}

fn postgres_insert_statements(
    table_name: &str,
    values: Vec<(Uuid, String, String)>,
    expected: Option<u64>,
) -> Vec<StatementTest> {
    let mut insert_tests: Vec<StatementTest> = Vec::with_capacity(values.len());
    for (user_id, name, tags) in values {
        let params: Vec<String> = vec![user_id.to_string(), name, tags];

        insert_tests.push(StatementTest::execute_test(
            postgres_insert_statement(table_name),
            params.clone(),
            expected,
        ));
    }
    insert_tests
}

fn postgres_select_statements(
    table_name: &str,
    _expected_values: Vec<(Uuid, String, String)>,
) -> Vec<StatementTest> {
    let select_test1 =
        StatementTest::query_stream_test(postgres_select_statement(table_name), vec![], Some(true));
    let select_test2 =
        StatementTest::query_test(postgres_select_statement(table_name), vec![], Some(true));

    vec![select_test1, select_test2]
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
    let test1 = StatementTest::execute_test("SELECT 1".to_string(), vec![], Some(1));

    let test2 = StatementTest::query_test("SELECT 1".to_string(), vec![], Some(true));

    rdbms_component_test::<PostgresType>(
        last_unique_id,
        deps,
        host_api_tests,
        &postgres.public_connection_string(),
        RdbmsTest::new(vec![test1, test2], None),
        3,
    )
    .await?;

    Ok(())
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
    let db_address = mysql.public_connection_string();

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let workers_1 = start_workers::<MysqlType>(&executor, &component, &db_address, "", 1).await?;

    let workers_3 = start_workers::<MysqlType>(&executor, &component, &db_address, "", 3).await?;

    let table_name = "test_users";

    let count = 60;

    let mut insert_tests: Vec<StatementTest> = Vec::with_capacity(count + 1);

    insert_tests.push(StatementTest::execute_test(
        mysql_create_table_statement(table_name),
        vec![],
        None,
    ));

    let expected_values: Vec<(String, String)> = mysql_get_values(count);

    insert_tests.append(&mut mysql_insert_statements(
        table_name,
        expected_values.clone(),
        Some(1),
    ));

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(insert_tests, Some(TransactionEnd::Commit)),
    )
    .await?;

    let select_test1 =
        StatementTest::query_stream_test(mysql_select_statement(table_name), vec![], Some(true));

    let select_test2 = StatementTest::query_test(
        "SELECT user_id, name FROM test_users WHERE user_id = ? ORDER BY user_id ASC".to_string(),
        vec![expected_values[0].clone().0],
        Some(true),
    );

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_3.clone(),
        RdbmsTest::new(
            vec![select_test1.clone(), select_test2],
            Some(TransactionEnd::Commit),
        ),
    )
    .await?;

    let delete = StatementTest::execute_test("DELETE FROM test_users".to_string(), vec![], None);

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::Rollback)),
    )
    .await?;

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::None)),
    )
    .await?;

    let select_test = select_test1.with_action(StatementAction::Query);

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_3.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![delete.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    let select_test = select_test.with_expected(Some(true));

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    let worker_id = workers_1[0].0.clone();
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    let worker_ids_1: Vec<OwnedAgentId> = workers_1.iter().map(|(w, _)| w.clone()).collect();
    let worker_ids_3: Vec<OwnedAgentId> = workers_3.iter().map(|(w, _)| w.clone()).collect();

    workers_interrupt_test(&executor, worker_ids_1).await?;
    workers_interrupt_test(&executor, worker_ids_3).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_1.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    rdbms_workers_test::<MysqlType>(
        &executor,
        &component,
        workers_3.clone(),
        RdbmsTest::new(vec![select_test.clone()], Some(TransactionEnd::Commit)),
    )
    .await?;

    Ok(())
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
    let db_address = mysql.public_connection_string();

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let workers = start_workers::<MysqlType>(&executor, &component, &db_address, "", 1).await?;

    let (worker_id, agent_id) = workers[0].clone();

    let table_name = "test_users_idem";

    let count = 10;

    let mut insert_tests: Vec<StatementTest> = Vec::with_capacity(count + 1);

    insert_tests.push(StatementTest::execute_test(
        mysql_create_table_statement(table_name),
        vec![],
        None,
    ));

    let expected_values: Vec<(String, String)> = mysql_get_values(count);

    insert_tests.append(&mut mysql_insert_statements(
        table_name,
        expected_values.clone(),
        Some(1),
    ));

    let test = RdbmsTest::new(insert_tests, Some(TransactionEnd::Commit));

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    let result2 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    assert_eq!(result2, result1);

    let select_tests = mysql_select_statements(table_name, expected_values);
    let test = RdbmsTest::new(select_tests.clone(), None);

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    let result2 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;
    assert_eq!(result2, result1);

    let delete =
        StatementTest::execute_test("DELETE FROM test_users_idem".to_string(), vec![], None);

    let test = RdbmsTest::new(
        [select_tests, vec![delete]].concat(),
        Some(TransactionEnd::Commit),
    );

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    let result2 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    assert_eq!(result2, result1);

    drop(executor);
    let executor = start(deps, &context).await?;

    let select_tests = mysql_select_statements(table_name, vec![]);
    let test = RdbmsTest::new(select_tests.clone(), None);

    let idempotency_key = IdempotencyKey::fresh();

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &idempotency_key,
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1, test.clone());

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    Ok(())
}

/// Runs the recovery scenario without and with a sibling connection whose statements run
/// concurrently with the statements of the transaction.
async fn mysql_transaction_recovery_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    host_api_tests: &PrecompiledComponent,
    fail_on: TransactionFailOn,
    transaction_end: TransactionEnd,
) -> anyhow::Result<()> {
    for sibling in [false, true] {
        mysql_transaction_recovery_run(
            last_unique_id,
            deps,
            mysql,
            host_api_tests,
            fail_on.clone(),
            transaction_end,
            sibling,
        )
        .await?;
    }
    Ok(())
}

async fn mysql_transaction_recovery_run(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    host_api_tests: &PrecompiledComponent,
    fail_on: TransactionFailOn,
    transaction_end: TransactionEnd,
    sibling: bool,
) -> anyhow::Result<()> {
    let db_address = mysql.public_connection_string();
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let workers = start_workers::<MysqlType>(
        &executor,
        &component,
        &db_address,
        format!(
            "-{}{}",
            fail_on.name(),
            if sibling { "-sibling" } else { "" }
        )
        .as_str(),
        1,
    )
    .await?;

    let (worker_id, agent_id) = workers[0].clone();

    let table_name = format!(
        "test_users_{}",
        Uuid::new_v4().to_string().replace("-", "_")
    );

    let create_test = RdbmsTest::new(
        vec![StatementTest::execute_test(
            mysql_create_table_statement(&table_name),
            vec![],
            None,
        )],
        None,
    );

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        create_test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), create_test.clone());

    let count = 3;

    let expected_values: Vec<(String, String)> = mysql_get_values(count);

    let insert_test = RdbmsTest::new(
        mysql_insert_statements(&table_name, expected_values.clone(), None),
        Some(transaction_end),
    );

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        insert_test.clone(),
    )
    .await?;

    if fail_on.loses_transaction() {
        assert!(
            get_test_result_error(result1).contains("transaction was lost during reconstruction")
        );
    } else {
        check_test_result(&worker_id, result1.clone(), insert_test.clone());
    }

    let select_test = if transaction_end == TransactionEnd::Commit && !fail_on.fails_before_commit()
    {
        RdbmsTest::new(mysql_select_statements(&table_name, expected_values), None)
    } else {
        RdbmsTest::new(mysql_select_statements(&table_name, vec![]), None)
    };

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        select_test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), select_test.clone());

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    let worker_ids: Vec<OwnedAgentId> = workers.iter().map(|(w, _)| w.clone()).collect();
    workers_interrupt_test(&executor, worker_ids).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        select_test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), select_test.clone());

    let delete = StatementTest::execute_test(format!("DELETE FROM {table_name}"), vec![], None);

    let test = RdbmsTest::new(vec![delete], None);

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        test.clone(),
    )
    .await?;

    check_test_result(&worker_id, result1.clone(), test.clone());

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let oplog_json = serde_json::to_string(&oplog);
    assert!(oplog_json.is_ok());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_commit_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for fail_on in [
        TransactionFailOn::oplog_add("BeginRemoteTransaction", 1),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 1),
        TransactionFailOn::oplog_add("CommittedRemoteTransaction", 2),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusError",
            1,
        ),
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusInProgress",
            1,
        ),
    ] {
        mysql_transaction_recovery_test(
            last_unique_id,
            deps,
            mysql,
            host_api_tests,
            fail_on,
            TransactionEnd::Commit,
        )
        .await?;
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_pre_commit_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    mysql_transaction_recovery_test(
        last_unique_id,
        deps,
        mysql,
        host_api_tests,
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 1),
        TransactionEnd::Commit,
    )
    .await?;

    mysql_transaction_recovery_test(
        last_unique_id,
        deps,
        mysql,
        host_api_tests,
        TransactionFailOn::oplog_add("PreCommitRemoteTransaction", 2),
        TransactionEnd::Commit,
    )
    .await?;

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_rollback_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for fail_count in 1..=2 {
        mysql_transaction_recovery_test(
            last_unique_id,
            deps,
            mysql,
            host_api_tests,
            TransactionFailOn::oplog_add("RolledBackRemoteTransaction", fail_count),
            TransactionEnd::Rollback,
        )
        .await?;
    }

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rdbms_mysql_pre_rollback_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    mysql_transaction_recovery_test(
        last_unique_id,
        deps,
        mysql,
        host_api_tests,
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 1),
        TransactionEnd::Rollback,
    )
    .await?;

    mysql_transaction_recovery_test(
        last_unique_id,
        deps,
        mysql,
        host_api_tests,
        TransactionFailOn::oplog_add("PreRollbackRemoteTransaction", 2),
        TransactionEnd::Rollback,
    )
    .await?;

    Ok(())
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
    mysql_transaction_recovery_test(
        last_unique_id,
        deps,
        mysql,
        host_api_tests,
        TransactionFailOn::oplog_add_and_tx(
            "CommittedRemoteTransaction",
            1,
            "GetTransactionStatusNotFound",
            1,
        ),
        TransactionEnd::Commit,
    )
    .await?;
    Ok(())
}

fn mysql_create_table_statement(table_name: &str) -> String {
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

fn mysql_insert_statement(table_name: &str) -> String {
    format!(
        r#"
            INSERT INTO {table_name}
            (user_id, name)
            VALUES
            (?, ?)
        "#
    )
}

fn mysql_select_statement(table_name: &str) -> String {
    format!("SELECT user_id, name FROM {table_name} ORDER BY user_id ASC")
}

fn mysql_get_values(count: usize) -> Vec<(String, String)> {
    let mut values: Vec<(String, String)> = Vec::with_capacity(count);

    for i in 0..count {
        let user_id = format!("{i:03}");
        let name = format!("name-{}", Uuid::new_v4());

        values.push((user_id, name));
    }
    values
}

fn mysql_insert_statements(
    table_name: &str,
    values: Vec<(String, String)>,
    expected: Option<u64>,
) -> Vec<StatementTest> {
    let mut insert_tests: Vec<StatementTest> = Vec::with_capacity(values.len());
    for (user_id, name) in values {
        let params: Vec<String> = vec![user_id.to_string(), name];

        insert_tests.push(StatementTest::execute_test(
            mysql_insert_statement(table_name),
            params.clone(),
            expected,
        ));
    }
    insert_tests
}

fn mysql_select_statements(
    table_name: &str,
    _expected_values: Vec<(String, String)>,
) -> Vec<StatementTest> {
    let select_test1 =
        StatementTest::query_stream_test(mysql_select_statement(table_name), vec![], Some(true));
    let select_test2 =
        StatementTest::query_test(mysql_select_statement(table_name), vec![], Some(true));

    vec![select_test1, select_test2]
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
    let test1 = StatementTest::execute_test("SELECT 1".to_string(), vec![], Some(0));

    let test2 = StatementTest::query_test("SELECT 1".to_string(), vec![], Some(true));

    rdbms_component_test::<MysqlType>(
        last_unique_id,
        deps,
        host_api_tests,
        &mysql.public_connection_string(),
        RdbmsTest::new(vec![test1, test2], None),
        1,
    )
    .await?;

    Ok(())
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

    let workers = start_workers::<MysqlType>(&executor, &component, &db_address, "", 1).await?;

    let (_worker_id, agent_id) = workers[0].clone();

    let test = RdbmsTest::new(
        vec![StatementTest::execute_test(
            "SELECT 1".to_string(),
            vec![],
            Some(0),
        )],
        None,
    );

    let result1 = execute_worker_test::<MysqlType>(
        &executor,
        &component,
        &agent_id,
        &IdempotencyKey::fresh(),
        test.clone(),
    )
    .await?;

    let error = get_test_result_error(result1);

    assert!(error.contains("There was a problem to create 'golem_transactions' table"));

    Ok(())
}

async fn rdbms_component_test<T: RdbmsType>(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    db_address: &str,
    test: RdbmsTest,
    n_workers: u8,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let workers = start_workers::<T>(&executor, &component, db_address, "", n_workers).await?;

    rdbms_workers_test::<T>(&executor, &component, workers, test).await?;

    Ok(())
}

async fn rdbms_workers_test<T: RdbmsType>(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    workers: Vec<(OwnedAgentId, ParsedAgentKey)>,
    test: RdbmsTest,
) -> anyhow::Result<()> {
    let mut workers_results: HashMap<OwnedAgentId, AgentResult> = HashMap::new();

    let mut fibers = JoinSet::<anyhow::Result<(OwnedAgentId, AgentResult)>>::new();

    for (worker_id, agent_id) in workers {
        let worker_id_clone = worker_id.clone();
        let executor_clone = executor.clone();
        let test_clone = test.clone();
        let component_clone = component.clone();
        let _ = fibers.spawn(
            async move {
                let result = execute_worker_test::<T>(
                    &executor_clone,
                    &component_clone,
                    &agent_id,
                    &IdempotencyKey::fresh(),
                    test_clone,
                )
                .await?;
                Ok((worker_id_clone, result))
            }
            .in_current_span(),
        );
    }

    while let Some(res) = fibers.join_next().await {
        let (worker_id, result_execute) = res??;
        workers_results.insert(worker_id, result_execute);
    }

    for worker_id in workers_results.keys() {
        executor.check_oplog_is_queryable(worker_id).await?;
    }

    for (worker_id, result) in workers_results {
        check_test_result(&worker_id, result, test.clone());
    }

    Ok(())
}

async fn execute_worker_test<T: RdbmsType>(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    idempotency_key: &IdempotencyKey,
    test: RdbmsTest,
) -> anyhow::Result<AgentResult> {
    let db_type = T::default().to_string();

    let fn_name = test.fn_name();
    let method_name = format!("{db_type}_{fn_name}");

    let mut statements: Vec<SchemaValue> = Vec::with_capacity(test.statements.len());

    for s in test.statements {
        let params = SchemaValue::List {
            elements: s.params.into_iter().map(SchemaValue::String).collect(),
        };
        statements.push(SchemaValue::Record {
            fields: vec![
                SchemaValue::String(s.statement),
                params,
                SchemaValue::Enum {
                    case: s.action as u32,
                },
                SchemaValue::Option {
                    inner: s.sleep.map(|v| Box::new(SchemaValue::U64(v))),
                },
            ],
        });
    }

    let statements = SchemaValue::List {
        elements: statements,
    };

    let params = if let Some(te) = test.transaction_end {
        let transaction_end = SchemaValue::Enum { case: te as u32 };
        crate::raw_params(vec![statements, transaction_end])
    } else {
        crate::raw_params(vec![statements])
    };

    executor
        .invoke_and_await_agent_with_key(component, agent_id, idempotency_key, &method_name, params)
        .await
}

fn check_test_result(worker_id: &OwnedAgentId, result: AgentResult, test: RdbmsTest) {
    let fn_name = test.fn_name();

    let return_value = result
        .into_return_value()
        .expect("expected a single return value");

    match &return_value {
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(ok_value),
        }) => {
            if test.has_expected() {
                let result_str = match ok_value.as_ref() {
                    SchemaValue::String(s) => s.clone(),
                    other => panic!(
                        "result {fn_name} for worker {worker_id}: expected String, got {other:?}"
                    ),
                };
                assert!(
                    !result_str.is_empty(),
                    "result {fn_name} for worker {worker_id} is non-empty"
                );
            }
        }
        SchemaValue::Result(ResultValuePayload::Ok { value: None }) => {
            if test.has_expected() {
                panic!("result {fn_name} for worker {worker_id} is Ok(None) but expected a value");
            }
        }
        SchemaValue::Result(ResultValuePayload::Err { value: err }) => {
            panic!("result {fn_name} for worker {worker_id} is Err: {err:?}");
        }
        other => {
            panic!("result {fn_name} for worker {worker_id} unexpected: {other:?}");
        }
    }
}

fn get_test_result_error(result: AgentResult) -> String {
    let return_value = result
        .into_return_value()
        .expect("expected a single return value");

    match return_value {
        SchemaValue::Result(ResultValuePayload::Err {
            value: Some(err_value),
        }) => match *err_value {
            SchemaValue::String(s) => s,
            other => panic!("expected error String, got {other:?}"),
        },
        other => panic!("expected Result(Err(...)), got {other:?}"),
    }
}

async fn start_workers<T: RdbmsType>(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    db_address: &str,
    name_suffix: &str,
    n_workers: u8,
) -> anyhow::Result<Vec<(OwnedAgentId, ParsedAgentKey)>> {
    let mut workers: Vec<(OwnedAgentId, ParsedAgentKey)> = Vec::new();
    let db_type = T::default().to_string();

    let mut env = HashMap::new();
    let db_env_var = format!("DB_{}_URL", db_type.to_uppercase());
    env.insert(db_env_var, db_address.to_string());

    for _ in 0..n_workers {
        let worker_name = format!(
            "rdbms-service-{}-{}{}",
            db_type,
            Uuid::new_v4(),
            name_suffix
        );
        let agent_id = agent_key!("RelationalDatabases", worker_name);
        let worker_id = executor
            .start_agent_with(&component.id, agent_id.clone(), env.clone(), Vec::new())
            .await?;
        workers.push((worker_id, agent_id.clone()));
        let _result = executor
            .invoke_and_await_agent(component, &agent_id, "check", data_value!())
            .await?;
    }
    Ok(workers)
}

async fn workers_interrupt_test(
    executor: &TestWorkerExecutor,
    worker_ids: Vec<OwnedAgentId>,
) -> anyhow::Result<()> {
    let mut workers_results: HashMap<OwnedAgentId, AgentStatus> = HashMap::new();

    let mut fibers = JoinSet::<anyhow::Result<(OwnedAgentId, AgentStatus)>>::new();

    for worker_id in worker_ids {
        let worker_id_clone = worker_id.clone();
        let executor_clone = executor.clone();
        let _ = fibers.spawn(
            async move {
                executor_clone.interrupt(&worker_id_clone).await?;

                let metadata = executor_clone
                    .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(5))
                    .await?;

                let status = metadata.status;

                Ok((worker_id_clone, status))
            }
            .in_current_span(),
        );
    }

    while let Some(res) = fibers.join_next().await {
        let (worker_id, status) = res??;
        workers_results.insert(worker_id, status);
    }

    for (worker_id, status) in workers_results {
        assert_eq!(
            status,
            AgentStatus::Idle,
            "status for worker {worker_id} is Idle"
        );
    }

    Ok(())
}
