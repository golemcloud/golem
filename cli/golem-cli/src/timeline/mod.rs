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

//! The timeline of an agent, and of one of its invocations (7.5 Rules 4 and 9): its invocations,
//! waits, outgoing calls, controls and errors in oplog order, each with its timestamp, its
//! invocation and, for a control, the principal that asked for it.
//!
//! A timeline is a view over oplog pages. One page of a timeline is one page of the oplog query
//! [`timeline_query`], which selects only the entries that a timeline shows. The invocation of an
//! entry comes from the invocation IDs on the entries: an invocation entry names its invocation,
//! and a `Start` names the record that numbers the call (its `DurableInvocationId` anchor). The
//! anchor is the invocation's `AgentInvocationStarted`, or the `Start` of an entity body or of a
//! custom durable invocation, whose own anchor leads further up. The timeline reads an anchor
//! that is not on the page by its index.

use crate::error::service::{MapServiceError, ServiceError};
use golem_client::api::WorkerClient;
use golem_common::base_model::api::error_code;
use golem_common::model::caller::PublicCaller;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_common::model::oplog::{
    OplogCursor, OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogPageEntry,
};
use golem_common::model::{AgentId, InvocationId, OwnedInvocationId, Timestamp};
use serde::Serialize;
use std::collections::HashMap;
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;
use uuid::Uuid;

/// The host functions whose calls are waits.
const WAITS: &[&str] = &[
    "golem::api::get_promise_result",
    "golem::rpc::invocation::await",
    "golem::tool::internal::await-invoke-results",
    "clocks::monotonic-clock::wait-for",
    "clocks::monotonic-clock::wait-until",
    "io::poll::poll",
    "golem:websocket/client::receive",
    "golem:websocket/client::receive-with-timeout",
    "golem::tool::host::tool-stdin-closed::wait",
];

/// The host functions whose calls are outgoing calls: agent RPC, tool calls and HTTP requests.
const CALLS: &[&str] = &[
    "golem::rpc::wasm-rpc::invoke_and_await",
    "golem::rpc::wasm-rpc::trigger",
    "golem::rpc::wasm-rpc::schedule",
    "golem::entity::invoke",
    "golem::tool::mcp::call",
    "http::client::send",
];

/// The host functions whose calls are tool calls that the host rejected before the tool ran.
const REJECTED_CALLS: &[&str] = &["golem::tool::internal::invocation-rejected"];

/// The entry types that a timeline shows.
const KINDS: &[&str] = &[
    "PendingAgentInvocation",
    "AgentInvocationStarted",
    "AgentInvocationReturned",
    "AgentInvocationFinished",
    "AgentInvocationFailed",
    "AgentInvocationSettled",
    "CancelPendingInvocation",
    "Error",
    "SimulatedCrash",
    "ResumeRequested",
    "PendingUpdate",
    "Revert",
    "ActivatePlugin",
    "DeactivatePlugin",
];

/// The entry types that a timeline shows only when they have a requester. Without a requester, the
/// executor wrote them for itself, for example at a suspend.
const REQUESTED_KINDS: &[&str] = &["Interrupted", "Resumed"];

/// The oplog query of a timeline: the entries whose type is in [`KINDS`], the entries whose type is
/// in [`REQUESTED_KINDS`] and that have a requester, and the `Start` entries whose function is in
/// [`WAITS`], [`CALLS`] or [`REJECTED_CALLS`]. A custom durable function with one of these names
/// also matches.
pub fn timeline_query() -> String {
    let exactly = |names: &mut dyn Iterator<Item = &&str>| {
        let names = names.map(|name| name.replace('/', "\\/"));
        format!("/^({})$/", names.collect::<Vec<_>>().join("|"))
    };
    format!(
        "entry-type:{} OR (entry-type:{} AND requester:/.+/) OR function-name:{}",
        exactly(&mut KINDS.iter()),
        exactly(&mut REQUESTED_KINDS.iter()),
        exactly(&mut WAITS.iter().chain(CALLS).chain(REJECTED_CALLS))
    )
}

