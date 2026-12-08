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

//! A filesystem snapshot store that keeps each snapshot in the memory of the process.
//!
//! Each call is one run under one slot of its limiter, because the memory does not fail. A delete
//! of all snapshots of an agent waits for the calls of the agent that began before it. The
//! snapshots of an agent are one immutable slice. Each change makes a new slice from the old
//! one with a pure function. The store puts the new slice in place under a lock that no await
//! holds. A restore keeps the tree that it read under the lock, so a delete at the same time
//! cannot change it. Two agents whose snapshots a copy made share trees that never change.

mod tree;

#[cfg(test)]
mod tests;

use crate::filesystem_snapshot::agent_snapshots::AgentSnapshots;
use crate::filesystem_snapshot::clock::{Clock, SystemClock};
use crate::filesystem_snapshot::errors::{CallError, Failed, ReadError, RestoreFailure, SaveError};
use crate::filesystem_snapshot::operation_drain::OperationDrain;
use crate::filesystem_snapshot::run_admission::{RunSlots, Slot, Withdrawal};
use crate::filesystem_snapshot::snapshot_name::SnapshotName;
use crate::filesystem_snapshot::{
    ChangeDetection, FilesystemSnapshotStore, SavedEntry, SavedListing, SnapshotInfo, newest_first,
    snapshot_time,
};
use async_trait::async_trait;
use golem_common::model::Timestamp;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio_util::sync::CancellationToken;
use tree::{TreeEntry, find_file, list_path, read_tree, tree_info, write_file, write_tree};

/// A filesystem snapshot store that keeps each snapshot in the memory of the process.
///
/// A clone of the store is one more store over the same snapshots, as another executor has: it
/// shares the snapshots and not the shutdown. On a platform other than unix, a save of a tree with
/// a symlink gives `Source` and publishes nothing.
pub(crate) struct InMemorySnapshotStore {
    agents: Arc<Mutex<HashMap<AgentSnapshots, Arc<[Stored]>>>>,
    /// The agents whose snapshots a delete of all snapshots removed, and each write that a caller
    /// then made into one of them. A caller never writes into such an agent, so each write there
    /// is a misuse that a test surfaces.
    deleted: Arc<Mutex<Deleted>>,
    clock: Arc<dyn Clock>,
    /// Cancelled when the store shuts down.
    shut_down: CancellationToken,
    /// The work of each incarnation, which a delete of all snapshots waits for.
    operations: OperationDrain,
}

impl Clone for InMemorySnapshotStore {
    fn clone(&self) -> Self {
        Self {
            agents: Arc::clone(&self.agents),
            deleted: Arc::clone(&self.deleted),
            clock: Arc::clone(&self.clock),
            shut_down: CancellationToken::new(),
            operations: OperationDrain::default(),
        }
    }
}

impl Default for InMemorySnapshotStore {
    fn default() -> Self {
        Self::new()
    }
}

/// The agents whose snapshots a delete of all snapshots removed, and the writes into them.
#[derive(Default)]
struct Deleted {
    agents: std::collections::HashSet<AgentSnapshots>,
    writes: Vec<String>,
}

/// The misuse of a write `operation` into `agent` after a delete of all its snapshots, when the
/// store deleted all snapshots of each agent of `deleted`. A delete that ended without an answer
/// can still land after the delete of all snapshots gave its answer, so a caller never writes
/// into such an agent.
fn write_after_delete_all(
    deleted: &std::collections::HashSet<AgentSnapshots>,
    agent: &AgentSnapshots,
    operation: &str,
) -> Option<String> {
    deleted.contains(agent).then(|| {
        format!(
            "a {operation} into {agent:?} after a delete of all its snapshots: a caller never \
             writes into an agent whose snapshots were all deleted"
        )
    })
}

/// One snapshot of an agent.
#[derive(Clone)]
struct Stored {
    name: SnapshotName,
    info: SnapshotInfo,
    tree: Arc<[TreeEntry]>,
}

impl InMemorySnapshotStore {
    /// Makes a store that holds no snapshot.
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }

    /// Makes a store that holds no snapshot and reads the time from the clock.
    fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            agents: Arc::default(),
            deleted: Arc::default(),
            clock,
            shut_down: CancellationToken::new(),
            operations: OperationDrain::default(),
        }
    }

    /// Each write that a caller made into an agent after a delete of all its snapshots.
    pub(crate) fn writes_after_delete_all(&self) -> Vec<String> {
        self.deleted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .writes
            .clone()
    }

    /// Records the write `operation` into `agent` when it comes after a delete of all its
    /// snapshots, and gives the failure of the call then.
    fn refuse_write_after_delete_all(
        &self,
        agent: &AgentSnapshots,
        operation: &str,
    ) -> Option<Failed> {
        let mut deleted = self
            .deleted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let misuse = write_after_delete_all(&deleted.agents, agent, operation)?;
        deleted.writes.push(misuse.clone());
        Some(Failed::new(anyhow::anyhow!(misuse)))
    }

    /// Takes the one slot of a call, or gives why the call stops.
    pub(crate) async fn slot(&self, slots: &dyn RunSlots) -> Result<Slot, Withdrawal> {
        if self.shut_down.is_cancelled() {
            return Err(Withdrawal::Stopped);
        }
        slots.take(true).await
    }

    /// Gives the snapshots of each agent. No lock is held across an await, so a panic cannot
    /// leave a change half made. The store therefore uses the map of a poisoned lock as it is.
    fn agents(&self) -> MutexGuard<'_, HashMap<AgentSnapshots, Arc<[Stored]>>> {
        self.agents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives the snapshots of the agent. An agent without snapshots gives an empty slice.
    fn snapshots_of(&self, agent: &AgentSnapshots) -> Arc<[Stored]> {
        self.agents().get(agent).cloned().unwrap_or_default()
    }
}

