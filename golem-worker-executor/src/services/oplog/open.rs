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

#[derive(Clone)]
pub struct OplogShutdownHandle {
    fence: Arc<dyn Fn() + Send + Sync>,
    close_and_wait: Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>,
}

impl OplogShutdownHandle {
    pub fn new(
        fence: impl Fn() + Send + Sync + 'static,
        close_and_wait: impl Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            fence: Arc::new(fence),
            close_and_wait: Arc::new(close_and_wait),
        }
    }

    pub fn from_completion(completion: OplogCloseCompletion) -> Self {
        Self::new(|| {}, move || completion.clone().boxed())
    }

    pub fn fence(&self) {
        (self.fence)();
    }

    pub async fn close_and_wait(&self) -> Result<(), String> {
        (self.close_and_wait)().await
    }
}
pub type OplogCloseCompletion = Shared<BoxFuture<'static, Result<(), String>>>;

struct OpenOplogEntry {
    oplog: Weak<dyn Oplog>,
    closed: OplogCloseCompletion,
    /// The epoch the opener that constructed this handle asked it to assert.
    requested_epoch: Option<ShardEpoch>,
}

type OplogSlot = Arc<Mutex<Option<OpenOplogEntry>>>;

/// A writable cached handle selected while its logical lifecycle is locked.
pub struct PinnedReusableOplog {
    oplog: Arc<dyn Oplog>,
    slot: OplogSlot,
    lifecycle_slot: OplogSlot,
    guard_token: Weak<()>,
    epoch: ShardEpoch,
}

impl PinnedReusableOplog {
    pub fn retire(&self) {
        self.oplog.retire();
    }

    pub fn is_live(&self) -> bool {
        self.guard_token.strong_count() != 0
            && !self.oplog.is_retired()
            && self.oplog.shard_epoch() == Some(self.epoch)
            && can_reuse(&*self.oplog, Some(self.epoch), Some(self.epoch))
    }

