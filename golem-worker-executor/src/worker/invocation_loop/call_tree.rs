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

//! The resident call-tree state of one agent, which admission reads besides the folded status.
//!
//! A call whose call tree lists an invocation of the agent can wait for that invocation, and so
//! for itself. Three things the oplog does not record decide whether it would: a snapshot load or
//! save of the agent runs (agent work), an invocation of the agent waits in a synchronous import
//! (held), and an `await()` on a pending invocation of the agent waits (awaiters). This module
//! owns all three, the rule for when a listed invocation occupies the agent, and the loop's
//! sweep that ends the pending invocations and awaits that wait for their own call tree.
//!
//! The state describes the running Store: a reconstructed Store starts with none of it.

use golem_common::base_model::{AncestorInvocation, InvocationAncestors, LocalAncestors};
use golem_common::model::{
    AgentId, AgentStatusRecord, InvocationId, PendingInvocationRef, RunningInvocations, Timestamp,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The call-tree state of one agent; see the module documentation.
#[derive(Debug)]
pub struct AgentCallTree {
    agent: AgentId,
    agent_work: AtomicBool,
    held: HeldInvocations,
    awaiters: Mutex<Awaiters>,
}

impl AgentCallTree {
    pub fn new(agent: AgentId) -> Self {
        Self {
            agent,
            agent_work: AtomicBool::new(false),
            held: HeldInvocations::default(),
            awaiters: Mutex::default(),
        }
    }

    /// The entry of `ancestors` that names this agent.
    pub fn local(&self, ancestors: &InvocationAncestors) -> LocalAncestors {
        ancestors.on(&self.agent)
    }

    /// Marks the agent's own work as running until the returned guard drops: a snapshot load or
    /// save with its hooks.
    pub fn begin_agent_work(self: &Arc<Self>) -> AgentWorkWindow {
        self.agent_work.store(true, Ordering::Release);
        AgentWorkWindow(self.clone())
    }

    /// Whether a snapshot load or save of the agent, with its hooks, runs now.
    pub fn agent_work_runs(&self) -> bool {
        self.agent_work.load(Ordering::Acquire)
    }

    /// The invocations that wait in a synchronous import.
    pub fn held(&self) -> &HeldInvocations {
        &self.held
    }

    /// Marks `invocation` as waiting in a synchronous import, such as `upsert` waiting for the
    /// constructor of the agent it creates, until the returned guard drops. Nothing else of the
    /// invocation's Store runs until the import returns, so a call that descends from it and must
    /// start before the import returns never starts: admission refuses it with `reentrant-call`.
    pub fn hold(self: &Arc<Self>, invocation: InvocationId) -> HeldInvocation {
        *self.held.0.lock().unwrap().entry(invocation).or_default() += 1;
        HeldInvocation {
            tree: self.clone(),
            invocation,
        }
    }

    /// Marks an `await()` on the pending invocation `invocation`, from the call tree `ancestors`,
    /// until the returned guard drops. [`Self::sweep`] refuses the await through the guard when
    /// the invocation waits for an invocation of that call tree.
    pub fn await_pending(
        self: &Arc<Self>,
        invocation: InvocationId,
        ancestors: &InvocationAncestors,
    ) -> Awaiting {
        let (refuse, refused) = tokio::sync::oneshot::channel();
        let mut awaiters = self.awaiters.lock().unwrap();
        let id = awaiters.next;
        awaiters.next += 1;
        awaiters
            .by_invocation
            .entry(invocation)
            .or_default()
            .push(Awaiter {
                id,
                ancestors_here: self.local(ancestors),
                refuse: Some(refuse),
            });
        Awaiting {
            tree: self.clone(),
            invocation,
            id,
            refused,
        }
    }

    /// The due pending invocations whose caller waits for them while they wait for an invocation
    /// of their own call tree, so they would never start. The invocation loop ends them with
    /// `reentrant-call`. The append job refuses most such calls; these became due after their
    /// caller began to wait.
    ///
    /// An invocation whose caller does not wait, such as a trigger, waits for its turn and is not
    /// ended. An `await()` on it is a cycle only through the awaiter's own call tree, so the sweep
    /// refuses each such awaiter alone, and the invocation stays for its other awaiters.
    ///
    /// The loop sweeps on every pass that starts nothing. Only entries that list an invocation of
    /// this agent can wait for their own call tree, and only marked awaits can be refused, so a
    /// sweep of an agent with neither reads no entry. Otherwise the sweep reads each entry one
    /// time and looks up the awaits of each due entry in the marked awaits, so a long list of
    /// invocations scheduled for later costs one pass, not one pass per marked await. The lock
    /// of the marked awaits is held through the pass only when an await is marked.
    pub fn sweep(&self, status: &AgentStatusRecord, now: Timestamp) -> Vec<InvocationId> {
        let pending = &status.pending_invocations;
        let lists_own_agent = pending.any_lists_own_agent();
        let mut awaiters = Some(self.awaiters.lock().unwrap())
            .filter(|awaiters| !awaiters.by_invocation.is_empty());
        if !lists_own_agent && awaiters.is_none() {
            return Vec::new();
        }
        let agent_work_runs = self.agent_work_runs();
        let mut ended = Vec::new();
        for pending in pending.iter().filter(|pending| pending.is_due(now)) {
            let Some(invocation) = pending.idempotency_key() else {
                continue;
            };
            if lists_own_agent && waits_for_own_tree(pending, &status.running, agent_work_runs, now)
            {
                ended.push(*invocation);
                continue;
            }
            let Some(marked) = awaiters
                .as_mut()
                .and_then(|awaiters| awaiters.by_invocation.get_mut(invocation))
            else {
                continue;
            };
            for awaiter in marked {
                if occupies(&awaiter.ancestors_here, &status.running, agent_work_runs)
                    && let Some(refuse) = awaiter.refuse.take()
                {
                    let _ = refuse.send(());
                }
            }
        }
        ended
    }
}

/// Whether one of `ancestors_here` occupies the agent: a listed invocation runs or settles, or
/// listed agent work runs while `agent_work_runs`. A finished invocation never occupies it again.
pub fn occupies(
    ancestors_here: &LocalAncestors,
    running: &RunningInvocations,
    agent_work_runs: bool,
) -> bool {
    ancestors_here.iter().any(|ancestor| match ancestor {
        AncestorInvocation::Invocation(id) => running.get(id).is_some(),
        AncestorInvocation::AgentWork => agent_work_runs,
    })
}

/// Whether the due `pending` invocation waits for an invocation of its own call tree while its
/// caller waits for it, so it would never start.
pub fn waits_for_own_tree(
    pending: &PendingInvocationRef,
    running: &RunningInvocations,
    agent_work_runs: bool,
    now: Timestamp,
) -> bool {
    pending.is_due(now)
        && pending.caller_waits
        && occupies(&pending.ancestors_here, running, agent_work_runs)
}

/// The invocations of an agent that wait in a synchronous import, with how many imports each
/// waits in; see [`AgentCallTree::hold`].
#[derive(Debug, Default)]
pub struct HeldInvocations(Mutex<BTreeMap<InvocationId, usize>>);

impl HeldInvocations {
    /// Whether one of `ancestors_here` is an invocation held in a synchronous import.
    pub fn holds_any(&self, ancestors_here: &LocalAncestors) -> bool {
        let held = self.0.lock().unwrap();
        ancestors_here.iter().any(|ancestor| match ancestor {
            AncestorInvocation::Invocation(id) => held.contains_key(id),
            AncestorInvocation::AgentWork => false,
        })
    }
}

/// The agent's own work while it runs; see [`AgentCallTree::begin_agent_work`].
pub struct AgentWorkWindow(Arc<AgentCallTree>);

impl Drop for AgentWorkWindow {
    fn drop(&mut self) {
        self.0.agent_work.store(false, Ordering::Release);
    }
}

/// An invocation held in a synchronous import; see [`AgentCallTree::hold`].
pub struct HeldInvocation {
    tree: Arc<AgentCallTree>,
    invocation: InvocationId,
}

impl Drop for HeldInvocation {
    fn drop(&mut self) {
        let mut held = self.tree.held.0.lock().unwrap();
        if let Some(count) = held.get_mut(&self.invocation) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.invocation);
            }
        }
    }
}

