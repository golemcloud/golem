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
//! is the entity's `Start` and its calls are numbered under that index.
//!
//! Each step needs `oplog : read` on its agent. A read that the server refuses or does not find
//! makes the node opaque: the walk shows how the parent called it and nothing below it.

use crate::error::service::MapServiceError;
use golem_client::api::{WorkerClient, WorkerError};
use golem_common::base_model::api;
use golem_common::model::oplog::call_link::{AgentCall, AgentCallKind};
use golem_common::model::oplog::host_functions::GolemEntityInvoke;
use golem_common::model::oplog::{
    HostPayloadPair, OplogCursor, OplogScanAllowance, PublicAgentEntityKind, PublicAgentInvocation,
    PublicEntityInvocationOperation, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex, PublicOplogPageEntry,
};
use golem_common::model::{
    AgentFingerprint, AgentId, InvocationId, InvocationOperation, OwnedInvocationId,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use uuid::Uuid;

/// The call tree below one invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallTree {
    pub root: CallTreeNode,
    /// `false` when the tree reached its node limit or its depth limit: a node in state `partial`
    /// can have more calls than it shows.
    pub complete: bool,
}

/// One invocation, or one tool invocation, in a call tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallTreeNode {
    /// How the parent called the node; absent for the root.
    pub call: Option<CallTreeCall>,
    /// The agent that runs the invocation, or that hosts the tool invocation.
    pub agent_id: AgentId,
    /// `<agent ID>.<UUID>`; absent for a tool invocation, and when the walk does not know it.
    pub invocation_id: Option<String>,
    /// The method name, or `tool:<tool>/<command path>`.
    pub operation: Option<String>,
    /// The oplog index of the invocation's `AgentInvocationStarted` entry, or of the tool
    /// invocation's `Start` entry.
    pub start_index: Option<u64>,
    pub state: CallTreeNodeState,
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

/// The largest number of calls between the root of a call tree and a node. A node at this depth
/// shows none of its calls, and is `partial` when it has any. Each level nests two JSON values
/// in the output (the node and its `children`), and the document adds three, so the deepest
/// value of a tree is at nesting level 3 + 2 × 50 = 103. serde_json, which parses the output of
/// the command for MCP, reads at most 127 levels; the margin leaves room for an envelope, such
/// as the JSON-RPC response of an MCP tool call, and a shallow tree keeps every recursive step on
/// the tree, such as the text output and the serialization, small on the stack.
pub const MAX_CALL_TREE_DEPTH: usize = 50;

/// The oplog reads of a walk in one environment. `reads` may retry; `range_reads` must not,
/// because a failed range read can have spent scan allowance on the server.
pub struct CallTreeWalk<'a, C: WorkerClient> {
    pub reads: &'a C,
    pub range_reads: &'a C,
    pub environment_id: Uuid,
    /// The largest number of nodes in the tree. The walk stops reading the calls of a node when
    /// the tree is full.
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
    Invocation(OwnedInvocationId),
    Awaited(AgentCall),
    /// A trigger or a schedule whose `End` records the callee's invocation ID.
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
    /// The number of calls between the root and the node.
    depth: usize,
    children: Vec<usize>,
    /// The node has a call that the full tree had no place for.
    truncated: bool,
}

/// A read that the server refused or did not find.
struct Denied;

/// The agent of a step, in the incarnation whose `Create` entry the step read.
struct Incarnation {
    agent_id: AgentId,
    fingerprint: Uuid,
}

