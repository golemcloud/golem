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

use crate::metrics::oplog::record_oplog_rate_limited;
use crate::model::ExecutionStatus;
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::{
    CommitLevel, DurableStreamBatchBuilder, IndexedReservedStartBuilder, OpenContext, Oplog,
    OplogAddReceipt, OplogCloseCompletion, OplogError, OplogLifecycleGuard, OplogService,
    OrderedOplogStart, RawOplogPayloadDownloadError, ReservedRawStartBuilder, ScanPage,
    StagePublication, UnreadableOplog,
};
use crate::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
use crate::storage::indexed::AgentObservationSink;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use golem_common::model::ShardEpoch;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{OplogEntry, OplogIndex, PayloadId, RawOplogPayload};
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentId, AgentMetadata, AgentStatusRecord, OwnedAgentId, ScanCursor};
use golem_common::read_only_lock;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use nonzero_ext::nonzero;
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

fn make_limiter(per_second: u32) -> DefaultDirectRateLimiter {
    let quota = Quota::per_second(NonZeroU32::new(per_second).unwrap_or(nonzero!(1u32)));
    RateLimiter::direct(quota)
}

/// Pairs a governor rate limiter with the rate it was built for, so both can
/// be swapped atomically via a single [`ArcSwap`].
struct RateLimiterState {
    rate: u64,
    limiter: DefaultDirectRateLimiter,
}

impl RateLimiterState {
    fn new(rate: u64) -> Self {
        let clamped = if rate >= AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND || rate == 0
        {
            // Placeholder — never consulted for unlimited / zero rates.
            1
        } else {
            rate.min(u32::MAX as u64) as u32
        };
        Self {
            rate,
            limiter: make_limiter(clamped),
        }
    }
}

/// A wrapper around an [`Oplog`] that rate-limits calls to [`Oplog::add`].
///
/// Each agent (worker) receives its own `RateLimitedOplog` with an independent
/// token bucket, so the limit is enforced **per agent** — analogous to
/// `max_memory_per_worker` or `per_invocation_http_call_limit`.
///
/// The rate limit (writes per second) is read dynamically from the supplied
/// [`AtomicResourceEntry`] on every `add` call. When the value changes the
/// [`RateLimiterState`] (rate + governor) is rebuilt and swapped atomically
/// via [`ArcSwap::rcu`] so the two are always consistent. When the entry
/// reports [`AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND`] the
/// governor is bypassed entirely.
///
/// All other [`Oplog`] methods are pure delegation to the inner oplog.
pub struct RateLimitedOplog {
    inner: Arc<dyn Oplog>,
    resource_entry: Arc<AtomicResourceEntry>,
    /// Current rate + governor, swapped atomically when the rate changes.
    state: Arc<ArcSwap<RateLimiterState>>,
    account_id: AccountId,
    environment_id: EnvironmentId,
}

impl RateLimitedOplog {
    pub fn new(
        inner: Arc<dyn Oplog>,
        resource_entry: Arc<AtomicResourceEntry>,
        account_id: AccountId,
        environment_id: EnvironmentId,
    ) -> Self {
        let initial_rate = resource_entry.oplog_writes_per_second();
        Self {
            inner,
            resource_entry,
            state: Arc::new(ArcSwap::from(Arc::new(RateLimiterState::new(initial_rate)))),
            account_id,
            environment_id,
        }
    }

    /// Waits for the rate limiter to grant a token, logging and recording a
    /// metric when back-pressure is actually applied.
    async fn apply_back_pressure(
        limiter: &DefaultDirectRateLimiter,
        rate: u64,
        account_id: &AccountId,
        environment_id: &EnvironmentId,
    ) {
        if limiter.check().is_err() {
            debug!(
                %account_id,
                %environment_id,
                "RateLimitedOplog: back-pressure applied (rate={rate} writes/sec)"
            );
            record_oplog_rate_limited();
        }
        limiter.until_ready().await;
    }

