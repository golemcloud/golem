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

use golem_common::model::OwnedAgentId;
pub use golem_common::model::entity::EntityCallMode;
use golem_common::model::entity::EntityInvocationId;
use golem_common::model::oplog::OplogIndex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::sync::{Arc, Mutex};

/// One invocation participating in an owner's causal execution graph.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum OwnerInvocationId {
    Agent(OplogIndex),
    Entity(EntityInvocationId),
}

impl OwnerInvocationId {
    pub fn start_index(&self) -> OplogIndex {
        match self {
            Self::Agent(start_index) => *start_index,
            Self::Entity(invocation_id) => invocation_id.start_index(),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum OwnerLaneError {
    InactiveInvocation(OwnerInvocationId),
    DuplicateInvocation(OwnerInvocationId),
    WrongOwner(EntityInvocationId, OwnedAgentId),
    InvalidStartIndex,
    WouldDeadlock { caller: OwnerInvocationId },
}

impl Display for OwnerLaneError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InactiveInvocation(invocation) => {
                write!(f, "owner invocation {invocation:?} is not active")
            }
            Self::DuplicateInvocation(invocation) => {
                write!(f, "owner invocation {invocation:?} is already active")
            }
            Self::WrongOwner(invocation, owner) => {
                write!(
                    f,
                    "entity invocation {invocation} does not belong to owner {owner}"
                )
            }
            Self::InvalidStartIndex => f.write_str("owner invocation Start index cannot be zero"),
            Self::WouldDeadlock { caller } => write!(
                f,
                "synchronous call from entity invocation {caller:?} back into its blocked owner would deadlock"
            ),
        }
    }
}

impl std::error::Error for OwnerLaneError {}

/// The causal call graph of an owner: its agent invocations and entity bodies, the parent of
/// each body, and the invocations each one is blocked on (its synchronous calls and the results
/// it awaits).
///
/// The graph grants no execution. Filesystem-capable bodies run in parallel with each other and
/// with the agent's invocations, and the recorded filesystem order (`durable_host::filesystem`)
/// orders their file effects. The graph only rejects a synchronous call from a body back into
/// an agent invocation that is blocked on that body ([`OwnerLane::ensure_synchronous_owner_call`]).
///
/// A task can outlive its agent invocation and still call and await bodies for it. The ended
/// invocation is then their parent without a place in the graph: it no longer runs, so it blocks
/// on nothing.
#[derive(Clone)]
pub struct OwnerLane {
    inner: Arc<OwnerLaneInner>,
}

struct OwnerLaneInner {
    owner_id: OwnedAgentId,
    state: Mutex<OwnerLaneState>,
}

#[derive(Default)]
struct OwnerLaneState {
    invocations: HashMap<OwnerInvocationId, LaneInvocation>,
}

struct LaneInvocation {
    parent: Option<OwnerInvocationId>,
    lineage: BTreeSet<OwnerInvocationId>,
    blocked_on: BTreeSet<OwnerInvocationId>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnerLaneMetadata {
    pub active_invocation_count: usize,
}

impl OwnerLane {
    pub fn new(owner_id: OwnedAgentId) -> Self {
        Self {
            inner: Arc::new(OwnerLaneInner {
                owner_id,
                state: Mutex::new(OwnerLaneState::default()),
            }),
        }
    }

    pub fn owner_id(&self) -> &OwnedAgentId {
        &self.inner.owner_id
    }

    /// Registers an agent invocation, which has no parent in the graph.
    pub fn enter_primary(
        &self,
        start_index: OplogIndex,
    ) -> Result<OwnerInvocationRegistration, OwnerLaneError> {
        if start_index == OplogIndex::NONE {
            return Err(OwnerLaneError::InvalidStartIndex);
        }
        self.register(
            OwnerInvocationId::Agent(start_index),
            None,
            EntityCallMode::Synchronous,
        )
    }

    /// Registers an entity body called by `parent`. A synchronous call blocks the parent on the
    /// body until the body's registration ends.
    pub fn register_entity(
        &self,
        parent: OwnerInvocationId,
        invocation_id: EntityInvocationId,
        mode: EntityCallMode,
    ) -> Result<OwnerInvocationRegistration, OwnerLaneError> {
        if invocation_id.owner_id() != &self.inner.owner_id {
            return Err(OwnerLaneError::WrongOwner(
                invocation_id,
                self.inner.owner_id.clone(),
            ));
        }
        self.register(OwnerInvocationId::Entity(invocation_id), Some(parent), mode)
    }

