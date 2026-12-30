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
use crate::worker::read_only_cache::CacheTarget;
use golem_common::model::PendingCardEventRef;
use golem_common::model::card::{Card, CardId, RequestAuthority};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::QueuedCardEvent;
use test_r::test;
use tokio::runtime::Handle;
use uuid::Uuid;

const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MAX_ENTRY_AGE: Duration = Duration::from_secs(600);

fn cache() -> ToolResultCache {
    ToolResultCache::new(ReadOnlyCacheConfig {
        cache_capacity: 8,
        max_entry_age: MAX_ENTRY_AGE,
        cache_eviction_interval: SWEEP_INTERVAL,
    })
}

fn freshness(wallet_generation: u64) -> ToolResultFreshness {
    ToolResultFreshness {
        files: SettledTree::default(),
        wallet_generation,
        finished_mutations: 0,
    }
}

fn key(command: &str, freshness: ToolResultFreshness) -> ToolResultCacheKey {
    ToolResultCacheKey {
        result: ResultCacheKey {
            target: CacheTarget::Tool {
                environment_id: EnvironmentId(Uuid::from_u128(1)),
                tool_name: "search".try_into().unwrap(),
                layers_digest: [0; 32],
                command_path: vec![command.to_string()],
                input_digest: [0; 32],
                files_of: None,
            },
            authority: RequestAuthority::system(),
            attached_card: None,
            caller_digest: [0; 32],
        },
        freshness,
    }
}

/// Stores a result, and returns a reference that shows whether the cache still holds it.
async fn store(
    cache: &ToolResultCache,
    key: &ToolResultCacheKey,
    ttl: Duration,
    current: &Arc<StdMutex<Option<ToolResultFreshness>>>,
) -> std::sync::Weak<ToolResultCacheEntry> {
    let current = current.clone();
    cache
        .insert(
            key.clone(),
            ToolResultCacheEntry {
                result: SerializableToolStructuredResult { result: None },
                expires_at: Some(Instant::now() + ttl),
            },
            move || std::future::ready(*current.lock().unwrap()),
        )
        .await;
    Arc::downgrade(&cache.get(key).await.expect("the result was just stored"))
}

fn with_paused_clock(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(test)
}

/// The paused clock moves to the next timer, so the sweep has run when this returns.
async fn pass_a_sweep() {
    tokio::time::sleep(SWEEP_INTERVAL + Duration::from_millis(1)).await;
}

#[test]
fn a_cache_without_results_has_no_task() {
    with_paused_clock(async {
        let current = Arc::new(StdMutex::new(Some(freshness(1))));
        let cache = cache();
        assert!(cache.get(&key("a", freshness(1))).await.is_none());
        assert!(cache.started.get().is_none());
        assert_eq!(Handle::current().metrics().num_alive_tasks(), 0);

        store(&cache, &key("a", freshness(1)), MAX_ENTRY_AGE, &current).await;
        assert_eq!(Handle::current().metrics().num_alive_tasks(), 1);

        drop(cache);
        tokio::task::yield_now().await;
        assert_eq!(Handle::current().metrics().num_alive_tasks(), 0);
    });
}

#[test]
fn a_sweep_releases_only_the_expired_result() {
    with_paused_clock(async {
        let current = Arc::new(StdMutex::new(Some(freshness(1))));
        let cache = cache();
        let short = store(
            &cache,
            &key("short", freshness(1)),
            Duration::from_secs(1),
            &current,
        )
        .await;
        let long = store(&cache, &key("long", freshness(1)), MAX_ENTRY_AGE, &current).await;

        pass_a_sweep().await;

        assert!(short.upgrade().is_none());
        assert!(long.upgrade().is_some());
    });
}

#[test]
fn a_sweep_releases_the_results_that_a_change_made_unreachable() {
    with_paused_clock(async {
        // After a change of the wallet, and after the file tree is gone.
        for changed in [Some(freshness(2)), None] {
            let current = Arc::new(StdMutex::new(Some(freshness(1))));
            let cache = cache();
            let result = store(&cache, &key("a", freshness(1)), MAX_ENTRY_AGE, &current).await;

            *current.lock().unwrap() = changed;
            pass_a_sweep().await;

            assert!(result.upgrade().is_none(), "still held after {changed:?}");
        }
    });
}

#[test]
fn a_new_result_releases_the_results_of_an_earlier_freshness_at_once() {
    with_paused_clock(async {
        let current = Arc::new(StdMutex::new(Some(freshness(1))));
        let cache = cache();
        let earlier = store(&cache, &key("a", freshness(1)), MAX_ENTRY_AGE, &current).await;
        let later = store(&cache, &key("b", freshness(2)), MAX_ENTRY_AGE, &current).await;
        let same = store(&cache, &key("c", freshness(2)), MAX_ENTRY_AGE, &current).await;

        assert!(earlier.upgrade().is_none());
        assert!(later.upgrade().is_some());
        assert!(same.upgrade().is_some());
    });
}

#[test]
fn a_sweep_releases_a_result_that_was_not_used_for_the_maximum_age() {
    with_paused_clock(async {
        let current = Arc::new(StdMutex::new(Some(freshness(1))));
        let cache = cache();
        let key = key("a", freshness(1));
        let result = store(&cache, &key, MAX_ENTRY_AGE * 10, &current).await;

        tokio::time::sleep(MAX_ENTRY_AGE - SWEEP_INTERVAL / 2).await;
        assert!(cache.get(&key).await.is_some());
        tokio::time::sleep(MAX_ENTRY_AGE - SWEEP_INTERVAL / 2).await;
        assert!(result.upgrade().is_some(), "it was used in between");
        pass_a_sweep().await;

        assert!(result.upgrade().is_none());
    });
}

#[test]
fn queued_card_events_and_expired_cards_are_unprocessed() {
    let wallet = |expires_at| {
        let card_id = CardId::new();
        let card = Card {
            card_id,
            parent_ids: Vec::new(),
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at,
            system_card: false,
            managed_by: None,
        };
        WalletSnapshot {
            cards: [(card_id, Arc::new(card.into()))].into_iter().collect(),
            generation: 1,
            wallet_id_hash: [0; 32],
            metadata: None,
        }
    };
    let unexpired = wallet(Some(jiff::Timestamp::MAX));
    let settled = AgentStatusRecord::default();
    let mut revoking = AgentStatusRecord::default();
    revoking.pending_card_events.push(PendingCardEventRef {
        timestamp: Timestamp::now_utc(),
        oplog_index: OplogIndex::from_u64(2),
        entity_parent_start_index: None,
        event: QueuedCardEvent::revoke(CardId::new()),
    });

    assert!(!has_unprocessed_cards(&settled, &unexpired));
    assert!(has_unprocessed_cards(&revoking, &unexpired));
    assert!(has_unprocessed_cards(
        &settled,
        &wallet(Some(jiff::Timestamp::UNIX_EPOCH))
    ));
}
