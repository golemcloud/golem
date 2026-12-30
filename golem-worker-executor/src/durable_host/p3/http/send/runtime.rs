// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::super::in_flight::SentAgain;
use super::*;
use crate::durable_host::concurrent::initiation::InitiationAccess;
use crate::durable_host::concurrent::{AccessStartContext, CompletionDelivery, DurableAccess};
use crate::durable_host::runtime_image::resources::PushResource;

/// The access a recovery resend of a recorded request needs. It offers no way to create a guest
/// request resource, so a resend never needs a slot in the guest resource table.
pub trait HttpResendAccess<Ctx: WorkerCtx, U: Send + 'static>:
    DurableAccess<U, DurableP3<Ctx>>
{
    /// Rebuilds a recorded request for a recovery resend, owned by the host.
    fn rebuilt_transport_request(
        &self,
        head: &SerializableP3HttpClientSend,
        injected_headers: &[(String, String)],
        extra_headers: &[(String, String)],
        body: UnsyncBoxBody<Bytes, ErrorCode>,
    ) -> HttpResult<TransportHttpRequest>;
}

/// The representation and runtime ownership at the edges of the shared HTTP protocol.
pub trait HttpSendAccess<Ctx: WorkerCtx, U: Send + 'static>:
    HttpResendAccess<Ctx, U> + Sized
{
    type Request: Send;
    type Response: Send;
    type SendTerminal: Send;

    fn prepare_request(
        &self,
        request: &Self::Request,
    ) -> HttpResult<Option<PendingHttpRequestBodyTransmission>>;

    /// Whether a restored runtime image made `request` to send a recorded one again.
    fn take_sent_again(&self, _request: &Self::Request) -> Option<SentAgain> {
        None
    }

    fn request_head(&self, request: &Self::Request) -> HttpResult<SerializableP3HttpClientSend>;

    fn guard_request(
        &self,
        request: &Self::Request,
        disarm: oneshot::Receiver<()>,
    ) -> wasmtime::Result<()>;

    fn register_send_terminal(
        &self,
        lifecycle: Arc<P3SendSpanLifecycle>,
    ) -> Result<Self::SendTerminal, WorkerExecutorError>;

    fn deliver_send(
        &self,
        terminal: Self::SendTerminal,
        delivery: CompletionDelivery,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send;

    fn start_send<P: DropPolicy>(
        &self,
        function_type: DurableFunctionType,
        options: AccessClaimOptions,
        request: HostRequestP3HttpClientSend,
        egress: SendEgress,
        span: impl FnOnce(OplogIndex) -> Result<SpanStarted, WorkerExecutorError> + Send + 'static,
        observer: Arc<dyn CallSpanObserver>,
    ) -> impl Future<Output = anyhow::Result<DurableCallSession<P3HttpClientSend, P>>> + Send;

    fn consume_request(
        &self,
        request: Self::Request,
        recording: Option<ReplayedRequestBodyRecording>,
    ) -> impl Future<Output = HttpResult<Option<ReplayedRequestBodyDrainReadiness>>> + Send;

    fn rebuild_request(
        &self,
        head: &SerializableP3HttpClientSend,
        injected_headers: &[(String, String)],
        extra_headers: &[(String, String)],
        body: UnsyncBoxBody<Bytes, ErrorCode>,
    ) -> Result<Self::Request, WorkerExecutorError>;

    fn apply_headers(
        &self,
        request: &mut Self::Request,
        headers: &[(String, String)],
    ) -> Result<(), WorkerExecutorError>;

    /// Convert only the request representation. Durable body recording belongs to the caller.
    fn convert_request(
        &self,
        request: Self::Request,
        transmission: oneshot::Receiver<Result<(), ErrorCode>>,
    ) -> impl Future<Output = HttpResult<TransportHttpRequest>> + Send;

    fn response_from_http(
        &self,
        response: http::Response<UnsyncBoxBody<Bytes, ErrorCode>>,
    ) -> HttpResult<Self::Response>;

    fn response_head(&self, response: &Self::Response) -> HttpResult<SerializableResponseHeaders>;

    fn replay_response(
        &self,
        response: SerializableP3HttpClientSendResult,
    ) -> HttpResult<Self::Response>;

    fn register_response(&self, response: &mut Self::Response, state: OpenP3HttpResponseState);

    fn start_transmission(
        &self,
        pending: Option<PendingHttpRequestBodyTransmission>,
        owner: Option<OplogIndex>,
        invocation: crate::durable_host::concurrent::InvocationIdSource,
    ) -> wasmtime::Result<()>;
}

pub fn charge_http_call<Ctx: WorkerCtx>(
    start: AccessStartContext,
    ctx: &mut crate::durable_host::DurableWorkerCtx<Ctx>,
) -> wasmtime::Result<()> {
    if start.is_live && !start.is_denied {
        ctx.state
            .check_and_increment_http_call_count()
            .map_err(wasmtime::Error::from)?;
        ctx.record_monthly_http_call()
            .map_err(wasmtime::Error::from_anyhow)?;
    }
    Ok(())
}

impl<Ctx: WorkerCtx, U: Send + 'static> HttpResendAccess<Ctx, U> for Accessor<U, DurableP3<Ctx>> {
    fn rebuilt_transport_request(
        &self,
        head: &SerializableP3HttpClientSend,
        injected_headers: &[(String, String)],
        extra_headers: &[(String, String)],
        body: UnsyncBoxBody<Bytes, ErrorCode>,
    ) -> HttpResult<TransportHttpRequest> {
        self.with(|mut access| {
            rebuilt_transport_request(
                wasi_http_view::<Ctx, U>(access.data_mut()),
                head,
                injected_headers,
                extra_headers,
                body,
            )
        })
    }
}

