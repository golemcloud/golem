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

use super::*;
use async_trait::async_trait;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use test_r::test;
use tokio::sync::Semaphore;

const WAIT: Duration = Duration::from_secs(5);
const TTL: Duration = Duration::from_secs(60);
const OPEN_GATE: u32 = 1000;

struct Handler {
    gate: Semaphore,
    fail_next: AtomicBool,
    applied: Mutex<Vec<String>>,
}

#[async_trait]
impl RegistryInvalidationHandler for Handler {
    async fn on_event(&self, event: RegistryInvalidationEvent) -> anyhow::Result<()> {
        self.gate.acquire().await.unwrap().forget();
        if self.fail_next.swap(false, Ordering::SeqCst) {
            anyhow::bail!("cache update failed");
        }
        self.applied
            .lock()
            .unwrap()
            .push(format!("event {}", event.event_id()));
        Ok(())
    }

    async fn on_reload(&self, through_event_id: u64) -> anyhow::Result<()> {
        self.applied
            .lock()
            .unwrap()
            .push(format!("reload {through_event_id}"));
        Ok(())
    }
}

type Frames = mpsc::UnboundedSender<Result<RegistrySubscriptionResponse, RegistryServiceError>>;

struct Harness {
    freshness: Arc<RegistryFreshness>,
    handler: Arc<Handler>,
    requests: mpsc::UnboundedReceiver<RegistrySubscriptionRequest>,
    connections: mpsc::UnboundedReceiver<Frames>,
    /// The frames that the loop read, over all connections.
    received: Arc<AtomicUsize>,
    _shutdown: tokio_util::sync::DropGuard,
}

impl Harness {
    fn start() -> Self {
        let freshness = Arc::new(RegistryFreshness::new());
        let handler = Arc::new(Handler {
            gate: Semaphore::new(OPEN_GATE as usize),
            fail_next: AtomicBool::new(false),
            applied: Mutex::new(Vec::new()),
        });
        let (request_sender, requests) = mpsc::unbounded_channel();
        let (connection_sender, connections) = mpsc::unbounded_channel();
        let received = Arc::new(AtomicUsize::new(0));
        let shutdown = CancellationToken::new();
        let config = RegistryInvalidationEventSubscriberConfig {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(10),
        };
        tokio::spawn({
            let freshness = freshness.clone();
            let handler = handler.clone();
            let shutdown = shutdown.clone();
            let received = received.clone();
            async move {
                run_registry_subscription(
                    "test",
                    &config,
                    Some(shutdown),
                    freshness,
                    handler,
                    move |mut stream: RegistrySubscriptionRequests| {
                        let request_sender = request_sender.clone();
                        let received = received.clone();
                        let (frames, receiver) = mpsc::unbounded_channel();
                        let _ = connection_sender.send(frames);
                        tokio::spawn(async move {
                            while let Some(request) = stream.next().await {
                                let _ = request_sender.send(request);
                            }
                        });
                        async move {
                            Ok(Box::pin(
                                tokio_stream::wrappers::UnboundedReceiverStream::new(receiver)
                                    .inspect(move |_| {
                                        received.fetch_add(1, Ordering::SeqCst);
                                    }),
                            )
                                as RegistrySubscriptionResponses)
                        }
                    },
                )
                .await
            }
        });
        Self {
            freshness,
            handler,
            requests,
            connections,
            received,
            _shutdown: shutdown.drop_guard(),
        }
    }

    async fn connection(&mut self) -> Frames {
        tokio::time::timeout(WAIT, self.connections.recv())
            .await
            .expect("no connection")
            .unwrap()
    }

    async fn request(&mut self) -> RegistrySubscriptionRequest {
        tokio::time::timeout(WAIT, self.requests.recv())
            .await
            .expect("no request")
            .unwrap()
    }