impl<C: WorkerClient> CallTreeWalk<'_, C> {
    pub async fn walk(&self, root: &OwnedInvocationId) -> anyhow::Result<CallTree> {
        let Some(agent_id) = root.agent_id() else {
            anyhow::bail!(
                "a standalone tool invocation has no agent oplog to walk; trace an invocation of an agent"
            );
        };
        let mut root_node = node(None, *agent_id, None);
        root_node.invocation_id = Some(root.to_string());
        let mut slots = vec![Slot {
            node: root_node,
            target: Target::Invocation(root.clone()),
            depth: 0,
            children: vec![],
            truncated: false,
        }];
        let mut queue = VecDeque::from([0]);
        while let Some(index) = queue.pop_front() {
            if matches!(slots[index].target, Target::Tool) {
                // The step of the invocation that called the tool read the tool's calls.
                queue.extend(slots[index].children.iter().copied());
                continue;
            }
            match slots[index].target {
                Target::Unaccepted => {
                    slots[index].node.state = CallTreeNodeState::NotStarted;
                    continue;
                }
                Target::Unresolved => {
                    slots[index].node.state = CallTreeNodeState::Partial;
                    continue;
                }
                _ => {}
            }
            self.read_node(&mut slots, index).await?;
            queue.extend(slots[index].children.iter().copied());
        }
        Ok(CallTree {
            complete: !slots.iter().any(|slot| slot.truncated),
            root: assemble(&mut slots, 0),
        })
    }

    /// Reads one node. A refused read makes the node opaque: it shows only what its parent
    /// recorded about the call, and nothing that the step learned before the refusal.
    async fn read_node(&self, slots: &mut Vec<Slot>, index: usize) -> anyhow::Result<()> {
        let as_called = slots[index].node.clone();
        let len = slots.len();
        let state = match self.read_step(slots, index).await? {
            Ok(state) => state,
            Err(Denied) => {
                slots.truncate(len);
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
            Target::Invocation(invocation_id) => (invocation_id.clone(), false, false),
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
        let Ok(search) = self
            .reads
            .get_oplog(
                &self.environment_id,
                &agent_id.0,
                None,
                self.page_size,
                None,
                Some(&format!(
                    "agent-invocation-started AND \"{}\"",
                    invocation_id.uuid()
                )),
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
        // call, so the walk takes only the start entry with the invocation's ID.
        let mut started = None;
        // A start entry that the walk did not read can be the invocation's.
        let mut unread = false;
        for page_entry in &search.entries {
            if let PublicOplogPageEntry::Omitted(omitted) = page_entry
                && omitted.entry_type != "AgentInvocationStarted"
            {
                continue;
            }
            let entry = match self.full_entry(&incarnation, page_entry).await? {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    unread = true;
                    continue;
                }
                Err(Denied) => return Ok(Err(Denied)),
            };
            if let PublicOplogEntry::AgentInvocationStarted(params) = &entry.entry
                && let Some((id, operation)) = started_invocation(&params.invocation)
                && id == invocation_id.id()
            {
                started = Some((entry.oplog_index.as_u64(), operation));
                break;
            }
        }
        let Some((start_index, operation)) = started else {
            if derived || earlier_incarnation || unread || search.next.is_some() {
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
        slots[index].node.invocation_id = Some(invocation_id.to_string());
        slots[index].node.start_index = Some(start_index);
        if operation.is_some() {
            slots[index].node.operation = operation;
        }
        if search.last_index > start_index {
            self.read_calls(
                slots,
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
        index: usize,
        incarnation: &Incarnation,
        invocation_id: &OwnedInvocationId,
        start_index: u64,
        last_index: u64,
    ) -> anyhow::Result<Result<CallTreeNodeState, Denied>> {
        let agent_id = &incarnation.agent_id;
        // The node that each `Start` index numbers calls for: the invocation, its tool
        // invocations, and the custom durable invocations of both.
        let mut anchors = HashMap::from([(start_index, index)]);
        // The trigger and schedule calls whose `End` the walk has not read yet.
        let mut unresolved = HashMap::<u64, (usize, AgentCall)>::new();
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
        loop {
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
                        "End" => !unresolved.is_empty(),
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
                        let Some(parent) = start
                            .invocation_id
                            .map(|id| id.anchor)
                            .or(start.observational_owner)
                            .or(start.parent_start_index)
                            .and_then(|owner| anchors.get(&owner.as_u64()).copied())
                        else {
                            continue;
                        };
                        if let Some(call) = AgentCall::from_start(start).map_err(|error| {
                            anyhow::anyhow!("oplog entry {entry_index}: {error}")
                        })? {
                            let Some(child) = push_child(
                                slots,
                                self.max_nodes,
                                parent,
                                node(
                                    Some(match call.kind {
                                        AgentCallKind::Await => CallTreeCall::Await,
                                        AgentCallKind::Trigger => CallTreeCall::Trigger,
                                        AgentCallKind::Schedule => CallTreeCall::Schedule,
                                    }),
                                    call.agent_id,
                                    Some(call.method_name.clone()),
                                ),
                                Target::Unresolved,
                            ) else {
                                if reads_past(slots, self.max_nodes, index, parent) {
                                    continue;
                                }
                                return Ok(Ok(CallTreeNodeState::Partial));
                            };
                            if start.denial.is_some() {
                                // The host denied the call before it ran, so the callee never
                                // received it. A denial in the `End` alone is no such proof: the
                                // host also denies a result after the callee ran.
                                slots[child].target = Target::Unaccepted;
                            } else if call.kind == AgentCallKind::Await {
                                slots[child].target = Target::Awaited(call);
                            } else {
                                unresolved.insert(entry_index, (child, call));
                            }
                        } else if start.function_name == GolemEntityInvoke::FQFN {
                            let (call, operation) = entity_operation(&entry.attribution);
                            let mut tool = node(Some(call), *agent_id, operation);
                            tool.start_index = Some(entry_index);
                            let Some(child) =
                                push_child(slots, self.max_nodes, parent, tool, Target::Tool)
                            else {
                                if reads_past(slots, self.max_nodes, index, parent) {
                                    continue;
                                }
                                return Ok(Ok(CallTreeNodeState::Partial));
                            };
                            anchors.insert(entry_index, child);
                        } else {
                            anchors.insert(entry_index, parent);
                        }
                    }
                    PublicOplogEntry::End(end) => {
                        if let Some((child, call)) = unresolved.remove(&end.start_index.as_u64()) {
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
                            Some(false) => return Ok(Ok(read(unread))),
                            Some(true) => awaits_settlement = true,
                            None => {}
                        }
                    }
                    PublicOplogEntry::AgentInvocationSettled(settled)
                        if settled.invocation_id == invocation_id.id() =>
                    {
                        return Ok(Ok(read(unread)));
                    }
                    _ => {}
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
            match page.next {
                None if scan.exhausted || awaits_settlement => {
                    return Ok(Ok(CallTreeNodeState::Partial));
                }
                None => return Ok(Ok(read(unread))),
                Some(_) if scan.exhausted || remaining.is_spent() => {
                    return Ok(Ok(CallTreeNodeState::Partial));
                }
                Some(next) => {
                    allowance = Some(remaining);
                    cursor = Some(next);
                }
            }
        }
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
        children: vec![],
    }
}

/// Gives the tool invocations below `index`, which its step read, the state of that step. A tool
/// invocation with a call that the tree had no place for is `partial`.
fn set_tool_states(slots: &mut [Slot], index: usize, state: CallTreeNodeState) {
    for child in slots[index].children.clone() {
        if matches!(slots[child].target, Target::Tool) {
            slots[child].node.state = if slots[child].truncated {
                CallTreeNodeState::Partial
            } else {
                state
            };
            set_tool_states(slots, child, state);
        }
    }
}

/// Adds a child to `parent`, or `None` when the tree has `max_nodes` nodes or `parent` is at
/// [`MAX_CALL_TREE_DEPTH`].
fn push_child(
    slots: &mut Vec<Slot>,
    max_nodes: usize,
    parent: usize,
    node: CallTreeNode,
    target: Target,
) -> Option<usize> {
    if slots.len() >= max_nodes || slots[parent].depth == MAX_CALL_TREE_DEPTH {
        slots[parent].truncated = true;
        return None;
    }
    slots.push(Slot {
        node,
        target,
        depth: slots[parent].depth + 1,
        children: vec![],
        truncated: false,
    });
    let child = slots.len() - 1;
    slots[parent].children.push(child);
    Some(child)
}

/// Whether the step of the node `index` reads on after [`push_child`] refused a call of `parent`.
/// A tool invocation at [`MAX_CALL_TREE_DEPTH`] shows none of its calls, but the invocation that
/// the step reads can still make calls that fit in the tree, unless the tree has `max_nodes`
/// nodes.
fn reads_past(slots: &[Slot], max_nodes: usize, index: usize, parent: usize) -> bool {
    parent != index && slots[parent].depth == MAX_CALL_TREE_DEPTH && slots.len() < max_nodes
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
