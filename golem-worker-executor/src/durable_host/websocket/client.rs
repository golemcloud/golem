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

use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::websocket_target;
use crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_initiation;
use crate::durable_host::concurrent::initiation::{InitiationAccess, InlineInitiationAccess};
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessorContext, DeferredCallReplayOutcome, DurableCallSession,
    LeaveIncompleteOnDrop, NotCancellable, access_invocation_id,
};
use crate::durable_host::http::egress::{
    ResolvedRequest, StandInOccurrence, recheck_recorded_request, resolve_new_request,
    scan_request_head,
};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::preview2::golem::websocket::client::{
    CloseInfo, Error, Host, HostWebsocketConnection, HostWebsocketConnectionWithStore, Message,
    ReconstructionPolicy,
};
use crate::workerctx::WorkerCtx;
use futures::future::Either;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt, pin_mut};
use golem_common::model::InterruptKind;
use golem_common::model::card::network_target::NormalizedHttpTarget;
use golem_common::model::oplog::host_functions;
use golem_common::model::oplog::payload::egress_auth::EgressAuthKind;
use golem_common::model::oplog::payload::types::{
    SecretSubstitution, SerializableHttpErrorCode, SerializableHttpMethod,
    SerializableP3HttpClientSend, SerializableWebsocketCloseInfo, SerializableWebsocketError,
    SerializableWebsocketMessage, SerializableWebsocketReconstructionPolicy,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestWebsocketClose, HostRequestWebsocketConnect,
    HostRequestWebsocketReceive, HostRequestWebsocketReceiveWithTimeout, HostRequestWebsocketSend,
    HostResponseWebsocketCloseResponse, HostResponseWebsocketConnectResponse,
    HostResponseWebsocketReceiveResponse, HostResponseWebsocketReceiveWithTimeoutResponse,
    HostResponseWebsocketSendResponse,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::{MaybeTlsStream, connect_async};
use tracing::instrument::WithSubscriber;
use tracing::subscriber::NoSubscriber;
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::IoView;
use wasmtime_wasi_http::p3::bindings::http::types::ErrorCode;

type WsStream = tokio_tungstenite::WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct LiveWebSocketConnection {
    writer: Mutex<SplitSink<WsStream, tungstenite::Message>>,
    reader: Mutex<SplitStream<WsStream>>,
    /// Held for the lifetime of the connection to limit concurrent WebSocket
    /// connections per executor. Released when the connection is dropped.
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl LiveWebSocketConnection {
    fn new(ws_stream: WsStream, permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        let (writer, reader) = ws_stream.split();
        Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            _permit: permit,
        }
    }
}

#[derive(Clone, Debug)]
pub enum TerminalWebSocketError {
    ConnectionFailure(String),
    Closed(Option<SerializableWebsocketCloseInfo>),
    SessionLost,
}

impl TerminalWebSocketError {
    fn to_error(&self) -> Error {
        match self {
            Self::SessionLost => Error::SessionLost,
            Self::ConnectionFailure(reason) => Error::ConnectionFailure(reason.clone()),
            Self::Closed(close_info) => {
                Error::Closed(close_info.as_ref().map(|close_info| CloseInfo {
                    code: close_info.code,
                    reason: close_info.reason.clone(),
                }))
            }
        }
    }
}

/// A call retains this owner before yielding, independently of the guest's table slot.
#[derive(Clone)]
pub struct WebSocketConnectionEntry(Arc<WebSocketConnection>);

struct WebSocketConnection {
    state: std::sync::Mutex<WebSocketConnectionState>,
    /// What the guest asked for, with its secret stand-ins. A reconnect resolves them again.
    request: HostRequestWebsocketConnect,
}

enum WebSocketConnectionState {
    Live(Arc<LiveWebSocketConnection>),
    /// Placeholder for a connection whose live socket did not survive
    /// reconstruction; the `Mutex` is the per-handle reconnect coordination
    /// gate. Concurrent calls seeing this handle serialize on the gate, so at
    /// most one call performs the live reconnect while the others re-read the
    /// entry instead of independently acquiring pool permits.
    Replay(Arc<Mutex<()>>),
    Terminal(TerminalWebSocketError),
}

impl WebSocketConnectionEntry {
    fn new(state: WebSocketConnectionState, request: HostRequestWebsocketConnect) -> Self {
        Self(Arc::new(WebSocketConnection {
            state: std::sync::Mutex::new(state),
            request,
        }))
    }

    fn live(&self) -> anyhow::Result<Result<Arc<LiveWebSocketConnection>, Error>> {
        match &*self.0.state.lock().unwrap() {
            WebSocketConnectionState::Live(live) => Ok(Ok(live.clone())),
            WebSocketConnectionState::Terminal(error) => Ok(Err(error.to_error())),
            WebSocketConnectionState::Replay(_) => Err(inconsistent_replay_gate_error()),
        }
    }

    fn mark_terminal(&self, error: TerminalWebSocketError) {
        let mut state = self.0.state.lock().unwrap();
        // Recorded historical terminals must not revive or relabel a lost session.
        if !matches!(
            &*state,
            WebSocketConnectionState::Terminal(TerminalWebSocketError::SessionLost)
        ) {
            *state = WebSocketConnectionState::Terminal(error);
        }
    }
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

impl<Ctx: WorkerCtx> HostWebsocketConnection for DurableWorkerCtx<Ctx> {
    async fn drop(&mut self, rep: Resource<WebSocketConnectionEntry>) -> anyhow::Result<()> {
        self.observe_function_call("golem:websocket/client", "drop");
        self.as_wasi_view().table().delete(rep)?;
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWebsocketConnectionWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    async fn connect(
        accessor: &Accessor<U, Self>,
        url: String,
        headers: Option<Vec<(String, String)>>,
        reconstruction_policy: Option<ReconstructionPolicy>,
    ) -> anyhow::Result<Result<Resource<WebSocketConnectionEntry>, Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (captured, activity) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem:websocket/client", "connect");
            (
                ctx.attribution.capture(),
                ctx.tail_work_tracker().activity(),
            )
        });
        let reconstruction_policy = match reconstruction_policy {
            Some(ReconstructionPolicy::ReconnectAutomatically) => {
                SerializableWebsocketReconstructionPolicy::ReconnectAutomatically
            }
            None | Some(ReconstructionPolicy::ReportConnectionLoss) => {
                SerializableWebsocketReconstructionPolicy::ReportConnectionLoss
            }
        };
        let task_url = url;
        let task_headers = headers;
        let (send, receive) = tokio::sync::oneshot::channel();
        accessor.spawn(async move |accessor| {
            captured
                .run(async move {
                    let _activity = activity;
                    let result = async {
                        let request = HostRequestWebsocketConnect {
                            url: task_url,
                            headers: task_headers,
                            reconstruction_policy,
                            substitutions: Vec::new(),
                            refused: None,
                        };
                        let handshake = Handshake::new(&request);
                        let mut initial_request = request.clone();
                        let target = websocket_target(&request.url).ok();
                        let stand_ins = handshake
                            .as_ref()
                            .map(|handshake| handshake.stand_ins.clone())
                            .unwrap_or_default();
                        let live_request = Arc::new(std::sync::Mutex::new(None));
                        let live_request_for_start = Arc::clone(&live_request);
                        let mut call = DurableCallSession::<
                            host_functions::WebsocketClientConnect,
                            NotCancellable,
                        >::start_access_with_options_and_builder(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            move |start, mut access| {
                                Box::pin(async move {
                                    if start.is_live {
                                        match decide_with_current_revision(
                                            &mut access,
                                            target,
                                            stand_ins,
                                        )
                                        .await?
                                        {
                                            Ok(resolved) => {
                                                initial_request.substitutions =
                                                    resolved.substitutions;
                                            }
                                            Err(refused) => {
                                                initial_request.refused =
                                                    Some(error_to_serializable(&refused));
                                            }
                                        }
                                        *live_request_for_start.lock().unwrap() =
                                            Some(initial_request.clone());
                                    }
                                    Ok(initial_request)
                                })
                            },
                        )
                        .await?;
                        let recorded = if call.is_live() {
                            live_request
                                .lock()
                                .unwrap()
                                .take()
                                .expect("a live connect is decided in its initiation")
                        } else {
                            match call
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                                    let response: HostResponseWebsocketConnectResponse = response;
                                    let result = response
                                        .result
                                        .map(|()| {
                                            WebSocketConnectionState::Replay(Arc::new(Mutex::new(
                                                (),
                                            )))
                                        })
                                        .map_err(serializable_error_to_error);
                                    return Ok((result, request, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => {
                                    call = live;
                                    call.recorded_request_access(accessor, accessor.getter())
                                        .await
                                        .map_err(|error| call.trap(error))?
                                }
                            }
                        };
                        let result = 'connect: {
                            if let Some(refused) = recorded.refused {
                                break 'connect Err(serializable_error_to_error(refused));
                            }
                            let handshake = match handshake {
                                Ok(handshake) => handshake,
                                Err(error) => break 'connect Err(Error::ConnectionFailure(error)),
                            };
                            let interrupt = with_import_access(accessor, |mut access| {
                                access.get().create_interrupt_signal()
                            });
                            match wait_or_interrupt(
                                open_connection(
                                    accessor,
                                    &request.url,
                                    handshake,
                                    HandshakeSecrets::Recorded(recorded.substitutions),
                                ),
                                interrupt,
                            )
                            .await
                            {
                                Ok(Ok(opened)) => opened
                                    .map(|live| WebSocketConnectionState::Live(Arc::new(live))),
                                Ok(Err(error)) => return Err(call.trap(error)),
                                Err(interrupt) => {
                                    call.abandon_for_trap();
                                    return Err(interrupt.into());
                                }
                            }
                        };
                        let response = HostResponseWebsocketConnectResponse {
                            result: result.as_ref().map(|_| ()).map_err(error_to_serializable),
                        };
                        let (_, delivery) = call
                            .complete_access_deferred(accessor, accessor.getter(), response)
                            .await?;
                        Ok((result, request, delivery))
                    }
                    .await;
                    match send.send(result) {
                        Ok(()) | Err(Ok(_)) => Ok(()),
                        Err(Err(error)) => Err(wasmtime::Error::from_anyhow(error)),
                    }
                })
                .await
        })?;
        let (result, request, delivery) = receive.await.map_err(|_| {
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "websocket connect continuation ended without a result",
            )
        })??;
        delivery
            .deliver_at_accessor_terminal_with_result(
                accessor,
                || match result {
                    Err(error) => Ok(Err(error)),
                    Ok(entry) => with_import_access(accessor, |mut access| {
                        let ctx = access.get();
                        let resource = ctx
                            .as_wasi_view()
                            .table()
                            .push(WebSocketConnectionEntry::new(entry, request))?;
                        Ok(Ok(resource))
                    }),
                },
                Box::new(|_| {}),
            )
            .await
    }

    async fn send(
        accessor: &Accessor<U, Self>,
        self_: Resource<WebSocketConnectionEntry>,
        message: Message,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (connection, captured, activity) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem:websocket/client", "send");
            Ok::<_, anyhow::Error>((
                ctx.as_wasi_view().table().get(&self_)?.clone(),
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
                        let request = HostRequestWebsocketSend {
                            message: message_to_serializable(&message),
                        };
                        let mut call = DurableCallSession::<
                            host_functions::WebsocketClientSend,
                            NotCancellable,
                        >::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request,
                        )
                        .await?;

                        if !call.is_live() {
                            match call
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(resp, delivery) => {
                                    let resp: HostResponseWebsocketSendResponse = resp;
                                    let result = match resp.result {
                                        Ok(()) => Ok(()),
                                        Err(e) => {
                                            let error = serializable_error_to_error(e);
                                            if let Some(terminal_error) =
                                                terminal_websocket_error(&error)
                                            {
                                                connection.mark_terminal(terminal_error);
                                            }
                                            Err(error)
                                        }
                                    };
                                    return Ok((result, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => call = live,
                            }
                        }

                        match ensure_websocket_connection_live_access(accessor, &connection).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                let resp = HostResponseWebsocketSendResponse {
                                    result: Err(error_to_serializable(&error)),
                                };
                                let (_, delivery) = call
                                    .complete_access_deferred(accessor, accessor.getter(), resp)
                                    .await?;
                                return Ok((Err(error), delivery));
                            }
                            Err(err) => {
                                return Err(call.trap(err));
                            }
                        }

                        let tungstenite_msg = to_tungstenite_message(message);
                        let live_result = match write_websocket_access(
                            accessor,
                            &connection,
                            tungstenite_msg,
                            None,
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(err) => return Err(call.trap(err)),
                        };
                        let ser_result = match &live_result {
                            Ok(()) => Ok(()),
                            Err(e) => Err(error_to_serializable(e)),
                        };
                        let resp = HostResponseWebsocketSendResponse { result: ser_result };
                        let (_, delivery) = call
                            .complete_access_deferred(accessor, accessor.getter(), resp)
                            .await?;
                        if let Some(terminal_error) = live_result
                            .as_ref()
                            .err()
                            .and_then(terminal_websocket_error)
                        {
                            connection.mark_terminal(terminal_error);
                        }
                        Ok((live_result, delivery))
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
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "websocket send continuation ended without a result",
            )
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(result)
    }

    async fn close(
        accessor: &Accessor<U, Self>,
        self_: Resource<WebSocketConnectionEntry>,
        code: Option<u16>,
        reason: Option<String>,
    ) -> anyhow::Result<Result<(), Error>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (connection, captured, activity) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem:websocket/client", "close");
            Ok::<_, anyhow::Error>((
                ctx.as_wasi_view().table().get(&self_)?.clone(),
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
                        let request = HostRequestWebsocketClose {
                            code,
                            reason: reason.clone(),
                        };
                        let mut call = DurableCallSession::<
                            host_functions::WebsocketClientClose,
                            NotCancellable,
                        >::start_access_with_options(
                            accessor,
                            accessor.getter(),
                            DurableFunctionType::WriteRemote,
                            AccessClaimOptions {
                                invocation_id,
                                ..Default::default()
                            },
                            request,
                        )
                        .await?;

                        let terminal_close_error =
                            TerminalWebSocketError::Closed(Some(SerializableWebsocketCloseInfo {
                                code: code.unwrap_or(1000),
                                reason: reason
                                    .clone()
                                    .unwrap_or_else(|| "Connection closed".to_string()),
                            }));

                        if !call.is_live() {
                            match call
                                .replay_access_deferred(accessor, accessor.getter())
                                .await?
                            {
                                DeferredCallReplayOutcome::Replayed(resp, delivery) => {
                                    let resp: HostResponseWebsocketCloseResponse = resp;
                                    let result = match resp.result {
                                        Ok(()) => {
                                            connection.mark_terminal(terminal_close_error);
                                            Ok(())
                                        }
                                        Err(e) => {
                                            let error = serializable_error_to_error(e);
                                            if let Some(terminal_error) =
                                                terminal_websocket_error(&error)
                                            {
                                                connection.mark_terminal(terminal_error);
                                            }
                                            Err(error)
                                        }
                                    };
                                    return Ok((result, delivery));
                                }
                                DeferredCallReplayOutcome::Incomplete(live) => call = live,
                            }
                        }

                        match ensure_websocket_connection_live_access(accessor, &connection).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                let resp = HostResponseWebsocketCloseResponse {
                                    result: Err(error_to_serializable(&error)),
                                };
                                let (_, delivery) = call
                                    .complete_access_deferred(accessor, accessor.getter(), resp)
                                    .await?;
                                return Ok((Err(error), delivery));
                            }
                            Err(err) => {
                                return Err(call.trap(err));
                            }
                        }

                        let close_frame = tungstenite::protocol::CloseFrame {
                            code: tungstenite::protocol::frame::coding::CloseCode::from(
                                code.unwrap_or(1000),
                            ),
                            reason: reason.unwrap_or_default().into(),
                        };
                        let live_result = match write_websocket_access(
                            accessor,
                            &connection,
                            tungstenite::Message::Close(Some(close_frame)),
                            Some(terminal_close_error.clone()),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(err) => return Err(call.trap(err)),
                        };
                        let ser_result = match &live_result {
                            Ok(()) => Ok(()),
                            Err(e) => Err(error_to_serializable(e)),
                        };
                        let resp = HostResponseWebsocketCloseResponse { result: ser_result };
                        let (_, delivery) = call
                            .complete_access_deferred(accessor, accessor.getter(), resp)
                            .await?;
                        if live_result.is_ok() {
                            connection.mark_terminal(terminal_close_error);
                        } else if let Some(terminal_error) = live_result
                            .as_ref()
                            .err()
                            .and_then(terminal_websocket_error)
                        {
                            connection.mark_terminal(terminal_error);
                        }
                        Ok((live_result, delivery))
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
            golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
                "websocket close continuation ended without a result",
            )
        })??;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(result)
    }

    async fn receive(
        accessor: &Accessor<U, Self>,
        self_: Resource<WebSocketConnectionEntry>,
    ) -> anyhow::Result<Result<Message, Error>> {
        let connection = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem:websocket/client", "receive");
            ctx.as_wasi_view().table().get(&self_).cloned()
        })?;

        let mut call = DurableCallSession::<
            host_functions::WebsocketClientReceive,
            LeaveIncompleteOnDrop,
        >::start_access(
            accessor,
            accessor.getter(),
            HostRequestWebsocketReceive {},
            DurableFunctionType::WriteRemote,
        )
        .await?;

        if !call.is_live() {
            match call
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(resp, delivery) => {
                    let resp: HostResponseWebsocketReceiveResponse = resp;
                    let result = match resp.result {
                        Ok(m) => Ok(Ok(serializable_message_to_message(m))),
                        Err(e) => {
                            let error = serializable_error_to_error(e);
                            if let Some(terminal_error) = terminal_websocket_error(&error) {
                                connection.mark_terminal(terminal_error);
                            }
                            Ok(Err(error))
                        }
                    };
                    delivery.deliver_at_accessor_terminal(accessor).await?;
                    return result;
                }
                DeferredCallReplayOutcome::Incomplete(live) => call = live,
            }
        }

        match ensure_websocket_connection_live_access(accessor, &connection).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let resp = HostResponseWebsocketReceiveResponse {
                    result: Err(error_to_serializable(&error)),
                };
                call.complete_access(accessor, accessor.getter(), resp)
                    .await?;
                return Ok(Err(error));
            }
            Err(err) => {
                return Err(call.trap(err));
            }
        }

        let interrupt_signal = with_import_access(accessor, |mut access| {
            access.get().create_interrupt_signal()
        });
        let live_lookup = connection.live();

        let live_result = match live_lookup {
            Ok(Ok(live)) => {
                let mut reader = live.reader.lock().await;
                let recv_fut = read_next_user_or_close(&mut reader);
                pin_mut!(recv_fut);
                match futures::future::select(recv_fut, interrupt_signal).await {
                    Either::Left((result, _)) => result,
                    Either::Right((interrupt_kind, _)) => {
                        tracing::info!("Interrupted while waiting for WebSocket receive");
                        call.abandon_for_trap();
                        return Err(interrupt_kind.into());
                    }
                }
            }
            Ok(Err(error)) => Err(error),
            Err(err) => return Err(call.trap(err)),
        };

        let ser_result = match &live_result {
            Ok(m) => Ok(message_to_serializable(m)),
            Err(e) => Err(error_to_serializable(e)),
        };
        let resp = HostResponseWebsocketReceiveResponse { result: ser_result };
        let (_, delivery) = call
            .complete_access_deferred(accessor, accessor.getter(), resp)
            .await?;
        if let Some(terminal_error) = live_result
            .as_ref()
            .err()
            .and_then(terminal_websocket_error)
        {
            connection.mark_terminal(terminal_error);
        }
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(live_result)
    }

    async fn receive_with_timeout(
        accessor: &Accessor<U, Self>,
        self_: Resource<WebSocketConnectionEntry>,
        timeout_ms: u64,
    ) -> anyhow::Result<Result<Option<Message>, Error>> {
        let connection = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem:websocket/client", "receive-with-timeout");
            ctx.as_wasi_view().table().get(&self_).cloned()
        })?;

        let mut call = DurableCallSession::<
            host_functions::WebsocketClientReceiveWithTimeout,
            LeaveIncompleteOnDrop,
        >::start_access(
            accessor,
            accessor.getter(),
            HostRequestWebsocketReceiveWithTimeout { timeout_ms },
            DurableFunctionType::WriteRemote,
        )
        .await?;

        if !call.is_live() {
            match call
                .replay_access_deferred(accessor, accessor.getter())
                .await?
            {
                DeferredCallReplayOutcome::Replayed(resp, delivery) => {
                    let resp: HostResponseWebsocketReceiveWithTimeoutResponse = resp;
                    let result = match resp.result {
                        Ok(Some(m)) => Ok(Ok(Some(serializable_message_to_message(m)))),
                        Ok(None) => Ok(Ok(None)),
                        Err(e) => {
                            let error = serializable_error_to_error(e);
                            if let Some(terminal_error) = terminal_websocket_error(&error) {
                                connection.mark_terminal(terminal_error);
                            }
                            Ok(Err(error))
                        }
                    };
                    delivery.deliver_at_accessor_terminal(accessor).await?;
                    return result;
                }
                DeferredCallReplayOutcome::Incomplete(live) => call = live,
            }
        }

        match ensure_websocket_connection_live_access(accessor, &connection).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let resp = HostResponseWebsocketReceiveWithTimeoutResponse {
                    result: Err(error_to_serializable(&error)),
                };
                call.complete_access(accessor, accessor.getter(), resp)
                    .await?;
                return Ok(Err(error));
            }
            Err(err) => {
                return Err(call.trap(err));
            }
        }

        let interrupt_signal = with_import_access(accessor, |mut access| {
            access.get().create_interrupt_signal()
        });
        let live_lookup = connection.live();
        let live_result: Result<Option<Message>, Error> = match live_lookup {
            Ok(Ok(live)) => {
                let reader_lock = live.reader.lock();
                let mut reader = reader_lock.await;
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                pin_mut!(interrupt_signal);
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break Ok(None);
                    }
                    let next_frame = reader.next();
                    let next_frame = tokio::time::timeout(remaining, next_frame);
                    pin_mut!(next_frame);
                    match futures::future::select(next_frame, interrupt_signal.as_mut()).await {
                        Either::Left((Ok(Some(Ok(msg))), _)) => match to_user_message(msg) {
                            Ok(Some(message)) => break Ok(Some(message)),
                            Ok(None) => continue,
                            Err(err) => break Err(err),
                        },
                        Either::Left((Ok(Some(Err(e))), _)) => break Err(to_wit_error(e)),
                        Either::Left((Ok(None), _)) => {
                            break Err(Error::Closed(Some(CloseInfo {
                                code: 1000,
                                reason: "Connection closed".to_string(),
                            })));
                        }
                        Either::Left((Err(_), _)) => break Ok(None),
                        Either::Right((interrupt_kind, _)) => {
                            tracing::info!(
                                "Interrupted while waiting for WebSocket receive with timeout"
                            );
                            call.abandon_for_trap();
                            return Err(interrupt_kind.into());
                        }
                    }
                }
            }
            Ok(Err(error)) => Err(error),
            Err(err) => return Err(call.trap(err)),
        };

        let ser_result = match &live_result {
            Ok(Some(m)) => Ok(Some(message_to_serializable(m))),
            Ok(None) => Ok(None),
            Err(e) => Err(error_to_serializable(e)),
        };
        let resp = HostResponseWebsocketReceiveWithTimeoutResponse { result: ser_result };
        let (_, delivery) = call
            .complete_access_deferred(accessor, accessor.getter(), resp)
            .await?;
        if let Some(terminal_error) = live_result
            .as_ref()
            .err()
            .and_then(terminal_websocket_error)
        {
            connection.mark_terminal(terminal_error);
        }
        delivery.deliver_at_accessor_terminal(accessor).await?;
        Ok(live_result)
    }
}

