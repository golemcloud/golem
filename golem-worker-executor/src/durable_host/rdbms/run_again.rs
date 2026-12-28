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

//! The database operations that a runtime image can hold while the guest waits for them, and how a
//! start from the image makes them again.
//!
//! Each of them claims its recorded `Start` as in a full replay. Without a recorded result, the
//! `execute` and the `query` of a connection run their recorded statement again, and the read of a
//! result stream reports `resource-lost`. Any other operation postpones the image, because no
//! [`OperationTasks`](super::OperationTasks) names its task.

use super::serialized::RdbmsRequest;
use super::{FromRdbmsValue, RdbmsDurabilityPairs, ops};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::authorization::targets::RdbmsEngine;
use crate::preview2::golem::rdbms;
use crate::services::rdbms::ignite::IgniteType;
use crate::services::rdbms::mysql::MysqlType;
use crate::services::rdbms::postgres::PostgresType;
use crate::services::rdbms::{
    DbResult, DbRow, RdbmsError, RdbmsService, RdbmsType, RdbmsTypeService,
};
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::SerializableRdbmsRequest;
use golem_common::model::oplog::{HostPayloadPair, HostRequest};
use wasmtime::StoreContextMut;
use wasmtime::component::{HasSelf, Lower, Resource};
use wasmtime::snapshot::{CallImage, ReissuedCall};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Execute,
    Query,
    GetColumns,
    GetNext,
}

fn kind_on<T: RdbmsDurabilityPairs>(function: &HostFunctionName) -> Option<(RdbmsEngine, Kind)> {
    [
        (
            <T::ConnExecute as HostPayloadPair>::HOST_FUNCTION_NAME,
            Kind::Execute,
        ),
        (
            <T::ConnQuery as HostPayloadPair>::HOST_FUNCTION_NAME,
            Kind::Query,
        ),
        (
            <T::StreamGetColumns as HostPayloadPair>::HOST_FUNCTION_NAME,
            Kind::GetColumns,
        ),
        (
            <T::StreamGetNext as HostPayloadPair>::HOST_FUNCTION_NAME,
            Kind::GetNext,
        ),
    ]
    .into_iter()
    .find(|(name, _)| name == function)
    .map(|(_, kind)| (T::ENGINE, kind))
}

fn kind_of(function: &HostFunctionName) -> Option<(RdbmsEngine, Kind)> {
    kind_on::<PostgresType>(function)
        .or_else(|| kind_on::<MysqlType>(function))
        .or_else(|| kind_on::<IgniteType>(function))
}

/// Whether `function` is an operation that [`RecordedOperation::reissue`] can make again.
pub(crate) fn runs_again(function: &HostFunctionName) -> bool {
    kind_of(function).is_some()
}

/// Whether `function` reads a result stream. The `Start` of such a read is the `Start` of a call of
/// the guest, although it has a parent: that only names the completed call that gave the stream,
/// maybe in an earlier invocation.
pub(crate) fn reads_result_stream(function: &HostFunctionName) -> bool {
    matches!(
        kind_of(function),
        Some((_, Kind::GetColumns | Kind::GetNext))
    )
}

/// Whether `function` uses a result stream or a transaction. Its `Start` names as its parent the call
/// that gave the resource. An image can hold such a resource and replace that call: a result stream,
/// or a transaction that is closed, whose statements are still recorded, with their failure.
pub(crate) fn uses_result_of_parent(function: &HostFunctionName) -> bool {
    fn is_statement<T: RdbmsDurabilityPairs>(function: &HostFunctionName) -> bool {
        [
            <T::TxnExecute as HostPayloadPair>::HOST_FUNCTION_NAME,
            <T::TxnQuery as HostPayloadPair>::HOST_FUNCTION_NAME,
            <T::TxnQueryStream as HostPayloadPair>::HOST_FUNCTION_NAME,
        ]
        .contains(function)
    }
    reads_result_stream(function)
        || is_statement::<PostgresType>(function)
        || is_statement::<MysqlType>(function)
        || is_statement::<IgniteType>(function)
}