/// The `await()` calls on handles of pending invocations, with the part of each awaiter's call
/// tree that names the agent.
#[derive(Debug, Default)]
struct Awaiters {
    next: u64,
    by_invocation: BTreeMap<InvocationId, Vec<Awaiter>>,
}

#[derive(Debug)]
struct Awaiter {
    id: u64,
    ancestors_here: LocalAncestors,
    refuse: Option<tokio::sync::oneshot::Sender<()>>,
}

/// An await marked in an [`AgentCallTree`]; dropping it removes the mark. An awaiter whose wait
/// broke awaits again and is checked again.
pub struct Awaiting {
    tree: Arc<AgentCallTree>,
    invocation: InvocationId,
    id: u64,
    refused: tokio::sync::oneshot::Receiver<()>,
}

impl Awaiting {
    /// Completes when the invocation loop refuses this await as reentrant.
    pub async fn refused(&mut self) {
        if (&mut self.refused).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Awaiting {
    fn drop(&mut self) {
        let mut awaiters = self.tree.awaiters.lock().unwrap();
        if let Some(marked) = awaiters.by_invocation.get_mut(&self.invocation) {
            marked.retain(|awaiter| awaiter.id != self.id);
            if marked.is_empty() {
                awaiters.by_invocation.remove(&self.invocation);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use golem_common::model::{InvocationOperation, InvocationRequestRef, OplogIndex};
    use test_r::test;
    use uuid::Uuid;

    const NOW: u64 = 2000;

    fn id(index: u128) -> InvocationId {
        InvocationId(Uuid::from_u128(index))
    }

    fn agent() -> AgentId {
        AgentId::from_parts(7, 1)
    }

    /// An agent that runs invocation 1 and holds `pending`.
    fn status(pending: Vec<PendingInvocationRef>) -> AgentStatusRecord {
        let mut running = RunningInvocations::default();
        running.start(
            id(1),
            InvocationRequestRef {
                index: OplogIndex::from_u64(1),
                accepted_at: Timestamp::from(1000),
                operation: Some(InvocationOperation::Method("work".to_string())),
            },
            Timestamp::from(1000),
        );
        AgentStatusRecord {
            running,
            pending_invocations: pending.into(),
            ..Default::default()
        }
    }

    fn pending(
        key: u128,
        not_before: Option<u64>,
        caller_waits: bool,
        listed: &[u128],
    ) -> PendingInvocationRef {
        PendingInvocationRef {
            timestamp: Timestamp::from(1000),
            not_before: not_before.map(Timestamp::from),
            oplog_index: OplogIndex::from_u64(key as u64),
            idempotency_key: Some(id(key)),
            manual_update_target_revision: None,
            operation: Some(InvocationOperation::Method("work".to_string())),
            ancestors_here: listed
                .iter()
                .map(|listed| AncestorInvocation::Invocation(id(*listed)))
                .collect(),
            caller_waits,
        }
    }

    fn tree_listing(listed: &[u128]) -> InvocationAncestors {
        listed
            .iter()
            .map(|listed| (agent(), AncestorInvocation::Invocation(id(*listed))))
            .collect()
    }

    /// The sweep ends a due call whose caller waits while its call tree occupies the agent, and
    /// nothing else. It refuses an await only when the awaited invocation is due, was not ended,
    /// and the awaiter's own call tree occupies the agent.
    #[test]
    fn the_sweep_ends_and_refuses_only_what_waits_for_its_own_call_tree() {
        let tree = Arc::new(AgentCallTree::new(agent()));
        let status = status(vec![
            // Waits for running invocation 1, which its caller descends from: ended.
            pending(5, None, true, &[1]),
            // A trigger behind its running ancestor: waits for its turn.
            pending(6, None, false, &[1]),
            // Waits for its own call tree, but is not due yet.
            pending(7, Some(NOW + 1), true, &[1]),
            // Its listed ancestor finished: it does not occupy the agent.
            pending(8, None, true, &[9]),
        ]);
        let mut on_trigger_cyclic = tree.await_pending(id(6), &tree_listing(&[1]));
        let mut on_trigger_outside = tree.await_pending(id(6), &tree_listing(&[]));
        let mut on_trigger_finished = tree.await_pending(id(6), &tree_listing(&[9]));
        let mut on_not_due = tree.await_pending(id(7), &tree_listing(&[1]));
        let mut on_ended = tree.await_pending(id(5), &tree_listing(&[1]));

        assert_eq!(tree.sweep(&status, Timestamp::from(NOW)), vec![id(5)]);
        assert!(on_trigger_cyclic.refused().now_or_never().is_some());
        assert!(on_trigger_outside.refused().now_or_never().is_none());
        assert!(on_trigger_finished.refused().now_or_never().is_none());
        assert!(on_not_due.refused().now_or_never().is_none());
        assert!(
            on_ended.refused().now_or_never().is_none(),
            "an ended invocation's awaiters get its reentrant-call outcome"
        );

        // Listed agent work occupies the agent only while it runs.
        let work: InvocationAncestors = [(agent(), AncestorInvocation::AgentWork)]
            .into_iter()
            .collect();
        let mut on_trigger_work = tree.await_pending(id(6), &work);
        tree.sweep(&status, Timestamp::from(NOW));
        assert!(on_trigger_work.refused().now_or_never().is_none());
        let window = tree.begin_agent_work();
        tree.sweep(&status, Timestamp::from(NOW));
        assert!(on_trigger_work.refused().now_or_never().is_some());
        drop(window);
        assert!(!tree.agent_work_runs());

        // No entry lists the agent, so nothing is ended, but a marked await on a due entry is
        // still refused when its awaiter's call tree occupies the agent.
        let tree = Arc::new(AgentCallTree::new(agent()));
        let unlisted = self::status(vec![
            pending(10, Some(NOW + 1), false, &[]),
            pending(11, None, false, &[]),
        ]);
        let mut on_due = tree.await_pending(id(11), &tree_listing(&[1]));
        let mut on_later = tree.await_pending(id(10), &tree_listing(&[1]));
        assert!(tree.sweep(&unlisted, Timestamp::from(NOW)).is_empty());
        assert!(on_due.refused().now_or_never().is_some());
        assert!(on_later.refused().now_or_never().is_none());
    }

    /// Dropped awaits and holds leave no mark.
    #[test]
    fn dropped_guards_leave_no_mark() {
        let tree = Arc::new(AgentCallTree::new(agent()));
        let listed: LocalAncestors = [AncestorInvocation::Invocation(id(1))]
            .into_iter()
            .collect();
        let first = tree.hold(id(1));
        let second = tree.hold(id(1));
        drop(first);
        assert!(tree.held().holds_any(&listed));
        drop(second);
        assert!(!tree.held().holds_any(&listed));

        let awaiting = tree.await_pending(id(6), &tree_listing(&[1]));
        drop(awaiting);
        assert!(tree.awaiters.lock().unwrap().by_invocation.is_empty());
    }
}
