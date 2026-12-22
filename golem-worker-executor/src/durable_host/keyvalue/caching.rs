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

use anyhow::anyhow;
use futures::future::BoxFuture;
use golem_common::model::card::{KvVerb, PermissionTarget};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::{
    P3KeyvalueCacheDelete, P3KeyvalueCacheDeleteAdmission, P3KeyvalueCacheExists,
    P3KeyvalueCacheExistsAdmission, P3KeyvalueCacheGet, P3KeyvalueCacheGetAdmission,
    P3KeyvalueCacheGetOrSet, P3KeyvalueCacheGetOrSetAdmission, P3KeyvalueCacheSet,
    P3KeyvalueCacheSetAdmission, P3KeyvalueCacheVacancyFill, P3KeyvalueCacheVacancyFillAdmission,
};
use golem_common::model::oplog::{
    DeniablePair, DurableFunctionType, HostPayloadPair, HostRequestKVCacheKey,
    HostRequestKVCacheKeyAndTtl, HostRequestKVCacheKeyValueAndTtl, HostResponseCacheAdmissionUnit,
    HostResponseKVDelete, HostResponseKVGet, HostResponseKVUnit,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::{Arc, Mutex};
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::kv_target;
use crate::durable_host::concurrent::{
    AccessClaimOptions, CallReplayOutcome, Cancellable, DeferredCallReplayOutcome,
    DurableCallSession, access_invocation_id,
};
use crate::durable_host::keyvalue::environment_owner;
use crate::durable_host::keyvalue::error::ErrorEntry;
use crate::durable_host::keyvalue::types::{
    CACHE_BUCKET, CacheFillState, IncomingValueEntry, OutgoingValueEntry,
};
use crate::durable_host::runtime_image::resources::{HostResource, PushResource};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx, LiveAuthorizationPermit};
use crate::preview2::wasi::keyvalue::cache::{
    Error, FutureExistsResult, FutureGetOrSetResult, FutureGetResult, FutureResult, GetOrSetEntry,
    Host, HostFutureExistsResult, HostFutureExistsResultWithStore, HostFutureGetOrSetResult,
    HostFutureGetOrSetResultWithStore, HostFutureGetResult, HostFutureGetResultWithStore,
    HostFutureResult, HostFutureResultWithStore, HostVacancy, HostVacancyWithStore, HostWithStore,
    IncomingValue, Key, OutgoingValue, Vacancy,
};
use crate::workerctx::WorkerCtx;

pub struct CacheFutureGetResultEntry {
    pub(super) handle: Arc<Mutex<Option<DurableCallSession<P3KeyvalueCacheGet, Cancellable>>>>,
    pub(super) environment_id: EnvironmentId,
    pub(super) key: Key,
    pub(super) denied: Option<HostResponseKVGet>,
}

pub struct CacheFutureExistsResultEntry {
    pub(super) handle: Arc<Mutex<Option<DurableCallSession<P3KeyvalueCacheExists, Cancellable>>>>,
    pub(super) environment_id: EnvironmentId,
    pub(super) key: Key,
    pub(super) denied: Option<HostResponseKVDelete>,
}

pub struct CacheFutureResultEntry {
    pub(super) operation: CacheFutureResultOperation,
}

pub struct CacheFutureGetOrSetResultEntry {
    pub(super) handle: Arc<Mutex<Option<DurableCallSession<P3KeyvalueCacheGetOrSet, Cancellable>>>>,
    pub(super) environment_id: EnvironmentId,
    pub(super) key: Key,
    pub(super) permit: Option<LiveAuthorizationPermit>,
    pub(super) denied: Option<HostResponseKVGet>,
}

pub struct CacheVacancyEntry {
    pub(super) environment_id: EnvironmentId,
    pub(super) key: Key,
    pub(super) claim: Arc<Mutex<CacheVacancyClaim>>,
    pub(super) permit: Option<LiveAuthorizationPermit>,
}

pub(super) enum CacheVacancyClaim {
    Available,
    Claimed,
    Started,
}