/// Gives the snapshot with the name.
fn found<'a>(snapshots: &'a [Stored], name: &SnapshotName) -> Option<&'a Stored> {
    snapshots.iter().find(|stored| stored.name == *name)
}

/// Gives the time of the newest snapshot.
fn newest(snapshots: &[Stored]) -> Option<Timestamp> {
    snapshots.iter().map(|stored| stored.info.created_at).max()
}

/// Gives the snapshots with `snapshot` added, or `NameInUse` when a snapshot has its name.
fn with_saved(snapshots: &[Stored], snapshot: Stored) -> Result<Arc<[Stored]>, SaveError> {
    match found(snapshots, &snapshot.name) {
        Some(_) => Err(SaveError::NameInUse),
        None => Ok(snapshots
            .iter()
            .cloned()
            .chain(std::iter::once(snapshot))
            .collect()),
    }
}

/// Gives the snapshots without the snapshots with the names `names`.
fn without(snapshots: &[Stored], names: &[SnapshotName]) -> Arc<[Stored]> {
    snapshots
        .iter()
        .filter(|stored| !names.contains(&stored.name))
        .cloned()
        .collect()
}

/// Runs blocking work on a thread of the blocking pool, so the async runtime is not blocked.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Failed> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Failed::new(anyhow::Error::new(error)))
}