/// What a call queued on a replayed websocket handle should do once it re-reads
/// the handle's entry, relative to the per-handle reconnect gate it queued on.
#[derive(Debug, Clone)]
enum ReconnectEntryAction {
    /// The entry is still the same replayed handle this call gated on: this
    /// call performs the live reconnect.
    Reconnect,
    /// The entry is a live connection another call published while this call
    /// queued: use the current entry and take no pool permit.
    UseCurrentEntry,
    /// The entry was terminally closed while this call queued: fail with the
    /// entry's terminal error.
    Fail(TerminalWebSocketError),
    /// A retained owner never changes replay incarnation, even after its guest
    /// resource is dropped. A different gate is an invariant violation.
    InconsistentReplayGate,
}

fn classify_reconnect_entry(
    entry: &WebSocketConnectionState,
    gate: &Arc<Mutex<()>>,
) -> ReconnectEntryAction {
    match entry {
        WebSocketConnectionState::Replay(entry_gate) if Arc::ptr_eq(gate, entry_gate) => {
            ReconnectEntryAction::Reconnect
        }
        WebSocketConnectionState::Live(_) => ReconnectEntryAction::UseCurrentEntry,
        WebSocketConnectionState::Terminal(error) => ReconnectEntryAction::Fail(error.clone()),
        WebSocketConnectionState::Replay(_) => ReconnectEntryAction::InconsistentReplayGate,
    }
}

