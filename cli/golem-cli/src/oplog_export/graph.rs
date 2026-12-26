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

//! The graph export: the history of the root and, at each agent call that the walk follows,
//! the invocation that the call started in the callee, nested at the call like a stack trace.
//!
//! The walk is depth first and gives each document to the sink as soon as it renders it. After
//! the entry of a call, it gives an agent document of the callee, the entries of the callee
//! invocation, which can hold calls of their own, and then the agent document of the caller
//! again. It shows nothing else of the callee. It reads the entries before the invocation only
//! when a call of the invocation needs what they recorded about its target, the binding of a
//! persistent RPC client. A callee invocation runs from its
//! `AgentInvocationStarted` entry to its `AgentInvocationSettled` entry, or to its
//! `AgentInvocationFinished` or `AgentInvocationFailed` entry when that entry awaits no
//! settlement. On an agent that runs invocations concurrently, that range also holds entries of
//! the other invocations.
//!
//! The walk finds the callee invocation as the call-tree walk of `golem invocation trace` does:
//! an awaited call gives the callee's invocation ID from its request key and the callee's
//! fingerprint, a trigger and a schedule record the ID in their `End`, and one search finds the
//! `AgentInvocationStarted` entry of the ID. The walk reads through [`OplogReads`] and renders
//! every entry of the invocation, so it does not run that walk itself.
//!
//! The walk follows only calls, so it goes down from the root. A parent link goes up: an oplog
//! records the calling agent, but not the calling invocation, so the walk shows the link and
//! does not follow it. A `create`, `activate`, `fork` or rejected link starts no invocation, and
//! the walk shows it only.
//!
//! The walk reads a callee with the user's authority in the environment that the caller's
//! history recorded for it last before the call, or in the environment of the caller. When the
//! caller's history recorded a fingerprint of the callee before the call, every read of the
//! callee sends it, so the walk never shows an invocation of another incarnation.
//!
//! Only a failed pin of the root and a failed write fail the export. Every other failed read
//! cuts the walk at the place of the read, and the link document and the coverage give the
//! reason. A failed later read of the root keeps the entries before it and ends the walk. When a
//! read failed for another reason than a refused or missing agent, the export fails after it
//! gave the coverage, so that a script sees a damaged report.

use crate::oplog_export::export::{
    EntrySource, OplogExportError, OplogExportOptions, OplogExportSession, OplogExportSink,
    OplogReads, ReadError,
};
use crate::oplog_export::model::{
    COVERAGE_LIST_CAP, CoverageList, FILTER_WITHOUT_LINKS_NOTE, FollowRpcCoverage, GraphCoverage,
    LinksUnknownRef, NotExportedLink, NotExportedReason, NotPairedCall, NotPairedReason,
    OplogExportCoverage, Pairing, ROOT_WITHOUT_LINKS_NOTE, ReportAgentDocument, ReportAgentRef,
    ReportCallRef, ReportLink, ReportLinkKind, TruncatedAgent, TruncationReason,
};
use crate::oplog_export::obfuscator::ExportMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::call_link::{
    AgentCall, AgentCallKind, AgentLink, AgentLinkKind, create_links, end_links, invocation_links,
    is_link_function, start_links,
};
use golem_common::model::oplog::public_oplog_entry::{EndParams, StartParams};
use golem_common::model::oplog::{
    OplogCursor, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryWithIndex, PublicOplogPageEntry,
};
use golem_common::model::{AgentFingerprint, AgentId, InvocationId, OwnedInvocationId};
use std::collections::{BTreeSet, HashMap, HashSet};

/// The default largest number of agents of a graph export, the root included.
pub const DEFAULT_MAX_AGENTS: u32 = 20;

/// How far a graph export follows calls. Depth 0 exports the root only. `max_agents` counts
/// every agent that the report shows an invocation of, the root included, and is at most
/// [`COVERAGE_LIST_CAP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowOptions {
    pub depth: u32,
    pub max_agents: u32,
}

/// Makes the oplog reads of one agent, in one environment, with the user's own authority.
pub trait OplogReadsFactory: Send + Sync {
    type Reads: OplogReads;

    fn for_agent(&self, environment_id: EnvironmentId, agent_id: AgentId) -> Self::Reads;
}

/// The stack of the link reader: it decodes a request or a response, which nests as deep as the
/// value that it holds.
const LINK_STACK_RED_ZONE: usize = 2 << 20;
const LINK_STACK_SIZE: usize = 64 << 20;

/// What the history of a caller recorded last about one target.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Recorded {
    fingerprint: Option<AgentFingerprint>,
    environment_id: Option<EnvironmentId>,
}

impl Recorded {
    /// `true` when nothing earlier can change what `self` says.
    fn is_complete(&self) -> bool {
        self.fingerprint.is_some() && self.environment_id.is_some()
    }

    /// `self`, with what `later` recorded after it.
    fn then(self, later: Recorded) -> Recorded {
        Recorded {
            fingerprint: later.fingerprint.or(self.fingerprint),
            environment_id: later.environment_id.or(self.environment_id),
        }
    }
}

/// What entries recorded about the targets of link calls, as it changed in index order. A call
/// takes what was recorded before its `Start`, also when the walk follows it at its `End` or
/// after a call with a later index.
#[derive(Default)]
struct History(HashMap<AgentId, Vec<(u64, Recorded)>>);

impl History {
    /// Records what the entry at `index` says about `target`. Indexes come in increasing order.
    /// An entry that changes nothing adds nothing, so a client that repeats its binding on
    /// every call keeps one item.
    fn record(
        &mut self,
        index: u64,
        target: AgentId,
        fingerprint: Option<AgentFingerprint>,
        environment_id: Option<EnvironmentId>,
    ) {
        let history = self.0.entry(target).or_default();
        let last = history
            .last()
            .map_or_else(Recorded::default, |(_, recorded)| *recorded);
        let next = last.then(Recorded {
            fingerprint,
            environment_id,
        });
        if next != last {
            history.push((index, next));
        }
    }

