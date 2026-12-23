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

use golem_common::model::RetryProperties;
use golem_common::model::card::KvVerb;
use golem_common::model::oplog::host_functions::{
    KeyvalueEventualDelete, KeyvalueEventualExists, KeyvalueEventualGet, KeyvalueEventualSet,
};
use golem_common::model::oplog::payload::denied;
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestKVBucketAndKey, HostRequestKVBucketKeyAndSize,
    HostResponseKVDelete, HostResponseKVGet, HostResponseKVUnit,
};
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::IoView;

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::kv_target;
use crate::durable_host::concurrent::{
    AccessClaimOptions, Cancellable, DeferredCallReplayOutcome, DurableCallSession, NotCancellable,
    access_invocation_id, reserve_invocation_id_before_await,
};
use crate::durable_host::keyvalue::environment_owner;
use crate::durable_host::keyvalue::error::ErrorEntry;
use crate::durable_host::keyvalue::types::{BucketEntry, IncomingValueEntry, OutgoingValueEntry};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::{DurabilityHost, DurableWorkerCtx, HostFailureKind, InternalRetryResult};
use crate::metrics::storage::{
    STORAGE_TYPE_KV, record_storage_bytes_written, record_storage_objects_deleted,
    record_storage_objects_written,
};
use crate::preview2::wasi::keyvalue::eventual::{
    Bucket, Error, Host, HostWithStore, IncomingValue, Key, OutgoingValue,
};
use crate::workerctx::WorkerCtx;
use golem_service_base::error::worker_executor::WorkerExecutorError;

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn delete(
        accessor: &Accessor<U, Self>,
        bucket: Resource<Bucket>,
        key: Key,
    ) -> anyhow::Result<Result<(), Resource<Error>>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, request, targets, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let bucket = ctx
                    .as_wasi_view()
                    .table()
                    .get::<BucketEntry>(&bucket)?
                    .name
                    .clone();
                let targets = kv_target(environment_owner(ctx), KvVerb::Delete, &bucket, &key)
                    .map(|target| vec![target])
                    .map_err(|error| error.to_string());
                Ok::<_, anyhow::Error>((
                    ctx.owned_agent_id.environment_id(),
                    ctx.state.key_value_service.clone(),
                    HostRequestKVBucketAndKey { bucket, key },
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
                            KeyvalueEventualDelete,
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
                        let response = match decision.and_then(Result::err) {
                            Some(message) => denied::keyvalue::eventual_delete(&request, &message),
                            None => {
                                let result = loop {
                                    let result = service
                                        .delete(
                                            environment_id,
                                            request.bucket.clone(),
                                            request.key.clone(),
                                        )
                                        .await
                                        .map_err(|error| error.to_string());
                                    match call
                                        .try_trigger_retry_or_loop_context(
                                            accessor,
                                            accessor.getter(),
                                            &result,
                                            |_| HostFailureKind::Transient,
                                            RetryProperties::new(),
                                        )
                                        .await?
                                    {
                                        InternalRetryResult::Persist => break result,
                                        InternalRetryResult::RetryInternally => continue,
                                    }
                                };
                                if result.is_ok() {
                                    record_storage_objects_deleted(STORAGE_TYPE_KV, 1);
                                }
                                HostResponseKVUnit { result }
                            }
                        };
                        call.complete_access_deferred(accessor, accessor.getter(), response)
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
            WorkerExecutorError::runtime("keyvalue delete continuation ended without a result")
        })??;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match response.result {
                    Ok(()) => Ok(Ok(())),
                    Err(error) => with_import_access(accessor, |mut access| {
                        Ok(Err(access
                            .get()
                            .as_wasi_view()
                            .table()
                            .push_resource(ErrorEntry::new(error))?))
                    }),
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn set(
        accessor: &Accessor<U, Self>,
        bucket: Resource<Bucket>,
        key: Key,
        outgoing_value: Resource<OutgoingValue>,
    ) -> anyhow::Result<Result<(), Resource<Error>>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (environment_id, service, request, targets, bytes, captured, activity) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let bucket = ctx
                    .as_wasi_view()
                    .table()
                    .get::<BucketEntry>(&bucket)?
                    .name
                    .clone();
                let bytes = ctx
                    .as_wasi_view()
                    .table()
                    .get::<OutgoingValueEntry>(&outgoing_value)?
                    .body
                    .read()
                    .unwrap()
                    .clone();
                let targets = kv_target(environment_owner(ctx), KvVerb::Write, &bucket, &key)
                    .map(|target| vec![target])
                    .map_err(|error| error.to_string());
                Ok::<_, anyhow::Error>((
                    ctx.owned_agent_id.environment_id(),
                    ctx.state.key_value_service.clone(),
                    HostRequestKVBucketKeyAndSize {
                        bucket,
                        key,
                        length: bytes.len(),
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
                            KeyvalueEventualSet,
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
                        let response = match decision.and_then(Result::err) {
                            Some(message) => denied::keyvalue::eventual_set(&request, &message),
                            None => {
                                let result = loop {
                                    let result = service
                                        .set(
                                            environment_id,
                                            request.bucket.clone(),
                                            request.key.clone(),
                                            bytes.clone(),
                                        )
                                        .await
                                        .map_err(|error| error.to_string());
                                    match call
                                        .try_trigger_retry_or_loop_context(
                                            accessor,
                                            accessor.getter(),
                                            &result,
                                            |_| HostFailureKind::Transient,
                                            RetryProperties::new(),
                                        )
                                        .await?
                                    {
                                        InternalRetryResult::Persist => break result,
                                        InternalRetryResult::RetryInternally => continue,
                                    }
                                };
                                if result.is_ok() {
                                    record_storage_bytes_written(
                                        STORAGE_TYPE_KV,
                                        request.length as u64,
                                    );
                                    record_storage_objects_written(STORAGE_TYPE_KV, 1);
                                }
                                HostResponseKVUnit { result }
                            }
                        };
                        call.complete_access_deferred(accessor, accessor.getter(), response)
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
            WorkerExecutorError::runtime("keyvalue set continuation ended without a result")
        })??;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match response.result {
                    Ok(()) => Ok(Ok(())),
                    Err(error) => with_import_access(accessor, |mut access| {
                        Ok(Err(access
                            .get()
                            .as_wasi_view()
                            .table()
                            .push_resource(ErrorEntry::new(error))?))
                    }),
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn get(
        accessor: &Accessor<U, Self>,
        bucket: Resource<Bucket>,
        key: Key,
    ) -> anyhow::Result<Result<Option<Resource<IncomingValue>>, Resource<Error>>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, bucket_name, service, targets) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let name = ctx
                    .as_wasi_view()
                    .table()
                    .get::<BucketEntry>(&bucket)?
                    .name
                    .clone();
                let targets = kv_target(environment_owner(ctx), KvVerb::Read, &name, &key)
                    .map(|target| vec![target])
                    .map_err(|error| error.to_string());
                Ok::<_, anyhow::Error>((
                    ctx.owned_agent_id.environment_id(),
                    name,
                    ctx.state.key_value_service.clone(),
                    targets,
                ))
            })?;
        let request = HostRequestKVBucketAndKey {
            bucket: bucket_name.clone(),
            key: key.clone(),
        };
        let (mut call, decision) =
            DurableCallSession::<KeyvalueEventualGet, Cancellable>::start_authorized_access(
                accessor,
                accessor.getter(),
                DurableFunctionType::ReadRemote,
                AccessClaimOptions::default(),
                request.clone(),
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
            let response = match decision.and_then(Result::err) {
                Some(message) => denied::keyvalue::eventual_get(&request, &message),
                None => {
                    let result = loop {
                        let interrupt = with_import_access(accessor, |mut access| {
                            access.get().create_interrupt_signal()
                        });
                        let result = tokio::select! {
                            biased;
                            result = service.get(environment_id, bucket_name.clone(), key.clone()) => result.map_err(|error| error.to_string()),
                            kind = interrupt => return Err(call.trap(anyhow::Error::new(kind))),
                        };
                        match call
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                |_| HostFailureKind::Transient,
                                RetryProperties::new(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    };
                    HostResponseKVGet { result }
                }
            };
            call.complete_access_deferred(accessor, accessor.getter(), response)
                .await?
        };
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || {
                    with_import_access(accessor, |mut access| {
                        let ctx = access.get();
                        match response.result {
                            Ok(Some(bytes)) => Ok(Ok(Some(
                                ctx.as_wasi_view()
                                    .table()
                                    .push_resource(IncomingValueEntry::new(bytes))?,
                            ))),
                            Ok(None) => Ok(Ok(None)),
                            Err(error) => Ok(Err(ctx
                                .as_wasi_view()
                                .table()
                                .push_resource(ErrorEntry::new(error))?)),
                        }
                    })
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn exists(
        accessor: &Accessor<U, Self>,
        bucket: Resource<Bucket>,
        key: Key,
    ) -> anyhow::Result<Result<bool, Resource<Error>>> {
        reserve_invocation_id_before_await(accessor, accessor.getter())?;
        let (environment_id, bucket_name, service, targets) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                let name = ctx
                    .as_wasi_view()
                    .table()
                    .get::<BucketEntry>(&bucket)?
                    .name
                    .clone();
                let targets = kv_target(environment_owner(ctx), KvVerb::Read, &name, &key)
                    .map(|target| vec![target])
                    .map_err(|error| error.to_string());
                Ok::<_, anyhow::Error>((
                    ctx.owned_agent_id.environment_id(),
                    name,
                    ctx.state.key_value_service.clone(),
                    targets,
                ))
            })?;
        let request = HostRequestKVBucketAndKey {
            bucket: bucket_name.clone(),
            key: key.clone(),
        };
        let (mut call, decision) =
            DurableCallSession::<KeyvalueEventualExists, Cancellable>::start_authorized_access(
                accessor,
                accessor.getter(),
                DurableFunctionType::ReadRemote,
                AccessClaimOptions::default(),
                request.clone(),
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
            let response = match decision.and_then(Result::err) {
                Some(message) => denied::keyvalue::eventual_exists(&request, &message),
                None => {
                    let result = loop {
                        let interrupt = with_import_access(accessor, |mut access| {
                            access.get().create_interrupt_signal()
                        });
                        let result = tokio::select! {
                            biased;
                            result = service.exists(environment_id, bucket_name.clone(), key.clone()) => result.map_err(|error| error.to_string()),
                            kind = interrupt => return Err(call.trap(anyhow::Error::new(kind))),
                        };
                        match call
                            .try_trigger_retry_or_loop_context(
                                accessor,
                                accessor.getter(),
                                &result,
                                |_| HostFailureKind::Transient,
                                RetryProperties::new(),
                            )
                            .await?
                        {
                            InternalRetryResult::Persist => break result,
                            InternalRetryResult::RetryInternally => continue,
                        }
                    };
                    HostResponseKVDelete { result }
                }
            };
            call.complete_access_deferred(accessor, accessor.getter(), response)
                .await?
        };
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match response.result {
                    Ok(exists) => Ok(Ok(exists)),
                    Err(error) => with_import_access(accessor, |mut access| {
                        let error = access
                            .get()
                            .as_wasi_view()
                            .table()
                            .push_resource(ErrorEntry::new(format!("{error:?}")))?;
                        Ok(Err(error))
                    }),
                },
                Box::new(|_| {}),
            )
            .await
    }
}