pub(super) enum CacheFutureResultOperation {
    Set {
        handle: Arc<Mutex<Option<DurableCallSession<P3KeyvalueCacheSet, Cancellable>>>>,
        environment_id: EnvironmentId,
        key: Key,
        value: Vec<u8>,
        denied: Option<HostResponseKVUnit>,
    },
    Delete {
        handle: Arc<Mutex<Option<DurableCallSession<P3KeyvalueCacheDelete, Cancellable>>>>,
        environment_id: EnvironmentId,
        key: Key,
        denied: Option<HostResponseKVUnit>,
    },
}

fn missing_handle(function: &str) -> anyhow::Error {
    anyhow!("keyvalue::cache::{function} future result already consumed")
}

fn cache_key_targets<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    verb: KvVerb,
    key: &str,
) -> Result<Vec<PermissionTarget>, String> {
    accessor
        .with(|mut access| kv_target(environment_owner(access.get()), verb, CACHE_BUCKET, key))
        .map(|target| vec![target])
        .map_err(|error| error.to_string())
}

fn push_error<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    error: String,
) -> anyhow::Result<Resource<Error>> {
    Ok(ctx.table().push_resource(ErrorEntry::new(error))?)
}

fn push_incoming_value<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    value: Vec<u8>,
) -> anyhow::Result<Resource<IncomingValue>> {
    Ok(ctx.table().push_resource(IncomingValueEntry::new(value))?)
}

impl<Ctx: WorkerCtx> HostFutureGetResult for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostFutureGetResultWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn drop(
        accessor: &Accessor<U, Self>,
        rep: Resource<FutureGetResult>,
    ) -> anyhow::Result<()> {
        let handle = accessor.with(|mut access| {
            let ctx = access.get();
            ctx.observe_function_call("keyvalue::cache::future_get", "drop");
            let entry = ctx.table().delete(rep)?;
            let handle = entry.handle.lock().unwrap().take();
            Ok::<_, anyhow::Error>(handle)
        })?;
        if let Some(handle) = handle {
            if handle.is_live() {
                handle
                    .cancel_access(accessor, accessor.getter(), None)
                    .await?;
            } else {
                handle
                    .cancel_access_deferred(accessor, accessor.getter())
                    .await?;
            }
        }
        Ok(())
    }

    async fn get(
        accessor: &Accessor<U, Self>,
        self_: Resource<FutureGetResult>,
    ) -> anyhow::Result<Result<Option<Resource<IncomingValue>>, Resource<Error>>> {
        let (mut handle, environment_id, key, denied, key_value_service) =
            accessor.with(|mut access| {
                let ctx = access.get();
                let entry = ctx.table().get_mut(&self_)?;
                let handle = entry
                    .handle
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| missing_handle("get"))?;
                Ok::<_, anyhow::Error>((
                    handle,
                    entry.environment_id,
                    entry.key.clone(),
                    entry.denied.take(),
                    ctx.state.key_value_service.clone(),
                ))
            })?;

        let response = 'resp: {
            if handle.is_live() {
                if let Some(response) = denied {
                    break 'resp handle
                        .complete_access(accessor, accessor.getter(), response)
                        .await?;
                }
            } else {
                match handle.replay_access(accessor, accessor.getter()).await? {
                    CallReplayOutcome::Replayed(response) => break 'resp response,
                    CallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let result = key_value_service
                .get(environment_id, CACHE_BUCKET.to_string(), key)
                .await
                .map_err(|err| err.to_string());
            handle
                .complete_access(accessor, accessor.getter(), HostResponseKVGet { result })
                .await?
        };

        accessor.with(|mut access| match response.result {
            Ok(Some(value)) => Ok(Ok(Some(push_incoming_value(access.get(), value)?))),
            Ok(None) => Ok(Ok(None)),
            Err(error) => Ok(Err(push_error(access.get(), error)?)),
        })
    }
}

