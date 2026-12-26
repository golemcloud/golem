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

pub mod container;
pub(crate) mod recipe;
pub mod types;

use golem_common::model::oplog::{
    DurableFunctionType, HostRequestBlobStoreContainer, HostRequestBlobStoreCopyOrMove,
    HostResponseBlobStoreContains, HostResponseBlobStoreOptionalTimestamp,
    HostResponseBlobStoreTimestamp, HostResponseBlobStoreUnit,
};
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::IoView;

use crate::durable_host::DurabilityHost;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::{blob_container_target, blob_target};
use crate::durable_host::blobstore::types::ContainerEntry;
use crate::durable_host::concurrent::{
    AccessClaimOptions, Cancellable, DeferredCallReplayOutcome, DurableCallSession, NotCancellable,
    access_invocation_id, reserve_invocation_id_before_await,
};
use crate::durable_host::durability::HostFailureKind;
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::{DurableWorkerCtx, InternalRetryResult};
use crate::metrics::storage::{STORAGE_TYPE_BLOB_STORE, record_storage_objects_deleted};
use crate::preview2::wasi::blobstore::blobstore::{
    Container, ContainerName, Error, Host, HostWithStore, ObjectId,
};
use crate::services::blob_store::{BlobStoreError, require_known_blob_result};
use crate::workerctx::WorkerCtx;
use golem_common::model::RetryProperties;
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{BlobVerb, PermissionTarget};
use golem_common::model::oplog::host_functions;
use golem_service_base::error::worker_executor::WorkerExecutorError;

pub(crate) fn environment_owner<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
) -> EnvironmentOwnerPattern {
    let component = ctx.owner_environment_identity();
    EnvironmentOwnerPattern::Environment {
        account: component.account_email.clone(),
        application: component.application_name.clone(),
        environment: component.environment_name.clone(),
    }
}

pub(crate) fn object_target<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    verb: BlobVerb,
    container: &str,
    object: &str,
) -> Result<PermissionTarget, String> {
    blob_target(environment_owner(ctx), verb, container, object).map_err(|err| err.to_string())
}

pub(crate) fn container_target<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    verb: BlobVerb,
    container: &str,
) -> Result<PermissionTarget, String> {
    blob_container_target(environment_owner(ctx), verb, container).map_err(|err| err.to_string())
}

