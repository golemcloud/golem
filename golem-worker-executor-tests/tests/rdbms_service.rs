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

use bigdecimal::BigDecimal;
use bit_vec::BitVec;
use golem_common::model::oplog::types::{
    Enumeration, EnumerationType, Interval, SparseVec, TimeTz, ValuesRange,
};
use golem_common::model::{AgentId, RdbmsPoolKey, TransactionId};
use golem_service_base::repo::SqlDateTime;
use golem_test_framework::components::rdb::docker_mysql::DockerMysqlRdb;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, within};
use golem_worker_executor::services::golem_config::{RdbmsConfig, RdbmsPoolConfig};
use golem_worker_executor::services::rdbms::RdbmsService;
use golem_worker_executor::services::rdbms::mysql::{MysqlType, types as mysql_types};
use golem_worker_executor::services::rdbms::postgres::types::{Composite, Range};
use golem_worker_executor::services::rdbms::postgres::{PostgresType, types as postgres_types};
use golem_worker_executor::services::rdbms::{DbResult, DbRow, RdbmsError, RdbmsTransactionStatus};
use golem_worker_executor::services::rdbms::{Rdbms, RdbmsServiceDefault, RdbmsType};
use half::vec::HalfFloatVecExt;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use mac_address::MacAddress;
use pretty_assertions::assert_eq;
use serde_json::json;
use sqlx::{Connection as _, MySqlConnection};
use std::any::{Any, TypeId};
use std::collections::{Bound, HashMap};
use std::fmt::Debug;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;
use test_r::{test, test_dep, timeout};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;
use tracing::{Instrument, info};
use uuid::Uuid;

type PgValue = postgres_types::DbValue;
type PgColumnType = postgres_types::DbColumnType;
type MysqlValue = mysql_types::DbValue;
type MysqlColumnType = mysql_types::DbColumnType;

const DATA_TYPE_ROWS: usize = 4;
const TRANSACTION_ROWS: usize = 60;

#[test_dep(scope = Shared)]
async fn postgres() -> DockerPostgresRdb {
    let unique_network_id = Uuid::new_v4().to_string();
    DockerPostgresRdb::new_with_image(&unique_network_id, false, "pgvector/pgvector", "pg14").await
}

#[test_dep(scope = Shared)]
async fn mysql() -> DockerMysqlRdb {
    let unique_network_id = Uuid::new_v4().to_string();
    DockerMysqlRdb::new(&unique_network_id).await
}

/// A server of its own, because its backup lock stalls the DDL of every other test.
#[test_dep(scope = Shared, tagged_as = "backup_lock")]
async fn mysql_backup_lock() -> DockerMysqlRdb {
    DockerMysqlRdb::new(&Uuid::new_v4().to_string()).await
}

#[test_dep(scope = Shared, tagged_as = "prepared_transaction")]
async fn postgres_prepared_transaction() -> DockerPostgresRdb {
    DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await
}

#[test_dep(scope = PerWorker)]
fn rdbms_service() -> RdbmsServiceDefault {
    RdbmsServiceDefault::new(RdbmsConfig {
        pool: RdbmsPoolConfig {
            max_connections: 100,
            ..Default::default()
        },
        ..Default::default()
    })
}

#[derive(Clone, Debug)]
enum StatementAction<T: RdbmsType> {
    Execute(ExpectedExecuteResult),
    Query(ExpectedQueryResult<T>),
    QueryStream(ExpectedQueryResult<T>),
}

#[derive(Clone, Debug)]
struct ExpectedQueryResult<T: RdbmsType> {
    expected_columns: Option<Vec<T::DbColumn>>,
    expected_rows: Option<Vec<DbRow<T::DbValue>>>,
}

impl<T: RdbmsType> ExpectedQueryResult<T> {
    fn new(
        expected_columns: Option<Vec<T::DbColumn>>,
        expected_rows: Option<Vec<DbRow<T::DbValue>>>,
    ) -> Self {
        Self {
            expected_rows,
            expected_columns,
        }
    }
}

#[derive(Clone, Debug)]
struct ExpectedExecuteResult {
    expected: Option<u64>,
}

impl ExpectedExecuteResult {
    fn new(expected: Option<u64>) -> Self {
        Self { expected }
    }
}

#[derive(Clone, Debug)]
enum StatementResult<T: RdbmsType + 'static> {
    Execute(u64),
    Query(DbResult<T>),
}

#[derive(Clone, Eq, PartialEq, Debug)]
enum TransactionEnd {
    Commit,
    Rollback,
    // no transaction end action, drop of transaction resource should do rollback
    None,
}

#[derive(Debug, Clone)]
struct StatementTest<T: RdbmsType> {
    pub action: StatementAction<T>,
    pub statement: &'static str,
    pub params: Vec<T::DbValue>,
}

impl<T: RdbmsType> StatementTest<T> {
    fn execute_test(
        statement: &'static str,
        params: Vec<T::DbValue>,
        expected: Option<u64>,
    ) -> Self {
        Self {
            action: StatementAction::Execute(ExpectedExecuteResult::new(expected)),
            statement,
            params,
        }
    }

    fn query_test(
        statement: &'static str,
        params: Vec<T::DbValue>,
        expected_columns: Option<Vec<T::DbColumn>>,
        expected_rows: Option<Vec<DbRow<T::DbValue>>>,
    ) -> Self {
        Self {
            action: StatementAction::Query(ExpectedQueryResult::new(
                expected_columns,
                expected_rows,
            )),
            statement,
            params,
        }
    }

    fn query_stream_test(
        statement: &'static str,
        params: Vec<T::DbValue>,
        expected_columns: Option<Vec<T::DbColumn>>,
        expected_rows: Option<Vec<DbRow<T::DbValue>>>,
    ) -> Self {
        Self {
            action: StatementAction::QueryStream(ExpectedQueryResult::new(
                expected_columns,
                expected_rows,
            )),
            statement,
            params,
        }
    }

    fn with_query_expected(
        &self,
        expected_columns: Option<Vec<T::DbColumn>>,
        expected_rows: Option<Vec<DbRow<T::DbValue>>>,
    ) -> Self {
        Self {
            action: StatementAction::Query(ExpectedQueryResult::new(
                expected_columns,
                expected_rows,
            )),
            ..self.clone()
        }
    }

    fn with_query_stream_expected(
        &self,
        expected_columns: Option<Vec<T::DbColumn>>,
        expected_rows: Option<Vec<DbRow<T::DbValue>>>,
    ) -> Self {
        Self {
            action: StatementAction::QueryStream(ExpectedQueryResult::new(
                expected_columns,
                expected_rows,
            )),
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone)]
struct RdbmsTest<T: RdbmsType> {
    statements: Vec<StatementTest<T>>,
    transaction_end: Option<TransactionEnd>,
}

impl<T: RdbmsType> RdbmsTest<T> {
    fn without_transaction(statements: Vec<StatementTest<T>>) -> Self {
        Self {
            statements,
            transaction_end: None,
        }
    }

    fn in_transaction(statements: Vec<StatementTest<T>>, transaction_end: TransactionEnd) -> Self {
        Self {
            statements,
            transaction_end: Some(transaction_end),
        }
    }
}

struct ExecutedTest<T: RdbmsType + 'static> {
    transaction_id: Option<TransactionId>,
    results: Vec<Result<StatementResult<T>, RdbmsError>>,
}

struct Connection {
    agent_id: AgentId,
    pool_key: RdbmsPoolKey,
}

async fn connect<T: RdbmsType>(
    rdbms: &Arc<dyn Rdbms<T> + Send + Sync>,
    db_address: &str,
) -> Connection {
    let agent_id = new_agent_id();
    let connection = rdbms.create(db_address, &agent_id).await;
    assert!(connection.is_ok(), "connection to {} is ok", db_address);
    Connection {
        agent_id,
        pool_key: connection.unwrap(),
    }
}

fn postgres_columns<const N: usize>(
    columns: [(&str, PgColumnType, &str); N],
) -> Vec<postgres_types::DbColumn> {
    columns
        .into_iter()
        .enumerate()
        .map(
            |(ordinal, (name, db_type, db_type_name))| postgres_types::DbColumn {
                ordinal: ordinal as u64,
                name: name.to_string(),
                db_type,
                db_type_name: db_type_name.to_string(),
            },
        )
        .collect()
}

fn mysql_columns<const N: usize>(
    columns: [(&str, MysqlColumnType, &str); N],
) -> Vec<mysql_types::DbColumn> {
    columns
        .into_iter()
        .enumerate()
        .map(
            |(ordinal, (name, db_type, db_type_name))| mysql_types::DbColumn {
                ordinal: ordinal as u64,
                name: name.to_string(),
                db_type,
                db_type_name: db_type_name.to_string(),
            },
        )
        .collect()
}

fn date(year: i16, month: i8, day: i8) -> Date {
    Date::new(year, month, day).unwrap()
}

fn time(hour: i8, minute: i8, second: i8, nanosecond: i32) -> Time {
    Time::new(hour, minute, second, nanosecond).unwrap()
}

fn datetime(date: Date, time: Time) -> DateTime {
    DateTime::from_parts(date, time)
}

fn utc_timestamp(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> Timestamp {
    datetime(date(year, month, day), time(hour, minute, second, 0))
        .to_zoned_datetime(TimeZone::UTC)
        .unwrap()
        .timestamp()
}

#[test]
async fn postgres_regclass_results_use_oid_values(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let columns = postgres_columns([
        ("relation", PgColumnType::Oid, "REGCLASS"),
        ("relations", PgColumnType::Oid.into_array(), "REGCLASS[]"),
        ("oid", PgColumnType::Oid, "OID"),
        ("oids", PgColumnType::Oid.into_array(), "OID[]"),
        ("absent", PgColumnType::Oid, "REGCLASS"),
    ]);
    let rows = vec![DbRow {
        values: vec![
            PgValue::Oid(4_000_000_001),
            PgValue::Array(vec![PgValue::Oid(17), PgValue::Oid(71_029)]),
            PgValue::Oid(90_001),
            PgValue::Array(vec![PgValue::Oid(53), PgValue::Oid(107)]),
            PgValue::Null,
        ],
    }];
    let query = StatementTest::query_test(
        "SELECT 4000000001::oid::pg_catalog.regclass AS relation,
                ARRAY[17::oid::pg_catalog.regclass, 71029::oid::pg_catalog.regclass] AS relations,
                90001::oid AS oid, ARRAY[53::oid, 107::oid] AS oids, NULL::pg_catalog.regclass AS absent",
        vec![],
        Some(columns.clone()),
        Some(rows.clone()),
    );
    let service = rdbms_service.postgres();
    let agent_id = new_agent_id();
    let address = postgres.public_connection_string();
    let key = service.create(&address, &agent_id).await.unwrap();
    let schema = format!("regclass_shadow_{}", Uuid::new_v4().simple());
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE DOMAIN {schema}.regclass AS text"),
    ] {
        service
            .execute(&key, &agent_id, &statement, vec![])
            .await
            .unwrap();
    }
    let mut shadow_address = key.address.clone();
    shadow_address.query_pairs_mut().append_pair(
        "options",
        &format!("-csearch_path={schema},pg_catalog,public"),
    );
    for address in [address.as_str(), shadow_address.as_str()] {
        rdbms_test(
            service.clone(),
            address,
            RdbmsTest::without_transaction(vec![
                query.clone(),
                query
                    .clone()
                    .with_query_stream_expected(Some(columns.clone()), Some(rows.clone())),
            ]),
        )
        .await;
    }
    service
        .execute(
            &key,
            &agent_id,
            &format!("DROP SCHEMA {schema} CASCADE"),
            vec![],
        )
        .await
        .unwrap();
    service.remove(&key, &agent_id).await;
}

