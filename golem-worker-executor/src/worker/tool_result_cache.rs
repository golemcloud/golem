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

//! The per-worker cache of the results of read-only tool commands that declare a TTL.
//!
//! The tool host looks a call up just before its body would start and stores the result after the
//! `End` of the body is recorded (`durable_host::tool::caching`). An entry can be reused only
//! while the agent's files and the owner's wallet are the same as when its body ran, and no
//! mutating invocation of the agent finished since then ([`ToolResultFreshness`]). Such an
//! invocation can have changed what the tool reads outside of Golem. Its changes count only when
//! it finishes, as for the read-only method cache. A new filesystem generation, which every
//! reconstruction of the agent makes, leaves all entries unreachable.
//!
//! The cache exists only after a first result is stored, so an agent without such tools pays
//! nothing for it. Each stored result, and a periodic sweep, drop the entries that no later call
//! can reuse, because results can be large and TTLs are often much shorter than the maximum age.

use crate::services::agent_filesystem::SettledTree;
use crate::services::golem_config::ReadOnlyCacheConfig;
use crate::worker::owner_wallet::{AuthorityScopeInputs, OwnerWallet, WalletSnapshot};
use crate::worker::read_only_cache::ResultCacheKey;
use crate::worker::*;
use golem_common::schema::schema_value::SchemaValue;
use golem_service_support::cache::{BackgroundEvictionMode, Cache, FullCacheEvictionMode};
use std::sync::OnceLock;
use tokio::time::Instant;
use wasmtime_wasi::runtime::AbortOnDropJoinHandle;

/// The state that a tool body can read without the host seeing it in the call: the files of the
/// agent, the permissions of the owner's wallet, on which the body runs, and anything that the
/// finished mutating invocations of the agent changed elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ToolResultFreshness {
    files: SettledTree,
    wallet_generation: u64,
    finished_mutations: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ToolResultCacheKey {
    pub result: ResultCacheKey,
    pub freshness: ToolResultFreshness,
}

#[derive(Debug)]
pub(crate) struct ToolResultCacheEntry {
    /// The recorded value. The key names the declaration, which has its schema.
    pub result: Option<SchemaValue>,
    /// `None` when the TTL is longer than the clock can count.
    pub expires_at: Option<Instant>,
}

impl ToolResultCacheEntry {
    fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= Instant::now())
    }
}

type StoredResults = Cache<ToolResultCacheKey, (), Arc<ToolResultCacheEntry>, WorkerExecutorError>;

pub(crate) struct ToolResultCache {
    config: ReadOnlyCacheConfig,
    started: OnceLock<StartedCache>,
    finished_mutations: AtomicU64,
}

struct StartedCache {
    results: StoredResults,
    _sweep: AbortOnDropJoinHandle<()>,
}

impl ToolResultCache {
    pub(crate) fn new(config: ReadOnlyCacheConfig) -> Self {
        Self {
            config,
            started: OnceLock::new(),
            finished_mutations: AtomicU64::new(0),
        }
    }

    /// Makes all results unusable. Runs when a mutating invocation of the agent is recorded as
    /// finished, before its result is visible, when its background work ends, and, if a task that
    /// it left waiting continued later, when the next invocation begins after that task ended.
    pub(crate) fn mutation_finished(&self) {
        self.finished_mutations.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) async fn get(&self, key: &ToolResultCacheKey) -> Option<Arc<ToolResultCacheEntry>> {
        self.started
            .get()?
            .results
            .try_get(key)
            .await
            .filter(|entry| !entry.is_expired())
    }

    /// `current_freshness` tells the sweep which results can still be reused. It gives `None` when
    /// no result can be: no file tree is settled, or the next call first has card events or
    /// expired cards to process. The sweep then drops every result. When a result could have been
    /// reused later, this only costs another run.
    async fn insert<F>(
        &self,
        key: ToolResultCacheKey,
        entry: ToolResultCacheEntry,
        current_freshness: impl Fn() -> F + Send + 'static,
    ) where
        F: Future<Output = Option<ToolResultFreshness>> + Send,
    {
        if entry.is_expired() {
            return;
        }
        let results = &self
            .started
            .get_or_init(|| self.start(current_freshness))
            .results;
        // The freshness of a slow store can already be old. It then drops newer results too, which
        // only costs another run.
        remove_unusable(results, results.iter().await, Some(key.freshness)).await;
        // A concurrent miss of the same call can have stored its result first. Both are valid.
        let _ = results
            .get_or_insert(
                &key,
                || (),
                async move |_| Ok::<_, WorkerExecutorError>(Arc::new(entry)),
            )
            .await;
    }

