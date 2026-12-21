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

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{AgentError, EphemeralSleepTooLongError};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use tokio::time::Instant;

use crate::metrics::ephemeral::{dec_promise_waiting, inc_promise_waiting};
use crate::services::promise::PromiseHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkOutcome {
    Ready,
    Interrupted(InterruptKind),
    EphemeralTooLong {
        requested_nanos: u64,
        max_nanos: u64,
    },
}

/// How an ephemeral wait is bounded by `ephemeral_max_sleep`.
pub(crate) enum WaitBound<'a> {
    /// The wait ends by itself after this duration, as a timer does.
    Remaining(Duration),
    /// The wait has no end of its own, as a promise has. The cap counts from the latest wait
    /// the guest started on the same promise.
    Promise(&'a PromiseHandle),
}

/// Unclassified waits only observe readiness and interruption. Automatic suspension is
/// elected by the owner from runtime observations, never by a borrowed host wait.
pub(crate) async fn wait_for_ready<R: Future<Output = ()>>(
    mode: AgentMode,
    max_sleep: Duration,
    bound: WaitBound<'_>,
    mut interrupt: Pin<Box<dyn Future<Output = InterruptKind> + Send>>,
    ready: R,
) -> ParkOutcome {
    if mode == AgentMode::Durable {
        return tokio::select! {
            _ = ready => ParkOutcome::Ready,
            kind = &mut interrupt => ParkOutcome::Interrupted(kind),
        };
    }
    let max_nanos = std_duration_to_nanos(max_sleep);
    let promise = match bound {
        WaitBound::Remaining(remaining) => {
            let requested_nanos = std_duration_to_nanos(remaining);
            if remaining >= max_sleep {
                return ParkOutcome::EphemeralTooLong {
                    requested_nanos,
                    max_nanos,
                };
            }
            return tokio::select! {
                _ = ready => ParkOutcome::Ready,
                kind = &mut interrupt => ParkOutcome::Interrupted(kind),
            };
        }
        WaitBound::Promise(promise) => promise,
    };
    promise.begin_wait();
    let _promise_waiting = PromiseWaiting::new();
    // A promise that is already complete is read even when the cap has already expired.
    tokio::select! {
        biased;
        _ = ready => ParkOutcome::Ready,
        kind = &mut interrupt => ParkOutcome::Interrupted(kind),
        _ = max_sleep_after_latest_wait(promise, max_sleep) => ParkOutcome::EphemeralTooLong {
            requested_nanos: max_nanos,
            max_nanos,
        },
    }
}

const MAX_TIMER_DURATION: Duration = Duration::from_secs(86400 * 365 * 30);

async fn max_sleep_after_latest_wait(promise: &PromiseHandle, max_sleep: Duration) {
    loop {
        // Sample now first so a refresh before the expiry check cannot be missed.
        let now = Instant::now();
        let Some(deadline) = cap_timer_deadline(now, promise.latest_wait(), max_sleep) else {
            return;
        };
        // A new wait can only extend this deadline. Recheck when the timer fires.
        tokio::time::sleep_until(deadline).await;
    }
}

/// The deadline of the next cap timer, or `None` when the cap has passed at `now`.
///
/// The deadline counts from `now`, so a delay between sampling the clock and arming the timer
/// does not extend the cap. The timer driver rounds a deadline up, so a deadline near the last
/// representable instant overflows; one timer covers at most about 30 years.
fn cap_timer_deadline(now: Instant, latest_wait: Instant, max_sleep: Duration) -> Option<Instant> {
    let remaining = max_sleep.saturating_sub(now.saturating_duration_since(latest_wait));
    (!remaining.is_zero()).then(|| now + remaining.min(MAX_TIMER_DURATION))
}

struct PromiseWaiting;

impl PromiseWaiting {
    fn new() -> Self {
        inc_promise_waiting();
        Self
    }
}

impl Drop for PromiseWaiting {
    fn drop(&mut self) {
        dec_promise_waiting();
    }
}

pub(crate) fn ephemeral_sleep_too_long_error(
    requested_nanos: u64,
    max_nanos: u64,
) -> wasmtime::Error {
    wasmtime::Error::from_anyhow(anyhow::anyhow!(WorkerExecutorError::InvocationFailed {
        error: AgentError::EphemeralSleepTooLong(EphemeralSleepTooLongError {
            requested_nanos,
            max_nanos,
        }),
        stderr: String::new(),
    }))
}

pub(crate) fn std_duration_to_nanos(duration: Duration) -> u64 {
    duration.as_nanos().min(u64::MAX as u128) as u64
}

pub(crate) fn signed_duration_to_nanos(duration: jiff::SignedDuration) -> u64 {
    duration
        .try_into()
        .map(std_duration_to_nanos)
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
#[test_r::sequential]
mod tests;