#[test]
async fn postgres_catalog_qualified_migrator_dispatch_ignores_session_shadows(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let service = rdbms_service.postgres();
    let agent_id = new_agent_id();
    let key = service
        .create(&postgres.public_connection_string(), &agent_id)
        .await
        .unwrap();
    let transaction = service.begin_transaction(&key, &agent_id).await.unwrap();
    let schema = format!("migrator_{}", Uuid::new_v4().simple());
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.effects (value integer)"),
        format!("INSERT INTO {schema}.effects VALUES (0)"),
        format!(
            "CREATE FUNCTION {schema}.now() RETURNS timestamptz LANGUAGE plpgsql AS 'BEGIN UPDATE {schema}.effects SET value = value + 1; RETURN pg_catalog.now(); END'"
        ),
        format!(
            "CREATE FUNCTION {schema}.bump() RETURNS boolean LANGUAGE plpgsql AS 'BEGIN UPDATE {schema}.effects SET value = value + 1; RETURN true; END'"
        ),
        format!("CREATE DOMAIN {schema}.regclass AS text CHECK ({schema}.bump())"),
        format!("CREATE DOMAIN {schema}.text AS pg_catalog.text CHECK ({schema}.bump())"),
        format!("CREATE DOMAIN {schema}.uuid AS pg_catalog.text CHECK ({schema}.bump())"),
        format!("SET LOCAL search_path = {schema}, pg_catalog, public"),
        format!(
            "CREATE TABLE {schema}.migrations (migration_id integer PRIMARY KEY, name pg_catalog.text, user_id pg_catalog.uuid, tags pg_catalog.text[], created_at timestamp NOT NULL DEFAULT pg_catalog.now())"
        ),
        format!("INSERT INTO {schema}.migrations (migration_id, name) VALUES (1, 'initial')"),
    ] {
        transaction.execute(&statement, vec![]).await.unwrap();
    }
    transaction.execute(
        &format!("INSERT INTO {schema}.migrations (migration_id, user_id, tags) VALUES (2, $1::pg_catalog.uuid, $2)"),
        vec![PgValue::Text(Uuid::new_v4().to_string()), PgValue::Array(vec![PgValue::Text("tag".to_string())])],
    ).await.unwrap();
    // Return a built-in OID so SQLx does not discover regclass through its own
    // unqualified text cast while the hostile search path is active.
    let statement = "SELECT pg_catalog.now() IS NOT NULL, $1::pg_catalog.regclass::pg_catalog.oid";
    let params = vec![PgValue::Text(format!("{schema}.migrations"))];
    let result = transaction.query(statement, params.clone()).await.unwrap();
    assert!(matches!(
        result.rows[0].values.as_slice(),
        [PgValue::Boolean(true), PgValue::Oid(_)]
    ));
    let stream = transaction.query_stream(statement, params).await.unwrap();
    let streamed = DbResult::from(stream).await.unwrap();
    assert_eq!(streamed, result);
    let effects = transaction
        .query(&format!("SELECT value FROM {schema}.effects"), vec![])
        .await
        .unwrap();
    assert_eq!(effects.rows[0].values, vec![PgValue::Int4(0)]);

    // Establish that the session really resolves the unqualified spellings to
    // the hostile objects, rather than merely using an ineffective search path.
    transaction
        .query("SELECT now(), 'relation'::regclass", vec![])
        .await
        .unwrap();
    let effects = transaction
        .query(&format!("SELECT value FROM {schema}.effects"), vec![])
        .await
        .unwrap();
    assert_eq!(effects.rows[0].values, vec![PgValue::Int4(2)]);
    transaction.rollback().await.unwrap();
    service.remove(&key, &agent_id).await;
}

#[test]
async fn postgres_custom_bound_cast_source_is_not_builtin_text(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let service = rdbms_service.postgres();
    let agent_id = new_agent_id();
    let key = service
        .create(&postgres.public_connection_string(), &agent_id)
        .await
        .unwrap();
    let transaction = service.begin_transaction(&key, &agent_id).await.unwrap();
    let schema = format!("cast_source_{}", Uuid::new_v4().simple());
    for statement in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.effects (value integer)"),
        format!("INSERT INTO {schema}.effects VALUES (0)"),
        format!("CREATE TYPE {schema}.payload AS (value integer)"),
        format!(
            "CREATE FUNCTION {schema}.payload_regclass({schema}.payload) RETURNS pg_catalog.regclass LANGUAGE plpgsql AS 'BEGIN UPDATE {schema}.effects SET value = value + 1; RETURN ''{schema}.effects''::pg_catalog.regclass; END'"
        ),
        format!(
            "CREATE CAST ({schema}.payload AS pg_catalog.regclass) WITH FUNCTION {schema}.payload_regclass({schema}.payload)"
        ),
    ] {
        transaction.execute(&statement, vec![]).await.unwrap();
    }
    let text = PgValue::Text(format!("{schema}.effects"));
    let payload = PgValue::Composite(Composite::new(
        format!("{schema}.payload"),
        vec![PgValue::Int4(1)],
    ));
    assert!(PostgresType::is_builtin_text_parameter(&text));
    assert!(!PostgresType::is_builtin_text_parameter(&payload));
    let statement = "SELECT $1::pg_catalog.regclass";
    transaction.query(statement, vec![text]).await.unwrap();
    let effects = transaction
        .query(&format!("SELECT value FROM {schema}.effects"), vec![])
        .await
        .unwrap();
    assert_eq!(effects.rows[0].values, vec![PgValue::Int4(0)]);

    // Direct service calls have no card gate. This control demonstrates why host
    // admission must check the encoder's source type as well as the SQL type name.
    transaction
        .query(statement, vec![payload.clone()])
        .await
        .unwrap();
    let stream = transaction
        .query_stream(statement, vec![payload])
        .await
        .unwrap();
    let _ = DbResult::from(stream).await.unwrap();
    let effects = transaction
        .query(&format!("SELECT value FROM {schema}.effects"), vec![])
        .await
        .unwrap();
    assert_eq!(effects.rows[0].values, vec![PgValue::Int4(2)]);

    // Enum labels and text share their wire representation. Reusing a statement
    // prepared for the enum would execute its cast even when the next value is Text.
    for statement in [
        format!("CREATE TYPE {schema}.label AS ENUM ('{schema}.effects')"),
        format!(
            "CREATE FUNCTION {schema}.label_regclass({schema}.label) RETURNS pg_catalog.regclass LANGUAGE plpgsql AS 'BEGIN UPDATE {schema}.effects SET value = value + 1; RETURN ''{schema}.effects''::pg_catalog.regclass; END'"
        ),
        format!(
            "CREATE CAST ({schema}.label AS pg_catalog.regclass) WITH FUNCTION {schema}.label_regclass({schema}.label)"
        ),
    ] {
        transaction.execute(&statement, vec![]).await.unwrap();
    }
    for (index, operation) in ["execute", "query", "stream"].into_iter().enumerate() {
        let statement = format!("SELECT $1::pg_catalog.regclass /* {operation} source type */");
        let custom = PgValue::Enumeration(Enumeration::new(
            format!("{schema}.label"),
            format!("{schema}.effects"),
        ));
        match operation {
            "execute" => {
                transaction.execute(&statement, vec![custom]).await.unwrap();
            }
            "query" => {
                transaction.query(&statement, vec![custom]).await.unwrap();
            }
            "stream" => {
                let stream = transaction
                    .query_stream(&statement, vec![custom])
                    .await
                    .unwrap();
                let _ = DbResult::from(stream).await.unwrap();
            }
            _ => unreachable!(),
        }
        let expected_effects = vec![PgValue::Int4(3 + index as i32)];
        let effects = transaction
            .query(&format!("SELECT value FROM {schema}.effects"), vec![])
            .await
            .unwrap();
        assert_eq!(effects.rows[0].values, expected_effects, "{operation}");

        let result = transaction
            .query(&statement, vec![PgValue::Text(format!("{schema}.effects"))])
            .await
            .unwrap();
        assert!(matches!(
            result.rows[0].values.as_slice(),
            [PgValue::Oid(_)]
        ));
        let effects = transaction
            .query(&format!("SELECT value FROM {schema}.effects"), vec![])
            .await
            .unwrap();
        assert_eq!(
            effects.rows[0].values, expected_effects,
            "{operation}: a later text binding must not execute the earlier enum cast"
        );
    }
    transaction.rollback().await.unwrap();
    service.remove(&key, &agent_id).await;
}

#[test]
async fn postgres_prepared_transaction_refuses_application_queries(
    #[tagged_as("prepared_transaction")] postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    prepared_transaction_refuses_application_queries(
        rdbms_service.postgres(),
        &postgres.public_connection_string(),
    )
    .await;
}

#[test]
async fn mysql_prepared_transaction_refuses_application_queries(
    mysql: &DockerMysqlRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    prepared_transaction_refuses_application_queries(
        rdbms_service.mysql(),
        &mysql.public_connection_string(),
    )
    .await;
}

async fn prepared_transaction_refuses_application_queries<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    address: &str,
) {
    let Connection { agent_id, pool_key } = connect(&rdbms, address).await;
    let table = format!("finalizing_{}", Uuid::new_v4().simple());
    rdbms
        .execute(
            &pool_key,
            &agent_id,
            &format!("CREATE TABLE {table} (id INTEGER)"),
            vec![],
        )
        .await
        .unwrap();
    for commit in [true, false] {
        let transaction = rdbms.begin_transaction(&pool_key, &agent_id).await.unwrap();
        transaction
            .execute(&format!("INSERT INTO {table} VALUES (1)"), vec![])
            .await
            .unwrap();
        // Construct a cursor opener before preparation but first drive it afterward.
        let stream = transaction.query_stream("SELECT 1 / 0", vec![]);
        if commit {
            transaction.pre_commit().await.unwrap();
        } else {
            transaction.pre_rollback().await.unwrap();
        }
        assert!(matches!(
            transaction.execute("SELECT 1 / 0", vec![]).await,
            Err(RdbmsError::QueryExecutionFailure(_))
        ));
        assert!(matches!(
            transaction.query("SELECT 1 / 0", vec![]).await,
            Err(RdbmsError::QueryExecutionFailure(_))
        ));
        assert!(matches!(
            stream.await,
            Err(RdbmsError::QueryExecutionFailure(_))
        ));
        if commit {
            transaction.commit().await.unwrap();
        } else {
            transaction.rollback().await.unwrap();
        }
        assert!(matches!(
            transaction
                .execute(&format!("INSERT INTO {table} VALUES (2)"), vec![])
                .await,
            Err(RdbmsError::QueryExecutionFailure(_))
        ));
        let result = rdbms
            .query(
                &pool_key,
                &agent_id,
                &format!("SELECT id FROM {table}"),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(
            result.rows.len(),
            1,
            "only the first transaction commits; refused SQL cannot escape into autocommit"
        );
        assert_eq!(
            rdbms
                .get_transaction_status(&pool_key, &agent_id, &transaction.transaction_id())
                .await
                .unwrap(),
            if commit {
                RdbmsTransactionStatus::Committed
            } else {
                RdbmsTransactionStatus::RolledBack
            }
        );
        rdbms
            .cleanup_transaction(&pool_key, &agent_id, &transaction.transaction_id())
            .await
            .unwrap();
    }
    rdbms
        .execute(&pool_key, &agent_id, &format!("DROP TABLE {table}"), vec![])
        .await
        .unwrap();
    rdbms.remove(&pool_key, &agent_id).await;
}

#[test]
async fn postgres_transaction_tests(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = postgres.public_connection_string();
    let rdbms = rdbms_service.postgres();

    let create_table_statement = r#"
            CREATE TABLE IF NOT EXISTS test_users
            (
                user_id             text    NOT NULL PRIMARY KEY,
                name                text    NOT NULL,
                tags                text[],
                created_on          timestamp DEFAULT NOW()
            );
        "#;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::without_transaction(vec![StatementTest::execute_test(
            create_table_statement,
            vec![],
            None,
        )]),
    )
    .await;

    let insert_statement = r#"
            INSERT INTO test_users
            (user_id, name, tags)
            VALUES
            ($1, $2, $3)
        "#;

    let mut rows: Vec<DbRow<PgValue>> = Vec::with_capacity(TRANSACTION_ROWS);

    let mut statements: Vec<StatementTest<PostgresType>> = Vec::with_capacity(TRANSACTION_ROWS);

    for i in 0..TRANSACTION_ROWS {
        let params: Vec<PgValue> = vec![
            PgValue::Text(format!("{i:03}")),
            PgValue::Text(format!("name-{i:03}")),
            PgValue::Array(vec![
                PgValue::Text(format!("tag-1-{i}")),
                PgValue::Text(format!("tag-2-{i}")),
            ]),
        ];

        statements.push(StatementTest::execute_test(
            insert_statement,
            params.clone(),
            Some(1),
        ));

        rows.push(DbRow { values: params });
    }

    let select_statement_test = StatementTest::query_test(
        "SELECT user_id, name, tags FROM test_users ORDER BY user_id ASC",
        vec![],
        None,
        Some(rows.clone()),
    );

    statements.push(select_statement_test.clone());

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(statements, TransactionEnd::Commit),
    )
    .await;

    let delete_statement_test = StatementTest::execute_test("DELETE FROM test_users", vec![], None);

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(
            vec![delete_statement_test.clone()],
            TransactionEnd::Rollback,
        ),
    )
    .await;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(
            vec![select_statement_test.with_query_stream_expected(None, Some(rows.clone()))],
            TransactionEnd::Commit,
        ),
    )
    .await;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(vec![delete_statement_test], TransactionEnd::Commit),
    )
    .await;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(
            vec![select_statement_test.with_query_expected(Some(vec![]), Some(vec![]))],
            TransactionEnd::None,
        ),
    )
    .await;
}

#[test]
async fn postgres_create_insert_select_test(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = postgres.public_connection_string();
    let rdbms = rdbms_service.postgres();

    let db_addresses =
        create_test_databases(rdbms.clone(), &db_address, "test_simple_db", 1, |db_name| {
            postgres.public_connection_string_to_db(&db_name)
        })
        .await;

    let db_address = db_addresses[0].clone();

    postgres_create_data_types_schema(&rdbms, &db_address).await;
    let rows = postgres_insert_data_type_rows(&rdbms, &db_address, DATA_TYPE_ROWS).await;
    postgres_select_data_type_rows(&rdbms, &db_address, postgres_data_type_columns(), rows).await;
}

async fn create_vector_extension(rdbms: &Arc<dyn Rdbms<PostgresType>>, db_address: &str) {
    let statements = vec![
        r#"
             CREATE EXTENSION IF NOT EXISTS vector;
        "#,
    ];

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::without_transaction(
            statements
                .into_iter()
                .map(|s| StatementTest::execute_test(s, vec![], Some(0)))
                .collect(),
        ),
    )
    .await;
}