    fn register(
        &self,
        invocation: OwnerInvocationId,
        parent: Option<OwnerInvocationId>,
        mode: EntityCallMode,
    ) -> Result<OwnerInvocationRegistration, OwnerLaneError> {
        let mut state = self.inner.state.lock().unwrap();
        if state.invocations.contains_key(&invocation) {
            return Err(OwnerLaneError::DuplicateInvocation(invocation));
        }
        let lineage = match &parent {
            Some(parent) => {
                let mut lineage = match (state.invocations.get_mut(parent), parent) {
                    (Some(parent_state), _) => {
                        if mode == EntityCallMode::Synchronous {
                            parent_state.blocked_on.insert(invocation.clone());
                        }
                        parent_state.lineage.clone()
                    }
                    (None, OwnerInvocationId::Agent(_)) => BTreeSet::new(),
                    (None, OwnerInvocationId::Entity(_)) => {
                        return Err(OwnerLaneError::InactiveInvocation(parent.clone()));
                    }
                };
                lineage.insert(parent.clone());
                lineage
            }
            None => BTreeSet::new(),
        };
        state.invocations.insert(
            invocation.clone(),
            LaneInvocation {
                parent,
                lineage,
                blocked_on: BTreeSet::new(),
            },
        );
        Ok(OwnerInvocationRegistration {
            lane: self.inner.clone(),
            invocation,
        })
    }

    /// Blocks `caller` on one or more invocations whose results it awaits, until the returned
    /// guard is dropped. An awaited invocation that already ended blocks the caller on its active
    /// descendants instead.
    pub fn await_invocations(
        &self,
        caller: &OwnerInvocationId,
        invocations: impl IntoIterator<Item = OwnerInvocationId>,
    ) -> Result<OwnerLaneAwait, OwnerLaneError> {
        let mut state = self.inner.state.lock().unwrap();
        let mut roots = BTreeSet::new();
        for invocation in invocations {
            if state.invocations.contains_key(&invocation) {
                roots.insert(invocation);
            } else {
                roots.extend(state.topmost_active_descendants(&invocation));
            }
        }
        match (state.invocations.get_mut(caller), caller) {
            (Some(caller_state), _) => caller_state.blocked_on.extend(roots.iter().cloned()),
            (None, OwnerInvocationId::Agent(_)) => {}
            (None, OwnerInvocationId::Entity(_)) => {
                return Err(OwnerLaneError::InactiveInvocation(caller.clone()));
            }
        }
        Ok(OwnerLaneAwait {
            lane: self.inner.clone(),
            caller: caller.clone(),
            roots,
        })
    }

    /// Rejects only the owner reentrancy shape whose primary invocation is transitively blocked on
    /// `caller`. Entity-to-entity self calls remain ordinary graph nodes.
    pub fn ensure_synchronous_owner_call(
        &self,
        caller: &OwnerInvocationId,
    ) -> Result<(), OwnerLaneError> {
        let state = self.inner.state.lock().unwrap();
        if !state.invocations.contains_key(caller) {
            return Err(OwnerLaneError::InactiveInvocation(caller.clone()));
        }

        let mut ancestor = Some(caller.clone());
        while let Some(current) = ancestor {
            let Some(invocation) = state.invocations.get(&current) else {
                break;
            };
            if matches!(current, OwnerInvocationId::Agent(_))
                && state.blocking_reaches(&current, caller)
            {
                return Err(OwnerLaneError::WouldDeadlock {
                    caller: caller.clone(),
                });
            }
            ancestor = invocation.parent.clone();
        }
        Ok(())
    }

    pub fn metadata(&self) -> OwnerLaneMetadata {
        OwnerLaneMetadata {
            active_invocation_count: self.inner.state.lock().unwrap().invocations.len(),
        }
    }
}

impl OwnerLaneInner {
    fn complete(&self, invocation: &OwnerInvocationId) {
        let mut state = self.state.lock().unwrap();
        let Some(completed) = state.invocations.remove(invocation) else {
            return;
        };
        for active in state.invocations.values_mut() {
            if active.parent.as_ref() == Some(invocation) {
                active.parent = completed.parent.clone();
            }
            active.blocked_on.remove(invocation);
        }
    }
}

impl OwnerLaneState {
    fn is_in_subtree(&self, invocation: &OwnerInvocationId, root: &OwnerInvocationId) -> bool {
        invocation == root
            || self
                .invocations
                .get(invocation)
                .is_some_and(|invocation| invocation.lineage.contains(root))
    }

