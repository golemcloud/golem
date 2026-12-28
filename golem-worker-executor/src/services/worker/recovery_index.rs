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
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};

const EPOCH: &str = "epoch";
const CLAIM_ATTEMPTS: usize = 8;

/// Persistent recovery membership. Ownership claims preserve every exact incarnation member.
pub struct RecoveryIndex {
    storage: Arc<dyn KeyValueStorage + Send + Sync>,
    locks: StdMutex<HashMap<OwnedAgentId, Weak<SourceLocks>>>,
    supervisor_started: AtomicBool,
    changed: tokio::sync::Notify,
}

/// The locks of one source agent on this executor.
pub struct SourceLocks {
    membership: Arc<AsyncMutex<()>>,
    /// The revert generation of the source. A cancellation relay holds it shared while it is in
    /// flight; a revert takes it exclusively, so it waits for those relays, and increments it.
    relays: Arc<RwLock<u64>>,
}

/// The source revert generation under which a pending cancellation was read from the status.
/// It keeps the source's locks, so a later revert increments this same generation.
#[derive(Clone)]
pub struct RelayGeneration {
    locks: Arc<SourceLocks>,
    generation: u64,
}

/// Held while a cancellation relay is in flight. A source revert waits for it.
pub struct RelayLease {
    _guard: OwnedRwLockReadGuard<u64>,
}

impl RelayGeneration {
    /// Fails when a source revert followed the read of the cancellation, because the revert can
    /// have removed its intent. Recovery then reads the status again.
    pub async fn lease(&self) -> Result<RelayLease, WorkerExecutorError> {
        let guard = self.locks.relays.clone().read_owned().await;
        if *guard != self.generation {
            return Err(WorkerExecutorError::runtime(
                "A source revert followed the read of the cancellation",
            ));
        }
        Ok(RelayLease { _guard: guard })
    }
}