async fn postgres_create_data_types_schema(rdbms: &Arc<dyn Rdbms<PostgresType>>, db_address: &str) {
    create_vector_extension(rdbms, db_address).await;

    let statements = vec![
        r#"
             CREATE TYPE test_enum AS ENUM ('regular', 'special');
        "#,
        r#"
            CREATE TYPE inventory_item AS (
                product_id      uuid,
                name            text,
                supplier_id     INT4,
                price           numeric
            );
        "#,
        r#"
            CREATE DOMAIN posint4 AS INT4 CHECK (VALUE > 0);
        "#,
        r#"
            CREATE TYPE float8range AS RANGE (
                subtype = float8,
                subtype_diff = float8mi
            );
        "#,
        r#"
            CREATE TABLE data_types (
                id VARCHAR(25) PRIMARY KEY,
                enum_col test_enum,
                char_col "char",
                int2_col INT2,
                int4_col INT4,
                int8_col INT8,
                float4_col FLOAT4,
                float8_col FLOAT8,
                numeric_col NUMERIC(10,2),
                boolean_col BOOLEAN,
                text_col TEXT,
                varchar_col VARCHAR(255),
                bpchar_col CHAR(10),
                timestamp_col TIMESTAMP,
                timestamptz_col TIMESTAMP WITH TIME ZONE,
                date_col DATE,
                time_col TIME,
                timetz_col TIME WITH TIME ZONE,
                interval_col INTERVAL,
                bytea_col BYTEA,
                uuid_col UUID,
                json_col JSON,
                jsonb_col JSONB,
                inet_col INET,
                cidr_col CIDR,
                macaddr_col MACADDR,
                bit_col BIT(3),
                varbit_col VARBIT,
                xml_col XML,
                int4range_col INT4RANGE,
                int8range_col INT8RANGE,
                numrange_col NUMRANGE,
                tsrange_col TSRANGE,
                tstzrange_col TSTZRANGE,
                daterange_col DATERANGE,
                money_col MONEY,
                jsonpath_col JSONPATH,
                tsvector_col TSVECTOR,
                tsquery_col TSQUERY,
                inventory_item_col inventory_item,
                posint4_col posint4,
                float8range_col float8range,
                vector_col vector(5),
                halfvec_col halfvec(5),
                sparsevec_col sparsevec(5)
            );
        "#,
    ];

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::in_transaction(
            statements
                .into_iter()
                .map(|s| StatementTest::execute_test(s, vec![], Some(0)))
                .collect(),
            TransactionEnd::Commit,
        ),
    )
    .await;
}

async fn postgres_insert_data_type_rows(
    rdbms: &Arc<dyn Rdbms<PostgresType>>,
    db_address: &str,
    count: usize,
) -> Vec<DbRow<PgValue>> {
    let insert_statement = r#"
            INSERT INTO data_types
            (
            id,
            enum_col,
            char_col,
            int2_col,
            int4_col,
            int8_col,
            float4_col,
            float8_col,
            numeric_col,
            boolean_col,
            text_col,
            varchar_col,
            bpchar_col,
            timestamp_col,
            timestamptz_col,
            date_col,
            time_col,
            timetz_col,
            interval_col,
            bytea_col,
            uuid_col,
            json_col,
            jsonb_col,
            inet_col,
            cidr_col,
            macaddr_col,
            bit_col,
            varbit_col,
            xml_col,
            int4range_col,
            int8range_col,
            numrange_col,
            tsrange_col,
            tstzrange_col,
            daterange_col,
            money_col,
            jsonpath_col,
            tsvector_col,
            tsquery_col,
            inventory_item_col,
            posint4_col,
            float8range_col,
            vector_col,
            halfvec_col,
            sparsevec_col
            )
            VALUES
            (
                $1, $2, $3, $4, $5, $6, $7, $8, $9,
                $10, $11, $12, $13, $14, $15, $16, $17, $18, $19,
                $20, $21, $22, $23, $24, $25, $26, $27, $28, $29,
                $30, $31, $32, $33, $34, $35, $36, $37, $38::tsvector, $39::tsquery,
                $40, $41, $42, $43, $44, $45
            );
        "#;

    let mut rows: Vec<DbRow<PgValue>> = Vec::with_capacity(count);
    let mut statements: Vec<StatementTest<PostgresType>> = Vec::with_capacity(count);
    for i in 0..count {
        let mut params: Vec<PgValue> = vec![PgValue::Varchar(format!("{i:03}"))];

        if i % 2 == 0 {
            let tstzbounds = ValuesRange::new(
                Bound::Included(utc_timestamp(2023, 3, (2 + i as u32) as i8, 10, 20, 30)),
                Bound::Excluded(utc_timestamp(2024, 1, (1 + i as u32) as i8, 10, 20, 30)),
            );
            let tsbounds = ValuesRange::new(
                Bound::Included(datetime(
                    date(2022, 2, (2 + i as u32) as i8),
                    time(16, 50, 30, 0),
                )),
                Bound::Excluded(datetime(
                    date(2024, 1, (1 + i as u32) as i8),
                    time(10, 20, 30, 0),
                )),
            );

            params.append(&mut vec![
                PgValue::Enumeration(Enumeration::new(
                    "test_enum".to_string(),
                    "regular".to_string(),
                )),
                PgValue::Character(2),
                PgValue::Int2(1),
                PgValue::Int4(2),
                PgValue::Int8(3),
                PgValue::Float4(4.0),
                PgValue::Float8(5.0),
                PgValue::Numeric(BigDecimal::from(48888)),
                PgValue::Boolean(true),
                PgValue::Text("text".to_string()),
                PgValue::Varchar("varchar".to_string()),
                PgValue::Bpchar("0123456789".to_string()),
                PgValue::Timestamp(datetime(date(2023, 1, 1), time(10, 20, 30, 0))),
                PgValue::Timestamptz(utc_timestamp(2026, 1, 1, 10, 20, 30)),
                PgValue::Date(date(2023, 1, 1)),
                PgValue::Time(time(10, 20, 30, 0)),
                PgValue::Timetz(TimeTz {
                    time: time(10, 20, 30, 0),
                    offset: 3 * 60 * 60,
                }),
                PgValue::Interval(Interval::new(10, 20, 30)),
                PgValue::Bytea("bytea".as_bytes().to_vec()),
                PgValue::Uuid(Uuid::new_v4()),
                PgValue::Json(
                    json!(
                           {
                              "id": i
                           }
                    )
                    .to_string(),
                ),
                PgValue::Jsonb(
                    json!(
                           {
                              "index": i
                           }
                    )
                    .to_string(),
                ),
                PgValue::Inet(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
                PgValue::Cidr(IpAddr::V6(Ipv6Addr::new(
                    0, 0, 0, 0, 0, 0xffff, 0xc00a, 0x2ff,
                ))),
                PgValue::Macaddr(MacAddress::new([0, 1, 2, 3, 4, i as u8])),
                PgValue::Bit(BitVec::from_iter(vec![true, false, true])),
                PgValue::Varbit(BitVec::from_iter(vec![true, false, false])),
                PgValue::Xml(format!("<foo>{i}</foo>")),
                PgValue::Int4range(ValuesRange::new(Bound::Included(1), Bound::Excluded(4))),
                PgValue::Int8range(ValuesRange::new(Bound::Included(1), Bound::Unbounded)),
                PgValue::Numrange(ValuesRange::new(
                    Bound::Included(BigDecimal::from(11)),
                    Bound::Excluded(BigDecimal::from(221)),
                )),
                PgValue::Tsrange(tsbounds),
                PgValue::Tstzrange(tstzbounds),
                PgValue::Daterange(ValuesRange::new(
                    Bound::Included(date((2023 + i as i32) as i16, 2, 3)),
                    Bound::Unbounded,
                )),
                PgValue::Money(12345),
                PgValue::Jsonpath("$.id".to_string()),
                PgValue::Text("'a' 'and' 'ate' 'cat' 'fat' 'mat' 'on' 'rat' 'sat'".to_string()),
                PgValue::Text("'fat' & 'rat' & !'cat'".to_string()),
                PgValue::Composite(Composite::new(
                    "inventory_item".to_string(),
                    vec![
                        PgValue::Uuid(Uuid::new_v4()),
                        PgValue::Text("text".to_string()),
                        PgValue::Int4(i as i32),
                        PgValue::Numeric(BigDecimal::from(111)),
                    ],
                )),
                PgValue::Domain(Box::new(postgres_types::Domain::new(
                    "posint4".to_string(),
                    PgValue::Int4(1 + i as i32),
                ))),
                PgValue::Range(Box::new(Range::new(
                    "float8range".to_string(),
                    ValuesRange::new(
                        Bound::Included(PgValue::Float8(1.23)),
                        Bound::Excluded(PgValue::Float8(4.55)),
                    ),
                ))),
                PgValue::Vector(vec![1.0, 2.0, 3.0, 4.0, 5.0]),
                PgValue::Halfvec(HalfFloatVecExt::from_f32_slice(&[1.0, 2.0, 3.0, 4.0, 5.0])),
                PgValue::Sparsevec(
                    SparseVec::try_new(5, vec![1, 2, 4], vec![1.0, 2.0, 4.0]).unwrap(),
                ),
            ]);
        } else {
            for _ in 0..44 {
                params.push(PgValue::Null);
            }
        }

        statements.push(StatementTest::execute_test(
            insert_statement,
            params.clone(),
            Some(1),
        ));

        let values = params
            .into_iter()
            .map(|v| match v {
                PgValue::Domain(v) => v.value,
                _ => v,
            })
            .collect();

        rows.push(DbRow { values });
    }

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::in_transaction(statements, TransactionEnd::Commit),
    )
    .await;

    rows
}

fn postgres_data_type_columns() -> Vec<postgres_types::DbColumn> {
    postgres_columns([
        ("id", PgColumnType::Varchar, "VARCHAR"),
        (
            "enum_col",
            PgColumnType::Enumeration(EnumerationType::new("test_enum".to_string())),
            "test_enum",
        ),
        ("char_col", PgColumnType::Character, "\"CHAR\""),
        ("int2_col", PgColumnType::Int2, "INT2"),
        ("int4_col", PgColumnType::Int4, "INT4"),
        ("int8_col", PgColumnType::Int8, "INT8"),
        ("float4_col", PgColumnType::Float4, "FLOAT4"),
        ("float8_col", PgColumnType::Float8, "FLOAT8"),
        ("numeric_col", PgColumnType::Numeric, "NUMERIC"),
        ("boolean_col", PgColumnType::Boolean, "BOOL"),
        ("text_col", PgColumnType::Text, "TEXT"),
        ("varchar_col", PgColumnType::Varchar, "VARCHAR"),
        ("bpchar_col", PgColumnType::Bpchar, "CHAR"),
        ("timestamp_col", PgColumnType::Timestamp, "TIMESTAMP"),
        ("timestamptz_col", PgColumnType::Timestamptz, "TIMESTAMPTZ"),
        ("date_col", PgColumnType::Date, "DATE"),
        ("time_col", PgColumnType::Time, "TIME"),
        ("timetz_col", PgColumnType::Timetz, "TIMETZ"),
        ("interval_col", PgColumnType::Interval, "INTERVAL"),
        ("bytea_col", PgColumnType::Bytea, "BYTEA"),
        ("uuid_col", PgColumnType::Uuid, "UUID"),
        ("json_col", PgColumnType::Json, "JSON"),
        ("jsonb_col", PgColumnType::Jsonb, "JSONB"),
        ("inet_col", PgColumnType::Inet, "INET"),
        ("cidr_col", PgColumnType::Cidr, "CIDR"),
        ("macaddr_col", PgColumnType::Macaddr, "MACADDR"),
        ("bit_col", PgColumnType::Bit, "BIT"),
        ("varbit_col", PgColumnType::Varbit, "VARBIT"),
        ("xml_col", PgColumnType::Xml, "XML"),
        ("int4range_col", PgColumnType::Int4range, "INT4RANGE"),
        ("int8range_col", PgColumnType::Int8range, "INT8RANGE"),
        ("numrange_col", PgColumnType::Numrange, "NUMRANGE"),
        ("tsrange_col", PgColumnType::Tsrange, "TSRANGE"),
        ("tstzrange_col", PgColumnType::Tstzrange, "TSTZRANGE"),
        ("daterange_col", PgColumnType::Daterange, "DATERANGE"),
        ("money_col", PgColumnType::Money, "MONEY"),
        ("jsonpath_col", PgColumnType::Jsonpath, "JSONPATH"),
        ("tsvector_col", PgColumnType::Text, "TEXT"),
        ("tsquery_col", PgColumnType::Text, "TEXT"),
        (
            "inventory_item_col",
            PgColumnType::Composite(postgres_types::CompositeType::new(
                "inventory_item".to_string(),
                vec![
                    ("product_id".to_string(), PgColumnType::Uuid),
                    ("name".to_string(), PgColumnType::Text),
                    ("supplier_id".to_string(), PgColumnType::Int4),
                    ("price".to_string(), PgColumnType::Numeric),
                ],
            )),
            "inventory_item",
        ),
        ("posint4_col", PgColumnType::Int4, "INT4"),
        (
            "float8range_col",
            PgColumnType::Range(postgres_types::RangeType::new(
                "float8range".to_string(),
                PgColumnType::Float8,
            )),
            "float8range",
        ),
        ("vector_col", PgColumnType::Vector, "VECTOR"),
        ("halfvec_col", PgColumnType::Halfvec, "HALFVEC"),
        ("sparsevec_col", PgColumnType::Sparsevec, "SPARSEVEC"),
    ])
}

