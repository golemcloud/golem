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
//! span, its request head and its `Start`, so that the first read of the body sends the
//! recorded request again. The send's span goes back into the agent's invocation context with
//! its ancestors. A response whose request body is still being recorded, or whose replayed
//! request body drain did not prove the recording and end cleanly, declines, and so does one
//! whose span closure is claimed. A restore does not run the guest's body again, so the
//! recreated response has no drain: a resend checks the recorded frames alone, as it does for a
//! response without a drain. A response that the guest built holds its own body stream and
//! declines.

use super::send::P3HttpSendSpan;
use super::{
    DurableRequestBody, OpenP3HttpResponseState, P3HttpSendRebuild,
    ReplayedRequestBodyDrainProgress,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::golem::recipe::{SpanChainRecord, record_span, restore_span};
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    Declining, Plain, RECORD_ALLOWANCE, Recipe, Recorded, declined, decode, delete, fixed,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::payload::types::SerializableP3HttpClientSend;
use http::{HeaderMap, HeaderName, HeaderValue};
use http_body_util::Empty;
use std::marker::PhantomData;
use std::sync::Arc;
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

/// How to send the request of a response again after a restore.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub(crate) struct ResendRecord {
    request: SerializableP3HttpClientSend,
    injected_headers: Vec<(String, String)>,
    recorded_status: u16,
    recorded_request_body: OplogIndex,
}

/// The parts of a [`P3HttpSendRebuild`] that tell whether an image can hold it. They stay
/// readable while the task of the response body owns the rebuild.
#[derive(Clone)]
pub(super) struct ResendSource {
    record: ResendRecord,
    body: Option<DurableRequestBody>,
    drain: Option<Arc<ReplayedRequestBodyDrainProgress>>,
}

impl ResendSource {
    pub(super) fn of(resend: &P3HttpSendRebuild) -> Self {
        Self {
            record: ResendRecord {
                request: resend.request.clone(),
                injected_headers: resend.injected_headers.clone(),
                recorded_status: resend.recorded_status,
                recorded_request_body: resend.recorded_request_body,
            },
            body: resend.durable_body.clone(),
            drain: resend
                .replayed_request_body_drain
                .as_ref()
                .map(|drain| drain.progress.clone()),
        }
    }

    /// Declines while the recording of the request body is not proven complete. A body that the
    /// guest ended with an error is complete. Its request cannot be sent again, so a read that
    /// needs that fails as it does in a replay.
    pub(super) fn record(self) -> Result<ResendRecord, Decline> {
        if self
            .body
            .as_ref()
            .is_some_and(|body| !body.recording_complete())
        {
            return Err(Decline(
                "the request body of the send is still being recorded".to_string(),
            ));
        }
        if self
            .drain
            .as_ref()
            .is_some_and(|drain| !drain.ended_cleanly())
        {
            return Err(Decline(
                "the replayed request body drain of the send did not prove its recording and end \
                 cleanly"
                    .to_string(),
            ));
        }
        Ok(self.record)
    }
}

impl From<ResendRecord> for P3HttpSendRebuild {
    fn from(record: ResendRecord) -> Self {
        Self {
            request: record.request,
            injected_headers: record.injected_headers,
            recorded_status: record.recorded_status,
            recorded_request_body: record.recorded_request_body,
            durable_body: None,
            replayed_request_body_drain: None,
        }
    }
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

    fn record_bound(&self, ctx: &DurableWorkerCtx<Ctx>, rep: u32) -> Result<u64, Decline> {
        let table = ctx.table.lock().map_err(declined)?;
        let response = table
            .get(&Resource::<Response>::new_borrow(rep))
            .map_err(declined)?;
        Ok(RECORD_ALLOWANCE + 2 * field_bytes(&response.headers) as u64)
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
            let resend = open
                .resend
                .as_ref()
                .map(|resend| ResendSource::of(resend).record())
                .transpose()?;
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
    ) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async move {
            let record = decode::<ResponseRecord>(payload)?;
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
                    resend: record.resend.map(P3HttpSendRebuild::from),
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

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Plain::<Ctx, FieldMap, FieldsRecord> {
        name: "wasi:http/types.fields",
        copies: |fields| field_bytes(fields),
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
