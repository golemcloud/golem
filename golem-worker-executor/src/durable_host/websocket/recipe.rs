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
//! its `Start`. The first use of the placeholder follows the connect's reconstruction policy: it
//! reports the session as lost, or it reconnects with the substitutions recorded at that
//! `Start`. The recipe recreates an open connection, live or a placeholder, as that placeholder.
//! A connection that a recorded failure or close ended is terminal; replay marks it terminal
//! from the recorded error, and the recipe keeps that error.
//!
//! A `receive` of the guest can wait on the connection at the capture. It runs again from the image
//! on the placeholder, so it ends as in a full replay: with the loss of the session, or with a
//! message of the new connection. Any other call that holds the connection declines the capture.

use super::client::{
    ConnectRequest, TerminalWebSocketError, WebSocketConnectionEntry, WebSocketConnectionState,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::codec::Decline;
use crate::durable_host::runtime_image::recipes::{
    CaptureScope, RECORD_ALLOWANCE, Recipe, Recorded, declined, decode, delete,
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

/// The bytes that the record of `entry` copies.
fn copied_bytes(entry: &WebSocketConnectionEntry) -> Result<usize, Decline> {
    let state = match &*entry.0.state.lock().map_err(declined)? {
        WebSocketConnectionState::Terminal(error) => match error {
            TerminalWebSocketError::ConnectionFailure(reason) => reason.len(),
            TerminalWebSocketError::Closed(close_info) => {
                close_info.as_ref().map_or(0, |info| info.reason.len())
            }
            TerminalWebSocketError::SessionLost => 0,
        },
        WebSocketConnectionState::Live(_) | WebSocketConnectionState::Replay(_) => 0,
    };
    let request = entry.0.request.lock().map_err(declined)?;
    let headers: usize = request
        .request
        .headers
        .iter()
        .flatten()
        .map(|(name, value)| size_of::<(String, String)>() + name.len() + value.len())
        .sum();
    Ok(state + request.request.url.len() + headers)
}

struct WebSocketRecipe;

impl<Ctx: WorkerCtx> Recipe<Ctx> for WebSocketRecipe {
    fn name(&self) -> &'static str {
        "golem:websocket/client.websocket-connection"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::host::<WebSocketConnectionEntry>()
    }

    fn record_bound(&self, ctx: &DurableWorkerCtx<Ctx>, rep: u32) -> Result<u64, Decline> {
        let table = ctx.table.lock().map_err(declined)?;
        let entry = table
            .get(&Resource::<WebSocketConnectionEntry>::new_borrow(rep))
            .map_err(declined)?;
        // The record holds one copy of the data, and its payload a second.
        Ok(RECORD_ALLOWANCE + 2 * copied_bytes(entry)? as u64)
    }

    fn record<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let mut scope = CaptureScope::new([rep]);
            self.record_among(ctx, rep, &mut scope).await
        })
    }

    fn record_among<'a>(
        &'a self,
        ctx: &'a mut DurableWorkerCtx<Ctx>,
        rep: u32,
        scope: &'a mut CaptureScope,
    ) -> BoxFuture<'a, Result<Recorded, Decline>> {
        Box::pin(async move {
            let entry = ctx
                .table()
                .get(&Resource::<WebSocketConnectionEntry>::new_borrow(rep))
                .map_err(declined)?;
            // Each call keeps one owner of the connection while it runs. An owner that no waiting
            // call of the guest accounts for is a call that the guest dropped and that still runs.
            // A waiting call that is no `receive` is refused with the calls that cannot run again.
            if Arc::strong_count(&entry.0) != 1 + scope.waiting_calls(rep) {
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
    ) -> BoxFuture<'a, Result<u32, String>> {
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
            let request = ConnectRequest {
                request: HostRequestWebsocketConnect {
                    url: record.url,
                    headers: record.headers,
                    reconstruction_policy: record.reconstruction_policy,
                    substitutions: Vec::new(),
                },
                recorded_start: Some(record.connect_start),
                connect_start: record.connect_start,
            };
            ctx.table()
                .push_resource(WebSocketConnectionEntry::new(state, request))
                .map(|entry| entry.rep())
                .map_err(|error| error.to_string())
        })
    }

    fn discard(&self, ctx: &mut DurableWorkerCtx<Ctx>, rep: u32) -> Result<(), String> {
        delete::<Ctx, WebSocketConnectionEntry>(ctx, rep).map(drop)
    }
}

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(WebSocketRecipe));
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn the_copied_bytes_count_the_request_and_the_text_of_the_terminal_error() {
        const DATA: usize = 100_000;
        const HEADERS: usize = 1000;
        let long = || "x".repeat(DATA);
        for state in [
            TerminalWebSocketError::ConnectionFailure(long()),
            TerminalWebSocketError::Closed(Some(SerializableWebsocketCloseInfo {
                code: 1000,
                reason: long(),
            })),
        ] {
            let request = ConnectRequest {
                request: HostRequestWebsocketConnect {
                    url: long(),
                    headers: Some(vec![(String::new(), String::new()); HEADERS]),
                    reconstruction_policy:
                        SerializableWebsocketReconstructionPolicy::ReportConnectionLoss,
                    substitutions: Vec::new(),
                },
                recorded_start: None,
                connect_start: OplogIndex::from_u64(2),
            };
            let entry =
                WebSocketConnectionEntry::new(WebSocketConnectionState::Terminal(state), request);
            let room = HEADERS * size_of::<(String, String)>();
            assert!(copied_bytes(&entry).unwrap() >= 2 * DATA + room);
        }
    }
}
