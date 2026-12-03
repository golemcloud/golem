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

//! The Go SDK's Postgres and MySQL wrappers against real databases: committed
//! and rolled-back transactions, Query and QueryStream agreeing, a classified
//! error, and recorded statements replaying after a crash instead of running
//! again. Mirrors `rdbms::rdbms_postgres_crud`.

use super::go_agent;
use crate::Tracing;
use golem_common::data_value;
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
};
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, test_dep, timeout};
use uuid::Uuid;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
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

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn go_postgres_transactions_queries_and_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    postgres: &DockerPostgresRdb,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    transactions_queries_and_replay(
        last_unique_id,
        deps,
        agent_sdk_go,
        "PgAgent",
        postgres.public_connection_string(),
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn go_mysql_transactions_queries_and_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    mysql: &DockerMysqlRdb,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    transactions_queries_and_replay(
        last_unique_id,
        deps,
        agent_sdk_go,
        "MySQLAgent",
        mysql.public_connection_string(),
    )
    .await
}

async fn transactions_queries_and_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_go: &PrecompiledComponent,
    agent_type: &str,
    address: String,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let db = go_agent(&test, agent_type, "go-rdbms-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;
    let table = "go_sdk_users";

    executor
        .invoke_and_await_agent(
            &component,
            &db.key,
            "create",
            data_value!(address.clone(), table),
        )
        .await?;
    let mut affected = Vec::new();
    for (id, name) in [(1i64, "alice"), (2i64, "bob")] {
        affected.push(
            executor
                .invoke_and_await_typed::<u64>(
                    &component,
                    &db.key,
                    "insert",
                    data_value!(address.clone(), table, id, name),
                )
                .await?,
        );
    }
    executor
        .invoke_and_await_agent(
            &component,
            &db.key,
            "insert_rolled_back",
            data_value!(address.clone(), table, 3i64, "carol"),
        )
        .await?;
    let names = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &db.key,
            "names",
            data_value!(address.clone(), table),
        )
        .await?;
    let error_kind = executor
        .invoke_and_await_typed::<String>(
            &component,
            &db.key,
            "failing_query",
            data_value!(address.clone(), table),
        )
        .await?;

    // Replaying the inserts against the database would violate the primary key.
    executor.simulated_crash(&db.id).await?;

    let names_after_crash = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &db.key,
            "names",
            data_value!(address, table),
        )
        .await?;

    executor.check_oplog_is_queryable(&db.id).await?;
    drop(executor);

    assert_eq!(affected, vec![1, 1]);
    assert_eq!(names, vec!["alice".to_string(), "bob".to_string()]);
    assert_eq!(error_kind, "query-execution-failure");
    assert_eq!(names_after_crash, names);
    Ok(())
}
