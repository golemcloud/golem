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

//! The statement operations of connections, transactions and result streams, as asynchronous
//! guest imports using shared concurrent durability (see [`super::access`]).

use super::access::{Completed, LiveOperation, Name, RdbmsAccessor, RdbmsCall, Repair, Runner};
use super::serialized::RdbmsRequest;
use super::*;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::{
    AccessClaimOptions, CompletionDelivery, DurableContext, InvocationIdSource,
    access_invocation_id,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::services::rdbms::{DbResultStream, DbTransaction, Rdbms};
use golem_common::model::oplog::{DeniablePair, DurableInvocationId};
use std::future::Future;

type DbParams<T> = Result<Vec<<T as RdbmsType>::DbValue>, RdbmsError>;

/// Reads the parameters that the guest passed.
fn guest_params<T, P>(params: Vec<P>) -> impl FnOnce(&mut ResourceTable) -> DbParams<T>
where
    T: RdbmsType + 'static,
    T::DbValue: FromRdbmsValue<P>,
{
    move |table| to_db_values::<T, P>(params, table).map_err(RdbmsError::QueryParameterFailure)
}

/// The claim options of an operation, with the invocation id of its guest import, taken
/// before the operation's first await.
fn claim_options<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &RdbmsAccessor<U, Ctx>,
    parent_start_index: Option<OplogIndex>,
    incomplete_repair_authorized_by_scope: bool,
) -> anyhow::Result<AccessClaimOptions> {
    Ok(AccessClaimOptions {
        invocation_id: access_invocation_id(accessor, accessor.getter())?,
        parent_start_index,
        incomplete_repair_authorized_by_scope,
        ..Default::default()
    })
}

/// Delivers a converted result to the guest. A conversion that failed traps the worker, so the
/// guest discarded nothing: the delivery records no `CompletionDiscarded`.
async fn deliver_or_suppress<U, Ctx, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    delivery: CompletionDelivery,
    result: anyhow::Result<R>,
) -> anyhow::Result<R>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    match result {
        Ok(result) => {
            delivery.deliver_at_accessor_terminal(accessor).await?;
            Ok(result)
        }
        Err(error) => {
            delivery.suppress();
            Err(error)
        }
    }
}

fn invalid_payload(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("Invalid payload: {error}")
}

/// A statement on a connection, read from the connection in the import's first poll.
struct ConnectionStatement<T: RdbmsType + 'static> {
    initialized: Arc<std::sync::atomic::AtomicBool>,
    options: AccessClaimOptions,
    owner: EnvironmentOwnerPattern,
    pool_key: RdbmsPoolKey,
    database_identity: Arc<OnceCell<String>>,
    service: Arc<dyn Rdbms<T>>,
    agent_id: AgentId,
    retry: RetryProperties,
    statement: String,
    params: DbParams<T>,
}

