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
use golem_common::model::oplog::{
    DurableInvocationId, OplogCursor, OplogIndex, PublicAgentInvocation, PublicOplogEntry,
    PublicOplogPageEntry,
};
use golem_common::model::{AgentId, InvocationId, OwnedInvocationId, Timestamp};
use serde::Serialize;
use std::collections::HashMap;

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

/// One page of a timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelinePage {
    pub entries: Vec<TimelineEntry>,
    /// The cursor of the next page, when the oplog has entries after this page. A page with a
    /// cursor can have fewer entries, or none.
    pub cursor: Option<OplogCursor>,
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
/// an `End`, belongs to the invocation of the call's `Start`. Every other entry is the agent's.
pub(crate) fn owner(entry: &PublicOplogEntry) -> Owner {
    use PublicOplogEntry as E;
    let anchor =
        |id: Option<DurableInvocationId>| id.map_or(Owner::Agent, |id| Owner::Anchor(id.anchor));
    if let Some(start) = call_start(entry) {
        return Owner::Anchor(start);
    }
    match entry {
        E::PendingAgentInvocation(params) => invocation_owner(&params.invocation),
        E::AgentInvocationStarted(params) => invocation_owner(&params.invocation),
        E::AgentInvocationReturned(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationFinished(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationFailed(params) => Owner::Invocation(params.invocation_id),
        E::AgentInvocationSettled(params) => Owner::Invocation(params.invocation_id),
        E::CancelPendingInvocation(params) => Owner::Invocation(params.invocation_id),
        E::Error(params) => params.invocation_id.map_or(Owner::Agent, Owner::Invocation),
        E::Start(params) => anchor(params.invocation_id),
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
        E::Interrupted(params) => control("interrupt", params.requester.as_ref()?),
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

/// The ID, the operation and the caller of an invocation. Snapshot runs and manual updates have
/// no public invocation ID, so their entries are the agent's.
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

/// The invocation that numbers the calls under each anchor, found by following the anchors.
#[derive(Default)]
pub(crate) struct Anchors {
    /// The invocation of each anchor that is resolved: `None` when the chain ends without one.
    resolved: HashMap<OplogIndex, Option<InvocationId>>,
    /// The anchor of each `Start` on the page.
    starts: HashMap<OplogIndex, Option<OplogIndex>>,
}

impl Anchors {
    pub(crate) fn learn(&mut self, index: OplogIndex, entry: &PublicOplogEntry) {
        match entry {
            PublicOplogEntry::AgentInvocationStarted(params) => {
                self.resolved.insert(index, operation(&params.invocation).0);
            }
            PublicOplogEntry::Start(params) => {
                self.starts
                    .insert(index, params.invocation_id.map(|id| id.anchor));
            }
            _ => {}
        }
    }

    /// The invocation of the calls under `anchor`. `read` reads the entry at an index, and
    /// returns `None` for an entry below the retained start of the oplog.
    pub(crate) async fn invocation_of(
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
                        break operation(&params.invocation).0;
                    }
                    Some(PublicOplogEntry::Start(params)) => {
                        params.invocation_id.map(|id| id.anchor)
                    }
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
    fn add(&mut self, index: OplogIndex, entry: &PublicOplogEntry) {
        self.anchors.learn(index, entry);
        if let Some(event) = classify(entry) {
            self.shown
                .push((index, entry.timestamp(), event, owner(entry)));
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

/// The entry that a read of an anchor returned: `None` when the anchor is below the retained
/// start of the oplog.
fn retained(
    read: Result<PublicOplogEntry, ServiceError>,
) -> anyhow::Result<Option<PublicOplogEntry>> {
    match read {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.error_code() == Some(error_code::OPLOG_EXPIRED) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reads the entry of the oplog of `agent_id` at `index` in full: `None` when the entry is below
/// the retained start of the oplog.
pub(crate) async fn read_entry(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    index: OplogIndex,
) -> anyhow::Result<Option<PublicOplogEntry>> {
    retained(
        client
            .get_oplog_entry(
                &environment_id.0,
                &agent_id.0,
                index.as_u64(),
                None,
                None,
                None,
            )
            .await
            .map_service_error()
            .map(|entry| entry.entry),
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
/// each entry that the page omits for its size in full. Returns the cursor of the next page,
/// when the oplog has entries after this page.
pub(crate) async fn read_page(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    start: &PageStart,
    query: Option<&str>,
    count: u64,
    mut add: impl FnMut(OplogIndex, &PublicOplogEntry),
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
            None,
            None,
            None,
            None,
        )
        .await
        .map_service_error()?;
    for entry in page.entries {
        match entry {
            PublicOplogPageEntry::Included(entry) => add(entry.oplog_index, &entry.entry),
            PublicOplogPageEntry::Omitted(omitted) => {
                let entry = client
                    .get_oplog_entry(
                        &environment_id.0,
                        &agent_id.0,
                        omitted.oplog_index.as_u64(),
                        Some(omitted.component_revision.into()),
                        None,
                        None,
                    )
                    .await
                    .map_service_error()?;
                add(entry.oplog_index, &entry.entry);
            }
        }
    }
    Ok(page.next)
}

/// Reads one page of the timeline of `agent_id`, or of its invocation `invocation`: one page of
/// at most `count` entries of the timeline query, after `cursor`. It reads each entry that the
/// page omits for its size in full, and each anchor that is not on the page by its index.
pub async fn read_timeline_page(
    client: &impl WorkerClient,
    environment_id: &EnvironmentId,
    agent_id: &AgentId,
    invocation: Option<InvocationId>,
    cursor: Option<&OplogCursor>,
    count: u64,
) -> anyhow::Result<TimelinePage> {
    let start = cursor.map_or(PageStart::RetainedStart, |cursor| {
        PageStart::Cursor(cursor.clone())
    });
    let mut entries = PageEntries::default();
    let next = read_page(
        client,
        environment_id,
        agent_id,
        &start,
        Some(&timeline_query()),
        count,
        |index, entry| entries.add(index, entry),
    )
    .await?;
    let entries = entries
        .into_timeline(*agent_id, invocation, async |index| {
            read_entry(client, environment_id, agent_id, index).await
        })
        .await?;
    Ok(TimelinePage {
        entries,
        cursor: next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::service::{ServiceErrorKind, ServiceErrorResponse};
    use golem_common::model::account::AccountId;
    use golem_common::model::caller::{
        AccountAuthentication, Pair, PublicAccountPrincipal, PublicPrincipal,
    };
    use golem_common::model::card::{PublicInvocationWalletPin, WalletVersionToken};
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::lucene::CompiledQuery;
    use golem_common::model::oplog::host_functions::HostFunctionName;
    use golem_common::model::oplog::public_oplog_entry::*;
    use golem_common::model::oplog::{
        AgentMethodInvocationParameters, DurableInvocationId, LogLevel, PublicDurableFunctionType,
    };
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
    use golem_schema::Empty;
    use pretty_assertions::assert_eq;
    use std::collections::BTreeMap;
    use test_r::test;
    use uuid::Uuid;

    const AGENT: AgentId = AgentId(Uuid::from_u128(0xa6e7));

    fn invocation(n: u128) -> InvocationId {
        InvocationId(Uuid::from_u128(n))
    }

    fn reference(n: u128) -> Option<String> {
        Some(OwnedInvocationId::new(AGENT, invocation(n)).to_string())
    }

    fn account(n: u128) -> PublicCaller {
        let principal = PublicPrincipal::Account(PublicAccountPrincipal {
            pair: Pair::new("https://golem.example", format!("account:{n}")),
            account_id: AccountId(Uuid::from_u128(n)),
            authentication: AccountAuthentication::ApiToken,
        });
        PublicCaller {
            original: principal.clone(),
            immediate: principal,
            tokens: vec![],
        }
    }

    fn at(index: u64) -> OplogIndex {
        OplogIndex::from_u64(index)
    }

    fn timestamp(index: u64) -> Timestamp {
        Timestamp::from(index * 1000)
    }

    fn method(id: u128, name: &str) -> PublicAgentInvocation {
        PublicAgentInvocation::AgentMethodInvocation(AgentMethodInvocationParameters {
            invocation_id: invocation(id),
            method_name: name.to_string(),
            function_input: TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::string()),
                SchemaValue::String(String::new()),
            ),
            trace_id: TraceId::generate(),
            trace_states: vec![],
            invocation_context: vec![],
            caller: account(1),
        })
    }

    fn started(index: u64, id: u128, name: &str) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            timestamp: timestamp(index),
            invocation: method(id, name),
            wallet_pin: PublicInvocationWalletPin {
                wallet_token: WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 1,
                },
                scope_card_id: None,
            },
        });
        (at(index), entry)
    }

    fn scheduled(index: u64, id: u128, name: &str) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
            timestamp: timestamp(index),
            invocation: method(id, name),
            not_before: Some(timestamp(1_000_000)),
        });
        (at(index), entry)
    }

    fn finished(index: u64, id: u128) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: timestamp(index),
            invocation_id: invocation(id),
            result: golem_common::model::oplog::PublicAgentInvocationResult::ManualUpdate(Empty {}),
            method_name: None,
            consumed_fuel: 0,
            component_revision: golem_common::model::component::ComponentRevision::INITIAL,
        });
        (at(index), entry)
    }

    /// A `Start` of `function`, numbered under the record at `anchor`.
    fn start(index: u64, function: &str, anchor: Option<u64>) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::Start(StartParams {
            timestamp: timestamp(index),
            parent_start_index: None,
            function_name: function.to_string(),
            invocation_id: anchor.map(|anchor| DurableInvocationId::new(at(anchor), 0)),
            observational_owner: None,
            request: None,
            durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
            span_started: None,
            denial: None,
        });
        (at(index), entry)
    }

    fn interrupted(index: u64, actor: Option<u128>) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::Interrupted(InterruptedParams {
            timestamp: timestamp(index),
            requester: actor.map(account),
        });
        (at(index), entry)
    }

    fn resumed(index: u64, actor: Option<u128>) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::Resumed(ResumedParams {
            timestamp: timestamp(index),
            requester: actor.map(account),
        });
        (at(index), entry)
    }

    fn resume_requested(index: u64, actor: u128) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
            timestamp: timestamp(index),
            requester: account(actor),
        });
        (at(index), entry)
    }

    fn crashed(index: u64, actor: u128) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
            timestamp: timestamp(index),
            requester: account(actor),
        });
        (at(index), entry)
    }

    fn cancelled(index: u64, id: u128, actor: Option<u128>) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp: timestamp(index),
            invocation_id: invocation(id),
            requester: actor.map(account),
        });
        (at(index), entry)
    }

    fn control(action: &str, actor: u128) -> TimelineEvent {
        TimelineEvent::Control {
            action: action.to_string(),
            actor: account(actor),
        }
    }

    fn entry(index: u64, invocation_id: Option<u128>, event: TimelineEvent) -> TimelineEntry {
        TimelineEntry {
            oplog_index: at(index),
            timestamp: timestamp(index),
            invocation_id: invocation_id.and_then(reference),
            event,
        }
    }

    fn step(phase: InvocationPhase, operation: Option<&str>) -> TimelineEvent {
        TimelineEvent::Invocation {
            phase,
            operation: operation.map(str::to_string),
            caller: operation.map(|_| account(1)),
            error: None,
        }
    }

    fn wait(function: &str) -> TimelineEvent {
        TimelineEvent::Wait {
            function: function.to_string(),
            denial: None,
        }
    }

    fn call(function: &str) -> TimelineEvent {
        TimelineEvent::Call {
            function: function.to_string(),
            denial: None,
        }
    }

    /// Builds the timeline of `page`, reading anchors outside it from `oplog`. Returns the
    /// timeline and the indexes it read.
    async fn build(
        invocation: Option<InvocationId>,
        page: Vec<(OplogIndex, PublicOplogEntry)>,
        oplog: Vec<(OplogIndex, PublicOplogEntry)>,
    ) -> (Vec<TimelineEntry>, Vec<OplogIndex>) {
        let oplog = oplog.into_iter().collect::<BTreeMap<_, _>>();
        let mut entries = PageEntries::default();
        for (index, entry) in &page {
            entries.add(*index, entry);
        }
        let mut reads = Vec::new();
        let timeline = entries
            .into_timeline(AGENT, invocation, async |index| {
                assert!(!reads.contains(&index), "{index} is read twice");
                reads.push(index);
                Ok(oplog.get(&index).cloned())
            })
            .await
            .unwrap();
        (timeline, reads)
    }

    /// The calls of an invocation keep its ID when another invocation started after it: a call
    /// that the first invocation makes after the second started, and a call in the body of a
    /// tool that the first invocation called, belong to the first.
    #[test]
    async fn calls_belong_to_the_invocation_that_numbers_them() {
        let page = vec![
            started(1, 0xa, "first"),
            start(2, "golem::api::get_promise_result", Some(1)),
            started(3, 0xb, "second"),
            start(4, "golem::entity::invoke", Some(1)),
            start(5, "http::client::send", Some(4)),
            start(6, "filesystem::types::descriptor::stat", Some(3)),
            start(7, "clocks::monotonic-clock::wait-for", Some(3)),
            finished(8, 0xa),
            start(9, "io::poll::poll", None),
        ];

        let (timeline, reads) = build(None, page, vec![]).await;

        assert_eq!(
            timeline,
            vec![
                entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
                entry(2, Some(0xa), wait("golem::api::get_promise_result")),
                entry(3, Some(0xb), step(InvocationPhase::Started, Some("second"))),
                entry(4, Some(0xa), call("golem::entity::invoke")),
                entry(5, Some(0xa), call("http::client::send")),
                entry(7, Some(0xb), wait("clocks::monotonic-clock::wait-for")),
                entry(8, Some(0xa), step(InvocationPhase::Finished, None)),
                entry(9, None, wait("io::poll::poll")),
            ]
        );
        assert_eq!(reads, vec![], "every anchor is on the page");
    }

    /// An anchor that is not on the page is read by its index, once, and a chain of anchors is
    /// followed up to the invocation's start. An anchor below the retained start of the oplog
    /// leaves the call without an invocation.
    #[test]
    async fn anchors_outside_the_page_are_read_by_their_index() {
        let page = vec![
            start(10, "golem::rpc::wasm-rpc::invoke_and_await", Some(7)),
            start(11, "golem::rpc::invocation::await", Some(7)),
            start(12, "http::client::send", Some(1)),
        ];
        let oplog = vec![
            started(2, 0xc, "third"),
            start(7, "custom-durable-invocation", Some(2)),
        ];

        let (timeline, reads) = build(None, page, oplog).await;

        assert_eq!(
            timeline,
            vec![
                entry(
                    10,
                    Some(0xc),
                    call("golem::rpc::wasm-rpc::invoke_and_await")
                ),
                entry(11, Some(0xc), wait("golem::rpc::invocation::await")),
                entry(12, None, call("http::client::send")),
            ]
        );
        assert_eq!(reads, vec![at(7), at(2), at(1)]);
    }

    /// A chain of anchors ends without an invocation at an anchor that is not an earlier record
    /// or not a `Start`, and reads no index twice.
    #[test]
    async fn a_chain_of_anchors_ends_at_an_anchor_that_does_not_lead_up() {
        let page = vec![
            start(20, "golem::entity::invoke", Some(7)),
            start(21, "golem::entity::invoke", Some(8)),
            start(22, "golem::entity::invoke", Some(9)),
        ];
        let oplog = vec![
            start(7, "custom-durable-invocation", Some(7)),
            start(8, "custom-durable-invocation", Some(11)),
            start(11, "custom-durable-invocation", Some(8)),
            (
                at(9),
                PublicOplogEntry::Log(LogParams {
                    timestamp: timestamp(9),
                    level: LogLevel::Info,
                    context: String::new(),
                    message: String::new(),
                    trace_context: None,
                }),
            ),
        ];

        let (timeline, reads) = build(None, page, oplog).await;

        assert_eq!(
            timeline,
            vec![
                entry(20, None, call("golem::entity::invoke")),
                entry(21, None, call("golem::entity::invoke")),
                entry(22, None, call("golem::entity::invoke")),
            ]
        );
        assert_eq!(reads, vec![at(7), at(8), at(9)]);
    }

    fn service_error(code: &str) -> ServiceError {
        ServiceError {
            service_name: "Worker",
            kind: ServiceErrorKind::ErrorResponse(ServiceErrorResponse {
                status_code: 409,
                errors: vec![code.to_string()],
                code: Some(code.to_string()),
                additional_fields: Default::default(),
            }),
        }
    }

    /// A read of an anchor below the retained start of the oplog gives no entry; any other
    /// failed read fails the page.
    #[test]
    fn only_an_expired_anchor_reads_as_no_entry() {
        let entry = start(7, "golem::entity::invoke", None).1;

        assert_eq!(retained(Ok(entry.clone())).unwrap(), Some(entry));
        assert_eq!(
            retained(Err(service_error(error_code::OPLOG_EXPIRED))).unwrap(),
            None
        );
        let failure = retained(Err(service_error("AGENT_NOT_FOUND"))).unwrap_err();
        assert_eq!(
            failure.downcast_ref::<ServiceError>().unwrap().error_code(),
            Some("AGENT_NOT_FOUND")
        );
    }

    /// A control is the entry of its effect with a requester. The timeline of an invocation has
    /// the entries of that invocation, with the cancel of it and its actor; an interrupt, a resume
    /// and a crash of the agent are the agent's own entries. A resume that writes no `Resumed`
    /// writes a `ResumeRequested`, which is also a resume of the agent. The executor's own
    /// interrupt, resume and cancel have no requester: the interrupt and the resume are not on the
    /// timeline, and the cancel is a step of its invocation.
    #[test]
    async fn the_cancel_of_an_invocation_is_on_its_timeline_with_its_actor() {
        let page = vec![
            started(1, 0xa, "first"),
            scheduled(2, 0xd, "later"),
            scheduled(3, 0xe, "other"),
            interrupted(4, Some(7)),
            interrupted(5, None),
            resumed(6, Some(9)),
            resumed(7, None),
            crashed(8, 6),
            cancelled(9, 0xd, Some(8)),
            cancelled(10, 0xe, None),
            (
                at(11),
                PublicOplogEntry::Log(LogParams {
                    timestamp: timestamp(11),
                    level: LogLevel::Info,
                    context: String::new(),
                    message: "control".to_string(),
                    trace_context: None,
                }),
            ),
            resume_requested(12, 5),
        ];

        let (agent, _) = build(None, page.clone(), vec![]).await;
        let (of_invocation, _) = build(Some(invocation(0xd)), page, vec![]).await;

        let invocation_entries = vec![
            entry(
                2,
                Some(0xd),
                step(InvocationPhase::Scheduled, Some("later")),
            ),
            entry(9, Some(0xd), control("cancel-invocation", 8)),
        ];
        assert_eq!(
            agent,
            vec![
                entry(1, Some(0xa), step(InvocationPhase::Started, Some("first"))),
                invocation_entries[0].clone(),
                entry(
                    3,
                    Some(0xe),
                    step(InvocationPhase::Scheduled, Some("other"))
                ),
                entry(4, None, control("interrupt", 7)),
                entry(6, None, control("resume", 9)),
                entry(8, None, control("simulate-crash", 6)),
                invocation_entries[1].clone(),
                entry(10, Some(0xe), step(InvocationPhase::Cancelled, None)),
                entry(12, None, control("resume", 5)),
            ]
        );
        assert_eq!(of_invocation, invocation_entries);
    }

    /// A timeline shows the waits and the calls that the executor records: a websocket receive and
    /// the wait for a closed tool input are waits, a rejected tool call is shown as rejected, and
    /// the creation of a timer and the observed tool RPC functions are not shown. A denied call
    /// shows its denial.
    #[test]
    fn the_timeline_shows_the_recorded_waits_and_calls() {
        let event = |function: &str, denial: Option<&str>| {
            let (_, mut entry) = start(1, function, None);
            if let PublicOplogEntry::Start(params) = &mut entry {
                params.denial = denial.map(str::to_string);
            }
            classify(&entry)
        };
        let wait = |function: &str| TimelineEvent::Wait {
            function: function.to_string(),
            denial: None,
        };

        for function in [
            "golem:websocket/client::receive",
            "golem:websocket/client::receive-with-timeout",
            "golem::tool::host::tool-stdin-closed::wait",
        ] {
            assert_eq!(event(function, None), Some(wait(function)), "{function}");
        }
        for function in [
            "monotonic_clock::subscribe_duration",
            "golem::tool::host::tool-rpc::invoke-and-await",
            "golem::tool::host::tool-rpc::invoke",
            "golem::tool::host::tool-rpc::async-invoke-and-await",
        ] {
            assert_eq!(event(function, None), None, "{function}");
        }
        assert_eq!(
            event("golem::tool::internal::invocation-rejected", None),
            Some(TimelineEvent::RejectedCall {
                function: "golem::tool::internal::invocation-rejected".to_string(),
                denial: None,
            })
        );
        assert_eq!(
            event("http::client::send", Some("the destination is not allowed")),
            Some(TimelineEvent::Call {
                function: "http::client::send".to_string(),
                denial: Some("the destination is not allowed".to_string()),
            })
        );
    }

    /// Each function name that a timeline shows is the name of a host function, so a misspelled
    /// name cannot hide its calls.
    #[test]
    fn the_shown_functions_are_host_functions() {
        for name in WAITS.iter().chain(CALLS).chain(REJECTED_CALLS) {
            assert!(
                !matches!(HostFunctionName::from(*name), HostFunctionName::Custom(_)),
                "{name} is not a host function"
            );
        }
    }

    /// The query of a timeline selects every entry that a timeline shows, and not a call of
    /// another function whose name contains a shown one, nor an entry that only quotes a shown
    /// name.
    #[test]
    fn the_query_selects_the_shown_entries() {
        let query = CompiledQuery::parse(&timeline_query()).unwrap();
        let shown = [
            started(1, 0xa, "first").1,
            scheduled(2, 0xd, "later").1,
            finished(3, 0xa).1,
            interrupted(4, Some(7)).1,
            resumed(4, Some(7)).1,
            resume_requested(4, 7).1,
            crashed(4, 7).1,
            cancelled(4, 0xd, Some(7)).1,
            cancelled(4, 0xd, None).1,
            start(5, "golem::api::get_promise_result", Some(1)).1,
            start(6, "http::client::send", Some(1)).1,
        ];
        for entry in &shown {
            assert!(entry.matches(&query), "{entry:?}");
        }
        let log = |message: &str| {
            PublicOplogEntry::Log(LogParams {
                timestamp: timestamp(7),
                level: LogLevel::Info,
                context: String::new(),
                message: message.to_string(),
                trace_context: None,
            })
        };
        let hidden = [
            start(7, "golem::api::get_promise_result_of_other", Some(1)).1,
            log("golem::api::get_promise_result"),
            log("control"),
            interrupted(8, None).1,
            resumed(8, None).1,
        ];
        for entry in &hidden {
            assert!(!entry.matches(&query), "{entry:?}");
        }
    }
}