    /// What the entries before `index` recorded last about `target`.
    fn before(&self, target: AgentId, index: u64) -> Recorded {
        let Some(history) = self.0.get(&target) else {
            return Recorded::default();
        };
        let after = history.partition_point(|(at, _)| *at < index);
        after
            .checked_sub(1)
            .map_or_else(Recorded::default, |at| history[at].1)
    }
}

/// Which entries of its agent before a call a frame does not read itself.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// The frame reads the agent from its first entry, without a query.
    Nothing,
    /// The frame reads the agent from this index on, without a query.
    Before(u64),
    /// The frame reads only the entries that a query selects.
    Unselected,
}

/// What the entries of an agent that a frame does not read itself recorded about the targets
/// of its link calls. A persistent RPC client keeps the binding of its target across
/// invocations, so a call can use a binding that an earlier invocation recorded.
struct Bindings {
    /// The next index to read.
    next: u64,
    /// The cursor of the page at `next`, so that the server continues its read and does not
    /// read the oplog from its start again.
    cursor: Option<OplogCursor>,
    /// The link `Start` entries whose `End` is not read yet, with the function name and the
    /// targets.
    open: HashMap<u64, (String, Vec<AgentId>)>,
    recorded: History,
    /// A read failed, so the bindings after it are unknown.
    failed: bool,
}

impl Bindings {
    fn new() -> Self {
        Self {
            next: 1,
            cursor: None,
            open: HashMap::new(),
            recorded: History::default(),
            failed: false,
        }
    }

    /// Reads what one entry records. Gives the kind of an entry whose links it cannot read.
    fn read(&mut self, entry: &PublicOplogEntryWithIndex) -> Option<&'static str> {
        let index = entry.oplog_index.as_u64();
        match &entry.entry {
            PublicOplogEntry::Start(start) if is_link_function(&start.function_name) => {
                match decoded(|| start_links(start)) {
                    Ok(links) => {
                        let mut targets = Vec::with_capacity(links.len());
                        for link in links {
                            self.recorded.record(
                                index,
                                link.target,
                                link.fingerprint,
                                link.environment_id,
                            );
                            targets.push(link.target);
                        }
                        self.open
                            .insert(index, (start.function_name.clone(), targets));
                        None
                    }
                    Err(_) => Some("Start"),
                }
            }
            PublicOplogEntry::End(end) => {
                let (function, targets) = self.open.remove(&end.start_index.as_u64())?;
                match decoded(|| end_links(&function, end)) {
                    Ok(links) => {
                        for target in targets {
                            self.recorded.record(
                                index,
                                target,
                                links.fingerprint,
                                links.environment_id,
                            );
                        }
                        for link in links.links {
                            self.recorded.record(
                                index,
                                link.target,
                                link.fingerprint,
                                link.environment_id,
                            );
                        }
                        None
                    }
                    Err(_) => Some("End"),
                }
            }
            PublicOplogEntry::Cancelled(cancelled) => {
                self.open.remove(&cancelled.start_index.as_u64());
                None
            }
            _ => None,
        }
    }
}

/// A link call whose `Start` a frame read and whose `End` it has not read.
struct OpenCall {
    /// The targets that the `Start` names, whose fingerprint and environment the `End` records.
    targets: Vec<AgentId>,
    /// A trigger or a schedule, which the walk follows at its `End`, with its link kind.
    call: Option<(AgentCall, AgentLinkKind)>,
}

/// The entries of one agent document of the walk: the history of the root, or one callee
/// invocation.
struct Frame {
    agent: ReportAgentRef,
    environment_id: EnvironmentId,
    depth: u32,
    call: Option<ReportCallRef>,
    unread: Unread,
    /// What the entries that the frame read recorded about each target.
    recorded: History,
    /// What the entries that the frame does not read recorded, read when a call needs it.
    bindings: Option<Bindings>,
    /// The indexes at or after `bindings.next` that the frame gave to `linksUnknown`, so that
    /// the bindings do not give them again. Only a frame of [`Unread::Unselected`] keeps them.
    unknown: BTreeSet<u64>,
    open: HashMap<u64, OpenCall>,
    /// The number of link documents of the frame.
    links: u64,
}

impl Frame {
    fn new(
        agent: ReportAgentRef,
        environment_id: EnvironmentId,
        depth: u32,
        call: Option<ReportCallRef>,
        unread: Unread,
    ) -> Self {
        Self {
            agent,
            environment_id,
            depth,
            call,
            unread,
            recorded: History::default(),
            bindings: None,
            unknown: BTreeSet::new(),
            open: HashMap::new(),
            links: 0,
        }
    }

    /// `true` when the frame reads the agent from its first entry, without a query.
    fn whole_history(&self) -> bool {
        self.unread == Unread::Nothing
    }

    fn document(&self) -> ReportAgentDocument {
        ReportAgentDocument {
            agent: self.agent.clone(),
            depth: self.depth,
            call: self.call,
        }
    }
}

/// Where a callee invocation ends. The stream reads the invocation from its start. A full
/// `AgentInvocationSettled` entry of the invocation ends the range, and so does a full
/// `AgentInvocationFinished` or `AgentInvocationFailed` entry of the invocation that awaits no
/// settlement. An end entry that stays omitted shows neither its invocation ID nor
/// `awaits_settlement`, so only for such an entry does a search by the invocation ID tell where
/// the invocation ends. Without an end entry, the invocation still runs, and the range goes on to
/// the end of the oplog. So does it after a terminal of the invocation that stays omitted and has
/// no settlement yet, as the walk cannot tell whether the terminal awaits one.
struct InvocationEnd {
    invocation_id: OwnedInvocationId,
    /// The index where the range ends, once a search found it.
    index: Option<u64>,
    /// The index of the `AgentInvocationFinished` or `AgentInvocationFailed` entry of the
    /// invocation, once the stream read it or a search found it.
    terminal: Option<u64>,
}

