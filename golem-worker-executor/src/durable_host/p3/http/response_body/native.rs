// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use crate::native_tool::NativeToolContext;
use bytes::BytesMut;

pub async fn consume_native<Ctx: WorkerCtx>(
    context: &NativeToolContext<Ctx>,
    body: UnsyncBoxBody<Bytes, ErrorCode>,
    state: Option<OpenP3HttpResponseState>,
    max_body_bytes: usize,
) -> anyhow::Result<Result<(Bytes, Option<HeaderMap>), ErrorCode>> {
    let invocation_id = context.shared.with_ctx(|ctx| {
        if context.shared.current_custom_scope().is_some() {
            Ok(InvocationIdSource::Reserved(None))
        } else {
            import_invocation_id(
                ctx,
                state.as_ref().and_then(|state| state.observational_owner),
            )
        }
    })?;
    let (demand_tx, demand_rx) = demand_channel();
    let signal = Arc::new(HttpBodyDemandSignal::default());
    let (trailers_tx, trailers_rx) = oneshot::channel();
    let delivery = HttpFutureDelivery::new();
    let delivery_guard = HttpFutureDeliveryGuard::new(delivery.clone());
    let open_body = OpenBody::new(None, None);
    let mut producer =
        DurableHttpBodyProducer::new(demand_tx, signal.clone(), None, open_body.clone());
    let (activity, captured) = context.shared.with_ctx(|ctx| {
        (
            ctx.tail_work_tracker().activity(),
            ctx.attribution.capture(),
        )
    });
    let task = HttpConsumeBodyTask::<Ctx>::new(
        body,
        demand_rx,
        signal,
        trailers_tx,
        delivery,
        state,
        invocation_id,
        activity,
        open_body,
    );
    context.spawn_owned(|task_context| async move {
        captured
            .run(task.run(&task_context))
            .await
            .map_err(|error| WorkerExecutorError::from(anyhow::Error::from(error)))
    })?;

    let mut body = BytesMut::new();
    let mut oversized = false;
    while let Some(bytes) = producer.read_native().await? {
        if body.len() + bytes.len() > max_body_bytes {
            // The limit is the handler's argument, so replay stops at the same recorded chunk.
            producer.cancel_native().await?;
            oversized = true;
            break;
        }
        body.extend_from_slice(&bytes);
    }
    let resolution = trailers_rx.await?;
    match resolution {
        HttpTrailersResolution::Outcome(_) if oversized => {
            delivery_guard.observe(TerminalConsumption::Delivered);
            Ok(Err(ErrorCode::HttpResponseBodySize(Some(
                u64::try_from(max_body_bytes).unwrap_or(u64::MAX),
            ))))
        }
        HttpTrailersResolution::Outcome(outcome) => {
            delivery_guard.observe(TerminalConsumption::Delivered);
            Ok(outcome.map(|trailers| {
                let trailers = trailers.map(|trailers| {
                    context.shared.with_ctx(|ctx| {
                        wasmtime_wasi_http::FieldMap::new_immutable(&mut ctx.http_hooks, trailers)
                            .into()
                    })
                });
                (body.freeze(), trailers)
            }))
        }
        HttpTrailersResolution::Trap {
            message,
            trap_context,
        } => Err(mark_durable_call_trap_context(
            anyhow::anyhow!(message),
            trap_context,
        )),
    }
}