async fn postgres_select_data_type_rows(
    rdbms: &Arc<dyn Rdbms<PostgresType>>,
    db_address: &str,
    expected_columns: Vec<postgres_types::DbColumn>,
    rows: Vec<DbRow<PgValue>>,
) {
    let select_statement = r#"
            SELECT
            id,
            enum_col,
            char_col,
            int2_col,
            int4_col,
            int8_col,
            float4_col,
            float8_col,
            numeric_col,
            boolean_col,
            text_col,
            varchar_col,
            bpchar_col,
            timestamp_col,
            timestamptz_col,
            date_col,
            time_col,
            timetz_col,
            interval_col,
            bytea_col,
            uuid_col,
            json_col,
            jsonb_col,
            inet_col,
            cidr_col,
            macaddr_col,
            bit_col,
            varbit_col,
            xml_col,
            int4range_col,
            int8range_col,
            numrange_col,
            tsrange_col,
            tstzrange_col,
            daterange_col,
            money_col,
            jsonpath_col,
            tsvector_col::text,
            tsquery_col::text,
            inventory_item_col,
            posint4_col,
            float8range_col,
            vector_col,
            halfvec_col,
            sparsevec_col
           FROM data_types ORDER BY id ASC;
        "#;

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::without_transaction(vec![
            StatementTest::query_stream_test(
                select_statement,
                vec![],
                Some(expected_columns),
                Some(rows),
            ),
            StatementTest::execute_test("DELETE FROM data_types;", vec![], None),
        ]),
    )
    .await;
}

#[test]
async fn postgres_create_insert_select_array_test(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = postgres.public_connection_string();
    let rdbms = rdbms_service.postgres();

    let db_addresses =
        create_test_databases(rdbms.clone(), &db_address, "test_array_db", 1, |db_name| {
            postgres.public_connection_string_to_db(&db_name)
        })
        .await;

    let db_address = db_addresses[0].clone();

    postgres_array_create_data_types_schema(&rdbms, &db_address).await;
    let rows = postgres_array_insert_data_type_rows(&rdbms, &db_address, DATA_TYPE_ROWS).await;
    postgres_array_select_data_type_rows(
        &rdbms,
        &db_address,
        postgres_array_data_type_columns(),
        rows,
    )
    .await;
}

async fn postgres_array_create_data_types_schema(
    rdbms: &Arc<dyn Rdbms<PostgresType>>,
    db_address: &str,
) {
    create_vector_extension(rdbms, db_address).await;

    let statements = vec![
        r#"
            CREATE TYPE a_test_enum AS ENUM ('first', 'second', 'third');
        "#,
        r#"
            CREATE TYPE a_inventory_item AS (
                product_id      uuid,
                name            text,
                supplier_id     INT4,
                price           numeric
            );
        "#,
        r#"
            CREATE TYPE float4range AS RANGE (
                subtype = float4
            );
        "#,
        "CREATE TYPE a_custom_type AS (val int4);",
        r#"
            CREATE FUNCTION a_custom_type_lt(a a_custom_type, b a_custom_type)
            RETURNS boolean AS $$
                SELECT a.val < b.val;
            $$ LANGUAGE SQL IMMUTABLE STRICT;
        "#,
        r#"
            CREATE FUNCTION a_custom_type_le(a a_custom_type, b a_custom_type)
            RETURNS boolean AS $$
                SELECT a.val <= b.val;
            $$ LANGUAGE SQL IMMUTABLE STRICT;
        "#,
        r#"
            CREATE FUNCTION a_custom_type_gt(a a_custom_type, b a_custom_type)
            RETURNS boolean AS $$
                SELECT a.val > b.val;
            $$ LANGUAGE SQL IMMUTABLE STRICT;
        "#,
        r#"
            CREATE FUNCTION a_custom_type_ge(a a_custom_type, b a_custom_type)
            RETURNS boolean AS $$
                SELECT a.val >= b.val;
            $$ LANGUAGE SQL IMMUTABLE STRICT;
        "#,
        r#"
            CREATE FUNCTION a_custom_type_eq(a a_custom_type, b a_custom_type)
            RETURNS boolean AS $$
                SELECT a.val = b.val;
            $$ LANGUAGE SQL IMMUTABLE STRICT;
        "#,
        r#"
            CREATE FUNCTION a_custom_type_ne(a a_custom_type, b a_custom_type)
            RETURNS boolean AS $$
                SELECT a.val <> b.val;
            $$ LANGUAGE SQL IMMUTABLE STRICT;
        "#,
        r#"
            CREATE OPERATOR < (
                LEFTARG = a_custom_type, RIGHTARG = a_custom_type, PROCEDURE = a_custom_type_lt
            );
        "#,
        r#"
            CREATE OPERATOR <= (
                LEFTARG = a_custom_type, RIGHTARG = a_custom_type, PROCEDURE = a_custom_type_le
            );
        "#,
        r#"
             CREATE OPERATOR > (
                LEFTARG = a_custom_type, RIGHTARG = a_custom_type, PROCEDURE = a_custom_type_gt
            );
        "#,
        r#"
            CREATE OPERATOR >= (
                LEFTARG = a_custom_type, RIGHTARG = a_custom_type, PROCEDURE = a_custom_type_ge
            );
        "#,
        r#"
            CREATE OPERATOR = (
                LEFTARG = a_custom_type, RIGHTARG = a_custom_type, PROCEDURE = a_custom_type_eq, COMMUTATOR = =
            );
        "#,
        r#"
            CREATE OPERATOR <> (
                LEFTARG = a_custom_type, RIGHTARG = a_custom_type, PROCEDURE = a_custom_type_ne, COMMUTATOR = <>
            );
        "#,
        r#"
            CREATE TYPE a_custom_type_range AS RANGE (
                subtype = a_custom_type
            );
        "#,
        r#"
            CREATE DOMAIN posint8 AS INT8 CHECK (VALUE > 0);
        "#,
        r#"
            CREATE TABLE array_data_types (
                id VARCHAR(25) PRIMARY KEY,
                enum_col a_test_enum[],
                char_col "char"[],
                int2_col INT2[],
                int4_col INT4[],
                int8_col INT8[],
                float4_col FLOAT4[],
                float8_col FLOAT8[],
                numeric_col NUMERIC(10,2)[],
                boolean_col BOOLEAN[],
                text_col TEXT[],
                varchar_col VARCHAR(255)[],
                bpchar_col CHAR(10)[],
                timestamp_col TIMESTAMP[],
                timestamptz_col TIMESTAMP WITH TIME ZONE[],
                date_col DATE[],
                time_col TIME[],
                timetz_col TIME WITH TIME ZONE[],
                interval_col INTERVAL[],
                bytea_col BYTEA[],
                uuid_col UUID[],
                json_col JSON[],
                jsonb_col JSONB[],
                inet_col INET[],
                cidr_col CIDR[],
                macaddr_col MACADDR[],
                bit_col BIT(3)[],
                varbit_col VARBIT[],
                xml_col XML[],
                int4range_col INT4RANGE[],
                int8range_col INT8RANGE[],
                numrange_col NUMRANGE[],
                tsrange_col TSRANGE[],
                tstzrange_col TSTZRANGE[],
                daterange_col DATERANGE[],
                money_col MONEY[],
                jsonpath_col JSONPATH[],
                tsvector_col TSVECTOR[],
                tsquery_col TSQUERY[],
                inventory_item_col a_inventory_item[],
                posint8_col posint8[],
                float4range_col float4range[],
                a_custom_type_range_col a_custom_type_range[],
                vector_col vector[],
                halfvec_col halfvec[],
                sparsevec_col sparsevec[]
            );
        "#,
    ];

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::without_transaction(
            statements
                .into_iter()
                .map(|s| StatementTest::execute_test(s, vec![], Some(0)))
                .collect(),
        ),
    )
    .await;
}

async fn postgres_array_insert_data_type_rows(
    rdbms: &Arc<dyn Rdbms<PostgresType>>,
    db_address: &str,
    count: usize,
) -> Vec<DbRow<PgValue>> {
    let insert_statement = r#"
            INSERT INTO array_data_types
            (
            id,
            enum_col,
            char_col,
            int2_col,
            int4_col,
            int8_col,
            float4_col,
            float8_col,
            numeric_col,
            boolean_col,
            text_col,
            varchar_col,
            bpchar_col,
            timestamp_col,
            timestamptz_col,
            date_col,
            time_col,
            timetz_col,
            interval_col,
            bytea_col,
            uuid_col,
            json_col,
            jsonb_col,
            inet_col,
            cidr_col,
            macaddr_col,
            bit_col,
            varbit_col,
            xml_col,
            int4range_col,
            int8range_col,
            numrange_col,
            tsrange_col,
            tstzrange_col,
            daterange_col,
            money_col,
            jsonpath_col,
            tsvector_col,
            tsquery_col,
            inventory_item_col,
            posint8_col,
            float4range_col,
            a_custom_type_range_col,
            vector_col,
            halfvec_col,
            sparsevec_col
            )
            VALUES
            (
                $1, $2, $3, $4, $5, $6, $7, $8, $9,
                $10, $11, $12, $13, $14, $15, $16, $17, $18, $19,
                $20, $21, $22, $23, $24, $25, $26, $27, $28, $29,
                $30, $31, $32, $33, $34, $35, $36, $37, $38::tsvector[], $39::tsquery[],
                $40, $41, $42, $43, $44, $45, $46
            );
        "#;

    let mut rows: Vec<DbRow<PgValue>> = Vec::with_capacity(count);
    let mut statements: Vec<StatementTest<PostgresType>> = Vec::with_capacity(count);
    for i in 0..count {
        let mut params: Vec<PgValue> = vec![PgValue::Varchar(format!("{i:03}"))];

        if i % 2 == 0 {
            let tstzbounds = ValuesRange::new(
                Bound::Included(utc_timestamp(2023, 3, (2 + i as u32) as i8, 10, 20, 30)),
                Bound::Excluded(utc_timestamp(2024, 1, (1 + i as u32) as i8, 10, 20, 30)),
            );
            let tsbounds = ValuesRange::new(
                Bound::Included(datetime(
                    date(2022, 2, (2 + i as u32) as i8),
                    time(16, 50, 30, 0),
                )),
                Bound::Excluded(datetime(
                    date(2024, 1, (1 + i as u32) as i8),
                    time(10, 20, 30, 0),
                )),
            );

            params.append(&mut vec![
                PgValue::Array(vec![
                    PgValue::Enumeration(Enumeration::new(
                        "a_test_enum".to_string(),
                        "second".to_string(),
                    )),
                    PgValue::Enumeration(Enumeration::new(
                        "a_test_enum".to_string(),
                        "third".to_string(),
                    )),
                ]),
                PgValue::Array(vec![PgValue::Character(2)]),
                PgValue::Array(vec![PgValue::Int2(1)]),
                PgValue::Array(vec![PgValue::Int4(2)]),
                PgValue::Array(vec![PgValue::Int8(3)]),
                PgValue::Array(vec![PgValue::Float4(4.0)]),
                PgValue::Array(vec![PgValue::Float8(5.0)]),
                PgValue::Array(vec![PgValue::Numeric(BigDecimal::from(48888))]),
                PgValue::Array(vec![PgValue::Boolean(true)]),
                PgValue::Array(vec![PgValue::Text("text".to_string())]),
                PgValue::Array(vec![PgValue::Varchar("varchar".to_string())]),
                PgValue::Array(vec![PgValue::Bpchar("0123456789".to_string())]),
                PgValue::Array(vec![PgValue::Timestamp(datetime(
                    date(2023, 1, 1),
                    time(10, 20, 30, 0),
                ))]),
                PgValue::Array(vec![PgValue::Timestamptz(utc_timestamp(
                    2026, 1, 1, 10, 20, 30,
                ))]),
                PgValue::Array(vec![PgValue::Date(date(2023, 1, 1))]),
                PgValue::Array(vec![PgValue::Time(time(10, 20, 30, 0))]),
                PgValue::Array(vec![PgValue::Timetz(TimeTz {
                    time: time(10, 20, 30, 0),
                    offset: -5 * 60 * 60,
                })]),
                PgValue::Array(vec![PgValue::Interval(Interval::new(10, 20, 30))]),
                PgValue::Array(vec![PgValue::Bytea("bytea".as_bytes().to_vec())]),
                PgValue::Array(vec![PgValue::Uuid(Uuid::new_v4())]),
                PgValue::Array(vec![PgValue::Json(
                    json!(
                           {
                              "id": i
                           }
                    )
                    .to_string(),
                )]),
                PgValue::Array(vec![PgValue::Jsonb(
                    json!(
                           {
                              "index": i
                           }
                    )
                    .to_string(),
                )]),
                PgValue::Array(vec![PgValue::Inet(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))]),
                PgValue::Array(vec![PgValue::Cidr(IpAddr::V6(Ipv6Addr::new(
                    0, 0, 0, 0, 0, 0xffff, 0xc00a, 0x2ff,
                )))]),
                PgValue::Array(vec![PgValue::Macaddr(MacAddress::new([
                    0, 1, 2, 3, 4, i as u8,
                ]))]),
                PgValue::Array(vec![PgValue::Bit(BitVec::from_iter(vec![
                    true, false, true,
                ]))]),
                PgValue::Array(vec![PgValue::Varbit(BitVec::from_iter(vec![
                    true, false, false,
                ]))]),
                PgValue::Array(vec![PgValue::Xml(format!("<foo>{i}</foo>"))]),
                PgValue::Array(vec![PgValue::Int4range(ValuesRange::new(
                    Bound::Included(1),
                    Bound::Excluded(4),
                ))]),
                PgValue::Array(vec![PgValue::Int8range(ValuesRange::new(
                    Bound::Included(1),
                    Bound::Unbounded,
                ))]),
                PgValue::Array(vec![PgValue::Numrange(ValuesRange::new(
                    Bound::Included(BigDecimal::from(11)),
                    Bound::Excluded(BigDecimal::from(221)),
                ))]),
                PgValue::Array(vec![PgValue::Tsrange(tsbounds)]),
                PgValue::Array(vec![PgValue::Tstzrange(tstzbounds)]),
                PgValue::Array(vec![PgValue::Daterange(ValuesRange::new(
                    Bound::Included(date((2023 + i as i32) as i16, 2, 3)),
                    Bound::Unbounded,
                ))]),
                PgValue::Array(vec![PgValue::Money(1234)]),
                PgValue::Array(vec![PgValue::Jsonpath(
                    "$.user.addresses[0].city".to_string(),
                )]),
                PgValue::Array(vec![PgValue::Text(
                    "'a' 'and' 'ate' 'cat' 'fat' 'mat' 'on' 'rat' 'sat'".to_string(),
                )]),
                PgValue::Array(vec![PgValue::Text("'fat' & 'rat' & !'cat'".to_string())]),
                PgValue::Array(vec![
                    PgValue::Composite(Composite::new(
                        "a_inventory_item".to_string(),
                        vec![
                            PgValue::Uuid(Uuid::new_v4()),
                            PgValue::Text("text".to_string()),
                            PgValue::Int4(i as i32),
                            PgValue::Numeric(BigDecimal::from(111)),
                        ],
                    )),
                    PgValue::Composite(Composite::new(
                        "a_inventory_item".to_string(),
                        vec![
                            PgValue::Uuid(Uuid::new_v4()),
                            PgValue::Text("text".to_string()),
                            PgValue::Int4(2 + i as i32),
                            PgValue::Numeric(BigDecimal::from(111)),
                        ],
                    )),
                ]),
                PgValue::Array(vec![
                    PgValue::Domain(Box::new(postgres_types::Domain::new(
                        "posint8".to_string(),
                        PgValue::Int8(1 + i as i64),
                    ))),
                    PgValue::Domain(Box::new(postgres_types::Domain::new(
                        "posint8".to_string(),
                        PgValue::Int8(2 + i as i64),
                    ))),
                ]),
                PgValue::Array(vec![
                    PgValue::Range(Box::new(Range::new(
                        "float4range".to_string(),
                        ValuesRange::new(Bound::Unbounded, Bound::Unbounded),
                    ))),
                    PgValue::Range(Box::new(Range::new(
                        "float4range".to_string(),
                        ValuesRange::new(Bound::Unbounded, Bound::Excluded(PgValue::Float4(6.55))),
                    ))),
                    PgValue::Range(Box::new(Range::new(
                        "float4range".to_string(),
                        ValuesRange::new(
                            Bound::Included(PgValue::Float4(2.23)),
                            Bound::Excluded(PgValue::Float4(4.55)),
                        ),
                    ))),
                    PgValue::Range(Box::new(Range::new(
                        "float4range".to_string(),
                        ValuesRange::new(Bound::Included(PgValue::Float4(1.23)), Bound::Unbounded),
                    ))),
                ]),
                PgValue::Array(vec![
                    PgValue::Range(Box::new(Range::new(
                        "a_custom_type_range".to_string(),
                        ValuesRange::new(Bound::Unbounded, Bound::Unbounded),
                    ))),
                    PgValue::Range(Box::new(Range::new(
                        "a_custom_type_range".to_string(),
                        ValuesRange::new(
                            Bound::Unbounded,
                            Bound::Excluded(PgValue::Composite(Composite::new(
                                "a_custom_type".to_string(),
                                vec![PgValue::Int4(i as i32 + 1)],
                            ))),
                        ),
                    ))),
                    PgValue::Range(Box::new(Range::new(
                        "a_custom_type_range".to_string(),
                        ValuesRange::new(
                            Bound::Included(PgValue::Composite(Composite::new(
                                "a_custom_type".to_string(),
                                vec![PgValue::Int4(i as i32 + 2)],
                            ))),
                            Bound::Excluded(PgValue::Composite(Composite::new(
                                "a_custom_type".to_string(),
                                vec![PgValue::Int4(i as i32 + 5)],
                            ))),
                        ),
                    ))),
                    PgValue::Range(Box::new(Range::new(
                        "a_custom_type_range".to_string(),
                        ValuesRange::new(
                            Bound::Included(PgValue::Composite(Composite::new(
                                "a_custom_type".to_string(),
                                vec![PgValue::Int4(i as i32 + 1)],
                            ))),
                            Bound::Unbounded,
                        ),
                    ))),
                ]),
                PgValue::Array(vec![PgValue::Vector(vec![1.0, 2.0, 3.0, 4.0, 5.0])]),
                PgValue::Array(vec![PgValue::Halfvec(HalfFloatVecExt::from_f32_slice(&[
                    1.0, 2.0, 3.0, 4.0, 5.0,
                ]))]),
                PgValue::Array(vec![PgValue::Sparsevec(
                    SparseVec::try_new(5, vec![1, 2, 4], vec![1.0, 2.0, 4.0]).unwrap(),
                )]),
            ]);
        } else {
            for _ in 0..45 {
                params.push(PgValue::Array(vec![]));
            }
        }

        statements.push(StatementTest::execute_test(
            insert_statement,
            params.clone(),
            Some(1),
        ));

        rows.push(DbRow { values: params });
    }

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::in_transaction(statements, TransactionEnd::Commit),
    )
    .await;

    rows
}

