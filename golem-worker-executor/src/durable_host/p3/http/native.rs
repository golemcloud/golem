// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::send::runtime::charge_http_call;
use super::*;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::{
    AccessClaimOptions, CallSpanObserver, Cancellable, CompletionDelivery, ContextWindow,
    DropPolicy, DurableAccess, DurableCallSession, InvocationIdSource,
};
use crate::durable_host::durability::CustomInvocationScope;
use crate::durable_host::http::policy::apply_managed_http_headers;
use crate::durable_host::p3::{DurableP3, durable_worker_ctx};
use crate::native_tool::NativeToolContext;
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use golem_common::model::oplog::host_functions::P3HttpClientSend;
use golem_common::model::oplog::payload::types::{
    SerializableP3HttpClientSend, SerializableP3HttpClientSendResult,
    SerializableP3HttpRequestOptions, SerializableResponseHeaders,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestP3HttpClientSend, OplogIndex, SpanStarted,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use http::HeaderMap;
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use std::sync::Arc;
use tokio::sync::oneshot;
use wasmtime_wasi_http::FieldMap;

/// A buffered native HTTP response. Body errors are returned instead of a partial response.
pub struct NativeHttpResponse {
    pub response: http::Response<Bytes>,
    pub trailers: Option<HeaderMap>,
}

pub struct NativeSendTerminal(Option<Arc<P3SendSpanLifecycle>>);

impl Drop for NativeSendTerminal {
    fn drop(&mut self) {
        if let Some(lifecycle) = self.0.take() {
            lifecycle.abandon();
        }
    }
}

pub struct NativeResponse<Ctx: WorkerCtx> {
    response: http::Response<UnsyncBoxBody<Bytes, ErrorCode>>,
    registration: NativeResponseRegistration<Ctx>,
}

impl<Ctx: WorkerCtx> NativeResponse<Ctx> {
    fn new(
        response: http::Response<UnsyncBoxBody<Bytes, ErrorCode>>,
        context: crate::durable_host::concurrent::SharedDurableContext<Ctx>,
    ) -> Self {
        Self {
            response,
            registration: NativeResponseRegistration {
                state: None,
                context,
            },
        }
    }
}

/// The open response state of a native send. Dropping it before the body is consumed abandons
/// the send span.
struct NativeResponseRegistration<Ctx: WorkerCtx> {
    state: Option<OpenP3HttpResponseState>,
    context: crate::durable_host::concurrent::SharedDurableContext<Ctx>,
}

impl<Ctx: WorkerCtx> Drop for NativeResponseRegistration<Ctx> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take()
            && state.span.claim_closure()
        {
            self.context.with_ctx(|ctx| {
                crate::durable_host::concurrent::HttpSpanCleanupRecorder::new(
                    ctx,
                    state.span.send_start_index,
                    state.span.persisted,
                )
                .record(p3_send_span_finished(
                    &state.span,
                    golem_common::model::oplog::SpanOutcome::Abandoned,
                ));
            });
        }
    }
}

impl<Ctx: WorkerCtx> DurableAccess<Ctx, DurableP3<Ctx>> for NativeToolContext<Ctx> {
    fn with<R>(&self, f: impl FnOnce(ContextWindow<'_, Ctx>) -> R) -> R {
        self.shared.p3().with(f)
    }

    fn custom_invocation_scope(
        &self,
    ) -> Result<Option<CustomInvocationScope>, WorkerExecutorError> {
        Ok(self.shared.current_custom_scope())
    }

    fn call_invocation_id<C: WorkerCtx>(
        &self,
        get_ctx: fn(&mut Ctx) -> &mut DurableWorkerCtx<C>,
        observed: bool,
    ) -> Result<Option<golem_common::model::oplog::DurableInvocationId>, WorkerExecutorError> {
        self.shared.p3().call_invocation_id(get_ctx, observed)
    }

    fn runtime_activity(&self) -> Option<wasmtime::component::RuntimeActivityId> {
        None
    }
}

impl<Ctx: WorkerCtx> HttpResendAccess<Ctx, Ctx> for NativeToolContext<Ctx> {
    fn rebuilt_transport_request(
        &self,
        head: &SerializableP3HttpClientSend,
        injected: &[(String, String)],
        extra: &[(String, String)],
        body: UnsyncBoxBody<Bytes, ErrorCode>,
    ) -> HttpResult<TransportHttpRequest> {
        self.shared.with_ctx(|ctx| {
            rebuilt_transport_request(ctx.as_wasi_http_view_p3(), head, injected, extra, body)
        })
    }
}

impl<Ctx: WorkerCtx> HttpSendAccess<Ctx, Ctx> for NativeToolContext<Ctx> {
    type Request = OwnedHttpRequest;
    type Response = NativeResponse<Ctx>;
    type SendTerminal = NativeSendTerminal;