    fn start<F>(&self, current_freshness: impl Fn() -> F + Send + 'static) -> StartedCache
    where
        F: Future<Output = Option<ToolResultFreshness>> + Send,
    {
        let results = StoredResults::new(
            Some(self.config.cache_capacity),
            FullCacheEvictionMode::LeastRecentlyUsed(1),
            BackgroundEvictionMode::None,
            "worker_tool_result_cache",
        );
        let swept = results.clone();
        let ReadOnlyCacheConfig {
            max_entry_age,
            cache_eviction_interval,
            ..
        } = self.config;
        let sweep = tokio::spawn(async move {
            loop {
                tokio::time::sleep(cache_eviction_interval).await;
                // The entries are listed first, so the freshness is never older than an entry.
                let stored = swept.iter().await;
                if stored.is_empty() {
                    continue;
                }
                let current = current_freshness().await;
                remove_unusable(&swept, stored, current).await;
                for (key, _) in swept.entries_older_than(max_entry_age).await {
                    swept
                        .remove_if_cached_older_than(&key, max_entry_age, |_| true)
                        .await;
                }
            }
        });
        StartedCache {
            results,
            _sweep: sweep.into(),
        }
    }
}

/// Removes the entries of `stored` that expired or that do not have the `current` freshness.
async fn remove_unusable(
    results: &StoredResults,
    stored: Vec<(ToolResultCacheKey, Arc<ToolResultCacheEntry>)>,
    current: Option<ToolResultFreshness>,
) {
    for (key, _) in stored {
        let stale = Some(key.freshness) != current;
        results
            .remove_if_cached(&key, |entry| stale || entry.is_expired())
            .await;
    }
}

/// Whether the next call first has queued card events or expired cards to process. The sweep only
/// looks for them, because processing them writes to the oplog.
fn has_unprocessed_cards(status: &AgentStatusRecord, wallet: &WalletSnapshot) -> bool {
    !status.pending_card_events.is_empty() || !wallet.expired_cards().is_empty()
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub(crate) fn tool_results(&self) -> &ToolResultCache {
        &self.tool_results
    }

    pub(crate) async fn store_tool_result(
        self: &Arc<Self>,
        key: ToolResultCacheKey,
        entry: ToolResultCacheEntry,
    ) {
        let worker = Arc::downgrade(self);
        self.tool_results
            .insert(key, entry, move || {
                let worker = worker.clone();
                async move {
                    let worker = worker.upgrade()?;
                    let status = worker.try_get_last_known_status().await.ok()?;
                    let wallet = worker.owner_execution.wallet().await.ok()?.snapshot();
                    if has_unprocessed_cards(&status, &wallet) {
                        return None;
                    }
                    worker.freshness_with_wallet(wallet.generation)
                }
            })
            .await;
    }

    /// The state that tool results depend on now, after pending and expired cards are applied to
    /// the wallet. `None` while a call changes the files, or when the executor lost its card event
    /// connection and so cannot know about revocations: no result may then be reused or stored.
    pub(crate) async fn tool_result_freshness(
        self: &Arc<Self>,
        wallet: &Arc<OwnerWallet>,
    ) -> Option<ToolResultFreshness> {
        let synchronization = wallet.synchronize(
            self.clone(),
            AuthorityScopeInputs {
                scope: None,
                roots: Vec::new(),
                unchecked_root_ids: None,
                parent: None,
            },
            true,
            false,
        );
        // The wallet can append entries, so its work continues when the caller goes away.
        let (send, receive) = tokio::sync::oneshot::channel();
        self.tasks.spawn(async move {
            let _ = send.send(synchronization.await);
        });
        let snapshot = match receive.await {
            Ok(Ok(snapshot)) => snapshot?,
            Ok(Err(error)) => {
                debug!("No tool result is reused, because the wallet is not up to date: {error}");
                return None;
            }
            Err(_) => return None,
        };
        self.freshness_with_wallet(snapshot.wallet.generation)
    }

    fn freshness_with_wallet(&self, wallet_generation: u64) -> Option<ToolResultFreshness> {
        let files = self
            .owner_runtime_resources
            .filesystem_generation_handle()
            .ok()?
            .settled_tree()?;
        Some(ToolResultFreshness {
            files,
            wallet_generation,
            finished_mutations: self.tool_results.finished_mutations.load(Ordering::SeqCst),
        })
    }
}

#[cfg(test)]
mod tests;