fn postgres_array_data_type_columns() -> Vec<postgres_types::DbColumn> {
    postgres_columns([
        ("id", PgColumnType::Varchar, "VARCHAR"),
        (
            "enum_col",
            PgColumnType::Enumeration(EnumerationType::new("a_test_enum".to_string())).into_array(),
            "a_test_enum[]",
        ),
        (
            "char_col",
            PgColumnType::Character.into_array(),
            "\"CHAR\"[]",
        ),
        ("int2_col", PgColumnType::Int2.into_array(), "INT2[]"),
        ("int4_col", PgColumnType::Int4.into_array(), "INT4[]"),
        ("int8_col", PgColumnType::Int8.into_array(), "INT8[]"),
        ("float4_col", PgColumnType::Float4.into_array(), "FLOAT4[]"),
        ("float8_col", PgColumnType::Float8.into_array(), "FLOAT8[]"),
        (
            "numeric_col",
            PgColumnType::Numeric.into_array(),
            "NUMERIC[]",
        ),
        ("boolean_col", PgColumnType::Boolean.into_array(), "BOOL[]"),
        ("text_col", PgColumnType::Text.into_array(), "TEXT[]"),
        (
            "varchar_col",
            PgColumnType::Varchar.into_array(),
            "VARCHAR[]",
        ),
        ("bpchar_col", PgColumnType::Bpchar.into_array(), "CHAR[]"),
        (
            "timestamp_col",
            PgColumnType::Timestamp.into_array(),
            "TIMESTAMP[]",
        ),
        (
            "timestamptz_col",
            PgColumnType::Timestamptz.into_array(),
            "TIMESTAMPTZ[]",
        ),
        ("date_col", PgColumnType::Date.into_array(), "DATE[]"),
        ("time_col", PgColumnType::Time.into_array(), "TIME[]"),
        ("timetz_col", PgColumnType::Timetz.into_array(), "TIMETZ[]"),
        (
            "interval_col",
            PgColumnType::Interval.into_array(),
            "INTERVAL[]",
        ),
        ("bytea_col", PgColumnType::Bytea.into_array(), "BYTEA[]"),
        ("uuid_col", PgColumnType::Uuid.into_array(), "UUID[]"),
        ("json_col", PgColumnType::Json.into_array(), "JSON[]"),
        ("jsonb_col", PgColumnType::Jsonb.into_array(), "JSONB[]"),
        ("inet_col", PgColumnType::Inet.into_array(), "INET[]"),
        ("cidr_col", PgColumnType::Cidr.into_array(), "CIDR[]"),
        (
            "macaddr_col",
            PgColumnType::Macaddr.into_array(),
            "MACADDR[]",
        ),
        ("bit_col", PgColumnType::Bit.into_array(), "BIT[]"),
        ("varbit_col", PgColumnType::Varbit.into_array(), "VARBIT[]"),
        ("xml_col", PgColumnType::Xml.into_array(), "XML[]"),
        (
            "int4range_col",
            PgColumnType::Int4range.into_array(),
            "INT4RANGE[]",
        ),
        (
            "int8range_col",
            PgColumnType::Int8range.into_array(),
            "INT8RANGE[]",
        ),
        (
            "numrange_col",
            PgColumnType::Numrange.into_array(),
            "NUMRANGE[]",
        ),
        (
            "tsrange_col",
            PgColumnType::Tsrange.into_array(),
            "TSRANGE[]",
        ),
        (
            "tstzrange_col",
            PgColumnType::Tstzrange.into_array(),
            "TSTZRANGE[]",
        ),
        (
            "daterange_col",
            PgColumnType::Daterange.into_array(),
            "DATERANGE[]",
        ),
        ("money_col", PgColumnType::Money.into_array(), "MONEY[]"),
        (
            "jsonpath_col",
            PgColumnType::Jsonpath.into_array(),
            "JSONPATH[]",
        ),
        ("tsvector_col", PgColumnType::Text.into_array(), "TEXT[]"),
        ("tsquery_col", PgColumnType::Text.into_array(), "TEXT[]"),
        (
            "inventory_item_col",
            PgColumnType::Composite(postgres_types::CompositeType::new(
                "a_inventory_item".to_string(),
                vec![
                    ("product_id".to_string(), PgColumnType::Uuid),
                    ("name".to_string(), PgColumnType::Text),
                    ("supplier_id".to_string(), PgColumnType::Int4),
                    ("price".to_string(), PgColumnType::Numeric),
                ],
            ))
            .into_array(),
            "a_inventory_item[]",
        ),
        (
            "posint8_col",
            PgColumnType::Domain(Box::new(postgres_types::DomainType::new(
                "posint8".to_string(),
                PgColumnType::Int8,
            )))
            .into_array(),
            "posint8[]",
        ),
        (
            "float4range_col",
            PgColumnType::Range(postgres_types::RangeType::new(
                "float4range".to_string(),
                PgColumnType::Float4,
            ))
            .into_array(),
            "float4range[]",
        ),
        (
            "a_custom_type_range_col",
            PgColumnType::Range(postgres_types::RangeType::new(
                "a_custom_type_range".to_string(),
                PgColumnType::Composite(postgres_types::CompositeType::new(
                    "a_custom_type".to_string(),
                    vec![("val".to_string(), PgColumnType::Int4)],
                )),
            ))
            .into_array(),
            "a_custom_type_range[]",
        ),
        ("vector_col", PgColumnType::Vector.into_array(), "VECTOR[]"),
        (
            "halfvec_col",
            PgColumnType::Halfvec.into_array(),
            "HALFVEC[]",
        ),
        (
            "sparsevec_col",
            PgColumnType::Sparsevec.into_array(),
            "SPARSEVEC[]",
        ),
    ])
}

async fn postgres_array_select_data_type_rows(
    rdbms: &Arc<dyn Rdbms<PostgresType>>,
    db_address: &str,
    expected_columns: Vec<postgres_types::DbColumn>,
    rows: Vec<DbRow<PgValue>>,
) {
    let select_statement = r#"
            SELECT
            id,
            enum_col,
            char_col,
            int2_col,
            int4_col,
            int8_col,
            float4_col,
            float8_col,
            numeric_col,
            boolean_col,
            text_col,
            varchar_col,
            bpchar_col,
            timestamp_col,
            timestamptz_col,
            date_col,
            time_col,
            timetz_col,
            interval_col,
            bytea_col,
            uuid_col,
            json_col,
            jsonb_col,
            inet_col,
            cidr_col,
            macaddr_col,
            bit_col,
            varbit_col,
            xml_col,
            int4range_col,
            int8range_col,
            numrange_col,
            tsrange_col,
            tstzrange_col,
            daterange_col,
            money_col,
            jsonpath_col,
            tsvector_col::text[],
            tsquery_col::text[],
            inventory_item_col,
            posint8_col,
            float4range_col,
            a_custom_type_range_col,
            vector_col,
            halfvec_col,
            sparsevec_col
           FROM array_data_types ORDER BY id ASC;
        "#;

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::without_transaction(vec![
            StatementTest::query_stream_test(
                select_statement,
                vec![],
                Some(expected_columns),
                Some(rows),
            ),
            StatementTest::execute_test("DELETE FROM array_data_types;", vec![], None),
        ]),
    )
    .await;
}

#[test]
async fn postgres_schema_test(postgres: &DockerPostgresRdb, rdbms_service: &RdbmsServiceDefault) {
    let rdbms = rdbms_service.postgres();
    let db_address = postgres.public_connection_string();

    let create_table_statement = r#"
            CREATE TABLE IF NOT EXISTS test1.components
            (
                component_id        varchar(255)    NOT NULL,
                namespace           varchar(255)    NOT NULL,
                name                varchar(255)    NOT NULL,
                PRIMARY KEY (component_id)
            );
        "#;
    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::without_transaction(vec![
            StatementTest::execute_test("CREATE SCHEMA IF NOT EXISTS test1;", vec![], None),
            StatementTest::execute_test(create_table_statement, vec![], None),
            StatementTest::execute_test(
                "SELECT component_id, namespace, name from test1.components",
                vec![],
                Some(0),
            ),
        ]),
    )
    .await;
}