impl InvocationEnd {
    fn new(invocation_id: OwnedInvocationId) -> Self {
        Self {
            invocation_id,
            index: None,
            terminal: None,
        }
    }

    /// The last index that a search found the invocation at, from its terminal or its end.
    fn bound(&self) -> Option<u64> {
        self.index.max(self.terminal)
    }

    /// Whether the range ends at the entry at `index`.
    async fn ends_at<R: OplogReads>(
        &mut self,
        session: &OplogExportSession<R>,
        index: u64,
        source: &EntrySource,
    ) -> anyhow::Result<bool> {
        if let Some(end) = self.index {
            return Ok(index >= end);
        }
        let id = self.invocation_id.id();
        let omitted = match source {
            EntrySource::Full { entry, .. } => {
                let awaits_settlement = match &entry.entry {
                    _ if Search::Settled.matches(entry, id) => return Ok(true),
                    PublicOplogEntry::AgentInvocationFinished(finished)
                        if Search::Finished.matches(entry, id) =>
                    {
                        finished.awaits_settlement
                    }
                    PublicOplogEntry::AgentInvocationFailed(failed)
                        if Search::Failed.matches(entry, id) =>
                    {
                        failed.awaits_settlement
                    }
                    _ => return Ok(false),
                };
                self.terminal = Some(index);
                return Ok(!awaits_settlement);
            }
            EntrySource::Omitted { omitted, .. } => omitted,
        };
        let Some(search) = [Search::Settled, Search::Finished, Search::Failed]
            .into_iter()
            .find(|search| {
                omitted.entry_type == search.entry_type() && search.attributed(&omitted.attribution)
            })
        else {
            return Ok(false);
        };
        if search == Search::Settled {
            return Ok(
                match find(session, &self.invocation_id, search, index - 1).await? {
                    Found::At(found) | Found::Unread(found) => {
                        self.index = Some(found);
                        found == index
                    }
                    Found::Nothing => false,
                },
            );
        }
        match self.terminal {
            Some(terminal) if terminal != index => return Ok(false),
            Some(_) => {}
            None => match find(session, &self.invocation_id, search, index - 1).await? {
                Found::At(found) | Found::Unread(found) if found != index => {
                    self.terminal = Some(found);
                    return Ok(false);
                }
                Found::At(_) | Found::Unread(_) => {}
                Found::Nothing => return Ok(false),
            },
        }
        // The terminal of the invocation stays omitted, so the walk cannot read whether it
        // awaits a settlement. Without a settlement, its background work can still run, so the
        // range goes on.
        self.terminal = Some(index);
        if let Found::At(settled) | Found::Unread(settled) =
            find(session, &self.invocation_id, Search::Settled, index).await?
        {
            self.index = Some(settled);
        }
        Ok(false)
    }
}

/// The result of a search for one entry of an invocation.
enum Found {
    At(u64),
    /// An entry that can be the one stays omitted; the first such index.
    Unread(u64),
    Nothing,
}

/// Exports the root and the callee invocations of the calls that it follows into the sink: the
/// header, the agent document of the root, the entries with their link documents and the
/// nested callee invocations, then the coverage. The root is read with `options.from` and
/// `options.query`.
pub async fn export_graph<F: OplogReadsFactory>(
    factory: &F,
    environment_id: EnvironmentId,
    agent_id: AgentId,
    mode: ExportMode<'static>,
    options: OplogExportOptions,
    follow: FollowOptions,
    sink: &mut impl OplogExportSink,
) -> anyhow::Result<()> {
    let callee_options = OplogExportOptions {
        from: None,
        query: None,
        ..options.clone()
    };
    let from = options.from;
    let query = options.query.clone();
    let mut root = OplogExportSession::pin(
        factory.for_agent(environment_id, agent_id),
        mode,
        options,
        None,
    )
    .await?;
    sink.header(&root.header())?;
    let mut walk = Walk {
        factory,
        sink,
        mode,
        options: callee_options,
        follow,
        coverage: root.empty_coverage(),
        truncated_agents: CoverageList::default(),
        not_exported: CoverageList::default(),
        links_unknown: CoverageList::default(),
        not_paired: CoverageList::default(),
        agents: HashSet::from([root.agent().agent_id]),
        reached: 0,
        incomplete: false,
        failed_reads: 0,
    };
    let unread = match (from, &query) {
        (_, Some(_)) => Unread::Unselected,
        (Some(from), None) => Unread::Before(from),
        (None, None) => Unread::Nothing,
    };
    let mut frame = Frame::new(root.agent().clone(), environment_id, 0, None, unread);
    walk.sink.agent(&frame.document())?;
    walk.stream(&mut root, &mut frame, from, query.as_deref(), None)
        .await?;
    walk.failed_reads += root.take_failed_reads();
    walk.finish(&frame)
}

struct Walk<'a, F: OplogReadsFactory, S: OplogExportSink> {
    factory: &'a F,
    sink: &'a mut S,
    mode: ExportMode<'static>,
    /// The options of a callee: no `from` and no query.
    options: OplogExportOptions,
    follow: FollowOptions,
    coverage: OplogExportCoverage,
    truncated_agents: CoverageList<TruncatedAgent>,
    not_exported: CoverageList<NotExportedLink>,
    links_unknown: CoverageList<LinksUnknownRef>,
    not_paired: CoverageList<NotPairedCall>,
    /// The agents that the report shows an invocation of, the root included.
    agents: HashSet<AgentId>,
    /// The largest depth of an exported invocation.
    reached: u32,
    /// The walk did not read something that the user asked for.
    incomplete: bool,
    /// The number of reads that failed for another reason than a refused or missing agent.
    failed_reads: u64,
}