impl<T> ConnectionStatement<T>
where
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    fn read<U, Ctx>(
        accessor: &RdbmsAccessor<U, Ctx>,
        entry: &Resource<RdbmsConnection<T>>,
        verb: &str,
        statement: String,
        params: impl FnOnce(&mut ResourceTable) -> DbParams<T>,
        incomplete_repair_authorized_by_scope: bool,
    ) -> anyhow::Result<Self>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
    {
        let options = claim_options(accessor, None, incomplete_repair_authorized_by_scope)?;
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let connection = ctx.table().get(entry)?;
            let pool_key = connection.pool_key.clone();
            let database_identity = connection.database_identity.clone();
            let initialized = connection.initialized.clone();
            let params = params(ctx.as_wasi_view().table());
            Ok(Self {
                initialized,
                options,
                owner: environment_owner(ctx),
                retry: rdbms_retry_properties(ctx, verb, &pool_key),
                pool_key,
                database_identity,
                service: ctx.state.rdbms_service.rdbms_type_service(),
                agent_id: ctx.state.owned_agent_id.agent_id,
                statement,
                params,
            })
        })
    }

    /// Names the statement in `altered_statements` when an image must not hold it, because its
    /// recorded request gives other parameters than the guest passed, or none. The caller keeps the
    /// name until the guest has the result.
    fn name_if_altered<U, Ctx>(
        &self,
        accessor: &RdbmsAccessor<U, Ctx>,
    ) -> Option<Name<DurableInvocationId>>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
    {
        let InvocationIdSource::Reserved(Some(id)) = self.options.invocation_id else {
            return None;
        };
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let is_altered = ctx.takes_images_in_flight()
                && !self
                    .params
                    .as_ref()
                    .is_ok_and(|params| RdbmsRequest::<T>::keeps_params(params));
            is_altered.then(|| ctx.state.altered_statements.add(id))
        })
    }

    async fn admission(&self) -> Option<access::Admission> {
        match &self.params {
            Ok(params) => Some(
                sql_admission::<T>(
                    self.owner.clone(),
                    &self.pool_key,
                    &self.database_identity,
                    &self.statement,
                    params,
                )
                .await,
            ),
            Err(_) => None,
        }
    }

    fn request(&self) -> Option<RdbmsRequest<T>> {
        self.params.as_ref().ok().map(|params| {
            RdbmsRequest::new(
                self.pool_key.clone(),
                self.statement.clone(),
                params.clone(),
                None,
            )
        })
    }

    /// Runs `call` against the connection's pool, which the operation creates first.
    async fn run<U, Ctx, Pair, F, Fut>(
        self,
        accessor: &RdbmsAccessor<U, Ctx>,
        call: F,
        fail: fn(RdbmsError) -> Pair::Resp,
    ) -> anyhow::Result<Completed<Pair::Resp>>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
        Pair: DeniablePair<Req = HostRequestGolemRdbmsRequest> + Send + Sync + 'static,
        Pair::Resp: Send + Sync + 'static,
        F: Fn(Arc<dyn Rdbms<T>>, RdbmsPoolKey, AgentId, String, Vec<T::DbValue>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<Pair::Resp, RdbmsError>> + Send + 'static,
    {
        let request = HostRequestGolemRdbmsRequest {
            request: self.request().map(Into::into),
        };
        let admission = self.admission().await;
        let Self {
            initialized,
            options,
            pool_key,
            service,
            agent_id,
            retry,
            statement,
            params,
            ..
        } = self;
        // An image takes the statement from the recorded request, which such a failure has not.
        let in_images = params.is_ok();
        let connect = in_images.then(|| {
            let service = service.clone();
            let address = pool_key.address.clone();
            Box::pin(async move {
                service
                    .create(address.as_str(), &agent_id)
                    .await
                    .map(|_| ())
            }) as futures::future::BoxFuture<'static, _>
        });
        RdbmsCall::<Pair> {
            request,
            function_type: DurableFunctionType::WriteRemote,
            options,
            admission,
            denied: Pair::denied,
            repair: Repair::RunAgain,
            in_images,
        }
        .run(
            accessor,
            LiveOperation {
                connect,
                prepare: Box::new(move |_| {
                    let params = params?;
                    initialized.store(true, std::sync::atomic::Ordering::Release);
                    let statement = execution_statement::<T>(T::ENGINE, &statement, &params);
                    let call = Arc::new(call);
                    Ok(Box::new(move || {
                        Box::pin(call(
                            service.clone(),
                            pool_key.clone(),
                            agent_id,
                            statement.clone(),
                            params.clone(),
                        )) as futures::future::BoxFuture<'static, _>
                    }) as Runner<Pair::Resp>)
                }),
                fail,
                retry: Some(retry),
                commit_start: false,
            },
        )
        .await
    }
}

pub async fn db_connection_execute<U, Ctx, T, P>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    statement: String,
    params: Vec<P>,
) -> anyhow::Result<Result<u64, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    T::DbValue: FromRdbmsValue<P>,
{
    let params = guest_params::<T, P>(params);
    execute(accessor, entry, statement, params).await
}

/// Runs the recorded `execute` with `request` again, for an image that the guest waited for it at.
pub(super) async fn db_connection_execute_recorded<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    request: RdbmsRequest<T>,
) -> anyhow::Result<Result<u64, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    let params = request.params;
    execute(accessor, entry, request.statement, |_| Ok(params)).await
}

async fn execute<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    statement: String,
    params: impl FnOnce(&mut ResourceTable) -> DbParams<T>,
) -> anyhow::Result<Result<u64, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    let statement =
        ConnectionStatement::read(accessor, &entry, "execute", statement, params, false)?;
    let _altered = statement.name_if_altered(accessor);
    let completed = statement
        .run::<U, Ctx, T::ConnExecute, _, _>(
            accessor,
            |service, pool_key, agent_id, statement, params| async move {
                service
                    .execute(&pool_key, &agent_id, &statement, params)
                    .await
                    .map(|count| HostResponseGolemRdbmsRowCount { result: Ok(count) })
            },
            |error| HostResponseGolemRdbmsRowCount {
                result: Err(error.into()),
            },
        )
        .await?;
    completed
        .delivery
        .deliver_at_accessor_terminal(accessor)
        .await?;
    Ok(completed.response.result.map_err(RdbmsError::from))
}

pub async fn db_connection_query<U, Ctx, T, P, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    statement: String,
    params: Vec<P>,
) -> anyhow::Result<Result<R, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    T::DbValue: FromRdbmsValue<P>,
    R: FromRdbmsValue<DbResult<T>>,
{
    let params = guest_params::<T, P>(params);
    query(accessor, entry, statement, params).await
}

/// Runs the recorded `query` with `request` again, for an image that the guest waited for it at.
pub(super) async fn db_connection_query_recorded<U, Ctx, T, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    request: RdbmsRequest<T>,
) -> anyhow::Result<Result<R, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    R: FromRdbmsValue<DbResult<T>>,
{
    let params = request.params;
    query(accessor, entry, request.statement, |_| Ok(params)).await
}

async fn query<U, Ctx, T, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    statement: String,
    params: impl FnOnce(&mut ResourceTable) -> DbParams<T>,
) -> anyhow::Result<Result<R, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    R: FromRdbmsValue<DbResult<T>>,
{
    let statement = ConnectionStatement::read(accessor, &entry, "query", statement, params, false)?;
    let _altered = statement.name_if_altered(accessor);
    let completed = statement
        .run::<U, Ctx, T::ConnQuery, _, _>(
            accessor,
            |service, pool_key, agent_id, statement, params| async move {
                service
                    .query(&pool_key, &agent_id, &statement, params)
                    .await
                    .map(|result| HostResponseGolemRdbmsResult {
                        result: Ok(result.into()),
                    })
            },
            |error| HostResponseGolemRdbmsResult {
                result: Err(error.into()),
            },
        )
        .await?;
    let result = query_result(accessor, completed.response);
    deliver_or_suppress(accessor, completed.delivery, result).await
}