#[test]
async fn mysql_transaction_tests(mysql: &DockerMysqlRdb, rdbms_service: &RdbmsServiceDefault) {
    let db_address = mysql.public_connection_string();
    let rdbms = rdbms_service.mysql();

    let create_table_statement = r#"
            CREATE TABLE IF NOT EXISTS test_users
            (
                user_id             varchar(25)    NOT NULL,
                name                varchar(255)    NOT NULL,
                created_on          timestamp NOT NULL DEFAULT NOW(),
                PRIMARY KEY (user_id)
            );
        "#;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::without_transaction(vec![StatementTest::execute_test(
            create_table_statement,
            vec![],
            None,
        )]),
    )
    .await;

    let insert_statement = r#"
            INSERT INTO test_users
            (user_id, name)
            VALUES
            (?, ?)
        "#;

    let mut rows: Vec<DbRow<MysqlValue>> = Vec::with_capacity(TRANSACTION_ROWS);

    let mut statements: Vec<StatementTest<MysqlType>> = Vec::with_capacity(TRANSACTION_ROWS);

    for i in 0..TRANSACTION_ROWS {
        let params: Vec<MysqlValue> = vec![
            MysqlValue::Varchar(format!("{i:03}")),
            MysqlValue::Varchar(format!("name-{i:03}")),
        ];

        statements.push(StatementTest::execute_test(
            insert_statement,
            params.clone(),
            Some(1),
        ));

        rows.push(DbRow { values: params });
    }

    let select_statement_test = StatementTest::query_test(
        "SELECT user_id, name FROM test_users ORDER BY user_id ASC",
        vec![],
        None,
        Some(rows.clone()),
    );

    statements.push(select_statement_test.clone());

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(statements, TransactionEnd::Commit),
    )
    .await;

    let delete_statement_test = StatementTest::execute_test("DELETE FROM test_users", vec![], None);

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(
            vec![delete_statement_test.clone()],
            TransactionEnd::Rollback,
        ),
    )
    .await;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(
            vec![select_statement_test.with_query_stream_expected(None, Some(rows.clone()))],
            TransactionEnd::Commit,
        ),
    )
    .await;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(vec![delete_statement_test], TransactionEnd::Commit),
    )
    .await;

    rdbms_test(
        rdbms.clone(),
        &db_address,
        RdbmsTest::in_transaction(
            vec![select_statement_test.with_query_expected(Some(vec![]), Some(vec![]))],
            TransactionEnd::None,
        ),
    )
    .await;
}

#[test]
async fn mysql_create_insert_select_test(
    mysql: &DockerMysqlRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = mysql.public_connection_string();
    let rdbms = rdbms_service.mysql();

    mysql_create_data_types_schema(&rdbms, &db_address).await;
    let rows = mysql_insert_data_type_rows(&rdbms, &db_address, DATA_TYPE_ROWS).await;
    mysql_select_data_type_rows(&rdbms, &db_address, mysql_data_type_columns(), rows).await;
}

async fn mysql_create_data_types_schema(rdbms: &Arc<dyn Rdbms<MysqlType>>, db_address: &str) {
    let create_table_statement = r#"
            CREATE TABLE IF NOT EXISTS data_types
            (
              `id` VARCHAR(25) PRIMARY KEY,
              `tinyint_col` TINYINT,
              `smallint_col` SMALLINT,
              `mediumint_col` MEDIUMINT,
              `int_col` INT,
              `bigint_col` BIGINT,
              `float_col` FLOAT,
              `double_col` DOUBLE,
              `decimal_col` DECIMAL(10,2),
              `date_col` DATE,
              `datetime_col` DATETIME,
              `timestamp_col` TIMESTAMP,
              `year_col` YEAR,
              `char_col` CHAR(10),
              `varchar_col` VARCHAR(255),
              `tinytext_col` TINYTEXT,
              `text_col` TEXT,
              `mediumtext_col` MEDIUMTEXT,
              `longtext_col` LONGTEXT,
              `binary_col` BINARY(6),
              `varbinary_col` VARBINARY(255),
              `tinyblob_col` TINYBLOB,
              `blob_col` BLOB,
              `mediumblob_col` MEDIUMBLOB,
              `longblob_col` LONGBLOB,
              `enum_col` ENUM('value1', 'value2', 'value3'),
              `set_col` SET('value1', 'value2', 'value3'),
              `json_col` JSON,
              `bit_col` BIT(3),
              `tinyint_unsigned_col` TINYINT UNSIGNED,
              `smallint_unsigned_col` SMALLINT UNSIGNED,
              `mediumint_unsigned_col` MEDIUMINT UNSIGNED,
              `int_unsigned_col` INT UNSIGNED,
              `bigint_unsigned_col` BIGINT UNSIGNED,
              `time_col` TIME
            );
        "#;

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::without_transaction(vec![StatementTest::execute_test(
            create_table_statement,
            vec![],
            None,
        )]),
    )
    .await;
}

async fn mysql_insert_data_type_rows(
    rdbms: &Arc<dyn Rdbms<MysqlType>>,
    db_address: &str,
    count: usize,
) -> Vec<DbRow<MysqlValue>> {
    let insert_statement = r#"
            INSERT INTO data_types (
              id,
              tinyint_col, smallint_col, mediumint_col, int_col, bigint_col,
              float_col, double_col, decimal_col, date_col, datetime_col,
              timestamp_col, char_col, varchar_col, tinytext_col,
              text_col, mediumtext_col, longtext_col, binary_col, varbinary_col,
              tinyblob_col, blob_col, mediumblob_col, longblob_col, enum_col,
              set_col, json_col, bit_col,
              tinyint_unsigned_col, smallint_unsigned_col,
              mediumint_unsigned_col, int_unsigned_col, bigint_unsigned_col,
              year_col, time_col
            ) VALUES (
              ?,
              ?, ?, ?, ?, ?,
              ?, ?, ?, ?, ?,
              ?, ?, ?, ?,
              ?, ?, ?, ?, ?,
              ?, ?, ?, ?, ?,
              ?, ?, ?,
              ?, ?, ?, ?, ?,
              ?, ?
            );
        "#;

    let mut rows: Vec<DbRow<MysqlValue>> = Vec::with_capacity(count);
    let mut statements: Vec<StatementTest<MysqlType>> = Vec::with_capacity(count);
    for i in 0..count {
        let mut params: Vec<MysqlValue> = vec![MysqlValue::Varchar(format!("{i:03}"))];

        if i % 2 == 0 {
            params.append(&mut vec![
                MysqlValue::Tinyint(1),
                MysqlValue::Smallint(2),
                MysqlValue::Mediumint(3),
                MysqlValue::Int(4),
                MysqlValue::Bigint(5),
                MysqlValue::Float(6.0),
                MysqlValue::Double(7.0),
                MysqlValue::Decimal(BigDecimal::from_str("80.00").unwrap()),
                MysqlValue::Date(date((2030 + i as i32) as i16, 10, 12)),
                MysqlValue::Datetime(utc_timestamp((2023 + i as i32) as i16, 1, 1, 10, 20, 30)),
                MysqlValue::Timestamp(utc_timestamp((2023 + i as i32) as i16, 1, 1, 10, 20, 30)),
                MysqlValue::Fixchar("0123456789".to_string()),
                MysqlValue::Varchar(format!("name-{}", Uuid::new_v4())),
                MysqlValue::Tinytext("Tinytext".to_string()),
                MysqlValue::Text("text".to_string()),
                MysqlValue::Mediumtext("Mediumtext".to_string()),
                MysqlValue::Longtext("Longtext".to_string()),
                MysqlValue::Binary(vec![66, 105, 110, 97, 114, 121]),
                MysqlValue::Varbinary("Varbinary".as_bytes().to_vec()),
                MysqlValue::Tinyblob("Tinyblob".as_bytes().to_vec()),
                MysqlValue::Blob("Blob".as_bytes().to_vec()),
                MysqlValue::Mediumblob("Mediumblob".as_bytes().to_vec()),
                MysqlValue::Longblob("Longblob".as_bytes().to_vec()),
                MysqlValue::Enumeration("value2".to_string()),
                MysqlValue::Set("value1,value2".to_string()),
                MysqlValue::Json(
                    json!(
                           {
                              "id": i
                           }
                    )
                    .to_string(),
                ),
                MysqlValue::Bit(BitVec::from_iter([true, false, false])),
                MysqlValue::TinyintUnsigned(10),
                MysqlValue::SmallintUnsigned(20),
                MysqlValue::MediumintUnsigned(30),
                MysqlValue::IntUnsigned(40),
                MysqlValue::BigintUnsigned(50),
                MysqlValue::Year(2020),
                MysqlValue::Time(time(1, 20, 30, 0)),
            ]);
        } else {
            for _ in 0..34 {
                params.push(MysqlValue::Null);
            }
        };

        statements.push(StatementTest::execute_test(
            insert_statement,
            params.clone(),
            Some(1),
        ));

        let values = params
            .into_iter()
            .map(|v| match v {
                MysqlValue::Mediumtext(v) => MysqlValue::Text(v),
                MysqlValue::Longtext(v) => MysqlValue::Text(v),
                MysqlValue::Tinytext(v) => MysqlValue::Text(v),
                MysqlValue::Mediumblob(v) => MysqlValue::Blob(v),
                MysqlValue::Longblob(v) => MysqlValue::Blob(v),
                MysqlValue::Tinyblob(v) => MysqlValue::Blob(v),
                MysqlValue::Set(v) => MysqlValue::Fixchar(v),
                _ => v,
            })
            .collect();

        rows.push(DbRow { values });
    }

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::in_transaction(statements, TransactionEnd::Commit),
    )
    .await;

    rows
}

fn mysql_data_type_columns() -> Vec<mysql_types::DbColumn> {
    mysql_columns([
        ("id", MysqlColumnType::Varchar, "VARCHAR"),
        ("tinyint_col", MysqlColumnType::Tinyint, "TINYINT"),
        ("smallint_col", MysqlColumnType::Smallint, "SMALLINT"),
        ("mediumint_col", MysqlColumnType::Mediumint, "MEDIUMINT"),
        ("int_col", MysqlColumnType::Int, "INT"),
        ("bigint_col", MysqlColumnType::Bigint, "BIGINT"),
        ("float_col", MysqlColumnType::Float, "FLOAT"),
        ("double_col", MysqlColumnType::Double, "DOUBLE"),
        ("decimal_col", MysqlColumnType::Decimal, "DECIMAL"),
        ("date_col", MysqlColumnType::Date, "DATE"),
        ("datetime_col", MysqlColumnType::Datetime, "DATETIME"),
        ("timestamp_col", MysqlColumnType::Timestamp, "TIMESTAMP"),
        ("char_col", MysqlColumnType::Fixchar, "CHAR"),
        ("varchar_col", MysqlColumnType::Varchar, "VARCHAR"),
        ("tinytext_col", MysqlColumnType::Text, "TEXT"),
        ("text_col", MysqlColumnType::Text, "TEXT"),
        ("mediumtext_col", MysqlColumnType::Text, "TEXT"),
        ("longtext_col", MysqlColumnType::Text, "TEXT"),
        ("binary_col", MysqlColumnType::Binary, "BINARY"),
        ("varbinary_col", MysqlColumnType::Varbinary, "VARBINARY"),
        ("tinyblob_col", MysqlColumnType::Blob, "BLOB"),
        ("blob_col", MysqlColumnType::Blob, "BLOB"),
        ("mediumblob_col", MysqlColumnType::Blob, "BLOB"),
        ("longblob_col", MysqlColumnType::Blob, "BLOB"),
        ("enum_col", MysqlColumnType::Enumeration, "ENUM"),
        ("set_col", MysqlColumnType::Fixchar, "CHAR"),
        ("json_col", MysqlColumnType::Json, "JSON"),
        ("bit_col", MysqlColumnType::Bit, "BIT"),
        (
            "tinyint_unsigned_col",
            MysqlColumnType::TinyintUnsigned,
            "TINYINT UNSIGNED",
        ),
        (
            "smallint_unsigned_col",
            MysqlColumnType::SmallintUnsigned,
            "SMALLINT UNSIGNED",
        ),
        (
            "mediumint_unsigned_col",
            MysqlColumnType::MediumintUnsigned,
            "MEDIUMINT UNSIGNED",
        ),
        (
            "int_unsigned_col",
            MysqlColumnType::IntUnsigned,
            "INT UNSIGNED",
        ),
        (
            "bigint_unsigned_col",
            MysqlColumnType::BigintUnsigned,
            "BIGINT UNSIGNED",
        ),
        ("year_col", MysqlColumnType::Year, "YEAR"),
        ("time_col", MysqlColumnType::Time, "TIME"),
    ])
}

