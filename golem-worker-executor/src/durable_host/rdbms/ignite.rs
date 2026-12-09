// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::rdbms::{
    FromRdbmsValue, RdbmsConnection, RdbmsDurabilityPairs, RdbmsResultStreamEntry,
    RdbmsTransactionEntry, db_connection_drop, db_result_stream_drop, open_db_connection, ops,
};
use crate::preview2::golem::rdbms::ignite2::{
    DbColumn, DbResult, DbRow, DbValue, Error, Host, HostDbConnection, HostDbConnectionWithStore,
    HostDbResultStream, HostDbResultStreamWithStore, HostDbTransaction, HostDbTransactionWithStore,
};
use crate::services::rdbms::ignite::IgniteType;
use crate::services::rdbms::ignite::types as ignite_types;
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::host_functions::*;
use std::str::FromStr;
use wasmtime::component::{Accessor, HasSelf, Resource, ResourceTable};

impl RdbmsDurabilityPairs for IgniteType {
    const ENGINE: crate::durable_host::authorization::targets::RdbmsEngine =
        crate::durable_host::authorization::targets::RdbmsEngine::Ignite;
    type ConnBeginTransaction = RdbmsIgnite2DbConnectionBeginTransaction;
    type ConnExecute = RdbmsIgnite2DbConnectionExecute;
    type ConnQuery = RdbmsIgnite2DbConnectionQuery;
    type ConnQueryStream = RdbmsIgnite2DbConnectionQueryStream;
    type TxnExecute = RdbmsIgnite2DbTransactionExecute;
    type TxnQuery = RdbmsIgnite2DbTransactionQuery;
    type TxnQueryStream = RdbmsIgnite2DbTransactionQueryStream;
    type StreamGetColumns = RdbmsIgnite2DbResultStreamGetColumns;
    type StreamGetNext = RdbmsIgnite2DbResultStreamGetNext;
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

pub type Ignite2DbConnection = RdbmsConnection<IgniteType>;

impl<Ctx: WorkerCtx> HostDbConnection for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, rep: Resource<Ignite2DbConnection>) -> anyhow::Result<()> {
        db_connection_drop(self, rep).await
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostDbConnectionWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn open(
        accessor: &Accessor<U, Self>,
        address: String,
    ) -> anyhow::Result<Result<Resource<Ignite2DbConnection>, Error>> {
        Ok(open_db_connection(accessor, address)
            .await?
            .map_err(Error::from))
    }

    async fn query(
        accessor: &Accessor<U, Self>,
        self_: Resource<Ignite2DbConnection>,
        statement: String,
        params: Vec<DbValue>,
    ) -> anyhow::Result<Result<DbResult, Error>> {
        Ok(ops::db_connection_query(accessor, self_, statement, params)
            .await?
            .map_err(Error::from))
    }

    async fn query_stream(
        accessor: &Accessor<U, Self>,
        self_: Resource<Ignite2DbConnection>,
        statement: String,
        params: Vec<DbValue>,
    ) -> anyhow::Result<Result<Resource<DbResultStreamEntry>, Error>> {
        Ok(
            ops::db_connection_query_stream(accessor, self_, statement, params)
                .await?
                .map_err(Error::from),
        )
    }

    async fn execute(
        accessor: &Accessor<U, Self>,
        self_: Resource<Ignite2DbConnection>,
        statement: String,
        params: Vec<DbValue>,
    ) -> anyhow::Result<Result<i64, Error>> {
        Ok(
            ops::db_connection_execute(accessor, self_, statement, params)
                .await?
                .map(|count| count as i64)
                .map_err(Error::from),
        )
    }

    async fn begin_transaction(
        accessor: &Accessor<U, Self>,
        self_: Resource<Ignite2DbConnection>,
    ) -> anyhow::Result<Result<Resource<DbTransactionEntry>, Error>> {
        Ok(ops::db_connection_begin_transaction(accessor, self_)
            .await?
            .map_err(Error::from))
    }
}

pub type DbResultStreamEntry = RdbmsResultStreamEntry<IgniteType>;

impl<Ctx: WorkerCtx> HostDbResultStream for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, rep: Resource<DbResultStreamEntry>) -> anyhow::Result<()> {
        db_result_stream_drop(self, rep).await
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostDbResultStreamWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn get_columns(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbResultStreamEntry>,
    ) -> anyhow::Result<Result<Vec<DbColumn>, Error>> {
        Ok(ops::db_result_stream_get_columns(accessor, self_)
            .await?
            .map_err(Error::from))
    }

