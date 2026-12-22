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

use golem_common::model::oplog::host_functions::{
    BlobstoreContainerClear, BlobstoreContainerDeleteObject, BlobstoreContainerDeleteObjects,
    BlobstoreContainerGetData, BlobstoreContainerHasObject, BlobstoreContainerListObject,
    BlobstoreContainerObjectInfo, BlobstoreContainerWriteData,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestBlobStoreContainer, HostRequestBlobStoreContainerAndObject,
    HostRequestBlobStoreContainerAndObjects, HostRequestBlobStoreGetData,
    HostRequestBlobStoreWriteData, HostResponseBlobStoreContains, HostResponseBlobStoreGetData,
    HostResponseBlobStoreListObjects, HostResponseBlobStoreObjectMetadata,
    HostResponseBlobStoreUnit,
};
use wasmtime::component::{Accessor, HasSelf, Resource, StreamReader};
use wasmtime_wasi::IoView;

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::blobstore::types::{
    ContainerEntry, IncomingValueEntry, OutgoingValueEntry,
};
use crate::durable_host::blobstore::{
    await_blob_provider, classify_blob_store_error, container_target, object_target,
};
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, Cancellable, DeferredCallReplayOutcome,
    DurableCallSession, NotCancellable, access_invocation_id, reserve_invocation_id_before_await,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::{DurabilityHost, DurableWorkerCtx, InternalRetryResult};
use crate::metrics::storage::{
    STORAGE_TYPE_BLOB_STORE, record_storage_bytes_written, record_storage_objects_deleted,
    record_storage_objects_written,
};
use crate::preview2::wasi::blobstore::container::{
    Container, ContainerMetadata, Error, Host, HostContainer, HostContainerWithStore,
    IncomingValue, ObjectMetadata, ObjectName, OutgoingValue,
};
use crate::services::blob_store::require_known_blob_result;
use crate::workerctx::WorkerCtx;
use golem_common::model::RetryProperties;
use golem_common::model::card::BlobVerb;
use golem_service_base::error::worker_executor::WorkerExecutorError;

async fn list_objects_durable_access<Ctx: WorkerCtx, T: 'static>(
    accessor: &Accessor<T, HasSelf<DurableWorkerCtx<Ctx>>>,
    container: Resource<Container>,
) -> anyhow::Result<Result<StreamReader<ObjectName>, Error>> {
    reserve_invocation_id_before_await(accessor, accessor.getter())?;
    let (environment_id, container_name, blob_store_service) = accessor.with(|mut host| {
        let ctx = host.get();
        let environment_id = ctx.state.owned_agent_id.environment_id();
        let container_name = ctx
            .as_wasi_view()
            .table()
            .get::<ContainerEntry>(&container)
            .map(|container_entry| container_entry.name.clone())?;
        Ok::<_, anyhow::Error>((
            environment_id,
            container_name,
            ctx.state.blob_store_service.clone(),
        ))
    })?;

    let targets = accessor.with(|mut host| {
        let ctx = host.get();
        container_target(ctx, BlobVerb::List, &container_name).map(|target| vec![target])
    });

    let request = HostRequestBlobStoreContainer {
        container: container_name.clone(),
    };
    let (mut call, decision) =
        DurableCallSession::<BlobstoreContainerListObject, Cancellable>::start_authorized_access(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadRemote,
            AccessClaimOptions::default(),
            request,
            targets,
        )
        .await?;
    let (response, delivery) = 'response: {
        if !call.is_live() {
            match call
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                    break 'response (response, delivery);
                }
                DeferredCallReplayOutcome::Incomplete(live) => call = live,
            }
        }
        let result = match decision.and_then(Result::err) {
            Some(denial) => Err(denial),
            None => loop {
                let interrupt = with_import_access(accessor, |mut access| {
                    access.get().create_interrupt_signal()
                });
                let result = await_blob_provider(
                    interrupt,
                    blob_store_service.list_objects(environment_id, container_name.clone()),
                )
                .await
                .map_err(|kind| call.trap(anyhow::Error::new(kind)))?;
                match call
                    .try_trigger_retry_or_loop_context(
                        accessor,
                        accessor.getter(),
                        &result,
                        classify_blob_store_error,
                        RetryProperties::new(),
                    )
                    .await?
                {
                    InternalRetryResult::Persist => break result.map_err(|err| err.to_string()),
                    InternalRetryResult::RetryInternally => continue,
                }
            },
        };
        call.complete_access_deferred(
            accessor,
            accessor.getter(),
            HostResponseBlobStoreListObjects { result },
        )
        .await?
    };
    delivery
        .deliver_at_accessor_terminal_with_result(
            accessor,
            || match response.result {
                Ok(objects) => with_import_access(accessor, |mut access| {
                    Ok(Ok(StreamReader::new(&mut access, objects)?))
                }),
                Err(err) => Ok(Err(err)),
            },
            Box::new(|_| {}),
        )
        .await
}