    /// Applies one unit of oplog-write back-pressure for the current configured rate.
    ///
    /// This is overload protection (e.g. against a misbehaving busy-loop), so it is applied per
    /// write. It MUST be invoked *after* the wrapped oplog has assigned the entry's index, never
    /// before: a pre-index `.await` here would let concurrent durable calls' `Start` entries be
    /// reordered relative to their initiation order, breaking replay determinism (see
    /// [`Oplog::add_start_with_reserved_raw_payload`]). The per-write throttling rate is unchanged
    /// by ordering it after the append.
    async fn apply_rate_limit_for(
        resource_entry: &AtomicResourceEntry,
        state: &ArcSwap<RateLimiterState>,
        account_id: &AccountId,
        environment_id: &EnvironmentId,
    ) {
        let rate = resource_entry.oplog_writes_per_second();
        if rate > 0 && rate < AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND {
            let current = state.load();
            if current.rate != rate {
                let updated = state.rcu(|current| {
                    if current.rate == rate {
                        Arc::clone(current)
                    } else {
                        Arc::new(RateLimiterState::new(rate))
                    }
                });
                Self::apply_back_pressure(&updated.limiter, rate, account_id, environment_id).await;
            } else {
                Self::apply_back_pressure(&current.limiter, rate, account_id, environment_id).await;
            }
        }
    }

    async fn apply_rate_limit(&self) {
        Self::apply_rate_limit_for(
            &self.resource_entry,
            &self.state,
            &self.account_id,
            &self.environment_id,
        )
        .await;
    }
}

