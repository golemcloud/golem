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

use async_trait::async_trait;
use golem_common::model::{ScheduleId, ScheduledAction, ShardId};
use golem_worker_executor::storage::scheduler::SchedulerStorageError;
use golem_worker_executor_test_utils::scheduler_storage_decorator::{
    InnerSchedulerStorage, SchedulerStorageDecorator,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Debug, Default)]
pub(super) struct RetentionInsertGate {
    pub hold_next: AtomicBool,
    pub arrived: Notify,
    pub rescheduled: Notify,
}

/// Leaves one retention insertion pending so the executor can be lost after its terminal commit.
#[derive(Debug)]
pub(super) struct HoldRetentionInsert {
    pub gate: Arc<RetentionInsertGate>,
}

#[async_trait]
impl SchedulerStorageDecorator for HoldRetentionInsert {
    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        id: ScheduleId,
        due: jiff::Timestamp,
        shard: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        if matches!(
            golem_common::serialization::deserialize::<ScheduledAction>(action).unwrap(),
            ScheduledAction::DeleteFinishedInvocation { .. }
        ) && self.gate.hold_next.swap(false, Ordering::SeqCst)
        {
            self.gate.arrived.notify_one();
            futures::future::pending::<()>().await;
        }
        inner.insert(id, due, shard, action).await
    }

    async fn reschedule(
        &self,
        inner: &InnerSchedulerStorage,
        id: &ScheduleId,
        owner: Uuid,
        due: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        let moved = inner.reschedule(id, owner, due, now).await?;
        if moved {
            self.gate.rescheduled.notify_one();
        }
        Ok(moved)
    }
}