    async fn get_next(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbResultStreamEntry>,
    ) -> anyhow::Result<Result<Option<Vec<DbRow>>, Error>> {
        Ok(ops::db_result_stream_get_next(accessor, self_)
            .await?
            .map_err(Error::from))
    }
}

pub type DbTransactionEntry = RdbmsTransactionEntry<IgniteType>;

impl<Ctx: WorkerCtx> HostDbTransaction for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostDbTransactionWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn query(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbTransactionEntry>,
        statement: String,
        params: Vec<DbValue>,
    ) -> anyhow::Result<Result<DbResult, Error>> {
        Ok(
            ops::db_transaction_query(accessor, self_, statement, params)
                .await?
                .map_err(Error::from),
        )
    }

    async fn query_stream(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbTransactionEntry>,
        statement: String,
        params: Vec<DbValue>,
    ) -> anyhow::Result<Result<Resource<DbResultStreamEntry>, Error>> {
        Ok(
            ops::db_transaction_query_stream(accessor, self_, statement, params)
                .await?
                .map_err(Error::from),
        )
    }

    async fn execute(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbTransactionEntry>,
        statement: String,
        params: Vec<DbValue>,
    ) -> anyhow::Result<Result<i64, Error>> {
        Ok(
            ops::db_transaction_execute(accessor, self_, statement, params)
                .await?
                .map(|count| count as i64)
                .map_err(Error::from),
        )
    }

    async fn commit(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbTransactionEntry>,
    ) -> anyhow::Result<Result<(), Error>> {
        Ok(ops::db_transaction_commit(accessor, self_)
            .await?
            .map_err(Error::from))
    }

    async fn rollback(
        accessor: &Accessor<U, Self>,
        self_: Resource<DbTransactionEntry>,
    ) -> anyhow::Result<Result<(), Error>> {
        Ok(ops::db_transaction_rollback(accessor, self_)
            .await?
            .map_err(Error::from))
    }

    async fn drop(
        accessor: &Accessor<U, Self>,
        rep: Resource<DbTransactionEntry>,
    ) -> anyhow::Result<()> {
        super::drop::drop_transaction(accessor, accessor.getter(), rep).await
    }
}

// ── FromRdbmsValue impls ──────────────────────────────────────────────────────

// WIT params → service DbValue (used by durable execute/query helpers)
impl FromRdbmsValue<DbValue> for ignite_types::DbValue {
    fn from(value: DbValue, _resource_table: &mut ResourceTable) -> Result<Self, String> {
        value.try_into()
    }
}

// Service DbColumn → WIT DbColumn (used by get_columns helper)
impl FromRdbmsValue<ignite_types::DbColumn> for DbColumn {
    fn from(
        value: ignite_types::DbColumn,
        _resource_table: &mut ResourceTable,
    ) -> Result<Self, String> {
        Ok(value.into())
    }
}

// ── Error conversion ──────────────────────────────────────────────────────────

impl From<crate::services::rdbms::RdbmsError> for Error {
    fn from(value: crate::services::rdbms::RdbmsError) -> Self {
        match value {
            crate::services::rdbms::RdbmsError::ConnectionFailure(v) => Self::ConnectionFailure(v),
            crate::services::rdbms::RdbmsError::QueryParameterFailure(v) => {
                Self::QueryParameterFailure(v)
            }
            crate::services::rdbms::RdbmsError::QueryExecutionFailure(v) => {
                Self::QueryExecutionFailure(v)
            }
            crate::services::rdbms::RdbmsError::QueryResponseFailure(v) => {
                Self::QueryResponseFailure(v)
            }
            crate::services::rdbms::RdbmsError::Other(v) => Self::Other(v),
            crate::services::rdbms::RdbmsError::ResourceLost(v) => Self::ResourceLost(v),
        }
    }
}

// ── WIT DbValue ↔ service DbValue ─────────────────────────────────────────────

impl TryFrom<DbValue> for ignite_types::DbValue {
    type Error = String;