impl Debug for RateLimitedOplog {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitedOplog")
            .field("rate", &self.state.load().rate)
            .finish()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl Oplog for RateLimitedOplog {
    fn retire(&self) {
        self.inner.retire();
    }

    fn is_retired(&self) -> bool {
        self.inner.is_retired()
    }

    fn closed(&self) -> OplogCloseCompletion {
        self.inner.closed()
    }

    fn task_owner(&self) -> Option<&super::WorkerTasks> {
        self.inner.task_owner()
    }

    fn enqueue_add(&self, entry: OplogEntry) -> OplogAddReceipt {
        // Reserve the inner oplog position synchronously, then apply back-pressure only while the
        // returned receipt is awaited. This preserves ordering without bypassing write limiting.
        let pending = self.inner.enqueue_add(entry);
        let resource_entry = self.resource_entry.clone();
        let state = self.state.clone();
        let account_id = self.account_id;
        let environment_id = self.environment_id;
        Box::pin(async move {
            let idx = pending.await?;
            Self::apply_rate_limit_for(&resource_entry, &state, &account_id, &environment_id).await;
            Ok(idx)
        })
    }

    async fn add_durable_stream_batch(
        &self,
        make_batch: DurableStreamBatchBuilder,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, OplogError> {
        let result = self.inner.add_durable_stream_batch(make_batch).await?;
        self.apply_rate_limit().await;
        Ok(result)
    }

    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> u64 {
        self.inner.drop_prefix(last_dropped_id).await
    }

    async fn try_drop_prefix(&self, last_dropped_id: OplogIndex) -> Result<u64, String> {
        self.inner.try_drop_prefix(last_dropped_id).await
    }

    async fn commit(
        &self,
        level: CommitLevel,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogError> {
        self.inner.commit(level).await
    }

    async fn current_oplog_index(&self) -> OplogIndex {
        self.inner.current_oplog_index().await
    }

    async fn try_current_oplog_index(&self) -> Result<OplogIndex, String> {
        self.inner.try_current_oplog_index().await
    }

    async fn raw_durable_stream_session_status(
        &self,
        session_key: &golem_common::model::durable_stream::StreamSessionKey,
    ) -> super::RawDurableStreamSessionStatus {
        self.inner
            .raw_durable_stream_session_status(session_key)
            .await
    }

    async fn last_added_non_hint_entry(&self) -> Option<OplogIndex> {
        self.inner.last_added_non_hint_entry().await
    }

    async fn wait_for_replicas(&self, replicas: u8, timeout: Duration) -> Result<bool, OplogError> {
        self.inner.wait_for_replicas(replicas, timeout).await
    }

    async fn read(&self, oplog_index: OplogIndex) -> Result<OplogEntry, UnreadableOplog> {
        self.inner.read(oplog_index).await
    }

    async fn read_exact(
        &self,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner.read_exact(oplog_index, n).await
    }

    async fn read_source(
        &self,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner.read_source(oplog_index, n).await
    }

    async fn try_read_source(
        &self,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, String> {
        self.inner.try_read_source(oplog_index, n).await
    }

    async fn length(&self) -> Result<u64, UnreadableOplog> {
        self.inner.length().await
    }

    async fn try_length(&self) -> Result<u64, String> {
        self.inner.try_length().await
    }

    async fn upload_raw_payload(&self, data: Vec<u8>) -> Result<RawOplogPayload, String> {
        self.inner.upload_raw_payload(data).await
    }

    async fn download_raw_payload(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.inner.download_raw_payload(payload_id, md5_hash).await
    }

    async fn download_raw_payload_classified(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.inner
            .download_raw_payload_classified(payload_id, md5_hash)
            .await
    }

    fn enqueue_add_pair(
        &self,
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
    ) -> super::OplogAddPairReceipt {
        let pending = self.inner.enqueue_add_pair(start, make_second);
        let resource_entry = self.resource_entry.clone();
        let state = self.state.clone();
        let account_id = self.account_id;
        let environment_id = self.environment_id;
        Box::pin(async move {
            let indices = pending.await?;
            Self::apply_rate_limit_for(&resource_entry, &state, &account_id, &environment_id).await;
            Ok(indices)
        })
    }

    async fn add_start_with_reserved_raw_payload(
        &self,
        serialized_request: Vec<u8>,
        build_start: ReservedRawStartBuilder,
    ) -> Result<OrderedOplogStart, OplogError> {
        // Order the `Start` first (the inner oplog assigns its index), then throttle. Applying
        // back-pressure before delegating would reorder concurrent calls' `Start` entries relative
        // to initiation order; see `apply_rate_limit`.
        let ordered = self
            .inner
            .add_start_with_reserved_raw_payload(serialized_request, build_start)
            .await?;
        self.apply_rate_limit().await;
        Ok(ordered)
    }

    async fn add_start_with_indexed_reserved_raw_payload(
        &self,
        build_request: IndexedReservedStartBuilder,
    ) -> Result<OrderedOplogStart, OplogError> {
        let ordered = self
            .inner
            .add_start_with_indexed_reserved_raw_payload(build_request)
            .await?;
        self.apply_rate_limit().await;
        Ok(ordered)
    }

    fn inner(&self) -> Option<Arc<dyn Oplog>> {
        Some(self.inner.clone())
    }
}

/// A thin [`OplogService`] wrapper that rate-limits [`Oplog::add`] calls on every oplog
/// instance it creates or opens.
///
/// This service sits **above** the `ForwardingOplogService` (plugin) layer. Only direct
/// worker `add` calls are throttled — checkpoint entries written by plugins inside the
/// forwarding layer use the inner oplog directly and are not counted against the rate
/// limit. However, because the rate limiter's potential sleep happens before the call
/// reaches the forwarding layer, oplog entry forwarding to plugins is correctly paced
/// by the rate limit.
///
/// `create` and `open` delegate to the inner service, then wrap the returned oplog in a
/// [`RateLimitedOplog`] that holds the per-account [`AtomicResourceEntry`] resolved from
/// [`ResourceLimits`]. The entry is shared with the background sync loop that refreshes plan
/// limits every ~60 seconds, so rate limit changes take effect automatically without reopening
/// the oplog. All other service methods are pure delegation.
pub struct RateLimitedOplogService {
    inner: Arc<dyn OplogService>,
    resource_limits: Arc<dyn ResourceLimits>,
}

impl RateLimitedOplogService {
    pub fn new(inner: Arc<dyn OplogService>, resource_limits: Arc<dyn ResourceLimits>) -> Self {
        Self {
            inner,
            resource_limits,
        }
    }

    async fn entry_for(&self, account_id: AccountId) -> Arc<AtomicResourceEntry> {
        self.resource_limits
            .initialize_account(account_id)
            .await
            .unwrap_or_else(|_| {
                // On registry error fall back to unlimited so a transient outage
                // never blocks oplog writes entirely.
                Arc::new(AtomicResourceEntry::new(
                    u64::MAX,
                    usize::MAX,
                    usize::MAX,
                    u64::MAX,
                    AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
                ))
            })
    }
}

impl std::fmt::Debug for RateLimitedOplogService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitedOplogService").finish()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogService for RateLimitedOplogService {
    async fn lock_lifecycle(&self, agent_id: &AgentId) -> OplogLifecycleGuard {
        self.inner.lock_lifecycle(agent_id).await
    }

    async fn pin_reusable(
        &self,
        lifecycle: &OplogLifecycleGuard,
        agent_id: &AgentId,
        epoch: ShardEpoch,
    ) -> Option<super::PinnedReusableOplog> {
        self.inner.pin_reusable(lifecycle, agent_id, epoch).await
    }

    fn set_seal_service(&self, service: Arc<super::SealService>) {
        self.inner.set_seal_service(service);
    }

    fn seal_service(&self) -> Option<Arc<super::SealService>> {
        self.inner.seal_service()
    }

    fn set_stream_session_index(&self, index: Arc<super::StreamSessionIndexService>) {
        self.inner.set_stream_session_index(index);
    }

    fn stream_session_index(&self) -> Option<Arc<super::StreamSessionIndexService>> {
        self.inner.stream_session_index()
    }

    async fn create_staged(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        stage_id: uuid::Uuid,
        initial_worker_metadata: AgentMetadata,
    ) -> Result<Arc<dyn Oplog>, crate::services::oplog::CreateStagedError> {
        self.inner
            .create_staged(
                owned_agent_id,
                agent_mode,
                stage_id,
                initial_worker_metadata,
            )
            .await
    }

    async fn staged_exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        stage_id: uuid::Uuid,
    ) -> Result<bool, String> {
        self.inner
            .staged_exists(owned_agent_id, agent_mode, stage_id)
            .await
    }

    async fn publish_staged(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        publication: StagePublication,
        expected_last_index: OplogIndex,
    ) -> Result<bool, String> {
        self.inner
            .publish_staged(owned_agent_id, agent_mode, publication, expected_last_index)
            .await
    }

    async fn discard_staged(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        stage_id: uuid::Uuid,
    ) -> Result<(), String> {
        self.inner
            .discard_staged(owned_agent_id, agent_mode, stage_id)
            .await
    }

    async fn create(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        initial_entry: OplogEntry,
        initial_worker_metadata: AgentMetadata,
        last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        let account_id = initial_worker_metadata.created_by;
        let environment_id = owned_agent_id.environment_id;
        let resource_entry = self.entry_for(account_id).await;
        let inner_oplog = self
            .inner
            .create(
                lifecycle,
                context,
                owned_agent_id,
                agent_mode,
                initial_entry,
                initial_worker_metadata,
                last_known_status,
                execution_status,
                shard_epoch,
            )
            .await?;
        Ok(Arc::new(RateLimitedOplog::new(
            inner_oplog,
            resource_entry,
            account_id,
            environment_id,
        )))
    }

    async fn create_fresh(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        initial_entry: OplogEntry,
        initial_worker_metadata: AgentMetadata,
        last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        let account_id = initial_worker_metadata.created_by;
        let environment_id = owned_agent_id.environment_id;
        let resource_entry = self.entry_for(account_id).await;
        let inner_oplog = self
            .inner
            .create_fresh(
                lifecycle,
                context,
                owned_agent_id,
                agent_mode,
                initial_entry,
                initial_worker_metadata,
                last_known_status,
                execution_status,
                shard_epoch,
            )
            .await?;
        Ok(Arc::new(RateLimitedOplog::new(
            inner_oplog,
            resource_entry,
            account_id,
            environment_id,
        )))
    }

    async fn open(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        last_oplog_index: Option<OplogIndex>,
        initial_worker_metadata: AgentMetadata,
        last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        let account_id = initial_worker_metadata.created_by;
        let environment_id = owned_agent_id.environment_id;
        let resource_entry = self.entry_for(account_id).await;
        let inner_oplog = self
            .inner
            .open(
                lifecycle,
                context,
                owned_agent_id,
                agent_mode,
                last_oplog_index,
                initial_worker_metadata,
                last_known_status,
                execution_status,
                shard_epoch,
            )
            .await?;
        Ok(Arc::new(RateLimitedOplog::new(
            inner_oplog,
            resource_entry,
            account_id,
            environment_id,
        )))
    }

    async fn get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.inner.get_last_index(owned_agent_id, agent_mode).await
    }

    async fn get_last_index_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.inner
            .get_last_index_present(id, mode, observation)
            .await
    }

