// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use crate::durable_host::durable_session::durable_stream_mapping_to_proto;
use crate::durable_host::stream_transport::accounted_relay_stream_pair;
use crate::services::HasOplog;
use golem_api_grpc::proto::golem::worker::{DurableStreamMapping, StreamInvocationIdentity};
use golem_common::model::IdempotencyKey;
use golem_common::model::durable_stream::StreamRegistrationInvocation;

/// Rebuilds the caller-owned source even when acceptance has already completed. The target
/// receives only committed mappings; guest replay recreates the disposable byte producer.
pub(super) async fn materialize<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    stdin: Resource<ToolStdinEntry>,
    input: &ModelTypedSchemaValue,
    key: &IdempotencyKey,
) -> anyhow::Result<(StreamInvocationIdentity, Vec<DurableStreamMapping>)> {
    let (worker, parent, revision, endpoint, relay, captured, recording) =
        accessor.with(|mut access| {
            let ctx = access.get();
            let stdin = ctx.table().delete(stdin)?;
            stdin.controller().configure_live();
            let runtime_source = ctx
                .runtime_suspension
                .as_ref()
                .map(|runtime| runtime.source());
            let (publisher, endpoint) = accounted_relay_stream_pair(
                ctx.live_stream_event_capacity(),
                runtime_source.clone(),
            )
            .map_err(anyhow::Error::msg)?;
            let relay = super::streams::AttachmentStreamRelay {
                source: stdin.into_stream_producer(),
                publisher,
                lifecycle: endpoint.lifecycle(),
                runtime_source,
                runtime_teardown: ctx.stream_runtime_teardown_probe(),
                interrupt: ctx.create_interrupt_signal(),
                finished: false,
            };
            Ok::<_, anyhow::Error>((
                ctx.public_state.worker(),
                ctx.entity_parent_start_index(),
                ctx.owner_component_metadata().revision,
                endpoint,
                relay,
                ctx.attribution.capture(),
                ctx.tool_frontends.as_ref().map(|scope| scope.recording()),
            ))
        })?;
    let producer = worker.durable_stream_producer().await?;
    // A Local source must not wait for a remote attachment. In particular, the target can
    // be this same serial owner, which cannot execute until the caller has settled.
    let streams = StreamSession::new(
        producer.clone(),
        worker.oplog(),
        StreamRegistrationInvocation::Local(key.to_uuid().into()),
        [],
    )
    .with_entity_parent_start_index(parent)
    .with_consumer_journal(worker.durable_stream_consumer_journal());
    let origin = streams.session_key().clone();
    let envelope = ToolInvocationInput {
        arguments: input.clone(),
        stdin: Some(SchemaValueStream::from_host_endpoint(endpoint)),
    }
    .into_typed_schema_value()
    .map_err(|error| anyhow!(error.to_string()))?;
    let materialized = streams
        .materialize_agent_input(
            envelope.value(),
            envelope.graph(),
            envelope.root_type(),
            revision,
        )
        .await
        .map_err(SessionError::into_trap)?;
    let handle = materialized
        .mappings
        .first()
        .ok_or_else(|| anyhow!("trigger stdin materialized no durable stream"))?
        .handle
        .clone();
    let lifecycle = relay.lifecycle.clone();
    let detached_recording = recording.is_some();
    let run = async move {
        captured.run(async move {
            let _recording = recording;
            let committed = async {
                let mut reader = producer.catch_up(handle, None).await?;
                while let Some(event) = reader.next().await? {
                    if event.is_terminal() {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                biased;
                _ = lifecycle.cancelled() => Ok(()),
                result = async { tokio::try_join!(relay.run(), committed).map(|_| ()) } => result,
            }
        }).await
    };
    if detached_recording {
        // Tool return drains host-owned recordings without driving its guest Store. Keep the
        // relay with the same ownership as the tool stdin pump, not in that Store's event loop.
        let (send, received) = oneshot::channel();
        worker.tasks.spawn(async move {
            let _ = send.send(run.await);
        });
        accessor.spawn(async move |_| {
            received
                .await
                .map_err(|_| wasmtime::Error::msg("trigger input relay stopped"))?
                .map_err(wasmtime::Error::from_anyhow)
        })?;
    } else {
        accessor.spawn(async move |_| run.await.map_err(wasmtime::Error::from_anyhow))?;
    }
    Ok((
        StreamInvocationIdentity {
            callee_environment_id: Some(origin.callee_environment_id.into()),
            callee: Some(origin.callee.into()),
            callee_fingerprint: Some(origin.callee_fingerprint.0.into()),
            idempotency_key: Some(origin.idempotency_key.into()),
        },
        materialized
            .mappings
            .iter()
            .map(|mapping| {
                let mut mapping = mapping.clone();
                mapping.role = SessionStreamRole::ToolStdin;
                durable_stream_mapping_to_proto(&mapping, None)
            })
            .collect(),
    ))
}
