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
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::test;
use tokio_util::sync::CancellationToken;

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

#[test]
fn a_deleted_environment_retirement_is_tried_again_only_while_a_retry_can_succeed() {
    // (the try failed, the shard is lost, the generation is cached, its cleanup failed)
    let cases = [
        ((true, false, true, false), true),
        ((false, false, true, false), false),
        ((true, true, true, false), false),
        ((true, false, false, false), false),
        ((true, false, true, true), false),
        ((false, false, true, true), false),
    ];

    cases
        .into_iter()
        .for_each(|((failed, lost, cached, cleanup_failed), expected)| {
            assert_eq!(
                must_retry(failed, lost, cached, cleanup_failed),
                expected,
                "failed {failed}, lost {lost}, cached {cached}, cleanup failed {cleanup_failed}"
            )
        });
}

#[test]
fn the_retry_loop_runs_until_an_attempt_needs_no_retry() {
    paused_runtime().block_on(async {
        let attempts = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();

        retry_while(CancellationToken::new(), {
            let attempts = attempts.clone();
            move || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                async move { attempt < 3 }
            }
        })
        .await;

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "the retry loop ends at the first attempt that needs no retry"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_millis(100 + 200 + 400),
            "each retry waits twice as long as the one before it"
        );
    });
}

#[test]
fn the_retry_loop_delay_stops_growing_at_30_seconds() {
    let delays: Vec<Duration> = deleted_environment_retry_delays().take(11).collect();

    assert_eq!(delays[0], Duration::from_millis(100));
    assert_eq!(delays[8], Duration::from_millis(25_600));
    assert_eq!(delays[9], Duration::from_secs(30));
    assert_eq!(delays[10], Duration::from_secs(30));
}

#[test]
fn the_retry_loop_stops_when_the_executor_stops() {
    paused_runtime().block_on(async {
        let attempts = Arc::new(AtomicUsize::new(0));
        let shutdown = CancellationToken::new();
        let retries = tokio::spawn(retry_while(shutdown.clone(), {
            let attempts = attempts.clone();
            move || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { true }
            }
        }));
        tokio::time::sleep(Duration::from_millis(350)).await;
        let before_shutdown = attempts.load(Ordering::SeqCst);

        shutdown.cancel();
        retries.await.unwrap();
        tokio::time::sleep(Duration::from_secs(120)).await;

        assert_eq!(
            before_shutdown, 2,
            "two retries are due in the first 350 ms"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            before_shutdown,
            "no retry runs after the executor stops"
        );
    });
}

#[test]
fn a_retry_replaces_a_failed_stop_and_a_shared_call_keeps_it() {
    let stop = |result: Result<(), WorkerExecutorError>| -> RetirementStop {
        futures::future::ready(result).boxed().shared()
    };
    // (request, whether it starts a new stop, whether the stop it awaits succeeds)
    let cases = [
        ("RetryFailed", StopRequest::RetryFailed, true, true),
        ("Share", StopRequest::Share, false, false),
    ];

    cases
        .into_iter()
        .for_each(|(name, request, starts, succeeds)| {
            let failed = stop(Err(WorkerExecutorError::runtime("the first stop failed")));
            assert!(
                failed
                    .clone()
                    .now_or_never()
                    .is_some_and(|result| result.is_err()),
                "the stop in the slot failed"
            );
            let retirement = OwnerRetirement {
                kind: InterruptKind::Interrupt(Timestamp::now_utc()),
                stop: std::sync::Mutex::new(Some(failed)),
            };
            let mut started = false;

            let result = retirement
                .stop_to_await(request, || {
                    started = true;
                    stop(Ok(()))
                })
                .now_or_never()
                .expect("the stop is ready");

            assert_eq!(
                started, starts,
                "{name} starts a new stop after a failed one"
            );
            assert_eq!(
                result.is_ok(),
                succeeds,
                "{name} awaits a stop that succeeds"
            );
            assert_eq!(
                retirement
                    .current_stop()
                    .and_then(|stop| stop.now_or_never())
                    .map(|result| result.is_ok()),
                Some(succeeds),
                "{name} leaves the stop it awaits in the slot"
            );
        });
}