enum Operation {
    Execute(Box<SerializableRdbmsRequest>),
    Query(Box<SerializableRdbmsRequest>),
    GetColumns,
    GetNext,
}

/// An operation that the guest waited for at an image.
pub(crate) struct RecordedOperation {
    engine: RdbmsEngine,
    operation: Operation,
}

impl RecordedOperation {
    /// The operation of a `Start` of `function` with `request`, or `None` if it cannot run again.
    pub(crate) fn of(function: &HostFunctionName, request: HostRequest) -> Option<Self> {
        let (engine, kind) = kind_of(function)?;
        let operation = match (kind, request) {
            (Kind::Execute, HostRequest::GolemRdbmsRequest(request)) => {
                Operation::Execute(Box::new(request.request?))
            }
            (Kind::Query, HostRequest::GolemRdbmsRequest(request)) => {
                Operation::Query(Box::new(request.request?))
            }
            (Kind::GetColumns, HostRequest::NoInput(_)) => Operation::GetColumns,
            (Kind::GetNext, HostRequest::NoInput(_)) => Operation::GetNext,
            _ => return None,
        };
        Some(Self { engine, operation })
    }

    /// Makes the operation again as `call` of an image, on the connection or result stream at
    /// `resource`.
    pub(crate) fn reissue<Ctx, B>(
        self,
        store: StoreContextMut<'_, Ctx>,
        call: &CallImage,
        before: B,
        resource: u32,
    ) -> Result<ReissuedCall, String>
    where
        Ctx: WorkerCtx,
        B: FnOnce(StoreContextMut<'_, Ctx>) -> wasmtime::Result<()> + Send + 'static,
    {
        let operation = self.operation;
        match self.engine {
            RdbmsEngine::Postgres => {
                reissue_on::<Ctx, PostgresType, B>(operation, store, call, before, resource)
            }
            RdbmsEngine::Mysql => {
                reissue_on::<Ctx, MysqlType, B>(operation, store, call, before, resource)
            }
            RdbmsEngine::Ignite => {
                reissue_on::<Ctx, IgniteType, B>(operation, store, call, before, resource)
            }
        }
    }
}

/// The types in which the guest gets the results of an engine.
trait GuestTypes: RdbmsType + RdbmsDurabilityPairs + Sized + 'static {
    type Count: Lower + Send + Sync + 'static;
    type Rows: FromRdbmsValue<DbResult<Self>> + Lower + Send + Sync + 'static;
    type Column: FromRdbmsValue<Self::DbColumn> + Lower + Send + Sync + 'static;
    type Row: FromRdbmsValue<DbRow<Self::DbValue>> + Lower + Send + Sync + 'static;
    type Error: From<RdbmsError> + Lower + Send + Sync + 'static;

    fn count(count: u64) -> Self::Count;
}

impl GuestTypes for PostgresType {
    type Count = u64;
    type Rows = rdbms::postgres::DbResult;
    type Column = rdbms::postgres::DbColumn;
    type Row = rdbms::postgres::DbRow;
    type Error = rdbms::postgres::Error;

    fn count(count: u64) -> u64 {
        count
    }
}

impl GuestTypes for MysqlType {
    type Count = u64;
    type Rows = rdbms::mysql::DbResult;
    type Column = rdbms::mysql::DbColumn;
    type Row = rdbms::mysql::DbRow;
    type Error = rdbms::mysql::Error;

    fn count(count: u64) -> u64 {
        count
    }
}

impl GuestTypes for IgniteType {
    type Count = i64;
    type Rows = rdbms::ignite2::DbResult;
    type Column = rdbms::ignite2::DbColumn;
    type Row = rdbms::ignite2::DbRow;
    type Error = rdbms::ignite2::Error;

    fn count(count: u64) -> i64 {
        count as i64
    }
}

type Durable<Ctx> = HasSelf<DurableWorkerCtx<Ctx>>;