impl<F: OplogReadsFactory, S: OplogExportSink> Walk<'_, F, S> {
    /// Gives the entries of `frame` to the sink, from `from` or of `query`, up to `end` or to
    /// the end of the oplog, and follows the links of each entry. A failed page read truncates
    /// the frame.
    async fn stream(
        &mut self,
        session: &mut OplogExportSession<F::Reads>,
        frame: &mut Frame,
        mut from: Option<u64>,
        query: Option<&str>,
        mut end: Option<InvocationEnd>,
    ) -> anyhow::Result<()> {
        let page_size = session.page_size();
        let mut cursor = None;
        let mut last_index = None;
        // The last index before the stream read on after the end of the oplog.
        let mut read_on_after = None;
        'pages: loop {
            let page = match session
                .read_page(from, cursor.as_ref(), page_size, query)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    self.truncate(frame, last_index, &error);
                    break;
                }
            };
            for page_entry in page.entries {
                let (entry, source) = session
                    .render_with_source(page_entry, &mut self.coverage)
                    .await;
                let index = entry.index;
                self.sink.entry(&entry)?;
                last_index = Some(index);
                let (ends, failed_search) = match &mut end {
                    Some(end) => match end.ends_at(session, index, &source).await {
                        Ok(ends) => (ends, None),
                        Err(error) => (false, Some(error)),
                    },
                    None => (false, None),
                };
                self.follow_links(session, frame, index, source).await?;
                if let Some(error) = failed_search {
                    self.truncate(frame, last_index, &error);
                    break 'pages;
                }
                if ends {
                    break 'pages;
                }
            }
            let Some(next) = page.next else {
                // A search found an entry of the invocation after the last page, because the
                // agent appended entries after the read of that page. The stream reads on after
                // the last entry it read.
                let Some(last) = last_index.filter(|last| {
                    end.as_ref()
                        .and_then(InvocationEnd::bound)
                        .is_some_and(|bound| bound > *last)
                }) else {
                    break;
                };
                if read_on_after == Some(last) {
                    let error = anyhow::anyhow!(
                        "the oplog of the agent ends at {last}, before an entry that a search found"
                    );
                    self.truncate(frame, last_index, &error);
                    break;
                }
                read_on_after = Some(last);
                from = Some(last + 1);
                cursor = None;
                continue;
            };
            cursor = Some(next);
        }
        self.close(frame)
    }

    /// Gives the link documents of one entry, and follows its calls.
    async fn follow_links(
        &mut self,
        session: &OplogExportSession<F::Reads>,
        frame: &mut Frame,
        index: u64,
        source: EntrySource,
    ) -> anyhow::Result<()> {
        let (entry, start_function, start) = match source {
            EntrySource::Full {
                entry,
                start_function,
                start,
            } => (entry, start_function, start),
            EntrySource::Omitted {
                omitted,
                open_link_call,
            } => {
                let unknown = match omitted.entry_type.as_str() {
                    "Create" | "Start" | "AgentInvocationStarted" => true,
                    "End" => open_link_call || !frame.whole_history(),
                    _ => false,
                };
                if unknown {
                    self.unknown(frame, index, &omitted.entry_type);
                }
                return Ok(());
            }
        };
        match &entry.entry {
            PublicOplogEntry::Create(create) => {
                for link in create_links(create) {
                    self.show(frame, index, link)?;
                }
            }
            PublicOplogEntry::AgentInvocationStarted(started) => {
                for link in invocation_links(&started.invocation) {
                    self.show(frame, index, link)?;
                }
            }
            PublicOplogEntry::Start(params) => self.start(session, frame, &entry, params).await?,
            PublicOplogEntry::End(end) => match start_function {
                Some(function) if is_link_function(&function) => {
                    self.end(session, frame, index, &function, start, end)
                        .await?;
                }
                Some(_) => {}
                // The frame read every `Start` before it, and gave an omitted one to
                // `linksUnknown`.
                None if frame.whole_history() => {}
                None => self.unknown(frame, index, "End"),
            },
            PublicOplogEntry::Cancelled(cancelled) => {
                self.cancelled(frame, cancelled.start_index.as_u64())?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn start(
        &mut self,
        session: &OplogExportSession<F::Reads>,
        frame: &mut Frame,
        entry: &PublicOplogEntryWithIndex,
        start: &StartParams,
    ) -> anyhow::Result<()> {
        let index = entry.oplog_index.as_u64();
        if !is_link_function(&start.function_name) {
            return Ok(());
        }
        let links = match decoded(|| start_links(start)) {
            Ok(links) => links,
            Err(error) => {
                tracing::debug!(index, error, "Failed to read the links of a Start entry");
                self.unknown(frame, index, "Start");
                return Ok(());
            }
        };
        let call = decoded(|| AgentCall::from_start(start)).ok().flatten();
        let mut open = OpenCall {
            targets: Vec::new(),
            call: None,
        };
        for link in links {
            open.targets.push(link.target);
            match (link.kind, &call) {
                (AgentLinkKind::RpcInvoke, Some(call)) if call.kind == AgentCallKind::Await => {
                    self.follow_call(session, frame, index, link.kind, call, None)
                        .await?;
                }
                (AgentLinkKind::RpcInvoke | AgentLinkKind::RpcScheduled, Some(call)) => {
                    open.call = Some((call.clone(), link.kind));
                }
                (AgentLinkKind::RpcInvoke | AgentLinkKind::RpcScheduled, None) => {
                    self.emit(
                        frame,
                        call_link(link.target, index, link.kind)
                            .not_paired(NotPairedReason::Incomplete),
                    )?;
                }
                _ => self.show(frame, index, link)?,
            }
        }
        frame.open.insert(index, open);
        Ok(())
    }

    async fn end(
        &mut self,
        session: &OplogExportSession<F::Reads>,
        frame: &mut Frame,
        index: u64,
        function: &str,
        start: Option<Box<StartParams>>,
        end: &EndParams,
    ) -> anyhow::Result<()> {
        let recorded = match decoded(|| end_links(function, end)) {
            Ok(recorded) => recorded,
            Err(error) => {
                tracing::debug!(index, error, "Failed to read the links of an End entry");
                self.unknown(frame, index, "End");
                return Ok(());
            }
        };
        let start_index = end.start_index.as_u64();
        // The frame did not read the `Start` when it is before the frame or outside the query,
        // or when recovery records the call again after a revert dropped its first `End`. The
        // session then read it to render the `End`.
        let open = match frame.open.remove(&start_index) {
            Some(open) => Some(open),
            None => {
                let open = start.and_then(|start| open_call(&start));
                if open.is_none() {
                    self.unknown(frame, index, "End");
                }
                open
            }
        };
        if let Some(open) = open {
            for target in &open.targets {
                frame.recorded.record(
                    index,
                    *target,
                    recorded.fingerprint,
                    recorded.environment_id,
                );
            }
            if let Some((call, kind)) = open.call {
                match decoded(|| call.accepted_invocation_id(end)) {
                    Ok(accepted) => {
                        self.follow_call(session, frame, start_index, kind, &call, Some(accepted))
                            .await?;
                    }
                    Err(error) => {
                        tracing::debug!(
                            index,
                            error,
                            "Failed to read the callee invocation of an End entry"
                        );
                        self.unknown(frame, index, "End");
                        self.emit(
                            frame,
                            call_link(call.agent_id, start_index, kind)
                                .not_paired(NotPairedReason::Incomplete),
                        )?;
                    }
                }
            }
        }
        for link in recorded.links {
            frame
                .recorded
                .record(index, link.target, link.fingerprint, link.environment_id);
            self.show(frame, index, link)?;
        }
        Ok(())
    }

    /// Gives the link document of a call, and the callee invocation of the call after it when
    /// the walk follows the call. `accepted` is the callee invocation that the `End` of a
    /// trigger or a schedule records, `Some(None)` when the callee did not accept the call;
    /// `None` for an awaited call.
    async fn follow_call(
        &mut self,
        session: &OplogExportSession<F::Reads>,
        frame: &mut Frame,
        call_index: u64,
        kind: AgentLinkKind,
        call: &AgentCall,
        accepted: Option<Option<OwnedInvocationId>>,
    ) -> anyhow::Result<()> {
        let target = call.agent_id;
        let link = call_link(target, call_index, kind);
        let accepted = match accepted {
            Some(None) => return self.emit(frame, link.not_paired(NotPairedReason::NoMatch)),
            Some(Some(accepted)) => Some(accepted),
            None => None,
        };
        if frame.depth >= self.follow.depth {
            return self.emit(frame, link.not_exported(NotExportedReason::Depth));
        }
        if !self.agents.contains(&target) && self.agents.len() >= self.follow.max_agents as usize {
            return self.emit(frame, link.not_exported(NotExportedReason::Limit));
        }
        let Some(recorded) = self
            .recorded_before(session, frame, target, call_index)
            .await
        else {
            return self.emit(frame, link.not_paired(NotPairedReason::Incomplete));
        };
        let environment_id = recorded.environment_id.unwrap_or(frame.environment_id);
        let mut callee = match OplogExportSession::pin(
            self.factory.for_agent(environment_id, target),
            self.mode,
            self.options.clone(),
            recorded.fingerprint.map(|fingerprint| fingerprint.0),
        )
        .await
        {
            Ok(callee) => callee,
            Err(error) => return self.emit(frame, link.not_exported(pin_failed(error))),
        };
        let derived = call.awaited_invocation_id(AgentFingerprint(callee.fingerprint()));
        let recorded_incarnation = accepted.is_some() || recorded.fingerprint.is_some();
        let invocation_id = match accepted {
            // The callee derives the ID of the invocation of a call from the call's request key
            // and its own fingerprint, so another ID was accepted by an earlier incarnation.
            Some(accepted) if accepted != derived => {
                return self.emit(frame, link.not_exported(NotExportedReason::Replaced));
            }
            Some(accepted) => accepted,
            None => derived,
        };
        let result = self
            .follow_pinned(
                &mut callee,
                frame,
                link,
                &invocation_id,
                recorded_incarnation,
                environment_id,
            )
            .await;
        self.failed_reads += callee.take_failed_reads();
        result
    }

    /// Finds the callee invocation of a call in the pinned callee, and gives the link document
    /// of the call and, when the callee holds the invocation, the invocation after it.
    /// `recorded_incarnation` is `true` when the walk knows the incarnation that the call
    /// reached.
    async fn follow_pinned(
        &mut self,
        callee: &mut OplogExportSession<F::Reads>,
        frame: &mut Frame,
        link: ReportLink,
        invocation_id: &OwnedInvocationId,
        recorded_incarnation: bool,
        environment_id: EnvironmentId,
    ) -> anyhow::Result<()> {
        let callee_index = match find(callee, invocation_id, Search::Started, 0).await {
            Ok(Found::At(callee_index)) => callee_index,
            Ok(Found::Unread(_)) => {
                return self.emit(frame, link.not_paired(NotPairedReason::Incomplete));
            }
            // Without a recorded fingerprint, the walk does not know that the current incarnation
            // received the call, so it cannot tell a missing invocation apart from a replaced
            // callee.
            Ok(Found::Nothing) if !recorded_incarnation => {
                return self.emit(frame, link.not_paired(NotPairedReason::Incomplete));
            }
            Ok(Found::Nothing) => {
                return self.emit(frame, link.not_paired(NotPairedReason::NoMatch));
            }
            Err(error) => return self.emit(frame, link.not_exported(read_failed(&error))),
        };
        let end = InvocationEnd::new(invocation_id.clone());
        let call_index = link.oplog_index;
        self.emit(frame, link.paired(callee_index))?;
        self.agents.insert(callee.agent().agent_id);

        let mut callee_frame = Frame::new(
            callee.agent().clone(),
            environment_id,
            frame.depth + 1,
            Some(ReportCallRef {
                caller_agent_id: frame.agent.agent_id,
                caller_index: call_index,
            }),
            Unread::Before(callee_index),
        );
        self.reached = self.reached.max(callee_frame.depth);
        self.sink.agent(&callee_frame.document())?;
        Box::pin(self.stream(
            callee,
            &mut callee_frame,
            Some(callee_index),
            None,
            Some(end),
        ))
        .await?;
        self.sink.agent(&frame.document())
    }

    /// What the history of the agent of `frame` recorded last about `target` before the call at
    /// `call_index`, or `None` when a read of the entries that the frame does not read failed.
    async fn recorded_before(
        &mut self,
        session: &OplogExportSession<F::Reads>,
        frame: &mut Frame,
        target: AgentId,
        call_index: u64,
    ) -> Option<Recorded> {
        let in_frame = frame.recorded.before(target, call_index);
        let to = match frame.unread {
            Unread::Nothing => return Some(in_frame),
            // What the frame read itself before the call overrides every earlier binding.
            Unread::Before(_) if in_frame.is_complete() => return Some(in_frame),
            // A call whose `Start` is before the frame, followed at its `End`, takes only what
            // was recorded before its `Start`.
            Unread::Before(from) => from.min(call_index),
            // The frame did not read the entries that the query does not select, so only the
            // bindings know what was recorded last.
            Unread::Unselected => call_index,
        };
        let bindings = frame.bindings.get_or_insert_with(Bindings::new);
        while !bindings.failed && bindings.next < to {
            let count = session.page_size().min(to - bindings.next);
            let from = bindings.cursor.is_none().then_some(bindings.next);
            let page = match session
                .read_page(from, bindings.cursor.as_ref(), count, None)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    bindings.failed = true;
                    if let NotExportedReason::ReadFailed = read_failed(&error) {
                        self.failed_reads += 1;
                    }
                    break;
                }
            };
            bindings.cursor = page.next;
            for page_entry in page.entries {
                let index = match &page_entry {
                    PublicOplogPageEntry::Included(entry) => entry.oplog_index.as_u64(),
                    PublicOplogPageEntry::Omitted(omitted) => omitted.oplog_index.as_u64(),
                };
                if index >= to {
                    // The cursor is past this entry, so the next read starts at `to`.
                    bindings.cursor = None;
                    break;
                }
                bindings.next = index + 1;
                let unknown = match page_entry {
                    PublicOplogPageEntry::Included(entry) => bindings.read(&entry),
                    // An omitted `End` has no `Start` index, so it can hold a binding only
                    // while a link call is open.
                    PublicOplogPageEntry::Omitted(omitted)
                        if omitted.entry_type == "Start"
                            || (omitted.entry_type == "End" && !bindings.open.is_empty()) =>
                    {
                        match session.read_omitted(&omitted).await {
                            Some(entry) => bindings.read(&entry),
                            None if omitted.entry_type == "Start" => Some("Start"),
                            None => Some("End"),
                        }
                    }
                    PublicOplogPageEntry::Omitted(_) => None,
                };
                if let Some(kind) = unknown
                    && !frame.unknown.contains(&index)
                {
                    self.links_unknown.push(LinksUnknownRef {
                        agent_id: frame.agent.agent_id,
                        index,
                        kind: kind.to_string(),
                    });
                }
            }
            match &bindings.cursor {
                // The oplog ends before `to`.
                None => bindings.next = bindings.next.max(to),
                Some(cursor) => bindings.next = bindings.next.max(cursor.next_oplog_index),
            }
            frame.unknown = frame.unknown.split_off(&bindings.next);
        }
        // A failed read leaves the bindings after `next` unknown; the ones before it stay.
        if bindings.next < to {
            return None;
        }
        let before = bindings.recorded.before(target, to);
        Some(match frame.unread {
            Unread::Before(_) => before.then(in_frame),
            _ => before,
        })
    }

    /// Gives the link document of a trigger or a schedule that was cancelled before its `End`,
    /// and forgets the call.
    fn cancelled(&mut self, frame: &mut Frame, start_index: u64) -> anyhow::Result<()> {
        if let Some(OpenCall {
            call: Some((call, kind)),
            ..
        }) = frame.open.remove(&start_index)
        {
            self.emit(
                frame,
                call_link(call.agent_id, start_index, kind).not_paired(NotPairedReason::Incomplete),
            )?;
        }
        Ok(())
    }

    /// Gives the link documents of the triggers and schedules of `frame` whose `End` the frame
    /// did not read.
    fn close(&mut self, frame: &mut Frame) -> anyhow::Result<()> {
        let mut open: Vec<(u64, AgentCall, AgentLinkKind)> = frame
            .open
            .drain()
            .filter_map(|(index, open)| open.call.map(|(call, kind)| (index, call, kind)))
            .collect();
        open.sort_by_key(|(index, _, _)| *index);
        for (index, call, kind) in open {
            self.emit(
                frame,
                call_link(call.agent_id, index, kind).not_paired(NotPairedReason::Incomplete),
            )?;
        }
        Ok(())
    }

    /// Gives the link document of a link that starts no invocation. It records nothing: only the
    /// `End` of a link call records the binding of a target, as the prefix scan reads it. A link
    /// whose target does not have the layout of a Golem agent ID, such as the target of a failed
    /// lookup, names no agent; the entry shows it only as a token.
    fn show(&mut self, frame: &mut Frame, index: u64, link: AgentLink) -> anyhow::Result<()> {
        if !link.target.is_issued() {
            return Ok(());
        }
        let not_exported =
            (link.kind == AgentLinkKind::Parent).then_some(NotExportedReason::NotFollowed);
        self.emit(
            frame,
            ReportLink {
                target: link.target,
                oplog_index: index,
                kind: report_link_kind(link.kind),
                not_exported,
                pairing: None,
            },
        )
    }

    /// Gives one link document to the sink, and adds what it cuts to the coverage.
    fn emit(&mut self, frame: &mut Frame, link: ReportLink) -> anyhow::Result<()> {
        if !link.target.is_issued() {
            return Ok(());
        }
        frame.links += 1;
        if let Some(reason) = link.not_exported {
            match reason {
                NotExportedReason::Depth | NotExportedReason::NotFollowed => {}
                NotExportedReason::Unavailable
                | NotExportedReason::Limit
                | NotExportedReason::Replaced
                | NotExportedReason::TooLarge => self.incomplete = true,
                NotExportedReason::ReadFailed => {
                    self.incomplete = true;
                    self.failed_reads += 1;
                }
            }
            self.not_exported.push(NotExportedLink {
                source_agent_id: frame.agent.agent_id,
                oplog_index: link.oplog_index,
                target: link.target,
                kind: link.kind,
                reason,
            });
        }
        if let Some(Pairing::NotPaired { reason }) = link.pairing {
            self.incomplete |= reason == NotPairedReason::Incomplete;
            self.not_paired.push(NotPairedCall {
                caller_agent_id: frame.agent.agent_id,
                caller_index: link.oplog_index,
                reason,
            });
        }
        self.sink.link(&link)
    }

    fn unknown(&mut self, frame: &mut Frame, index: u64, kind: &str) {
        if frame.unread == Unread::Unselected {
            frame.unknown.insert(index);
        }
        self.links_unknown.push(LinksUnknownRef {
            agent_id: frame.agent.agent_id,
            index,
            kind: kind.to_string(),
        });
    }

    fn truncate(&mut self, frame: &Frame, last_index: Option<u64>, error: &anyhow::Error) {
        let reason = match error.downcast_ref::<OplogExportError>() {
            Some(OplogExportError::RootChanged) => TruncationReason::Changed,
            Some(OplogExportError::RootUnavailable) => TruncationReason::Unavailable,
            _ => {
                tracing::debug!(
                    error = format!("{error:#}"),
                    "An oplog read of the graph export failed"
                );
                self.failed_reads += 1;
                TruncationReason::ReadFailed
            }
        };
        self.incomplete = true;
        self.truncated_agents.push(TruncatedAgent {
            agent_id: frame.agent.agent_id,
            last_exported_index: last_index,
            reason,
        });
    }

    /// Gives the coverage to the sink; fails after it when a read failed for an unexpected
    /// reason.
    fn finish(mut self, root: &Frame) -> anyhow::Result<()> {
        let mut coverage = self.coverage;
        if self.follow.depth > 0 && root.links == 0 {
            let note = if root.whole_history() {
                ROOT_WITHOUT_LINKS_NOTE
            } else {
                FILTER_WITHOUT_LINKS_NOTE
            };
            coverage.notes.push(note.to_string());
        }
        coverage.update_incomplete();
        coverage.incomplete |= self.incomplete || self.links_unknown.discovered > 0;
        coverage.graph = Some(Box::new(GraphCoverage {
            follow_rpc: FollowRpcCoverage {
                requested: self.follow.depth,
                reached: self.reached,
            },
            truncated_agents: std::mem::take(&mut self.truncated_agents),
            not_exported: std::mem::take(&mut self.not_exported),
            links_unknown: std::mem::take(&mut self.links_unknown),
            not_paired: std::mem::take(&mut self.not_paired),
        }));
        self.sink.coverage(&coverage)?;
        if self.failed_reads > 0 {
            return Err(OplogExportError::GraphReadsFailed {
                count: self.failed_reads,
            }
            .into());
        }
        Ok(())
    }
}