    pub async fn validate(&self, lifecycle: &OplogLifecycleGuard) -> bool {
        let lifecycle_slot = OwnedMutexGuard::mutex(lifecycle.slot.as_ref().unwrap());
        if !Weak::ptr_eq(&self.guard_token, &Arc::downgrade(&lifecycle.guard_token))
            || !Arc::ptr_eq(&self.lifecycle_slot, lifecycle_slot)
            || !self.is_live()
        {
            return false;
        }
        let matches = |entry: &Option<OpenOplogEntry>| {
            entry.as_ref().is_some_and(|entry| {
                entry.requested_epoch == Some(self.epoch)
                    && entry
                        .oplog
                        .upgrade()
                        .is_some_and(|oplog| Arc::ptr_eq(&oplog, &self.oplog))
            })
        };
        let same_entry = if Arc::ptr_eq(&self.slot, lifecycle_slot) {
            matches(lifecycle.slot.as_ref().unwrap())
        } else {
            matches(&*self.slot.lock().await)
        };
        same_entry && self.is_live()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OplogOpenPurpose {
    Activation,
    Archive,
    Delete,
}

/// Exclusive ownership of a logical oplog's cold lifecycle. The primary service owns the slot;
/// wrapper construction uses the same guard, including when no primary handle exists yet.
pub struct OplogLifecycleGuard {
    agent_id: AgentId,
    slot: Option<OwnedMutexGuard<Option<OpenOplogEntry>>>,
    guard_token: Arc<()>,
    owner: OpenOplogs,
    open_purpose: OplogOpenPurpose,
    read_attempt: Option<Arc<super::OplogReadAttempt>>,
    construction_observation: Option<Arc<crate::storage::indexed::AgentObservationSink>>,
}

impl OplogLifecycleGuard {
    pub fn set_read_attempt(&mut self, attempt: Option<Arc<super::OplogReadAttempt>>) {
        self.read_attempt = attempt;
        self.construction_observation = None;
    }

    pub fn read_attempt(&self) -> Option<&Arc<super::OplogReadAttempt>> {
        self.read_attempt.as_ref()
    }

    pub fn set_construction_observation(
        &mut self,
        observation: Arc<crate::storage::indexed::AgentObservationSink>,
    ) {
        self.construction_observation = Some(observation);
    }

    pub fn construction_observation(
        &self,
    ) -> Option<&Arc<crate::storage::indexed::AgentObservationSink>> {
        self.construction_observation.as_ref().or_else(|| {
            self.read_attempt
                .as_ref()
                .map(|attempt| &attempt.observation)
        })
    }

    pub fn assert_agent(&self, agent_id: &AgentId) {
        assert_eq!(&self.agent_id, agent_id);
    }

    pub(crate) fn set_open_purpose(&mut self, purpose: OplogOpenPurpose) {
        self.open_purpose = purpose;
    }

    pub(crate) fn open_purpose(&self) -> OplogOpenPurpose {
        self.open_purpose
    }
}

impl Drop for OplogLifecycleGuard {
    fn drop(&mut self) {
        let guard = self.slot.take().unwrap();
        let slot = OwnedMutexGuard::mutex(&guard).clone();
        drop(guard);
        self.owner.release_if_unused(&self.agent_id, &slot);
    }
}

#[derive(Clone)]
pub struct OpenOplogs {
    oplogs: Cache<AgentId, (), OplogSlot, ()>,
}

impl OpenOplogs {
    pub fn new(name: &'static str) -> Self {
        Self {
            oplogs: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                name,
            ),
        }
    }

    async fn slot(&self, agent_id: &AgentId) -> OplogSlot {
        self.oplogs
            .get_or_insert_simple(agent_id, || async { Ok(Arc::new(Mutex::new(None))) })
            .await
            .unwrap()
    }

    pub async fn lock_lifecycle(&self, agent_id: &AgentId) -> OplogLifecycleGuard {
        let slot = self.slot(agent_id).await.lock_owned().await;
        OplogLifecycleGuard {
            agent_id: *agent_id,
            slot: Some(slot),
            guard_token: Arc::new(()),
            owner: self.clone(),
            open_purpose: OplogOpenPurpose::Activation,
            read_attempt: None,
            construction_observation: None,
        }
    }

    fn release_if_unused(&self, agent_id: &AgentId, slot: &OplogSlot) {
        // Every waiter and live handle owns a slot reference. Removing the last unused slot
        // cannot split waiters between two locks or let an old handle evict its replacement.
        self.oplogs.remove_if_cached_sync(agent_id, |current| {
            Arc::ptr_eq(current, slot)
                && Arc::strong_count(current) == 2
                && current.try_lock().is_ok_and(|entry| {
                    entry
                        .as_ref()
                        .is_none_or(|entry| entry.closed.peek().is_some())
                })
        });
    }

    pub async fn pin_reusable(
        &self,
        lifecycle: &OplogLifecycleGuard,
        agent_id: &AgentId,
        epoch: ShardEpoch,
    ) -> Option<PinnedReusableOplog> {
        lifecycle.assert_agent(agent_id);
        let slot = self.slot(agent_id).await;
        let lifecycle_slot = OwnedMutexGuard::mutex(lifecycle.slot.as_ref().unwrap()).clone();
        let select = |entry: &Option<OpenOplogEntry>| {
            let entry = entry.as_ref()?;
            let oplog = entry.oplog.upgrade()?;
            (entry.requested_epoch == Some(epoch)
                && oplog.shard_epoch() == Some(epoch)
                && !oplog.is_retired()
                && can_reuse(&*oplog, entry.requested_epoch, Some(epoch)))
            .then_some(oplog)
        };
        let oplog = if Arc::ptr_eq(&slot, &lifecycle_slot) {
            select(lifecycle.slot.as_ref().unwrap())
        } else {
            select(&*slot.lock().await)
        }?;
        let pin = PinnedReusableOplog {
            oplog,
            slot,
            lifecycle_slot,
            guard_token: Arc::downgrade(&lifecycle.guard_token),
            epoch,
        };
        pin.validate(lifecycle).await.then_some(pin)
    }

    pub async fn get_or_open(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        agent_id: &AgentId,
        constructor: impl OplogConstructor,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        lifecycle.assert_agent(agent_id);
        let requested_epoch = constructor.shard_epoch();
        let slot = self.slot(agent_id).await;
        if let Some(pin) = lifecycle
            .read_attempt()
            .and_then(|attempt| attempt.reusable())
        {
            return if Arc::ptr_eq(&slot, &pin.slot)
                && requested_epoch == Some(pin.epoch)
                && lifecycle.read_attempt().unwrap().reusable_is_live()
                && pin.validate(lifecycle).await
            {
                Ok(pin.oplog.clone())
            } else {
                Err(super::OplogReadAttempt::invalidated())
            };
        }
        let is_primary = Arc::ptr_eq(
            &slot,
            OwnedMutexGuard::mutex(lifecycle.slot.as_ref().unwrap()),
        );
        // Wrapper slots are only reached under the primary lifecycle guard. Their nested
        // locks protect cached handles during construction, not independent lifecycles.
        let mut wrapper_slot = if is_primary {
            None
        } else {
            Some(slot.lock().await)
        };
        let cached = if let Some(wrapper) = &wrapper_slot {
            wrapper.as_ref()
        } else {
            lifecycle.slot.as_ref().unwrap().as_ref()
        };
        match cached.and_then(|entry| entry.oplog.upgrade()) {
            Some(oplog) if !oplog.is_retired() => {
                let opened_with = cached.and_then(|entry| entry.requested_epoch);
                if can_reuse(&*oplog, opened_with, requested_epoch) {
                    return Ok(oplog);
                }
                // Replaced without waiting for it to close: see `can_reuse`.
            }
            live => {
                if let Some(oplog) = live {
                    oplog.retire();
                }
                if let Some(cached) = cached {
                    // Completion, including an error, proves the old layer no longer owns running
                    // work. The new attempt reloads persisted state rather than inheriting the old
                    // error.
                    let _ = cached.closed.clone().await;
                }
            }
        }
        let owner = self.clone();
        let close_agent_id = *agent_id;
        let close_slot = slot.clone();
        let close = Box::new(move || owner.release_if_unused(&close_agent_id, &close_slot));
        // A failed open caches nothing: the slot keeps what it held, and the next open tries again.
        let oplog = constructor.create_oplog(lifecycle, close).await?;
        let closed = oplog.closed();
        let entry = Some(OpenOplogEntry {
            oplog: Arc::downgrade(&oplog),
            closed: closed.clone(),
            requested_epoch,
        });
        if let Some(wrapper) = &mut wrapper_slot {
            **wrapper = entry;
        } else {
            **lifecycle.slot.as_mut().unwrap() = entry;
        }
        // Retain the cache slot until asynchronous last-handle cleanup finishes, even when
        // nobody reopens it. A cold open that wins this race awaits the same completion above.
        let owner = self.clone();
        let agent_id = *agent_id;
        let cleanup_slot = slot.clone();
        tokio::spawn(async move {
            let _ = closed.await;
            owner.release_if_unused(&agent_id, &cleanup_slot);
        });
        Ok(oplog)
    }
}

/// Whether a live cached handle can be handed to an opener asking for `requested`. It cannot,
/// and is replaced, when:
/// - it is fenced: the storage refused one of its writes, so every later one is refused too;
/// - or it belongs to an older ownership generation: `requested` is newer than the epoch it was
///   opened with (`None` is older than any epoch). The replacement records the newer epoch, on
///   the primary oplog or, for an ephemeral oplog, on its archive layers.
///
/// A replaced handle may still be held by a worker that is stopping, so nobody waits for it to
/// close; it keeps any background work, such as an archive transfer, until its holder drops it.
/// An equal or older request gets the cached handle, so no two live handles assert one epoch.
fn can_reuse(
    oplog: &dyn Oplog,
    opened_with: Option<ShardEpoch>,
    requested: Option<ShardEpoch>,
) -> bool {
    let fenced = oplog.fence().is_some();
    let older_generation = requested > opened_with;
    !fenced && !older_generation
}

impl Debug for OpenOplogs {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOplogs").finish()
    }
}

#[async_trait]
pub trait OplogConstructor: Send {
    async fn create_oplog(
        self,
        lifecycle: &mut OplogLifecycleGuard,
        close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError>;

    /// The epoch the oplog this constructor builds is asked to assert, or `None` when it asserts
    /// none. The open-oplog cache compares it with the epoch a cached
    /// handle was opened with, so it has no default: a layer that left it out would hand an
    /// older generation's handle to every newer opener.
    fn shard_epoch(&self) -> Option<ShardEpoch>;
}
