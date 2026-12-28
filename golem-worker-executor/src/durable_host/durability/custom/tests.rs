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
use crate::durable_host::concurrent::DropEventQueue;
use std::time::Duration;
use test_r::test;

/// How long a coordinator that is about to end may take.
const COORDINATOR_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
async fn cancelled_custom_begin_holds_parent_initiation_until_terminal_settles() {
    let parent_counter = Arc::new(AtomicUsize::new(0));
    let initiation = CustomChildInitiation::new(parent_counter.clone());
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let (verdict_tx, verdict_rx) = oneshot::channel();
    let lifecycle = CustomBeginLifecycle::new(verdict_tx, Some(initiation), event_tx);
    let release_terminal = Arc::new(Notify::new());
    let release_terminal_task = release_terminal.clone();
    lifecycle.spawn_coordinator(async move {
        assert!(matches!(
            verdict_rx.await,
            Ok(CustomBeginVerdict::Cancelled)
        ));
        release_terminal_task.notified().await;
        Ok(Some(OplogIndex::from_u64(42)))
    });

    lifecycle.settle(CustomBeginVerdict::Cancelled);
    let event = event_rx.recv().await.expect("settlement event");
    assert_eq!(parent_counter.load(Ordering::Acquire), 1);

    let DropEvent::SettleCustomInvocationBegin {
        lifecycle,
        mut terminal,
        ..
    } = event
    else {
        panic!("expected custom begin settlement event");
    };
    release_terminal.notify_one();
    let cancelled_start = terminal
        .take()
        .expect("settlement task")
        .await
        .expect("settlement task join")
        .expect("settlement task result");
    assert_eq!(cancelled_start, Some(OplogIndex::from_u64(42)));
    assert_eq!(parent_counter.load(Ordering::Acquire), 1);
    lifecycle.release_initiation();
    assert_eq!(parent_counter.load(Ordering::Acquire), 0);
}

/// Drops a begin whose coordinator gives `result`. Gives whether the queue has an unsettled begin
/// while the coordinator runs, and after it ended.
async fn unsettled_before_and_after(
    result: Result<Option<OplogIndex>, WorkerExecutorError>,
) -> (bool, bool) {
    let mut queue = DropEventQueue::new();
    let (verdict_tx, _verdict_rx) = oneshot::channel();
    let lifecycle = CustomBeginLifecycle::new(verdict_tx, None, queue.sender());
    let (finish, finished) = oneshot::channel::<()>();
    lifecycle.spawn_coordinator(async move {
        finished.await.expect("the test ends the coordinator");
        result
    });
    lifecycle.settle(CustomBeginVerdict::Cancelled);
    let before = queue.has_unsettled_custom_begin();

    finish.send(()).expect("the coordinator runs");
    tokio::time::timeout(COORDINATOR_TIMEOUT, async {
        while !queue.queued().any(|event| {
            matches!(event, DropEvent::SettleCustomInvocationBegin { terminal: Some(terminal), .. }
                if terminal.is_finished())
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the queue has the event of the finished coordinator");
    (before, queue.has_unsettled_custom_begin())
}

#[test]
async fn a_dropped_begin_is_unsettled_until_its_entries_are_recorded() {
    assert_eq!(
        unsettled_before_and_after(Ok(Some(OplogIndex::from_u64(42)))).await,
        (true, false)
    );
}

#[test]
async fn a_dropped_begin_whose_recording_failed_stays_unsettled_in_the_queue() {
    assert_eq!(
        unsettled_before_and_after(Err(WorkerExecutorError::runtime("no storage"))).await,
        (true, true)
    );
}