fn reissue_on<Ctx, T, B>(
    operation: Operation,
    store: StoreContextMut<'_, Ctx>,
    call: &CallImage,
    before: B,
    resource: u32,
) -> Result<ReissuedCall, String>
where
    Ctx: WorkerCtx,
    T: GuestTypes,
    dyn RdbmsService: RdbmsTypeService<T>,
    B: FnOnce(StoreContextMut<'_, Ctx>) -> wasmtime::Result<()> + Send + 'static,
{
    Ok(match operation {
        Operation::Execute(request) => {
            let request = RdbmsRequest::<T>::try_from(*request)?;
            call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let connection = Resource::new_borrow(resource);
                    let result =
                        ops::db_connection_execute_recorded(&accessor, connection, request)
                            .await
                            .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result.map(T::count).map_err(T::Error::from),))
                })
            })
        }
        Operation::Query(request) => {
            let request = RdbmsRequest::<T>::try_from(*request)?;
            call.reissue_concurrent(store, before, move |accessor| {
                Box::pin(async move {
                    let accessor =
                        accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                    let connection = Resource::new_borrow(resource);
                    let result: Result<T::Rows, _> =
                        ops::db_connection_query_recorded(&accessor, connection, request)
                            .await
                            .map_err(wasmtime::Error::from_anyhow)?;
                    Ok((result.map_err(T::Error::from),))
                })
            })
        }
        Operation::GetColumns => call.reissue_concurrent(store, before, move |accessor| {
            Box::pin(async move {
                let accessor = accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                let stream = Resource::new_borrow(resource);
                let result: Result<Vec<T::Column>, _> =
                    ops::db_result_stream_get_columns::<_, _, T, _>(&accessor, stream)
                        .await
                        .map_err(wasmtime::Error::from_anyhow)?;
                Ok((result.map_err(T::Error::from),))
            })
        }),
        Operation::GetNext => call.reissue_concurrent(store, before, move |accessor| {
            Box::pin(async move {
                let accessor = accessor.with_getter::<Durable<Ctx>>(|ctx| ctx.durable_ctx_mut());
                let stream = Resource::new_borrow(resource);
                let result: Result<Option<Vec<T::Row>>, _> =
                    ops::db_result_stream_get_next::<_, _, T, _>(&accessor, stream)
                        .await
                        .map_err(wasmtime::Error::from_anyhow)?;
                Ok((result.map_err(T::Error::from),))
            })
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::{reads_result_stream, runs_again, uses_result_of_parent};
    use golem_common::model::oplog::host_functions::HostFunctionName::{self, *};
    use test_r::test;

    #[test]
    fn an_image_holds_the_statements_of_a_connection_and_the_reads_of_a_result_stream() {
        let statements = [
            RdbmsPostgresDbConnectionExecute,
            RdbmsPostgresDbConnectionQuery,
            RdbmsMysqlDbConnectionExecute,
            RdbmsMysqlDbConnectionQuery,
            RdbmsIgnite2DbConnectionExecute,
            RdbmsIgnite2DbConnectionQuery,
        ];
        let reads = [
            RdbmsPostgresDbResultStreamGetColumns,
            RdbmsPostgresDbResultStreamGetNext,
            RdbmsMysqlDbResultStreamGetColumns,
            RdbmsMysqlDbResultStreamGetNext,
            RdbmsIgnite2DbResultStreamGetColumns,
            RdbmsIgnite2DbResultStreamGetNext,
        ];
        let others: [HostFunctionName; 7] = [
            RdbmsPostgresDbConnectionQueryStream,
            RdbmsPostgresDbConnectionBeginTransaction,
            RdbmsPostgresDbTransactionExecute,
            RdbmsPostgresDbTransactionQuery,
            RdbmsMysqlDbTransactionQueryStream,
            RdbmsIgnite2DbTransactionExecute,
            P3MonotonicClockWaitFor,
        ];
        for function in &statements {
            assert!(runs_again(function), "{function}");
            assert!(!reads_result_stream(function), "{function}");
            assert!(!uses_result_of_parent(function), "{function}");
        }
        for function in &reads {
            assert!(runs_again(function), "{function}");
            assert!(reads_result_stream(function), "{function}");
            assert!(uses_result_of_parent(function), "{function}");
        }
        for function in &others {
            assert!(!runs_again(function), "{function}");
            assert!(!reads_result_stream(function), "{function}");
        }
    }
}
