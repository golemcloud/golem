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

//! The `golem:file-lock` locks of an owner's Stores: the agent's own Store and the Stores of
//! the entity bodies it hosts, which share one filesystem.
//!
//! A lock is exclusive between Stores. A live request for a held lock waits in arrival order;
//! the host call bounds the wait. A request whose wait would close a cycle of Stores that each
//! wait for a lock another one holds is refused at once. Only lock waits form such cycles: a
//! lock wait is a synchronous import, so a waiting Store runs no guest code until it returns.
//! Other waits (a guest awaiting a tool result) can still make progress through other tasks, so
//! a cycle through them is left to the bounded wait.
//!
//! A replayed grant adds its Store without asking, so during replay several Stores can hold one
//! lock; a live request then waits until all of them released it.

use crate::filesystem::sandbox::ToolView;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::oneshot;

/// The path of a file as a lock key: absolute, without empty, `.` and `..` segments. A `..`
/// above the root stays at the root, and symbolic links are not followed.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct FileLockPath {
    path: String,
    /// The tool invocation whose scratch directory holds the file. Two invocations of a tool have
    /// different files at one path there.
    scratch_of: Option<u64>,
}

impl FileLockPath {
    pub fn new(path: &str) -> Self {
        let mut segments = Vec::new();
        for segment in path.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    segments.pop();
                }
                segment => segments.push(segment),
            }
        }
        Self {
            path: format!("/{}", segments.join("/")),
            scratch_of: None,
        }
    }

    /// The key of the file that `path` names for the tool invocation with `view`.
    pub(crate) fn in_view(path: &str, view: &ToolView) -> Self {
        let key = Self::new(path);
        let scratch_of = view.is_scratch_path(&key.path).then(|| view.serial());
        Self { scratch_of, ..key }
    }
}

/// How a request for a file lock ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileLockOutcome {
    /// The Store holds the lock until it releases it or ends.
    Granted,
    /// Waiting would close a cycle of Stores that each wait for a lock another one holds.
    Cycle,
}

/// The file locks of one owner. Each Store registers with [`Self::holder`].
#[derive(Clone, Default)]
pub struct OwnerFileLocks {
    state: Arc<Mutex<FileLockState>>,
}

impl OwnerFileLocks {
    /// Registers a Store as a holder of file locks. Dropping the returned holder releases every
    /// lock the Store holds and withdraws its wait. Each Store gets its own holder, so a Store
    /// of a later replay generation never releases the locks of an earlier one.
    pub fn holder(&self) -> FileLockHolder {
        let mut state = lock(&self.state);
        let id = HolderId(state.next_holder);
        state.next_holder += 1;
        FileLockHolder {
            state: self.state.clone(),
            id,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
struct HolderId(u64);

#[derive(Default)]
struct FileLockState {
    next_holder: u64,
    files: HashMap<FileLockPath, FileLock>,
}

#[derive(Default)]
struct FileLock {
    holders: BTreeSet<HolderId>,
    waiters: VecDeque<Waiter>,
}

struct Waiter {
    holder: HolderId,
    outcome: oneshot::Sender<FileLockOutcome>,
}

impl FileLockState {
    /// The holders of the lock that `holder` waits for. A Store waits for at most one lock at
    /// a time: its wait is a synchronous import.
    fn waits_for(&self, holder: HolderId) -> Option<&BTreeSet<HolderId>> {
        self.files
            .values()
            .find(|file| file.waiters.iter().any(|waiter| waiter.holder == holder))
            .map(|file| &file.holders)
    }

    /// Whether `waiter` waiting for a lock that `holders` hold would close a cycle: one of the
    /// holders already waits, directly or through other Stores, for a lock that `waiter` holds.
    fn wait_closes_cycle(&self, waiter: HolderId, holders: &BTreeSet<HolderId>) -> bool {
        let mut visited = BTreeSet::new();
        let mut pending = holders.iter().copied().collect::<Vec<_>>();
        while let Some(holder) = pending.pop() {
            if holder == waiter {
                return true;
            }
            if visited.insert(holder)
                && let Some(next) = self.waits_for(holder)
            {
                pending.extend(next.iter().copied());
            }
        }
        false
    }

    /// Hands the lock of `path` to its first waiter that still waits, once no Store holds it.
    /// The new holder waited for nothing else, so the other waiters' waits close no new cycle;
    /// a later request that closes one is refused when it is made.
    fn hand_over(&mut self, path: &FileLockPath) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        while file.holders.is_empty()
            && let Some(waiter) = file.waiters.pop_front()
        {
            if waiter.outcome.send(FileLockOutcome::Granted).is_ok() {
                file.holders.insert(waiter.holder);
            }
        }
        if file.holders.is_empty() {
            self.files.remove(path);
        }
    }

    fn release(&mut self, holder: HolderId, path: &FileLockPath) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        if file.holders.remove(&holder) && file.holders.is_empty() {
            self.hand_over(path);
        }
    }

    /// Withdraws the wait of `holder` for `path`. A lock that was handed to it but that it did
    /// not observe passes on.
    fn withdraw(&mut self, holder: HolderId, path: &FileLockPath) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        file.waiters.retain(|waiter| waiter.holder != holder);
        if file.holders.contains(&holder) {
            self.release(holder, path);
        } else if file.holders.is_empty() && file.waiters.is_empty() {
            self.files.remove(path);
        }
    }
}