impl<Ctx: WorkerCtx> HostFutureExistsResult for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostFutureExistsResultWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn drop(
        accessor: &Accessor<U, Self>,
        rep: Resource<FutureExistsResult>,
    ) -> anyhow::Result<()> {
        let handle = accessor.with(|mut access| {
            let ctx = access.get();
            ctx.observe_function_call("keyvalue::cache::future_exists", "drop");
            let entry = ctx.table().delete(rep)?;
            let handle = entry.handle.lock().unwrap().take();
            Ok::<_, anyhow::Error>(handle)
        })?;
        if let Some(handle) = handle {
            if handle.is_live() {
                handle
                    .cancel_access(accessor, accessor.getter(), None)
                    .await?;
            } else {
                handle
                    .cancel_access_deferred(accessor, accessor.getter())
                    .await?;
            }
        }
        Ok(())
    }

    async fn get(
        accessor: &Accessor<U, Self>,
        self_: Resource<FutureExistsResult>,
    ) -> anyhow::Result<Result<bool, Resource<Error>>> {
        let (mut handle, environment_id, key, denied, key_value_service) =
            accessor.with(|mut access| {
                let ctx = access.get();
                let entry = ctx.table().get_mut(&self_)?;
                let handle = entry
                    .handle
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| missing_handle("exists"))?;
                Ok::<_, anyhow::Error>((
                    handle,
                    entry.environment_id,
                    entry.key.clone(),
                    entry.denied.take(),
                    ctx.state.key_value_service.clone(),
                ))
            })?;

        let response = 'resp: {
            if handle.is_live() {
                if let Some(response) = denied {
                    break 'resp handle
                        .complete_access(accessor, accessor.getter(), response)
                        .await?;
                }
            } else {
                match handle.replay_access(accessor, accessor.getter()).await? {
                    CallReplayOutcome::Replayed(response) => break 'resp response,
                    CallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let result = key_value_service
                .exists(environment_id, CACHE_BUCKET.to_string(), key)
                .await
                .map_err(|err| err.to_string());
            handle
                .complete_access(accessor, accessor.getter(), HostResponseKVDelete { result })
                .await?
        };

        accessor.with(|mut access| match response.result {
            Ok(exists) => Ok(Ok(exists)),
            Err(error) => Ok(Err(push_error(access.get(), error)?)),
        })
    }
}

impl<Ctx: WorkerCtx> HostFutureResult for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostFutureResultWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn drop(accessor: &Accessor<U, Self>, rep: Resource<FutureResult>) -> anyhow::Result<()> {
        enum Handle {
            Set(DurableCallSession<P3KeyvalueCacheSet, Cancellable>),
            Delete(DurableCallSession<P3KeyvalueCacheDelete, Cancellable>),
        }

        let handle = accessor.with(|mut access| {
            let ctx = access.get();
            ctx.observe_function_call("keyvalue::cache::future_result", "drop");
            let entry = ctx.table().delete(rep)?;
            Ok::<_, anyhow::Error>(match entry.operation {
                CacheFutureResultOperation::Set { handle, .. } => {
                    handle.lock().unwrap().take().map(Handle::Set)
                }
                CacheFutureResultOperation::Delete { handle, .. } => {
                    handle.lock().unwrap().take().map(Handle::Delete)
                }
            })
        })?;