impl<Ctx: WorkerCtx> HostContainer for DurableWorkerCtx<Ctx> {
    async fn name(
        &mut self,
        container: Resource<Container>,
    ) -> anyhow::Result<Result<String, Error>> {
        self.observe_function_call("blobstore::container::container", "name");
        let name = self
            .as_wasi_view()
            .table()
            .get::<ContainerEntry>(&container)
            .map(|container_entry| container_entry.name.clone())?;
        Ok(Ok(name))
    }

    async fn info(
        &mut self,
        container: Resource<Container>,
    ) -> anyhow::Result<Result<ContainerMetadata, Error>> {
        self.observe_function_call("blobstore::container::container", "info");
        let info = self
            .as_wasi_view()
            .table()
            .get::<ContainerEntry>(&container)
            .map(|container_entry| ContainerMetadata {
                name: container_entry.name.clone(),
                created_at: container_entry.created_at,
            })?;
        Ok(Ok(info))
    }

    async fn drop(&mut self, container: Resource<Container>) -> anyhow::Result<()> {
        self.observe_function_call("blobstore::container::container", "drop");
        self.as_wasi_view()
            .table()
            .delete::<ContainerEntry>(container)?;
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostContainerWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn delete_object(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
        name: ObjectName,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, limits, request, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let container_name = ctx
                    .as_wasi_view()
                    .table()
                    .get::<ContainerEntry>(&container)?
                    .name
                    .clone();
                let targets = object_target(ctx, BlobVerb::Delete, &container_name, &name)
                    .map(|target| vec![target]);
                Ok::<_, anyhow::Error>((
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    HostRequestBlobStoreContainerAndObject {
                        container: container_name,
                        object: name,
                    },
                    targets,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                ))
            })?;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            BlobstoreContainerDeleteObject,
                            NotCancellable,
                        >::start_authorized_access(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request.clone(),
                            targets,
                        )
                        .await?;
                        if !call.is_live() {
                            // Only replay resolution and allowed terminal failures are softened.
                            // Recorded retry-backoff failures still propagate as host errors.
                            match call
                                .replay_guest_deferred(&mut AccessorContext::new(
                                    accessor,
                                    accessor.getter(),
                                ))
                                .await
                            {
                                Ok(DeferredCallReplayOutcome::Replayed(response, delivery)) => {
                                    return Ok((response.result, Some(delivery)));
                                }
                                Ok(DeferredCallReplayOutcome::Incomplete(mut live)) => {
                                    live.wait_recorded_retry_backoff(accessor, accessor.getter())
                                        .await?;
                                    call = live;
                                }
                                Err(error) => return Ok((Err(format!("{error:?}")), None)),
                            }
                        }
                        if let Some(denial) = decision.and_then(Result::err) {
                            let (response, delivery) = call
                                .complete_access_deferred(
                                    accessor,
                                    accessor.getter(),
                                    HostResponseBlobStoreUnit {
                                        result: Err(denial),
                                    },
                                )
                                .await?;
                            return Ok((response.result, Some(delivery)));
                        }
                        let result = loop {
                            let result = service
                                .delete_object(
                                    limits.clone(),
                                    environment_id,
                                    request.container.clone(),
                                    request.object.clone(),
                                )
                                .await;
                            let result = require_known_blob_result(result)
                                .map_err(|failure| call.trap(anyhow::Error::new(failure)))?;
                            match call
                                .try_trigger_retry_or_loop_context(
                                    accessor,
                                    accessor.getter(),
                                    &result,
                                    classify_blob_store_error,
                                    RetryProperties::new(),
                                )
                                .await?
                            {
                                InternalRetryResult::Persist => {
                                    if let Ok(mutation) = &result {
                                        record_storage_objects_deleted(
                                            STORAGE_TYPE_BLOB_STORE,
                                            mutation.objects_deleted,
                                        );
                                    }
                                    break result.map(|_| ()).map_err(|error| error.to_string());
                                }
                                InternalRetryResult::RetryInternally => continue,
                            }
                        };
                        match call
                            .complete_access_deferred(
                                accessor,
                                accessor.getter(),
                                HostResponseBlobStoreUnit { result },
                            )
                            .await
                        {
                            Ok((response, delivery)) => Ok((response.result, Some(delivery))),
                            Err(error) => Ok((Err(format!("{:?}", error.source)), None)),
                        }
                    }
                    .await;
                    match send.send(result) {
                        Ok(()) | Err(Ok(_)) => Ok(()),
                        Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    }
                })
                .await
        })?;
        let (result, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("delete-object continuation ended without a result")
        })??;
        if let Some(delivery) = delivery {
            delivery.deliver_at_accessor_terminal(accessor).await?;
        }
        Ok(result)
    }

    async fn write_data(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
        name: ObjectName,
        data: Resource<OutgoingValue>,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, limits, request, targets, bytes, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let container_name = ctx
                    .as_wasi_view()
                    .table()
                    .get::<ContainerEntry>(&container)?
                    .name
                    .clone();
                let bytes = ctx
                    .as_wasi_view()
                    .table()
                    .get::<OutgoingValueEntry>(&data)?
                    .body
                    .read()
                    .unwrap()
                    .clone();
                let targets = object_target(ctx, BlobVerb::Write, &container_name, &name)
                    .map(|target| vec![target]);
                Ok::<_, anyhow::Error>((
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    HostRequestBlobStoreWriteData {
                        container: container_name,
                        object: name,
                        length: bytes.len() as u64,
                    },
                    targets,
                    bytes,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                ))
            })?;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            BlobstoreContainerWriteData,
                            NotCancellable,
                        >::start_authorized_access(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request.clone(),
                            targets,
                        )
                        .await?;
                        if !call.is_live() {
                            match call
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    return Ok((response, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => call = live,
                            }
                        }
                        let result = match decision.and_then(Result::err) {
                            Some(denial) => Err(denial),
                            None => loop {
                                let result = service
                                    .write_data(
                                        limits.clone(),
                                        environment_id,
                                        &request.container,
                                        &request.object,
                                        &bytes,
                                    )
                                    .await;
                                let result = require_known_blob_result(result)
                                    .map_err(|failure| call.trap(anyhow::Error::new(failure)))?;
                                match call
                                    .try_trigger_retry_or_loop_context(
                                        accessor,
                                        accessor.getter(),
                                        &result,
                                        classify_blob_store_error,
                                        RetryProperties::new(),
                                    )
                                    .await?
                                {
                                    InternalRetryResult::Persist => {
                                        if result.is_ok() {
                                            record_storage_bytes_written(
                                                STORAGE_TYPE_BLOB_STORE,
                                                request.length,
                                            );
                                            record_storage_objects_written(
                                                STORAGE_TYPE_BLOB_STORE,
                                                1,
                                            );
                                        }
                                        break result
                                            .map(|_| ())
                                            .map_err(|error| error.to_string());
                                    }
                                    InternalRetryResult::RetryInternally => continue,
                                }
                            },
                        };
                        call.complete_access_deferred(
                            accessor,
                            accessor.getter(),
                            HostResponseBlobStoreUnit { result },
                        )
                        .await
                        .map_err(anyhow::Error::from)
                    }
                    .await;
                    match send.send(result) {
                        Ok(()) | Err(Ok(_)) => Ok(()),
                        Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    }
                })
                .await
        })?;
        let (response, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("write-data continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn delete_objects(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
        names: Vec<ObjectName>,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, limits, request, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let container_name = ctx
                    .as_wasi_view()
                    .table()
                    .get::<ContainerEntry>(&container)?
                    .name
                    .clone();
                let targets = names
                    .iter()
                    .map(|name| object_target(ctx, BlobVerb::Delete, &container_name, name))
                    .collect::<Result<Vec<_>, _>>();
                Ok::<_, anyhow::Error>((
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    HostRequestBlobStoreContainerAndObjects {
                        container: container_name,
                        objects: names,
                    },
                    targets,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                ))
            })?;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            BlobstoreContainerDeleteObjects,
                            NotCancellable,
                        >::start_authorized_access(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request.clone(),
                            targets,
                        )
                        .await?;
                        if !call.is_live() {
                            match call
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    return Ok((response, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => call = live,
                            }
                        }
                        let result = match decision.and_then(Result::err) {
                            Some(denial) => Err(denial),
                            None => loop {
                                let result = service
                                    .delete_objects(
                                        limits.clone(),
                                        environment_id,
                                        &request.container,
                                        &request.objects,
                                    )
                                    .await;
                                let result = require_known_blob_result(result)
                                    .map_err(|failure| call.trap(anyhow::Error::new(failure)))?;
                                match call
                                    .try_trigger_retry_or_loop_context(
                                        accessor,
                                        accessor.getter(),
                                        &result,
                                        classify_blob_store_error,
                                        RetryProperties::new(),
                                    )
                                    .await?
                                {
                                    InternalRetryResult::Persist => {
                                        if let Ok(mutation) = &result {
                                            record_storage_objects_deleted(
                                                STORAGE_TYPE_BLOB_STORE,
                                                mutation.objects_deleted,
                                            );
                                        }
                                        break result
                                            .map(|_| ())
                                            .map_err(|error| error.to_string());
                                    }
                                    InternalRetryResult::RetryInternally => continue,
                                }
                            },
                        };
                        call.complete_access_deferred(
                            accessor,
                            accessor.getter(),
                            HostResponseBlobStoreUnit { result },
                        )
                        .await
                        .map_err(anyhow::Error::from)
                    }
                    .await;
                    match send.send(result) {
                        Ok(()) | Err(Ok(_)) => Ok(()),
                        Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    }
                })
                .await
        })?;
        let (response, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("delete-objects continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn clear(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, limits, request, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let container_name = ctx
                    .as_wasi_view()
                    .table()
                    .get::<ContainerEntry>(&container)?
                    .name
                    .clone();
                let targets = container_target(ctx, BlobVerb::Delete, &container_name)
                    .map(|target| vec![target]);
                Ok::<_, anyhow::Error>((
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    HostRequestBlobStoreContainer {
                        container: container_name,
                    },
                    targets,
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                ))
            })?;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            BlobstoreContainerClear,
                            NotCancellable,
                        >::start_authorized_access(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request.clone(),
                            targets,
                        )
                        .await?;
                        if !call.is_live() {
                            match call
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    return Ok((response, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => call = live,
                            }
                        }
                        let result = match decision.and_then(Result::err) {
                            Some(denial) => Err(denial),
                            None => loop {
                                let result = service
                                    .clear(
                                        limits.clone(),
                                        environment_id,
                                        request.container.clone(),
                                    )
                                    .await;
                                let result = require_known_blob_result(result)
                                    .map_err(|failure| call.trap(anyhow::Error::new(failure)))?;
                                match call
                                    .try_trigger_retry_or_loop_context(
                                        accessor,
                                        accessor.getter(),
                                        &result,
                                        classify_blob_store_error,
                                        RetryProperties::new(),
                                    )
                                    .await?
                                {
                                    InternalRetryResult::Persist => {
                                        if let Ok(mutation) = &result {
                                            record_storage_objects_deleted(
                                                STORAGE_TYPE_BLOB_STORE,
                                                mutation.objects_deleted,
                                            );
                                        }
                                        break result
                                            .map(|_| ())
                                            .map_err(|error| error.to_string());
                                    }
                                    InternalRetryResult::RetryInternally => continue,
                                }
                            },
                        };
                        call.complete_access_deferred(
                            accessor,
                            accessor.getter(),
                            HostResponseBlobStoreUnit { result },
                        )
                        .await
                        .map_err(anyhow::Error::from)
                    }
                    .await;
                    match send.send(result) {
                        Ok(()) | Err(Ok(_)) => Ok(()),
                        Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    }
                })
                .await
        })?;
        let (response, delivery) = receive.await.map_err(|_| {
            WorkerExecutorError::runtime("clear continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn get_data(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
        name: ObjectName,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Result<Resource<IncomingValue>, Error>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, container_name, service, targets) = accessor.with(|mut access| {
            let ctx = access.get();
            let container_name = ctx
                .as_wasi_view()
                .table()
                .get::<ContainerEntry>(&container)?
                .name
                .clone();
            let targets = object_target(ctx, BlobVerb::Read, &container_name, &name)
                .map(|target| vec![target]);
            Ok::<_, anyhow::Error>((
                ctx.state.owned_agent_id.environment_id(),
                container_name,
                ctx.state.blob_store_service.clone(),
                targets,
            ))
        })?;
        let (mut call, decision) =
            DurableCallSession::<BlobstoreContainerGetData, Cancellable>::start_authorized_access(
                accessor,
                accessor.getter(),
                DurableFunctionType::ReadRemote,
                AccessClaimOptions::default(),
                HostRequestBlobStoreGetData {
                    container: container_name.clone(),
                    object: name.clone(),
                    begin: start,
                    end,
                },
                targets,
            )
            .await?;
        let mut admission = None;
        let (response, delivery) = 'response: {
            if !call.is_live() {
                match call
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        break 'response (response, delivery);
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => call = live,
                }
            }
            let result = match decision {
                Some(Err(denial)) => Err(denial),
                allowed => {
                    admission = allowed.and_then(Result::ok);
                    loop {
                        let interrupt = with_import_access(accessor, |mut access| {
                            access.get().create_interrupt_signal()
                        });
                        let result = await_blob_provider(
                            interrupt,
                            service.get_data(
                                environment_id,
                                container_name.clone(),
                                name.clone(),
                                start,
                                end,
                            ),
                        )
                        .await
                        .map_err(|kind| call.trap(anyhow::Error::new(kind)))?;
                        match call
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                classify_blob_store_error,
                                RetryProperties::new(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => {
                                break result.map_err(|err| err.to_string());
                            }
                            InternalRetryResult::RetryInternally => continue,
                        }
                    }
                }
            };
            call.complete_access_deferred(
                accessor,
                accessor.getter(),
                HostResponseBlobStoreGetData { result },
            )
            .await?
        };
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match response.result {
                    Ok(data) => with_import_access(accessor, |mut access| {
                        Ok(Ok(access
                            .get()
                            .as_wasi_view()
                            .table()
                            .push_resource(IncomingValueEntry::new(data, admission))?))
                    }),
                    Err(err) => Ok(Err(err)),
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn has_object(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
        name: ObjectName,
    ) -> anyhow::Result<Result<bool, Error>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, container_name, service, targets) = accessor.with(|mut access| {
            let ctx = access.get();
            let container_name = ctx
                .as_wasi_view()
                .table()
                .get::<ContainerEntry>(&container)?
                .name
                .clone();
            let targets = object_target(ctx, BlobVerb::Read, &container_name, &name)
                .map(|target| vec![target]);
            Ok::<_, anyhow::Error>((
                ctx.state.owned_agent_id.environment_id(),
                container_name,
                ctx.state.blob_store_service.clone(),
                targets,
            ))
        })?;
        let (mut call, decision) = DurableCallSession::<
            BlobstoreContainerHasObject,
            Cancellable,
        >::start_authorized_access(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadRemote,
            AccessClaimOptions::default(),
            HostRequestBlobStoreContainerAndObject {
                container: container_name.clone(),
                object: name.clone(),
            },
            targets,
        )
        .await?;
        let (response, delivery) = 'response: {
            if !call.is_live() {
                match call
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        break 'response (response, delivery);
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => call = live,
                }
            }
            let result = match decision.and_then(Result::err) {
                Some(denial) => Err(denial),
                None => loop {
                    let interrupt = with_import_access(accessor, |mut access| {
                        access.get().create_interrupt_signal()
                    });
                    let result = await_blob_provider(
                        interrupt,
                        service.has_object(environment_id, container_name.clone(), name.clone()),
                    )
                    .await
                    .map_err(|kind| call.trap(anyhow::Error::new(kind)))?;
                    match call
                        .try_trigger_retry_or_loop_context(
                            accessor,
                            accessor.getter(),
                            &result,
                            classify_blob_store_error,
                            RetryProperties::new(),
                        )
                        .await?
                    {
                        InternalRetryResult::Persist => {
                            break result.map_err(|error| error.to_string());
                        }
                        InternalRetryResult::RetryInternally => continue,
                    }
                },
            };
            call.complete_access_deferred(
                accessor,
                accessor.getter(),
                HostResponseBlobStoreContains { result },
            )
            .await?
        };
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn object_info(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
        name: ObjectName,
    ) -> anyhow::Result<Result<ObjectMetadata, Error>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, container_name, service, targets) = accessor.with(|mut access| {
            let ctx = access.get();
            let container_name = ctx
                .as_wasi_view()
                .table()
                .get::<ContainerEntry>(&container)?
                .name
                .clone();
            let targets = object_target(ctx, BlobVerb::Read, &container_name, &name)
                .map(|target| vec![target]);
            Ok::<_, anyhow::Error>((
                ctx.state.owned_agent_id.environment_id(),
                container_name,
                ctx.state.blob_store_service.clone(),
                targets,
            ))
        })?;
        let (mut call, decision) = DurableCallSession::<
            BlobstoreContainerObjectInfo,
            Cancellable,
        >::start_authorized_access(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadRemote,
            AccessClaimOptions::default(),
            HostRequestBlobStoreContainerAndObject {
                container: container_name.clone(),
                object: name.clone(),
            },
            targets,
        )
        .await?;
        let (response, delivery) = 'response: {
            if !call.is_live() {
                match call
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        break 'response (response, delivery);
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => call = live,
                }
            }
            let result = match decision.and_then(Result::err) {
                Some(denial) => Err(denial),
                None => loop {
                    let interrupt = with_import_access(accessor, |mut access| {
                        access.get().create_interrupt_signal()
                    });
                    let result = await_blob_provider(
                        interrupt,
                        service.object_info(environment_id, container_name.clone(), name.clone()),
                    )
                    .await
                    .map_err(|kind| call.trap(anyhow::Error::new(kind)))?;
                    match call
                        .try_trigger_retry_or_loop_context(
                            accessor,
                            accessor.getter(),
                            &result,
                            classify_blob_store_error,
                            RetryProperties::new(),
                        )
                        .await?
                    {
                        InternalRetryResult::Persist => {
                            break result.map_err(|error| error.to_string());
                        }
                        InternalRetryResult::RetryInternally => continue,
                    }
                },
            };
            call.complete_access_deferred(
                accessor,
                accessor.getter(),
                HostResponseBlobStoreObjectMetadata { result },
            )
            .await?
        };
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result.map(|metadata| ObjectMetadata {
            name: metadata.name,
            container: metadata.container,
            created_at: metadata.created_at,
            size: metadata.size,
        }))
    }

    async fn list_objects(
        accessor: &Accessor<U, Self>,
        container: Resource<Container>,
    ) -> anyhow::Result<Result<StreamReader<ObjectName>, Error>> {
        list_objects_durable_access(accessor, container).await
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}