fn inconsistent_replay_gate_error() -> anyhow::Error {
    golem_service_base::error::worker_executor::WorkerExecutorError::runtime(
        "websocket connection entry changed replay incarnation while its reconnect gate was held",
    )
    .into()
}

/// Races a websocket wait (coordination, pool permit or I/O) against
/// `interrupt_signal`. `Ok` carries the wait's result; `Err` carries the
/// interruption, which the caller surfaces as a trap with its original typed
/// reason.
async fn wait_or_interrupt<T>(
    wait: impl Future<Output = T>,
    interrupt_signal: impl Future<Output = InterruptKind>,
) -> Result<T, InterruptKind> {
    pin_mut!(wait, interrupt_signal);
    match futures::future::select(wait, interrupt_signal).await {
        Either::Left((result, _)) => Ok(result),
        Either::Right((interrupt_kind, _)) => {
            tracing::info!("Interrupted while waiting for a WebSocket operation");
            Err(interrupt_kind)
        }
    }
}

async fn write_websocket_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    connection: &WebSocketConnectionEntry,
    message: tungstenite::Message,
    terminal_on_success: Option<TerminalWebSocketError>,
) -> anyhow::Result<Result<(), Error>> {
    let live = match connection.live()? {
        Ok(live) => live,
        Err(error) => return Ok(Err(error)),
    };
    let mut writer = wait_or_interrupt(
        live.writer.lock(),
        with_import_access(accessor, |mut access| {
            access.get().create_interrupt_signal()
        }),
    )
    .await
    .map_err(anyhow::Error::from)?;
    // A close or receive may have made this owner terminal while the writer queued.
    let current = {
        match &*connection.0.state.lock().unwrap() {
            WebSocketConnectionState::Live(current) if Arc::ptr_eq(current, &live) => Ok(Ok(())),
            WebSocketConnectionState::Terminal(error) => Ok(Err(error.to_error())),
            _ => Err(inconsistent_replay_gate_error()),
        }
    }?;
    if let Err(error) = current {
        return Ok(Err(error));
    }
    let result = wait_or_interrupt(
        writer.send(message),
        with_import_access(accessor, |mut access| {
            access.get().create_interrupt_signal()
        }),
    )
    .await
    .map_err(anyhow::Error::from)?
    .map_err(|error| Error::SendFailure(error.to_string()));
    // Publish a successful close before releasing the writer so a queued send cannot use it.
    if result.is_ok()
        && let Some(error) = terminal_on_success
    {
        connection.mark_terminal(error);
    }
    Ok(result)
}

