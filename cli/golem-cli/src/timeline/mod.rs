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
use golem_common::model::component::ComponentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_common::model::oplog::{
    DurableInvocationId, OplogCursor, OplogIndex, OplogRevisionScan, OplogScanAllowance,
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryAttribution, PublicOplogEntryRead,
    PublicOplogPageEntry,
};
use golem_common::model::{AgentId, InvocationId, OwnedInvocationId, Timestamp};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;
use std::time::Instant;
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
    "golem::tool::host::tool-rpc::trigger",
    "golem::tool::host::tool-rpc::schedule",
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
/// executor wrote them for itself. An `Interrupted` entry never has a requester, because only
/// Golem interrupts an agent, so a timeline does not show it.
const REQUESTED_KINDS: &[&str] = &["Resumed"];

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
    /// The cursor of the next page, when the oplog has entries after this page or the page is
    /// incomplete. A page with a cursor can have fewer entries, or none.
    pub cursor: Option<TimelineCursor>,
    /// The scan budget of the page ended before the page found the invocation of each of its
    /// entries. The page ends before the first entry whose invocation it did not find, and the
    /// cursor continues from that entry.
    pub incomplete: bool,
}

/// How the invocation of the calls under an anchor is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorLink {
    /// The invocation that numbers the calls: `None` when the chain of anchors ends without one.
    Invocation(Option<InvocationId>),
    /// The calls belong to the invocation of this earlier anchor.
    Parent(OplogIndex),
}

impl AnchorLink {
    /// The link of the anchor at `index`, from the entry that a read of it returned: `None` when
    /// the anchor is below the retained start of the oplog.
    pub(crate) fn of(index: OplogIndex, entry: Option<&PublicOplogEntry>) -> Self {
        match entry {
            Some(PublicOplogEntry::AgentInvocationStarted(params)) => {
                Self::Invocation(Some(params.invocation_id))
            }
            Some(PublicOplogEntry::Start(params)) => match owner_of(params) {
                // An anchor is always an earlier record; anything else ends the chain.
                Some(parent) if parent < index => Self::Parent(parent),
                _ => Self::Invocation(None),
            },
            _ => Self::Invocation(None),
        }
    }
}

/// The cursor of the next page of a timeline. It names the fingerprint of the incarnation of the
/// agent that the earlier pages read, so the next page reads only that incarnation, and a cursor
/// of an agent that was deleted and created again fails as not found.
///
/// The next page reads the oplog page of `page`, or the first oplog page without it, and shows
/// its entries from `show_from`. After an incomplete page, `page` is the oplog page that the
/// incomplete page read again, and `anchors` keeps what the earlier reads found about the anchors
/// of the entries that it did not show, so that the next page does not read them again.
/// `revision_scan` is where the scan for the component revision of the anchors continues.
///
/// Its text is `<fingerprint>.<page>.<show_from>.<revision_scan>.<anchors>`, with an empty field
/// for each value that it does not have. `<anchors>` is a comma-separated list of
/// `<index>=<invocation UUID>`, `<index>=-` for an anchor without an invocation, and
/// `<index>=^<parent index>`, where the parent index is below the index.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineCursor {
    pub fingerprint: Uuid,
    pub page: Option<OplogCursor>,
    pub show_from: Option<OplogIndex>,
    pub revision_scan: Option<OplogRevisionScan>,
    pub anchors: BTreeMap<OplogIndex, AnchorLink>,
}

