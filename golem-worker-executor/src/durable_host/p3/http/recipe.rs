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

//! Recipes of the `wasi:http` resources.
//!
//! Fields and request options hold only data. A request always holds the guest's body stream
//! and the future of its trailers, which a runtime image cannot hold, so it declines.
//!
//! A response that `client.send` gave the guest is recreated as the replay of the send makes it:
//! the recorded status and headers with an empty placeholder body, registered with the send's
//! span, its request head, its `Start` and its recorded request-body frames, which the record
//! names by index and the restore reads back from the oplog, so that the first read of the body
//! sends the recorded request again. The send's span goes back into the agent's invocation context with
//! its ancestors. A response whose request body is still being recorded, or whose replayed
//! request body drain did not prove the recording and end cleanly, declines, and so does one
//! whose span closure is claimed. A restore does not run the guest's body again, so the
//! recreated response has no drain: a resend checks the recorded frames alone, as it does for a
//! response without a drain. A response that the guest built holds its own body stream and
//! declines.

use super::send::P3HttpSendSpan;
use super::{OpenP3HttpResponseState, P3HttpSendRebuild, ResendBody};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::RecordedRequest;
use crate::durable_host::golem::recipe::{SpanChainRecord, record_span, restore_span, span_copies};
use crate::durable_host::replay_state::HttpRequestFrames;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::read_recorded_entry;
use crate::durable_host::runtime_image::recipes::{
    CaptureScope, Copies, Declining, Plain, Recipe, Recorded, RecreateError, declined, decode,
    delete, fixed,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::payload::types::{
    SerializableHttpMethod, SerializableP3HttpClientSend, SerializableP3HttpScheme,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use http::{HeaderMap, HeaderName, HeaderValue};
use http_body_util::Empty;
use std::marker::PhantomData;
use std::time::Duration;
use wasmtime::component::{Resource, ResourceType};
use wasmtime_wasi_http::p3::{MaybeMutable, Request, Response};
use wasmtime_wasi_http::{FieldMap, FieldMapError, RequestOptions};

/// The fields in their order, by name and value bytes.
type FieldEntries = Vec<(String, Vec<u8>)>;

#[derive(BinaryCodec)]
struct FieldsRecord {
    entries: FieldEntries,
    mutable: bool,
}

#[derive(BinaryCodec)]
struct RequestOptionsRecord {
    connect_timeout: Option<Duration>,
    first_byte_timeout: Option<Duration>,
    between_bytes_timeout: Option<Duration>,
    mutable: bool,
}

#[derive(BinaryCodec)]
struct ResendRecord {
    request: SerializableP3HttpClientSend,
    injected_headers: Vec<(String, String)>,
    recorded_status: u16,
    /// The `Start` of the send, whose request a resend loads.
    send: OplogIndex,
    /// The entries of the request-body frames that the send recorded.
    frames: Vec<OplogIndex>,
}

#[derive(BinaryCodec)]
struct ResponseRecord {
    status: u16,
    headers: FieldEntries,
    span: SpanChainRecord,
    persisted: bool,
    send_start_index: OplogIndex,
    method: String,
    uri: String,
    resend: Option<ResendRecord>,
    observational_owner: Option<OplogIndex>,
}

fn field_entries(map: &HeaderMap) -> FieldEntries {
    map.iter()
        .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
        .collect()
}

/// The bytes of the names and values of `map`, which [`field_entries`] copies.
fn field_bytes(map: &HeaderMap) -> usize {
    map.iter()
        .map(|(name, value)| name.as_str().len() + value.len())
        .sum()
}

/// What [`field_entries`] copies of `map`: its names and values, and a slot of the entry list
/// for each.
fn field_copies(map: &HeaderMap) -> Copies {
    Copies::bytes(field_bytes(map)) + Copies::slots::<(String, Vec<u8>)>(map.len())
}

/// What a clone of `request` copies: its texts, the names and values of its headers with a slot
/// of each list entry, and its secret substitutions by their encoded size.
fn request_copies(request: &SerializableP3HttpClientSend) -> Result<Copies, Decline> {
    let method = match &request.method {
        SerializableHttpMethod::Other(method) => method.len(),
        _ => 0,
    };
    let scheme = match &request.scheme {
        Some(SerializableP3HttpScheme::Other(scheme)) => scheme.len(),
        _ => 0,
    };
    let texts = method
        + scheme
        + request.authority.as_ref().map_or(0, String::len)
        + request.path_with_query.as_ref().map_or(0, String::len);
    let header_bytes: usize = request
        .headers
        .iter()
        .map(|(name, values)| name.len() + values.iter().map(Vec::len).sum::<usize>())
        .sum();
    let header_values: usize = request.headers.iter().map(|(_, values)| values.len()).sum();
    Ok(Copies::bytes(texts + header_bytes)
        + Copies::slots::<(String, Vec<Vec<u8>>)>(request.headers.len())
        + Copies::slots::<Vec<u8>>(header_values)
        + Copies::tree(&request.substitutions)?)
}

fn header_map(entries: FieldEntries) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (name, value) in entries {
        map.append(
            HeaderName::try_from(name).map_err(|error| error.to_string())?,
            HeaderValue::try_from(value).map_err(|error| error.to_string())?,
        );
    }
    Ok(map)
}

/// Whether `fields` accepts a mutation. The probe changes only a copy.
fn is_mutable(fields: &FieldMap) -> bool {
    !matches!(
        fields.clone().append_raw(
            HeaderName::from_static("x-golem-mutability-probe"),
            HeaderValue::from_static(""),
        ),
        Err(FieldMapError::Immutable)
    )
}

struct ResponseRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for ResponseRecipe {
    fn name(&self) -> &'static str {
        "wasi:http/types.response"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<Response>()
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let headers = {
            let response = ctx
                .table()
                .get(&Resource::<Response>::new_borrow(rep))
                .map_err(declined)?;
            field_copies(&response.headers)
        };
        let ctx = &*ctx;
        let Some(open) = ctx.state.open_p3_http_responses.get(&rep) else {
            return headers.bound();
        };
        let resend = match &open.resend {
            Some(resend) => {
                // A settled send records no more frames, so the count holds until the record.
                check_settled(resend)?;
                request_copies(&resend.request)?
                    + Copies::bytes(
                        resend
                            .injected_headers
                            .iter()
                            .map(|(name, value)| name.len() + value.len())
                            .sum(),
                    )
                    + Copies::slots::<(String, String)>(resend.injected_headers.len())
                    + Copies::slots::<OplogIndex>(resend_frames(resend).frame_count())
            }
            None => Copies::default(),
        };
        (headers
            + Copies::bytes(open.method.len() + open.uri.len())
            + resend
            + span_copies(ctx, &open.span.span_id))
        .bound()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let (status, headers) = {
                let table = ctx.table.lock().map_err(declined)?;
                let response = table
                    .get(&Resource::<Response>::new_borrow(rep))
                    .map_err(declined)?;
                (response.status.as_u16(), field_entries(&response.headers))
            };
            let open = ctx.state.open_p3_http_responses.get(&rep).ok_or_else(|| {
                Decline("a response that the guest built holds its own body stream".to_string())
            })?;
            if open.span.closure_is_claimed() {
                return Err(Decline(
                    "the closure of the response's send span is claimed".to_string(),
                ));
            }
            let resend = match &open.resend {
                None => None,
                Some(resend) => {
                    check_settled(resend)?;
                    let frames = resend_frames(resend);
                    Some(ResendRecord {
                        request: resend.request.clone(),
                        injected_headers: resend.injected_headers.clone(),
                        recorded_status: resend.recorded_status,
                        send: frames.send(),
                        frames: frames.indices(),
                    })
                }
            };
            let span = record_span(ctx, &open.span.span_id).ok_or_else(|| {
                Decline("the invocation context does not hold the send span".to_string())
            })?;
            Recorded::new(&ResponseRecord {
                status,
                headers,
                span,
                persisted: open.span.persisted,
                send_start_index: open.span.send_start_index,
                method: open.method.clone(),
                uri: open.uri.clone(),
                resend,
                observational_owner: open.observational_owner,
            })
        })
    }

    fn recreate<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        payload: &'a [u8],
        _depends: &'a [u32],
    ) -> BoxFuture<'a, Result<u32, RecreateError>> {
        Box::pin(async move {
            let record = decode::<ResponseRecord>(payload)?;
            let resend = match record.resend {
                None => None,
                Some(resend) => Some(restore_resend(ctx, resend).await?),
            };
            let span = restore_span(ctx, record.span)?;
            let mut response = http::Response::new(Empty::<bytes::Bytes>::new());
            *response.status_mut() =
                http::StatusCode::from_u16(record.status).map_err(|error| error.to_string())?;
            *response.headers_mut() = header_map(record.headers)?;
            let rep = {
                let view = ctx.as_wasi_http_view_p3();
                let (response, _io) = Response::from_http(view.hooks, response);
                view.table
                    .push_resource(response)
                    .map_err(|error| error.to_string())?
                    .rep()
            };
            ctx.state.open_p3_http_responses.insert(
                rep,
                OpenP3HttpResponseState {
                    span: P3HttpSendSpan::restored(
                        span.span_id().clone(),
                        record.persisted,
                        record.send_start_index,
                    ),
                    method: record.method,
                    uri: record.uri,
                    resend,
                    body_is_placeholder: true,
                    observational_owner: record.observational_owner,
                },
            );
            Ok(rep)
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, Response>(ctx, rep)?;
        ctx.state.open_p3_http_responses.remove(&rep);
        Ok(())
    }
}