    fn try_from(value: DbValue) -> Result<Self, Self::Error> {
        match value {
            DbValue::DbNull => Ok(Self::Null),
            DbValue::DbBoolean(v) => Ok(Self::Boolean(v)),
            DbValue::DbByte(v) => Ok(Self::Byte(v)),
            DbValue::DbShort(v) => Ok(Self::Short(v)),
            DbValue::DbInt(v) => Ok(Self::Int(v)),
            DbValue::DbLong(v) => Ok(Self::Long(v)),
            DbValue::DbFloat(v) => Ok(Self::Float(v)),
            DbValue::DbDouble(v) => Ok(Self::Double(v)),
            DbValue::DbChar(v) => Ok(Self::Char(v)),
            DbValue::DbString(v) => Ok(Self::String(v)),
            DbValue::DbUuid((hi, lo)) => Ok(Self::Uuid(uuid::Uuid::from_u64_pair(hi, lo))),
            DbValue::DbDate(ms) => Ok(Self::Date(ms)),
            DbValue::DbTimestamp((ms, ns)) => Ok(Self::Timestamp(ms, ns)),
            DbValue::DbTime(ns) => {
                // WIT uses nanoseconds since midnight; service layer uses ms
                Ok(Self::Time(ns / 1_000_000))
            }
            DbValue::DbDecimal(v) => {
                let bd = bigdecimal::BigDecimal::from_str(&v).map_err(|e| e.to_string())?;
                Ok(Self::Decimal(bd))
            }
            DbValue::DbByteArray(v) => Ok(Self::ByteArray(v)),
        }
    }
}

impl From<ignite_types::DbValue> for DbValue {
    fn from(value: ignite_types::DbValue) -> Self {
        match value {
            ignite_types::DbValue::Null => Self::DbNull,
            ignite_types::DbValue::Boolean(v) => Self::DbBoolean(v),
            ignite_types::DbValue::Byte(v) => Self::DbByte(v),
            ignite_types::DbValue::Short(v) => Self::DbShort(v),
            ignite_types::DbValue::Int(v) => Self::DbInt(v),
            ignite_types::DbValue::Long(v) => Self::DbLong(v),
            ignite_types::DbValue::Float(v) => Self::DbFloat(v),
            ignite_types::DbValue::Double(v) => Self::DbDouble(v),
            ignite_types::DbValue::Char(v) => Self::DbChar(v),
            ignite_types::DbValue::String(v) => Self::DbString(v),
            ignite_types::DbValue::Uuid(u) => {
                let (hi, lo) = u.as_u64_pair();
                Self::DbUuid((hi, lo))
            }
            ignite_types::DbValue::Date(ms) => Self::DbDate(ms),
            ignite_types::DbValue::Timestamp(ms, ns) => Self::DbTimestamp((ms, ns)),
            ignite_types::DbValue::Time(ms) => {
                // service layer uses ms; WIT uses nanoseconds
                Self::DbTime(ms * 1_000_000)
            }
            ignite_types::DbValue::Decimal(bd) => Self::DbDecimal(bd.to_string()),
            ignite_types::DbValue::ByteArray(v) => Self::DbByteArray(v),
        }
    }
}

// ── DbColumn ──────────────────────────────────────────────────────────────────

impl From<ignite_types::DbColumn> for DbColumn {
    fn from(value: ignite_types::DbColumn) -> Self {
        Self {
            ordinal: value.ordinal as u64,
            name: value.name,
        }
    }
}

// ── DbRow ─────────────────────────────────────────────────────────────────────

impl FromRdbmsValue<crate::services::rdbms::DbRow<ignite_types::DbValue>> for DbRow {
    fn from(
        value: crate::services::rdbms::DbRow<ignite_types::DbValue>,
        _resource_table: &mut ResourceTable,
    ) -> Result<DbRow, String> {
        Ok(value.into())
    }
}

impl From<crate::services::rdbms::DbRow<ignite_types::DbValue>> for DbRow {
    fn from(value: crate::services::rdbms::DbRow<ignite_types::DbValue>) -> Self {
        Self {
            values: value.values.into_iter().map(|v| v.into()).collect(),
        }
    }
}

// ── DbResult ──────────────────────────────────────────────────────────────────

impl FromRdbmsValue<crate::services::rdbms::DbResult<IgniteType>> for DbResult {
    fn from(
        value: crate::services::rdbms::DbResult<IgniteType>,
        _resource_table: &mut ResourceTable,
    ) -> Result<DbResult, String> {
        Ok(DbResult {
            columns: value.columns.into_iter().map(|c| c.into()).collect(),
            rows: value
                .rows
                .into_iter()
                .map(|r| DbRow {
                    values: r.values.into_iter().map(|v| v.into()).collect(),
                })
                .collect(),
        })
    }
}