        match handle {
            Some(Handle::Set(handle)) => {
                if handle.is_live() {
                    handle
                        .cancel_access(accessor, accessor.getter(), None)
                        .await?;
                } else {
                    handle
                        .cancel_access_deferred(accessor, accessor.getter())
                        .await?;
                }
            }
            Some(Handle::Delete(handle)) => {
                if handle.is_live() {
                    handle
                        .cancel_access(accessor, accessor.getter(), None)
                        .await?;
                } else {
                    handle
                        .cancel_access_deferred(accessor, accessor.getter())
                        .await?;
                }
            }
            None => {}
        }
        Ok(())
    }

    async fn get(
        accessor: &Accessor<U, Self>,
        self_: Resource<FutureResult>,
    ) -> anyhow::Result<Result<(), Resource<Error>>> {
        enum Action {
            Set {
                handle: DurableCallSession<P3KeyvalueCacheSet, Cancellable>,
                environment_id: EnvironmentId,
                key: Key,
                value: Vec<u8>,
                denied: Option<HostResponseKVUnit>,
            },
            Delete {
                handle: DurableCallSession<P3KeyvalueCacheDelete, Cancellable>,
                environment_id: EnvironmentId,
                key: Key,
                denied: Option<HostResponseKVUnit>,
            },
        }

        let (action, key_value_service) = accessor.with(|mut access| {
            let ctx = access.get();
            let entry = ctx.table().get_mut(&self_)?;
            let action = match &mut entry.operation {
                CacheFutureResultOperation::Set {
                    handle,
                    environment_id,
                    key,
                    value,
                    denied,
                } => Action::Set {
                    handle: handle
                        .lock()
                        .unwrap()
                        .take()
                        .ok_or_else(|| missing_handle("set"))?,
                    environment_id: *environment_id,
                    key: key.clone(),
                    value: std::mem::take(value),
                    denied: denied.take(),
                },
                CacheFutureResultOperation::Delete {
                    handle,
                    environment_id,
                    key,
                    denied,
                } => Action::Delete {
                    handle: handle
                        .lock()
                        .unwrap()
                        .take()
                        .ok_or_else(|| missing_handle("delete"))?,
                    environment_id: *environment_id,
                    key: key.clone(),
                    denied: denied.take(),
                },
            };
            Ok::<_, anyhow::Error>((action, ctx.state.key_value_service.clone()))
        })?;

        let response = match action {
            Action::Set {
                mut handle,
                environment_id,
                key,
                value,
                denied,
            } => 'resp: {
                if handle.is_live() {
                    if let Some(response) = denied {
                        break 'resp handle
                            .complete_access(accessor, accessor.getter(), response)
                            .await?;
                    }
                } else {
                    match handle.replay_access(accessor, accessor.getter()).await? {
                        CallReplayOutcome::Replayed(response) => break 'resp response,
                        CallReplayOutcome::Incomplete(live) => handle = live,
                    }
                }

                let result = key_value_service
                    .set(environment_id, CACHE_BUCKET.to_string(), key, value)
                    .await
                    .map_err(|err| err.to_string());
                handle
                    .complete_access(accessor, accessor.getter(), HostResponseKVUnit { result })
                    .await?
            }
            Action::Delete {
                mut handle,
                environment_id,
                key,
                denied,
            } => 'resp: {
                if handle.is_live() {
                    if let Some(response) = denied {
                        break 'resp handle
                            .complete_access(accessor, accessor.getter(), response)
                            .await?;
                    }
                } else {
                    match handle.replay_access(accessor, accessor.getter()).await? {
                        CallReplayOutcome::Replayed(response) => break 'resp response,
                        CallReplayOutcome::Incomplete(live) => handle = live,
                    }
                }

                let result = key_value_service
                    .delete(environment_id, CACHE_BUCKET.to_string(), key)
                    .await
                    .map_err(|err| err.to_string());
                handle
                    .complete_access(accessor, accessor.getter(), HostResponseKVUnit { result })
                    .await?
            }
        };

        accessor.with(|mut access| match response.result {
            Ok(()) => Ok(Ok(())),
            Err(error) => Ok(Err(push_error(access.get(), error)?)),
        })
    }
}

