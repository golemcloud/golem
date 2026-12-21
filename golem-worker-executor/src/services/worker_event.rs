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

use crate::metrics::events::{record_broadcast_event, record_event};
use crate::model::event::InternalWorkerEvent;
use applying::Apply;
use futures::{StreamExt, stream};
use golem_common::model::{InvocationId, LogLevel};
use ringbuf::storage::Heap;
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast::*;
use tokio_stream::Stream;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

/// Per-worker event stream
pub trait WorkerEventService: Send + Sync {
    /// Emit an arbitrary worker event.
    ///
    /// There are helpers like `emit_stdout` for specific types.
    fn emit_event(&self, event: InternalWorkerEvent, is_live: bool);

    /// Subscribes to the worker event stream and returns a receiver which can be either consumed one
    /// by one using `WorkerEventReceiver::recv` or converted to a tokio stream.
    fn receiver(&self) -> WorkerEventReceiver;

    /// Gets a string representation of the worker's stderr stream. The stream is truncated to the last
    /// N elements and may be further truncated by guest language specific matchers. Warning and error level
    /// structured log entries are also included. The stream is guaranteed to contain information only emitted during the _last_ invocation.
    /// Only for code that runs without an invocation ID, such as a snapshot hook; an invocation's
    /// failure uses [`Self::get_invocation_errors`].
    fn get_last_invocation_errors(&self) -> String;

    /// Like [`Self::get_last_invocation_errors`], but holds only the live stderr and log entries
    /// that the attempts of `invocation_id` wrote. Entries of concurrent invocations and entries
    /// without an invocation ID are left out.
    fn get_invocation_errors(&self, invocation_id: &InvocationId) -> String;

    /// Like [`Self::get_last_invocation_errors`], but when the bounded history no longer holds
    /// the start of the invocation, it returns the retained stderr. Only a periodic snapshot save
    /// may use it: the save runs alone, so everything after its start is its own.
    fn get_periodic_save_errors(&self) -> String;

    fn emit_invocation_start(&self, function: &str, idempotency_key: &InvocationId, is_live: bool) {
        self.emit_event(
            InternalWorkerEvent::invocation_start(function, *idempotency_key),
            is_live,
        )
    }

    fn emit_invocation_finished(
        &self,
        function: &str,
        idempotency_key: &InvocationId,
        is_live: bool,
    ) {
        self.emit_event(
            InternalWorkerEvent::invocation_finished(function, *idempotency_key),
            is_live,
        )
    }
}

#[derive(Debug, Clone)]
struct WorkerEventEntry {
    event: InternalWorkerEvent,
    is_live: bool,
}

pub struct WorkerEventReceiver {
    history: VecDeque<WorkerEventEntry>,
    receiver: Receiver<InternalWorkerEvent>,
}

impl WorkerEventReceiver {
    pub fn to_stream(
        self,
    ) -> impl Stream<Item = Result<InternalWorkerEvent, BroadcastStreamRecvError>> {
        let Self { history, receiver } = self;

        history
            .into_iter()
            .filter_map(
                |WorkerEventEntry { event, is_live }| if is_live { Some(Ok(event)) } else { None },
            )
            .apply(stream::iter)
            .chain(BroadcastStream::new(receiver))
    }
}

pub struct WorkerEventServiceDefault {
    sender: Sender<InternalWorkerEvent>,
    ring_prod: Arc<Mutex<<SharedRb<Heap<WorkerEventEntry>> as Split>::Prod>>,
    ring_cons: Arc<Mutex<<SharedRb<Heap<WorkerEventEntry>> as Split>::Cons>>,
}

impl WorkerEventServiceDefault {
    pub fn new(channel_capacity: usize, ring_capacity: usize) -> WorkerEventServiceDefault {
        let (tx, _) = channel(channel_capacity);
        let (ring_prod, ring_cons) = HeapRb::new(ring_capacity).split();
        WorkerEventServiceDefault {
            sender: tx,
            ring_prod: Arc::new(Mutex::new(ring_prod)),
            ring_cons: Arc::new(Mutex::new(ring_cons)),
        }
    }
}