/// The link document of a call before the walk decides its outcome.
fn call_link(target: AgentId, oplog_index: u64, kind: AgentLinkKind) -> ReportLink {
    ReportLink {
        target,
        oplog_index,
        kind: report_link_kind(kind),
        not_exported: None,
        pairing: None,
    }
}

impl ReportLink {
    fn not_exported(self, reason: NotExportedReason) -> Self {
        Self {
            not_exported: Some(reason),
            pairing: Some(Pairing::NotPaired {
                reason: NotPairedReason::NotExported,
            }),
            ..self
        }
    }

    fn not_paired(self, reason: NotPairedReason) -> Self {
        Self {
            pairing: Some(Pairing::NotPaired { reason }),
            ..self
        }
    }

    fn paired(self, callee_index: u64) -> Self {
        Self {
            pairing: Some(Pairing::Paired { callee_index }),
            ..self
        }
    }
}

/// The link call that `start` records, with the targets whose fingerprint and environment its
/// `End` records.
fn open_call(start: &StartParams) -> Option<OpenCall> {
    let links = decoded(|| start_links(start)).ok()?;
    let call = decoded(|| AgentCall::from_start(start)).ok().flatten();
    let call = links.iter().find_map(|link| match (&call, link.kind) {
        (Some(call), AgentLinkKind::RpcInvoke | AgentLinkKind::RpcScheduled)
            if call.kind != AgentCallKind::Await =>
        {
            Some((call.clone(), link.kind))
        }
        _ => None,
    });
    Some(OpenCall {
        targets: links.into_iter().map(|link| link.target).collect(),
        call,
    })
}

