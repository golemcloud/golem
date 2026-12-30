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

//! `golem invocation trace`: the call tree below an invocation.
//!
//! The walk follows the links that the oplogs record, one target at a time, and keeps no index.
//! One step reads one node in the oplog of its agent: the `Create` entry, which gives the agent's
//! fingerprint; one search for the `AgentInvocationStarted` entry of the invocation; and one range
//! read from that entry within one scan allowance of the server, which collects the calls that the
//! invocation made (the `Start` entries numbered under its index, see `DurableInvocationId`). The
//! read ends at the invocation's terminal entry, or at its `AgentInvocationSettled` when the
//! terminal awaits a settlement. A node whose terminal awaits a settlement stays partial until the
//! walk reads that settlement.
//!
//! An awaited call gives its callee's invocation ID from the call's request key and the callee's
//! fingerprint; a `trigger` and a `schedule` record the callee's invocation ID in their `End`
//! (`AgentCall`). A tool that agent code calls runs as an entity in the same oplog, so its node
//! is the entity's `Start` and its calls are numbered under that index. A tool that agent code
//! triggers or schedules runs as an invocation in the same oplog, and only the `End` of the call
//! records its invocation ID (`ToolCall`).
//!
//! Each step needs `oplog : read` on its agent. A read that the server refuses or does not find
//! makes the node opaque: the walk shows how the parent called it and nothing below it.
//!
//! [`CallTreeWalk::walk_from_root`] first climbs from an invocation to the root of its tree, and
//! then walks down from there. Each invocation records its parent invocation in its
//! `AgentInvocationStarted` entry, and also in its `PendingAgentInvocation` entry while it waits.
//! One step up reads the agent's `Create` entry and does the search of a step down, and reads
//! the parent from the entry that it finds. The climb stops below the first parent that it
//! cannot read, so it shows no node that the reader may not read.

use crate::error::service::MapServiceError;
use golem_client::api::{WorkerClient, WorkerError};
use golem_common::base_model::api;
use golem_common::model::oplog::call_link::{AgentCall, AgentCallKind, ToolCall};
use golem_common::model::oplog::host_functions::GolemEntityInvoke;
use golem_common::model::oplog::{
    HostPayloadPair, OplogCursor, OplogScanAllowance, PublicAgentEntityKind, PublicAgentInvocation,
    PublicEntityInvocationOperation, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex, PublicOplogPageEntry, PublicParentInvocation,
};
use golem_common::model::{
    AgentFingerprint, AgentId, InvocationId, InvocationOperation, OwnedInvocationId,
    ParentInvocation,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use uuid::Uuid;

/// The call tree below one invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallTree {
    pub root: CallTreeNode,
    /// `false` when the tree reached its node limit: a node in state `partial` can have more calls
    /// than it shows.
    pub complete: bool,
    /// Where the tree stops below an invocation without a parent: the climb to the root did not
    /// pass that node, or the walk down did not find the call from it to the next invocation of
    /// the path. Absent when the walk did not climb, or when `root` has no parent.
    pub stopped_at: Option<CallTreeStop>,
}

/// Where the tree stops: the parent of `root` that the climb did not pass, or whose call to `root`
/// the walk down did not find; or `root` itself when the climb could not read the entry of `root`,
/// which happens only for the traced invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallTreeStop {
    /// Absent for a standalone tool invocation, which has no agent.
    pub agent_id: Option<AgentId>,
    /// `<agent ID>.<UUID>` or `<tool name>.<UUID>`; absent for agent work.
    pub invocation_id: Option<String>,
    pub reason: CallTreeStopReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CallTreeStopReason {
    /// The reader may not read the oplog of the node's agent, or the agent does not exist. The
    /// climb can read the node and the walk down still find it opaque, when a later page of the
    /// oplog is refused.
    Opaque,
    /// The walk did not find the start or the pending entry of the invocation, for one of the
    /// reasons that leave a node `partial`; the climb reached `--max-nodes`, or an invocation
    /// that it already passed; the root is a constructor, and the walk down does not show the
    /// create that started it; or the walk down did not find the call to the next invocation of
    /// the path in the node's oplog.
    Partial,
    /// A snapshot save, a snapshot load or one of their hooks made the call. It is no invocation.
    AgentWork,
    /// A standalone tool invocation made the call. It has no agent oplog to walk.
    StandaloneTool,
}

/// One invocation, or one tool invocation, in a call tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallTreeNode {
    /// How the parent called the node; absent for the root.
    pub call: Option<CallTreeCall>,
    /// The agent that runs the invocation, or that hosts the tool invocation.
    pub agent_id: AgentId,
    /// `<agent ID>.<UUID>`; absent for a tool that agent code called and awaited, and when the
    /// walk does not know it.
    pub invocation_id: Option<String>,
    /// The method name, or `tool:<tool>/<command path>`.
    pub operation: Option<String>,
    /// The oplog index of the invocation's `AgentInvocationStarted` entry, or of the tool
    /// invocation's `Start` entry.
    pub start_index: Option<u64>,
    pub state: CallTreeNodeState,
    /// With `--from-root`, the node is the invocation that the command traces. A trace without
    /// `--from-root` marks no node.
    pub traced: bool,
    pub children: Vec<CallTreeNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CallTreeCall {
    Await,
    Trigger,
    Schedule,
    Tool,
    ToolMiddleware,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CallTreeNodeState {
    /// The walk read the node and every call it made.
    Read,
    /// The scan budget of the server ran out before the walk found the invocation or read all
    /// of its calls, or before it read whether the callee accepted a trigger or a schedule; the
    /// walk needed an entry larger than its entry limit; the walk did not find the start of the
    /// invocation, and entries of the agent's history expired; the oplog of an awaited callee
    /// has no start of the invocation that the walk derives for the call; the oplog of the
    /// callee of a trigger or a schedule has no start of the recorded invocation, and the callee
    /// was created again after the call; or the terminal of the invocation awaits a settlement
    /// that the oplog does not have yet.
    Partial,
    /// The reader may not read the oplog of the node's agent, or the agent does not exist.
    Opaque,
    /// The oplog of the agent has no start of the invocation: it is pending or scheduled, or the
    /// `End` of a trigger or a schedule records that the callee did not accept the call, or the
    /// `Start` of the call records that the host denied it before it ran.
    NotStarted,
}

/// The oplog reads of a walk in one environment. `reads` may retry; `range_reads` must not,
/// because a failed range read can have spent scan allowance on the server.
pub struct CallTreeWalk<'a, C: WorkerClient> {
    pub reads: &'a C,
    pub range_reads: &'a C,
    pub environment_id: Uuid,
    /// The largest number of nodes in the tree, besides the awaited tool invocations that hold a
    /// call on the path to the traced invocation. The walk stops reading the calls of a node when the
    /// tree is full, unless the node can still have a call on that path.
    pub max_nodes: usize,
    /// The number of oplog entries per page of a range read.
    pub page_size: u64,
    /// The largest entry, in bytes, that the walk reads in full when a page omits it, as an
    /// oplog export does (`DEFAULT_MAX_ENTRY_BYTES`). A step that needs a larger entry leaves its
    /// node `partial`.
    pub max_entry_bytes: u64,
}

