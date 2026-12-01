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

use super::{AdditionalTestDeps, TestOplog};
use async_trait::async_trait;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{OplogEntry, OplogIndex, PayloadId, RawOplogPayload};
use golem_common::model::type_id::TypeId;
use golem_common::model::{
    AgentId, AgentMetadata, AgentStatusRecord, OwnedAgentId, ScanCursor, ShardEpoch,
};
use golem_common::read_only_lock;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_worker_executor::model::ExecutionStatus;
use golem_worker_executor::services::oplog::retention::OplogRetention;
use golem_worker_executor::services::oplog::{
    OpenContext, Oplog, OplogError, OplogLifecycleGuard, OplogService,
    RawOplogPayloadDownloadError, ScanPage, StagePublication, UnreadableOplog,
};
use golem_worker_executor::services::stream_session_index::StreamSessionIndexService;
use golem_worker_executor::storage::indexed::AgentObservationSink;
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};
use std::sync::Arc;

pub(super) struct OplogFixtureService {
    inner: Arc<dyn OplogService>,
    deps: AdditionalTestDeps,
    wrap_handles: bool,
}

impl OplogFixtureService {
    pub(super) fn new(
        inner: Arc<dyn OplogService>,
        deps: AdditionalTestDeps,
        wrap_handles: bool,
    ) -> Self {
        Self {
            inner,
            deps,
            wrap_handles,
        }
    }

    fn handle(&self, id: &OwnedAgentId, inner: Arc<dyn Oplog>) -> Arc<dyn Oplog> {
        if self.wrap_handles {
            Arc::new(TestOplog::new(id.clone(), inner, self.deps.clone()))
        } else {
            inner
        }
    }
}

impl Debug for OplogFixtureService {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OplogFixtureService")
            .field("inner", &self.inner)
            .finish()
    }
}

#[async_trait]
impl OplogService for OplogFixtureService {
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