impl WorkerEventService for WorkerEventServiceDefault {
    fn emit_event(&self, event: InternalWorkerEvent, is_live: bool) {
        if is_live {
            record_event(label(&event));

            if self.sender.receiver_count() > 0 {
                record_broadcast_event(label(&event));

                let _ = self.sender.send(event.clone());
            }
        }

        let entry = WorkerEventEntry { event, is_live };
        let mut ring_prod = self.ring_prod.lock().unwrap();
        while ring_prod.try_push(entry.clone()).is_err() {
            let mut ring_cons = self.ring_cons.lock().unwrap();
            let _ = ring_cons.try_pop();
        }
    }

    fn receiver(&self) -> WorkerEventReceiver {
        let receiver = self.sender.subscribe();
        let ring_cons = self.ring_cons.lock().unwrap();
        let history = ring_cons.iter().cloned().collect();
        WorkerEventReceiver { history, receiver }
    }

    fn get_last_invocation_errors(&self) -> String {
        self.last_invocation_errors(false)
    }

    fn get_invocation_errors(&self, invocation_id: &InvocationId) -> String {
        let ring_cons = self.ring_cons.lock().unwrap();
        let chunks: Vec<u8> = ring_cons
            .iter()
            .filter(|entry| entry.is_live)
            .filter_map(|entry| error_chunk(&entry.event))
            .filter(|(id, _)| id.as_ref() == Some(invocation_id))
            .flat_map(|(_, chunk)| chunk)
            .collect();
        String::from_utf8_lossy(&chunks).to_string()
    }

    fn get_periodic_save_errors(&self) -> String {
        self.last_invocation_errors(true)
    }
}

impl WorkerEventServiceDefault {
    fn last_invocation_errors(&self, keep_tail_without_start: bool) -> String {
        let ring_cons = self.ring_cons.lock().unwrap();
        let history: Vec<_> = ring_cons.iter().cloned().collect();

        let mut stderr_chunks = Vec::new();
        let mut current_stderr_chunks_batch = Vec::new();
        let mut first_seen_invocation = None;

        for event in history.iter().rev() {
            if event.is_live
                && let Some((_, chunk)) = error_chunk(&event.event)
            {
                current_stderr_chunks_batch.push(chunk);
                continue;
            }
            // The newest start, live or replayed, begins the last invocation. Going back, the
            // starts of its earlier attempts keep collecting, and the replayed starts of other
            // invocations between two attempts are skipped.
            let InternalWorkerEvent::InvocationStart {
                function,
                invocation_id,
                ..
            } = &event.event
            else {
                continue;
            };
            match &first_seen_invocation {
                None => {
                    first_seen_invocation = Some((function, invocation_id));
                    stderr_chunks.extend(std::mem::take(&mut current_stderr_chunks_batch));
                }
                Some((expected_function, expected_invocation_id))
                    if function == *expected_function
                        && invocation_id == *expected_invocation_id =>
                {
                    // The previous function we saw was a retry of this one. Keep collection logs.
                    // Note that deduplication of logs will ensure that there is only one live entry for all log messages between all retries of the invocation.
                    stderr_chunks.extend(std::mem::take(&mut current_stderr_chunks_batch));
                }
                Some(_) if !event.is_live => {}
                Some(_) => {
                    // beginning of a different function, the last chunk of logs is unrelated
                    break;
                }
            }
        }
        // A full history can evict the start of the invocation whose stderr it still holds.
        if keep_tail_without_start && first_seen_invocation.is_none() {
            stderr_chunks.extend(current_stderr_chunks_batch);
        }
        stderr_chunks.reverse();
        String::from_utf8_lossy(&stderr_chunks.concat()).to_string()
    }
}

/// The stderr bytes, or the line of a warning or error level log entry, with the invocation that
/// wrote it.
fn error_chunk(event: &InternalWorkerEvent) -> Option<(Option<InvocationId>, Vec<u8>)> {
    match event {
        InternalWorkerEvent::StdErr {
            bytes,
            invocation_id,
            ..
        } => Some((*invocation_id, bytes.clone())),
        InternalWorkerEvent::Log {
            level,
            context,
            message,
            invocation_id,
            ..
        } if matches!(level, LogLevel::Warn | LogLevel::Error | LogLevel::Critical) => {
            let line = format!(
                "[{}] [{}] {}\n",
                (*level).to_string().to_uppercase(),
                context,
                message
            );
            Some((*invocation_id, line.into_bytes()))
        }
        _ => None,
    }
}