pub(crate) fn classify_blob_store_error(err: &BlobStoreError) -> HostFailureKind {
    match err {
        BlobStoreError::NotFound(_)
        | BlobStoreError::AlreadyExists(_)
        | BlobStoreError::PermissionDenied(_)
        | BlobStoreError::InvalidInput(_)
        | BlobStoreError::LimitExceeded(_)
        | BlobStoreError::Unavailable(_) => HostFailureKind::Permanent,
        BlobStoreError::TransientBackend(_) | BlobStoreError::Other(_) => {
            HostFailureKind::Transient
        }
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn copy_object(
        accessor: &Accessor<U, Self>,
        src: ObjectId,
        dest: ObjectId,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let input = HostRequestBlobStoreCopyOrMove {
            source_container: src.container,
            source_object: src.object,
            target_container: dest.container,
            target_object: dest.object,
        };
        let (environment_id, service, limits, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    [
                        object_target(
                            ctx,
                            BlobVerb::Read,
                            &input.source_container,
                            &input.source_object,
                        ),
                        object_target(
                            ctx,
                            BlobVerb::Write,
                            &input.target_container,
                            &input.target_object,
                        ),
                    ]
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>(),
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            host_functions::BlobstoreBlobstoreCopyObject,
                            NotCancellable,
                        >::start_authorized_access(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            input.clone(),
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
                                    .copy_object(
                                        limits.clone(),
                                        environment_id,
                                        input.source_container.clone(),
                                        input.source_object.clone(),
                                        input.target_container.clone(),
                                        input.target_object.clone(),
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
            WorkerExecutorError::runtime("copy-object continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn move_object(
        accessor: &Accessor<U, Self>,
        src: ObjectId,
        dest: ObjectId,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let input = HostRequestBlobStoreCopyOrMove {
            source_container: src.container,
            source_object: src.object,
            target_container: dest.container,
            target_object: dest.object,
        };
        let (environment_id, service, limits, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    [
                        object_target(
                            ctx,
                            BlobVerb::Read,
                            &input.source_container,
                            &input.source_object,
                        ),
                        object_target(
                            ctx,
                            BlobVerb::Delete,
                            &input.source_container,
                            &input.source_object,
                        ),
                        object_target(
                            ctx,
                            BlobVerb::Write,
                            &input.target_container,
                            &input.target_object,
                        ),
                    ]
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>(),
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            host_functions::BlobstoreBlobstoreMoveObject,
                            NotCancellable,
                        >::start_authorized_access(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            input.clone(),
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
                                    .move_object(
                                        limits.clone(),
                                        environment_id,
                                        input.source_container.clone(),
                                        input.source_object.clone(),
                                        input.target_container.clone(),
                                        input.target_object.clone(),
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
            WorkerExecutorError::runtime("move-object continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn delete_container(
        accessor: &Accessor<U, Self>,
        name: ContainerName,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, limits, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    ctx.account_resource_limits(),
                    container_target(ctx, BlobVerb::Delete, &name).map(|target| vec![target]),
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let request = HostRequestBlobStoreContainer { container: name };
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            host_functions::BlobstoreBlobstoreDeleteContainer,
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
                                    .delete_container(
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
            WorkerExecutorError::runtime("delete-container continuation ended without a result")
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(response.result)
    }

    async fn create_container(
        accessor: &Accessor<U, Self>,
        name: ContainerName,
    ) -> anyhow::Result<Result<Resource<Container>, Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                (
                    ctx.state.owned_agent_id.environment_id(),
                    ctx.state.blob_store_service.clone(),
                    container_target(ctx, BlobVerb::Write, &name).map(|target| vec![target]),
                    ctx.attribution.capture(),
                    ctx.tail_work_tracker().activity(),
                )
            });
        let request = HostRequestBlobStoreContainer {
            container: name.clone(),
        };
        let (send, receive) = tokio::sync::oneshot::channel();
        // Ownership starts before authorization and Start admission: dropping the guest waiter
        // must not strand an accepted non-cancellable call, even before provider entry.
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let (mut call, decision) = DurableCallSession::<
                            host_functions::BlobstoreBlobstoreCreateContainer,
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
                                    .create_container(environment_id, request.container.clone())
                                    .await;
                                let result = require_known_blob_result(result)
                                    .map_err(|failure| call.trap(anyhow::Error::new(failure)))?;
                                // Readback belongs to the retained mutation too: the guest
                                // receives this timestamp, not merely an acknowledgement.
                                let result = match result {
                                    Ok(_) => service
                                        .get_container(environment_id, request.container.clone())
                                        .await
                                        .and_then(|created_at| {
                                            created_at.ok_or_else(|| {
                                                BlobStoreError::NotFound(format!(
                                                    "the container {:?} was created, and the storage holds no container at that name",
                                                    request.container
                                                ))
                                            })
                                        }),
                                    Err(err) => Err(err),
                                };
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
                            HostResponseBlobStoreTimestamp { result },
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
            WorkerExecutorError::runtime("create-container continuation ended without a result")
        })??;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match response.result {
                    Ok(created_at) => with_import_access(accessor, |mut access| {
                        let container = access
                            .get()
                            .as_wasi_view()
                            .table()
                            .push_resource(ContainerEntry::new(name, created_at))?;
                        Ok(Ok(container))
                    }),
                    Err(error) => Ok(Err(error)),
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn get_container(
        accessor: &Accessor<U, Self>,
        name: ContainerName,
    ) -> anyhow::Result<Result<Resource<Container>, Error>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, service, targets) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.state.owned_agent_id.environment_id(),
                ctx.state.blob_store_service.clone(),
                container_target(ctx, BlobVerb::Read, &name).map(|target| vec![target]),
            )
        });
        let (mut call, decision) = DurableCallSession::<
            host_functions::BlobstoreBlobstoreGetContainer,
            Cancellable,
        >::start_authorized_access(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadRemote,
            AccessClaimOptions::default(),
            HostRequestBlobStoreContainer {
                container: name.clone(),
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
                        service.get_container(environment_id, name.clone()),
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
                HostResponseBlobStoreOptionalTimestamp { result },
            )
            .await?
        };
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match response.result {
                    Ok(Some(created_at)) => with_import_access(accessor, |mut access| {
                        let container = access
                            .get()
                            .as_wasi_view()
                            .table()
                            .push_resource(ContainerEntry::new(name, created_at))?;
                        Ok(Ok(container))
                    }),
                    Ok(None) => Ok(Err("Container not found".to_string())),
                    Err(error) => Ok(Err(error)),
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn container_exists(
        accessor: &Accessor<U, Self>,
        name: ContainerName,
    ) -> anyhow::Result<Result<bool, Error>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, service, targets) = accessor.with(|mut access| {
            let ctx = access.get();
            (
                ctx.state.owned_agent_id.environment_id(),
                ctx.state.blob_store_service.clone(),
                container_target(ctx, BlobVerb::Read, &name).map(|target| vec![target]),
            )
        });
        let (mut call, decision) = DurableCallSession::<
            host_functions::BlobstoreBlobstoreContainerExists,
            Cancellable,
        >::start_authorized_access(
            accessor,
            accessor.getter(),
            DurableFunctionType::ReadRemote,
            AccessClaimOptions::default(),
            HostRequestBlobStoreContainer {
                container: name.clone(),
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
                        service.container_exists(environment_id, name.clone()),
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
}

pub(crate) async fn await_blob_provider<T>(
    interrupt: impl std::future::Future<Output = golem_common::model::InterruptKind>,
    provider: impl std::future::Future<Output = T>,
) -> Result<T, golem_common::model::InterruptKind> {
    tokio::select! { biased; result = provider => Ok(result), kind = interrupt => Err(kind) }
}

#[cfg(test)]
mod tests {
    use super::{BlobStoreError, HostFailureKind, await_blob_provider, classify_blob_store_error};
    use golem_common::model::InterruptKind;
    use test_r::test;

    #[test]
    async fn provider_completion_wins_before_stop() {
        let kind = InterruptKind::Interrupt(golem_common::model::Timestamp::now_utc());
        assert_eq!(
            await_blob_provider(std::future::ready(kind), std::future::ready(17)).await,
            Ok(17)
        );
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn pending_provider_preserves_typed_stop() {
        let kind = InterruptKind::Suspend(golem_common::model::Timestamp::now_utc());
        assert_eq!(
            await_blob_provider(std::future::ready(kind), std::future::pending::<()>()).await,
            Err(kind)
        );
    }

    #[test]
    fn quota_rejections_are_guest_visible_without_internal_retry() {
        assert_eq!(
            classify_blob_store_error(&BlobStoreError::LimitExceeded("quota".to_string())),
            HostFailureKind::Permanent
        );
    }
}