    async fn try_get_last_index_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> Result<OplogIndex, String> {
        self.inner
            .try_get_last_index_present(id, mode, observation)
            .await
    }

    async fn try_exists_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> Result<bool, String> {
        self.inner.try_exists_present(id, mode, observation).await
    }

    async fn read_source_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner
            .read_source_present(id, mode, idx, n, observation)
            .await
    }

    async fn read_exact_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner
            .read_exact_present(id, mode, idx, n, observation)
            .await
    }

    async fn try_get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.inner
            .try_get_last_index(owned_agent_id, agent_mode)
            .await
    }

    async fn assert_owning_epoch(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        expected_epoch: ShardEpoch,
    ) -> Result<(), OplogError> {
        self.inner
            .assert_owning_epoch(owned_agent_id, agent_mode, expected_epoch)
            .await
    }

    async fn retention(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Result<OplogRetention, UnreadableOplog> {
        self.inner.retention(owned_agent_id, agent_mode).await
    }

    async fn delete(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: golem_common::model::AgentFingerprint,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), OplogError> {
        self.inner
            .delete(
                lifecycle,
                owned_agent_id,
                agent_mode,
                fingerprint,
                expected_epoch,
            )
            .await
    }

    async fn read_exact(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner
            .read_exact(owned_agent_id, agent_mode, idx, n)
            .await
    }

    async fn read_source(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner
            .read_source(owned_agent_id, agent_mode, idx, n)
            .await
    }

    async fn exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Result<bool, UnreadableOplog> {
        self.inner.exists(owned_agent_id, agent_mode).await
    }

    async fn try_exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Result<bool, String> {
        self.inner.try_exists(owned_agent_id, agent_mode).await
    }

    async fn scan_for_type(
        &self,
        environment_id: &EnvironmentId,
        type_id: TypeId,
        modes: Option<AgentMode>,
        cursor: ScanCursor,
        count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        self.inner
            .scan_for_type(environment_id, type_id, modes, cursor, count)
            .await
    }

    async fn upload_raw_payload(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        data: Vec<u8>,
    ) -> Result<RawOplogPayload, String> {
        self.inner
            .upload_raw_payload(owned_agent_id, agent_mode, data)
            .await
    }

    async fn download_raw_payload(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.inner
            .download_raw_payload(owned_agent_id, agent_mode, payload_id, md5_hash)
            .await
    }

    async fn download_raw_payload_classified(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.inner
            .download_raw_payload_classified(owned_agent_id, agent_mode, payload_id, md5_hash)
            .await
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ExecutionStatus;
    use crate::services::oplog::PrimaryOplogService;
    use crate::services::resource_limits::ResourceLimits;
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use async_trait::async_trait;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::agent::AgentMode;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::{
        AgentFingerprint, AgentId, AgentMetadata, AgentStatusRecord, OwnedAgentId, Timestamp,
    };
    use golem_common::read_only_lock;
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use std::sync::RwLock;
    use std::time::Instant;
    use test_r::test;

    test_r::enable!();

    fn make_agent_metadata(
        agent_id: AgentId,
        created_by: AccountId,
        environment_id: EnvironmentId,
    ) -> AgentMetadata {
        AgentMetadata {
            standalone_tool: None,
            component_id: golem_common::model::component::ComponentId(uuid::Uuid::nil()),
            agent_type_name: None,
            canonical_key: None,
            agent_id,
            owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
            env: vec![],
            environment_id,
            created_by,
            created_by_email: AccountEmail::new("test@golem"),
            config: Vec::new(),
            created_at: Timestamp::now_utc(),
            parent: None,
            last_known_status: AgentStatusRecord::default(),
            constructor_parameters: None,
            fingerprint: AgentFingerprint::new(),
            agent_mode: AgentMode::Durable,
            create_request: golem_common::model::oplog::CreateRequest::new(
                golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                None,
                golem_common::model::caller::Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
        }
    }

    /// [`ResourceLimits`] stub that always returns the same pre-seeded entry
    /// regardless of account. Allows tests to inject a specific rate directly.
    struct FixedResourceLimits {
        entry: Arc<AtomicResourceEntry>,
    }

    #[async_trait]
    #[golem_async_trait::region_simple]
    impl ResourceLimits for FixedResourceLimits {
        async fn initialize_account(
            &self,
            _account_id: AccountId,
        ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
            Ok(self.entry.clone())
        }
    }

    fn make_entry(writes_per_second: u64) -> Arc<AtomicResourceEntry> {
        let entry = Arc::new(AtomicResourceEntry::new(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
        ));
        entry.set_oplog_writes_per_second(writes_per_second);
        entry
    }

    fn resource_limits_with_rate(writes_per_second: u64) -> Arc<dyn ResourceLimits> {
        Arc::new(FixedResourceLimits {
            entry: make_entry(writes_per_second),
        })
    }

    fn resource_limits_with_entry(entry: Arc<AtomicResourceEntry>) -> Arc<dyn ResourceLimits> {
        Arc::new(FixedResourceLimits { entry })
    }

    async fn make_oplog(resource_limits: Arc<dyn ResourceLimits>) -> Arc<dyn Oplog> {
        let indexed = Arc::new(InMemoryIndexedStorage::new());
        let blob = Arc::new(InMemoryBlobStorage::new());
        let service = RateLimitedOplogService::new(
            Arc::new(
                PrimaryOplogService::new(
                    indexed,
                    blob,
                    1,
                    1,
                    4096,
                    32,
                    golem_common::model::RetryConfig::default(),
                )
                .await,
            ),
            resource_limits,
        );

        let account_id = AccountId::new();
        let env_id = EnvironmentId::new();
        let agent_id = AgentId::from_parts(7, 1);
        let owned = OwnedAgentId::new(env_id, &agent_id);

        let last_known_status = read_only_lock::arc_swap::ReadOnlyView::new(Arc::new(
            arc_swap::ArcSwap::from_pointee(AgentStatusRecord::default()),
        ));
        let execution_status = read_only_lock::std::ReadOnlyLock::new(Arc::new(RwLock::new(
            ExecutionStatus::Suspended {
                agent_mode: AgentMode::Durable,
                timestamp: Timestamp::now_utc(),
            },
        )));

        service
            .open(
                &mut service.lock_lifecycle(&owned.agent_id).await,
                &mut OpenContext::default(),
                &owned,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, env_id),
                last_known_status,
                execution_status,
                None,
            )
            .await
            .unwrap()
    }

    fn dummy_entry() -> OplogEntry {
        OplogEntry::grow_memory(1)
    }

    // When writes exceed the configured rate, subsequent adds are delayed.
    // With a 5/sec rate and a burst of 15 writes, the governor will exhaust the
    // initial burst of 5 immediately, then must wait ~2 more seconds to emit
    // the remaining 10. Total elapsed must be >= 1.5 s (conservative bound).
    #[test]
    async fn rate_limit_slows_down_writes_that_exceed_the_quota() {
        let oplog = make_oplog(resource_limits_with_rate(5)).await;

        let start = Instant::now();
        for _ in 0..15 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed >= Duration::from_millis(1500),
            "Expected at least 1.5s for 15 writes at 5/sec (burst=5), got {elapsed:?}"
        );
    }

    // When the rate is UNLIMITED_OPLOG_WRITES_PER_SECOND, writes complete with
    // no meaningful delay — well under 100 ms for 100 entries.
    #[test]
    async fn unlimited_rate_has_no_meaningful_delay() {
        let oplog = make_oplog(resource_limits_with_rate(
            AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
        ))
        .await;

        let start = Instant::now();
        for _ in 0..100 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(100),
            "Expected unlimited writes to complete in under 100ms, got {elapsed:?}"
        );
    }

    // A rate of 0 is treated as unlimited (same as the proto3 default
    // normalisation) — writes must complete with no meaningful delay.
    #[test]
    async fn zero_rate_is_treated_as_unlimited() {
        let oplog = make_oplog(resource_limits_with_rate(0)).await;

        let start = Instant::now();
        for _ in 0..100 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(100),
            "Expected rate=0 (unlimited) writes to complete in under 100ms, got {elapsed:?}"
        );
    }

    // Lowering the rate at runtime (unlimited -> 5/sec) takes effect on
    // subsequent `add` calls: the governor is rebuilt and back-pressure kicks in.
    #[test]
    async fn dynamic_rate_change_from_unlimited_to_limited() {
        let entry = make_entry(AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND);
        let oplog = make_oplog(resource_limits_with_entry(entry.clone())).await;

        // Unlimited — should be fast.
        let start = Instant::now();
        for _ in 0..20 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let fast_elapsed = start.elapsed();
        assert!(
            fast_elapsed < Duration::from_millis(100),
            "Expected unlimited writes to be fast, got {fast_elapsed:?}"
        );

        // Switch to 5/sec at runtime.
        entry.set_oplog_writes_per_second(5);

        // 15 writes at 5/sec (burst=5) must take >= 1.5 s.
        let start = Instant::now();
        for _ in 0..15 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let slow_elapsed = start.elapsed();
        assert!(
            slow_elapsed >= Duration::from_millis(1500),
            "Expected at least 1.5s after lowering rate to 5/sec, got {slow_elapsed:?}"
        );
    }

    // Raising the rate at runtime (5/sec -> unlimited) takes effect on
    // subsequent `add` calls: the governor is bypassed and writes fly through.
    #[test]
    async fn dynamic_rate_change_from_limited_to_unlimited() {
        let entry = make_entry(5);
        let oplog = make_oplog(resource_limits_with_entry(entry.clone())).await;

        // 15 writes at 5/sec — must be slow.
        let start = Instant::now();
        for _ in 0..15 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let slow_elapsed = start.elapsed();
        assert!(
            slow_elapsed >= Duration::from_millis(1500),
            "Expected at least 1.5s at 5/sec, got {slow_elapsed:?}"
        );

        // Switch to unlimited at runtime.
        entry.set_oplog_writes_per_second(AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND);

        // 100 writes at unlimited — should be fast.
        let start = Instant::now();
        for _ in 0..100 {
            oplog.add(dummy_entry()).await.unwrap();
        }
        let fast_elapsed = start.elapsed();
        assert!(
            fast_elapsed < Duration::from_millis(100),
            "Expected unlimited writes to be fast after raising rate, got {fast_elapsed:?}"
        );
    }

    // Through the rate-limited wrapper (a finite rate, so the back-pressure code path runs), the
    // Start-ordering primitive still assigns indices in initiation order and defers a large request
    // upload that the leaf oplog's commit barrier makes durable — proving the rate limiter applies
    // back-pressure *after* delegation (index assignment), not before.
    #[test]
    async fn reserved_start_through_rate_limiter_is_ordered_and_durable() {
        use crate::services::oplog::OplogOps;
        use golem_common::model::oplog::host_functions::HostFunctionName;
        use golem_common::model::oplog::{DurableFunctionType, HostRequest, OplogPayload};
        use golem_common::schema::{FromSchema, IntoTypedSchemaValue};

        let oplog = make_oplog(resource_limits_with_rate(1000)).await;

        // make_oplog uses max_payload_size = 4096, so this is stored externally (deferred upload).
        let large_payload = vec![7u8; 64 * 1024];
        let large_request =
            HostRequest::Custom(large_payload.clone().into_typed_schema_value().unwrap());
        let small_request = HostRequest::Custom("small".into_typed_schema_value().unwrap());

        let base = oplog.current_oplog_index().await;

        let build_start = |function_name: HostFunctionName| {
            move |request_payload| OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name,
                invocation_id: None,
                observational_owner: None,
                request: Some(request_payload),
                durable_function_type: DurableFunctionType::ReadRemote,
                span_started: None,
                denial: None,
            }
        };

        // Initiate the large (deferred-upload) call first, then the small one. Deliberately drop the
        // large call's `PendingUpload` without awaiting it: the leaf commit barrier must still make
        // the external blob durable.
        let (large_idx, _pending) = oplog
            .add_start_with_reserved_payload(
                large_request,
                build_start(HostFunctionName::Custom("large".to_string())),
            )
            .await
            .unwrap();
        let (small_idx, small_pending) = oplog
            .add_start_with_reserved_payload(
                small_request,
                build_start(HostFunctionName::Custom("small".to_string())),
            )
            .await
            .unwrap();

        // Initiation order is preserved through the wrapper stack.
        assert_eq!(large_idx, base.next());
        assert_eq!(small_idx, large_idx.next());
        // An inline payload is already durable.
        small_pending.wait().await.unwrap();

        oplog.commit(CommitLevel::Always).await.unwrap();

        // Read back from storage (no in-memory cache) and confirm the large request is external and
        // its deferred blob upload became durable via the commit barrier.
        let large_entry = oplog.read(large_idx).await.unwrap();
        let large_stored = match large_entry {
            OplogEntry::Start {
                request: Some(payload),
                ..
            } => {
                assert!(
                    matches!(payload, OplogPayload::External { .. }),
                    "a large reserved request must be stored externally"
                );
                payload
            }
            other => panic!("unexpected entry: {other:?}"),
        };
        let downloaded: HostRequest = oplog.download_payload(large_stored).await.unwrap();
        match downloaded {
            HostRequest::Custom(vnt) => {
                assert_eq!(Vec::<u8>::from_value(vnt.value()).unwrap(), large_payload);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }
}