fn query_result<U, Ctx, T, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    response: HostResponseGolemRdbmsResult,
) -> anyhow::Result<Result<R, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    R: FromRdbmsValue<DbResult<T>>,
{
    match response.result {
        Ok(result) => {
            let result: DbResult<T> = result.try_into().map_err(invalid_payload)?;
            Ok(with_import_access(accessor, |mut access| {
                FromRdbmsValue::from(result, access.get().as_wasi_view().table())
            })
            .map_err(RdbmsError::QueryResponseFailure))
        }
        Err(error) => Ok(Err(error.into())),
    }
}

pub async fn db_connection_query_stream<U, Ctx, T, P>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
    statement: String,
    params: Vec<P>,
) -> anyhow::Result<Result<Resource<RdbmsResultStreamEntry<T>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    T::DbValue: FromRdbmsValue<P>,
{
    let params = guest_params::<T, P>(params);
    let statement =
        ConnectionStatement::read(accessor, &entry, "query-stream", statement, params, true)?;
    let admission = statement.admission().await;
    let request = statement.request();
    let ConnectionStatement {
        initialized,
        options,
        pool_key,
        service,
        agent_id,
        retry,
        params,
        ..
    } = statement;
    let completed = RdbmsCall::<T::ConnQueryStream> {
        request: HostRequestNoInput {},
        function_type: DurableFunctionType::WriteRemote,
        options,
        admission,
        denied: <T::ConnQueryStream as DeniablePair>::denied,
        repair: Repair::Lost(HostResponseGolemRdbmsRequest {
            request: Err(rdbms_stream_lost().into()),
        }),
        in_images: false,
    }
    .run(
        accessor,
        LiveOperation {
            connect: None,
            // The query runs at the stream's first read; this creates the pool only.
            prepare: Box::new(move |_| {
                params?;
                let request = request.ok_or_else(|| {
                    RdbmsError::other_response_failure("query-stream request is missing")
                })?;
                initialized.store(true, std::sync::atomic::Ordering::Release);
                Ok(Box::new(move || {
                    let service = service.clone();
                    let address = pool_key.address.clone();
                    let request = request.clone();
                    Box::pin(async move {
                        service.create(address.as_str(), &agent_id).await?;
                        Ok(HostResponseGolemRdbmsRequest {
                            request: Ok(request.into()),
                        })
                    }) as futures::future::BoxFuture<'static, _>
                }) as Runner<_>)
            }),
            fail: |error| HostResponseGolemRdbmsRequest {
                request: Err(error.into()),
            },
            retry: Some(retry),
            // Its stream's operations name its `Start` as their parent.
            commit_start: true,
        },
    )
    .await?;
    new_stream(accessor, completed, None).await
}

/// Pushes the result stream that a `query-stream` returned and delivers it.
async fn new_stream<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    completed: Completed<HostResponseGolemRdbmsRequest>,
    transaction: Option<StreamTransaction>,
) -> anyhow::Result<Result<Resource<RdbmsResultStreamEntry<T>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
{
    let Completed {
        response,
        delivery,
        start_index,
        replayed,
        ..
    } = completed;
    let result = match response.request {
        Ok(request) => {
            let pushed = request
                .try_into()
                .map_err(invalid_payload)
                .and_then(|request| {
                    let entry = RdbmsResultStreamEntry::new(
                        request,
                        replayed,
                        transaction,
                        start_index,
                        T::ENGINE,
                    );
                    Ok(with_import_access(accessor, |mut access| {
                        access.get().as_wasi_view().table().push_resource(entry)
                    })?)
                });
            pushed.map(Ok)
        }
        Err(error) => Ok(Err(error.into())),
    };
    deliver_or_suppress(accessor, delivery, result).await
}

/// A read of a result stream, read from the stream in the import's first poll.
struct StreamRead<T: RdbmsType + 'static> {
    options: AccessClaimOptions,
    stream: RdbmsResultStreamEntry<T>,
    service: Arc<dyn Rdbms<T>>,
    agent_id: AgentId,
    retry: Option<RetryProperties>,
}