/// Why the walk does not hold a callee whose pin failed.
fn pin_failed(error: ReadError) -> NotExportedReason {
    match error {
        ReadError::Unavailable { .. } => NotExportedReason::Unavailable,
        ReadError::Other(error) => match error.downcast_ref::<OplogExportError>() {
            Some(OplogExportError::RootChanged) => NotExportedReason::Replaced,
            Some(OplogExportError::CreateTooLarge { .. }) => NotExportedReason::TooLarge,
            _ => read_failed(&error),
        },
    }
}

/// Why the walk does not hold a callee whose search failed.
fn read_failed(error: &anyhow::Error) -> NotExportedReason {
    match error.downcast_ref::<OplogExportError>() {
        Some(OplogExportError::RootChanged) => NotExportedReason::Replaced,
        Some(OplogExportError::RootUnavailable) => NotExportedReason::Unavailable,
        _ => {
            tracing::debug!(
                error = format!("{error:#}"),
                "An oplog read of the graph export failed"
            );
            NotExportedReason::ReadFailed
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Search {
    Started,
    Settled,
    Finished,
    Failed,
}

impl Search {
    /// The query for the entries of the kind that hold the UUID of the invocation. The error of
    /// an `AgentInvocationFailed` entry can hold any UUID, so its query names the field.
    fn query(self, invocation_id: &OwnedInvocationId) -> String {
        let uuid = invocation_id.uuid();
        match self {
            Search::Started => format!("agent-invocation-started AND \"{uuid}\""),
            Search::Settled => format!("agent-invocation-settled AND \"{uuid}\""),
            Search::Finished => format!("agent-invocation-finished AND \"{uuid}\""),
            Search::Failed => format!("agent-invocation-failed AND invocation-id:\"{uuid}\""),
        }
    }

    fn entry_type(self) -> &'static str {
        match self {
            Search::Started => "AgentInvocationStarted",
            Search::Settled => "AgentInvocationSettled",
            Search::Finished => "AgentInvocationFinished",
            Search::Failed => "AgentInvocationFailed",
        }
    }

    /// An entity body records its own `AgentInvocationFailed` with the ID of the invocation that
    /// runs it, and that entry ends only the entity body. So an end entry of the invocation has
    /// agent attribution.
    fn attributed(self, attribution: &PublicOplogEntryAttribution) -> bool {
        matches!(self, Search::Started | Search::Settled)
            || matches!(attribution, PublicOplogEntryAttribution::Agent(_))
    }

    fn matches(self, entry: &PublicOplogEntryWithIndex, invocation_id: InvocationId) -> bool {
        if !self.attributed(&entry.attribution) {
            return false;
        }
        match (self, &entry.entry) {
            (Search::Started, PublicOplogEntry::AgentInvocationStarted(started)) => {
                started_invocation_id(&started.invocation) == Some(invocation_id)
            }
            (Search::Settled, PublicOplogEntry::AgentInvocationSettled(settled)) => {
                settled.invocation_id == invocation_id
            }
            (Search::Finished, PublicOplogEntry::AgentInvocationFinished(finished)) => {
                finished.invocation_id == invocation_id
            }
            (Search::Failed, PublicOplogEntry::AgentInvocationFailed(failed)) => {
                failed.invocation_id == invocation_id
            }
            _ => false,
        }
    }
}

/// Searches the pinned callee after `after` for the start or an end entry of `invocation_id`.
/// The search can match its terms in other texts of an entry, so the walk takes only the entry of
/// the kind with the invocation's ID.
async fn find<R: OplogReads>(
    session: &OplogExportSession<R>,
    invocation_id: &OwnedInvocationId,
    search: Search,
    after: u64,
) -> anyhow::Result<Found> {
    let query = search.query(invocation_id);
    let mut cursor = None;
    let mut unread = None;
    loop {
        let page = session
            .read_page(None, cursor.as_ref(), session.page_size(), Some(&query))
            .await?;
        for page_entry in page.entries {
            let entry = match page_entry {
                PublicOplogPageEntry::Included(entry) => entry,
                PublicOplogPageEntry::Omitted(omitted)
                    if omitted.entry_type == search.entry_type()
                        && search.attributed(&omitted.attribution)
                        && omitted.oplog_index.as_u64() > after =>
                {
                    match session.read_omitted(&omitted).await {
                        Some(entry) => entry,
                        None => {
                            unread = unread.or(Some(omitted.oplog_index.as_u64()));
                            continue;
                        }
                    }
                }
                PublicOplogPageEntry::Omitted(_) => continue,
            };
            if entry.oplog_index.as_u64() > after && search.matches(&entry, invocation_id.id()) {
                return Ok(Found::At(entry.oplog_index.as_u64()));
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(unread.map_or(Found::Nothing, Found::Unread)),
        }
    }
}

/// The ID of the invocation that an `AgentInvocationStarted` entry starts.
fn started_invocation_id(invocation: &PublicAgentInvocation) -> Option<InvocationId> {
    match invocation {
        PublicAgentInvocation::AgentInitialization(params) => Some(params.invocation_id),
        PublicAgentInvocation::AgentMethodInvocation(params) => Some(params.invocation_id),
        PublicAgentInvocation::ExternalTool(params) => Some(params.invocation_id),
        PublicAgentInvocation::ProcessOplogEntries(params) => Some(params.invocation_id),
        PublicAgentInvocation::WebhookDelivery(params) => Some(params.invocation_id),
        PublicAgentInvocation::SaveSnapshot(_)
        | PublicAgentInvocation::LoadSnapshot(_)
        | PublicAgentInvocation::ManualUpdate(_) => None,
    }
}

/// Runs the link reader on a grown stack.
fn decoded<T>(read: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(LINK_STACK_RED_ZONE, LINK_STACK_SIZE, read)
}

fn report_link_kind(kind: AgentLinkKind) -> ReportLinkKind {
    match kind {
        AgentLinkKind::RpcInvoke => ReportLinkKind::RpcInvoke,
        AgentLinkKind::RpcScheduled => ReportLinkKind::RpcScheduled,
        AgentLinkKind::RpcRejected => ReportLinkKind::RpcRejected,
        AgentLinkKind::RpcCreate => ReportLinkKind::RpcCreate,
        AgentLinkKind::RpcActivate => ReportLinkKind::RpcActivate,
        AgentLinkKind::Fork => ReportLinkKind::Fork,
        AgentLinkKind::Parent => ReportLinkKind::Parent,
    }
}

const _: () = assert!(DEFAULT_MAX_AGENTS as usize <= COVERAGE_LIST_CAP);

#[cfg(test)]
mod tests;
