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

//! The cancel requests of a worker's invocations, shared by every Store of every resident
//! generation of the worker.
//!
//! A request is added only after its `InvocationCancelRequested` entry is committed, so guest
//! code never observes a request that the oplog does not hold. The registry is seeded once, from
//! the status the worker loads with, so a request that arrives while a Store replays is neither
//! lost nor seen twice. After each committed request, the requests that the worker status no
//! longer holds are dropped: their invocations settled, or reached a result that no settlement
//! follows.

use golem_common::model::InvocationCancelScope;
use std::collections::HashSet;
use tokio::sync::watch;

pub struct CancelRequests {
    requested: watch::Sender<HashSet<InvocationCancelScope>>,
}

impl Default for CancelRequests {
    fn default() -> Self {
        Self::seeded([])
    }
}

impl CancelRequests {
    /// A registry holding the requests of `requested`.
    pub fn seeded(requested: impl IntoIterator<Item = InvocationCancelScope>) -> Self {
        Self {
            requested: watch::Sender::new(requested.into_iter().collect()),
        }
    }

    /// Adds the committed cancel request of `key`.
    pub fn request(&self, key: InvocationCancelScope) {
        self.requested
            .send_if_modified(|requested| requested.insert(key));
    }

    /// Whether a cancel request of `key` is committed.
    pub fn is_requested(&self, key: &InvocationCancelScope) -> bool {
        self.requested.borrow().contains(key)
    }

    /// Completes once a cancel request of `key` is committed, at once when it was committed
    /// before the call.
    pub async fn requested(&self, key: InvocationCancelScope) {
        let mut receiver = self.requested.subscribe();
        // The sender lives as long as `self`.
        let _ = receiver
            .wait_for(|requested| requested.contains(&key))
            .await;
    }

    /// Drops the requests whose key `recorded` rejects.
    pub fn retain(&self, recorded: impl Fn(&InvocationCancelScope) -> bool) {
        self.requested.send_if_modified(|requested| {
            let before = requested.len();
            requested.retain(|key| recorded(key));
            requested.len() != before
        });
    }
}

#[cfg(test)]
mod tests {
    use super::CancelRequests;
    use golem_common::model::{InvocationCancelScope, InvocationId, OplogIndex};
    use std::time::Duration;
    use test_r::test;

    #[test]
    async fn a_waiter_sees_a_request_made_before_and_after_it_waits() {
        let early: InvocationCancelScope = InvocationId::new().into();
        let late = InvocationCancelScope {
            entity_parent_start_index: Some(OplogIndex::from_u64(3)),
            ..early
        };
        let registry = std::sync::Arc::new(CancelRequests::default());
        registry.request(early);
        registry.requested(early).await;

        let waiter = tokio::spawn({
            let registry = registry.clone();
            async move { registry.requested(late).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        // Neither the enclosing request nor a sibling request completes the wait.
        registry.request(InvocationCancelScope {
            entity_parent_start_index: Some(OplogIndex::from_u64(4)),
            ..early
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());

        registry.request(late);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(registry.is_requested(&late));
    }

    #[test]
    fn retain_drops_only_the_rejected_requests() {
        let kept = InvocationId::new().into();
        let dropped = InvocationId::new().into();
        let registry = CancelRequests::seeded([kept, dropped]);
        assert!(registry.is_requested(&kept));
        registry.retain(|key| *key == kept);
        assert!(registry.is_requested(&kept));
        assert!(!registry.is_requested(&dropped));
        assert!(!registry.is_requested(&InvocationId::new().into()));
    }
}