impl InMemorySnapshotStore {
    /// Reads the tree, then lets `publication` delay its atomic publication. Once publication
    /// starts, cancellation cannot withdraw it, as with a storage PUT already in flight.
    pub(crate) async fn save_with_publication(
        &self,
        agent: &AgentSnapshots,
        name: &SnapshotName,
        tree: &Path,
        cancel: &CancellationToken,
        slots: &dyn RunSlots,
        publication: impl Future<Output = ()> + Send,
    ) -> Result<SnapshotInfo, SaveError> {
        let _work = self.operations.begin(agent);
        if let Some(misuse) = self.refuse_write_after_delete_all(agent, "save") {
            return Err(SaveError::Failed(misuse));
        }
        let _slot = self.slot(slots).await.map_err(SaveError::Stopped)?;
        let snapshots = self.snapshots_of(agent);
        if found(&snapshots, name).is_some() {
            return Err(SaveError::NameInUse);
        }
        let newest = newest(&snapshots);

        let root = tree.to_path_buf();
        let tree = blocking(move || read_tree(&root))
            .await
            .map_err(SaveError::Failed)?
            .map_err(SaveError::Source)?;
        let info = tree_info(&tree, snapshot_time(self.clock.now(), newest));

        // A cancel before the publish publishes nothing.
        if cancel.is_cancelled() {
            return Err(SaveError::Stopped(Withdrawal::Stopped));
        }
        publication.await;
        // A save of the same name can finish during the read, so the check runs again in the
        // step that publishes the snapshot.
        let mut agents = self.agents();
        let current = agents.get(agent).cloned().unwrap_or_default();
        let saved = with_saved(
            &current,
            Stored {
                name: name.clone(),
                info,
                tree,
            },
        )?;
        agents.insert(agent.clone(), saved);
        Ok(info)
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl FilesystemSnapshotStore for InMemorySnapshotStore {
    async fn save(
        &self,
        agent: &AgentSnapshots,
        name: &SnapshotName,
        tree: &Path,
        _parent: Option<(&SnapshotName, ChangeDetection)>,
        cancel: &CancellationToken,
        slots: &dyn RunSlots,
    ) -> Result<SnapshotInfo, SaveError> {
        self.save_with_publication(agent, name, tree, cancel, slots, std::future::ready(()))
            .await
    }

    async fn restore(
        &self,
        agent: &AgentSnapshots,
        name: &SnapshotName,
        into: &Path,
        slots: &dyn RunSlots,
    ) -> Result<SnapshotInfo, RestoreFailure> {
        let _work = self.operations.begin(agent);
        let _slot = self.slot(slots).await.map_err(RestoreFailure::Stopped)?;
        let snapshots = self.snapshots_of(agent);
        let stored = found(&snapshots, name)
            .cloned()
            .ok_or(RestoreFailure::NotFound)?;

        let into = into.to_path_buf();
        let tree = stored.tree;
        blocking(move || write_tree(&tree, &into))
            .await
            .map_err(RestoreFailure::Failed)?
            .map_err(RestoreFailure::Destination)?;
        Ok(stored.info)
    }

    async fn restore_file(
        &self,
        agent: &AgentSnapshots,
        name: &SnapshotName,
        path: &Path,
        into: &Path,
        slots: &dyn RunSlots,
    ) -> Result<SavedEntry, RestoreFailure> {
        let _work = self.operations.begin(agent);
        let _slot = self.slot(slots).await.map_err(RestoreFailure::Stopped)?;
        let snapshots = self.snapshots_of(agent);
        let stored = found(&snapshots, name)
            .cloned()
            .ok_or(RestoreFailure::NotFound)?;

        let (path, into) = (path.to_path_buf(), into.to_path_buf());
        blocking(move || match find_file(&stored.tree, &path) {
            Ok(entry) => write_file(entry, &into).map(|()| SavedEntry::File),
            Err(entry) => Ok(entry),
        })
        .await
        .map_err(RestoreFailure::Failed)?
        .map_err(RestoreFailure::Destination)
    }

    async fn list_directory(
        &self,
        agent: &AgentSnapshots,
        name: &SnapshotName,
        path: &Path,
        slots: &dyn RunSlots,
    ) -> Result<SavedListing, RestoreFailure> {
        let _work = self.operations.begin(agent);
        let _slot = self.slot(slots).await.map_err(RestoreFailure::Stopped)?;
        let snapshots = self.snapshots_of(agent);
        let stored = found(&snapshots, name).ok_or(RestoreFailure::NotFound)?;
        Ok(list_path(&stored.tree, path))
    }

    async fn stat(
        &self,
        agent: &AgentSnapshots,
        name: &SnapshotName,
    ) -> Result<Option<SnapshotInfo>, ReadError> {
        let _work = self.operations.begin(agent);
        if self.shut_down.is_cancelled() {
            return Err(ReadError::Stopped);
        }
        Ok(found(&self.snapshots_of(agent), name).map(|stored| stored.info))
    }

    async fn list(
        &self,
        agent: &AgentSnapshots,
        slots: &dyn RunSlots,
    ) -> Result<Box<[(SnapshotName, SnapshotInfo)]>, CallError> {
        let _work = self.operations.begin(agent);
        let _slot = self.slot(slots).await.map_err(CallError::Stopped)?;
        Ok(newest_first(
            self.snapshots_of(agent)
                .iter()
                .map(|stored| (stored.name.clone(), stored.info)),
        ))
    }

    async fn delete(
        &self,
        agent: &AgentSnapshots,
        names: &[SnapshotName],
        slots: &dyn RunSlots,
    ) -> Result<(), CallError> {
        let _work = self.operations.begin(agent);
        let _slot = self.slot(slots).await.map_err(CallError::Stopped)?;
        let mut agents = self.agents();
        if let Some(snapshots) = agents.get(agent) {
            let kept = without(snapshots, names);
            agents.insert(agent.clone(), kept);
        }
        Ok(())
    }

    async fn delete_all(
        &self,
        agent: &AgentSnapshots,
        slots: &dyn RunSlots,
    ) -> Result<(), CallError> {
        // The call waits for the calls of the agent that began before it, and holds no slot
        // while it waits. A shutdown ends the wait.
        let _work = tokio::select! {
            biased;
            () = self.shut_down.cancelled() => self.operations.begin(agent),
            work = self.operations.drain_before(agent) => work,
        };
        let _slot = self.slot(slots).await.map_err(CallError::Stopped)?;
        self.agents().remove(agent);
        self.deleted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agents
            .insert(agent.clone());
        Ok(())
    }

    async fn copy_all(
        &self,
        from: &AgentSnapshots,
        to: &AgentSnapshots,
        slots: &dyn RunSlots,
    ) -> Result<(), CallError> {
        let _works = (self.operations.begin(from), self.operations.begin(to));
        if let Some(misuse) = self.refuse_write_after_delete_all(to, "copy") {
            return Err(CallError::Failed(misuse));
        }
        let _slot = self.slot(slots).await.map_err(CallError::Stopped)?;
        // The snapshots never change, so the two agents can hold the same slice and stay
        // independent. A change for one agent puts a new slice in place for that agent only. When
        // `from` has no snapshots, `to` has none either.
        let mut agents = self.agents();
        match agents.get(from).cloned() {
            Some(snapshots) => {
                agents.insert(to.clone(), snapshots);
            }
            None => {
                agents.remove(to);
            }
        }
        Ok(())
    }

    async fn shut_down(&self) {
        self.shut_down.cancel();
    }
}