/// Reconnect coordination and I/O use the retained owner, never its guest's table slot.
async fn ensure_websocket_connection_live_access<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    connection: &WebSocketConnectionEntry,
) -> anyhow::Result<Result<(), Error>> {
    let gate = {
        match &*connection.0.state.lock().unwrap() {
            WebSocketConnectionState::Replay(gate) => gate.clone(),
            WebSocketConnectionState::Live(_) => return Ok(Ok(())),
            WebSocketConnectionState::Terminal(error) => return Ok(Err(error.to_error())),
        }
    };

    // At most one call at a time reconnects this handle: the gate is held from
    // here until the reconnect outcome is published, so concurrent calls queue
    // here instead of independently taking a second pool permit.
    let _gate_guard = match wait_or_interrupt(
        gate.lock(),
        with_import_access(accessor, |mut access| {
            access.get().create_interrupt_signal()
        }),
    )
    .await
    {
        Ok(guard) => guard,
        Err(interrupt_kind) => return Err(interrupt_kind.into()),
    };

    // Re-read the entry while holding the gate: a concurrent call may have
    // already reconnected this handle or completed a replayed response that
    // terminally closed it while we queued.
    let action = classify_reconnect_entry(&connection.0.state.lock().unwrap(), &gate);
    match action {
        ReconnectEntryAction::Reconnect => {}
        ReconnectEntryAction::UseCurrentEntry => return Ok(Ok(())),
        ReconnectEntryAction::Fail(error) => return Ok(Err(error.to_error())),
        ReconnectEntryAction::InconsistentReplayGate => {
            return Err(inconsistent_replay_gate_error());
        }
    }

    let info = &connection.0.request;
    if info.reconstruction_policy == SerializableWebsocketReconstructionPolicy::ReportConnectionLoss
    {
        mark_websocket_reconnect_failure_terminal(
            connection,
            &gate,
            TerminalWebSocketError::SessionLost,
        );
        return Ok(Err(Error::SessionLost));
    }

    // The read-only side-effect trap fires earlier: every caller of this helper goes through
    // `DurableCallSession::start_access` with `WriteRemote` first, which routes through
    // `DurabilityHost::begin_durable_function` — the single central read-only guard.
    let handshake = match Handshake::new(info) {
        Ok(handshake) => handshake,
        Err(err) => {
            let error = Error::ConnectionFailure(err.clone());
            mark_websocket_reconnect_failure_terminal(
                connection,
                &gate,
                TerminalWebSocketError::ConnectionFailure(err),
            );
            return Ok(Err(error));
        }
    };

    let opened = wait_or_interrupt(
        open_connection(accessor, &info.url, handshake, HandshakeSecrets::Current),
        with_import_access(accessor, |mut access| {
            access.get().create_interrupt_signal()
        }),
    )
    .await
    .map_err(anyhow::Error::from)??;
    let live = match opened {
        Ok(live) => live,
        Err(error) => {
            // A refused reconnect stays reconnectable, so the next call decides it again.
            // Replay of the recorded error leaves the handle in the same state.
            if let Some(terminal_error) = terminal_websocket_error(&error) {
                mark_websocket_reconnect_failure_terminal(connection, &gate, terminal_error);
            }
            return Ok(Err(error));
        }
    };

    let new_entry = WebSocketConnectionState::Live(Arc::new(live));
    let published = {
        let mut entry = connection.0.state.lock().unwrap();
        let action = classify_reconnect_entry(&entry, &gate);
        if matches!(action, ReconnectEntryAction::Reconnect) {
            *entry = new_entry;
        }
        action
    };
    match published {
        ReconnectEntryAction::UseCurrentEntry => return Ok(Ok(())),
        ReconnectEntryAction::Fail(error) => return Ok(Err(error.to_error())),
        ReconnectEntryAction::Reconnect => {}
        ReconnectEntryAction::InconsistentReplayGate => {
            return Err(inconsistent_replay_gate_error());
        }
    }

    Ok(Ok(()))
}