/// The record that a call belongs to: the record that numbers it (`invocation_id`), or else the
/// custom durable operation that observes it (`observational_owner`), or else the scope that its
/// host task runs in (`parent_start_index`).
fn owner_of(start: &StartParams) -> Option<OplogIndex> {
    start
        .invocation_id
        .map(|id| id.anchor)
        .or(start.observational_owner)
        .or(start.parent_start_index)
}

/// One page of a timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelinePage {
    pub entries: Vec<TimelineEntry>,
    /// The cursor of the next page, when the oplog has entries after this page. A page with a
    /// cursor can have fewer entries, or none.
    pub cursor: Option<TimelineCursor>,
}

/// The cursor of the next page of a timeline: the oplog cursor of the next page, and the
/// fingerprint of the incarnation of the agent that the earlier pages read. Its text is
/// `<fingerprint>.<oplog cursor>`. The next page reads only that incarnation, so a cursor of an
/// agent that was deleted and created again fails as not found.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineCursor {
    pub fingerprint: Uuid,
    pub next: OplogCursor,
}

impl Display for TimelineCursor {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.fingerprint, self.next)
    }
}

impl FromStr for TimelineCursor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (fingerprint, next) = value
            .split_once('.')
            .ok_or_else(|| "Invalid timeline cursor".to_string())?;
        Ok(Self {
            fingerprint: fingerprint
                .parse()
                .map_err(|_| "Invalid fingerprint in the timeline cursor".to_string())?,
            next: next.parse()?,
        })
    }
}