    async fn no_request(&mut self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), self.requests.recv())
                .await
                .is_err()
        );
    }

    /// Opens a connection at event 0 and obtains a lease through it.
    async fn fresh_at_zero(&mut self) -> Frames {
        self.fresh_at_zero_with_ttl(TTL).await
    }

    async fn fresh_at_zero_with_ttl(&mut self, ttl: Duration) -> Frames {
        let frames = self.connection().await;
        assert_eq!(
            self.request().await,
            RegistrySubscriptionRequest::Open {
                last_applied_event_id: None
            }
        );
        frames.send(Ok(reload(0))).unwrap();
        frames.send(Ok(heartbeat(0, 0))).unwrap();
        let renewal_id = self.renewal(0).await;
        frames.send(Ok(granted(renewal_id, 0, ttl))).unwrap();
        self.until(|harness| harness.freshness.is_current()).await;
        // The reload and the heartbeat can each send a renewal.
        while let Ok(Some(_)) =
            tokio::time::timeout(Duration::from_millis(50), self.requests.recv()).await
        {}
        frames
    }

    async fn renewal(&mut self, applied: u64) -> u64 {
        match self.request().await {
            RegistrySubscriptionRequest::Renew {
                renewal_id,
                applied_event_id,
            } if applied_event_id == applied => renewal_id,
            other => panic!("expected a renewal through {applied}, got {other:?}"),
        }
    }

    async fn until(&self, condition: impl Fn(&Self) -> bool) {
        tokio::time::timeout(WAIT, async {
            while !condition(self) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition not reached");
    }
}

fn event(event_id: u64) -> RegistrySubscriptionResponse {
    RegistrySubscriptionResponse::Event(RegistryInvalidationEvent::CardDeclarationsChanged {
        event_id,
    })
}

fn heartbeat(committed: u64, fence: u64) -> RegistrySubscriptionResponse {
    RegistrySubscriptionResponse::Heartbeat {
        committed_event_id: committed,
        pending_fence_event_id: fence,
    }
}

fn granted(renewal_id: u64, through: u64, ttl: Duration) -> RegistrySubscriptionResponse {
    RegistrySubscriptionResponse::LeaseGranted {
        renewal_id,
        through_event_id: through,
        ttl,
    }
}

fn reload(committed: u64) -> RegistrySubscriptionResponse {
    RegistrySubscriptionResponse::ReloadRequired {
        committed_event_id: committed,
    }
}

#[test]
async fn a_start_without_a_cursor_reloads_before_the_first_lease() {
    let mut harness = Harness::start();
    let frames = harness.connection().await;
    harness.request().await;
    frames.send(Ok(reload(7))).unwrap();
    frames.send(Ok(heartbeat(7, 7))).unwrap();
    let renewal_id = harness.renewal(7).await;
    assert!(!harness.freshness.is_current());
    frames.send(Ok(granted(renewal_id, 7, TTL))).unwrap();
    harness.until(|h| h.freshness.is_current()).await;
    assert_eq!(*harness.handler.applied.lock().unwrap(), vec!["reload 7"]);
}

#[test]
async fn a_removal_closes_the_gate_while_the_handler_still_applies_it() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;
    harness
        .handler
        .gate
        .acquire_many(OPEN_GATE)
        .await
        .unwrap()
        .forget();

    frames.send(Ok(event(1))).unwrap();
    frames.send(Ok(heartbeat(1, 1))).unwrap();
    harness.until(|h| !h.freshness.is_current()).await;
    harness.no_request().await;

    harness.handler.gate.add_permits(1);
    let renewal_id = harness.renewal(1).await;
    frames.send(Ok(granted(renewal_id, 1, TTL))).unwrap();
    harness.until(|h| h.freshness.is_current()).await;
}

#[test]
async fn an_event_that_removes_nothing_keeps_the_gate_open_while_it_is_applied() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;
    harness
        .handler
        .gate
        .acquire_many(OPEN_GATE)
        .await
        .unwrap()
        .forget();

    frames.send(Ok(event(1))).unwrap();
    frames.send(Ok(heartbeat(1, 0))).unwrap();
    harness.no_request().await;
    assert!(harness.freshness.is_current());
}