/// Declines while the send can still record request-body frames.
fn check_settled(resend: &P3HttpSendRebuild) -> Result<(), Decline> {
    if resend
        .durable_body()
        .is_some_and(|body| !body.recording_complete())
    {
        return Err(Decline(
            "the request body of the send is still being recorded".to_string(),
        ));
    }
    if resend
        .replayed_request_body_drain
        .as_ref()
        .is_some_and(|drain| !drain.progress.ended_cleanly())
    {
        return Err(Decline(
            "the replayed request body drain of the send did not prove its recording and end \
             cleanly"
                .to_string(),
        ));
    }
    Ok(())
}

/// The `Start` of the send and the request-body frames that it recorded.
fn resend_frames(resend: &P3HttpSendRebuild) -> &HttpRequestFrames {
    match &resend.body {
        ResendBody::Live(body) => body.frames(),
        ResendBody::Replayed { frames, .. } => frames,
    }
}

/// Rebuilds the resend of a response as the replay of its send makes it: the recorded `Start`
/// and the recorded request-body frames, read back from the oplog.
async fn restore_resend<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    resend: ResendRecord,
) -> Result<P3HttpSendRebuild, RecreateError> {
    let oplog = ctx.state.oplog.clone();
    let start = read_recorded_entry(&*oplog, resend.send).await?;
    let frames = ctx.state.replay_state.live_http_request_frames(resend.send);
    for index in resend.frames {
        let entry = read_recorded_entry(&*oplog, index).await?;
        // The replay frame store refuses a frame while it has no budget or its scratch storage
        // fails, which a later restore can pass.
        frames
            .restore(index, &entry)
            .await
            .map_err(|error| match error {
                WorkerExecutorError::RecoveryRequired { .. } => {
                    RecreateError::Unavailable(error.to_string())
                }
                error => error.to_string().into(),
            })?;
    }
    Ok(P3HttpSendRebuild {
        request: resend.request,
        injected_headers: resend.injected_headers,
        recorded_status: resend.recorded_status,
        body: ResendBody::Replayed {
            request: RecordedRequest::restored(resend.send, start),
            frames,
        },
        replayed_request_body_drain: None,
    })
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, FieldMap, FieldsRecord> {
        name: "wasi:http/types.fields",
        copies: |_, fields| Ok(field_copies(fields)),
        record: |_, fields| {
            Ok(FieldsRecord {
                entries: field_entries(fields),
                mutable: is_mutable(fields),
            })
        },
        recreate: |ctx, record| {
            let view = ctx.as_wasi_http_view_p3();
            if record.mutable {
                let mut fields = FieldMap::new_mutable(view.ctx.field_size_limit);
                for (name, value) in record.entries {
                    fields
                        .append_raw(
                            HeaderName::try_from(name).map_err(|error| error.to_string())?,
                            HeaderValue::try_from(value).map_err(|error| error.to_string())?,
                        )
                        .map_err(|error| error.to_string())?;
                }
                Ok(fields)
            } else {
                Ok(FieldMap::new_immutable(
                    view.hooks,
                    header_map(record.entries)?,
                ))
            }
        },
    }));
    recipes.push(Box::new(Plain::<
        Ctx,
        MaybeMutable<RequestOptions>,
        RequestOptionsRecord,
    > {
        name: "wasi:http/types.request-options",
        copies: fixed,
        record: |_, options| {
            let (options, mutable) = match options {
                MaybeMutable::Mutable(options) => (options, true),
                MaybeMutable::Immutable(options) => (options, false),
            };
            Ok(RequestOptionsRecord {
                connect_timeout: options.connect_timeout,
                first_byte_timeout: options.first_byte_timeout,
                between_bytes_timeout: options.between_bytes_timeout,
                mutable,
            })
        },
        recreate: |_, record| {
            let options = RequestOptions {
                connect_timeout: record.connect_timeout,
                first_byte_timeout: record.first_byte_timeout,
                between_bytes_timeout: record.between_bytes_timeout,
            };
            Ok(if record.mutable {
                MaybeMutable::new_mutable(options)
            } else {
                MaybeMutable::new_immutable(options)
            })
        },
    }));
    recipes.push(Box::new(Declining::<Request> {
        name: "wasi:http/types.request",
        reason: "a request holds the guest's body stream and the future of its trailers",
        _type: PhantomData,
    }));
    recipes.push(Box::new(ResponseRecipe));
}