/// One entry of a timeline.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineEntry {
    pub oplog_index: OplogIndex,
    pub timestamp: Timestamp,
    /// The invocation of the entry, `<agent ID>.<UUID>`. None for an entry of the agent itself,
    /// and for an entry whose invocation the retained oplog does not keep.
    pub invocation_id: Option<String>,
    #[serde(flatten)]
    pub event: TimelineEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TimelineEvent {
    /// A step of an invocation. `operation` and `caller` are on its acceptance and its start.
    #[serde(rename_all = "camelCase")]
    Invocation {
        phase: InvocationPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        operation: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<PublicCaller>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The start of a wait, such as for a promise, a timer or the result of a call. `denial` is
    /// the reason why the host denied the wait before it ran.
    Wait {
        function: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        denial: Option<String>,
    },
    /// The start of an outgoing call: an agent call, a tool call or an HTTP request. `denial` is
    /// the reason why the host denied the call before it ran.
    Call {
        function: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        denial: Option<String>,
    },
    /// A tool call that the host rejected before the tool ran.
    RejectedCall {
        function: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        denial: Option<String>,
    },
    /// A control of the agent or of an invocation, with the principal that asked for it. The
    /// entry that records the effect of the control names its requester.
    Control { action: String, actor: PublicCaller },
    /// A failure of the agent, or of the invocation that the entry names.
    Error { error: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InvocationPhase {
    /// Accepted, and queued until the agent runs it.
    Pending,
    /// Accepted, and queued until a later time.
    Scheduled,
    Started,
    /// The method returned its streams; the invocation goes on until the streams end.
    Returned,
    Finished,
    Failed,
    /// The background work of the invocation ended after its result.
    Settled,
    /// Removed from the queue before it started.
    Cancelled,
}

/// The invocation of an entry before the anchors are followed.
enum Owner {
    Agent,
    Invocation(InvocationId),
    /// The `Start` at this index, or the `AgentInvocationStarted`, numbers the entry's call.
    Anchor(OplogIndex),
}

/// The timeline event of `entry`, with what names its invocation. `None` for an entry that a
/// timeline does not show.
fn classify(
    attribution: &PublicOplogEntryAttribution,
    entry: &PublicOplogEntry,
) -> Option<(TimelineEvent, Owner)> {
    use PublicOplogEntry as E;
    let invocation = |phase, id: InvocationId| {
        (
            TimelineEvent::Invocation {
                phase,
                operation: None,
                caller: None,
                error: None,
            },
            Owner::Invocation(id),
        )
    };
    let control = |action: &str, actor: &PublicCaller, owner| {
        (
            TimelineEvent::Control {
                action: action.to_string(),
                actor: actor.clone(),
            },
            owner,
        )
    };
    Some(match entry {
        E::PendingAgentInvocation(params) => {
            let phase = if params.not_before.is_some() {
                InvocationPhase::Scheduled
            } else {
                InvocationPhase::Pending
            };
            accepted(phase, &params.invocation)
        }
        // A start carries the invocation ID that the executor recorded, also for a snapshot run
        // and a manual update, whose acceptance has none.
        E::AgentInvocationStarted(params) => (
            accepted(InvocationPhase::Started, &params.invocation).0,
            Owner::Invocation(params.invocation_id),
        ),
        E::AgentInvocationReturned(params) => {
            invocation(InvocationPhase::Returned, params.invocation_id)
        }
        E::AgentInvocationFinished(params) => {
            invocation(InvocationPhase::Finished, params.invocation_id)
        }
        E::AgentInvocationFailed(params) => (
            TimelineEvent::Invocation {
                phase: InvocationPhase::Failed,
                operation: None,
                caller: None,
                error: Some(params.error.clone()),
            },
            Owner::Invocation(params.invocation_id),
        ),
        E::AgentInvocationSettled(params) => {
            invocation(InvocationPhase::Settled, params.invocation_id)
        }
        // The cancel of a pending invocation with a requester is a control of that invocation.
        E::CancelPendingInvocation(params) => match &params.requester {
            Some(requester) => control(
                "cancel-invocation",
                requester,
                Owner::Invocation(params.invocation_id),
            ),
            None => invocation(InvocationPhase::Cancelled, params.invocation_id),
        },
        // An entity body records the key of its own Store as the invocation ID of its error, so
        // the error belongs to the invocation that called the entity.
        E::Error(params) => (
            TimelineEvent::Error {
                error: params.error.clone(),
            },
            match attribution {
                PublicOplogEntryAttribution::Entity(context) => {
                    Owner::Anchor(context.invocation.start_index)
                }
                PublicOplogEntryAttribution::Agent(_) => {
                    params.invocation_id.map_or(Owner::Agent, Owner::Invocation)
                }
            },
        ),
        E::Start(params) => {
            let function = params.function_name.clone();
            let denial = params.denial.clone();
            let event = if WAITS.contains(&function.as_str()) {
                TimelineEvent::Wait { function, denial }
            } else if CALLS.contains(&function.as_str()) {
                TimelineEvent::Call { function, denial }
            } else if REJECTED_CALLS.contains(&function.as_str()) {
                TimelineEvent::RejectedCall { function, denial }
            } else {
                return None;
            };
            let owner = owner_of(params).map_or(Owner::Agent, Owner::Anchor);
            (event, owner)
        }
        E::Interrupted(params) => control("interrupt", params.requester.as_ref()?, Owner::Agent),
        E::Resumed(params) => control("resume", params.requester.as_ref()?, Owner::Agent),
        E::ResumeRequested(params) => control("resume", &params.requester, Owner::Agent),
        E::SimulatedCrash(params) => control("simulate-crash", &params.requester, Owner::Agent),
        E::PendingUpdate(params) => control("update", &params.requester, Owner::Agent),
        E::Revert(params) => control("revert", &params.requester, Owner::Agent),
        E::ActivatePlugin(params) => control("activate-processor", &params.requester, Owner::Agent),
        E::DeactivatePlugin(params) => {
            control("deactivate-processor", &params.requester, Owner::Agent)
        }
        _ => return None,
    })
}

/// The event of an invocation's acceptance or start, with its operation and caller. The
/// acceptance of a snapshot run or of a manual update has no public invocation ID, so it is the
/// agent's.
fn accepted(phase: InvocationPhase, invocation: &PublicAgentInvocation) -> (TimelineEvent, Owner) {
    use PublicAgentInvocation as I;
    let (id, operation, caller) = match invocation {
        I::AgentInitialization(params) => (
            Some(params.invocation_id),
            "constructor".to_string(),
            Some(&params.caller),
        ),
        I::AgentMethodInvocation(params) => (
            Some(params.invocation_id),
            params.method_name.clone(),
            Some(&params.caller),
        ),
        I::ExternalTool(params) => (
            Some(params.invocation_id),
            format!(
                "tool:{}/{}",
                params.tool_name,
                params.command_path.join(" ")
            ),
            Some(&params.caller),
        ),
        I::ProcessOplogEntries(params) => (
            Some(params.invocation_id),
            "process-oplog-entries".to_string(),
            Some(&params.caller),
        ),
        I::SaveSnapshot(params) => (None, "save-snapshot".to_string(), Some(&params.caller)),
        I::LoadSnapshot(params) => (None, "load-snapshot".to_string(), Some(&params.caller)),
        I::ManualUpdate(params) => (None, "manual-update".to_string(), Some(&params.requester)),
    };
    (
        TimelineEvent::Invocation {
            phase,
            operation: Some(operation),
            caller: caller.cloned(),
            error: None,
        },
        id.map_or(Owner::Agent, Owner::Invocation),
    )
}

/// The invocation that numbers the calls under each anchor, found by following the anchors.
#[derive(Default)]
struct Anchors {
    /// The invocation of each anchor that is resolved: `None` when the chain ends without one.
    resolved: HashMap<OplogIndex, Option<InvocationId>>,
    /// The anchor of each `Start` on the page.
    starts: HashMap<OplogIndex, Option<OplogIndex>>,
}

impl Anchors {
    fn learn(&mut self, index: OplogIndex, entry: &PublicOplogEntry) {
        match entry {
            PublicOplogEntry::AgentInvocationStarted(params) => {
                self.resolved.insert(index, Some(params.invocation_id));
            }
            PublicOplogEntry::Start(params) => {
                self.starts.insert(index, owner_of(params));
            }
            _ => {}
        }
    }

    /// The invocation of the calls under `anchor`. `read` reads the entry at an index, and
    /// returns `None` for an entry below the retained start of the oplog.
    async fn invocation_of(
        &mut self,
        anchor: OplogIndex,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<PublicOplogEntry>>,
    ) -> anyhow::Result<Option<InvocationId>> {
        let mut chain = Vec::new();
        let mut at = anchor;
        let invocation = loop {
            if let Some(known) = self.resolved.get(&at) {
                break *known;
            }
            chain.push(at);
            let parent = match self.starts.get(&at) {
                Some(parent) => *parent,
                None => match read(at).await? {
                    Some(PublicOplogEntry::AgentInvocationStarted(params)) => {
                        break Some(params.invocation_id);
                    }
                    Some(PublicOplogEntry::Start(params)) => owner_of(&params),
                    _ => None,
                },
            };
            // An anchor is always an earlier record; anything else ends the chain.
            match parent {
                Some(parent) if parent < at => at = parent,
                _ => break None,
            }
        };
        for index in chain {
            self.resolved.insert(index, invocation);
        }
        Ok(invocation)
    }
}

/// The entries of one page that a timeline shows, before their invocations are resolved. It
/// keeps only what the timeline needs of each oplog entry, so that a large entry is dropped as
/// soon as it is added.
#[derive(Default)]
struct PageEntries {
    anchors: Anchors,
    shown: Vec<(OplogIndex, Timestamp, TimelineEvent, Owner)>,
}

impl PageEntries {
    /// Adds the next entry of the page, in oplog order.
    fn add(
        &mut self,
        index: OplogIndex,
        attribution: &PublicOplogEntryAttribution,
        entry: &PublicOplogEntry,
    ) {
        self.anchors.learn(index, entry);
        if let Some((event, owner)) = classify(attribution, entry) {
            self.shown.push((index, entry.timestamp(), event, owner));
        }
    }

    /// The timeline entries of the page. With `invocation`, only the entries of that invocation.
    async fn into_timeline(
        self,
        agent_id: AgentId,
        invocation: Option<InvocationId>,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<PublicOplogEntry>>,
    ) -> anyhow::Result<Vec<TimelineEntry>> {
        let Self { mut anchors, shown } = self;
        let mut timeline = Vec::new();
        for (index, timestamp, event, owner) in shown {
            let owner = match owner {
                Owner::Agent => None,
                Owner::Invocation(id) => Some(id),
                Owner::Anchor(anchor) => anchors.invocation_of(anchor, &mut read).await?,
            };
            if invocation.is_some() && owner != invocation {
                continue;
            }
            timeline.push(TimelineEntry {
                oplog_index: index,
                timestamp,
                invocation_id: owner.map(|id| OwnedInvocationId::new(agent_id, id).to_string()),
                event,
            });
        }
        Ok(timeline)
    }
}

/// The value of a read: `None` when the read is below the retained start of the oplog.
fn retained<T>(read: Result<T, ServiceError>) -> anyhow::Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.error_code() == Some(error_code::OPLOG_EXPIRED) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reads one page of the timeline of `agent_id`, or of its invocation `invocation`: one page of
/// at most `count` entries of the timeline query, after `cursor`. It reads each entry that the
/// page omits for its size in full, and each anchor that is not on the page by its index.
pub async fn read_timeline_page(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    invocation: Option<InvocationId>,
    cursor: Option<&TimelineCursor>,
    count: u64,
) -> anyhow::Result<TimelinePage> {
    // Every read of the page expects one incarnation: the one of the earlier pages, or else the
    // one whose `Create` gives the fingerprint. So the pages do not mix the entries of an agent
    // that is deleted and created again while they are read. A read of another incarnation fails
    // as not found.
    let fingerprint = match cursor {
        Some(cursor) => cursor.fingerprint,
        None => match client
            .get_oplog_entry(
                &environment_id.0,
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
            .map_service_error()?
            .into_entry()
            .map_err(anyhow::Error::msg)?
            .entry
        {
            PublicOplogEntry::Create(create) => create.instance_id,
            _ => anyhow::bail!("the oplog of agent {agent_id} has no Create entry at index 1"),
        },
    };
    let page = client
        .get_oplog(
            &environment_id.0,
            &agent_id.0,
            None,
            count,
            cursor.map(|cursor| &cursor.next),
            Some(&timeline_query()),
            None,
            Some(&fingerprint),
            None,
            None,
            None,
        )
        .await
        .map_service_error()?;
    let mut entries = PageEntries::default();
    for entry in page.entries {
        match entry {
            PublicOplogPageEntry::Included(entry) => {
                entries.add(entry.oplog_index, &entry.attribution, &entry.entry)
            }
            PublicOplogPageEntry::Omitted(omitted) => {
                let entry = client
                    .get_oplog_entry(
                        &environment_id.0,
                        &agent_id.0,
                        omitted.oplog_index.as_u64(),
                        Some(omitted.component_revision.into()),
                        None,
                        Some(&fingerprint),
                        None,
                        None,
                        None,
                    )
                    .await
                    .map_service_error()?
                    .into_entry()
                    .map_err(anyhow::Error::msg)?;
                entries.add(entry.oplog_index, &entry.attribution, &entry.entry);
            }
        }
    }
    let entries = entries
        .into_timeline(*agent_id, invocation, async |index| {
            // The server scans the oplog for the component revision of the anchor within its
            // allowance; each read continues the scan where the one before it stopped.
            let mut revision_scan = None;
            loop {
                let Some(read) = retained(
                    client
                        .get_oplog_entry(
                            &environment_id.0,
                            &agent_id.0,
                            index.as_u64(),
                            None,
                            None,
                            Some(&fingerprint),
                            revision_scan.as_ref(),
                            None,
                            None,
                        )
                        .await
                        .map_service_error(),
                )?
                else {
                    return Ok(None);
                };
                match read.entry {
                    Some(entry) => return Ok(Some(entry.entry)),
                    None => revision_scan = Some(read.revision_scan),
                }
            }
        })
        .await?;
    Ok(TimelinePage {
        entries,
        cursor: page.next.map(|next| TimelineCursor { fingerprint, next }),
    })
}

#[cfg(test)]
mod tests;