#[test]
async fn a_lease_counts_from_the_renewal_send() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;
    harness.freshness.close();

    frames.send(Ok(heartbeat(0, 0))).unwrap();
    let renewal_id = harness.renewal(0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    frames
        .send(Ok(granted(renewal_id, 0, Duration::from_millis(100))))
        .unwrap();
    frames.send(Ok(heartbeat(0, 0))).unwrap();
    harness.renewal(0).await;
    assert!(!harness.freshness.is_current());
}

#[test]
async fn a_grant_sends_no_renewal() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;

    frames.send(Ok(heartbeat(0, 0))).unwrap();
    let renewal_id = harness.renewal(0).await;
    frames.send(Ok(granted(renewal_id, 0, TTL))).unwrap();
    harness.no_request().await;
}

#[test]
async fn a_grant_older_than_an_accepted_one_does_not_reopen() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;
    harness.freshness.close();

    frames.send(Ok(heartbeat(0, 0))).unwrap();
    let first = harness.renewal(0).await;
    frames.send(Ok(heartbeat(0, 0))).unwrap();
    let second = harness.renewal(0).await;
    frames.send(Ok(granted(second, 0, TTL))).unwrap();
    harness.until(|h| h.freshness.is_current()).await;

    harness.freshness.close();
    frames.send(Ok(granted(first, 0, TTL))).unwrap();
    frames.send(Ok(heartbeat(0, 0))).unwrap();
    harness.renewal(0).await;
    assert!(!harness.freshness.is_current());
}

#[test]
async fn a_renewal_sent_before_a_closure_does_not_reopen() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;

    frames.send(Ok(heartbeat(0, 0))).unwrap();
    let renewal_id = harness.renewal(0).await;
    harness.freshness.close();
    frames.send(Ok(granted(renewal_id, 0, TTL))).unwrap();
    frames.send(Ok(heartbeat(0, 0))).unwrap();
    harness.renewal(0).await;
    assert!(!harness.freshness.is_current());
}

#[test]
async fn a_failed_application_closes_the_gate_and_reloads_on_the_next_connection() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;
    harness.handler.fail_next.store(true, Ordering::SeqCst);

    frames.send(Ok(event(1))).unwrap();
    harness.until(|h| !h.freshness.is_current()).await;
    harness.connection().await;
    assert_eq!(
        harness.request().await,
        RegistrySubscriptionRequest::Open {
            last_applied_event_id: None
        }
    );
}

#[test]
async fn a_gap_closes_the_gate_and_reconnects_from_the_applied_cursor() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;

    frames.send(Ok(event(1))).unwrap();
    frames.send(Ok(event(3))).unwrap();
    harness.until(|h| !h.freshness.is_current()).await;
    harness.connection().await;
    // When event 1 is applied before event 3 arrives, the loop renews through event 1 first.
    let reopened = loop {
        match harness.request().await {
            RegistrySubscriptionRequest::Renew {
                applied_event_id, ..
            } => assert_eq!(applied_event_id, 1),
            open => break open,
        }
    };
    assert_eq!(
        reopened,
        RegistrySubscriptionRequest::Open {
            last_applied_event_id: Some(1)
        }
    );
    assert_eq!(
        *harness.handler.applied.lock().unwrap(),
        vec!["reload 0", "event 1"]
    );
}

#[test]
async fn a_heartbeat_ahead_of_the_received_events_reconnects() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;

    frames.send(Ok(heartbeat(2, 0))).unwrap();
    harness.until(|h| !h.freshness.is_current()).await;
    harness.connection().await;
    assert_eq!(
        harness.request().await,
        RegistrySubscriptionRequest::Open {
            last_applied_event_id: Some(0)
        }
    );
}

