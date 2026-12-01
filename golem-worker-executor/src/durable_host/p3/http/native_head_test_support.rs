// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (the "License").
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::request_body::{
    RecordedRequestBodyTerminal, record_frame_entry, scan_recorded_request_body_frames,
};
use crate::durable_host::concurrent::{
    CallReplayOutcome, DurableCallSession, LeaveIncompleteOnDrop, SharedDurableContext,
};
use crate::services::HasWorker;
use crate::services::oplog::CommitLevel;
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use golem_common::model::oplog::host_functions::P3HttpClientSend;
use golem_common::model::oplog::payload::types::{
    SerializableHttpMethod, SerializableP3HttpClientSend, SerializableP3HttpClientSendResult,
    SerializableP3HttpRequestBodyFrame, SerializableP3HttpScheme, SerializableResponseHeaders,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestP3HttpClientSend, HostResponseP3HttpClientSendResult,
};
use golem_mcp_import::transport::HttpSend;
use golem_mcp_import::transport::sender::HttpSender;
use http::{Method, Request, Uri};
use std::collections::HashMap;

/// A bodyless, direct native HTTP return for runtime acceptance tests. This does not model
/// guest resource delivery or expose a response body.
pub(crate) async fn head<Ctx: WorkerCtx>(
    ctx: &mut SharedDurableContext<Ctx>,
    uri: Uri,
) -> anyhow::Result<u16> {
    let scheme = match uri.scheme_str() {
        Some("http") => SerializableP3HttpScheme::Http,
        Some("https") => SerializableP3HttpScheme::Https,
        _ => anyhow::bail!("native HEAD fixture requires an HTTP(S) URI"),
    };
    let authority = uri
        .authority()
        .ok_or_else(|| anyhow::anyhow!("HEAD URI has no authority"))?
        .as_str()
        .to_owned();
    let mut call =
        DurableCallSession::<P3HttpClientSend, LeaveIncompleteOnDrop>::start_context_with_agent_authority(
            ctx,
            |ctx| ctx.durable_ctx_mut(),
            HostRequestP3HttpClientSend {
                request: SerializableP3HttpClientSend {
                    method: SerializableHttpMethod::Head,
                    scheme: Some(scheme),
                    authority: Some(authority),
                    path_with_query: Some(uri.path_and_query().map_or("/", |path| path.as_str()).to_owned()),
                    headers: HashMap::new(),
                    options: None,
                },
            },
            DurableFunctionType::WriteRemote,
        )
        .await?;
    let key = ctx.with_ctx(|ctx| ctx.derive_idempotency_key(call.start_index()).to_string());
    if !call.is_live() {
        match call.replay_context(ctx).await? {
            CallReplayOutcome::Replayed(response) => return recorded_status(response),
            CallReplayOutcome::Incomplete(live) => call = live,
        }
    }
    let start = call.start_index();
    let live: anyhow::Result<HostResponseP3HttpClientSendResult> = async {
        let oplog = ctx.with_ctx(|ctx| ctx.state.oplog.clone());
        let recorded = scan_recorded_request_body_frames(oplog.clone(), start)
            .await
            .map_err(|error| match error.recovery_error() {
                Some(recovery) => anyhow::Error::from(recovery),
                None => anyhow::anyhow!(error.to_string()),
            })?;
        anyhow::ensure!(
            recorded.data_frames.is_empty() && recorded.trailers_index.is_none(),
            "bodyless HEAD has a nonempty request-body recording"
        );
        match recorded.terminal {
            None => {
                record_frame_entry(oplog, start, SerializableP3HttpRequestBodyFrame::End).await?;
            }
            Some(RecordedRequestBodyTerminal::End) => {}
            Some(RecordedRequestBodyTerminal::Error(error)) => {
                anyhow::bail!("HEAD request body previously failed: {error:?}");
            }
        }
        ctx.with_ctx(|ctx| ctx.public_state.worker())
            .commit_oplog_and_update_state(CommitLevel::DurableOnly)
            .await?;
        let request = Request::builder()
            .method(Method::HEAD)
            .uri(uri)
            .header("idempotency-key", key)
            .body(Bytes::new())?;
        let mut sender = HttpSender::new(ctx.clone())?;
        let response = sender.send(request).await?;
        let mut headers: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
        for (name, value) in response.headers() {
            headers
                .entry(name.as_str().to_owned())
                .or_default()
                .push(value.as_bytes().to_vec());
        }
        let status = response.status().as_u16();
        Ok(HostResponseP3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers: SerializableResponseHeaders { status, headers },
                recording_complete_at_end: true,
            },
        })
    }
    .await;
    let response = match live {
        Ok(response) => response,
        Err(error) => return Err(call.trap(error)),
    };
    let response = call.complete(ctx, response).await?;
    ctx.with_ctx(|ctx| ctx.public_state.worker())
        .commit_oplog_and_update_state(CommitLevel::DurableOnly)
        .await?;
    recorded_status(response)
}

fn recorded_status(response: HostResponseP3HttpClientSendResult) -> anyhow::Result<u16> {
    match response.result {
        SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
            headers,
            recording_complete_at_end: true,
        } => Ok(headers.status),
        other => anyhow::bail!("unexpected native HEAD fixture result: {other:?}"),
    }
}
