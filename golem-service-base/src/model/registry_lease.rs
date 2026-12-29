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

//! Freshness leases on the registry change journal.
//!
//! A subscriber holds authority from its registry caches only while it holds a lease. The
//! registry grants a lease when the subscriber has applied every committed event, and the
//! subscriber counts the lease from the moment it sent the renewal. A writer that removes
//! authority waits one full lease period plus a clock-rate margin after its commit, so when it
//! returns, every subscriber has either applied the removal or lost its lease.

use golem_common::model::agent::RegistryInvalidationEvent;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// A client frame of the registry subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySubscriptionRequest {
    /// The first frame. Without a cursor, the registry answers with `ReloadRequired`.
    Open { last_applied_event_id: Option<u64> },
    /// Asks for a lease. The subscriber counts the lease from the moment it sent this frame.
    Renew {
        renewal_id: u64,
        applied_event_id: u64,
    },
}

/// A registry frame of the subscription. Events arrive in number order, with no gap.
#[derive(Debug, Clone, PartialEq)]
pub enum RegistrySubscriptionResponse {
    Event(RegistryInvalidationEvent),
    /// The journal numbers that the registry read when it sent this frame. It sent every event
    /// up to `committed_event_id` before it.
    Heartbeat {
        committed_event_id: u64,
        pending_fence_event_id: u64,
    },
    /// Answers the renewal `renewal_id`: the subscriber applied every event up to
    /// `through_event_id`, and no later event had committed when the registry checked.
    LeaseGranted {
        renewal_id: u64,
        through_event_id: u64,
        ttl: Duration,
    },
    /// Answers the renewal `renewal_id` when a later event had committed. The registry sent the
    /// missing events and a heartbeat before this frame. Every renewal gets one answer, a grant
    /// or a denial.
    LeaseDenied {
        renewal_id: u64,
    },
    /// The subscriber clears its caches, then counts every event up to `committed_event_id` as
    /// applied.
    ReloadRequired {
        committed_event_id: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct FreshnessState {
    generation: u64,
    expires_at: Option<Instant>,
}

/// The authority gate of one subscriber. It is open while the subscriber holds an unexpired
/// lease. Only the subscription loop of this crate opens it, after the subscriber applied every
/// event that the registry reported and a correlated renewal succeeded. Any code may close it.
pub struct RegistryFreshness {
    state: watch::Sender<FreshnessState>,
}

impl Default for RegistryFreshness {
    fn default() -> Self {
        Self::new()
    }
}

impl RegistryFreshness {
    /// A closed gate. It opens with the first lease.
    pub fn new() -> Self {
        Self {
            state: watch::Sender::new(FreshnessState {
                generation: 0,
                expires_at: None,
            }),
        }
    }

    /// Whether the subscriber holds a lease that has not expired. Checks the expiry directly,
    /// so a late deadline task never extends authority.
    pub fn is_current(&self) -> bool {
        self.state
            .borrow()
            .expires_at
            .is_some_and(|expires_at| Instant::now() < expires_at)
    }

    /// Moves on every closure, the expiry of a lease included. A caller that notes the generation
    /// before a decision and finds it unchanged afterwards knows that no closure happened in
    /// between.
    pub fn generation(&self) -> u64 {
        self.state.borrow().generation
    }

    /// Returns when the subscriber holds an unexpired lease.
    pub async fn wait_until_current(&self) {
        let mut changes = self.state.subscribe();
        while !self.is_current() {
            // `self` owns the sender, so the channel stays open.
            let _ = changes.changed().await;
        }
    }

    /// Closes the gate until the next lease.
    pub fn close(&self) {
        self.state.send_modify(|state| {
            state.generation += 1;
            state.expires_at = None;
        });
    }

    pub(crate) fn grant(&self, expires_at: Instant) {
        self.state.send_modify(|state| {
            let now = Instant::now();
            state.expires_at = Some(match state.expires_at {
                // The lease expired before the deadline task closed the gate. The gate was
                // closed in between, so the generation moves for that closure here, and the
                // deadline task skips the replaced expiry.
                Some(current) if current <= now => {
                    state.generation += 1;
                    expires_at
                }
                Some(current) => current.max(expires_at),
                None => expires_at,
            });
        });
    }

    /// Closes the gate when its lease expires and returns. Returns only after a lease that this
    /// call saw open has expired.
    pub(crate) async fn close_on_expiry(&self) {
        let mut changes = self.state.subscribe();
        loop {
            let expires_at = changes.borrow_and_update().expires_at;
            match expires_at {
                Some(expires_at) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(expires_at) => {
                            let expired = self.state.send_if_modified(|state| {
                                if state.expires_at == Some(expires_at) {
                                    state.generation += 1;
                                    state.expires_at = None;
                                    true
                                } else {
                                    false
                                }
                            });
                            if expired {
                                return;
                            }
                        }
                        _ = changes.changed() => {}
                    }
                }
                None => {
                    if changes.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn a_new_gate_is_closed() {
        assert!(!RegistryFreshness::new().is_current());
    }

    #[test]
    fn an_expired_lease_is_not_current_before_the_deadline_task_runs() {
        let freshness = RegistryFreshness::new();
        freshness.grant(Instant::now() - Duration::from_millis(1));
        assert!(!freshness.is_current());
    }

    #[test]
    fn an_older_grant_does_not_shorten_the_lease() {
        let freshness = RegistryFreshness::new();
        let now = Instant::now();
        freshness.grant(now + Duration::from_secs(60));
        freshness.grant(now - Duration::from_secs(1));
        assert!(freshness.is_current());
    }

    #[test]
    fn closing_moves_the_generation_and_ends_the_lease() {
        let freshness = RegistryFreshness::new();
        freshness.grant(Instant::now() + Duration::from_secs(60));
        let before = freshness.generation();
        freshness.close();
        assert!(!freshness.is_current());
        assert_eq!(freshness.generation(), before + 1);
    }

    #[test]
    async fn a_wait_for_a_lease_ends_at_the_grant_and_ignores_a_closure() {
        let freshness = std::sync::Arc::new(RegistryFreshness::new());
        let wait = tokio::spawn({
            let freshness = freshness.clone();
            async move { freshness.wait_until_current().await }
        });
        freshness.close();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!wait.is_finished());

        freshness.grant(Instant::now() + Duration::from_secs(60));
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn the_deadline_task_closes_at_expiry_and_follows_extensions() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let freshness = std::sync::Arc::new(RegistryFreshness::new());
                let start = Instant::now();
                freshness.grant(start + Duration::from_secs(5));
                let task = tokio::spawn({
                    let freshness = freshness.clone();
                    async move { freshness.close_on_expiry().await }
                });
                tokio::time::sleep(Duration::from_secs(3)).await;
                freshness.grant(start + Duration::from_secs(8));
                let generation = freshness.generation();

                tokio::time::sleep(Duration::from_secs(4)).await;
                assert!(freshness.is_current());
                assert!(!task.is_finished());

                tokio::time::sleep(Duration::from_millis(1500)).await;
                tokio::task::yield_now().await;
                assert!(!freshness.is_current());
                assert!(task.is_finished());
                assert_eq!(freshness.generation(), generation + 1);
            });
    }

    const LEASE: Duration = Duration::from_millis(250);
    /// When the renewal that extends the first lease went out.
    const RENEWAL_SENT: Duration = Duration::from_millis(175);

    fn paused(test: impl std::future::Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(test);
    }

    #[test]
    fn a_grant_after_an_expiry_that_the_deadline_task_did_not_close_moves_the_generation_once() {
        paused(async {
            let freshness = std::sync::Arc::new(RegistryFreshness::new());
            let start = Instant::now();
            freshness.grant(start + LEASE);
            let before = freshness.generation();

            // No deadline task runs between the expiry and the grant.
            tokio::time::advance(Duration::from_millis(300)).await;
            assert!(!freshness.is_current());
            freshness.grant(start + RENEWAL_SENT + LEASE);
            assert!(freshness.is_current());
            assert_eq!(
                freshness.generation(),
                before + 1,
                "the gap between the expiry and the grant is a closure"
            );

            // The deadline task then closes only the new lease.
            let task = tokio::spawn({
                let freshness = freshness.clone();
                async move { freshness.close_on_expiry().await }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(freshness.is_current());
            assert_eq!(freshness.generation(), before + 1);
            tokio::time::sleep(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            assert!(task.is_finished());
            assert_eq!(freshness.generation(), before + 2);
        });
    }

    #[test]
    fn a_grant_that_waits_for_the_gate_lock_while_the_lease_expires_moves_the_generation() {
        paused(async {
            let freshness = std::sync::Arc::new(RegistryFreshness::new());
            let start = Instant::now();
            freshness.grant(start + LEASE);
            let before = freshness.generation();
            tokio::time::advance(Duration::from_millis(245)).await;

            // A held read of the gate makes the grant wait for its lock.
            let read = freshness.state.borrow();
            let grant = std::thread::spawn({
                let freshness = freshness.clone();
                let runtime = tokio::runtime::Handle::current();
                move || {
                    let _clock = runtime.enter();
                    freshness.grant(start + RENEWAL_SENT + LEASE);
                }
            });
            std::thread::sleep(Duration::from_millis(50));
            tokio::time::advance(Duration::from_millis(15)).await;
            assert!(Instant::now() >= start + LEASE);
            drop(read);
            grant.join().unwrap();

            assert!(freshness.is_current());
            assert_eq!(
                freshness.generation(),
                before + 1,
                "the lease expired while the grant waited for the lock"
            );
        });
    }

    #[test]
    fn a_grant_after_the_deadline_task_closed_the_expiry_adds_no_closure() {
        paused(async {
            let freshness = std::sync::Arc::new(RegistryFreshness::new());
            let start = Instant::now();
            freshness.grant(start + LEASE);
            let before = freshness.generation();
            let task = tokio::spawn({
                let freshness = freshness.clone();
                async move { freshness.close_on_expiry().await }
            });

            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(task.is_finished());
            assert_eq!(freshness.generation(), before + 1);
            freshness.grant(start + RENEWAL_SENT + LEASE);
            assert!(freshness.is_current());
            assert_eq!(freshness.generation(), before + 1);
        });
    }

    #[test]
    fn a_grant_before_the_expiry_keeps_the_generation() {
        paused(async {
            let freshness = std::sync::Arc::new(RegistryFreshness::new());
            let start = Instant::now();
            freshness.grant(start + LEASE);
            let before = freshness.generation();
            let _task = tokio::spawn({
                let freshness = freshness.clone();
                async move { freshness.close_on_expiry().await }
            });

            tokio::time::sleep(Duration::from_millis(200)).await;
            freshness.grant(start + RENEWAL_SENT + LEASE);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(freshness.is_current());
            assert_eq!(freshness.generation(), before);
        });
    }
}