impl<T> StreamRead<T>
where
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    fn read<U: Send + 'static, Ctx: WorkerCtx>(
        accessor: &RdbmsAccessor<U, Ctx>,
        entry: &Resource<RdbmsResultStreamEntry<T>>,
        verb: &str,
    ) -> anyhow::Result<Self> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let stream = ctx.table().get(entry)?.clone();
            // Transaction children cannot retry independently; lost cursors cannot resume.
            let retry = (stream.transaction.is_none() && !stream.lost)
                .then(|| rdbms_retry_properties(ctx, verb, &stream.request.pool_key));
            Ok(Self {
                options: AccessClaimOptions {
                    invocation_id,
                    parent_start_index: Some(stream.begin_index),
                    incomplete_repair_authorized_by_scope: true,
                    ..Default::default()
                },
                service: ctx.state.rdbms_service.rdbms_type_service(),
                agent_id: ctx.state.owned_agent_id.agent_id,
                retry,
                stream,
            })
        })
    }

    async fn run<U, Ctx, Pair, F, Fut>(
        self,
        accessor: &RdbmsAccessor<U, Ctx>,
        call: F,
        lost: Pair::Resp,
        fail: fn(RdbmsError) -> Pair::Resp,
    ) -> anyhow::Result<Completed<Pair::Resp>>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
        Pair: HostPayloadPair<Req = HostRequestNoInput> + Send + Sync + 'static,
        Pair::Resp: Send + Sync + 'static,
        F: Fn(Arc<dyn DbResultStream<T> + Send + Sync>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Pair::Resp, RdbmsError>> + Send + 'static,
    {
        let Self {
            options,
            stream,
            service,
            agent_id,
            retry,
        } = self;
        RdbmsCall::<Pair> {
            request: HostRequestNoInput {},
            function_type: DurableFunctionType::WriteRemote,
            options,
            admission: None,
            denied: |_, _| unreachable!("a result stream read has no permission check"),
            repair: Repair::Lost(lost),
            in_images: true,
        }
        .run(
            accessor,
            LiveOperation {
                connect: None,
                prepare: Box::new(move |ctx| {
                    if stream.lost {
                        return Err(rdbms_stream_lost());
                    }
                    let open = open_stream(ctx, &stream, service, agent_id)?;
                    let opened = stream.opened.clone();
                    let call = Arc::new(call);
                    Ok(Box::new(move || {
                        let opened = opened.clone();
                        let open = open.clone();
                        let call = call.clone();
                        Box::pin(async move {
                            let stream = opened.get_or_try_init(|| open()).await?.clone();
                            call(stream).await
                        }) as futures::future::BoxFuture<'static, _>
                    }) as Runner<Pair::Resp>)
                }),
                fail,
                retry,
                commit_start: false,
            },
        )
        .await
    }
}

type OpenStream<T> = Arc<
    dyn Fn() -> futures::future::BoxFuture<
            'static,
            Result<Arc<dyn DbResultStream<T> + Send + Sync>, RdbmsError>,
        > + Send
        + Sync,
>;

/// How the stream runs its query at its first read: in its transaction, or on its connection's
/// pool.
fn open_stream<Ctx: WorkerCtx, T>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    stream: &RdbmsResultStreamEntry<T>,
    service: Arc<dyn Rdbms<T>>,
    agent_id: AgentId,
) -> Result<OpenStream<T>, RdbmsError>
where
    T: RdbmsType + 'static,
{
    let statement = stream.executable_statement.clone();
    let params = stream.request.params.clone();
    Ok(match &stream.transaction {
        Some(identity) => {
            let resource = Resource::<RdbmsTransactionEntry<T>>::new_borrow(identity.rep);
            let entry = ctx
                .table()
                .get(&resource)
                .map_err(|_| rdbms_transaction_lost())?;
            if entry.begin_index != identity.begin_index {
                return Err(rdbms_transaction_lost());
            }
            let (_, transaction) = get_db_transaction(ctx, &resource)?;
            Arc::new(move || {
                let transaction = transaction.clone();
                let statement = statement.clone();
                let params = params.clone();
                Box::pin(async move { transaction.query_stream(&statement, params).await })
            })
        }
        None => {
            let pool_key = stream.request.pool_key.clone();
            Arc::new(move || {
                let service = service.clone();
                let pool_key = pool_key.clone();
                let statement = statement.clone();
                let params = params.clone();
                Box::pin(async move {
                    service
                        .query_stream(&pool_key, &agent_id, &statement, params)
                        .await
                })
            })
        }
    })
}

pub async fn db_result_stream_get_columns<U, Ctx, T, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsResultStreamEntry<T>>,
) -> anyhow::Result<Result<Vec<R>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    R: FromRdbmsValue<T::DbColumn>,
{
    let read = StreamRead::read(accessor, &entry, "stream-get-columns")?;
    let completed = read
        .run::<U, Ctx, T::StreamGetColumns, _, _>(
            accessor,
            |stream| async move {
                stream
                    .get_columns()
                    .await
                    .map(|columns| HostResponseGolemRdbmsColumns {
                        result: Ok(columns.into_iter().map(Into::into).collect()),
                    })
            },
            HostResponseGolemRdbmsColumns {
                result: Err(rdbms_stream_lost().into()),
            },
            |error| HostResponseGolemRdbmsColumns {
                result: Err(error.into()),
            },
        )
        .await?;
    let result = match completed.response.result {
        Ok(columns) => columns
            .into_iter()
            .map(|column| column.try_into())
            .collect::<Result<Vec<T::DbColumn>, _>>()
            .map_err(invalid_payload)
            .and_then(|columns| {
                with_import_access(accessor, |mut access| {
                    let mut view = access.get().as_wasi_view();
                    let table = view.table();
                    columns
                        .into_iter()
                        .map(|column| FromRdbmsValue::from(column, table))
                        .collect::<Result<Vec<R>, String>>()
                })
                .map_err(|error| anyhow!(RdbmsError::QueryResponseFailure(error)))
            })
            .map(Ok),
        Err(error) => Ok(Err(error.into())),
    };
    deliver_or_suppress(accessor, completed.delivery, result).await
}