    /// The active descendants of an invocation that ended, without the ones whose parent is
    /// itself such a descendant.
    fn topmost_active_descendants(&self, ended: &OwnerInvocationId) -> Vec<OwnerInvocationId> {
        self.invocations
            .iter()
            .filter(|(_, active)| {
                active.lineage.contains(ended)
                    && active.parent.as_ref().is_none_or(|parent_id| {
                        !self.invocations.get(parent_id).is_some_and(|parent| {
                            parent.lineage.contains(ended) || parent_id == ended
                        })
                    })
            })
            .map(|(active_id, _)| active_id.clone())
            .collect()
    }

    fn collect_blocked_descendants(
        &self,
        invocation: &OwnerInvocationId,
        result: &mut HashSet<OwnerInvocationId>,
    ) {
        let Some(invocation) = self.invocations.get(invocation) else {
            return;
        };
        for blocked in &invocation.blocked_on {
            if result.insert(blocked.clone()) {
                self.collect_blocked_descendants(blocked, result);
            }
        }
    }

    fn blocking_reaches(&self, from: &OwnerInvocationId, target: &OwnerInvocationId) -> bool {
        let mut reachable = HashSet::new();
        self.collect_blocked_descendants(from, &mut reachable);
        reachable.contains(target)
    }
}

/// An invocation's place in the owner's call graph. Dropping it ends the invocation in the graph:
/// its children move to its parent, and nothing stays blocked on it.
pub struct OwnerInvocationRegistration {
    lane: Arc<OwnerLaneInner>,
    invocation: OwnerInvocationId,
}

impl OwnerInvocationRegistration {
    pub fn invocation(&self) -> &OwnerInvocationId {
        &self.invocation
    }
}

impl Drop for OwnerInvocationRegistration {
    fn drop(&mut self) {
        self.lane.complete(&self.invocation);
    }
}

/// The caller's await of a set of invocations, from [`OwnerLane::await_invocations`]. Dropping it
/// unblocks the caller from them.
pub struct OwnerLaneAwait {
    lane: Arc<OwnerLaneInner>,
    caller: OwnerInvocationId,
    roots: BTreeSet<OwnerInvocationId>,
}

impl Drop for OwnerLaneAwait {
    fn drop(&mut self) {
        let mut state = self.lane.state.lock().unwrap();
        let withdrawn = match state.invocations.get(&self.caller) {
            Some(caller) => caller
                .blocked_on
                .iter()
                .filter(|blocked| {
                    self.roots
                        .iter()
                        .any(|root| state.is_in_subtree(blocked, root))
                })
                .cloned()
                .collect::<Vec<_>>(),
            None => return,
        };
        if let Some(caller) = state.invocations.get_mut(&self.caller) {
            for blocked in &withdrawn {
                caller.blocked_on.remove(blocked);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::AgentId;
    use golem_common::model::entity::{AgentEntity, OwnedAgentEntityId};
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::tool::ToolName;
    use test_r::test;

    fn lane() -> OwnerLane {
        OwnerLane::new(OwnedAgentId::new(
            EnvironmentId::new(),
            &AgentId::from_parts(7, 1),
        ))
    }

    fn entity(lane: &OwnerLane, name: &str, start: u64) -> EntityInvocationId {
        EntityInvocationId::new(
            OwnedAgentEntityId {
                owner: lane.owner_id().clone(),
                entity: AgentEntity::Tool(ToolName::try_from(name).unwrap()),
            },
            OplogIndex::from_u64(start),
        )
        .unwrap()
    }

    fn would_deadlock(lane: &OwnerLane, caller: &EntityInvocationId) -> bool {
        matches!(
            lane.ensure_synchronous_owner_call(&OwnerInvocationId::Entity(caller.clone())),
            Err(OwnerLaneError::WouldDeadlock { .. })
        )
    }

    #[test]
    fn a_synchronous_call_into_the_blocked_owner_is_rejected_but_an_entity_self_call_is_not() {
        let lane = lane();
        let primary = lane.enter_primary(OplogIndex::from_u64(1)).unwrap();
        let tool = entity(&lane, "recursive", 2);
        let body = lane
            .register_entity(
                primary.invocation().clone(),
                tool.clone(),
                EntityCallMode::Synchronous,
            )
            .unwrap();
        assert!(would_deadlock(&lane, &tool));

        let nested = lane
            .register_entity(
                body.invocation().clone(),
                entity(&lane, "recursive", 3),
                EntityCallMode::Synchronous,
            )
            .unwrap();
        drop(nested);
        drop(body);
        assert_eq!(lane.metadata().active_invocation_count, 1);
    }

    #[test]
    fn an_asynchronous_body_blocks_its_owner_only_while_the_owner_awaits_it() {
        let lane = lane();
        let primary = lane.enter_primary(OplogIndex::from_u64(1)).unwrap();
        let tool = entity(&lane, "async-tool", 2);
        let _body = lane
            .register_entity(
                primary.invocation().clone(),
                tool.clone(),
                EntityCallMode::Asynchronous,
            )
            .unwrap();
        assert!(!would_deadlock(&lane, &tool));

        let awaiting = lane
            .await_invocations(
                primary.invocation(),
                [OwnerInvocationId::Entity(tool.clone())],
            )
            .unwrap();
        assert!(would_deadlock(&lane, &tool));
        drop(awaiting);
        assert!(!would_deadlock(&lane, &tool));
    }

    #[test]
    fn awaiting_an_ended_body_blocks_the_owner_on_its_running_children() {
        let lane = lane();
        let primary = lane.enter_primary(OplogIndex::from_u64(1)).unwrap();
        let parent_tool = entity(&lane, "parent", 2);
        let child_tool = entity(&lane, "child", 3);
        let grandchild_tool = entity(&lane, "grandchild", 4);
        let parent = lane
            .register_entity(
                primary.invocation().clone(),
                parent_tool.clone(),
                EntityCallMode::Asynchronous,
            )
            .unwrap();
        let child = lane
            .register_entity(
                parent.invocation().clone(),
                child_tool.clone(),
                EntityCallMode::FireAndForget,
            )
            .unwrap();
        let _grandchild = lane
            .register_entity(
                child.invocation().clone(),
                grandchild_tool.clone(),
                EntityCallMode::FireAndForget,
            )
            .unwrap();
        drop(parent);

        let awaiting = lane
            .await_invocations(
                primary.invocation(),
                [OwnerInvocationId::Entity(parent_tool)],
            )
            .unwrap();
        // The topmost running descendant is awaited, and through it nothing below it.
        assert!(would_deadlock(&lane, &child_tool));
        assert!(!would_deadlock(&lane, &grandchild_tool));
        drop(awaiting);
        assert!(!would_deadlock(&lane, &child_tool));
    }

    #[test]
    fn a_body_that_an_ended_agent_invocation_calls_blocks_no_agent_invocation() {
        let lane = lane();
        let ended = lane.enter_primary(OplogIndex::from_u64(1)).unwrap();
        let caller = ended.invocation().clone();
        drop(ended);
        let _running = lane.enter_primary(OplogIndex::from_u64(5)).unwrap();
        let tool = entity(&lane, "late", 6);

        let body = lane
            .register_entity(caller.clone(), tool.clone(), EntityCallMode::Synchronous)
            .unwrap();
        let awaiting = lane
            .await_invocations(&caller, [OwnerInvocationId::Entity(tool.clone())])
            .unwrap();
        assert!(!would_deadlock(&lane, &tool));
        drop(awaiting);
        drop(body);

        let ended_body = OwnerInvocationId::Entity(tool);
        assert!(matches!(
            lane.register_entity(
                ended_body.clone(),
                entity(&lane, "child", 7),
                EntityCallMode::Synchronous,
            ),
            Err(OwnerLaneError::InactiveInvocation(invocation)) if invocation == ended_body
        ));
    }

    #[test]
    fn a_synchronous_chain_blocks_the_owner_until_each_link_ends() {
        let lane = lane();
        let primary = lane.enter_primary(OplogIndex::from_u64(1)).unwrap();
        let first_tool = entity(&lane, "first", 2);
        let second_tool = entity(&lane, "second", 3);
        let first = lane
            .register_entity(
                primary.invocation().clone(),
                first_tool.clone(),
                EntityCallMode::Synchronous,
            )
            .unwrap();
        let second = lane
            .register_entity(
                first.invocation().clone(),
                second_tool.clone(),
                EntityCallMode::Synchronous,
            )
            .unwrap();
        assert!(would_deadlock(&lane, &second_tool));
        drop(second);
        assert!(would_deadlock(&lane, &first_tool));
        drop(first);
        assert_eq!(lane.metadata().active_invocation_count, 1);
        drop(primary);
        assert_eq!(lane.metadata().active_invocation_count, 0);
    }
}