/// A Store's registration as a holder of file locks, from [`OwnerFileLocks::holder`].
pub struct FileLockHolder {
    state: Arc<Mutex<FileLockState>>,
    id: HolderId,
}

/// A live request for a file lock, from [`FileLockHolder::request`].
pub enum FileLockRequest {
    Decided(FileLockOutcome),
    /// Another Store holds the lock.
    Waiting(FileLockWait),
}

impl FileLockHolder {
    /// Asks for the lock of `path`. A lock that no other Store holds is granted at once; a held
    /// one makes the Store wait in arrival order, unless the wait would close a cycle.
    pub fn request(&self, path: FileLockPath) -> FileLockRequest {
        let mut state = lock(&self.state);
        let file = state.files.entry(path.clone()).or_default();
        if file.holders.is_empty() || file.holders.contains(&self.id) {
            file.holders.insert(self.id);
            return FileLockRequest::Decided(FileLockOutcome::Granted);
        }
        let holders = file.holders.clone();
        if state.wait_closes_cycle(self.id, &holders) {
            return FileLockRequest::Decided(FileLockOutcome::Cycle);
        }
        let (outcome, receiver) = oneshot::channel();
        state
            .files
            .entry(path.clone())
            .or_default()
            .waiters
            .push_back(Waiter {
                holder: self.id,
                outcome,
            });
        FileLockRequest::Waiting(FileLockWait {
            state: self.state.clone(),
            holder: self.id,
            path,
            receiver,
            observed: false,
        })
    }

    /// Holds the lock of `path` without asking: a grant that replay read from the oplog.
    pub fn restore(&self, path: FileLockPath) {
        lock(&self.state)
            .files
            .entry(path)
            .or_default()
            .holders
            .insert(self.id);
    }

    /// Stops holding the lock of `path`; the first waiter then gets it.
    pub fn release(&self, path: &FileLockPath) {
        lock(&self.state).release(self.id, path);
    }

    pub fn holds_any(&self) -> bool {
        lock(&self.state)
            .files
            .values()
            .any(|file| file.holders.contains(&self.id))
    }
}