/// What a step needs to read a node.
enum Target {
    /// An invocation that the walk knows by its ID, with the fingerprint of the agent in which
    /// the walk expects it: the root of a walk down, when the climb read it; or a tool invocation
    /// that a trigger or a schedule started in the agent of the caller.
    Invocation(OwnedInvocationId, Option<AgentFingerprint>),
    Awaited(AgentCall),
    /// A trigger or a schedule whose `End` records the callee's invocation ID, or a call on the
    /// path, whose invocation ID the climb read.
    Accepted(OwnedInvocationId, AgentCall),
    /// A trigger or a schedule whose `End` records that the callee did not accept the call, or a
    /// call whose `Start` records that the host denied it before it ran.
    Unaccepted,
    /// A trigger or a schedule whose `End` the walk did not read.
    Unresolved,
    /// A tool invocation, read in the step of the invocation that called it.
    Tool,
}

struct Slot {
    node: CallTreeNode,
    target: Target,
    parent: usize,
    children: Vec<usize>,
    /// The node has a call that the full tree had no place for.
    truncated: bool,
    /// A tool invocation that holds a call on the path to the traced invocation. It does not
    /// count toward the node limit.
    holds_path: bool,
}

/// A read that the server refused or did not find.
struct Denied;

/// The agent of a step, in the incarnation whose `Create` entry the step read.
struct Incarnation {
    agent_id: AgentId,
    fingerprint: Uuid,
}

/// The invocations below the root on the path to the traced invocation, each with the fingerprint
/// of its agent, and where the walk down placed them. The tree keeps room for the ones that it did
/// not place yet.
#[derive(Default)]
struct Path {
    /// The invocations of the path below the root, the traced invocation first, each with the
    /// fingerprint of its agent, its parent and the operation of a tool invocation.
    steps: Vec<PathStep>,
    /// The slot of each step that the current walk down placed.
    slots: Vec<Option<usize>>,
    traced: Option<OwnedInvocationId>,
}

/// An invocation of the path, the fingerprint of its agent, its parent, and its operation when it
/// is a tool invocation.
type PathStep = (
    OwnedInvocationId,
    AgentFingerprint,
    OwnedInvocationId,
    Option<String>,
);

impl Path {
    fn unplaced(&self) -> impl Iterator<Item = &PathStep> {
        self.steps
            .iter()
            .zip(&self.slots)
            .filter(|(_, slot)| slot.is_none())
            .map(|(step, _)| step)
    }

    /// The step of the invocation that `call` requested, when the walk did not place it yet. The
    /// callee of an agent call derives its invocation ID from the call's request key.
    fn place(&self, call: &AgentCall) -> Option<usize> {
        self.steps
            .iter()
            .zip(&self.slots)
            .position(|((id, fingerprint, _, _), slot)| {
                slot.is_none()
                    && id.agent_id() == Some(&call.agent_id)
                    && call.awaited_invocation_id(*fingerprint) == *id
            })
    }

    /// The step of the tool invocation with `operation` on `agent_id` whose parent is `parent`,
    /// when the walk did not place it yet. Only the `End` of a tool trigger or schedule records
    /// the invocation ID, so a call of the same command can have started it.
    fn tool_step(
        &self,
        agent_id: &AgentId,
        parent: &OwnedInvocationId,
        operation: &str,
    ) -> Option<usize> {
        self.steps
            .iter()
            .zip(&self.slots)
            .position(|((id, _, step_parent, tool), slot)| {
                slot.is_none()
                    && id.agent_id() == Some(agent_id)
                    && step_parent == parent
                    && tool.as_deref() == Some(operation)
            })
    }

    /// Takes back the places of the steps in the slots from `len` on, which a step that turned
    /// opaque removed.
    fn unplace_from(&mut self, len: usize) {
        for slot in &mut self.slots {
            if slot.is_some_and(|slot| slot >= len) {
                *slot = None;
            }
        }
    }

    /// The highest step that the walk did not place. Its parent is the root, or a step that the
    /// walk placed.
    fn highest_unplaced(&self) -> Option<usize> {
        self.slots.iter().rposition(Option::is_none)
    }

    /// The slot of the parent of the highest step that the walk did not place: the root, or the
    /// step above it.
    fn parent_slot(&self, step: usize) -> usize {
        self.slots.get(step + 1).copied().flatten().unwrap_or(0)
    }

    /// The path has a callee of `invocation` that the tree did not place yet.
    fn holds(&self, invocation: &OwnedInvocationId) -> bool {
        self.unplaced()
            .any(|(_, _, parent, _)| parent == invocation)
    }

    /// The node limit for a node that is not on the path.
    fn limit(&self, max_nodes: usize) -> usize {
        max_nodes - self.unplaced().count()
    }
}

/// The node that a `Start` index numbers calls for.
#[derive(Clone, Copy)]
enum Anchor {
    Slot(usize),
    /// The held tool invocation whose `Start` has this index.
    Held(u64),
}

/// What the search for the entry of an invocation found.
struct Search {
    /// The index of the entry, and the invocation that it records.
    found: Option<(u64, PublicAgentInvocation)>,
    /// The search did not find the entry, and the oplog can have it: the search stopped before
    /// the end of the oplog, or it did not read an entry that can be it.
    incomplete: bool,
    last_index: u64,
}

/// What one step up learned about an invocation.
struct Link {
    fingerprint: AgentFingerprint,
    parent: Option<ParentInvocation>,
    /// The invocation is the agent's constructor. The walk down does not show the create that
    /// started it, so the climb does not pass it.
    constructor: bool,
    /// The operation of a tool invocation.
    tool: Option<String>,
}

