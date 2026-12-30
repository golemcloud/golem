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

//! The recipe of the websocket connections.
//!
//! Replay of a connect pushes a placeholder without a socket that keeps the connect request and
//! its recorded `Start`. The first use of the placeholder follows the connect's reconstruction
//! policy: it reports the session as lost, or it reconnects with the substitutions recorded at
//! that `Start`. The recipe records the index of the connect's `Start` and recreates an open
//! connection, live or a placeholder, as that placeholder, with the `Start` read back from the
//! oplog.
//! A connection that a recorded failure or close ended is terminal; replay marks it terminal
//! from the recorded error, and the recipe keeps that error.

use super::client::{
    ConnectRequest, TerminalWebSocketError, WebSocketConnectionEntry, WebSocketConnectionState,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::RecordedRequest;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::read_recorded_entry;
use crate::durable_host::runtime_image::recipes::{
    CaptureScope, Copies, Recipe, Recorded, RecreateError, declined, decode, delete,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::workerctx::WorkerCtx;
use desert_rust::BinaryCodec;
use futures::future::BoxFuture;
use golem_common::model::oplog::payload::types::{
    SerializableWebsocketCloseInfo, SerializableWebsocketReconstructionPolicy,
};
use golem_common::model::oplog::{HostRequestWebsocketConnect, OplogIndex};
use std::sync::Arc;
use tokio::sync::Mutex;
use wasmtime::component::{Resource, ResourceType};

#[derive(BinaryCodec)]
struct WebSocketRecord {
    url: String,
    headers: Option<Vec<(String, String)>>,
    reconstruction_policy: SerializableWebsocketReconstructionPolicy,
    connect_start: OplogIndex,
    state: WebSocketStateRecord,
}

#[derive(BinaryCodec)]
enum WebSocketStateRecord {
    Open,
    ConnectionFailure(String),
    Closed(Option<SerializableWebsocketCloseInfo>),
    SessionLost,
}

struct WebSocketRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for WebSocketRecipe {
    fn name(&self) -> &'static str {
        "golem:websocket/client.websocket-connection"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<WebSocketConnectionEntry>()
    }

    fn record_bound(
        &self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        rep: u32,
        _scope: &CaptureScope,
    ) -> Result<u64, Decline> {
        let entry = ctx
            .table()
            .get(&Resource::<WebSocketConnectionEntry>::new_borrow(rep))
            .map_err(declined)?;
        let terminal = match &*entry.0.state.lock().map_err(declined)? {
            WebSocketConnectionState::Terminal(TerminalWebSocketError::ConnectionFailure(
                reason,
            )) => Copies::bytes(reason.len()),
            WebSocketConnectionState::Terminal(TerminalWebSocketError::Closed(close_info)) => {
                Copies::tree(close_info)?
            }
            _ => Copies::default(),
        };
        let request = entry.0.request.lock().map_err(declined)?;
        let headers = request.request.headers.as_deref().unwrap_or_default();
        (terminal
            + Copies::bytes(
                request.request.url.len()
                    + headers
                        .iter()
                        .map(|(name, value)| name.len() + value.len())
                        .sum::<usize>(),
            )
            + Copies::slots::<(String, String)>(headers.len()))
        .bound()
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let entry = ctx
                .table()
                .get(&Resource::<WebSocketConnectionEntry>::new_borrow(rep))
                .map_err(declined)?;
            // A call keeps its own owner of the connection while it runs.
            if Arc::strong_count(&entry.0) > 1 {
                return Err(Decline("a websocket call is in flight".to_string()));
            }
            let state = match &*entry.0.state.lock().map_err(declined)? {
                WebSocketConnectionState::Terminal(error) => match error {
                    TerminalWebSocketError::ConnectionFailure(reason) => {
                        WebSocketStateRecord::ConnectionFailure(reason.clone())
                    }
                    TerminalWebSocketError::Closed(close_info) => {
                        WebSocketStateRecord::Closed(close_info.clone())
                    }
                    TerminalWebSocketError::SessionLost => WebSocketStateRecord::SessionLost,
                },
                WebSocketConnectionState::Replay(gate) if gate.try_lock().is_err() => {
                    return Err(Decline("a websocket reconnect is in progress".to_string()));
                }
                WebSocketConnectionState::Live(_) | WebSocketConnectionState::Replay(_) => {
                    WebSocketStateRecord::Open
                }
            };
            let request = entry.0.request.lock().map_err(declined)?;
            Recorded::new(&WebSocketRecord {
                url: request.request.url.clone(),
                headers: request.request.headers.clone(),
                reconstruction_policy: request.request.reconstruction_policy,
                connect_start: request.connect_start,
                state,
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
            let record = decode::<WebSocketRecord>(payload)?;
            let state = match record.state {
                WebSocketStateRecord::Open => {
                    WebSocketConnectionState::Replay(Arc::new(Mutex::new(())))
                }
                WebSocketStateRecord::ConnectionFailure(reason) => {
                    WebSocketConnectionState::Terminal(TerminalWebSocketError::ConnectionFailure(
                        reason,
                    ))
                }
                WebSocketStateRecord::Closed(close_info) => {
                    WebSocketConnectionState::Terminal(TerminalWebSocketError::Closed(close_info))
                }
                WebSocketStateRecord::SessionLost => {
                    WebSocketConnectionState::Terminal(TerminalWebSocketError::SessionLost)
                }
            };
            let oplog = ctx.state.oplog.clone();
            let start = read_recorded_entry(&*oplog, record.connect_start).await?;
            let request = ConnectRequest {
                request: HostRequestWebsocketConnect {
                    url: record.url,
                    headers: record.headers,
                    reconstruction_policy: record.reconstruction_policy,
                    substitutions: Vec::new(),
                },
                recorded_start: Some(RecordedRequest::restored(record.connect_start, start)),
                connect_start: record.connect_start,
            };
            ctx.table()
                .push_resource(WebSocketConnectionEntry::new(state, request))
                .map(|entry| entry.rep())
                .map_err(|error| error.to_string().into())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, WebSocketConnectionEntry>(ctx, rep).map(drop)
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(WebSocketRecipe));
}
