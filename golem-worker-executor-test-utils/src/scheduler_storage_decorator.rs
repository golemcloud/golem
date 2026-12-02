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

//! A test double for the executor's scheduler storage: a decorator that changes some
//! `SchedulerStorage` operations and passes the others to the real storage.

use async_trait::async_trait;
use golem_common::model::{ScheduleId, ShardAssignment, ShardId};
use golem_worker_executor::storage::scheduler::{
    ClaimedScheduledAction, SchedulerStorage, SchedulerStorageError,
};
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The scheduler storage that a decorator wraps.
pub type InnerSchedulerStorage = dyn SchedulerStorage + Send + Sync;

/// The value type of `TestExecutorOverrides::wrap_scheduler_storage`.
pub type WrapSchedulerStorage =
    dyn Fn(Arc<InnerSchedulerStorage>) -> Arc<InnerSchedulerStorage> + Send + Sync;

/// Changes some operations of the executor's scheduler storage. Each method gets the real storage
/// as `inner`; by default it passes the call to it unchanged, so a decorator writes only the
/// operations it changes.
#[async_trait]
pub trait SchedulerStorageDecorator: Debug + Send + Sync + 'static {
    /// The value of `TestExecutorOverrides::wrap_scheduler_storage` that runs this decorator over
    /// the executor's scheduler storage.
    fn wrap_scheduler_storage(self: Arc<Self>) -> Arc<WrapSchedulerStorage>
    where
        Self: Sized,
    {
        Arc::new(move |inner| {
            Arc::new(DecoratedSchedulerStorage {
                decorator: self.clone(),
                inner,
            })
        })
    }

    async fn insert(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: ScheduleId,
        due_at: jiff::Timestamp,
        shard_id: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        inner.insert(schedule_id, due_at, shard_id, action).await
    }

    async fn cancel(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
    ) -> Result<(), SchedulerStorageError> {
        inner.cancel(schedule_id).await
    }

    async fn get_action(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
    ) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
        inner.get_action(schedule_id).await
    }

    async fn replace_action(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        expected_action: &[u8],
        action: &[u8],
        due_at: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        inner
            .replace_action(schedule_id, expected_action, action, due_at)
            .await
    }

    async fn claim_due(
        &self,
        inner: &InnerSchedulerStorage,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        lease_ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        inner.claim_due(now, assignment, limit, lease_ttl).await
    }

    async fn count_due(
        &self,
        inner: &InnerSchedulerStorage,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
    ) -> Result<u64, SchedulerStorageError> {
        inner.count_due(now, assignment).await
    }

    async fn extend_lease(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        lease_until: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        inner
            .extend_lease(schedule_id, lease_owner, lease_until, now)
            .await
    }

    async fn ack(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        inner.ack(schedule_id, lease_owner, now).await
    }

    async fn reschedule(
        &self,
        inner: &InnerSchedulerStorage,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        due_at: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        inner
            .reschedule(schedule_id, lease_owner, due_at, now)
            .await
    }
}

/// The executor's scheduler storage, with the operations of `decorator` in front of it.
#[derive(Debug)]
pub struct DecoratedSchedulerStorage<D: SchedulerStorageDecorator> {
    decorator: Arc<D>,
    inner: Arc<InnerSchedulerStorage>,
}

#[async_trait]
impl<D: SchedulerStorageDecorator> SchedulerStorage for DecoratedSchedulerStorage<D> {
    async fn insert(
        &self,
        schedule_id: ScheduleId,
        due_at: jiff::Timestamp,
        shard_id: ShardId,
        action: &[u8],
    ) -> Result<(), SchedulerStorageError> {
        self.decorator
            .insert(&*self.inner, schedule_id, due_at, shard_id, action)
            .await
    }

    async fn cancel(&self, schedule_id: &ScheduleId) -> Result<(), SchedulerStorageError> {
        self.decorator.cancel(&*self.inner, schedule_id).await
    }

    async fn get_action(
        &self,
        schedule_id: &ScheduleId,
    ) -> Result<Option<Vec<u8>>, SchedulerStorageError> {
        self.decorator.get_action(&*self.inner, schedule_id).await
    }

    async fn replace_action(
        &self,
        schedule_id: &ScheduleId,
        expected_action: &[u8],
        action: &[u8],
        due_at: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.decorator
            .replace_action(&*self.inner, schedule_id, expected_action, action, due_at)
            .await
    }

    async fn claim_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
        limit: u32,
        lease_ttl: Duration,
    ) -> Result<Vec<ClaimedScheduledAction>, SchedulerStorageError> {
        self.decorator
            .claim_due(&*self.inner, now, assignment, limit, lease_ttl)
            .await
    }

    async fn count_due(
        &self,
        now: jiff::Timestamp,
        assignment: &ShardAssignment,
    ) -> Result<u64, SchedulerStorageError> {
        self.decorator
            .count_due(&*self.inner, now, assignment)
            .await
    }

    async fn extend_lease(
        &self,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        lease_until: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.decorator
            .extend_lease(&*self.inner, schedule_id, lease_owner, lease_until, now)
            .await
    }

    async fn ack(
        &self,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.decorator
            .ack(&*self.inner, schedule_id, lease_owner, now)
            .await
    }

    async fn reschedule(
        &self,
        schedule_id: &ScheduleId,
        lease_owner: Uuid,
        due_at: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<bool, SchedulerStorageError> {
        self.decorator
            .reschedule(&*self.inner, schedule_id, lease_owner, due_at, now)
            .await
    }
}