/// Serializes one agent's membership changes, including storage retries, across worker shells.
/// A source intent writer retains this guard through registration, commit and status publication.
pub struct RecoveryIndexGuard {
    index: Arc<RecoveryIndex>,
    member: RunningWorker,
    shard_id: ShardId,
    epoch: ShardEpoch,
    lock: Arc<SourceLocks>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for RecoveryIndexGuard {
    fn drop(&mut self) {
        let mut locks = self.index.locks.lock().unwrap();
        drop(self.guard.take());
        if Arc::strong_count(&self.lock) == 1
            && locks
                .get(&self.member.owned_agent_id)
                .is_some_and(|registered| registered.ptr_eq(&Arc::downgrade(&self.lock)))
        {
            locks.remove(&self.member.owned_agent_id);
        }
    }
}

fn namespace(shard_id: ShardId) -> KeyValueStorageNamespace {
    KeyValueStorageNamespace::ShardRecovery { shard_id }
}

fn field(member: &RunningWorker) -> String {
    format!(
        "member:{}:{}",
        member.owned_agent_id.storage_key(),
        member.fingerprint
    )
}

fn storage_error(error: impl std::fmt::Display) -> WorkerExecutorError {
    WorkerExecutorError::runtime(format!("recovery index: {error}"))
}

impl RecoveryIndex {
    pub fn new(storage: Arc<dyn KeyValueStorage + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            storage,
            locks: StdMutex::new(HashMap::new()),
            supervisor_started: AtomicBool::new(false),
            changed: tokio::sync::Notify::new(),
        })
    }

    pub fn notify(&self) {
        self.changed.notify_one();
    }

    /// Completes at the next [`Self::notify`], at once when one arrived since the last wait.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    /// Runs `spawn` unless a supervisor already runs. `spawn` returns whether it started one;
    /// after a failed start a later call tries again. Returns whether a supervisor runs.
    pub fn ensure_supervisor(&self, spawn: impl FnOnce() -> bool) -> bool {
        if self.supervisor_started.swap(true, Ordering::AcqRel) {
            return true;
        }
        let started = spawn();
        if !started {
            self.supervisor_started.store(false, Ordering::Release);
        }
        started
    }

    /// The caller must capture this epoch from its live owned assignment, not from storage.
    pub async fn claim(
        &self,
        shard_id: ShardId,
        epoch: ShardEpoch,
    ) -> Result<(), WorkerExecutorError> {
        let api = self
            .storage
            .with_entity("worker", "claim_recovery", "shard");
        let next = serialize(&epoch).map_err(storage_error)?;
        for _ in 0..CLAIM_ATTEMPTS {
            let current = api
                .get_raw(namespace(shard_id), EPOCH)
                .await
                .map_err(storage_error)?;
            if let Some(current) = &current {
                let stored: ShardEpoch = decode(current).map_err(storage_error)?;
                if stored > epoch {
                    return Err(WorkerExecutorError::ShardingNotReady);
                }
                if stored == epoch {
                    return Ok(());
                }
            }
            if api
                .compare_and_set_many_raw(
                    namespace(shard_id),
                    EPOCH,
                    current.as_deref(),
                    &[],
                    &[(EPOCH, &next)],
                )
                .await
                .map_err(storage_error)?
            {
                return Ok(());
            }
        }
        Err(storage_error("owner claim contention exhausted"))
    }

    pub async fn lock(
        self: &Arc<Self>,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        shard_id: ShardId,
        epoch: ShardEpoch,
    ) -> RecoveryIndexGuard {
        let lock = {
            let mut locks = self.locks.lock().unwrap();
            locks
                .get(owned_agent_id)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(SourceLocks {
                        membership: Arc::new(AsyncMutex::new(())),
                        relays: Arc::new(RwLock::new(0)),
                    });
                    locks.insert(owned_agent_id.clone(), Arc::downgrade(&lock));
                    lock
                })
        };
        let mut guard = RecoveryIndexGuard {
            index: self.clone(),
            member: RunningWorker {
                owned_agent_id: owned_agent_id.clone(),
                fingerprint,
            },
            shard_id,
            epoch,
            lock,
            guard: None,
        };
        guard.guard = Some(guard.lock.membership.clone().lock_owned().await);
        guard
    }

    /// Claim before enumeration. A newer owner's claim makes this scan fail, never appear empty.
    pub async fn members(
        &self,
        shard_id: ShardId,
        epoch: ShardEpoch,
    ) -> Result<Vec<(OwnedAgentId, AgentFingerprint)>, WorkerExecutorError> {
        self.claim(shard_id, epoch).await?;
        let rows = self
            .storage
            .with_entity("worker", "enum_recovery", "shard")
            .get_all_raw(namespace(shard_id))
            .await
            .map_err(storage_error)?;
        let mut found_epoch = None;
        let mut members = Vec::new();
        for (key, value) in rows {
            if key == EPOCH {
                found_epoch = Some(decode::<ShardEpoch>(&value).map_err(storage_error)?);
            } else {
                let member: RunningWorker = decode(&value).map_err(storage_error)?;
                if key != field(&member) {
                    return Err(storage_error("member field differs from its identity"));
                }
                members.push((member.owned_agent_id, member.fingerprint));
            }
        }
        if found_epoch != Some(epoch) {
            return Err(WorkerExecutorError::ShardingNotReady);
        }
        Ok(members)
    }
}

impl RecoveryIndexGuard {
    /// The current revert generation, for the cancellations that are read under this guard.
    pub async fn relay_generation(&self) -> RelayGeneration {
        RelayGeneration {
            locks: self.lock.clone(),
            generation: *self.lock.relays.read().await,
        }
    }

    /// Waits for the cancellation relays in flight and invalidates every cancellation read
    /// before. A revert calls it before it changes the history.
    pub async fn fence_relays(&self) {
        *self.lock.relays.write().await += 1;
    }

    pub async fn register(&mut self) -> Result<(), WorkerExecutorError> {
        self.mutate(true).await
    }

    /// Evaluate current committed state under the guard, not a previous shell's status snapshot.
    /// A failed check preserves membership. The check must not wait for another status actor.
    pub async fn remove_if(
        &mut self,
        no_recovery_needed: impl std::future::Future<Output = Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError> {
        if !no_recovery_needed.await? {
            return Ok(false);
        }
        self.mutate(false).await?;
        Ok(true)
    }

    async fn mutate(&self, present: bool) -> Result<(), WorkerExecutorError> {
        let epoch = serialize(&self.epoch).map_err(storage_error)?;
        let key = field(&self.member);
        let member = serialize(&self.member).map_err(storage_error)?;
        let deletes = [key.as_str()];
        let pairs = [(key.as_str(), member.as_slice())];
        if self
            .index
            .storage
            .with_entity("worker", "update_recovery", "agent_id")
            .compare_and_set_many_raw(
                namespace(self.shard_id),
                EPOCH,
                Some(&epoch),
                if present { &[] } else { &deletes },
                if present { &pairs } else { &[] },
            )
            .await
            .map_err(storage_error)?
        {
            Ok(())
        } else {
            Err(WorkerExecutorError::ShardingNotReady)
        }
    }
}