pub async fn db_result_stream_get_next<U, Ctx, T, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsResultStreamEntry<T>>,
) -> anyhow::Result<Result<Option<Vec<R>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
    R: FromRdbmsValue<DbRow<T::DbValue>>,
{
    let read = StreamRead::read(accessor, &entry, "stream-get-next")?;
    let completed = read
        .run::<U, Ctx, T::StreamGetNext, _, _>(
            accessor,
            |stream| async move {
                stream
                    .get_next()
                    .await
                    .map(|chunk| HostResponseGolemRdbmsResultChunk {
                        result: Ok(chunk.map(|rows| {
                            rows.into_iter()
                                .map(|row| row.values.into_iter().map(Into::into).collect())
                                .collect()
                        })),
                    })
            },
            HostResponseGolemRdbmsResultChunk {
                result: Err(rdbms_stream_lost().into()),
            },
            |error| HostResponseGolemRdbmsResultChunk {
                result: Err(error.into()),
            },
        )
        .await?;
    let result = match completed.response.result {
        Ok(Some(rows)) => rows
            .into_iter()
            .map(|values| {
                values
                    .into_iter()
                    .map(|value| value.try_into())
                    .collect::<Result<Vec<T::DbValue>, _>>()
                    .map(|values| DbRow { values })
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid_payload)
            .and_then(|rows| {
                with_import_access(accessor, |mut access| {
                    let mut view = access.get().as_wasi_view();
                    let table = view.table();
                    rows.into_iter()
                        .map(|row| FromRdbmsValue::from(row, table))
                        .collect::<Result<Vec<R>, String>>()
                })
                .map_err(|error| anyhow!(RdbmsError::QueryResponseFailure(error)))
            })
            .map(|rows| Ok(Some(rows))),
        Ok(None) => Ok(Ok(None)),
        Err(error) => Ok(Err(error.into())),
    };
    deliver_or_suppress(accessor, completed.delivery, result).await
}

/// A statement in a transaction, read from the transaction in the import's first poll.
struct TransactionStatement<T: RdbmsType + 'static> {
    transaction: Result<Arc<dyn DbTransaction<T> + Send + Sync>, RdbmsError>,
    options: AccessClaimOptions,
    owner: EnvironmentOwnerPattern,
    pool_key: RdbmsPoolKey,
    database_identity: Arc<OnceCell<String>>,
    transaction_id: TransactionId,
    statement: String,
    params: DbParams<T>,
}

impl<T> TransactionStatement<T>
where
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
{
    fn read<U, Ctx, P>(
        accessor: &RdbmsAccessor<U, Ctx>,
        entry: &Resource<RdbmsTransactionEntry<T>>,
        statement: String,
        params: Vec<P>,
    ) -> anyhow::Result<Self>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
        T::DbValue: FromRdbmsValue<P>,
    {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let params = to_db_values::<T, P>(params, ctx.as_wasi_view().table())
                .map_err(RdbmsError::QueryParameterFailure);
            let transaction = ctx.table().get(entry)?.clone();
            Ok(Self {
                transaction: get_db_transaction(ctx, entry).map(|(_, transaction)| transaction),
                options: AccessClaimOptions {
                    invocation_id,
                    parent_start_index: Some(transaction.begin_index),
                    incomplete_repair_authorized_by_scope: true,
                    ..Default::default()
                },
                pool_key: transaction.pool_key.clone(),
                database_identity: transaction.database_identity.clone(),
                transaction_id: transaction.transaction_id(),
                owner: environment_owner(ctx),
                statement,
                params,
            })
        })
    }

    fn request(&self) -> Option<RdbmsRequest<T>> {
        self.params.as_ref().ok().map(|params| {
            RdbmsRequest::new(
                self.pool_key.clone(),
                self.statement.clone(),
                params.clone(),
                Some(self.transaction_id.clone()),
            )
        })
    }

    /// Runs `call` using the transaction captured before the import's first await.
    async fn run<U, Ctx, Pair, F, Fut>(
        self,
        accessor: &RdbmsAccessor<U, Ctx>,
        call: F,
        lost: Pair::Resp,
        fail: fn(RdbmsError) -> Pair::Resp,
    ) -> anyhow::Result<Completed<Pair::Resp>>
    where
        U: Send + 'static,
        Ctx: WorkerCtx,
        Pair: DeniablePair<Req = HostRequestGolemRdbmsRequest> + Send + Sync + 'static,
        Pair::Resp: Send + Sync + 'static,
        F: Fn(Arc<dyn DbTransaction<T> + Send + Sync>, String, Vec<T::DbValue>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<Pair::Resp, RdbmsError>> + Send + 'static,
    {
        let request = HostRequestGolemRdbmsRequest {
            request: self.request().map(Into::into),
        };
        let admission = sql_admission::<T>(
            self.owner.clone(),
            &self.pool_key,
            &self.database_identity,
            &self.statement,
            self.params.as_deref().unwrap_or_default(),
        )
        .await;
        let Self {
            transaction,
            options,
            statement,
            params,
            ..
        } = self;
        RdbmsCall::<Pair> {
            request,
            function_type: DurableFunctionType::WriteRemote,
            options,
            admission: Some(admission),
            denied: Pair::denied,
            repair: Repair::Lost(lost),
            in_images: false,
        }
        .run(
            accessor,
            LiveOperation {
                connect: None,
                prepare: Box::new(move |_| {
                    let params = params?;
                    let transaction = transaction?;
                    let statement = execution_statement::<T>(T::ENGINE, &statement, &params);
                    let call = Arc::new(call);
                    Ok(Box::new(move || {
                        Box::pin(call(transaction.clone(), statement.clone(), params.clone()))
                            as futures::future::BoxFuture<'static, _>
                    }) as Runner<Pair::Resp>)
                }),
                fail,
                // Statements belong to this transaction; retrying them independently can
                // repeat effects.
                retry: None,
                commit_start: false,
            },
        )
        .await
    }
}