fn label(event: &InternalWorkerEvent) -> &'static str {
    match event {
        InternalWorkerEvent::StdOut { .. } => "stdout",
        InternalWorkerEvent::StdErr { .. } => "stderr",
        InternalWorkerEvent::Log { .. } => "log",
        InternalWorkerEvent::InvocationStart { .. } => "invocation_start",
        InternalWorkerEvent::InvocationFinished { .. } => "invocation_finished",
        InternalWorkerEvent::PluginError { .. } => "plugin_error",
        InternalWorkerEvent::SnapshotRecoverySucceeded { .. } => "snapshot_recovery_succeeded",
        InternalWorkerEvent::SnapshotRecoveryFailed { .. } => "snapshot_recovery_failed",
    }
}

#[cfg(test)]
mod tests {
    use crate::model::event::InternalWorkerEvent;
    use crate::services::worker_event::{WorkerEventService, WorkerEventServiceDefault};
    use futures::StreamExt;
    use golem_common::model::LogLevel;
    use std::sync::Arc;
    use std::time::Duration;
    use test_r::{test, timeout};
    use tokio::sync::Mutex;
    use tracing::Instrument;

    #[test]
    fn only_periodic_save_errors_retain_stderr_after_the_start_is_evicted() {
        let key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        // Capacity 4 keeps the start with three lines and evicts it with four.
        for (count, periodic_save, last_invocation) in [
            (3, "line 0\nline 1\nline 2\n", "line 0\nline 1\nline 2\n"),
            (4, "line 0\nline 1\nline 2\nline 3\n", ""),
            (5, "line 1\nline 2\nline 3\nline 4\n", ""),
        ] {
            let svc = WorkerEventServiceDefault::new(4, 4);
            svc.emit_invocation_start("save-snapshot", &key, true);
            for line in 0..count {
                svc.emit_event(
                    InternalWorkerEvent::stderr(format!("line {line}\n").into_bytes(), None),
                    true,
                );
            }
            assert_eq!(
                svc.get_periodic_save_errors(),
                periodic_save,
                "{count} events"
            );
            assert_eq!(
                svc.get_last_invocation_errors(),
                last_invocation,
                "{count} events: without its start, no stderr has a known invocation"
            );
        }

        let svc = WorkerEventServiceDefault::new(8, 8);
        svc.emit_event(
            InternalWorkerEvent::stderr(b"previous invocation\n".to_vec(), None),
            true,
        );
        svc.emit_invocation_start("save-snapshot", &key, true);
        svc.emit_event(
            InternalWorkerEvent::stderr(b"current invocation\n".to_vec(), None),
            true,
        );
        svc.emit_event(
            InternalWorkerEvent::stderr(b"replayed stderr\n".to_vec(), None),
            false,
        );
        assert_eq!(svc.get_last_invocation_errors(), "current invocation\n");
    }

    #[test]
    fn invocation_errors_hold_only_what_the_invocation_wrote() {
        let failed = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        let concurrent = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        let stderr = |text: &str, id| InternalWorkerEvent::stderr(text.as_bytes().to_vec(), id);
        let log = |level, message: &str, id| InternalWorkerEvent::log(level, "ctx", message, id);
        let svc = WorkerEventServiceDefault::new(16, 16);
        svc.emit_invocation_start("fail", &failed, true);
        svc.emit_event(stderr("failed first attempt\n", Some(failed)), true);
        svc.emit_invocation_start("write", &concurrent, true);
        svc.emit_event(stderr("concurrent\n", Some(concurrent)), true);
        svc.emit_event(stderr("agent level\n", None), true);
        svc.emit_event(log(LogLevel::Warn, "failed warns", Some(failed)), true);
        svc.emit_event(log(LogLevel::Info, "failed informs", Some(failed)), true);
        svc.emit_event(stderr("failed replayed\n", Some(failed)), false);
        svc.emit_invocation_start("fail", &failed, true);
        svc.emit_event(stderr("failed retry\n", Some(failed)), true);

        assert_eq!(
            svc.get_invocation_errors(&failed),
            "failed first attempt\n[WARN] [ctx] failed warns\nfailed retry\n"
        );
        assert_eq!(svc.get_invocation_errors(&concurrent), "concurrent\n");
    }