impl<Ctx: WorkerCtx> HostFutureGetOrSetResult for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostFutureGetOrSetResultWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn drop(
        accessor: &Accessor<U, Self>,
        rep: Resource<FutureGetOrSetResult>,
    ) -> anyhow::Result<()> {
        let handle = accessor.with(|mut access| {
            let ctx = access.get();
            ctx.observe_function_call("keyvalue::cache::future_get_or_set", "drop");
            let entry = ctx.table().delete(rep)?;
            let handle = entry.handle.lock().unwrap().take();
            Ok::<_, anyhow::Error>(handle)
        })?;
        if let Some(handle) = handle {
            if handle.is_live() {
                handle
                    .cancel_access(accessor, accessor.getter(), None)
                    .await?;
            } else {
                handle
                    .cancel_access_deferred(accessor, accessor.getter())
                    .await?;
            }
        }
        Ok(())
    }

    async fn get(
        accessor: &Accessor<U, Self>,
        self_: Resource<FutureGetOrSetResult>,
    ) -> anyhow::Result<Result<GetOrSetEntry, Resource<Error>>> {
        let (mut handle, environment_id, key, permit, denied, key_value_service) =
            accessor.with(|mut access| {
                let ctx = access.get();
                let entry = ctx.table().get_mut(&self_)?;
                let handle = entry
                    .handle
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| missing_handle("get_or_set"))?;
                Ok::<_, anyhow::Error>((
                    handle,
                    entry.environment_id,
                    entry.key.clone(),
                    entry.permit,
                    entry.denied.take(),
                    ctx.state.key_value_service.clone(),
                ))
            })?;

        let response = 'resp: {
            if handle.is_live() {
                if let Some(response) = denied {
                    break 'resp handle
                        .complete_access(accessor, accessor.getter(), response)
                        .await?;
                }
            } else {
                match handle.replay_access(accessor, accessor.getter()).await? {
                    CallReplayOutcome::Replayed(response) => break 'resp response,
                    CallReplayOutcome::Incomplete(live) => handle = live,
                }
            }

            let result = key_value_service
                .get(environment_id, CACHE_BUCKET.to_string(), key.clone())
                .await
                .map_err(|err| err.to_string());
            handle
                .complete_access(accessor, accessor.getter(), HostResponseKVGet { result })
                .await?
        };

        accessor.with(|mut access| match response.result {
            Ok(Some(value)) => Ok(Ok(GetOrSetEntry::Occupied(push_incoming_value(
                access.get(),
                value,
            )?))),
            Ok(None) => {
                let vacancy = access.get().table().push_resource(CacheVacancyEntry {
                    environment_id,
                    key,
                    claim: Arc::new(Mutex::new(CacheVacancyClaim::Available)),
                    permit,
                })?;
                Ok(Ok(GetOrSetEntry::Vacant(vacancy)))
            }
            Err(error) => Ok(Err(push_error(access.get(), error)?)),
        })
    }
}

