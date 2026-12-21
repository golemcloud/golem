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
use golem_common::model::Timestamp;
use std::future::{pending, ready};
use std::task::Poll;
use test_r::test;

async fn deadline_wait_order(agent_mode: AgentMode, ready_first: bool, stop_before_poll: bool) {
    let ready = tokio::sync::Notify::new();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let kind = InterruptKind::Suspend(Timestamp::now_utc());
    let mut stop = Some(stop);
    if stop_before_poll {
        stop.take().unwrap().send(kind).unwrap();
    }
    let mut wait = Box::pin(wait_for_ready(
        agent_mode,
        Duration::from_secs(300),
        WaitBound::Remaining(Duration::from_secs(20)),
        Box::pin(async { stopped.await.unwrap() }),
        ready.notified(),
    ));
    if !stop_before_poll {
        std::future::poll_fn(|cx| {
            assert!(wait.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }
    if ready_first {
        ready.notify_one();
    } else if let Some(stop) = stop.take() {
        stop.send(kind).unwrap();
    }
    let outcome = tokio::time::timeout(Duration::from_secs(1), &mut wait)
        .await
        .expect("wait must not depend on the deadline or voluntary grace");
    drop(wait);
    if ready_first {
        assert_eq!(outcome, ParkOutcome::Ready);
        // A later stop has no receiver and cannot rewrite selected readiness.
        assert_eq!(stop.take().unwrap().send(kind), Err(kind));
    } else {
        assert_eq!(outcome, ParkOutcome::Interrupted(kind));
        ready.notify_one();
    }
}

#[test]
#[test_r::timeout("5s")]
async fn deadline_wait_readiness_before_stop_stays_ready() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        deadline_wait_order(mode, true, false).await;
    }
}

#[test]
#[test_r::timeout("5s")]
async fn deadline_wait_stop_before_readiness_retains_typed_cause() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        deadline_wait_order(mode, false, false).await;
    }
}

#[test]
#[test_r::timeout("5s")]
async fn deadline_wait_stop_before_first_poll_is_not_lost() {
    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        deadline_wait_order(mode, false, true).await;
    }
}

#[test]
async fn suppressed_durable_wait_has_no_ephemeral_timeout_or_local_election() {
    let result = wait_for_ready(
        AgentMode::Durable,
        Duration::ZERO,
        WaitBound::Promise(&PromiseHandle::new()),
        Box::pin(pending()),
        async { tokio::time::sleep(Duration::from_millis(2)).await },
    )
    .await;
    assert_eq!(result, ParkOutcome::Ready);
    let result = wait_for_ready(
        AgentMode::Durable,
        Duration::ZERO,
        WaitBound::Remaining(Duration::MAX),
        Box::pin(ready(InterruptKind::Restart)),
        pending(),
    )
    .await;
    assert_eq!(result, ParkOutcome::Interrupted(InterruptKind::Restart));
}

#[test]
async fn ephemeral_clocks_enforce_exact_boundary() {
    let max = Duration::from_millis(10);
    for remaining in [max, max + Duration::from_nanos(1)] {
        assert_eq!(
            wait_for_ready(
                AgentMode::Ephemeral,
                max,
                WaitBound::Remaining(remaining),
                Box::pin(pending()),
                ready(()),
            )
            .await,
            ParkOutcome::EphemeralTooLong {
                requested_nanos: std_duration_to_nanos(remaining),
                max_nanos: std_duration_to_nanos(max),
            }
        );
    }
    assert_eq!(
        wait_for_ready(
            AgentMode::Ephemeral,
            max,
            WaitBound::Remaining(max / 2),
            Box::pin(pending()),
            tokio::time::sleep(max / 2),
        )
        .await,
        ParkOutcome::Ready
    );
}

#[test]
async fn ephemeral_promises_complete_timeout_and_interrupt() {
    fn gauge() -> f64 {
        prometheus::gather()
            .into_iter()
            .find(|metric| metric.name() == "golem_ephemeral_promise_waiting")
            .unwrap()
            .get_metric()[0]
            .get_gauge()
            .value()
    }
    drop(PromiseWaiting::new());
    let baseline = gauge();
    let max = Duration::from_millis(2);
    let promise = PromiseHandle::new();
    assert_eq!(
        wait_for_ready(
            AgentMode::Ephemeral,
            max,
            WaitBound::Promise(&promise),
            Box::pin(pending()),
            ready(()),
        )
        .await,
        ParkOutcome::Ready
    );
    assert_eq!(gauge(), baseline);
    assert_eq!(
        wait_for_ready(
            AgentMode::Ephemeral,
            max,
            WaitBound::Promise(&promise),
            Box::pin(ready(InterruptKind::Restart)),
            pending(),
        )
        .await,
        ParkOutcome::Interrupted(InterruptKind::Restart)
    );
    assert_eq!(gauge(), baseline);
    assert_eq!(
        wait_for_ready(
            AgentMode::Ephemeral,
            max,
            WaitBound::Promise(&promise),
            Box::pin(pending()),
            pending(),
        )
        .await,
        ParkOutcome::EphemeralTooLong {
            requested_nanos: std_duration_to_nanos(max),
            max_nanos: std_duration_to_nanos(max),
        }
    );
    assert_eq!(gauge(), baseline);
    let wait = || {
        Box::pin(wait_for_ready(
            AgentMode::Ephemeral,
            Duration::from_secs(60),
            WaitBound::Promise(&promise),
            Box::pin(pending()),
            promise.await_ready(),
        ))
    };
    let mut dropped = wait();
    let mut abandoned = wait();
    let mut current = wait();
    assert!(futures::poll!(&mut dropped).is_pending());
    assert!(futures::poll!(&mut abandoned).is_pending());
    assert!(futures::poll!(&mut current).is_pending());
    assert_eq!(gauge(), baseline + 3.0);
    drop(dropped);
    assert_eq!(gauge(), baseline + 2.0);
    assert!(promise.complete(vec![7]).await);
    assert_eq!(abandoned.await, ParkOutcome::Ready);
    assert_eq!(gauge(), baseline + 1.0);
    assert_eq!(current.await, ParkOutcome::Ready);
    assert_eq!(gauge(), baseline);
}