/// The text of `anchors` in a cursor: a comma-separated list of `<index>=<invocation UUID>`,
/// `<index>=-` for an anchor without an invocation, and `<index>=^<parent index>`, where the
/// parent index is below the index. No anchors are the empty text.
pub(crate) fn anchors_to_text(anchors: &BTreeMap<OplogIndex, AnchorLink>) -> String {
    anchors
        .iter()
        .map(|(index, link)| match link {
            AnchorLink::Invocation(Some(id)) => format!("{index}={}", id.0),
            AnchorLink::Invocation(None) => format!("{index}=-"),
            AnchorLink::Parent(parent) => format!("{index}=^{parent}"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The anchors of the text of [`anchors_to_text`].
pub(crate) fn anchors_from_text(text: &str) -> Result<BTreeMap<OplogIndex, AnchorLink>, ()> {
    let index = |text: &str| {
        text.parse::<u64>()
            .map(OplogIndex::from_u64)
            .map_err(|_| ())
    };
    (!text.is_empty())
        .then(|| text.split(','))
        .into_iter()
        .flatten()
        .map(|anchor| {
            let (at, link) = anchor.split_once('=').ok_or(())?;
            let at = index(at)?;
            let link = match link {
                "-" => AnchorLink::Invocation(None),
                _ => match link.strip_prefix('^') {
                    // A parent is always an earlier anchor, so a chain of links ends.
                    Some(parent) => match index(parent)? {
                        parent if parent < at => AnchorLink::Parent(parent),
                        _ => return Err(()),
                    },
                    None => {
                        AnchorLink::Invocation(Some(InvocationId(link.parse().map_err(|_| ())?)))
                    }
                },
            };
            Ok((at, link))
        })
        .collect()
}

impl Display for TimelineCursor {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let optional = |value: Option<String>| value.unwrap_or_default();
        let anchors = anchors_to_text(&self.anchors);
        write!(
            f,
            "{}.{}.{}.{}.{anchors}",
            self.fingerprint,
            optional(self.page.as_ref().map(ToString::to_string)),
            optional(self.show_from.map(|index| index.to_string())),
            optional(self.revision_scan.map(|scan| scan.to_string())),
        )
    }
}

impl FromStr for TimelineCursor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = |what: &str| format!("Invalid {what} in the timeline cursor");
        let index = |text: &str| {
            text.parse::<u64>()
                .map(OplogIndex::from_u64)
                .map_err(|_| invalid("oplog index"))
        };
        fn optional(text: &str) -> Option<&str> {
            (!text.is_empty()).then_some(text)
        }
        let [fingerprint, page, show_from, revision_scan, anchors] = value
            .split('.')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| "Invalid timeline cursor".to_string())?;
        let anchors = anchors_from_text(anchors).map_err(|_| invalid("anchor"))?;
        Ok(Self {
            fingerprint: fingerprint.parse().map_err(|_| invalid("fingerprint"))?,
            page: optional(page).map(str::parse).transpose()?,
            show_from: optional(show_from).map(index).transpose()?,
            revision_scan: optional(revision_scan).map(str::parse).transpose()?,
            anchors,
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

/// The invocation of an oplog entry before the anchors are followed.
pub(crate) enum Owner {
    Agent,
    Invocation(InvocationId),
    /// The calls under the record at this index belong to the entry's invocation: the `Start`
    /// at the index, or the `AgentInvocationStarted`, numbers the entry's call.
    Anchor(OplogIndex),
}

/// What names the invocation of `entry`. An invocation entry names its invocation; a `Start`
/// names the record that numbers its call; an entry that completes or continues a call, such as
/// an `End`, belongs to the invocation of the call's `Start`. An entity body records the key of
/// its own Store as the invocation ID of its error, so the error belongs to the invocation that
/// called the entity. Every other entry is the agent's.
pub(crate) fn owner(attribution: &PublicOplogEntryAttribution, entry: &PublicOplogEntry) -> Owner {
    use PublicOplogEntry as E;
    let anchor =
        |id: Option<DurableInvocationId>| id.map_or(Owner::Agent, |id| Owner::Anchor(id.anchor));
    if let Some(start) = call_start(entry) {
        return Owner::Anchor(start);
    }
    match entry {
        E::PendingAgentInvocation(params) => invocation_owner(&params.invocation),
        // A start carries the invocation ID that the executor recorded, also for a snapshot run
        // and a manual update, whose acceptance has none.
        E::AgentInvocationStarted(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationReturned(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationFinished(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationFailed(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationSettled(params) => Owner::Invocation(params.invocation_id),
        E::CancelPendingInvocation(params) => Owner::Invocation(params.invocation_id),
        E::Error(params) => match attribution {
            PublicOplogEntryAttribution::Entity(context) => {
                Owner::Anchor(context.invocation.start_index)
            }
            PublicOplogEntryAttribution::Agent(_) => {
                params.invocation_id.map_or(Owner::Agent, Owner::Invocation)
            }
        },
        E::Start(params) => owner_of(params).map_or(Owner::Agent, Owner::Anchor),
        E::SetRetryPolicy(params) => anchor(params.invocation_id),
        E::RemoveRetryPolicy(params) => anchor(params.invocation_id),
        _ => Owner::Agent,
    }
}

/// The `Start` of the call that `entry` completes or continues: the call of an `End`, a
/// `Cancelled`, a frame of a host stream, or the delivery or discard of a completion.
pub(crate) fn call_start(entry: &PublicOplogEntry) -> Option<OplogIndex> {
    use PublicOplogEntry as E;
    match entry {
        E::End(params) => Some(params.start_index),
        E::Cancelled(params) => Some(params.start_index),
        E::HostStreamFrame(params) => Some(params.parent_start_index),
        E::CompletionDelivered(params) => Some(params.start_index),
        E::CompletionDiscarded(params) => Some(params.start_index),
        _ => None,
    }
}

/// The timeline event of `entry`. `None` for an entry that a timeline does not show.
fn classify(entry: &PublicOplogEntry) -> Option<TimelineEvent> {
    use PublicOplogEntry as E;
    let invocation = |phase| TimelineEvent::Invocation {
        phase,
        operation: None,
        caller: None,
        error: None,
    };
    let control = |action: &str, actor: &PublicCaller| TimelineEvent::Control {
        action: action.to_string(),
        actor: actor.clone(),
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
        E::AgentInvocationStarted(params) => accepted(InvocationPhase::Started, &params.invocation),
        E::AgentInvocationReturned(_) => invocation(InvocationPhase::Returned),
        E::AgentInvocationFinished(_) => invocation(InvocationPhase::Finished),
        E::AgentInvocationFailed(params) => TimelineEvent::Invocation {
            phase: InvocationPhase::Failed,
            operation: None,
            caller: None,
            error: Some(params.error.clone()),
        },
        E::AgentInvocationSettled(_) => invocation(InvocationPhase::Settled),
        // The cancel of a pending invocation with a requester is a control of that invocation.
        E::CancelPendingInvocation(params) => match &params.requester {
            Some(requester) => control("cancel-invocation", requester),
            None => invocation(InvocationPhase::Cancelled),
        },
        E::Error(params) => TimelineEvent::Error {
            error: params.error.clone(),
        },
        E::Start(params) => {
            let function = params.function_name.clone();
            let denial = params.denial.clone();
            if WAITS.contains(&function.as_str()) {
                TimelineEvent::Wait { function, denial }
            } else if CALLS.contains(&function.as_str()) {
                TimelineEvent::Call { function, denial }
            } else if REJECTED_CALLS.contains(&function.as_str()) {
                TimelineEvent::RejectedCall { function, denial }
            } else {
                return None;
            }
        }
        E::Resumed(params) => control("resume", params.requester.as_ref()?),
        E::ResumeRequested(params) => control("resume", &params.requester),
        E::SimulatedCrash(params) => control("simulate-crash", &params.requester),
        E::PendingUpdate(params) => control("update", &params.requester),
        E::Revert(params) => control("revert", &params.requester),
        E::ActivatePlugin(params) => control("activate-processor", &params.requester),
        E::DeactivatePlugin(params) => control("deactivate-processor", &params.requester),
        _ => return None,
    })
}

/// The event of an invocation's acceptance or start, with its operation and caller.
fn accepted(phase: InvocationPhase, invocation: &PublicAgentInvocation) -> TimelineEvent {
    let (_, operation, caller) = operation(invocation);
    TimelineEvent::Invocation {
        phase,
        operation: Some(operation),
        caller: caller.cloned(),
        error: None,
    }
}

/// The ID, the operation and the caller of an invocation. The acceptance of a snapshot run or of
/// a manual update has no public invocation ID, so it is the agent's.
pub(crate) fn operation(
    invocation: &PublicAgentInvocation,
) -> (Option<InvocationId>, String, Option<&PublicCaller>) {
    use PublicAgentInvocation as I;
    match invocation {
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
        I::WebhookDelivery(params) => (
            Some(params.invocation_id),
            format!("webhook-delivery:{}", params.webhook_number),
            Some(&params.caller),
        ),
        I::SaveSnapshot(params) => (None, "save-snapshot".to_string(), Some(&params.caller)),
        I::LoadSnapshot(params) => (None, "load-snapshot".to_string(), Some(&params.caller)),
        I::ManualUpdate(params) => (None, "manual-update".to_string(), Some(&params.requester)),
    }
}

fn invocation_owner(invocation: &PublicAgentInvocation) -> Owner {
    operation(invocation)
        .0
        .map_or(Owner::Agent, Owner::Invocation)
}

/// What the timeline knows about the anchors of a page: the link of each anchor that it learned
/// from the page, from a read, or from the cursor.
#[derive(Default)]
pub(crate) struct Anchors {
    links: HashMap<OplogIndex, AnchorLink>,
}

impl Anchors {
    /// Learns the link of the anchor at `index` from its entry on the page. A link that the
    /// cursor carries for it stays: it is the link of the entry followed further up the chain.
    pub(crate) fn learn(&mut self, index: OplogIndex, entry: &PublicOplogEntry) {
        if matches!(
            entry,
            PublicOplogEntry::AgentInvocationStarted(_) | PublicOplogEntry::Start(_)
        ) {
            self.links
                .entry(index)
                .or_insert_with(|| AnchorLink::of(index, Some(entry)));
        }
    }

    /// Follows the links from `anchor`: the invocation of the calls under it, or else the first
    /// anchor of the chain whose link is not known.
    fn follow(&self, anchor: OplogIndex) -> Result<Option<InvocationId>, OplogIndex> {
        let mut at = anchor;
        loop {
            match self.links.get(&at) {
                Some(AnchorLink::Invocation(invocation)) => return Ok(*invocation),
                // A parent is always an earlier anchor, so the chain ends.
                Some(AnchorLink::Parent(parent)) => at = *parent,
                None => return Err(at),
            }
        }
    }

    /// The anchors whose links an earlier read of the page carried.
    pub(crate) fn carrying(carried: &BTreeMap<OplogIndex, AnchorLink>) -> Self {
        Self {
            links: carried
                .iter()
                .map(|(index, link)| (*index, *link))
                .collect(),
        }
    }

    /// The invocation of the calls under `anchor`, or `None` when `read` stopped. `read` gives
    /// the link of the anchor at an index, or `None` when the scan budget ended before the read
    /// found the entry.
    pub(crate) async fn invocation_of(
        &mut self,
        anchor: OplogIndex,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<AnchorLink>>,
    ) -> anyhow::Result<Option<Option<InvocationId>>> {
        loop {
            match self.follow(anchor) {
                Ok(invocation) => return Ok(Some(invocation)),
                Err(unknown) => match read(unknown).await? {
                    Some(link) => {
                        self.links.insert(unknown, link);
                    }
                    None => return Ok(None),
                },
            }
        }
    }

    /// What a later read of the page needs to know about `anchor` without reading it again: its
    /// invocation, or the first anchor of its chain whose link is not known.
    pub(crate) fn carried(&self, anchor: OplogIndex) -> Option<AnchorLink> {
        match self.follow(anchor) {
            Ok(invocation) => Some(AnchorLink::Invocation(invocation)),
            Err(unknown) if unknown != anchor => Some(AnchorLink::Parent(unknown)),
            Err(_) => None,
        }
    }
}

/// Where an incomplete page stops: the first entry that it did not show, and what a later read
/// of the page needs to know about the anchors of the entries from it.
type PageStop = (OplogIndex, BTreeMap<OplogIndex, AnchorLink>);

/// The entries of one page that a timeline shows, before their invocations are resolved. It
/// keeps only what the timeline needs of each oplog entry, so that a large entry is dropped as
/// soon as it is added.
struct PageEntries {
    anchors: Anchors,
    /// The first index that the page shows.
    show_from: OplogIndex,
    shown: Vec<(OplogIndex, Timestamp, TimelineEvent, Owner)>,
}

impl PageEntries {
    fn new(show_from: Option<OplogIndex>, carried: &BTreeMap<OplogIndex, AnchorLink>) -> Self {
        Self {
            anchors: Anchors::carrying(carried),
            show_from: show_from.unwrap_or(OplogIndex::NONE),
            shown: Vec::new(),
        }
    }

    /// Adds the next entry of the page, in oplog order.
    fn add(
        &mut self,
        index: OplogIndex,
        attribution: &PublicOplogEntryAttribution,
        entry: &PublicOplogEntry,
    ) {
        self.anchors.learn(index, entry);
        if index >= self.show_from
            && let Some(event) = classify(entry)
        {
            self.shown
                .push((index, entry.timestamp(), event, owner(attribution, entry)));
        }
    }

    /// Reads the anchors whose links the shown entries need and the page does not know, in
    /// index order, and then the anchors that their links lead to, until all are known or a read
    /// stops. `read` gives the link of the anchor at an index, or `None` when the scan budget of
    /// the page ended before the read found the entry. Reading in index order lets one scan for
    /// the component revision of the anchors continue from anchor to anchor.
    async fn read_anchors(
        &mut self,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<AnchorLink>>,
    ) -> anyhow::Result<()> {
        let mut unknown = self
            .shown
            .iter()
            .filter_map(|(_, _, _, owner)| match owner {
                Owner::Anchor(anchor) => self.anchors.follow(*anchor).err(),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        while let Some(index) = unknown.pop_first() {
            let Some(link) = read(index).await? else {
                return Ok(());
            };
            self.anchors.links.insert(index, link);
            if let AnchorLink::Parent(parent) = link
                && let Err(next) = self.anchors.follow(parent)
            {
                unknown.insert(next);
            }
        }
        Ok(())
    }

    /// The timeline entries of the page, up to the first entry whose invocation is not known.
    /// With `invocation`, only the entries of that invocation. When an entry stops the page, also
    /// gives its index and what a later read of the page needs to know about the anchors of the
    /// entries from it.
    fn into_timeline(
        self,
        agent_id: AgentId,
        invocation: Option<InvocationId>,
    ) -> (Vec<TimelineEntry>, Option<PageStop>) {
        let Self { anchors, shown, .. } = self;
        let mut timeline = Vec::new();
        for (position, (index, timestamp, event, owner)) in shown.iter().enumerate() {
            let owner = match owner {
                Owner::Agent => None,
                Owner::Invocation(id) => Some(*id),
                Owner::Anchor(anchor) => match anchors.follow(*anchor) {
                    Ok(owner) => owner,
                    Err(_) => {
                        let carried = shown[position..]
                            .iter()
                            .filter_map(|(_, _, _, owner)| match owner {
                                Owner::Anchor(anchor) => {
                                    anchors.carried(*anchor).map(|link| (*anchor, link))
                                }
                                _ => None,
                            })
                            .collect();
                        return (timeline, Some((*index, carried)));
                    }
                },
            };
            if invocation.is_some() && owner != invocation {
                continue;
            }
            timeline.push(TimelineEntry {
                oplog_index: *index,
                timestamp: *timestamp,
                invocation_id: owner.map(|id| OwnedInvocationId::new(agent_id, id).to_string()),
                event: event.clone(),
            });
        }
        (timeline, None)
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

/// Reads the entry of the oplog of `agent_id` at `index` in full: `None` when the entry is below
/// the retained start of the oplog. With `fingerprint`, the read fails as not found when the
/// agent is another incarnation.
pub(crate) async fn read_entry(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    index: OplogIndex,
    fingerprint: Option<&Uuid>,
) -> anyhow::Result<Option<PublicOplogEntry>> {
    let Some(read) = retained(
        client
            .get_oplog_entry(
                &environment_id.0,
                &agent_id.0,
                index.as_u64(),
                None,
                None,
                fingerprint,
                None,
                None,
                None,
            )
            .await
            .map_service_error(),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(read.into_entry().map_err(anyhow::Error::msg)?.entry))
}

/// What a read of one entry within the scan allowance of a page found.
pub(crate) enum ScannedEntry {
    /// The allowance ended before the scan for the component revision of the entry reached it.
    Spent,
    /// The entry is below the retained start of the oplog.
    Expired,
    /// The entry, and the component revision that decodes it.
    Found(Box<PublicOplogEntry>, ComponentRevision),
}

/// The scan for the component revisions of the entries of one oplog that one page reads by
/// index. All these scans share one scan budget: the allowance that the server gives the first
/// scan. The server charges a read only for its scan, not for the reads around it, so the time
/// that the first read was granted also bounds the time of all the reads. `point` is where the
/// scan continues, also on a later page.
pub(crate) struct EntryScan {
    pub(crate) point: Option<OplogRevisionScan>,
    remaining: Option<OplogScanAllowance>,
    started: Instant,
    granted_millis: Option<u64>,
}

impl EntryScan {
    pub(crate) fn new(point: Option<OplogRevisionScan>) -> Self {
        Self {
            point,
            remaining: None,
            started: Instant::now(),
            granted_millis: None,
        }
    }

    /// Reads the entry at `index` within what is left of the allowance. `read` makes the read
    /// with the point to continue the scan from and the allowance that is left, and returns
    /// `None` for an entry below the retained start.
    pub(crate) async fn read(
        &mut self,
        index: OplogIndex,
        read: impl AsyncFnOnce(
            Option<&OplogRevisionScan>,
            Option<OplogScanAllowance>,
        ) -> anyhow::Result<Option<PublicOplogEntryRead>>,
    ) -> anyhow::Result<ScannedEntry> {
        if let (Some(left), Some(granted)) = (&mut self.remaining, self.granted_millis) {
            let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            left.millis = left.millis.min(granted.saturating_sub(elapsed));
        }
        if self
            .remaining
            .is_some_and(|left| left.entries == 0 || left.millis == 0)
        {
            return Ok(ScannedEntry::Spent);
        }
        // A scan continues only from a point at or before the entry; else it starts again at the
        // retained start.
        let resume = self.point.filter(|point| point.next_oplog_index <= index);
        let Some(read) = read(resume.as_ref(), self.remaining).await? else {
            return Ok(ScannedEntry::Expired);
        };
        self.remaining = Some(read.scan.limit.after(&read.scan));
        self.granted_millis.get_or_insert(read.scan.limit.millis);
        self.point = Some(read.revision_scan);
        Ok(match read.entry {
            Some(entry) => {
                ScannedEntry::Found(Box::new(entry.entry), read.revision_scan.component_revision)
            }
            None => ScannedEntry::Spent,
        })
    }
}

/// Reads the entry of the oplog of the incarnation `fingerprint` of `agent_id` at `index`, with
/// the scan for its component revision from `resume` within `allowance`: `None` when the entry
/// is below the retained start of the oplog.
pub(crate) async fn read_scanned_entry(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    index: OplogIndex,
    fingerprint: &Uuid,
    resume: Option<&OplogRevisionScan>,
    allowance: Option<OplogScanAllowance>,
) -> anyhow::Result<Option<PublicOplogEntryRead>> {
    // The server takes the point in its string form.
    let resume = resume.map(ToString::to_string);
    retained(
        client
            .get_oplog_entry(
                &environment_id.0,
                &agent_id.0,
                index.as_u64(),
                None,
                None,
                Some(fingerprint),
                resume.as_deref(),
                allowance.map(|left| left.entries),
                allowance.map(|left| left.millis),
            )
            .await
            .map_service_error(),
    )
}

/// Where a paged read of an oplog starts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PageStart {
    /// The cursor of the previous page.
    Cursor(OplogCursor),
    /// The entry at this index.
    From(OplogIndex),
    /// The retained start of the oplog.
    RetainedStart,
}

/// Reads one page of at most `count` entries of the oplog of `agent_id`, of the oplog query
/// `query` when it is given, and adds each entry of the page to `add` in oplog order. It reads
/// each entry that the page omits for its size in full, with the component revision that the page
/// gives for it. With `fingerprint`, every read fails as not found when the agent is another
/// incarnation. Returns the cursor of the next page, when the oplog has entries after this page.
pub(crate) async fn read_page(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    start: &PageStart,
    query: Option<&str>,
    count: u64,
    fingerprint: Option<&Uuid>,
    mut add: impl FnMut(OplogIndex, &PublicOplogEntryAttribution, &PublicOplogEntry),
) -> anyhow::Result<Option<OplogCursor>> {
    let (from, cursor) = match start {
        PageStart::Cursor(cursor) => (None, Some(cursor)),
        PageStart::From(index) => (Some(index.as_u64()), None),
        PageStart::RetainedStart => (None, None),
    };
    let page = client
        .get_oplog(
            &environment_id.0,
            &agent_id.0,
            from,
            count,
            cursor,
            query,
            None,
            fingerprint,
            None,
            None,
            None,
        )
        .await
        .map_service_error()?;
    for entry in page.entries {
        match entry {
            PublicOplogPageEntry::Included(entry) => {
                add(entry.oplog_index, &entry.attribution, &entry.entry)
            }
            PublicOplogPageEntry::Omitted(omitted) => {
                let entry = client
                    .get_oplog_entry(
                        &environment_id.0,
                        &agent_id.0,
                        omitted.oplog_index.as_u64(),
                        Some(omitted.component_revision.into()),
                        None,
                        fingerprint,
                        None,
                        None,
                        None,
                    )
                    .await
                    .map_service_error()?
                    .into_entry()
                    .map_err(anyhow::Error::msg)?;
                add(entry.oplog_index, &entry.attribution, &entry.entry);
            }
        }
    }
    Ok(page.next)
}

/// Reads one page of the timeline of `agent_id`, or of its invocation `invocation`: one page of
/// at most `count` entries of the timeline query, after `cursor`. It reads each entry that the
/// page omits for its size in full, with the component revision that the page gives for it.
///
/// It reads each anchor that is not on the page by its index. The server scans the oplog for the
/// component revision of such an anchor. All these scans of one page share one scan budget: the
/// allowance that the server gives the first scan. The time of the budget also bounds the time of
/// all the anchor reads of the page, also of the reads that need no scan. When the budget ends,
/// the page is incomplete. Its cursor continues the page and the scan where they stopped, and
/// keeps what the page found about the anchors of the entries that it did not show. So every page
/// makes progress, also when the anchors of one entry need more than one budget.
pub async fn read_timeline_page(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    invocation: Option<InvocationId>,
    cursor: Option<&TimelineCursor>,
    count: u64,
) -> anyhow::Result<TimelinePage> {
    // An incomplete page carries at most one anchor for each entry that it did not show.
    if let Some(cursor) = cursor
        && cursor.anchors.len() as u64 > count
    {
        anyhow::bail!(
            "Invalid timeline cursor: it carries more anchors than a page of {count} entries has"
        );
    }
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
    let page_cursor = cursor.and_then(|cursor| cursor.page.as_ref());
    let show_from = cursor.and_then(|cursor| cursor.show_from);
    let carried = cursor
        .map(|cursor| cursor.anchors.clone())
        .unwrap_or_default();
    let mut entries = PageEntries::new(show_from, &carried);
    let next = read_page(
        client,
        environment_id,
        agent_id,
        &page_cursor.map_or(PageStart::RetainedStart, |cursor| {
            PageStart::Cursor(cursor.clone())
        }),
        Some(&timeline_query()),
        count,
        Some(&fingerprint),
        |index, attribution, entry| entries.add(index, attribution, entry),
    )
    .await?;
    let mut scan = EntryScan::new(cursor.and_then(|cursor| cursor.revision_scan));
    entries
        .read_anchors(async |index| {
            Ok(
                match scan
                    .read(index, async |resume, allowance| {
                        read_scanned_entry(
                            client,
                            environment_id,
                            agent_id,
                            index,
                            &fingerprint,
                            resume,
                            allowance,
                        )
                        .await
                    })
                    .await?
                {
                    ScannedEntry::Spent => None,
                    ScannedEntry::Expired => Some(AnchorLink::of(index, None)),
                    ScannedEntry::Found(entry, _) => Some(AnchorLink::of(index, Some(&*entry))),
                },
            )
        })
        .await?;
    let revision_scan = scan.point;
    let (entries, stop) = entries.into_timeline(*agent_id, invocation);
    let incomplete = stop.is_some();
    let cursor = match stop {
        Some((show_from, anchors)) => Some(TimelineCursor {
            fingerprint,
            page: page_cursor.cloned(),
            show_from: Some(show_from),
            revision_scan,
            anchors,
        }),
        None => next.map(|next| {
            // A page with a smaller count than the incomplete page can end before the entry
            // that the incomplete page stopped at.
            let ahead = show_from.filter(|show_from| show_from.as_u64() > next.next_oplog_index);
            TimelineCursor {
                fingerprint,
                page: Some(next),
                show_from: ahead,
                revision_scan,
                anchors: if ahead.is_some() {
                    carried
                } else {
                    BTreeMap::new()
                },
            }
        }),
    };
    Ok(TimelinePage {
        entries,
        cursor,
        incomplete,
    })
}

#[cfg(test)]
mod tests;