impl<C: WorkerClient> CallTreeWalk<'_, C> {
    pub async fn walk(&self, root: &OwnedInvocationId) -> anyhow::Result<CallTree> {
        Ok(self.walk_down(root, None, &mut Path::default()).await?.0)
    }

    /// The whole call tree of `traced`: the climb follows the parent of each invocation up to the
    /// root, or to the highest invocation that it can read, and the walk down starts there. The
    /// invocations of the path count toward `max_nodes`, and the walk down keeps room for them.
    pub async fn walk_from_root(&self, traced: &OwnedInvocationId) -> anyhow::Result<CallTree> {
        standalone_tool_check(traced)?;
        let mut path = vec![];
        let mut current = traced.clone();
        let mut at_limit = false;
        // The fingerprint of the agent of `current` that the climb read.
        let mut fingerprint = None;
        let stop = loop {
            let link = match self.climb_step(&current).await? {
                Ok(link) => link,
                Err(reason) => {
                    let stop = CallTreeStop {
                        agent_id: current.agent_id().copied(),
                        invocation_id: Some(current.to_string()),
                        reason,
                    };
                    // `current` stays the root when the walk read none of its oplog.
                    if let Some((child, child_fingerprint, _, _)) = path.pop() {
                        current = child;
                        fingerprint = Some(child_fingerprint);
                    }
                    break Some(stop);
                }
            };
            fingerprint = Some(link.fingerprint);
            let parent = match link.parent {
                None => break None,
                Some(ParentInvocation::AgentWork(agent_id)) => {
                    break Some(CallTreeStop {
                        agent_id: Some(agent_id),
                        invocation_id: None,
                        reason: CallTreeStopReason::AgentWork,
                    });
                }
                Some(ParentInvocation::Invocation(parent)) => parent,
            };
            // The tree starts at a constructor whatever the node limit, so the limit does not make
            // that tree incomplete.
            let reason = if parent.agent_id().is_none() {
                Some(CallTreeStopReason::StandaloneTool)
            } else if link.constructor
                || parent == current
                || path.iter().any(|(id, _, _, _)| *id == parent)
            {
                Some(CallTreeStopReason::Partial)
            } else if path.len() + 2 > self.max_nodes {
                // The tree has no room for the path, `current` and `parent`.
                at_limit = true;
                Some(CallTreeStopReason::Partial)
            } else {
                None
            };
            if let Some(reason) = reason {
                break Some(CallTreeStop {
                    agent_id: parent.agent_id().copied(),
                    invocation_id: Some(parent.to_string()),
                    reason,
                });
            }
            path.push((current, link.fingerprint, parent.clone(), link.tool));
            current = parent;
        };
        let mut path = Path {
            steps: path,
            slots: vec![],
            traced: Some(traced.clone()),
        };
        let (mut tree, edge_stop) = self
            .walk_down_through_path(current, fingerprint, &mut path)
            .await?;
        // A walk down again from below the climb's stop leaves the nodes of the climb out.
        if edge_stop.is_none() {
            tree.complete &= !at_limit;
        }
        tree.stopped_at = edge_stop.or(stop);
        Ok(tree)
    }

    /// Walks down from `root` until the tree has every invocation of the path. When a walk down
    /// does not place an invocation of the path, it walks down again from the highest such
    /// invocation, and gives where it stopped: the parent of that invocation, with the reason
    /// `opaque` when the parent turned opaque during the walk, and `partial` otherwise.
    async fn walk_down_through_path(
        &self,
        mut root: OwnedInvocationId,
        mut fingerprint: Option<AgentFingerprint>,
        path: &mut Path,
    ) -> anyhow::Result<(CallTree, Option<CallTreeStop>)> {
        let mut stop = None;
        loop {
            let (tree, next) = self.walk_down(&root, fingerprint, path).await?;
            let Some((step, edge_stop)) = next else {
                return Ok((tree, stop));
            };
            root = path.steps[step].0.clone();
            fingerprint = Some(path.steps[step].1);
            path.steps.truncate(step);
            stop = Some(edge_stop);
        }
    }

    /// Walks down from `root`, and gives the highest step of the path that the walk did not place,
    /// if any, with where the walk stopped above it: its parent, and the reason.
    async fn walk_down(
        &self,
        root: &OwnedInvocationId,
        fingerprint: Option<AgentFingerprint>,
        path: &mut Path,
    ) -> anyhow::Result<(CallTree, Option<(usize, CallTreeStop)>)> {
        path.slots = vec![None; path.steps.len()];
        let agent_id = standalone_tool_check(root)?;
        let mut root_node = node(None, *agent_id, None);
        root_node.invocation_id = Some(root.to_string());
        root_node.traced = path.traced.as_ref() == Some(root);
        let mut slots = vec![Slot {
            node: root_node,
            target: Target::Invocation(root.clone(), fingerprint),
            parent: 0,
            children: vec![],
            truncated: false,
            holds_path: false,
        }];
        // The walk reads the invocations of the path first, each after the read of its parent
        // placed it. When a read does not place the next step, the walk down starts again below
        // that parent, and reads no node of the tree that it discards.
        let mut read = vec![0];
        while self
            .read_slot(&mut slots, path, read[read.len() - 1])
            .await?
        {
            let Some(step) = path.highest_unplaced() else {
                break;
            };
            let next = path.parent_slot(step);
            if read.contains(&next) {
                break;
            }
            read.push(next);
        }
        if path.highest_unplaced().is_none() {
            let mut queue = VecDeque::from([0]);
            while let Some(index) = queue.pop_front() {
                if !read.contains(&index) {
                    self.read_slot(&mut slots, path, index).await?;
                }
                queue.extend(slots[index].children.iter().copied());
            }
        }
        let next = path.highest_unplaced().map(|step| {
            let parent = &path.steps[step].2;
            let slot = path.parent_slot(step);
            let stop = CallTreeStop {
                agent_id: parent.agent_id().copied(),
                invocation_id: Some(parent.to_string()),
                reason: match slots[slot].node.state {
                    CallTreeNodeState::Opaque => CallTreeStopReason::Opaque,
                    _ => CallTreeStopReason::Partial,
                },
            };
            (step, stop)
        });
        let tree = CallTree {
            complete: !slots.iter().any(|slot| slot.truncated),
            root: assemble(&mut slots, 0),
            stopped_at: None,
        };
        Ok((tree, next))
    }

    /// Reads the node in `index` when it has an invocation to read, and gives whether it did. The
    /// read of the invocation that called a tool read the tool's calls.
    async fn read_slot(
        &self,
        slots: &mut Vec<Slot>,
        path: &mut Path,
        index: usize,
    ) -> anyhow::Result<bool> {
        match slots[index].target {
            Target::Tool => return Ok(false),
            Target::Unaccepted => {
                slots[index].node.state = CallTreeNodeState::NotStarted;
                return Ok(false);
            }
            Target::Unresolved => {
                slots[index].node.state = CallTreeNodeState::Partial;
                return Ok(false);
            }
            _ => {}
        }
        self.read_node(slots, path, index).await?;
        Ok(true)
    }

    /// Reads one node. A refused read makes the node opaque: it shows only what its parent
    /// recorded about the call, and nothing that the step learned before the refusal.
    async fn read_node(
        &self,
        slots: &mut Vec<Slot>,
        path: &mut Path,
        index: usize,
    ) -> anyhow::Result<()> {
        let as_called = slots[index].node.clone();
        let len = slots.len();
        let state = match self.read_step(slots, path, index).await? {
            Ok(state) => state,
            Err(Denied) => {
                slots.truncate(len);
                path.unplace_from(len);
                slots[index].children.clear();
                slots[index].truncated = false;
                slots[index].node = as_called;
                CallTreeNodeState::Opaque
            }
        };
        slots[index].node.state = state;
        set_tool_states(slots, index, state);
        Ok(())
    }

    /// The reads of [`Self::read_node`], which give the state of the node or a refusal.
    async fn read_step(
        &self,
        slots: &mut Vec<Slot>,
        path: &mut Path,
        index: usize,
    ) -> anyhow::Result<Result<CallTreeNodeState, Denied>> {
        let agent_id = slots[index].node.agent_id;
        let Ok(fingerprint) = self.fingerprint(&agent_id).await? else {
            return Ok(Err(Denied));
        };
        // Every later read expects the incarnation whose `Create` gave the fingerprint, so that
        // an agent that is deleted and created again during the step becomes opaque.
        let incarnation = Incarnation {
            agent_id,
            fingerprint: fingerprint.0,
        };
        // The callee of an agent call derives its invocation ID from the call's request key and
        // its fingerprint at the call. A callee that was deleted and created again after the call
        // has another fingerprint. So the node of an awaited call shows the ID derived from the
        // current fingerprint only when the callee's oplog has its start, and the node of a
        // trigger or a schedule is `not-started` only when its recorded ID derives from the
        // current fingerprint.
        let (invocation_id, derived, earlier_incarnation) = match &slots[index].target {
            // The climb read the root in the incarnation of this fingerprint.
            Target::Invocation(invocation_id, climbed) => (
                invocation_id.clone(),
                false,
                climbed.is_some_and(|climbed| climbed.0 != fingerprint.0),
            ),
            Target::Awaited(call) => (call.awaited_invocation_id(fingerprint), true, false),
            Target::Accepted(invocation_id, call) => (
                invocation_id.clone(),
                false,
                call.awaited_invocation_id(fingerprint) != *invocation_id,
            ),
            Target::Unaccepted | Target::Unresolved | Target::Tool => {
                unreachable!("not read in a step")
            }
        };
        if !derived {
            slots[index].node.invocation_id = Some(invocation_id.to_string());
        }
        let Ok(search) = self.search(&incarnation, &invocation_id, false).await? else {
            return Ok(Err(Denied));
        };
        let Some((start_index, invocation)) = search.found else {
            if derived || earlier_incarnation || search.incomplete {
                return Ok(Ok(CallTreeNodeState::Partial));
            }
            return Ok(
                match self
                    .history_expired(&incarnation, search.last_index)
                    .await?
                {
                    Ok(true) => Ok(CallTreeNodeState::Partial),
                    Ok(false) => Ok(CallTreeNodeState::NotStarted),
                    Err(Denied) => Err(Denied),
                },
            );
        };
        let operation = started_invocation(&invocation).and_then(|(_, operation)| operation);
        slots[index].node.invocation_id = Some(invocation_id.to_string());
        slots[index].node.start_index = Some(start_index);
        if operation.is_some() {
            slots[index].node.operation = operation;
        }
        if search.last_index > start_index {
            self.read_calls(
                slots,
                path,
                index,
                &incarnation,
                &invocation_id,
                start_index,
                search.last_index,
            )
            .await
        } else {
            Ok(Ok(CallTreeNodeState::Read))
        }
    }

    /// Collects the calls of the invocation that started at `start_index`, from the entries after
    /// it up to `last_index`, within one scan allowance of the server.
    async fn read_calls(
        &self,
        slots: &mut Vec<Slot>,
        path: &mut Path,
        index: usize,
        incarnation: &Incarnation,
        invocation_id: &OwnedInvocationId,
        start_index: u64,
        last_index: u64,
    ) -> anyhow::Result<Result<CallTreeNodeState, Denied>> {
        let agent_id = &incarnation.agent_id;
        // The node that each `Start` index numbers calls for: the invocation, its tool
        // invocations, and the custom durable invocations of both.
        let mut anchors = HashMap::from([(start_index, Anchor::Slot(index))]);
        // The tool invocations that the tree did not show, because they did not fit or came after
        // the end of the invocation, by the index of their `Start`, with their owner and whether
        // they came after the end. The tree shows one when a call on the path to the traced
        // invocation turns out to be below it. One from before the end that it still holds when
        // the step ends is a call that the tree omits.
        let mut held = HashMap::<u64, (Anchor, CallTreeNode, bool)>::new();
        // The tree omits a call or a tool invocation of the invocation that came before its end.
        let mut omitted = false;
        // The trigger and schedule calls off the path whose `End` the walk has not read yet: only
        // their `End` gives the invocation that the walk reads next.
        let mut unresolved = HashMap::<u64, (usize, AgentCall)>::new();
        // The tool triggers and schedules whose `End` the walk has not read yet, by the index of
        // their `Start`. A call that the tree did not show, because it did not fit or came after
        // the end of the invocation, has no slot; the walk keeps it only while it can have
        // started the tool invocation of the path.
        let mut tool_calls = BTreeMap::<u64, PendingToolCall>::new();
        let mut allowance: Option<OplogScanAllowance> = None;
        let mut cursor: Option<OplogCursor> = None;
        // An entry that the walk needed but did not read can be a call of the invocation.
        let mut unread = false;
        let read = |unread: bool| {
            if unread {
                CallTreeNodeState::Partial
            } else {
                CallTreeNodeState::Read
            }
        };
        // The invocation recorded its result at the export's return, and its background work can
        // make more calls until its `AgentInvocationSettled`; or the walk did not read a terminal
        // that can be the one of the invocation.
        let mut awaits_settlement = false;
        // The walk read the end of the invocation. It reads on while the path has a callee of the
        // invocation that it did not place yet: a task that the invocation left running can call
        // after the invocation settled. Past the end, it adds only the calls on the path, so that
        // the tree is the tree of the root plus the path.
        let mut ended = false;
        // The range read reached `last_index`. When the walk also read every entry that it
        // needed, it read every `End` that the caller recorded.
        let mut reached_end = false;
        let state = 'read: loop {
            let Ok(page) = self
                .range_reads
                .get_oplog(
                    &self.environment_id,
                    &agent_id.0,
                    Some(start_index + 1),
                    self.page_size,
                    cursor.as_ref(),
                    None,
                    None,
                    Some(&incarnation.fingerprint),
                    Some(last_index),
                    allowance.map(|allowance| allowance.entries),
                    allowance.map(|allowance| allowance.millis),
                )
                .await
                .map(Ok)
                .or_else(denied)?
            else {
                return Ok(Err(Denied));
            };
            let Some(scan) = page.scan else {
                anyhow::bail!("the server returned an oplog range page without its scan");
            };
            for page_entry in &page.entries {
                let needed = match page_entry {
                    PublicOplogPageEntry::Included(_) => true,
                    PublicOplogPageEntry::Omitted(omitted) => match omitted.entry_type.as_str() {
                        "Start" => true,
                        "AgentInvocationFinished" | "AgentInvocationFailed" => {
                            matches!(omitted.attribution, PublicOplogEntryAttribution::Agent(_))
                        }
                        "End" => !unresolved.is_empty() || !tool_calls.is_empty(),
                        "AgentInvocationSettled" => awaits_settlement,
                        _ => false,
                    },
                };
                if !needed {
                    continue;
                }
                let entry = match self.full_entry(incarnation, page_entry).await? {
                    Ok(Some(entry)) => entry,
                    // An unread terminal is no call, but it can be the terminal of the
                    // invocation, and it can await a settlement.
                    Ok(None)
                        if matches!(page_entry, PublicOplogPageEntry::Omitted(omitted)
                            if matches!(omitted.entry_type.as_str(),
                                "AgentInvocationFinished" | "AgentInvocationFailed")) =>
                    {
                        awaits_settlement = true;
                        continue;
                    }
                    // An unread settlement is no call. When it is the one of the invocation, the
                    // walk ends without it, and the node stays partial.
                    Ok(None)
                        if matches!(page_entry, PublicOplogPageEntry::Omitted(omitted)
                            if omitted.entry_type == "AgentInvocationSettled") =>
                    {
                        continue;
                    }
                    Ok(None) => {
                        unread = true;
                        continue;
                    }
                    Err(Denied) => return Ok(Err(Denied)),
                };
                let entry_index = entry.oplog_index.as_u64();
                match &entry.entry {
                    PublicOplogEntry::Start(start) => {
                        // A physical call of a custom durable operation has no invocation ID; its
                        // observational owner is the `Start` of the operation. A call that a host
                        // task makes, such as the tool body of an external tool invocation, has
                        // neither; its `parent_start_index` names the scope that it runs in.
                        let Some(owner) = start
                            .invocation_id
                            .map(|id| id.anchor)
                            .or(start.observational_owner)
                            .or(start.parent_start_index)
                            .and_then(|owner| anchors.get(&owner.as_u64()).copied())
                        else {
                            continue;
                        };
                        // A custom durable operation copies the anchor of its owner, which can be
                        // a held tool invocation that the tree showed since.
                        let owner = match owner {
                            Anchor::Held(tool) => anchors[&tool],
                            owner => owner,
                        };
                        if let Some(call) = AgentCall::from_start(start).map_err(|error| {
                            anyhow::anyhow!("oplog entry {entry_index}: {error}")
                        })? {
                            // A callee on the path to the traced invocation takes the place
                            // that the tree kept for it, below the tool invocations that hold
                            // it.
                            let placed = path.place(&call);
                            if ended && placed.is_none() {
                                continue;
                            }
                            let parent = match (owner, &placed) {
                                (Anchor::Slot(parent), None) => {
                                    Some((parent, path.limit(self.max_nodes)))
                                }
                                (Anchor::Slot(parent), Some(_)) => Some((parent, usize::MAX)),
                                (Anchor::Held(tool), Some(_)) => Some((
                                    show_held(slots, &mut anchors, &mut held, tool),
                                    usize::MAX,
                                )),
                                // A call below a held tool invocation that is not on the path.
                                (Anchor::Held(_), None) => None,
                            };
                            let call_node = node(
                                Some(match call.kind {
                                    AgentCallKind::Await => CallTreeCall::Await,
                                    AgentCallKind::Trigger => CallTreeCall::Trigger,
                                    AgentCallKind::Schedule => CallTreeCall::Schedule,
                                }),
                                call.agent_id,
                                Some(call.method_name.clone()),
                            );
                            let Some(child) = parent.and_then(|(parent, limit)| {
                                push_child(slots, limit, parent, call_node, Target::Unresolved)
                            }) else {
                                omitted = true;
                                if path.unplaced().next().is_none() {
                                    break 'read CallTreeNodeState::Partial;
                                }
                                continue;
                            };
                            if placed.is_some() {
                                let parent = slots[child].parent;
                                hold_path(slots, parent);
                            }
                            let placed = placed.map(|step| {
                                path.slots[step] = Some(child);
                                path.steps[step].0.clone()
                            });
                            slots[child].node.traced = placed.is_some() && placed == path.traced;
                            if start.denial.is_some() {
                                // The host denied the call before it ran, so the callee never
                                // received it. A denial in the `End` alone is no such proof: the
                                // host also denies a result after the callee ran.
                                slots[child].target = Target::Unaccepted;
                            } else if let Some(placed) = placed {
                                // The climb read the invocation of a call on the path, also when
                                // the callee did not start it yet, or the caller did not record
                                // the `End` of a trigger or a schedule.
                                slots[child].target = Target::Accepted(placed, call);
                            } else if call.kind == AgentCallKind::Await {
                                slots[child].target = Target::Awaited(call);
                            } else {
                                unresolved.insert(entry_index, (child, call));
                            }
                        } else if let Some(call) = ToolCall::from_start(start).map_err(|error| {
                            anyhow::anyhow!("oplog entry {entry_index}: {error}")
                        })? {
                            // Like any host call, its `Start` numbers the host calls that it
                            // makes for its owner.
                            anchors.insert(entry_index, owner);
                            let operation = call.operation();
                            let on_path = start.denial.is_none()
                                && path
                                    .tool_step(agent_id, invocation_id, &operation)
                                    .is_some();
                            if ended && !on_path {
                                continue;
                            }
                            let tool = node(
                                Some(match call.kind {
                                    AgentCallKind::Schedule => CallTreeCall::Schedule,
                                    _ => CallTreeCall::Trigger,
                                }),
                                *agent_id,
                                Some(operation),
                            );
                            let shown = match owner {
                                Anchor::Slot(parent) if !ended => push_child(
                                    slots,
                                    path.limit(self.max_nodes),
                                    parent,
                                    tool.clone(),
                                    Target::Unresolved,
                                ),
                                _ => None,
                            };
                            match shown {
                                // The host denied the call before it ran.
                                Some(child) if start.denial.is_some() => {
                                    slots[child].target = Target::Unaccepted;
                                }
                                _ if shown.is_some() || on_path => {
                                    tool_calls.insert(
                                        entry_index,
                                        PendingToolCall {
                                            slot: shown,
                                            owner,
                                            node: tool,
                                            late: ended,
                                        },
                                    );
                                }
                                _ => {
                                    omitted = true;
                                    if path.unplaced().next().is_none() {
                                        break 'read CallTreeNodeState::Partial;
                                    }
                                }
                            }
                        } else if start.function_name == GolemEntityInvoke::FQFN {
                            let (call, operation) = entity_operation(&entry.attribution);
                            let mut tool = node(Some(call), *agent_id, operation);
                            tool.start_index = Some(entry_index);
                            let shown = match owner {
                                Anchor::Slot(parent) if !ended => push_child(
                                    slots,
                                    path.limit(self.max_nodes),
                                    parent,
                                    tool.clone(),
                                    Target::Tool,
                                ),
                                _ => None,
                            };
                            match shown {
                                Some(child) => {
                                    anchors.insert(entry_index, Anchor::Slot(child));
                                }
                                None => {
                                    held.insert(entry_index, (owner, tool, ended));
                                    anchors.insert(entry_index, Anchor::Held(entry_index));
                                    if path.unplaced().next().is_none() {
                                        break 'read CallTreeNodeState::Partial;
                                    }
                                }
                            }
                        } else {
                            anchors.insert(entry_index, owner);
                        }
                    }
                    PublicOplogEntry::End(end) => {
                        if let Some(call) = tool_calls.remove(&end.start_index.as_u64()) {
                            let accepted =
                                ToolCall::accepted_invocation_id(end).map_err(|error| {
                                    anyhow::anyhow!("oplog entry {entry_index}: {error}")
                                })?;
                            let step = accepted.as_ref().and_then(|accepted| {
                                path.tool_step(
                                    agent_id,
                                    invocation_id,
                                    call.node.operation.as_deref().unwrap_or_default(),
                                )
                                .filter(|step| path.steps[*step].0 == *accepted)
                            });
                            match (step, call.slot, accepted) {
                                (Some(step), _, _) => place_tool_call(
                                    slots,
                                    &mut anchors,
                                    &mut held,
                                    path,
                                    step,
                                    call,
                                ),
                                (None, Some(child), Some(accepted)) => {
                                    slots[child].node.invocation_id = Some(accepted.to_string());
                                    slots[child].target = Target::Invocation(
                                        accepted,
                                        Some(AgentFingerprint(incarnation.fingerprint)),
                                    );
                                }
                                (None, Some(child), None) => {
                                    slots[child].target = Target::Unaccepted;
                                }
                                (None, None, _) => omitted |= !call.late,
                            }
                        } else if let Some((child, call)) =
                            unresolved.remove(&end.start_index.as_u64())
                        {
                            match call.accepted_invocation_id(end).map_err(|error| {
                                anyhow::anyhow!("oplog entry {entry_index}: {error}")
                            })? {
                                Some(accepted) => {
                                    slots[child].node.invocation_id = Some(accepted.to_string());
                                    slots[child].target = Target::Accepted(accepted, call);
                                }
                                None => slots[child].target = Target::Unaccepted,
                            }
                        }
                    }
                    PublicOplogEntry::AgentInvocationFinished(_)
                    | PublicOplogEntry::AgentInvocationFailed(_) => {
                        match terminal_awaits_settlement(&entry, invocation_id.id()) {
                            // A terminal that awaits no settlement comes after all the work of
                            // the invocation.
                            Some(false) => ended = true,
                            Some(true) => awaits_settlement = true,
                            None => {}
                        }
                    }
                    PublicOplogEntry::AgentInvocationSettled(settled)
                        if settled.invocation_id == invocation_id.id() =>
                    {
                        ended = true;
                    }
                    _ => {}
                }
                if ended && !path.holds(invocation_id) {
                    break 'read read(unread);
                }
            }
            let granted = match allowance {
                Some(allowance) => OplogScanAllowance {
                    entries: allowance.entries.min(scan.limit.entries),
                    millis: allowance.millis.min(scan.limit.millis),
                },
                None => scan.limit,
            };
            let remaining = granted.after(&scan);
            reached_end = page.next.is_none() && !scan.exhausted;
            match page.next {
                None if scan.exhausted || awaits_settlement || ended => {
                    break 'read CallTreeNodeState::Partial;
                }
                None => break 'read read(unread),
                Some(_) if scan.exhausted || remaining.is_spent() => {
                    break 'read CallTreeNodeState::Partial;
                }
                Some(next) => {
                    allowance = Some(remaining);
                    cursor = Some(next);
                }
            }
        };
        // The caller can lose the `End` of the call to the tool invocation of the path. When the
        // walk read every entry that it needed up to the last entry, it places the tool
        // invocation at the first call of its command whose `End` it did not read. A read that
        // stopped earlier, or that could not read an entry, can have missed the `End` that names
        // it, so the walk does not place it, and starts again below the parent.
        let first = (reached_end && !unread)
            .then(|| {
                tool_calls.iter().find_map(|(start, call)| {
                    path.tool_step(
                        agent_id,
                        invocation_id,
                        call.node.operation.as_deref().unwrap_or_default(),
                    )
                    .map(|step| (*start, step))
                })
            })
            .flatten();
        if let Some((start, step)) = first {
            let call = tool_calls.remove(&start).expect("the walk found the call");
            place_tool_call(slots, &mut anchors, &mut held, path, step, call);
        }
        omitted |= tool_calls
            .values()
            .any(|call| call.slot.is_none() && !call.late);
        if omitted || held.values().any(|(_, _, late)| !late) {
            slots[index].truncated = true;
            return Ok(Ok(CallTreeNodeState::Partial));
        }
        Ok(Ok(state))
    }

    /// One step up: the parent of `invocation_id`, from its start entry, or from its pending entry
    /// when it did not start yet. The step does the reads of a step down without the range read.
    async fn climb_step(
        &self,
        invocation_id: &OwnedInvocationId,
    ) -> anyhow::Result<Result<Link, CallTreeStopReason>> {
        let agent_id = standalone_tool_check(invocation_id)?;
        let Ok(fingerprint) = self.fingerprint(agent_id).await? else {
            return Ok(Err(CallTreeStopReason::Opaque));
        };
        let incarnation = Incarnation {
            agent_id: *agent_id,
            fingerprint: fingerprint.0,
        };
        let Ok(search) = self.search(&incarnation, invocation_id, true).await? else {
            return Ok(Err(CallTreeStopReason::Opaque));
        };
        // The walk does not tell an expired or a missing entry from one that the search did not
        // reach: each one stops the climb at a partial node.
        let Some((_, invocation)) = search.found else {
            return Ok(Err(CallTreeStopReason::Partial));
        };
        let parent = parent_invocation(&invocation)
            .map(ParentInvocation::try_from)
            .transpose()
            .map_err(|error| {
                anyhow::anyhow!("the parent of invocation {invocation_id}: {error}")
            })?;
        Ok(Ok(Link {
            fingerprint,
            parent,
            constructor: matches!(invocation, PublicAgentInvocation::AgentInitialization(_)),
            tool: match &invocation {
                PublicAgentInvocation::ExternalTool(params) => Some(
                    InvocationOperation::tool_operation(&params.tool_name, &params.command_path),
                ),
                _ => None,
            },
        }))
    }

    /// Searches the oplog of the incarnation for the `AgentInvocationStarted` entry of
    /// `invocation_id`, and also for its `PendingAgentInvocation` entry when `pending` is true.
    async fn search(
        &self,
        incarnation: &Incarnation,
        invocation_id: &OwnedInvocationId,
        pending: bool,
    ) -> anyhow::Result<Result<Search, Denied>> {
        let kinds = if pending {
            "(agent-invocation-started OR pending-agent-invocation)"
        } else {
            "agent-invocation-started"
        };
        let Ok(page) = self
            .reads
            .get_oplog(
                &self.environment_id,
                &incarnation.agent_id.0,
                None,
                self.page_size,
                None,
                Some(&format!("{kinds} AND \"{}\"", invocation_id.uuid())),
                None,
                Some(&incarnation.fingerprint),
                None,
                None,
                None,
            )
            .await
            .map(Ok)
            .or_else(denied)?
        else {
            return Ok(Err(Denied));
        };
        // The search matches its terms in any text of an entry, such as the request of a host
        // call, so the walk takes only an entry of the wanted type with the invocation's ID.
        let wanted = |entry_type: &str| {
            entry_type == "AgentInvocationStarted"
                || (pending && entry_type == "PendingAgentInvocation")
        };
        // An entry that the walk did not read can be the invocation's.
        let mut unread = false;
        for page_entry in &page.entries {
            if let PublicOplogPageEntry::Omitted(omitted) = page_entry
                && !wanted(&omitted.entry_type)
            {
                continue;
            }
            let entry = match self.full_entry(incarnation, page_entry).await? {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    unread = true;
                    continue;
                }
                Err(Denied) => return Ok(Err(Denied)),
            };
            let invocation = match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => &params.invocation,
                PublicOplogEntry::PendingAgentInvocation(params) if pending => &params.invocation,
                _ => continue,
            };
            if started_invocation(invocation).is_some_and(|(id, _)| id == invocation_id.id()) {
                return Ok(Ok(Search {
                    found: Some((entry.oplog_index.as_u64(), invocation.clone())),
                    incomplete: false,
                    last_index: page.last_index,
                }));
            }
        }
        Ok(Ok(Search {
            found: None,
            incomplete: unread || page.next.is_some(),
            last_index: page.last_index,
        }))
    }

    /// Whether entries of the agent's history expired. A search without a cursor starts at the
    /// retained start of the oplog, so it does not find the start of an invocation below it. The
    /// server keeps the `Create` entry at index 1 readable, so the history expired when the entry
    /// at index 2 did. The one-entry page omits a large entry.
    async fn history_expired(
        &self,
        incarnation: &Incarnation,
        last_index: u64,
    ) -> anyhow::Result<Result<bool, Denied>> {
        if last_index < 2 {
            return Ok(Ok(false));
        }
        match self
            .range_reads
            .get_oplog(
                &self.environment_id,
                &incarnation.agent_id.0,
                Some(2),
                1,
                None,
                None,
                None,
                Some(&incarnation.fingerprint),
                Some(2),
                None,
                None,
            )
            .await
        {
            Ok(_) => Ok(Ok(false)),
            Err(golem_client::Error::Item(WorkerError::Error400(body)))
                if body.code == api::error_code::OPLOG_EXPIRED =>
            {
                Ok(Ok(true))
            }
            Err(error) => denied(error),
        }
    }

    /// The fingerprint of the agent, from the `instance_id` of its `Create` entry. The entry
    /// endpoint reads `Create` also after the entries before the retained start expired, when
    /// a page from index 1 fails.
    async fn fingerprint(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Result<AgentFingerprint, Denied>> {
        let Ok(first) = self
            .reads
            .get_oplog_entry(
                &self.environment_id,
                &agent_id.0,
                1,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .map(Ok)
            .or_else(denied)?
        else {
            return Ok(Err(Denied));
        };
        match first.into_entry().map_err(anyhow::Error::msg)?.entry {
            PublicOplogEntry::Create(create) => Ok(Ok(AgentFingerprint(create.instance_id))),
            _ => anyhow::bail!("the oplog of agent {agent_id} has no Create entry at index 1"),
        }
    }

    /// The full form of an entry that a page includes or omits, or `None` for an omitted entry
    /// larger than `max_entry_bytes`, which the walk does not read.
    async fn full_entry(
        &self,
        incarnation: &Incarnation,
        entry: &PublicOplogPageEntry,
    ) -> anyhow::Result<Result<Option<PublicOplogEntryWithIndex>, Denied>> {
        match entry {
            PublicOplogPageEntry::Included(entry) => Ok(Ok(Some(entry.clone()))),
            PublicOplogPageEntry::Omitted(omitted) if omitted.size > self.max_entry_bytes => {
                Ok(Ok(None))
            }
            PublicOplogPageEntry::Omitted(omitted) => self
                .reads
                .get_oplog_entry(
                    &self.environment_id,
                    &incarnation.agent_id.0,
                    omitted.oplog_index.as_u64(),
                    Some(omitted.component_revision.into()),
                    None,
                    Some(&incarnation.fingerprint),
                    None,
                    None,
                    None,
                )
                .await
                .map(Ok)
                .or_else(denied)
                .and_then(|read| match read {
                    Ok(read) => Ok(Ok(Some(read.into_entry().map_err(anyhow::Error::msg)?))),
                    Err(denied) => Ok(Err(denied)),
                }),
        }
    }
}

/// The ID and the operation of an invocation that an `AgentInvocationStarted` entry starts.
fn started_invocation(
    invocation: &PublicAgentInvocation,
) -> Option<(InvocationId, Option<String>)> {
    match invocation {
        PublicAgentInvocation::AgentInitialization(params) => Some((params.invocation_id, None)),
        PublicAgentInvocation::AgentMethodInvocation(params) => {
            Some((params.invocation_id, Some(params.method_name.clone())))
        }
        PublicAgentInvocation::ExternalTool(params) => Some((
            params.invocation_id,
            Some(InvocationOperation::tool_operation(
                &params.tool_name,
                &params.command_path,
            )),
        )),
        PublicAgentInvocation::ProcessOplogEntries(params) => Some((params.invocation_id, None)),
        PublicAgentInvocation::WebhookDelivery(params) => Some((params.invocation_id, None)),
        PublicAgentInvocation::SaveSnapshot(_)
        | PublicAgentInvocation::LoadSnapshot(_)
        | PublicAgentInvocation::ManualUpdate(_) => None,
    }
}

/// The parent invocation that an invocation records; `None` for a request from outside Golem, such
/// as a webhook delivery, and for an invocation that records no parent.
fn parent_invocation(invocation: &PublicAgentInvocation) -> Option<&PublicParentInvocation> {
    match invocation {
        PublicAgentInvocation::AgentInitialization(params) => params.parent_invocation.as_ref(),
        PublicAgentInvocation::AgentMethodInvocation(params) => params.parent_invocation.as_ref(),
        PublicAgentInvocation::ExternalTool(params) => params.parent_invocation.as_ref(),
        PublicAgentInvocation::WebhookDelivery(_)
        | PublicAgentInvocation::ProcessOplogEntries(_)
        | PublicAgentInvocation::SaveSnapshot(_)
        | PublicAgentInvocation::LoadSnapshot(_)
        | PublicAgentInvocation::ManualUpdate(_) => None,
    }
}

/// The agent of an invocation; a standalone tool invocation has no agent oplog to walk.
fn standalone_tool_check(invocation_id: &OwnedInvocationId) -> anyhow::Result<&AgentId> {
    invocation_id.agent_id().ok_or_else(|| {
        anyhow::anyhow!(
            "a standalone tool invocation has no agent oplog to walk; trace an invocation of an agent"
        )
    })
}

/// Whether `entry`, the terminal of `invocation_id`, awaits a settlement; `None` when `entry` is not
/// that terminal. An entity body records its own `AgentInvocationFailed`, which is not the
/// terminal of the invocation.
fn terminal_awaits_settlement(
    entry: &PublicOplogEntryWithIndex,
    invocation_id: InvocationId,
) -> Option<bool> {
    let (id, awaits_settlement) = match &entry.entry {
        PublicOplogEntry::AgentInvocationFinished(finished) => {
            (finished.invocation_id, finished.awaits_settlement)
        }
        PublicOplogEntry::AgentInvocationFailed(failed) => {
            (failed.invocation_id, failed.awaits_settlement)
        }
        _ => return None,
    };
    (id == invocation_id && matches!(entry.attribution, PublicOplogEntryAttribution::Agent(_)))
        .then_some(awaits_settlement)
}

/// Turns a refused or missing read into [`Denied`]: the server answers both with the same
/// status, so that a reader without the grant cannot tell whether the agent exists.
fn denied<T>(error: golem_client::Error<WorkerError>) -> anyhow::Result<Result<T, Denied>> {
    match error {
        golem_client::Error::Item(WorkerError::Error403(_) | WorkerError::Error404(_)) => {
            Ok(Err(Denied))
        }
        error => Err(Err::<(), _>(error).map_service_error().unwrap_err().into()),
    }
}

fn node(call: Option<CallTreeCall>, agent_id: AgentId, operation: Option<String>) -> CallTreeNode {
    CallTreeNode {
        call,
        agent_id,
        invocation_id: None,
        operation,
        start_index: None,
        state: CallTreeNodeState::Partial,
        traced: false,
        children: vec![],
    }
}

/// Gives the tool invocations below `index`, which its step read, the state of that step.
fn set_tool_states(slots: &mut [Slot], index: usize, state: CallTreeNodeState) {
    for child in slots[index].children.clone() {
        if matches!(slots[child].target, Target::Tool) {
            slots[child].node.state = state;
            set_tool_states(slots, child, state);
        }
    }
}

/// Shows the held tool invocation whose `Start` has the index `tool`, and the held ones above it,
/// so that a call on the path to the traced invocation can be placed below it. A tool invocation
/// costs no reads, so the node limit does not bound the ones that hold the path.
fn show_held(
    slots: &mut Vec<Slot>,
    anchors: &mut HashMap<u64, Anchor>,
    held: &mut HashMap<u64, (Anchor, CallTreeNode, bool)>,
    tool: u64,
) -> usize {
    let Some((owner, node, _)) = held.remove(&tool) else {
        let Some(Anchor::Slot(shown)) = anchors.get(&tool) else {
            unreachable!("a held anchor names a held or a shown tool invocation")
        };
        return *shown;
    };
    let parent = match owner {
        Anchor::Slot(parent) => parent,
        Anchor::Held(owner) => show_held(slots, anchors, held, owner),
    };
    let child = push_child(slots, usize::MAX, parent, node, Target::Tool)
        .expect("a push without a limit adds the child");
    anchors.insert(tool, Anchor::Slot(child));
    child
}

/// A tool trigger or schedule whose `End` the walk did not read yet.
struct PendingToolCall {
    /// The node of the call, when the tree shows it.
    slot: Option<usize>,
    owner: Anchor,
    node: CallTreeNode,
    /// The call came after the end of the invocation.
    late: bool,
}

/// Places the tool invocation of the step `step` of the path at the tool trigger or schedule
/// `call`: at its node, or at a new node below its owner when the tree did not show it.
fn place_tool_call(
    slots: &mut Vec<Slot>,
    anchors: &mut HashMap<u64, Anchor>,
    held: &mut HashMap<u64, (Anchor, CallTreeNode, bool)>,
    path: &mut Path,
    step: usize,
    call: PendingToolCall,
) {
    let child = call.slot.unwrap_or_else(|| {
        let parent = match call.owner {
            Anchor::Slot(parent) => parent,
            Anchor::Held(tool) => show_held(slots, anchors, held, tool),
        };
        push_child(slots, usize::MAX, parent, call.node, Target::Unresolved)
            .expect("a push without a limit adds the child")
    });
    let parent = slots[child].parent;
    hold_path(slots, parent);
    let (id, fingerprint, _, _) = &path.steps[step];
    slots[child].node.invocation_id = Some(id.to_string());
    slots[child].node.traced = path.traced.as_ref() == Some(id);
    slots[child].target = Target::Invocation(id.clone(), Some(*fingerprint));
    path.slots[step] = Some(child);
}

/// Marks the tool invocations at and above `parent` as holding a call on the path. A tool that
/// the tree showed before it turned out to hold the path counted toward the limit until then.
fn hold_path(slots: &mut [Slot], mut parent: usize) {
    while matches!(slots[parent].target, Target::Tool) && !slots[parent].holds_path {
        slots[parent].holds_path = true;
        parent = slots[parent].parent;
    }
}

/// Adds a child to `parent`, or `None` when the tree has `limit` nodes that count toward the node
/// limit.
fn push_child(
    slots: &mut Vec<Slot>,
    limit: usize,
    parent: usize,
    node: CallTreeNode,
    target: Target,
) -> Option<usize> {
    if limit != usize::MAX && slots.iter().filter(|slot| !slot.holds_path).count() >= limit {
        return None;
    }
    slots.push(Slot {
        node,
        target,
        parent,
        children: vec![],
        truncated: false,
        holds_path: false,
    });
    let child = slots.len() - 1;
    slots[parent].children.push(child);
    Some(child)
}

/// The kind and the operation of the entity whose `Start` has `attribution`.
fn entity_operation(attribution: &PublicOplogEntryAttribution) -> (CallTreeCall, Option<String>) {
    let PublicOplogEntryAttribution::Entity(context) = attribution else {
        return (CallTreeCall::Tool, None);
    };
    let entity = &context.invocation.entity;
    let call = match entity.kind {
        PublicAgentEntityKind::Tool => CallTreeCall::Tool,
        PublicAgentEntityKind::ToolMiddleware => CallTreeCall::ToolMiddleware,
    };
    let command_path = match &context.invocation.operation {
        Some(PublicEntityInvocationOperation::Tool(operation)) => operation.command_path.as_slice(),
        None => &[],
    };
    (
        call,
        Some(InvocationOperation::tool_operation(
            &entity.name,
            command_path,
        )),
    )
}

fn assemble(slots: &mut [Slot], index: usize) -> CallTreeNode {
    let children = std::mem::take(&mut slots[index].children);
    let mut node = slots[index].node.clone();
    node.children = children
        .into_iter()
        .map(|child| assemble(slots, child))
        .collect();
    node
}

#[cfg(test)]
mod tests;