pub async fn db_transaction_execute<U, Ctx, T, P>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
    statement: String,
    params: Vec<P>,
) -> anyhow::Result<Result<u64, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    T::DbValue: FromRdbmsValue<P>,
{
    let statement = TransactionStatement::read(accessor, &entry, statement, params)?;
    let completed = statement
        .run::<U, Ctx, T::TxnExecute, _, _>(
            accessor,
            |transaction, statement, params| async move {
                transaction
                    .execute(&statement, params)
                    .await
                    .map(|count| HostResponseGolemRdbmsRowCount { result: Ok(count) })
            },
            HostResponseGolemRdbmsRowCount {
                result: Err(rdbms_transaction_lost().into()),
            },
            |error| HostResponseGolemRdbmsRowCount {
                result: Err(error.into()),
            },
        )
        .await?;
    completed
        .delivery
        .deliver_at_accessor_terminal(accessor)
        .await?;
    Ok(completed.response.result.map_err(RdbmsError::from))
}

pub async fn db_transaction_query<U, Ctx, T, P, R>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
    statement: String,
    params: Vec<P>,
) -> anyhow::Result<Result<R, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    T::DbValue: FromRdbmsValue<P>,
    R: FromRdbmsValue<DbResult<T>>,
{
    let statement = TransactionStatement::read(accessor, &entry, statement, params)?;
    let completed = statement
        .run::<U, Ctx, T::TxnQuery, _, _>(
            accessor,
            |transaction, statement, params| async move {
                transaction.query(&statement, params).await.map(|result| {
                    HostResponseGolemRdbmsResult {
                        result: Ok(result.into()),
                    }
                })
            },
            HostResponseGolemRdbmsResult {
                result: Err(rdbms_transaction_lost().into()),
            },
            |error| HostResponseGolemRdbmsResult {
                result: Err(error.into()),
            },
        )
        .await?;
    let result = query_result(accessor, completed.response);
    deliver_or_suppress(accessor, completed.delivery, result).await
}

pub async fn db_transaction_query_stream<U, Ctx, T, P>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
    statement: String,
    params: Vec<P>,
) -> anyhow::Result<Result<Resource<RdbmsResultStreamEntry<T>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
    T::DbValue: FromRdbmsValue<P>,
{
    let statement = TransactionStatement::read(accessor, &entry, statement, params)?;
    let transaction = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        let transaction = ctx.table().get(&entry)?;
        Ok::<_, anyhow::Error>(StreamTransaction {
            rep: entry.rep(),
            begin_index: transaction.begin_index,
        })
    })?;
    let admission = match &statement.params {
        Ok(params) => Some(
            sql_admission::<T>(
                statement.owner.clone(),
                &statement.pool_key,
                &statement.database_identity,
                &statement.statement,
                params,
            )
            .await,
        ),
        Err(_) => None,
    };
    let request = statement.request();
    let TransactionStatement {
        transaction: captured,
        options,
        params,
        ..
    } = statement;
    let completed = RdbmsCall::<T::TxnQueryStream> {
        request: HostRequestNoInput {},
        function_type: DurableFunctionType::WriteRemote,
        options,
        admission,
        denied: <T::TxnQueryStream as DeniablePair>::denied,
        repair: Repair::Lost(HostResponseGolemRdbmsRequest {
            request: Err(rdbms_transaction_lost().into()),
        }),
        in_images: false,
    }
    .run(
        accessor,
        LiveOperation {
            connect: None,
            // The query runs at the stream's first read, in the transaction as it then stands.
            prepare: Box::new(move |_| {
                params?;
                captured?;
                let request = request.ok_or_else(|| {
                    RdbmsError::other_response_failure("query-stream request is missing")
                })?;
                Ok(Box::new(move || {
                    let request = request.clone();
                    Box::pin(async move {
                        Ok(HostResponseGolemRdbmsRequest {
                            request: Ok(request.into()),
                        })
                    }) as futures::future::BoxFuture<'static, _>
                }) as Runner<_>)
            }),
            fail: |error| HostResponseGolemRdbmsRequest {
                request: Err(error.into()),
            },
            retry: None,
            commit_start: false,
        },
    )
    .await?;
    new_stream(accessor, completed, Some(transaction)).await
}