    fn prepare_request(
        &self,
        _: &Self::Request,
    ) -> HttpResult<Option<PendingHttpRequestBodyTransmission>> {
        Ok(None)
    }

    fn request_head(&self, request: &Self::Request) -> HttpResult<SerializableP3HttpClientSend> {
        let options = request
            .options
            .as_ref()
            .map(|options| {
                let nanos = |duration: std::time::Duration| {
                    u64::try_from(duration.as_nanos()).map_err(|_| {
                        HttpError::trap(wasmtime::Error::msg("HTTP timeout exceeds WASI duration"))
                    })
                };
                Ok::<_, HttpError>(SerializableP3HttpRequestOptions {
                    connect_timeout_nanos: options.connect_timeout.map(nanos).transpose()?,
                    first_byte_timeout_nanos: options.first_byte_timeout.map(nanos).transpose()?,
                    between_bytes_timeout_nanos: options
                        .between_bytes_timeout
                        .map(nanos)
                        .transpose()?,
                })
            })
            .transpose()?;
        Ok(SerializableP3HttpClientSend {
            method: serialize_method(request.method.clone().into()),
            scheme: request
                .scheme
                .as_ref()
                .map(|scheme| serialize_scheme(scheme.clone().into())),
            authority: request.authority.as_ref().map(ToString::to_string),
            path_with_query: request.path_with_query.as_ref().map(ToString::to_string),
            headers: serialize_headers(&request.headers),
            options,
            substitutions: Vec::new(),
        })
    }

    fn guard_request(&self, _: &Self::Request, _: oneshot::Receiver<()>) -> wasmtime::Result<()> {
        Ok(())
    }

    fn register_send_terminal(
        &self,
        lifecycle: Arc<P3SendSpanLifecycle>,
    ) -> Result<Self::SendTerminal, WorkerExecutorError> {
        Ok(NativeSendTerminal(Some(lifecycle)))
    }

    async fn deliver_send(
        &self,
        mut terminal: Self::SendTerminal,
        delivery: CompletionDelivery,
    ) -> Result<(), WorkerExecutorError> {
        self.deliver_completion(delivery).await?;
        terminal.0.take();
        Ok(())
    }

    async fn start_send<P: DropPolicy>(
        &self,
        function_type: DurableFunctionType,
        options: AccessClaimOptions,
        request: HostRequestP3HttpClientSend,
        egress: SendEgress,
        span: impl FnOnce(OplogIndex) -> Result<SpanStarted, WorkerExecutorError> + Send + 'static,
        observer: Arc<dyn CallSpanObserver>,
    ) -> anyhow::Result<DurableCallSession<P3HttpClientSend, P>> {
        DurableCallSession::start_context_with_options_and_span_builder(
            self,
            durable_worker_ctx::<Ctx, Ctx>,
            function_type,
            options,
            async move |start| {
                if !egress.refuse_in_tool_initiation(&start) {
                    self.shared.with_ctx(|ctx| charge_http_call(start, ctx))?;
                }
                Ok(request)
            },
            Some(Box::new(span)),
            Some(observer),
            false,
        )
        .await
    }

    async fn consume_request(
        &self,
        request: Self::Request,
        recording: Option<ReplayedRequestBodyRecording>,
    ) -> HttpResult<Option<ReplayedRequestBodyDrainReadiness>> {
        let await_recording = recording
            .as_ref()
            .is_some_and(|recording| !recording.recording_complete_at_end);
        let progress = Arc::new(ReplayedRequestBodyDrainProgress::default());
        let (proof, received) = oneshot::channel();
        let (result, transmission) = oneshot::channel();
        let (request, _) = self.convert_request(request, transmission).await?;
        let (activity, captured) = self.shared.with_ctx(|ctx| {
            (
                ctx.tail_work_tracker().activity(),
                ctx.attribution.capture(),
            )
        });
        let task = ReplayRequestBodyDrain::<Ctx>::new(
            request.into_body(),
            recording,
            result,
            proof,
            progress.clone(),
            activity,
        );
        self.spawn_owned(|context| async move {
            captured
                .run(task.run(&context))
                .await
                .map_err(|error| WorkerExecutorError::from(anyhow::Error::from(error)))
        })
        .map_err(HttpError::trap)?;
        Ok(
            await_recording.then_some(ReplayedRequestBodyDrainReadiness {
                proof: received,
                progress,
            }),
        )
    }

    fn rebuild_request(
        &self,
        head: &SerializableP3HttpClientSend,
        injected: &[(String, String)],
        extra: &[(String, String)],
        body: UnsyncBoxBody<Bytes, ErrorCode>,
    ) -> Result<Self::Request, WorkerExecutorError> {
        self.shared
            .with_ctx(|ctx| build_rebuilt_request(&mut ctx.http_hooks, head, injected, extra, body))
            .map_err(WorkerExecutorError::runtime)
    }

