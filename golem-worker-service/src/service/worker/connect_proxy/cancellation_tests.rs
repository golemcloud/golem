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

use super::proxy_worker_connection;
use futures::{Sink, StreamExt};
use golem_api_grpc::proto::golem::worker::{LogEvent, StdOutLog, log_event};
use golem_common::model::AgentId;
use golem_service_support::tracing::TraceOrigin;
use poem::web::websocket::{CloseCode, Message};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use test_r::{test, timeout};
use tokio_util::sync::CancellationToken;

/// A client that never reads: it takes a frame only when `accepts_frames` is set, and no flush
/// or close ever completes.
struct StalledClient {
    accepts_frames: bool,
    sent: Arc<Mutex<Vec<Message>>>,
}

impl Sink<Message> for StalledClient {
    type Error = std::io::Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.accepts_frames {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> std::io::Result<()> {
        self.sent.lock().unwrap().push(message);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

fn stdout_event() -> Result<LogEvent, tonic::Status> {
    Ok(LogEvent {
        event: Some(log_event::Event::Stdout(StdOutLog {
            message: "output".to_string(),
            timestamp: Some(prost_types::Timestamp::default()),
            invocation_id: None,
        })),
    })
}

/// Starts a proxy for a client that never reads and never sends, and checks that it serves
/// until `cancel` fires and then stops at once. Returns the frames that the client took.
async fn stops_only_when_cancelled(
    accepts_frames: bool,
    worker_events: Vec<Result<LogEvent, tonic::Status>>,
) -> Vec<Message> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let cancel = CancellationToken::new();
    let proxy = tokio::spawn(proxy_worker_connection(
        AgentId::from_parts(7, 1),
        TraceOrigin::none(),
        cancel.clone(),
        futures::stream::iter(worker_events).chain(futures::stream::pending()),
        StalledClient {
            accepts_frames,
            sent: sent.clone(),
        },
        futures::stream::pending(),
        Duration::from_secs(3600),
        Duration::ZERO,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !proxy.is_finished(),
        "the proxy serves until it is cancelled"
    );

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), proxy)
        .await
        .expect("a cancelled proxy must stop although the client does not read")
        .unwrap()
        .unwrap();
    let sent = sent.lock().unwrap();
    sent.clone()
}

#[test]
#[timeout("10s")]
async fn cancellation_stops_a_proxy_blocked_on_a_client_that_takes_no_frame() {
    let sent = stops_only_when_cancelled(false, vec![stdout_event()]).await;
    assert!(sent.is_empty());
}

#[test]
#[timeout("10s")]
async fn cancellation_stops_a_proxy_whose_close_handshake_never_completes() {
    let sent = stops_only_when_cancelled(true, vec![]).await;
    assert!(
        matches!(
            sent.as_slice(),
            [Message::Close(Some((CloseCode::Policy, _)))]
        ),
        "the proxy tells the client why it closes, got {sent:?}"
    );
}