impl<Ctx: WorkerCtx> HostVacancy for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostVacancyWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn vacancy_fill(
        accessor: &Accessor<U, Self>,
        self_: Resource<Vacancy>,
        ttl_ms: Option<u32>,
    ) -> anyhow::Result<Resource<OutgoingValue>> {
        let (environment_id, key, permit, claim) = accessor.with(|mut access| {
            let ctx = access.get();
            let is_live = ctx.state.is_live();
            let entry = ctx.table().get(&self_)?;
            let mut claim = entry.claim.lock().unwrap();
            if !matches!(*claim, CacheVacancyClaim::Available) {
                return Err(anyhow!("keyvalue::cache vacancy is already filled"));
            }
            *claim = if is_live {
                CacheVacancyClaim::Started
            } else {
                CacheVacancyClaim::Claimed
            };
            Ok::<_, anyhow::Error>((
                entry.environment_id,
                entry.key.clone(),
                entry.permit,
                entry.claim.clone(),
            ))
        })?;
        cache_admission_with_start::<P3KeyvalueCacheVacancyFill, P3KeyvalueCacheVacancyFillAdmission, _, _, _, _>(
            accessor,
            HostRequestKVCacheKeyAndTtl {
                key: key.clone(),
                ttl_ms,
            },
            move |accessor, request, options| {
                Box::pin(async move {
                    let session = DurableCallSession::<P3KeyvalueCacheVacancyFill, Cancellable>::start_access_with_options(
                        accessor,
                        accessor.getter(),
                        DurableFunctionType::WriteRemote,
                        options,
                        request,
                    )
                    .await?;
                    *claim.lock().unwrap() = CacheVacancyClaim::Started;
                    Ok(CachePreparedOperation { session, permit: None, denied: None })
                })
            },
            move |source, _environment_id, _permit, _denied| {
                let destination = Arc::new(Mutex::new(None));
                let outgoing = OutgoingValueEntry::new_cache_fill(CacheFillState {
                    handle: destination.clone(),
                    environment_id,
                    key,
                    _permit: permit,
                });
                (outgoing, move || {
                    let session = source.lock().unwrap().take();
                    *destination.lock().unwrap() = session;
                })
            },
        )
        .await
    }

    async fn drop(accessor: &Accessor<U, Self>, rep: Resource<Vacancy>) -> anyhow::Result<()> {
        // An unfilled vacancy reserves its key only in memory: deleting the entry releases the
        // reservation and its permit, so the release records nothing and replays at any point.
        accessor.with(|mut access| {
            let ctx = access.get();
            ctx.observe_function_call("keyvalue::cache::vacancy", "drop");
            ctx.table().delete(rep)?;
            Ok(())
        })
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

struct CachePreparedOperation<P: HostPayloadPair> {
    session: DurableCallSession<P, Cancellable>,
    permit: Option<LiveAuthorizationPermit>,
    denied: Option<P::Resp>,
}

async fn cache_admission<P, A, T, U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    request: P::Req,
    targets: Result<Vec<PermissionTarget>, String>,
    operation_type: DurableFunctionType,
    entry: impl FnOnce(
        Arc<Mutex<Option<DurableCallSession<P, Cancellable>>>>,
        EnvironmentId,
        Option<LiveAuthorizationPermit>,
        Option<P::Resp>,
    ) -> T
    + Send
    + 'static,
) -> anyhow::Result<Resource<T>>
where
    P: DeniablePair,
    P::Req: Clone + Sync,
    A: HostPayloadPair<Req = P::Req, Resp = HostResponseCacheAdmissionUnit>,
    T: HostResource,
{
    cache_admission_with_start::<P, A, T, U, Ctx, _>(
        accessor,
        request,
        move |accessor, request, options| {
            Box::pin(async move {
                let (session, decision) =
                    DurableCallSession::<P, Cancellable>::start_authorized_access(
                        accessor,
                        accessor.getter(),
                        operation_type,
                        options,
                        request.clone(),
                        targets,
                    )
                    .await?;
                let (permit, denied) = match decision {
                    Some(Ok(permit)) => (Some(permit), None),
                    Some(Err(denial)) => (None, Some(P::denied(&request, &denial))),
                    None => (None, None),
                };
                Ok(CachePreparedOperation {
                    session,
                    permit,
                    denied,
                })
            })
        },
        move |session, environment_id, permit, denied| {
            (entry(session, environment_id, permit, denied), || {})
        },
    )
    .await
}