/// Failure-path terminal publication for a reconnect attempt that holds
/// `gate`: only terminally closes the handle if the entry still carries the
/// same replay incarnation this call gated on. A replayed response may have
/// terminally closed the handle, or a concurrent call may have published a
/// live connection, while this attempt awaited its handshake — those
/// publications own the entry's outcome, and this failure must not supersede
/// them. The owner lock makes the re-verification and publication atomic.
fn mark_websocket_reconnect_failure_terminal(
    connection: &WebSocketConnectionEntry,
    gate: &Arc<Mutex<()>>,
    error: TerminalWebSocketError,
) {
    let mut state = connection.0.state.lock().unwrap();
    if matches!(
        classify_reconnect_entry(&state, gate),
        ReconnectEntryAction::Reconnect
    ) {
        *state = WebSocketConnectionState::Terminal(error);
    }
}

/// The handshake request of a connect, with its secret stand-ins still in place.
struct Handshake {
    request: tungstenite::http::Request<()>,
    /// The request head that is scanned for stand-ins. It leaves out `Host`, which names a server
    /// and never carries a secret.
    head: SerializableP3HttpClientSend,
    stand_ins: HandshakeStandIns,
}

#[derive(Clone, Default)]
struct HandshakeStandIns {
    occurrences: Vec<StandInOccurrence>,
    /// Whether the guest set a `Host` that differs from the URL's. A shared front end routes by
    /// `Host`, so such a handshake can reach a server that is not the checked destination.
    foreign_host: bool,
}