async fn mysql_select_data_type_rows(
    rdbms: &Arc<dyn Rdbms<MysqlType>>,
    db_address: &str,
    expected_columns: Vec<mysql_types::DbColumn>,
    rows: Vec<DbRow<MysqlValue>>,
) {
    let select_statement = r#"
            SELECT
              id,
              tinyint_col, smallint_col, mediumint_col, int_col, bigint_col,
              float_col, double_col, decimal_col, date_col, datetime_col,
              timestamp_col, char_col, varchar_col, tinytext_col,
              text_col, mediumtext_col, longtext_col, binary_col, varbinary_col,
              tinyblob_col, blob_col, mediumblob_col, longblob_col, enum_col,
              set_col, json_col, bit_col,
              tinyint_unsigned_col, smallint_unsigned_col,
              mediumint_unsigned_col, int_unsigned_col, bigint_unsigned_col,
              year_col, time_col
           FROM data_types ORDER BY id ASC;
        "#;

    rdbms_test(
        rdbms.clone(),
        db_address,
        RdbmsTest::without_transaction(vec![
            StatementTest::query_stream_test(
                select_statement,
                vec![],
                Some(expected_columns),
                Some(rows),
            ),
            StatementTest::execute_test("DELETE FROM data_types;", vec![], None),
        ]),
    )
    .await;
}

async fn execute_rdbms_test<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    pool_key: &RdbmsPoolKey,
    agent_id: &AgentId,
    test: RdbmsTest<T>,
) -> ExecutedTest<T> {
    let mut results: Vec<Result<StatementResult<T>, RdbmsError>> =
        Vec::with_capacity(test.statements.len());
    let mut transaction_id: Option<TransactionId> = None;
    if let Some(te) = test.transaction_end {
        let transaction = rdbms
            .begin_transaction(pool_key, agent_id)
            .await
            .expect("New transaction expected");
        transaction_id = Some(transaction.transaction_id());
        for st in test.statements {
            match st.action {
                StatementAction::Execute(_) => {
                    let result = transaction.execute(st.statement, st.params).await;
                    results.push(result.map(StatementResult::Execute));
                }
                StatementAction::Query(_) => {
                    let result = transaction.query(st.statement, st.params).await;
                    results.push(result.map(StatementResult::Query));
                }
                StatementAction::QueryStream(_) => {
                    match transaction.query_stream(st.statement, st.params).await {
                        Ok(result_set) => {
                            let result = DbResult::from(result_set).await;
                            results.push(result.map(StatementResult::Query));
                        }
                        Err(e) => {
                            results.push(Err(e));
                        }
                    }
                }
            }
        }
        match te {
            TransactionEnd::Commit => {
                transaction
                    .pre_commit()
                    .await
                    .expect("Transaction pre commit");
                transaction.commit().await.expect("Transaction commit")
            }
            TransactionEnd::Rollback => {
                transaction
                    .pre_rollback()
                    .await
                    .expect("Transaction pre rollback");
                transaction.rollback().await.expect("Transaction rollback")
            }
            TransactionEnd::None => (),
        }
    } else {
        for st in test.statements {
            match st.action {
                StatementAction::Execute(_) => {
                    let result = rdbms
                        .execute(pool_key, agent_id, st.statement, st.params)
                        .await;
                    results.push(result.map(StatementResult::Execute));
                }
                StatementAction::Query(_) => {
                    let result = rdbms
                        .query(pool_key, agent_id, st.statement, st.params)
                        .await;
                    results.push(result.map(StatementResult::Query));
                }
                StatementAction::QueryStream(_) => {
                    match rdbms
                        .query_stream(pool_key, agent_id, st.statement, st.params)
                        .await
                    {
                        Ok(result_set) => {
                            let result = DbResult::from(result_set).await;
                            results.push(result.map(StatementResult::Query));
                        }
                        Err(e) => {
                            results.push(Err(e));
                        }
                    }
                }
            }
        }
    }

    ExecutedTest {
        transaction_id,
        results,
    }
}

async fn rdbms_test<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    db_address: &str,
    test: RdbmsTest<T>,
) {
    let Connection { agent_id, pool_key } = connect(&rdbms, db_address).await;
    let ExecutedTest {
        transaction_id,
        results,
    } = execute_rdbms_test::<T>(rdbms.clone(), &pool_key, &agent_id, test.clone()).await;

    check_transaction(
        rdbms.clone(),
        &pool_key,
        &agent_id,
        test.transaction_end.clone(),
        transaction_id,
    )
    .await;

    check_test_results::<T>(&agent_id, test, results);

    // Removing the connection leaves no pool entry for the agent.
    let _ = rdbms.remove(&pool_key, &agent_id).await;
    let exists = rdbms.exists(&pool_key, &agent_id).await;
    assert!(!exists);
}

async fn check_transaction<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    pool_key: &RdbmsPoolKey,
    agent_id: &AgentId,
    transaction_end: Option<TransactionEnd>,
    transaction_id: Option<TransactionId>,
) {
    if let Some(te) = transaction_end {
        assert!(
            transaction_id.is_some(),
            "transaction id for worker {agent_id} is some"
        );
        let transaction_id = transaction_id.unwrap();
        let transaction_status = rdbms
            .get_transaction_status(pool_key, agent_id, &transaction_id)
            .await;
        assert!(
            transaction_status.is_ok(),
            "transaction status for worker {agent_id} is ok"
        );
        let transaction_status = transaction_status.unwrap();
        match te {
            TransactionEnd::Commit => {
                assert_eq!(
                    transaction_status,
                    RdbmsTransactionStatus::Committed,
                    "transaction status for worker {agent_id} is committed"
                );
            }
            TransactionEnd::Rollback => {
                assert_eq!(
                    transaction_status,
                    RdbmsTransactionStatus::RolledBack,
                    "transaction status for worker {agent_id} is rolled back"
                );
            }
            TransactionEnd::None => (),
        }

        let result = rdbms
            .cleanup_transaction(pool_key, agent_id, &transaction_id)
            .await;
        assert!(
            result.is_ok(),
            "transaction cleanup for worker {agent_id} is ok"
        );

        if PostgresType.type_id() != TypeId::of::<T>() {
            let transaction_status = rdbms
                .get_transaction_status(pool_key, agent_id, &transaction_id)
                .await;
            assert!(
                transaction_status.is_ok(),
                "transaction status for worker {agent_id} is ok"
            );
            let transaction_status = transaction_status.unwrap();
            assert_eq!(
                transaction_status,
                RdbmsTransactionStatus::NotFound,
                "transaction status for worker {agent_id} is cleaned up"
            );
        }
    }
}

fn check_test_results<T: RdbmsType>(
    agent_id: &AgentId,
    test: RdbmsTest<T>,
    results: Vec<Result<StatementResult<T>, RdbmsError>>,
) {
    for (i, st) in test.statements.into_iter().enumerate() {
        match st.action {
            StatementAction::Execute(expected) if expected.expected.is_some() => {
                match results.get(i).cloned() {
                    Some(Ok(StatementResult::Execute(result))) => {
                        if let Some(expected) = expected.expected {
                            assert_eq!(
                                result, expected,
                                "execute result for worker {agent_id} and test statement with index {i} match"
                            );
                        }
                    }
                    v => {
                        info!(
                            "execute result for worker {agent_id} and test statement with index {i}, statement: {}, error: {:?}",
                            st.statement, v
                        );
                        panic!(
                            "execute result for worker {agent_id} and test statement with index {i} is error or not found"
                        );
                    }
                }
            }
            StatementAction::Query(expected)
                if expected.expected_columns.is_some() || expected.expected_rows.is_some() =>
            {
                match results.get(i).cloned() {
                    Some(Ok(StatementResult::Query(result))) => {
                        if let Some(expected_columns) = expected.expected_columns {
                            assert_eq!(
                                result.columns, expected_columns,
                                "query result columns for worker {agent_id} and test statement with index {i} match"
                            );
                        }
                        if let Some(expected_rows) = expected.expected_rows {
                            assert_eq!(
                                result.rows, expected_rows,
                                "query result rows for worker {agent_id} and test statement with index {i} match"
                            );
                        }
                    }
                    v => {
                        info!(
                            "query result for worker {agent_id} and test statement with index {i}, statement: {}, error: {:?}",
                            st.statement, v
                        );
                        panic!(
                            "query result for worker {agent_id} and test statement with index {i} is error or not found"
                        );
                    }
                }
            }
            StatementAction::QueryStream(expected)
                if expected.expected_columns.is_some() || expected.expected_rows.is_some() =>
            {
                match results.get(i).cloned() {
                    Some(Ok(StatementResult::Query(result))) => {
                        if let Some(expected_columns) = expected.expected_columns {
                            assert_eq!(
                                result.columns, expected_columns,
                                "query stream result columns for worker {agent_id} and test statement with index {i} match"
                            );
                        }
                        if let Some(expected_rows) = expected.expected_rows {
                            assert_eq!(
                                result.rows, expected_rows,
                                "query stream result rows for worker {agent_id} and test statement with index {i} match"
                            );
                        }
                    }
                    v => {
                        info!(
                            "query stream result for worker {agent_id} and test statement with index {i}, statement: {}, error: {:?}",
                            st.statement, v
                        );
                        panic!(
                            "query stream result for worker {agent_id} and test statement with index {i} is error or not found"
                        );
                    }
                }
            }
            _ => (),
        }
    }
}

#[test]
async fn postgres_connection_err_test(rdbms_service: &RdbmsServiceDefault) {
    rdbms_connection_err_test(
        rdbms_service.postgres(),
        "pg://user:password@localhost:3506",
        RdbmsError::ConnectionFailure("scheme 'pg' in url is invalid".to_string()),
    )
    .await;

    rdbms_connection_err_test(
        rdbms_service.postgres(),
        "postgres://user:password@localhost:5999",
        RdbmsError::ConnectionFailure(
            "pool timed out while waiting for an open connection".to_string(),
        ),
    )
    .await
}

#[test]
async fn postgres_temporal_decoding_rejects_out_of_range_values(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let rdbms = rdbms_service.postgres();
    let agent_id = new_agent_id();
    let key = rdbms
        .create(&postgres.public_connection_string(), &agent_id)
        .await
        .unwrap();

    for expression in [
        "'10000-01-01'::date",
        "'10000-01-01'::timestamp",
        "'10000-01-01 UTC'::timestamptz",
        "ARRAY['10000-01-01'::date]",
        "ARRAY['10000-01-01'::timestamp]",
        "ARRAY['10000-01-01 UTC'::timestamptz]",
        "daterange('10000-01-01', NULL)",
        "tsrange('10000-01-01', NULL)",
        "tstzrange('10000-01-01 UTC', NULL)",
        "ARRAY[daterange(NULL, '10000-01-01')]",
        "ARRAY[tsrange(NULL, '10000-01-01')]",
        "ARRAY[tstzrange(NULL, '10000-01-01 UTC')]",
        "'infinity'::date",
        "'-infinity'::timestamp",
    ] {
        let statement = format!("SELECT {expression}");
        let result = rdbms.query(&key, &agent_id, &statement, vec![]).await;
        assert!(
            matches!(&result, Err(RdbmsError::QueryResponseFailure(_))),
            "{statement} must return a response error, got {result:?}"
        );
    }

    for expression in [
        "'1969-12-31 23:59:59.999999'::timestamp",
        "ARRAY['1969-12-31 23:59:59.999999 UTC'::timestamptz]",
        "daterange('1969-12-31', NULL)",
        "ARRAY[tsrange(NULL, '1969-12-31 23:59:59.999999')]",
        "'empty'::tstzrange",
        "NULL::date, NULL::timestamp, NULL::daterange",
    ] {
        let statement = format!("SELECT {expression}");
        let result = rdbms.query(&key, &agent_id, &statement, vec![]).await;
        assert!(result.is_ok(), "{statement} must decode, got {result:?}");
    }
    assert!(rdbms.remove(&key, &agent_id).await);
}

#[test]
async fn postgres_repository_datetime_decoding_rejects_out_of_range_values(
    postgres: &DockerPostgresRdb,
) {
    let pool = sqlx::PgPool::connect(&postgres.public_connection_string())
        .await
        .unwrap();
    for expression in ["'10000-01-01'::timestamp", "'infinity'::timestamp"] {
        let result = sqlx::query_scalar::<_, SqlDateTime>(&format!("SELECT {expression}"))
            .fetch_one(&pool)
            .await;
        assert!(
            matches!(&result, Err(sqlx::Error::ColumnDecode { .. })),
            "{expression} must return a decode error, got {result:?}"
        );
    }
    let actual: SqlDateTime = sqlx::query_scalar("SELECT '1969-12-31 23:59:59.999999'::timestamp")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        actual.into_utc(),
        Timestamp::from_nanosecond(-1_000).unwrap()
    );
    pool.close().await;
}

#[test]
async fn postgres_query_err_test(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = postgres.public_connection_string();
    let rdbms = rdbms_service.postgres();

    rdbms_query_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT * FROM xxx",
        vec![],
        RdbmsError::QueryExecutionFailure(
            "error returned from database: relation \"xxx\" does not exist".to_string(),
        ),
    )
    .await;
    rdbms_query_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT 'a fat cat sat on a mat and ate a fat rat'::tsvector;",
        vec![],
        RdbmsError::QueryResponseFailure("Column type 'TSVECTOR' is not supported".to_string()),
    )
    .await;

    rdbms_query_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT 1",
        vec![PgValue::Array(vec![
            PgValue::Text("tag1".to_string()),
            PgValue::Int8(0),
        ])],
        RdbmsError::QueryParameterFailure(
            "Array element '0' with index 1 has different type than expected (value do not have 'text' type)".to_string(),
        ),
    )
        .await;
}

