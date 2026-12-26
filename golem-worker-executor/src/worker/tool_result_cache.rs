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
//! while the agent's files and the owner's wallet are the same as when its body ran
//! ([`ToolResultFreshness`]). A finished agent method does not drop an entry: a tool sees the
//! agent's files, not its memory. A new filesystem generation, which every reconstruction of the
//! agent makes, leaves all entries unreachable.

use crate::services::agent_filesystem::SettledTree;
use crate::worker::owner_wallet::{AuthorityScopeInputs, OwnerWallet};
use crate::worker::read_only_cache::ResultCacheKey;
use crate::worker::*;
use golem_common::model::oplog::payload::types::SerializableToolStructuredResult;
use tokio::time::Instant;

/// The state that a tool body can read without the host seeing it in the call: the files of the
/// agent, and the permissions of the owner's wallet, on which the body runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ToolResultFreshness {
    files: SettledTree,
    wallet_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ToolResultCacheKey {
    pub result: ResultCacheKey,
    pub freshness: ToolResultFreshness,
}

#[derive(Debug)]
pub(crate) struct ToolResultCacheEntry {
    pub result: SerializableToolStructuredResult,
    /// `None` when the TTL is longer than the clock can count.
    pub expires_at: Option<Instant>,
}

impl ToolResultCacheEntry {
    fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= Instant::now())
    }
}

pub(crate) struct ToolResultCache(
    golem_service_support::cache::Cache<
        ToolResultCacheKey,
        (),
        Arc<ToolResultCacheEntry>,
        WorkerExecutorError,
    >,
);

impl ToolResultCache {
    pub(crate) fn new(config: &crate::services::golem_config::ReadOnlyCacheConfig) -> Self {
        Self(golem_service_support::cache::Cache::new(
            Some(config.cache_capacity),
            golem_service_support::cache::FullCacheEvictionMode::LeastRecentlyUsed(1),
            golem_service_support::cache::BackgroundEvictionMode::OlderThan {
                ttl: config.max_entry_age,
                period: config.cache_eviction_interval,
            },
            "worker_tool_result_cache",
        ))
    }

    pub(crate) async fn get(&self, key: &ToolResultCacheKey) -> Option<Arc<ToolResultCacheEntry>> {
        self.0
            .remove_if_cached(key, |entry| entry.is_expired())
            .await;
        self.0
            .try_get(key)
            .await
            .filter(|entry| !entry.is_expired())
    }

    pub(crate) async fn insert(&self, key: ToolResultCacheKey, entry: ToolResultCacheEntry) {
        if entry.is_expired() {
            return;
        }
        // A concurrent miss of the same call can have stored its result first. Both are valid.
        let _ = self
            .0
            .get_or_insert(
                &key,
                || (),
                async move |_| Ok::<_, WorkerExecutorError>(Arc::new(entry)),
            )
            .await;
    }
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub(crate) fn tool_results(&self) -> &ToolResultCache {
        &self.tool_results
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
        let files = self
            .owner_runtime_resources
            .filesystem_generation_handle()
            .ok()?
            .settled_tree()?;
        Some(ToolResultFreshness {
            files,
            wallet_generation: snapshot.wallet.generation,
        })
    }
}