#[test]
async fn a_stalled_stream_reconnects_after_one_lease_period_without_a_frame() {
    let mut harness = Harness::start();
    let ttl = Duration::from_millis(300);
    let frames = harness.fresh_at_zero_with_ttl(ttl).await;

    // Heartbeats more often than the lease keep the stream, also without a grant.
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        frames.send(Ok(heartbeat(0, 0))).unwrap();
    }
    assert!(
        harness.connections.try_recv().is_err(),
        "a stream that sends frames was reopened"
    );

    let silent_since = std::time::Instant::now();
    harness.connection().await;
    assert!(
        silent_since.elapsed() >= ttl - Duration::from_millis(50),
        "the stream was reopened after {:?}",
        silent_since.elapsed()
    );
    let reopened = loop {
        match harness.request().await {
            RegistrySubscriptionRequest::Renew { .. } => {}
            open => break open,
        }
    };
    assert_eq!(
        reopened,
        RegistrySubscriptionRequest::Open {
            last_applied_event_id: Some(0)
        }
    );
}

#[test]
fn a_stream_without_a_first_frame_reconnects_after_ten_seconds() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let mut harness = Harness::start();
            let _silent = harness.connection().await;
            harness.request().await;

            tokio::time::advance(Duration::from_secs(9)).await;
            // Lets a reconnect that came too early through its backoff.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                harness.connections.try_recv().is_err(),
                "the stream was reopened before ten seconds"
            );

            tokio::time::advance(Duration::from_secs(1)).await;
            harness.connection().await;
            assert_eq!(
                harness.request().await,
                RegistrySubscriptionRequest::Open {
                    last_applied_event_id: None
                }
            );
        });
}

#[test]
async fn a_backlog_stops_reading_and_resumes_on_the_same_stream() {
    let mut harness = Harness::start();
    let ttl = Duration::from_millis(500);
    let frames = harness.fresh_at_zero_with_ttl(ttl).await;
    harness
        .handler
        .gate
        .acquire_many(OPEN_GATE)
        .await
        .unwrap()
        .forget();
    let before = harness.received.load(Ordering::SeqCst);
    for event_id in 1..=u64::from(OPEN_GATE) {
        frames.send(Ok(event(event_id))).unwrap();
    }

    // One event in application, and the full queue behind it.
    let read_limit = MAX_QUEUED_EVENTS + 1;
    harness
        .until(|h| h.received.load(Ordering::SeqCst) - before == read_limit)
        .await;
    // Longer than the lease: a frame deadline that counted now would reopen the stream and
    // drop the queue.
    tokio::time::sleep(ttl * 3).await;
    assert_eq!(harness.received.load(Ordering::SeqCst) - before, read_limit);

    harness.handler.gate.add_permits(OPEN_GATE as usize);
    harness
        .until(|h| h.handler.applied.lock().unwrap().len() == 1 + OPEN_GATE as usize)
        .await;
    assert_eq!(
        harness.handler.applied.lock().unwrap().last().unwrap(),
        &format!("event {OPEN_GATE}")
    );
    assert!(harness.connections.try_recv().is_err());
}

#[test]
async fn a_stream_that_ends_before_a_required_reload_reloads_on_the_next_connection() {
    let mut harness = Harness::start();
    let frames = harness.fresh_at_zero().await;
    harness
        .handler
        .gate
        .acquire_many(OPEN_GATE)
        .await
        .unwrap()
        .forget();
    let before = harness.received.load(Ordering::SeqCst);

    // Event 1 waits in its application, and the reload waits behind it.
    frames.send(Ok(event(1))).unwrap();
    frames.send(Ok(reload(5))).unwrap();
    frames
        .send(Err(RegistryServiceError::internal_client_error(
            "the registry change journal moved back",
        )))
        .unwrap();
    harness
        .until(|h| h.received.load(Ordering::SeqCst) - before == 3)
        .await;
    assert!(!harness.freshness.is_current());
    harness.handler.gate.add_permits(1);

    harness.connection().await;
    let reopened = loop {
        match harness.request().await {
            RegistrySubscriptionRequest::Renew { .. } => {}
            open => break open,
        }
    };
    assert_eq!(
        reopened,
        RegistrySubscriptionRequest::Open {
            last_applied_event_id: None
        }
    );
    assert_eq!(
        *harness.handler.applied.lock().unwrap(),
        vec!["reload 0", "event 1"]
    );
}