#[test]
async fn postgres_execute_err_test(
    postgres: &DockerPostgresRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = postgres.public_connection_string();
    let rdbms = rdbms_service.postgres();

    rdbms_execute_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT * FROM xxx",
        vec![],
        RdbmsError::QueryExecutionFailure(
            "error returned from database: relation \"xxx\" does not exist".to_string(),
        ),
    )
    .await;

    rdbms_execute_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT 1",
        vec![PgValue::Array(vec![
            PgValue::Text("tag1".to_string()),
            PgValue::Int8(0),
        ])],
        RdbmsError::QueryParameterFailure(
            "Array element '0' with index 1 has different type than expected (value do not have 'text' type)".to_string(),
        ),
    )
        .await;
}

#[test]
async fn mysql_query_err_test(mysql: &DockerMysqlRdb, rdbms_service: &RdbmsServiceDefault) {
    let db_address = mysql.public_connection_string();
    let rdbms = rdbms_service.mysql();

    rdbms_query_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT * FROM xxx",
        vec![],
        RdbmsError::QueryExecutionFailure(
            "error returned from database: 1146 (42S02): Table 'mysql.xxx' doesn't exist"
                .to_string(),
        ),
    )
    .await;

    rdbms_query_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT Point(56.7, 53.34);",
        vec![],
        RdbmsError::QueryResponseFailure("Column type 'GEOMETRY' is not supported".to_string()),
    )
    .await;
}

#[test]
async fn mysql_execute_err_test(mysql: &DockerMysqlRdb, rdbms_service: &RdbmsServiceDefault) {
    let db_address = mysql.public_connection_string();
    let rdbms = rdbms_service.mysql();

    rdbms_execute_err_test(
        rdbms.clone(),
        &db_address,
        "SELECT * FROM xxx",
        vec![],
        RdbmsError::QueryExecutionFailure(
            "error returned from database: 1146 (42S02): Table 'mysql.xxx' doesn't exist"
                .to_string(),
        ),
    )
    .await;
}

#[test]
async fn mysql_connection_err_test(rdbms_service: &RdbmsServiceDefault) {
    rdbms_connection_err_test(
        rdbms_service.mysql(),
        "msql://user:password@localhost:3506",
        RdbmsError::ConnectionFailure("scheme 'msql' in url is invalid".to_string()),
    )
    .await;

    rdbms_connection_err_test(
        rdbms_service.mysql(),
        "mysql://user:password@localhost:3506",
        RdbmsError::ConnectionFailure(
            "pool timed out while waiting for an open connection".to_string(),
        ),
    )
    .await;
}

#[test]
#[timeout("60s")]
async fn postgres_connection_of_a_cancelled_caller_does_not_block_the_next_caller(
    rdbms_service: &RdbmsServiceDefault,
) {
    rdbms_cancelled_connection_test(rdbms_service.postgres(), "postgres").await;
}

#[test]
#[timeout("60s")]
async fn mysql_connection_of_a_cancelled_caller_does_not_block_the_next_caller(
    rdbms_service: &RdbmsServiceDefault,
) {
    rdbms_cancelled_connection_test(rdbms_service.mysql(), "mysql").await;
}

/// The server accepts the connection of the first caller and does not answer it. The caller is
/// cancelled at that point. The server then closes every connection, so the next caller must get
/// a connection failure instead of waiting for the cancelled one.
async fn rdbms_cancelled_connection_test<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    scheme: &str,
) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let db_address = format!("{scheme}://user:password@127.0.0.1:{port}/db");

    let first = tokio::spawn({
        let rdbms = rdbms.clone();
        let db_address = db_address.clone();
        async move { rdbms.create(&db_address, &new_agent_id()).await }
    });
    let (first_connection, _) = within(
        GATE_TIMEOUT,
        "the connection of the first caller",
        server.accept(),
    )
    .await
    .unwrap()
    .unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    drop(first_connection);
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok((connection, _)) = server.accept().await {
            drop(connection);
        }
    }));

    let result = within(
        SETTLE_TIMEOUT,
        "the answer to the next caller",
        rdbms.create(&db_address, &new_agent_id()),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(RdbmsError::ConnectionFailure(_))),
        "{result:?}"
    );
}

/// A backup lock stalls the creation of the transaction table, which the MySQL pool creation
/// runs on its first connection. The pool creation must fail within the acquire timeout, so
/// that the callers of the address get an answer and a caller after the lock gets a pool.
#[test]
#[timeout("120s")]
async fn mysql_pool_creation_under_a_backup_lock_fails_and_the_next_caller_retries(
    #[tagged_as("backup_lock")] mysql: &DockerMysqlRdb,
    rdbms_service: &RdbmsServiceDefault,
) {
    let db_address = mysql.public_connection_string();
    let rdbms = rdbms_service.mysql();
    let mut backup = MySqlConnection::connect(&db_address).await.unwrap();
    sqlx::raw_sql("LOCK INSTANCE FOR BACKUP")
        .execute(&mut backup)
        .await
        .unwrap();

    let result = within(
        SETTLE_TIMEOUT,
        "the pool creation under the backup lock",
        rdbms.create(&db_address, &new_agent_id()),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(RdbmsError::ConnectionFailure(_))),
        "{result:?}"
    );

    sqlx::raw_sql("UNLOCK INSTANCE")
        .execute(&mut backup)
        .await
        .unwrap();
    let result = within(
        SETTLE_TIMEOUT,
        "the pool creation after the backup lock",
        rdbms.create(&db_address, &new_agent_id()),
    )
    .await
    .unwrap();
    assert!(
        result.is_ok(),
        "a failed pool creation leaves no entry that blocks the next caller: {result:?}"
    );
}

async fn rdbms_connection_err_test<T: RdbmsType>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    db_address: &str,
    expected: RdbmsError,
) {
    let agent_id = new_agent_id();
    let result = rdbms.create(db_address, &agent_id).await;

    assert!(result.is_err(), "connection to {db_address} is error");

    let error = result.err().unwrap();
    assert_eq!(
        error, expected,
        "connection error for {db_address} - response error match"
    );
}

async fn rdbms_query_err_test<T: RdbmsType>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    db_address: &str,
    query: &str,
    params: Vec<T::DbValue>,
    expected: RdbmsError,
) {
    let Connection { agent_id, pool_key } = connect(&rdbms, db_address).await;

    let result = rdbms
        .query_stream(&pool_key, &agent_id, query, params)
        .await;

    assert!(
        result.is_err(),
        "query {} (executed on {}) - result is error",
        query,
        pool_key
    );

    let error = result.err().unwrap();
    assert_eq!(
        error, expected,
        "query {} (executed on {}) - result error match",
        query, pool_key
    );

    let _ = rdbms.remove(&pool_key, &agent_id).await;
}

async fn rdbms_execute_err_test<T: RdbmsType>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    db_address: &str,
    query: &str,
    params: Vec<T::DbValue>,
    expected: RdbmsError,
) {
    let Connection { agent_id, pool_key } = connect(&rdbms, db_address).await;

    let result = rdbms.execute(&pool_key, &agent_id, query, params).await;

    assert!(
        result.is_err(),
        "query {} (executed on {}) - result is error",
        query,
        pool_key
    );

    let error = result.err().unwrap();
    assert_eq!(
        error, expected,
        "query {} (executed on {}) - result error match",
        query, pool_key
    );

    let _ = rdbms.remove(&pool_key, &agent_id).await;
}

#[test]
fn test_rdbms_pool_key_masked_address() {
    let key = RdbmsPoolKey::from("mysql://user:password@localhost:3306").unwrap();
    assert_eq!(key.masked_address(), "mysql://user:*****@localhost:3306");
    let key = RdbmsPoolKey::from("mysql://user@localhost:3306").unwrap();
    assert_eq!(key.masked_address(), "mysql://user@localhost:3306");
    let key = RdbmsPoolKey::from("mysql://localhost:3306").unwrap();
    assert_eq!(key.masked_address(), "mysql://localhost:3306");
    let key =
        RdbmsPoolKey::from("postgres://user:password@localhost:5432?abc=xyz&def=xyz").unwrap();
    assert_eq!(
        key.masked_address(),
        "postgres://user:*****@localhost:5432?abc=xyz&def=xyz"
    );
    let key =
        RdbmsPoolKey::from("postgres://user:password@localhost:5432?abc=xyz&secret=xyz").unwrap();
    assert_eq!(
        key.masked_address(),
        "postgres://user:*****@localhost:5432?abc=xyz&secret=*****"
    );
}

#[test]
async fn mysql_par_test(mysql: &DockerMysqlRdb, rdbms_service: &RdbmsServiceDefault) {
    let db_address = mysql.public_connection_string();
    let rdbms = rdbms_service.mysql();
    let mut db_addresses =
        create_test_databases(rdbms.clone(), &db_address, "test_db", 3, |db_name| {
            mysql.public_connection_string_to_db(&db_name)
        })
        .await;
    db_addresses.push(db_address);

    rdbms_par_test(
        rdbms,
        db_addresses,
        3,
        RdbmsTest::without_transaction(vec![StatementTest::execute_test(
            "SELECT 1",
            vec![],
            Some(0),
        )]),
    )
    .await
}

#[test]
async fn postgres_par_test(postgres: &DockerPostgresRdb, rdbms_service: &RdbmsServiceDefault) {
    let db_address = postgres.public_connection_string();
    let rdbms = rdbms_service.postgres();
    let mut db_addresses =
        create_test_databases(rdbms.clone(), &db_address, "test_db", 3, |db_name| {
            postgres.public_connection_string_to_db(&db_name)
        })
        .await;
    db_addresses.push(db_address);

    rdbms_par_test(
        rdbms,
        db_addresses,
        3,
        RdbmsTest::without_transaction(vec![StatementTest::execute_test(
            "SELECT 1",
            vec![],
            Some(1),
        )]),
    )
    .await
}

async fn create_test_databases<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    db_address: &str,
    db_name_prefix: &str,
    count: u8,
    to_db_address: impl Fn(String) -> String,
) -> Vec<String> {
    let Connection { agent_id, pool_key } = connect(&rdbms, db_address).await;

    let mut values: Vec<String> = Vec::with_capacity(count as usize);

    for i in 0..count {
        let db_name = format!("{db_name_prefix}_{i}");

        let r = rdbms
            .execute(
                &pool_key,
                &agent_id,
                &format!("CREATE DATABASE {db_name}"),
                vec![],
            )
            .await;

        assert!(r.is_ok(), "db creation {} is ok", db_name);

        let address = to_db_address(db_name);
        values.push(address);
    }

    let _ = rdbms.remove(&pool_key, &agent_id).await;

    values
}

async fn rdbms_par_test<T: RdbmsType + 'static>(
    rdbms: Arc<dyn Rdbms<T> + Send + Sync>,
    db_addresses: Vec<String>,
    count: u8,
    test: RdbmsTest<T>,
) {
    let mut fibers = JoinSet::new();
    for db_address in &db_addresses {
        for _ in 0..count {
            let rdbms_clone = rdbms.clone();
            let db_address_clone = db_address.clone();
            let test_clone = test.clone();
            let _ = fibers.spawn(
                async move {
                    let agent_id = new_agent_id();

                    let connection = rdbms_clone.create(&db_address_clone, &agent_id).await;

                    let pool_key = connection.unwrap();

                    let ExecutedTest {
                        transaction_id,
                        results,
                    } = execute_rdbms_test(rdbms_clone.clone(), &pool_key, &agent_id, test_clone)
                        .await;

                    (agent_id, pool_key, transaction_id, results)
                }
                .in_current_span(),
            );
        }
    }

    let mut workers_results: HashMap<AgentId, Vec<Result<StatementResult<T>, RdbmsError>>> =
        HashMap::new();
    let mut workers_pools: HashMap<AgentId, RdbmsPoolKey> = HashMap::new();
    let mut workers_transactions: HashMap<AgentId, Option<TransactionId>> = HashMap::new();

    while let Some(res) = fibers.join_next().await {
        let (agent_id, pool_key, transaction_id, result_execute) = res.unwrap();
        workers_results.insert(agent_id, result_execute);
        workers_pools.insert(agent_id, pool_key);
        workers_transactions.insert(agent_id, transaction_id);
    }

    if test.transaction_end.is_some() {
        for (agent_id, transaction_id) in workers_transactions.clone() {
            let pool_key = workers_pools.get(&agent_id).unwrap().clone();
            check_transaction(
                rdbms.clone(),
                &pool_key,
                &agent_id,
                test.transaction_end.clone(),
                transaction_id,
            )
            .await;
        }
    }

    let rdbms_status = rdbms.status().await;

    for (agent_id, pool_key) in workers_pools.clone() {
        let _ = rdbms.remove(&pool_key, &agent_id).await;
    }

    let pool_keys = db_addresses
        .iter()
        .map(|a| RdbmsPoolKey::from(a.as_str()))
        .collect::<Result<Vec<RdbmsPoolKey>, String>>();

    assert!(pool_keys.is_ok(), "pool keys are ok");
    assert!(
        pool_keys
            .unwrap()
            .iter()
            .all(|key| rdbms_status.pools.contains_key(key)),
        "pool keys match"
    );

    for (agent_id, pool_key) in workers_pools {
        let agent_ids = rdbms_status.pools.get(&pool_key);

        assert!(
            agent_ids.is_some_and(|ids| ids.contains(&agent_id)),
            "worker {agent_id} found in pool {pool_key}"
        );
    }

    for (agent_id, result) in workers_results {
        check_test_results(&agent_id, test.clone(), result);
    }
}

fn new_agent_id() -> AgentId {
    crate::fresh_owned_agent_id().agent_id
}