    #[test]
    fn last_invocation_errors_stop_at_the_replayed_start_of_the_latest_invocation() {
        let save = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        let load = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        // Capacity 8 keeps the start of the failed save; capacity 4 evicts it.
        for capacity in [8, 4] {
            let svc = WorkerEventServiceDefault::new(capacity, capacity);
            svc.emit_invocation_start("save-snapshot", &save, true);
            for line in 0..3 {
                svc.emit_event(
                    InternalWorkerEvent::stderr(format!("save {line}\n").into_bytes(), None),
                    true,
                );
            }
            svc.emit_event(
                InternalWorkerEvent::log(
                    golem_common::model::LogLevel::Warn,
                    "save-snapshot",
                    "save failed",
                    None,
                ),
                true,
            );
            svc.emit_invocation_start("load-snapshot", &load, false);
            assert_eq!(svc.get_last_invocation_errors(), "", "capacity {capacity}");
        }

        // A retry replays earlier invocations and its own start; its failed attempt still counts.
        let retried = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        let earlier = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        let svc = WorkerEventServiceDefault::new(8, 8);
        svc.emit_invocation_start("increment", &retried, true);
        svc.emit_event(
            InternalWorkerEvent::stderr(b"first attempt\n".to_vec(), None),
            true,
        );
        svc.emit_invocation_start("increment", &earlier, false);
        svc.emit_invocation_start("increment", &retried, false);
        svc.emit_event(
            InternalWorkerEvent::stderr(b"second attempt\n".to_vec(), None),
            true,
        );
        assert_eq!(
            svc.get_last_invocation_errors(),
            "first attempt\nsecond attempt\n"
        );
    }

    #[test]
    #[timeout(120000)]
    pub async fn both_subscriber_gets_events_stream_small() {
        let svc = Arc::new(WorkerEventServiceDefault::new(4, 16));
        let rx1_events = Arc::new(Mutex::new(Vec::<InternalWorkerEvent>::new()));
        let rx2_events = Arc::new(Mutex::new(Vec::<InternalWorkerEvent>::new()));

        let (gate1_tx, gate1_rx) = tokio::sync::oneshot::channel();

        let svc1 = svc.clone();
        let rx1_events_clone = rx1_events.clone();
        let task1 = tokio::task::spawn(
            async move {
                let rx1 = svc1.receiver();
                gate1_tx.send(()).unwrap();

                drop(svc1);
                rx1.to_stream()
                    .for_each(|item| async {
                        if let Ok(event) = item {
                            rx1_events_clone.lock().await.push(event);
                        }
                    })
                    .await;
            }
            .in_current_span(),
        );

        gate1_rx.await.unwrap();

        for b in 1..=4u8 {
            svc.emit_event(InternalWorkerEvent::stdout(vec![b], None), true);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        loop {
            let received_count = rx1_events.lock().await.len();
            if received_count == 4 {
                break;
            }
        }

        let svc2 = svc.clone();
        let rx2_events_clone = rx2_events.clone();
        let (gate2_tx, gate2_rx) = tokio::sync::oneshot::channel();
        let task2 = tokio::task::spawn(
            async move {
                let rx2 = svc2.receiver();
                drop(svc2);
                gate2_tx.send(()).unwrap();
                rx2.to_stream()
                    .for_each(|item| async {
                        if let Ok(event) = item {
                            rx2_events_clone.lock().await.push(event);
                        }
                    })
                    .await;
            }
            .in_current_span(),
        );

        gate2_rx.await.unwrap();

        for b in 5..=8u8 {
            svc.emit_event(InternalWorkerEvent::stdout(vec![b], None), true);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        drop(svc);

        task1.await.unwrap();
        task2.await.unwrap();

        let result1: Vec<InternalWorkerEvent> = rx1_events.lock().await.iter().cloned().collect();
        let result2: Vec<InternalWorkerEvent> = rx2_events.lock().await.iter().cloned().collect();

        assert_eq!(
            result1
                .into_iter()
                .filter_map(|event| match event {
                    InternalWorkerEvent::StdOut { bytes, .. } => Some(bytes.to_vec()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![
                vec![1],
                vec![2],
                vec![3],
                vec![4],
                vec![5],
                vec![6],
                vec![7],
                vec![8],
            ],
            "result1"
        );
        assert_eq!(
            result2
                .into_iter()
                .filter_map(|event| match event {
                    InternalWorkerEvent::StdOut { bytes, .. } => Some(bytes.to_vec()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![
                vec![1],
                vec![2],
                vec![3],
                vec![4],
                vec![5],
                vec![6],
                vec![7],
                vec![8],
            ],
            "result2"
        );
    }
}