impl Handshake {
    fn new(connect: &HostRequestWebsocketConnect) -> Result<Self, String> {
        use tungstenite::client::IntoClientRequest;
        use tungstenite::http::header::{HOST, HeaderName, HeaderValue};

        let mut request = connect
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| e.to_string())?;
        let host_of = |request: &tungstenite::http::Request<()>| {
            request
                .headers()
                .get(HOST)
                .map(|host| host.as_bytes().to_ascii_lowercase())
        };
        let url_host = host_of(&request);
        for (name, value) in connect.headers.iter().flatten() {
            let header_name = HeaderName::try_from(name.as_str())
                .map_err(|e| format!("invalid websocket header name {name:?}: {e}"))?;
            let header_value = HeaderValue::try_from(value.as_str())
                .map_err(|e| format!("invalid websocket header value for {name:?}: {e}"))?;
            request.headers_mut().insert(header_name, header_value);
        }

        let foreign_host = host_of(&request) != url_host;
        let mut headers: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
        for (name, value) in request.headers().iter().filter(|(name, _)| *name != HOST) {
            headers
                .entry(name.to_string())
                .or_default()
                .push(value.as_bytes().to_vec());
        }
        let head = SerializableP3HttpClientSend {
            method: SerializableHttpMethod::Get,
            scheme: None,
            authority: None,
            path_with_query: request.uri().path_and_query().map(ToString::to_string),
            headers,
            options: None,
            substitutions: Vec::new(),
        };
        let stand_ins = HandshakeStandIns {
            occurrences: scan_request_head(&head),
            foreign_host,
        };
        Ok(Self {
            request,
            head,
            stand_ins,
        })
    }
}

/// Where the secret values of a handshake come from.
enum HandshakeSecrets {
    /// A connect, live or repaired, is decided again with the revisions that its `Start`
    /// recorded.
    Recorded(Vec<SecretSubstitution>),
    /// A reconnect is decided again with the current revisions.
    Current,
}

/// Decides a handshake with the current revision of each secret.
async fn decide_with_current_revision<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    target: Option<NormalizedHttpTarget>,
    stand_ins: HandshakeStandIns,
) -> Result<Result<ResolvedRequest, Error>, WorkerExecutorError> {
    let destination = match decide_destination(access, target, &stand_ins).await? {
        Ok(destination) => destination,
        Err(refused) => return Ok(Err(refused)),
    };
    if stand_ins.occurrences.is_empty() {
        return Ok(Ok(ResolvedRequest::default()));
    }
    Ok(
        resolve_new_request(access, stand_ins.occurrences, destination)
            .await?
            .map_err(egress_error),
    )
}

/// Decides the network permission of a handshake, and that it goes to the server its URL names.
async fn decide_destination<Ctx: WorkerCtx>(
    access: &mut (impl InitiationAccess<Ctx> + ?Sized),
    target: Option<NormalizedHttpTarget>,
    stand_ins: &HandshakeStandIns,
) -> Result<Result<NormalizedHttpTarget, Error>, WorkerExecutorError> {
    let permission_denied = || Error::Other("permission denied".into());
    let Some(target) = target else {
        return Ok(Err(permission_denied()));
    };
    let has_stand_ins = !stand_ins.occurrences.is_empty();
    let decision = authorize_live_permissions_at_serialized_initiation(
        access,
        std::slice::from_ref(&target.permission),
    )
    .await?;
    Ok(match decision {
        Err(_) if has_stand_ins => Err(Error::EgressAuth(EgressAuthKind::Network.into())),
        Err(_) => Err(permission_denied()),
        Ok(_) if has_stand_ins && stand_ins.foreign_host => {
            Err(Error::EgressAuth(EgressAuthKind::Destination.into()))
        }
        Ok(_) => Ok(target),
    })
}

fn egress_error(error: SerializableHttpErrorCode) -> Error {
    match (EgressAuthKind::from_http_error(&error), error) {
        (Some(kind), _) => Error::EgressAuth(kind.into()),
        (None, SerializableHttpErrorCode::InternalError(Some(reason))) => {
            Error::ConnectionFailure(reason)
        }
        (None, error) => Error::ConnectionFailure(format!("{error:?}")),
    }
}