    async fn read_source_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        index: OplogIndex,
        count: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner
            .read_source_present(id, mode, index, count, observation)
            .await
    }

    async fn read_exact_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        index: OplogIndex,
        count: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.deps.record_oplog_call(id, "service_read_exact");
        self.inner
            .read_exact_present(id, mode, index, count, observation)
            .await
    }

    async fn try_exists_present(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> Result<bool, String> {
        self.deps.record_oplog_call(id, "exists");
        self.inner.try_exists_present(id, mode, observation).await
    }

    async fn lock_lifecycle(&self, id: &AgentId) -> OplogLifecycleGuard {
        let gate = {
            let mut gates = self.deps.oplog_lifecycle_after_open_gates.lock().unwrap();
            if gates.get(id).is_some_and(|(armed, _)| *armed) {
                gates.remove(id).map(|(_, gate)| gate)
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        self.inner.lock_lifecycle(id).await
    }

    async fn pin_reusable(
        &self,
        lifecycle: &OplogLifecycleGuard,
        agent_id: &AgentId,
        epoch: ShardEpoch,
    ) -> Option<golem_worker_executor::services::oplog::PinnedReusableOplog> {
        self.inner.pin_reusable(lifecycle, agent_id, epoch).await
    }

    fn set_seal_service(&self, service: Arc<golem_worker_executor::services::oplog::SealService>) {
        self.inner.set_seal_service(service);
    }

    fn seal_service(&self) -> Option<Arc<golem_worker_executor::services::oplog::SealService>> {
        self.inner.seal_service()
    }

    fn set_stream_session_index(&self, index: Arc<StreamSessionIndexService>) {
        self.inner.set_stream_session_index(index)
    }

    fn stream_session_index(&self) -> Option<Arc<StreamSessionIndexService>> {
        self.inner.stream_session_index()
    }

    async fn create_staged(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        stage: uuid::Uuid,
        metadata: AgentMetadata,
    ) -> Result<Arc<dyn Oplog>, golem_worker_executor::services::oplog::CreateStagedError> {
        let writer = self.inner.create_staged(id, mode, stage, metadata).await?;
        Ok(self.handle(id, writer))
    }

    async fn staged_exists(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        stage: uuid::Uuid,
    ) -> Result<bool, String> {
        self.inner.staged_exists(id, mode, stage).await
    }

    async fn publish_staged(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        publication: StagePublication,
        last: OplogIndex,
    ) -> Result<bool, String> {
        self.inner.publish_staged(id, mode, publication, last).await
    }

    async fn discard_staged(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        stage: uuid::Uuid,
    ) -> Result<(), String> {
        self.inner.discard_staged(id, mode, stage).await
    }

    async fn create(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        id: &OwnedAgentId,
        mode: AgentMode,
        initial: OplogEntry,
        metadata: AgentMetadata,
        status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        self.deps.record_oplog_call(id, "create");
        Ok(self.handle(
            id,
            self.inner
                .create(
                    lifecycle, context, id, mode, initial, metadata, status, execution, epoch,
                )
                .await?,
        ))
    }

    async fn create_fresh(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        id: &OwnedAgentId,
        mode: AgentMode,
        initial: OplogEntry,
        metadata: AgentMetadata,
        status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        self.deps.record_oplog_call(id, "create_fresh");
        Ok(self.handle(
            id,
            self.inner
                .create_fresh(
                    lifecycle, context, id, mode, initial, metadata, status, execution, epoch,
                )
                .await?,
        ))
    }

    async fn open(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        id: &OwnedAgentId,
        mode: AgentMode,
        last: Option<OplogIndex>,
        metadata: AgentMetadata,
        status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        let oplog = self
            .inner
            .open(
                lifecycle, context, id, mode, last, metadata, status, execution, epoch,
            )
            .await?;
        if let Some((armed, _)) = self
            .deps
            .oplog_lifecycle_after_open_gates
            .lock()
            .unwrap()
            .get_mut(&id.agent_id)
        {
            *armed = true;
        }
        Ok(self.handle(id, oplog))
    }

    async fn get_last_index(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.inner.get_last_index(id, mode).await
    }

    async fn try_get_last_index(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.inner.try_get_last_index(id, mode).await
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
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: golem_common::model::AgentFingerprint,
        epoch: Option<ShardEpoch>,
    ) -> Result<(), OplogError> {
        let gate = self
            .deps
            .oplog_delete_gates
            .lock()
            .unwrap()
            .remove(&(id.clone(), mode));
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        self.inner
            .delete(lifecycle, id, mode, fingerprint, epoch)
            .await
    }

    async fn assert_owning_epoch(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
    ) -> Result<(), OplogError> {
        self.inner.assert_owning_epoch(id, mode, epoch).await
    }

    async fn read_exact(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        index: OplogIndex,
        count: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.deps.record_oplog_call(id, "service_read_exact");
        self.inner.read_exact(id, mode, index, count).await
    }

    async fn read_source(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        index: OplogIndex,
        count: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.inner.read_source(id, mode, index, count).await
    }

    async fn exists(&self, id: &OwnedAgentId, mode: AgentMode) -> Result<bool, UnreadableOplog> {
        self.deps.record_oplog_call(id, "exists");
        self.inner.exists(id, mode).await
    }

    async fn try_exists(&self, id: &OwnedAgentId, mode: AgentMode) -> Result<bool, String> {
        self.deps.record_oplog_call(id, "exists");
        self.inner.try_exists(id, mode).await
    }

    async fn scan_for_type(
        &self,
        environment: &EnvironmentId,
        type_id: TypeId,
        mode: Option<AgentMode>,
        cursor: ScanCursor,
        count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        self.inner
            .scan_for_type(environment, type_id, mode, cursor, count)
            .await
    }

    async fn upload_raw_payload(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        data: Vec<u8>,
    ) -> Result<RawOplogPayload, String> {
        self.inner.upload_raw_payload(id, mode, data).await
    }

    async fn download_raw_payload(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        payload: PayloadId,
        hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.inner
            .download_raw_payload(id, mode, payload, hash)
            .await
    }

    async fn download_raw_payload_classified(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        payload: PayloadId,
        hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.inner
            .download_raw_payload_classified(id, mode, payload, hash)
            .await
    }
}