    fn apply_headers(
        &self,
        request: &mut Self::Request,
        headers: &[(String, String)],
    ) -> Result<(), WorkerExecutorError> {
        self.shared.with_ctx(|ctx| {
            let view = ctx.as_wasi_http_view_p3();
            apply_managed_http_headers(
                &mut request.headers,
                view.hooks,
                view.ctx.field_size_limit,
                headers,
            )
            .map_err(WorkerExecutorError::runtime)
        })
    }

    async fn convert_request(
        &self,
        request: Self::Request,
        _: oneshot::Receiver<Result<(), ErrorCode>>,
    ) -> HttpResult<TransportHttpRequest> {
        self.shared.with_ctx(|ctx| {
            let view = ctx.as_wasi_http_view_p3();
            request.into_http(view.hooks, view.ctx.field_size_limit)
        })
    }

    fn response_from_http(
        &self,
        response: http::Response<UnsyncBoxBody<Bytes, ErrorCode>>,
    ) -> HttpResult<Self::Response> {
        let (mut parts, body) = response.into_parts();
        // WASI exposes no protocol version. Do not expose unrecorded live transport state.
        parts.version = http::Version::HTTP_11;
        parts.extensions.clear();
        self.shared.with_ctx(|ctx| {
            parts.headers =
                FieldMap::new_immutable(&mut ctx.http_hooks, std::mem::take(&mut parts.headers))
                    .into();
        });
        Ok(NativeResponse::new(
            http::Response::from_parts(parts, body),
            self.shared.clone(),
        ))
    }

    fn response_head(&self, response: &Self::Response) -> HttpResult<SerializableResponseHeaders> {
        let response = &response.response;
        Ok(SerializableResponseHeaders {
            status: response.status().as_u16(),
            headers: serialize_headers(response.headers()),
        })
    }

    fn replay_response(
        &self,
        response: SerializableP3HttpClientSendResult,
    ) -> HttpResult<Self::Response> {
        match response {
            SerializableP3HttpClientSendResult::HttpError(error) => {
                Err(deserialize_error_code(error).into())
            }
            SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                headers, ..
            } => {
                let mut response = http::Response::builder()
                    .status(headers.status)
                    .body(
                        http_body_util::Empty::<Bytes>::new()
                            .map_err(|never| match never {})
                            .boxed_unsync(),
                    )
                    .map_err(HttpError::trap)?;
                *response.headers_mut() = deserialize_headers(headers.headers);
                Ok(NativeResponse::new(response, self.shared.clone()))
            }
        }
    }

    fn register_response(&self, response: &mut Self::Response, state: OpenP3HttpResponseState) {
        response.registration.state = Some(state);
    }

    fn start_transmission(
        &self,
        pending: Option<PendingHttpRequestBodyTransmission>,
        _: Option<OplogIndex>,
        _: InvocationIdSource,
    ) -> wasmtime::Result<()> {
        match pending {
            None => Ok(()),
            Some(_) => Err(wasmtime::Error::msg(
                "a native HTTP request has no guest body to transmit",
            )),
        }
    }
}

pub async fn send<Ctx: WorkerCtx>(
    context: &NativeToolContext<Ctx>,
    request: http::Request<Bytes>,
    options: Option<wasmtime_wasi_http::RequestOptions>,
    max_body_bytes: usize,
) -> anyhow::Result<Result<NativeHttpResponse, ErrorCode>> {
    if request.version() != http::Version::HTTP_11 {
        anyhow::bail!("native HTTP requests use the WASI HTTP/1.1 request contract");
    }
    let (parts, body) = request.into_parts();
    let uri = parts.uri.into_parts();
    let headers = context
        .shared
        .with_ctx(|ctx| FieldMap::new_immutable(&mut ctx.http_hooks, parts.headers));
    let request = OwnedHttpRequest {
        method: parts.method,
        scheme: uri.scheme,
        authority: uri.authority,
        path_with_query: uri.path_and_query,
        headers,
        options: options.map(Arc::new),
        body: Full::new(body)
            .map_err(|never| match never {})
            .boxed_unsync(),
    };
    let response = match send_with_durability::<Ctx, Ctx, Cancellable, _>(
        context,
        request,
        DurableFunctionType::WriteRemote,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            return match error.downcast() {
                Ok(error) => Ok(Err(error)),
                Err(error) => Err(error.into()),
            };
        }
    };
    let NativeResponse {
        response,
        mut registration,
    } = response;
    let (parts, body) = response.into_parts();
    let state = registration.state.take();
    match super::response_body::consume_native(context, body, state, max_body_bytes).await? {
        Ok((body, trailers)) => Ok(Ok(NativeHttpResponse {
            response: http::Response::from_parts(parts, body),
            trailers,
        })),
        Err(error) => Ok(Err(error)),
    }
}