/// Opens the physical connection of a connect or reconnect: takes a pool permit, decides the
/// handshake, substitutes the stand-ins and performs the handshake once. The decision follows
/// the permit, because the authority can end while the handshake waits for it. Dropping the
/// future at any point leaves no connection behind.
async fn open_connection<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    url: &str,
    handshake: Handshake,
    secrets: HandshakeSecrets,
) -> anyhow::Result<Result<LiveWebSocketConnection, Error>> {
    let pool = with_import_access(accessor, |mut access| {
        access.get().websocket_connection_pool.clone()
    });
    let permit = pool.acquire().await?;

    let Handshake {
        mut request,
        mut head,
        stand_ins,
    } = handshake;
    let target = websocket_target(url).ok();
    let mut context = AccessorContext::new(accessor, accessor.getter());
    let mut access = InlineInitiationAccess::new(&mut context);
    let decision = match secrets {
        HandshakeSecrets::Current => decide_with_current_revision(&mut access, target, stand_ins)
            .await?
            .map(|resolved| resolved.values),
        HandshakeSecrets::Recorded(substitutions) => {
            match decide_destination(&mut access, target, &stand_ins).await? {
                Ok(destination) => {
                    head.substitutions = substitutions;
                    recheck_recorded_request(accessor, accessor.getter(), &head, Ok(destination))
                        .await?
                        .map_err(egress_error)
                }
                Err(refused) => Err(refused),
            }
        }
    };
    let mut values = match decision {
        Ok(values) => values,
        Err(refused) => return Ok(Err(refused)),
    };
    if let Err(invalid) = values.substitute_head(&mut request) {
        let reason = match invalid.error_code() {
            ErrorCode::InternalError(Some(reason)) => reason,
            error => error.to_string(),
        };
        return Ok(Err(Error::ConnectionFailure(reason)));
    }
    Ok(match perform_handshake(request).await {
        Ok(stream) => Ok(LiveWebSocketConnection::new(stream, permit)),
        Err(error) => Err(Error::ConnectionFailure(error.to_string())),
    })
}

/// Performs a handshake whose request can hold secret values. `tungstenite` logs the whole
/// request at TRACE, sensitive headers included, so nothing is logged while it runs.
async fn perform_handshake(
    request: tungstenite::http::Request<()>,
) -> Result<WsStream, tungstenite::Error> {
    let (stream, _) = connect_async(request)
        .with_subscriber(NoSubscriber::default())
        .await?;
    Ok(stream)
}

fn to_tungstenite_message(message: Message) -> tungstenite::Message {
    match message {
        Message::Text(text) => tungstenite::Message::Text(text.into()),
        Message::Binary(data) => tungstenite::Message::Binary(data.into()),
    }
}

fn to_user_message(msg: tungstenite::Message) -> Result<Option<Message>, Error> {
    match msg {
        tungstenite::Message::Text(text) => Ok(Some(Message::Text(text.as_str().to_owned()))),
        tungstenite::Message::Binary(data) => Ok(Some(Message::Binary(data.as_ref().to_vec()))),
        tungstenite::Message::Close(frame) => {
            let (code, reason) = match frame {
                Some(frame) => (frame.code.into(), frame.reason.to_string()),
                None => (1000u16, "Connection closed".to_string()),
            };
            Err(Error::Closed(Some(CloseInfo { code, reason })))
        }
        tungstenite::Message::Ping(_)
        | tungstenite::Message::Pong(_)
        | tungstenite::Message::Frame(_) => Ok(None),
    }
}

async fn read_next_user_or_close(stream: &mut SplitStream<WsStream>) -> Result<Message, Error> {
    loop {
        match stream.next().await {
            Some(Ok(msg)) => match to_user_message(msg) {
                Ok(Some(message)) => return Ok(message),
                Ok(None) => continue,
                Err(err) => return Err(err),
            },
            Some(Err(e)) => return Err(to_wit_error(e)),
            None => {
                return Err(Error::Closed(Some(CloseInfo {
                    code: 1000,
                    reason: "Connection closed".to_string(),
                })));
            }
        }
    }
}

fn terminal_websocket_error(error: &Error) -> Option<TerminalWebSocketError> {
    match error {
        Error::SessionLost => Some(TerminalWebSocketError::SessionLost),
        Error::ConnectionFailure(reason) => {
            Some(TerminalWebSocketError::ConnectionFailure(reason.clone()))
        }
        Error::Closed(close_info) => Some(TerminalWebSocketError::Closed(close_info.as_ref().map(
            |close_info| SerializableWebsocketCloseInfo {
                code: close_info.code,
                reason: close_info.reason.clone(),
            },
        ))),
        _ => None,
    }
}

fn to_wit_error(e: tungstenite::error::Error) -> Error {
    match e {
        tungstenite::error::Error::ConnectionClosed => Error::Closed(Some(CloseInfo {
            code: 1000,
            reason: "Connection closed normally".to_string(),
        })),
        tungstenite::error::Error::AlreadyClosed => Error::Closed(Some(CloseInfo {
            code: 1000,
            reason: "Connection already closed".to_string(),
        })),
        tungstenite::error::Error::Protocol(p) => Error::ProtocolError(p.to_string()),
        other => Error::ReceiveFailure(other.to_string()),
    }
}

fn message_to_serializable(message: &Message) -> SerializableWebsocketMessage {
    match message {
        Message::Text(text) => SerializableWebsocketMessage::Text(text.clone()),
        Message::Binary(data) => SerializableWebsocketMessage::Binary(data.clone()),
    }
}

fn serializable_message_to_message(m: SerializableWebsocketMessage) -> Message {
    match m {
        SerializableWebsocketMessage::Text(text) => Message::Text(text),
        SerializableWebsocketMessage::Binary(data) => Message::Binary(data),
    }
}

fn error_to_serializable(e: &Error) -> SerializableWebsocketError {
    match e {
        Error::ConnectionFailure(s) => SerializableWebsocketError::ConnectionFailure(s.clone()),
        Error::SendFailure(s) => SerializableWebsocketError::SendFailure(s.clone()),
        Error::ReceiveFailure(s) => SerializableWebsocketError::ReceiveFailure(s.clone()),
        Error::ProtocolError(s) => SerializableWebsocketError::ProtocolError(s.clone()),
        Error::Closed(c) => SerializableWebsocketError::Closed(c.as_ref().map(|ci| {
            SerializableWebsocketCloseInfo {
                code: ci.code,
                reason: ci.reason.clone(),
            }
        })),
        Error::Other(s) => SerializableWebsocketError::Other(s.clone()),
        Error::SessionLost => SerializableWebsocketError::SessionLost,
        Error::EgressAuth(kind) => SerializableWebsocketError::EgressAuth((*kind).into()),
    }
}