async fn cache_admission_with_start<P, A, T, U: Send + 'static, Ctx: WorkerCtx, D>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    request: P::Req,
    start: impl for<'a> FnOnce(
        &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        P::Req,
        AccessClaimOptions,
    ) -> BoxFuture<'a, anyhow::Result<CachePreparedOperation<P>>>
    + Send
    + 'static,
    entry: impl FnOnce(
        Arc<Mutex<Option<DurableCallSession<P, Cancellable>>>>,
        EnvironmentId,
        Option<LiveAuthorizationPermit>,
        Option<P::Resp>,
    ) -> (T, D)
    + Send
    + 'static,
) -> anyhow::Result<Resource<T>>
where
    P: HostPayloadPair,
    P::Req: Clone + Sync,
    A: HostPayloadPair<Req = P::Req, Resp = HostResponseCacheAdmissionUnit>,
    T: HostResource,
    D: FnOnce() + Send + 'static,
{
    let invocation_id = access_invocation_id(accessor, accessor.getter())?;
    let (environment_id, captured, activity) = with_import_access(accessor, |mut access| {
        let ctx = access.get();
        ctx.observe_function_call(P::INTERFACE, P::FUNCTION);
        (
            ctx.owned_agent_id.environment_id(),
            ctx.attribution.capture(),
            ctx.tail_work_tracker().activity(),
        )
    });
    let (mut send, receive) = tokio::sync::oneshot::channel();
    accessor.spawn(async move |accessor| {
        captured
            .run(async move {
                let _activity = activity;
                let session = Arc::new(Mutex::new(None));
                let (delivered, disposition) = tokio::sync::oneshot::channel();
                let result = async {
                    let mut admission =
                        DurableCallSession::<A, Cancellable>::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::ReadLocal,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request.clone(),
                        )
                        .await?;
                    let prepared = start(
                        accessor,
                        request.clone(),
                        AccessClaimOptions {
                            invocation_id,
                            ..Default::default()
                        },
                    )
                    .await?;
                    *session.lock().unwrap() = Some(prepared.session);
                    let delivery = 'admission: {
                        if !admission.is_live() {
                            match admission
                                .replay_access_deferred_owned(
                                    accessor,
                                    accessor.getter(),
                                    send.closed(),
                                )
                                .await?
                            {
                                Some(DeferredCallReplayOutcome::Replayed(_, delivery)) => {
                                    break 'admission delivery;
                                }
                                Some(DeferredCallReplayOutcome::Incomplete(live)) => {
                                    admission = live
                                }
                                None => return Ok::<_, anyhow::Error>(None),
                            }
                        }
                        if send.is_closed() {
                            if !admission.teardown_probe().is_tearing_down() {
                                admission
                                    .cancel_access(accessor, accessor.getter(), None)
                                    .await?;
                            }
                            return Ok(None);
                        }
                        admission
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponseCacheAdmissionUnit {},
                            )
                            .await?
                            .1
                    };
                    let (entry, on_delivered) = entry(
                        session.clone(),
                        environment_id,
                        prepared.permit,
                        prepared.denied,
                    );
                    Ok(Some((entry, delivery, delivered, on_delivered)))
                }
                .await;
                let failure = match result {
                    Ok(Some(payload)) => {
                        let _ = send.send(Ok(payload));
                        None
                    }
                    Ok(None) => {
                        drop(send);
                        None
                    }
                    Err(error) => match send.send(Err(error)) {
                        Ok(()) => None,
                        Err(Err(error)) => Some(error),
                        Err(Ok(_)) => unreachable!(),
                    },
                };
                if disposition.await.is_err() {
                    let handle = session.lock().unwrap().take();
                    if let Some(handle) = handle {
                        if handle.teardown_probe().is_tearing_down() {
                            drop(handle);
                        } else if handle.is_live() {
                            handle
                                .cancel_access(accessor, accessor.getter(), None)
                                .await?;
                        } else {
                            handle
                                .cancel_access_deferred(accessor, accessor.getter())
                                .await?;
                        }
                    }
                }
                match failure {
                    Some(error) => Err(wasmtime::Error::from_anyhow(error)),
                    None => Ok(()),
                }
            })
            .await
    })?;
    let (entry, delivery, delivered, on_delivered) = receive.await.map_err(|_| {
        WorkerExecutorError::runtime(format!(
            "cache {} admission continuation ended without a result",
            P::FUNCTION
        ))
    })??;
    delivery
        .deliver_at_accessor_terminal_with_result(
            accessor,
            || {
                accessor.with(|mut access| {
                    Ok::<_, anyhow::Error>(access.get().table().push_resource(entry)?)
                })
            },
            Box::new(move |_| {
                on_delivered();
                let _ = delivered.send(());
            }),
        )
        .await
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn get(
        accessor: &Accessor<U, Self>,
        k: Key,
    ) -> anyhow::Result<Resource<FutureGetResult>> {
        let targets = cache_key_targets(accessor, KvVerb::Read, &k);
        cache_admission::<P3KeyvalueCacheGet, P3KeyvalueCacheGetAdmission, _, _, _>(
            accessor,
            HostRequestKVCacheKey { key: k.clone() },
            targets,
            DurableFunctionType::ReadRemote,
            move |handle, environment_id, _permit, denied| CacheFutureGetResultEntry {
                handle,
                environment_id,
                key: k,
                denied,
            },
        )
        .await
    }

    async fn exists(
        accessor: &Accessor<U, Self>,
        k: Key,
    ) -> anyhow::Result<Resource<FutureExistsResult>> {
        let targets = cache_key_targets(accessor, KvVerb::Read, &k);
        cache_admission::<P3KeyvalueCacheExists, P3KeyvalueCacheExistsAdmission, _, _, _>(
            accessor,
            HostRequestKVCacheKey { key: k.clone() },
            targets,
            DurableFunctionType::ReadRemote,
            move |handle, environment_id, _permit, denied| CacheFutureExistsResultEntry {
                handle,
                environment_id,
                key: k,
                denied,
            },
        )
        .await
    }

    async fn set(
        accessor: &Accessor<U, Self>,
        k: Key,
        v: Resource<OutgoingValue>,
        ttl_ms: Option<u32>,
    ) -> anyhow::Result<Resource<FutureResult>> {
        let targets = cache_key_targets(accessor, KvVerb::Write, &k);
        let (value, length) = accessor.with(|mut access| {
            let body = access.get().table().get(&v)?.body.read().unwrap();
            Ok::<_, anyhow::Error>((body.clone(), body.len()))
        })?;
        let request = HostRequestKVCacheKeyValueAndTtl {
            key: k.clone(),
            length,
            ttl_ms,
        };
        cache_admission::<P3KeyvalueCacheSet, P3KeyvalueCacheSetAdmission, _, _, _>(
            accessor,
            request,
            targets,
            DurableFunctionType::WriteRemote,
            move |handle, environment_id, _permit, denied| CacheFutureResultEntry {
                operation: CacheFutureResultOperation::Set {
                    handle,
                    environment_id,
                    key: k,
                    // Incomplete replay still needs the captured bytes; only a recorded denial
                    // suppresses them.
                    value: if denied.is_some() { Vec::new() } else { value },
                    denied,
                },
            },
        )
        .await
    }

    async fn get_or_set(
        accessor: &Accessor<U, Self>,
        k: Key,
    ) -> anyhow::Result<Resource<FutureGetOrSetResult>> {
        let owner = accessor.with(|mut access| environment_owner(access.get()));
        let targets = [
            kv_target(owner.clone(), KvVerb::Read, CACHE_BUCKET, &k),
            kv_target(owner, KvVerb::Write, CACHE_BUCKET, &k),
        ]
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string());
        cache_admission::<P3KeyvalueCacheGetOrSet, P3KeyvalueCacheGetOrSetAdmission, _, _, _>(
            accessor,
            HostRequestKVCacheKey { key: k.clone() },
            targets,
            DurableFunctionType::ReadRemote,
            move |handle, environment_id, permit, denied| CacheFutureGetOrSetResultEntry {
                handle,
                environment_id,
                key: k,
                permit,
                denied,
            },
        )
        .await
    }

    async fn delete(
        accessor: &Accessor<U, Self>,
        k: Key,
    ) -> anyhow::Result<Resource<FutureResult>> {
        let targets = cache_key_targets(accessor, KvVerb::Delete, &k);
        cache_admission::<P3KeyvalueCacheDelete, P3KeyvalueCacheDeleteAdmission, _, _, _>(
            accessor,
            HostRequestKVCacheKey { key: k.clone() },
            targets,
            DurableFunctionType::WriteRemote,
            move |handle, environment_id, _permit, denied| CacheFutureResultEntry {
                operation: CacheFutureResultOperation::Delete {
                    handle,
                    environment_id,
                    key: k,
                    denied,
                },
            },
        )
        .await
    }
}