/// A guest runtime that cannot cancel an import leaves its abandoned wait running. That wait
/// must not trap the agent while the guest awaits the same promise again, and it must still
/// trap once the latest wait has lasted the whole cap.
#[test]
fn ephemeral_promise_cap_counts_from_the_latest_wait() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let max = Duration::from_secs(60);
            let promise_a = PromiseHandle::new();
            let promise_b = PromiseHandle::new();
            let started = Instant::now();
            let wait = async |promise: &PromiseHandle| {
                wait_for_ready(
                    AgentMode::Ephemeral,
                    max,
                    WaitBound::Promise(promise),
                    Box::pin(pending()),
                    promise.await_ready(),
                )
                .await
            };
            let mut abandoned_a = Box::pin(wait(&promise_a));
            let mut abandoned_b = Box::pin(wait(&promise_b));
            assert!(futures::poll!(&mut abandoned_a).is_pending());
            assert!(futures::poll!(&mut abandoned_b).is_pending());

            tokio::time::sleep(Duration::from_secs(40)).await;
            let mut current_b = Box::pin(wait(&promise_b));
            assert!(futures::poll!(&mut current_b).is_pending());

            let timed_out = ParkOutcome::EphemeralTooLong {
                requested_nanos: 60_000_000_000,
                max_nanos: 60_000_000_000,
            };
            assert_eq!(abandoned_a.await, timed_out);
            assert_eq!(started.elapsed(), Duration::from_secs(60));
            assert_eq!(abandoned_b.await, timed_out);
            assert_eq!(started.elapsed(), Duration::from_secs(100));
            assert_eq!(current_b.await, timed_out);
            assert_eq!(started.elapsed(), Duration::from_secs(100));
        });
}

/// The clock moves on between sampling `now` and arming the timer; the deadline must still count
/// from the sample.
#[test]
fn cap_timer_deadline_counts_from_the_clock_sample() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let cap = Duration::from_secs(10);
            let start = Instant::now();
            tokio::time::advance(Duration::from_secs(4)).await;
            let sampled = start + Duration::from_secs(3);
            assert_eq!(cap_timer_deadline(sampled, start, cap), Some(start + cap));
            assert_eq!(cap_timer_deadline(start + cap, start, cap), None);
            assert_eq!(
                cap_timer_deadline(start, start, Duration::MAX),
                Some(start + MAX_TIMER_DURATION)
            );
        });
}

/// Each timer sleeps at most 30 years, so a longer cap must outlast the first timer.
#[test]
fn ephemeral_promise_cap_longer_than_one_timer_expires_in_full() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let max = Duration::from_secs(86400 * 365 * 31);
            let promise = PromiseHandle::new();
            let started = Instant::now();
            let outcome = wait_for_ready(
                AgentMode::Ephemeral,
                max,
                WaitBound::Promise(&promise),
                Box::pin(pending()),
                promise.await_ready(),
            )
            .await;
            assert_eq!(
                outcome,
                ParkOutcome::EphemeralTooLong {
                    requested_nanos: max.as_nanos() as u64,
                    max_nanos: max.as_nanos() as u64,
                }
            );
            assert_eq!(started.elapsed(), max);
        });
}

#[test]
async fn ephemeral_promise_at_zero_cap_reads_a_completed_promise() {
    let completed = PromiseHandle::new();
    assert!(completed.complete(vec![7]).await);
    let pending_promise = PromiseHandle::new();
    for _ in 0..100 {
        assert_eq!(
            wait_for_ready(
                AgentMode::Ephemeral,
                Duration::ZERO,
                WaitBound::Promise(&completed),
                Box::pin(pending()),
                completed.await_ready(),
            )
            .await,
            ParkOutcome::Ready
        );
    }
    assert_eq!(
        wait_for_ready(
            AgentMode::Ephemeral,
            Duration::ZERO,
            WaitBound::Promise(&pending_promise),
            Box::pin(pending()),
            pending_promise.await_ready(),
        )
        .await,
        ParkOutcome::EphemeralTooLong {
            requested_nanos: 0,
            max_nanos: 0,
        }
    );
}

/// Tokio rounds a timer's deadline up, so a deadline at the last representable instant must not
/// reach the timer as an instant.
#[test]
fn ephemeral_promise_cap_beyond_any_instant_never_expires() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let now = Instant::now();
            let (mut fits, mut overflows) = (0u128, Duration::MAX.as_nanos() + 1);
            while overflows - fits > 1 {
                let mid = fits + (overflows - fits) / 2;
                if now.checked_add(nanos(mid)).is_some() {
                    fits = mid;
                } else {
                    overflows = mid;
                }
            }
            for cap in [nanos(fits), Duration::MAX] {
                let promise = PromiseHandle::new();
                let mut wait = Box::pin(wait_for_ready(
                    AgentMode::Ephemeral,
                    cap,
                    WaitBound::Promise(&promise),
                    Box::pin(pending()),
                    promise.await_ready(),
                ));
                assert!(futures::poll!(&mut wait).is_pending());
                assert!(promise.complete(vec![7]).await);
                assert_eq!(wait.await, ParkOutcome::Ready);
            }
        });
}

fn nanos(nanos: u128) -> Duration {
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}