fn serializable_error_to_error(e: SerializableWebsocketError) -> Error {
    match e {
        SerializableWebsocketError::ConnectionFailure(s) => Error::ConnectionFailure(s),
        SerializableWebsocketError::SendFailure(s) => Error::SendFailure(s),
        SerializableWebsocketError::ReceiveFailure(s) => Error::ReceiveFailure(s),
        SerializableWebsocketError::ProtocolError(s) => Error::ProtocolError(s),
        SerializableWebsocketError::Closed(c) => Error::Closed(c.map(|ci| CloseInfo {
            code: ci.code,
            reason: ci.reason,
        })),
        SerializableWebsocketError::Other(s) => Error::Other(s),
        SerializableWebsocketError::SessionLost => Error::SessionLost,
        SerializableWebsocketError::EgressAuth(kind) => Error::EgressAuth(kind.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::websocket::WebSocketConnectionPool;
    use std::io::Write;
    use test_r::{test, timeout};
    use tokio::net::TcpListener;
    use tracing_subscriber::util::SubscriberInitExt;

    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLog {
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
        }
    }

    #[test]
    #[timeout("30s")]
    async fn a_handshake_never_logs_its_request() {
        const SECRET: &str = "v-handshake-secret";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _peer = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio_tungstenite::accept_async(stream).await.unwrap();
                }
            }
            .with_subscriber(NoSubscriber::default()),
        ));
        let request = || {
            let mut request = Handshake::new(&HostRequestWebsocketConnect {
                url: format!("ws://{address}/?key={SECRET}"),
                headers: Some(vec![("authorization".into(), SECRET.into())]),
                reconstruction_policy:
                    SerializableWebsocketReconstructionPolicy::ReportConnectionLoss,
                substitutions: Vec::new(),
                refused: None,
            })
            .unwrap()
            .request;
            let credential = request.headers_mut().get_mut("authorization");
            credential.unwrap().set_sensitive(true);
            request
        };
        let log = CapturedLog::default();
        let writer = log.clone();
        // `set_default` also routes the `log` records of `tungstenite` to this subscriber.
        let _guard = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish()
            .set_default();

        connect_async(request()).await.unwrap();
        assert!(
            log.take().contains(SECRET),
            "an unguarded handshake logs its request, so this test can see a leak"
        );

        perform_handshake(request()).await.unwrap();
        let logged = log.take();
        assert!(!logged.contains(SECRET), "{logged}");
    }

    #[test]
    fn egress_auth_websocket_is_a_typed_guest_and_oplog_error() {
        use crate::preview2::golem::secrets::types::EgressAuthKind as WitKind;
        use golem_common::model::oplog::payload::egress_auth::EgressAuthKind;

        let error = error_to_serializable(&Error::EgressAuth(WitKind::ConsentPending));
        assert_eq!(
            error,
            SerializableWebsocketError::EgressAuth(EgressAuthKind::ConsentPending)
        );
        let bytes = golem_common::serialization::serialize(&error).unwrap();
        let decoded = golem_common::serialization::deserialize(&bytes).unwrap();
        assert!(matches!(
            serializable_error_to_error(decoded),
            Error::EgressAuth(WitKind::ConsentPending)
        ));
    }

    #[test]
    #[timeout("10s")]
    async fn occupied_pool_observes_preexisting_deadline_or_entity_cancellation() {
        use golem_common::model::InterruptKind;
        use golem_common::model::Timestamp;
        use tokio_util::sync::CancellationToken;

        let pool = WebSocketConnectionPool::new(1);
        let held = pool.acquire().await.unwrap();
        let deadline = std::future::ready(InterruptKind::Interrupt(Timestamp::now_utc()));
        assert!(matches!(
            wait_or_interrupt(pool.acquire(), deadline).await,
            Err(InterruptKind::Interrupt(_))
        ));

        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(matches!(
            wait_or_interrupt(pool.acquire(), async move {
                cancellation.cancelled().await;
                InterruptKind::Interrupt(Timestamp::now_utc())
            })
            .await,
            Err(InterruptKind::Interrupt(_))
        ));
        drop(held);
        assert!(
            wait_or_interrupt(pool.acquire(), std::future::pending())
                .await
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn permission_denial_uses_the_existing_other_error_case() {
        let denied = Error::Other("permission denied".to_string());

        assert!(matches!(
            serializable_error_to_error(error_to_serializable(&denied)),
            Error::Other(message) if message == "permission denied"
        ));
    }

    #[test]
    fn replay_entry_with_the_same_gate_reconnects() {
        let gate = Arc::new(Mutex::new(()));
        let entry = WebSocketConnectionState::Replay(gate.clone());

        assert!(matches!(
            classify_reconnect_entry(&entry, &gate),
            ReconnectEntryAction::Reconnect
        ));
    }

    #[test]
    fn replay_entry_with_a_different_gate_is_an_inconsistent_replay_gate() {
        // Retained work keeps its owner even when the guest drops the table entry.
        let queued_gate = Arc::new(Mutex::new(()));
        let entry = WebSocketConnectionState::Replay(Arc::new(Mutex::new(())));

        assert!(matches!(
            classify_reconnect_entry(&entry, &queued_gate),
            ReconnectEntryAction::InconsistentReplayGate
        ));
    }

    #[test]
    fn terminal_entry_fails_with_the_terminal_error() {
        // A call queued on the gate fails with the terminal error another
        // call published while it queued. (`Live` is exercised by the
        // integration follower path: constructing a `LiveWebSocketConnection`
        // requires a real websocket stream.)
        let gate = Arc::new(Mutex::new(()));
        let entry = WebSocketConnectionState::Terminal(TerminalWebSocketError::ConnectionFailure(
            "peer refused".to_string(),
        ));

        match classify_reconnect_entry(&entry, &gate) {
            ReconnectEntryAction::Fail(TerminalWebSocketError::ConnectionFailure(reason)) => {
                assert_eq!(reason, "peer refused");
            }
            other => panic!("expected Fail(ConnectionFailure), got {other:?}"),
        }
    }
}