impl<Ctx: WorkerCtx, U: Send + 'static> HttpSendAccess<Ctx, U> for Accessor<U, DurableP3<Ctx>> {
    type Request = Resource<Request>;
    type Response = Resource<Response>;
    type SendTerminal = SendTerminalObserver;

    fn prepare_request(
        &self,
        request: &Self::Request,
    ) -> HttpResult<Option<PendingHttpRequestBodyTransmission>> {
        let mut pending = self.with(|mut access| {
            durable_worker_ctx::<Ctx, U>(access.data_mut())
                .state
                .p3_http_transmissions
                .requests
                .remove(&request.rep())
        });
        if let Some(pending) = &mut pending {
            self.with(|mut access| pending.install_write_interceptors(access.as_context_mut()))
                .map_err(HttpError::trap)?;
        }
        Ok(pending)
    }

    fn take_sent_again(&self, request: &Self::Request) -> Option<SentAgain> {
        self.with(|mut access| {
            durable_worker_ctx::<Ctx, U>(access.data_mut())
                .state
                .host_ends
                .take_sent_again(request.rep())
        })
    }

    fn request_head(&self, request: &Self::Request) -> HttpResult<SerializableP3HttpClientSend> {
        serialize_request::<Ctx, U>(self, borrow_resource(request))
    }

    fn guard_request(
        &self,
        request: &Self::Request,
        disarm: oneshot::Receiver<()>,
    ) -> wasmtime::Result<()> {
        spawn_replayed_request_leak_guard::<Ctx, U>(self, request.rep(), disarm)
    }

    fn register_send_terminal(
        &self,
        lifecycle: Arc<P3SendSpanLifecycle>,
    ) -> Result<Self::SendTerminal, WorkerExecutorError> {
        SendTerminalObserver::register(self, lifecycle)
    }

    async fn deliver_send(
        &self,
        terminal: Self::SendTerminal,
        delivery: CompletionDelivery,
    ) -> Result<(), WorkerExecutorError> {
        terminal.attach(self, delivery).await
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
        DurableCallSession::start_access_with_options_and_indexed_span(
            self,
            durable_worker_ctx::<Ctx, U>,
            function_type,
            options,
            move |start, mut access| {
                Box::pin(async move {
                    let mut request = request;
                    let refused = egress
                        .resolve_in_initiation(&start, &mut access, &mut request.request)
                        .await?;
                    if !refused {
                        access.window(|ctx| charge_http_call(start, ctx)).await??;
                    }
                    Ok(request)
                })
            },
            span,
            observer,
        )
        .await
        .map_err(Into::into)
    }

    async fn consume_request(
        &self,
        request: Self::Request,
        recording: Option<ReplayedRequestBodyRecording>,
    ) -> HttpResult<Option<ReplayedRequestBodyDrainReadiness>> {
        consume_replayed_request::<Ctx, U>(self, request, recording).await
    }

    fn rebuild_request(
        &self,
        head: &SerializableP3HttpClientSend,
        injected_headers: &[(String, String)],
        extra_headers: &[(String, String)],
        body: UnsyncBoxBody<Bytes, ErrorCode>,
    ) -> Result<Self::Request, WorkerExecutorError> {
        self.with_getter::<WasiHttp>(wasi_http_view::<Ctx, U>)
            .with(|mut access| {
                let view = access.get();
                let request =
                    build_rebuilt_request(view.hooks, head, injected_headers, extra_headers, body)
                        .map_err(WorkerExecutorError::runtime)?;
                view.table
                    .push_resource(request.into_wasi())
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
            })
    }

    fn apply_headers(
        &self,
        request: &mut Self::Request,
        headers: &[(String, String)],
    ) -> Result<(), WorkerExecutorError> {
        self.with(|mut access| {
            apply_headers_to_request_resource(
                wasi_http_view::<Ctx, U>(access.data_mut()),
                request,
                headers,
            )
        })
    }

    async fn convert_request(
        &self,
        request: Self::Request,
        transmission: oneshot::Receiver<Result<(), ErrorCode>>,
    ) -> HttpResult<TransportHttpRequest> {
        let mut hooks = self.with(|mut access| {
            durable_worker_ctx::<Ctx, U>(access.data_mut())
                .http_hooks
                .clone()
        });
        let (request, options) = self
            .with_getter::<WasiHttp>(wasi_http_view::<Ctx, U>)
            .with(|mut access| {
                let request = access
                    .get()
                    .table
                    .delete(request)
                    .context("failed to delete p3 HTTP request from table")
                    .map_err(wasmtime::Error::from_anyhow)
                    .map_err(HttpError::trap)?;
                request.into_http_with_getter(
                    access.as_context_mut(),
                    async move { transmission.await.unwrap_or(Ok(())).map_err(Into::into) },
                    wasi_http_view::<Ctx, U>,
                )
            })?;
        Ok((
            request.map(|body| {
                body.map_err(move |error| hooks.transport_error_to_p3(&error))
                    .boxed_unsync()
            }),
            options.as_deref().copied(),
        ))
    }

    fn response_from_http(
        &self,
        response: http::Response<UnsyncBoxBody<Bytes, ErrorCode>>,
    ) -> HttpResult<Self::Response> {
        let http_store = self.with_getter::<WasiHttp>(wasi_http_view::<Ctx, U>);
        let (response, io) = http_store.with(|mut access| {
            wasmtime_wasi_http::p3::Response::from_http(access.get().hooks, response)
        });
        tokio::task::spawn(async move {
            let result = io.await;
            debug!(?result, "p3 HTTP response body I/O future finished");
        });
        http_store.with(|mut access| {
            access
                .get()
                .table
                .push_resource(response)
                .context("failed to push p3 HTTP response to table")
                .map_err(wasmtime::Error::from_anyhow)
                .map_err(HttpError::trap)
        })
    }

    fn response_head(&self, response: &Self::Response) -> HttpResult<SerializableResponseHeaders> {
        serialize_response_headers::<Ctx, U>(self, borrow_resource(response))
    }

    fn replay_response(
        &self,
        response: SerializableP3HttpClientSendResult,
    ) -> HttpResult<Self::Response> {
        replay_send_response::<Ctx, U>(self, response)
    }

    fn register_response(&self, response: &mut Self::Response, state: OpenP3HttpResponseState) {
        register_open_response::<Ctx, U>(self, response, state);
    }

    fn start_transmission(
        &self,
        pending: Option<PendingHttpRequestBodyTransmission>,
        owner: Option<OplogIndex>,
        invocation: crate::durable_host::concurrent::InvocationIdSource,
    ) -> wasmtime::Result<()> {
        start_transmission_recording::<Ctx, U>(self, pending, owner, invocation)
    }
}