impl Drop for FileLockHolder {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        let paths = state
            .files
            .iter()
            .filter(|(_, file)| {
                file.holders.contains(&self.id)
                    || file.waiters.iter().any(|waiter| waiter.holder == self.id)
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        for path in paths {
            state.withdraw(self.id, &path);
        }
    }
}

/// A Store's wait for a held file lock, from [`FileLockHolder::request`]. Dropping it before
/// [`Self::outcome`] completes withdraws the wait; a lock already handed to it then passes on.
pub struct FileLockWait {
    state: Arc<Mutex<FileLockState>>,
    holder: HolderId,
    path: FileLockPath,
    receiver: oneshot::Receiver<FileLockOutcome>,
    observed: bool,
}

impl FileLockWait {
    /// Waits until the lock is handed to the Store, or until waiting would close a cycle.
    pub async fn outcome(mut self) -> FileLockOutcome {
        let outcome = (&mut self.receiver).await.unwrap_or(FileLockOutcome::Cycle);
        self.observed = true;
        outcome
    }
}

impl Drop for FileLockWait {
    fn drop(&mut self) {
        if !self.observed {
            lock(&self.state).withdraw(self.holder, &self.path);
        }
    }
}

/// Locks the table. The executor aborts on a panic, so no holder of this lock can poison it.
fn lock(state: &Mutex<FileLockState>) -> MutexGuard<'_, FileLockState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    fn path(path: &str) -> FileLockPath {
        FileLockPath::new(path)
    }

    fn decided(request: FileLockRequest) -> Option<FileLockOutcome> {
        match request {
            FileLockRequest::Decided(outcome) => Some(outcome),
            FileLockRequest::Waiting(_) => None,
        }
    }

    fn waiting(request: FileLockRequest) -> FileLockWait {
        match request {
            FileLockRequest::Waiting(wait) => wait,
            FileLockRequest::Decided(outcome) => panic!("expected a wait, got {outcome:?}"),
        }
    }

    #[test]
    async fn scratch_files_of_two_invocations_have_different_locks() {
        let first = ToolView::without_storage("shell", true);
        let second = ToolView::without_storage("shell", true);
        let scratch = |view| FileLockPath::in_view("/tmp/x/../shell//a.db", view);
        assert_eq!(
            scratch(&first),
            FileLockPath::in_view("/tmp/shell/a.db", &first)
        );
        assert_ne!(scratch(&first), scratch(&second));
        assert_ne!(scratch(&first), path("/tmp/shell/a.db"));
        for shared in ["/data/a.db", "/tmp/shellx/a.db", "/tmp/shell/../a.db"] {
            assert_eq!(FileLockPath::in_view(shared, &first), path(shared));
        }
    }

    #[test]
    async fn a_lock_passes_to_its_waiters_in_arrival_order() {
        let locks = OwnerFileLocks::default();
        let (holder, first, second, other) = (
            locks.holder(),
            locks.holder(),
            locks.holder(),
            locks.holder(),
        );

        assert_eq!(
            decided(holder.request(path("/data/a.db"))),
            Some(FileLockOutcome::Granted)
        );
        assert_eq!(
            decided(holder.request(path("/data/./x/../a.db"))),
            Some(FileLockOutcome::Granted)
        );
        assert_eq!(
            decided(other.request(path("/data/b.db"))),
            Some(FileLockOutcome::Granted)
        );

        let mut first_wait = Box::pin(waiting(first.request(path("data/a.db"))).outcome());
        let mut second_wait = Box::pin(waiting(second.request(path("/data/a.db"))).outcome());
        assert!(futures::poll!(first_wait.as_mut()).is_pending());
        assert!(futures::poll!(second_wait.as_mut()).is_pending());

        holder.release(&path("/data/a.db"));
        assert_eq!(first_wait.await, FileLockOutcome::Granted);
        assert!(futures::poll!(second_wait.as_mut()).is_pending());
        assert!(first.holds_any());

        // The Store ending releases what it holds.
        drop(first);
        assert_eq!(second_wait.await, FileLockOutcome::Granted);
        assert!(!holder.holds_any());
    }

    #[test]
    async fn the_wait_that_closes_a_cycle_of_lock_waits_is_refused() {
        let locks = OwnerFileLocks::default();
        let (x, y, z, outsider) = (
            locks.holder(),
            locks.holder(),
            locks.holder(),
            locks.holder(),
        );
        for (holder, file) in [(&x, "/a.db"), (&y, "/b.db"), (&z, "/c.db")] {
            assert_eq!(
                decided(holder.request(path(file))),
                Some(FileLockOutcome::Granted)
            );
        }
        let x_waits = waiting(x.request(path("/b.db")));
        let _y_waits = waiting(y.request(path("/c.db")));
        assert_eq!(
            decided(z.request(path("/a.db"))),
            Some(FileLockOutcome::Cycle)
        );
        // A Store outside the chain waits behind the holder.
        let mut outsider_wait = Box::pin(waiting(outsider.request(path("/a.db"))).outcome());
        assert!(futures::poll!(outsider_wait.as_mut()).is_pending());
        drop(x_waits);
        x.release(&path("/a.db"));
        assert_eq!(outsider_wait.await, FileLockOutcome::Granted);
    }

    #[test]
    async fn the_request_that_closes_a_cycle_after_a_hand_over_is_refused() {
        let locks = OwnerFileLocks::default();
        let (holder, next, other) = (locks.holder(), locks.holder(), locks.holder());
        assert_eq!(
            decided(holder.request(path("/a.db"))),
            Some(FileLockOutcome::Granted)
        );
        assert_eq!(
            decided(other.request(path("/b.db"))),
            Some(FileLockOutcome::Granted)
        );
        let next_wait = waiting(next.request(path("/a.db"))).outcome();
        let other_wait = Box::pin(waiting(other.request(path("/a.db"))).outcome());
        holder.release(&path("/a.db"));
        assert_eq!(next_wait.await, FileLockOutcome::Granted);
        // `other` holds B and waits for A, which `next` holds now.
        assert_eq!(
            decided(next.request(path("/b.db"))),
            Some(FileLockOutcome::Cycle)
        );
        drop(next);
        assert_eq!(other_wait.await, FileLockOutcome::Granted);
    }

    #[test]
    async fn a_withdrawn_wait_gives_up_its_place_and_an_unobserved_hand_over_passes_on() {
        let locks = OwnerFileLocks::default();
        let (holder, withdrawn, unobserved, last) = (
            locks.holder(),
            locks.holder(),
            locks.holder(),
            locks.holder(),
        );
        assert_eq!(
            decided(holder.request(path("/a.db"))),
            Some(FileLockOutcome::Granted)
        );
        let withdrawn_wait = waiting(withdrawn.request(path("/a.db")));
        let unobserved_wait = waiting(unobserved.request(path("/a.db")));
        let mut last_wait = Box::pin(waiting(last.request(path("/a.db"))).outcome());
        drop(withdrawn_wait);
        holder.release(&path("/a.db"));
        assert!(unobserved.holds_any());
        assert!(futures::poll!(last_wait.as_mut()).is_pending());
        drop(unobserved_wait);
        assert_eq!(last_wait.await, FileLockOutcome::Granted);
        assert!(!unobserved.holds_any() && !withdrawn.holds_any());
    }

    #[test]
    async fn replayed_grants_can_overlap_and_a_live_request_waits_for_all_of_them() {
        let locks = OwnerFileLocks::default();
        let (replayed, agent, live) = (locks.holder(), locks.holder(), locks.holder());
        replayed.restore(path("/a.db"));
        agent.restore(path("/a.db"));
        assert!(replayed.holds_any() && agent.holds_any());

        let mut live_wait = Box::pin(waiting(live.request(path("/a.db"))).outcome());
        drop(replayed);
        assert!(futures::poll!(live_wait.as_mut()).is_pending());
        agent.release(&path("/a.db"));
        assert_eq!(live_wait.await, FileLockOutcome::Granted);
    }
}