/// Reports to the task that owns a new transaction whether the guest received its handle: the
/// task drops the transaction when the guest dropped the import first. The delivery observer
/// owns the receipt; an observer that is dropped without running reports no delivery.
struct HandleReceipt(Option<tokio::sync::oneshot::Sender<bool>>);

impl HandleReceipt {
    fn delivered(mut self) {
        if let Some(settled) = self.0.take() {
            let _ = settled.send(true);
        }
    }
}

impl Drop for HandleReceipt {
    fn drop(&mut self) {
        if let Some(settled) = self.0.take() {
            let _ = settled.send(false);
        }
    }
}

pub async fn db_connection_begin_transaction<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsConnection<T>>,
) -> anyhow::Result<Result<Resource<RdbmsTransactionEntry<T>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + RdbmsDurabilityPairs + Send + Sync + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    use crate::durable_host::calls::TransactionScopeOwner;
    use crate::durable_host::concurrent::resolve_current_observational_owner;

    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let import_id = match &invocation_id {
        InvocationIdSource::Reserved(id) => *id,
        _ => None,
    };
    // The custom durable invocation that observes the guest task, captured before the first
    // await, as every direct call does at its initiation.
    let custom_invocation_context = accessor
        .guest_task_context::<GuestTaskContext>()
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    let (initialized, pool_key, database_identity, owner, scope_owner, rdbms_service, agent_id) =
        with_import_access(accessor, |mut access| {
            let ctx = access.get();
            let connection = ctx.table().get(&entry)?;
            let initialized = connection.initialized.clone();
            let pool_key = connection.pool_key.clone();
            let database_identity = connection.database_identity.clone();
            let observational_owner =
                resolve_current_observational_owner(ctx, custom_invocation_context.as_deref())?;
            Ok::<_, anyhow::Error>((
                initialized,
                pool_key,
                database_identity,
                environment_owner(ctx),
                TransactionScopeOwner::new(import_id, observational_owner),
                ctx.state.rdbms_service.clone(),
                ctx.state.owned_agent_id.agent_id,
            ))
        })?;
    let admission = transaction_admission::<T>(owner, &pool_key, &database_identity).await;
    let completed = RdbmsCall::<T::ConnBeginTransaction> {
        request: HostRequestNoInput {},
        function_type: DurableFunctionType::ReadLocal,
        options: AccessClaimOptions {
            invocation_id,
            ..Default::default()
        },
        admission: Some(admission),
        denied: <T::ConnBeginTransaction as DeniablePair>::denied,
        repair: Repair::RunAgain,
        in_images: false,
    }
    .run(
        accessor,
        LiveOperation {
            connect: None,
            prepare: Box::new(|_| {
                Ok(Box::new(|| {
                    Box::pin(async { Ok(HostResponseGolemRdbmsRowCount { result: Ok(0) }) })
                        as futures::future::BoxFuture<'static, _>
                }) as Runner<_>)
            }),
            fail: |error| HostResponseGolemRdbmsRowCount {
                result: Err(error.into()),
            },
            retry: None,
            commit_start: false,
        },
    )
    .await?;
    let Completed {
        response, delivery, ..
    } = completed;
    if let Err(error) = response.result {
        delivery.deliver_at_accessor_terminal(accessor).await?;
        return Ok(Err(error.into()));
    }

    // The task owns the new transaction until the guest receives its handle, and drops it when
    // the guest dropped the import first.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (settled, settlement) = tokio::sync::oneshot::channel();
    let receipt = HandleReceipt(Some(settled));
    let (activity, captured) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            ctx.tail_work_tracker().activity(),
            ctx.attribution.capture(),
        )
    });
    let spawned = accessor.spawn(async move |store: &RdbmsAccessor<U, Ctx>| {
        let _activity = activity;
        let begun = captured
            .run(begin_scope::<U, Ctx, T>(
                store,
                initialized,
                database_identity,
                scope_owner,
                pool_key,
                rdbms_service,
                agent_id,
            ))
            .await;
        let created = match &begun {
            Ok(Ok(resource)) => Some(resource.rep()),
            _ => None,
        };
        let kept = match sender.send(begun) {
            Ok(()) => matches!(settlement.await, Ok(true)),
            Err(Err(error)) => return Err(wasmtime::Error::from_anyhow(error)),
            Err(Ok(_)) => false,
        };
        if !kept && let Some(created) = created {
            drop::drop_transaction(
                store,
                store.getter(),
                Resource::<RdbmsTransactionEntry<T>>::new_own(created),
            )
            .await
            .map_err(wasmtime::Error::from_anyhow)?;
        }
        Ok(())
    });
    let begun = match spawned {
        Ok(_) => receiver.await.map_err(|_| {
            anyhow::Error::from(WorkerExecutorError::runtime(
                "RDBMS begin-transaction task ended without a result",
            ))
        }),
        Err(error) => Err(anyhow::Error::from(error)),
    }
    .and_then(|begun| begun);
    let begun = match begun {
        Ok(begun) => begun,
        Err(error) => {
            // The worker traps on the error, so the guest discarded nothing.
            delivery.suppress();
            return Err(error);
        }
    };
    delivery
        .deliver_at_accessor_terminal_with_delivered(
            accessor,
            Box::new(move |_| receipt.delivered()),
        )
        .await?;
    Ok(begun)
}

/// Begins the transaction scope after the admission, or reconstructs it in replay, and pushes
/// the transaction's resource.
async fn begin_scope<U, Ctx, T>(
    store: &RdbmsAccessor<U, Ctx>,
    initialized: Arc<std::sync::atomic::AtomicBool>,
    database_identity: Arc<OnceCell<String>>,
    owner: crate::durable_host::calls::TransactionScopeOwner,
    pool_key: RdbmsPoolKey,
    rdbms_service: Arc<dyn RdbmsService>,
    agent_id: AgentId,
) -> anyhow::Result<Result<Resource<RdbmsTransactionEntry<T>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + Send + Sync + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    let mut access = crate::durable_host::concurrent::AccessorContext::new(store, store.getter());
    let handler =
        RdbmsRemoteTransactionHandler::<T>::new(pool_key.clone(), agent_id, rdbms_service);
    let (begin_index, state) =
        match crate::durable_host::calls::begin_transaction_function(&mut access, owner, handler)
            .await
        {
            Ok(begun) => begun,
            Err(error) => {
                return match error.downcast::<RdbmsError>() {
                    Ok(error) => Ok(Err(error)),
                    Err(error) => Err(error),
                };
            }
        };
    let mut entry = access.with_ctx(|ctx| {
        if matches!(state, RdbmsTransactionState::Open(_)) {
            initialized.store(true, std::sync::atomic::Ordering::Release);
        }
        let persisted = !ctx.state.durability_is_suppressed();
        let mut entry = RdbmsTransactionEntry::new(pool_key, state, begin_index, persisted);
        entry.database_identity = database_identity;
        entry
    });
    drop::detach_recorded_drop(&mut access, &mut entry).await?;
    let resource = access.with_ctx(|ctx| {
        let resource = ctx.table().push_resource(entry)?;
        ctx.table().get_mut(&resource)?.resource_rep = Some(resource.rep());
        Ok::<_, anyhow::Error>(resource)
    })?;
    Ok(Ok(resource))
}

pub async fn db_transaction_commit<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
) -> anyhow::Result<Result<(), RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    db_transaction_end(accessor, entry, TransactionTerminal::Commit).await
}

pub async fn db_transaction_rollback<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
) -> anyhow::Result<Result<(), RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    db_transaction_end(accessor, entry, TransactionTerminal::Rollback).await
}

/// Selects one closer before the first await. A Store task owns the complete terminal protocol.
async fn db_transaction_end<U, Ctx, T>(
    accessor: &RdbmsAccessor<U, Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
    terminal: TransactionTerminal,
) -> anyhow::Result<Result<(), RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    let tx = with_import_access(accessor, |mut access| {
        access.get().table().get(&entry).cloned()
    })?;
    if tx.terminal.set(terminal).is_err() {
        return Ok(Err(RdbmsError::other_response_failure(
            "Transaction terminal is already selected",
        )));
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (activity, captured) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        (
            ctx.tail_work_tracker().activity(),
            ctx.attribution.capture(),
        )
    });
    accessor
        .spawn(async move |store: &RdbmsAccessor<U, Ctx>| {
            let _activity = activity;
            let mut access =
                crate::durable_host::concurrent::AccessorContext::new(store, store.getter());
            let ended = captured
                .run(async {
                    let ended =
                        end_transaction::<Ctx, T>(&mut access, tx.clone(), terminal).await?;
                    if tx.dropped.load(std::sync::atomic::Ordering::Acquire) {
                        access.with_ctx(|ctx| {
                            if ctx
                                .table()
                                .get(&entry)
                                .is_ok_and(|current| current.begin_index == tx.begin_index)
                            {
                                ctx.table().delete(
                                    Resource::<RdbmsTransactionEntry<T>>::new_own(entry.rep()),
                                )?;
                            }
                            Ok::<_, anyhow::Error>(())
                        })?;
                    }
                    Ok::<_, anyhow::Error>(ended)
                })
                .await;
            match sender.send(ended) {
                Ok(()) | Err(Ok(_)) => Ok(()),
                Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
            }
        })
        .map_err(anyhow::Error::from)?;
    let ended = receiver.await.map_err(|_| {
        anyhow::Error::from(WorkerExecutorError::runtime(
            "RDBMS transaction terminal task ended without a result",
        ))
    })??;
    if ended.discarded {
        // The recorded run discarded the result; withhold it until the guest drops the call.
        return std::future::pending().await;
    }
    if let Some(delivery) = ended.delivery {
        delivery.deliver_at_accessor_terminal(accessor).await?;
    }
    Ok(ended.result)
}

#[cfg(test)]
mod tests {
    use super::HandleReceipt;
    use test_r::test;

    #[test]
    fn handle_receipt_reports_whether_the_guest_received_the_handle() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        HandleReceipt(Some(sender)).delivered();
        assert_eq!(receiver.try_recv(), Ok(true));

        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        drop(HandleReceipt(Some(sender)));
        assert_eq!(receiver.try_recv(), Ok(false));
    }
}
