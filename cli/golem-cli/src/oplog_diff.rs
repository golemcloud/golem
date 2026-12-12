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

//! The diff of two agents, or of two invocations (7.5, D17): the two oplogs aligned item by item
//! from the start, the length of their common part, and the items from where they part as pairs.
//!
//! An item is a host call, or one other oplog entry, such as an invocation step. A call is one
//! item: its `Start` with the request, and the `End` or `Cancelled` that ends it with the result.
//! The completion hints and host stream frames of a call fold into it and do not count. Items are
//! in the order of their first entry, the `Start` of a call. D17 aligns entry by entry; the diff
//! aligns item by item instead, because the worker records the delivery of a completion and the
//! ends of concurrent calls in an order that the guest does not decide, so two runs that did the
//! same can have their entries in another order. Positions count items, not oplog entries.
//!
//! A diff is a view over oplog pages (D21). The items of an agent are the items of its retained
//! oplog. The items of an invocation are the items that the timeline attributes to it
//! ([`crate::timeline`]). Two items are the same when their kind, host function, request and
//! result are the same; their oplog indexes, timestamps and IDs do not count, so that two runs of
//! one method, or an agent and its fork, compare equal where they did the same. The result of an
//! HTTP `send` leaves out `recording_complete_at_end`: the worker sets it by timing, and the guest
//! does not see it.
//!
//! One page of a diff reads one oplog page of each operand, and aligns the items of both operands
//! that start on the two pages. When a call on a page is open at the end of the page, the diff
//! page reads one more oplog page of the operand to find its end. While the end is not found, the
//! alignment stops at the open call, and the next page goes on looking where this one stopped,
//! so each page reads a bounded number of oplog pages of each operand. Until the diff finds the
//! first entry of an invocation, a page also searches the oplog of its agent for the invocation
//! ID: at most twice on the first page, and once on a later page. The diff of an invocation also
//! reads, one by one, the owners of a call that are not on its oplog page, up the chain to the
//! start of the invocation, as the timeline does. These reads are not bounded by the page size:
//! they grow with the depth of the chain. The cursor holds where the next item of each
//! operand starts, as an oplog cursor with the component revision there, so that the size of the
//! next page does not matter and the worker does not scan the oplog before the item again. It
//! also holds the last index of an operand whose oplog ended, on a page or in the look-ahead, so
//! that an operand that ended stays ended. Each page reads both operands, so a page needs `oplog :
//! read` on both.

use crate::timeline::{
    Anchors, Owner, PageStart, call_start, operation, owner, read_entry, read_page,
};
use anyhow::bail;
use golem_client::api::WorkerClient;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{
    OplogCursor, OplogIndex, PublicAgentInvocationResult, PublicOplogEntry,
};
use golem_common::model::{AgentId, InvocationId};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use serde::Serialize;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::str::FromStr;

/// One operand of a diff: an agent, or one of its invocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffOperand {
    pub environment_id: EnvironmentId,
    pub agent_id: AgentId,
    pub invocation: Option<InvocationId>,
}

/// One page of a diff.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffPage {
    /// The length of the common part: the number of positions, from the start, at which both
    /// operands have the same item. While the page has no pairs and has a cursor, the common
    /// part can go on after the page.
    pub common: u64,
    /// The pairs of the page, from the first position at which the operands part.
    pub pairs: Vec<DiffPair>,
    /// The cursor of the next page, when an operand has items after this page.
    pub cursor: Option<DiffCursor>,
}

/// The items of both operands at one position.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffPair {
    /// The position, counted in items from 1 at the first item of each operand.
    pub position: u64,
    /// The item of the first operand, or `None` when it has no item at the position.
    pub a: Option<DiffEntry>,
    /// The item of the second operand, or `None` when it has no item at the position.
    pub b: Option<DiffEntry>,
}

/// What a diff compares of an item: of a host call, or of one other oplog entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEntry {
    /// The index of the entry, or of the `Start` of a call.
    pub oplog_index: OplogIndex,
    /// The index of the `End` or `Cancelled` that ends a call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_index: Option<OplogIndex>,
    /// The type of the oplog entry, as the `type` field of the oplog entry spells it. The kind of
    /// a call is the kind of the entry that ends it, or `Start` while it is open.
    pub kind: String,
    /// The host function of a call, or the operation of an invocation step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// The request of a host call, or the input of an invocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<TypedSchemaValue>,
    /// The result of a host call or of an invocation, the error of a failure, or what a recorded
    /// read or log line holds. The result of an HTTP `send` leaves out
    /// `recording_complete_at_end`, which the worker sets by timing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<DiffResult>,
}

impl DiffEntry {
    /// Whether the two items have the same kind, host function, request and result.
    pub fn same(&self, other: &DiffEntry) -> bool {
        (&self.kind, &self.function, &self.request, &self.result)
            == (&other.kind, &other.function, &other.request, &other.result)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum DiffResult {
    Value(TypedSchemaValue),
    Invocation(PublicAgentInvocationResult),
    Text(String),
}

/// The item of `entry`, which does not end or continue a call.
fn project(index: OplogIndex, entry: &PublicOplogEntry) -> DiffEntry {
    use PublicOplogEntry as E;
    let value = |value: &TypedSchemaValue| Some(DiffResult::Value(value.clone()));
    let text = |text: &str| Some(DiffResult::Text(text.to_string()));
    let (function, request, result) = match entry {
        E::Start(params) => (
            Some(params.function_name.clone()),
            params.request.clone(),
            None,
        ),
        E::PendingAgentInvocation(params) => invocation_input(&params.invocation),
        E::AgentInvocationStarted(params) => invocation_input(&params.invocation),
        E::AgentInvocationReturned(params) => {
            (params.method_name.clone(), None, value(&params.result))
        }
        E::AgentInvocationFinished(params) => (
            params.method_name.clone(),
            None,
            Some(DiffResult::Invocation(params.result.clone())),
        ),
        E::AgentInvocationFailed(params) => (None, None, text(&params.error)),
        E::Error(params) => (None, None, text(&params.error)),
        E::Log(params) => (None, None, text(&params.message)),
        E::ToolAttachmentRead(params) => (None, None, value(&params.observation)),
        E::ToolAttachmentControl(params) => (None, None, value(&params.transition)),
        E::StreamRegistered(params) => (None, None, value(&params.record)),
        E::StreamItems(params) => (None, None, value(&params.record)),
        E::StreamTerminal(params) => (None, None, value(&params.record)),
        E::StreamSession(params) => (None, None, value(&params.record)),
        _ => (None, None, None),
    };
    DiffEntry {
        oplog_index: index,
        end_index: None,
        kind: entry.entry_type().to_string(),
        function,
        request,
        result,
    }
}

/// The operation and the input of an invocation's acceptance or start.
fn invocation_input(
    invocation: &golem_common::model::oplog::PublicAgentInvocation,
) -> (Option<String>, Option<TypedSchemaValue>, Option<DiffResult>) {
    use golem_common::model::oplog::PublicAgentInvocation as I;
    let input = match invocation {
        I::AgentInitialization(params) => Some(params.constructor_parameters.clone()),
        I::AgentMethodInvocation(params) => Some(params.function_input.clone()),
        I::ExternalTool(params) => Some(params.input.clone()),
        _ => None,
    };
    (Some(operation(invocation).1), input, None)
}

/// Folds `entry`, which ends or continues the call that started at `start`, into the item of the
/// call in `items`, when the call is an open item of `items`. Only the entry that ends the call
/// changes the item.
fn fold(items: &mut [DiffEntry], start: OplogIndex, index: OplogIndex, entry: &PublicOplogEntry) {
    let result = match entry {
        PublicOplogEntry::End(params) => &params.response,
        PublicOplogEntry::Cancelled(params) => &params.partial,
        _ => return,
    };
    if let Ok(position) = items.binary_search_by_key(&start, |item| item.oplog_index)
        && let item = &mut items[position]
        && item.kind == "Start"
    {
        item.kind = entry.entry_type().to_string();
        item.end_index = Some(index);
        item.result = result.clone().map(|result| match item.function.as_deref() {
            Some(SEND) => DiffResult::Value(without_recording_progress(result)),
            _ => DiffResult::Value(result),
        });
    }
}

/// The host function of an HTTP request.
const SEND: &str = "http::client::send";

/// The result of an HTTP `send` without `recording_complete_at_end`. The worker sets this flag
/// by whether the recording of the request body had ended when the call ended. The guest does
/// not decide it and does not see it, so two runs that did the same can differ in it.
fn without_recording_progress(result: TypedSchemaValue) -> TypedSchemaValue {
    let (mut graph, mut value) = result.into_parts();
    let Some((def, case, field)) = recording_progress(&graph) else {
        return TypedSchemaValue::new(graph, value);
    };
    if let SchemaType::Variant { cases, .. } = &mut graph.defs[def].body
        && let Some(SchemaType::Record { fields, .. }) = &mut cases[case].payload
    {
        fields.remove(field);
    }
    if let SchemaValue::Record { fields } = &mut value
        && let [SchemaValue::Variant(variant)] = fields.as_mut_slice()
        && variant.case as usize == case
        && let Some(payload) = &mut variant.payload
        && let SchemaValue::Record { fields } = payload.as_mut()
    {
        fields.remove(field);
    }
    TypedSchemaValue::new(graph, value)
}

/// Where the result of a send holds `recording_complete_at_end`: the definition of its
/// `result` variant, the case that records the request body, and the field in that case.
fn recording_progress(graph: &SchemaGraph) -> Option<(usize, usize, usize)> {
    let definition = |ty: &SchemaType| match ty {
        SchemaType::Ref { id, .. } => graph.defs.iter().position(|def| &def.id == id),
        _ => None,
    };
    let SchemaType::Record { fields, .. } = &graph.defs[definition(&graph.root)?].body else {
        return None;
    };
    let [result] = fields.as_slice() else {
        return None;
    };
    if result.name != "result" {
        return None;
    }
    let def = definition(&result.body)?;
    let SchemaType::Variant { cases, .. } = &graph.defs[def].body else {
        return None;
    };
    let case = cases
        .iter()
        .position(|case| case.name == "SuccessWithRecordedRequestBody")?;
    let Some(SchemaType::Record { fields, .. }) = &cases[case].payload else {
        return None;
    };
    let field = fields
        .iter()
        .position(|field| field.name == "recording_complete_at_end")?;
    Some((def, case, field))
}

/// The items of one oplog page of an operand, before the invocations of their calls are
/// resolved.
#[derive(Default)]
struct OperandEntries {
    anchors: Anchors,
    items: Vec<DiffEntry>,
    owners: Vec<Owner>,
}

impl OperandEntries {
    /// Adds the next entry of the page, in oplog order.
    fn add(&mut self, index: OplogIndex, entry: &PublicOplogEntry) {
        self.anchors.learn(index, entry);
        match call_start(entry) {
            Some(start) => fold(&mut self.items, start, index, entry),
            None => {
                self.items.push(project(index, entry));
                self.owners.push(owner(entry));
            }
        }
    }

    /// The items of the operand: with `invocation`, only the items of that invocation. It reads
    /// each anchor that is not on the page by its index; `read` returns `None` for an entry below
    /// the retained start.
    async fn of(
        self,
        invocation: Option<InvocationId>,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<PublicOplogEntry>>,
    ) -> anyhow::Result<Vec<DiffEntry>> {
        let Self {
            mut anchors,
            items,
            owners,
        } = self;
        let Some(invocation) = invocation else {
            return Ok(items);
        };
        let mut matched = Vec::new();
        for (item, owner) in items.into_iter().zip(owners) {
            let owner = match owner {
                Owner::Agent => None,
                Owner::Invocation(id) => Some(id),
                Owner::Anchor(anchor) => anchors.invocation_of(anchor, &mut read).await?,
            };
            if owner == Some(invocation) {
                matched.push(item);
            }
        }
        Ok(matched)
    }
}

/// Where a diff goes on in the oplog of one operand.
#[derive(Debug, Clone, PartialEq)]
enum OperandPosition {
    /// The search for the first entry of an invocation goes on at this cursor of its query.
    Seeking(OplogCursor),
    /// The next item of the operand starts on the oplog page at `start`. A diff goes on from the
    /// next item, so the size of the next page does not matter.
    At {
        start: PageStart,
        /// Where the look-ahead for the end of the open call at `start` goes on: the oplog
        /// before it does not end the call.
        scanned: Option<OplogCursor>,
        /// The last index of the oplog when the diff reached its end. The entries after it do
        /// not count, so that an operand that ended stays ended.
        end: Option<OplogIndex>,
    },
}

/// The cursor of a diff page. It reads `<position>.<common>.<a>.<b>`, where each operand is
/// `<start>.<scanned>.<end>`, with `n` for an absent part.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffCursor {
    /// The positions that the diff aligned so far.
    position: u64,
    common: u64,
    a: OperandPosition,
    b: OperandPosition,
}

impl Display for DiffCursor {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let operand = |position: &OperandPosition| match position {
            OperandPosition::Seeking(cursor) => format!("s{cursor}.n.n"),
            OperandPosition::At {
                start,
                scanned,
                end,
            } => {
                let start = match start {
                    PageStart::Cursor(cursor) => format!("c{cursor}"),
                    PageStart::From(index) => format!("f{index}"),
                    PageStart::RetainedStart => "r".to_string(),
                };
                let scanned = scanned
                    .as_ref()
                    .map_or("n".to_string(), |cursor| format!("c{cursor}"));
                let end = end.map_or("n".to_string(), |end| end.to_string());
                format!("{start}.{scanned}.{end}")
            }
        };
        write!(
            f,
            "{}.{}.{}.{}",
            self.position,
            self.common,
            operand(&self.a),
            operand(&self.b)
        )
    }
}

impl FromStr for DiffCursor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("Invalid diff cursor: {value}");
        let number = |part: &str| part.parse::<u64>().map_err(|_| invalid());
        let cursor = |part: &str| OplogCursor::from_str(part).map_err(|_| invalid());
        let operand = |start: &str, scanned: &str, end: &str| {
            if let Some(search) = start.strip_prefix('s') {
                return match (scanned, end) {
                    ("n", "n") => Ok(OperandPosition::Seeking(cursor(search)?)),
                    _ => Err(invalid()),
                };
            }
            let start = match start.split_at_checked(1) {
                Some(("c", next)) => PageStart::Cursor(cursor(next)?),
                Some(("f", index)) => PageStart::From(OplogIndex::from_u64(number(index)?)),
                Some(("r", "")) => PageStart::RetainedStart,
                _ => return Err(invalid()),
            };
            let scanned = match scanned {
                "n" => None,
                scanned => Some(cursor(scanned.strip_prefix('c').ok_or_else(invalid)?)?),
            };
            let end = match end {
                "n" => None,
                end => Some(OplogIndex::from_u64(number(end)?)),
            };
            Ok(OperandPosition::At {
                start,
                scanned,
                end,
            })
        };
        let [
            position,
            common,
            a_start,
            a_scanned,
            a_end,
            b_start,
            b_scanned,
            b_end,
        ] = value.split('.').collect::<Vec<_>>()[..]
        else {
            return Err(invalid());
        };
        let cursor = DiffCursor {
            position: number(position)?,
            common: number(common)?,
            a: operand(a_start, a_scanned, a_end)?,
            b: operand(b_start, b_scanned, b_end)?,
        };
        if cursor.common > cursor.position {
            return Err(invalid());
        }
        Ok(cursor)
    }
}

/// What a diff page read of one operand.
struct OperandPage {
    /// The items that start on the oplog page.
    items: Vec<DiffEntry>,
    /// Where a page that starts at each item reads from.
    starts: Vec<PageStart>,
    /// How many of the first items the diff can align: all of them when the oplog ends on the
    /// page, and otherwise the items before the first call whose end the page did not read.
    ready: usize,
    /// Whether the oplog of the operand ends on the page.
    ended: bool,
    /// Where the operand goes on when the diff aligns all of its items.
    after: OperandPosition,
    end: Option<OplogIndex>,
    /// Where the look-ahead for the end of the first open call goes on.
    scanned: Option<OplogCursor>,
}

impl OperandPage {
    /// Where the operand goes on after the diff aligned `consumed` of its items.
    fn advance(self, consumed: usize) -> OperandPosition {
        match self.items.get(consumed) {
            Some(_) => OperandPosition::At {
                start: self.starts[consumed].clone(),
                scanned: self.scanned.filter(|_| consumed == self.ready),
                end: self.end,
            },
            None => self.after,
        }
    }

    /// Whether the diff aligned every item of the operand after it aligned `consumed` items.
    fn done(&self, consumed: usize) -> bool {
        self.ended && consumed == self.items.len()
    }
}

/// Aligns the items of both operands that two oplog pages hold, after the positions of
/// `cursor`. An operand whose oplog ends on its page has no item at the positions after its
/// last one; while an operand's oplog goes on after its page, the diff aligns no more positions
/// than it has ready items.
fn align(cursor: DiffCursor, a: OperandPage, b: OperandPage) -> DiffPage {
    let aligned = match (a.ended, b.ended) {
        (true, true) => a.items.len().max(b.items.len()),
        (true, false) => b.ready,
        (false, true) => a.ready,
        (false, false) => a.ready.min(b.ready),
    };
    let DiffCursor {
        mut position,
        mut common,
        ..
    } = cursor;
    let mut pairs = Vec::new();
    for at in 0..aligned {
        let (a_item, b_item) = (a.items.get(at), b.items.get(at));
        let parted = common < position;
        position += 1;
        match (a_item, b_item) {
            (Some(a_item), Some(b_item)) if !parted && a_item.same(b_item) => common += 1,
            _ => pairs.push(DiffPair {
                position,
                a: a_item.cloned(),
                b: b_item.cloned(),
            }),
        }
    }
    let (a_consumed, b_consumed) = (aligned.min(a.items.len()), aligned.min(b.items.len()));
    let done = a.done(a_consumed) && b.done(b_consumed);
    DiffPage {
        common,
        pairs,
        cursor: (!done).then(|| DiffCursor {
            position,
            common,
            a: a.advance(a_consumed),
            b: b.advance(b_consumed),
        }),
    }
}

/// What a diff reads of the oplog of an operand.
trait OplogReads {
    /// One page of at most `count` entries of the oplog of `operand` at `start`, of the oplog
    /// query `query` when it is given, each entry in full, and the cursor of the next page when
    /// the oplog has entries after the page.
    async fn page(
        &mut self,
        operand: &DiffOperand,
        start: &PageStart,
        query: Option<&str>,
        count: u64,
    ) -> anyhow::Result<(Vec<(OplogIndex, PublicOplogEntry)>, Option<OplogCursor>)>;

    /// The entry of the oplog of `operand` at `index` in full: `None` when the entry is below the
    /// retained start of the oplog.
    async fn entry(
        &mut self,
        operand: &DiffOperand,
        index: OplogIndex,
    ) -> anyhow::Result<Option<PublicOplogEntry>>;
}

/// The oplog reads of a diff through the worker service.
struct ClientReads<'a, C>(&'a C);

impl<C: WorkerClient> OplogReads for ClientReads<'_, C> {
    async fn page(
        &mut self,
        operand: &DiffOperand,
        start: &PageStart,
        query: Option<&str>,
        count: u64,
    ) -> anyhow::Result<(Vec<(OplogIndex, PublicOplogEntry)>, Option<OplogCursor>)> {
        let mut entries = Vec::new();
        let next = read_page(
            self.0,
            &operand.environment_id,
            &operand.agent_id,
            start,
            query,
            count,
            |index, entry| entries.push((index, entry.clone())),
        )
        .await?;
        Ok((entries, next))
    }

    async fn entry(
        &mut self,
        operand: &DiffOperand,
        index: OplogIndex,
    ) -> anyhow::Result<Option<PublicOplogEntry>> {
        read_entry(self.0, &operand.environment_id, &operand.agent_id, index).await
    }
}

/// Where the items of `operand` start, from the search for the first entry of its invocation
/// at `search`: the retained start of an agent's oplog, or the first entry that names the
/// invocation. An item of an invocation never comes before the first entry that names it, which
/// the oplog query finds. When the search ends at its scan budget before a match, or matches an
/// entry that only mentions the invocation, it goes on at the next page.
async fn seek(
    reads: &mut impl OplogReads,
    operand: &DiffOperand,
    search: Option<OplogCursor>,
) -> anyhow::Result<OperandPosition> {
    let Some(invocation) = operand.invocation else {
        return Ok(OperandPosition::At {
            start: PageStart::RetainedStart,
            scanned: None,
            end: None,
        });
    };
    let start = search.map_or(PageStart::RetainedStart, PageStart::Cursor);
    let (entries, next) = reads
        .page(operand, &start, Some(&invocation_query(invocation)), 1)
        .await?;
    match (entries.first(), next) {
        // A text such as the request of a host call can name the invocation too: only an entry
        // of the invocation itself starts its items.
        (Some((index, entry)), next) if matches!(owner(entry), Owner::Invocation(id) if id == invocation) =>
        {
            // The entry of an invocation does not change the component revision, so the
            // revision after it holds at it too.
            let start = match next {
                Some(next) if next.next_oplog_index == index.next().as_u64() => {
                    PageStart::Cursor(OplogCursor {
                        next_oplog_index: index.as_u64(),
                        current_component_revision: next.current_component_revision,
                        query_hash: String::new(),
                    })
                }
                _ => PageStart::From(*index),
            };
            Ok(OperandPosition::At {
                start,
                scanned: None,
                end: None,
            })
        }
        (_, Some(next)) => Ok(OperandPosition::Seeking(next)),
        (_, None) => bail!(
            "the oplog of agent {} has no entry of invocation {}",
            operand.agent_id,
            invocation
        ),
    }
}

/// The oplog query of the entries that name `invocation`.
fn invocation_query(invocation: InvocationId) -> String {
    format!("\"{}\"", invocation.0)
}

/// The index of the first entry that a page from `start` reads, when `start` names it.
fn start_index(start: &PageStart) -> Option<OplogIndex> {
    match start {
        PageStart::Cursor(cursor) => Some(OplogIndex::from_u64(cursor.next_oplog_index)),
        PageStart::From(index) => Some(*index),
        PageStart::RetainedStart => None,
    }
}

/// The component revision that the entries after `entry` are read with, when `entry` sets it.
fn sets_revision(entry: &PublicOplogEntry) -> Option<u64> {
    match entry {
        PublicOplogEntry::Create(params) => Some(params.component_revision.into()),
        PublicOplogEntry::SuccessfulUpdate(params) => Some(params.target_revision.into()),
        PublicOplogEntry::Revert(params) => Some(params.restored_revision.into()),
        _ => None,
    }
}

/// Where a page that starts at each entry of `page`, read from `start`, reads from: an oplog
/// cursor with the component revision at the entry, so that the worker does not scan the oplog
/// before the entry for it. The revision is the one of the cursor at `start`, or of the last entry
/// before that sets it. When neither is on the page, it is the revision of `next` while no entry of
/// the page sets it. The first entry of a page from the retained start reads from there again;
/// any other entry whose revision is not known reads from its index.
fn resume_starts(
    start: &PageStart,
    page: &[(OplogIndex, PublicOplogEntry)],
    next: Option<&OplogCursor>,
) -> HashMap<OplogIndex, PageStart> {
    let unchanged = page.iter().all(|(_, entry)| sets_revision(entry).is_none());
    let mut revision = match start {
        PageStart::Cursor(cursor) => Some(cursor.current_component_revision),
        _ => next
            .filter(|_| unchanged)
            .map(|next| next.current_component_revision),
    };
    let mut starts = HashMap::new();
    for (position, (index, entry)) in page.iter().enumerate() {
        let resume = match (start, revision) {
            (PageStart::RetainedStart, _) if position == 0 => PageStart::RetainedStart,
            (_, Some(revision)) => PageStart::Cursor(OplogCursor {
                next_oplog_index: index.as_u64(),
                current_component_revision: revision,
                query_hash: String::new(),
            }),
            (_, None) => PageStart::From(*index),
        };
        starts.insert(*index, resume);
        revision = sets_revision(entry).or(revision);
    }
    starts
}

/// Whether `item` is a call whose end the diff did not read.
fn open(item: &DiffEntry) -> bool {
    item.kind == "Start"
}

/// Reads the items of `operand` that start on the oplog page at `position`. While a call among
/// them is open, it reads one more oplog page after the page, or after where the look-ahead for
/// the first item stopped, and folds the entries that end calls into the items.
async fn read_operand(
    reads: &mut impl OplogReads,
    operand: &DiffOperand,
    position: OperandPosition,
    count: u64,
) -> anyhow::Result<OperandPage> {
    let seeking = |position: OperandPosition| OperandPage {
        items: Vec::new(),
        starts: Vec::new(),
        ready: 0,
        ended: false,
        after: position,
        end: None,
        scanned: None,
    };
    let (start, scanned, end) = match position {
        OperandPosition::Seeking(search) => match seek(reads, operand, Some(search)).await? {
            OperandPosition::At {
                start,
                scanned,
                end,
            } => (start, scanned, end),
            seeking_on => return Ok(seeking(seeking_on)),
        },
        OperandPosition::At {
            start,
            scanned,
            end,
        } => (start, scanned, end),
    };
    if let (Some(from), Some(end)) = (start_index(&start), end)
        && from > end
    {
        // The diff aligned every item of the operand. It still reads the oplog, so that every
        // page needs `oplog : read` on both operands.
        reads
            .page(operand, &PageStart::RetainedStart, None, 1)
            .await?;
        return Ok(OperandPage {
            items: Vec::new(),
            starts: Vec::new(),
            ready: 0,
            ended: true,
            after: OperandPosition::At {
                start,
                scanned: None,
                end: Some(end),
            },
            end: Some(end),
            scanned: None,
        });
    }
    let before_start = start_index(&start).map_or(0, |index| index.as_u64().saturating_sub(1));
    let mut end = end;
    let counts = |index: &OplogIndex, end: Option<OplogIndex>| end.is_none_or(|end| *index <= end);
    // While the look-ahead for the open call at `start` goes on from `scanned`, the page holds
    // that call only: the look-ahead did not read the ends of the calls after it.
    let page_size = if scanned.is_some() { 1 } else { count };
    let (page, next) = reads.page(operand, &start, None, page_size).await?;
    // The resume points come from the whole page, so that the revision that `next` holds and the
    // entries that set revisions describe the same entries, also those after the end.
    let resume = resume_starts(&start, &page, next.as_ref());
    let page = page
        .into_iter()
        .filter(|(index, _)| counts(index, end))
        .collect::<Vec<_>>();
    let last = page
        .last()
        .map_or(OplogIndex::from_u64(before_start), |(index, _)| *index);
    let ended = next.is_none() || end.is_some_and(|end| last >= end);
    end = end.or(next.is_none().then_some(last));
    let mut entries = OperandEntries::default();
    for (index, entry) in &page {
        entries.add(*index, entry);
    }
    let items = entries
        .of(operand.invocation, async |index| {
            reads.entry(operand, index).await
        })
        .await?;
    let starts = items
        .iter()
        .map(|item| resume[&item.oplog_index].clone())
        .collect();
    let mut items = items;
    let mut ready = items.iter().position(open).unwrap_or(items.len());
    let mut scanned_to = None;
    if !ended
        && ready < items.len()
        && let Some(from) = scanned.clone().or(next.clone())
    {
        let (later, after) = reads
            .page(operand, &PageStart::Cursor(from.clone()), None, count)
            .await?;
        for (index, entry) in later.iter().filter(|(index, _)| counts(index, end)) {
            if let Some(start) = call_start(entry) {
                fold(&mut items, start, *index, entry);
            }
        }
        if after.is_none() && end.is_none() {
            // The look-ahead reached the end of the oplog: the entries that the agent adds
            // after it do not count, as for a page that reaches the end.
            end = Some(later.last().map_or(
                OplogIndex::from_u64(from.next_oplog_index.saturating_sub(1)),
                |(index, _)| *index,
            ));
        }
        let reached_end = after.is_none()
            || end.is_some_and(|end| later.last().is_some_and(|(index, _)| *index >= end));
        if reached_end {
            ready = items.len();
        } else {
            ready = items.iter().position(open).unwrap_or(items.len());
            scanned_to = after;
        }
    }
    let after = OperandPosition::At {
        start: match &next {
            Some(next) if !ended => PageStart::Cursor(next.clone()),
            _ => PageStart::From(last.next()),
        },
        scanned: None,
        end,
    };
    Ok(OperandPage {
        items,
        starts,
        ready: if ended { usize::MAX } else { ready },
        ended,
        after,
        end,
        scanned: scanned_to,
    })
}

/// Reads one page of the diff of `a` and `b`, after `cursor`: the items that start on one oplog
/// page of at most `count` entries of each operand, with at most one more oplog page of each to
/// read the ends of their calls, and the searches of [`seek`] until it finds the first entry of an
/// invocation. It reads both operands on every page.
pub async fn read_diff_page(
    client: &impl WorkerClient,
    a: &DiffOperand,
    b: &DiffOperand,
    cursor: Option<&DiffCursor>,
    count: u64,
) -> anyhow::Result<DiffPage> {
    diff_page(&mut ClientReads(client), a, b, cursor, count).await
}

async fn diff_page(
    reads: &mut impl OplogReads,
    a: &DiffOperand,
    b: &DiffOperand,
    cursor: Option<&DiffCursor>,
    count: u64,
) -> anyhow::Result<DiffPage> {
    let cursor = match cursor {
        Some(cursor) => cursor.clone(),
        None => DiffCursor {
            position: 0,
            common: 0,
            a: seek(reads, a, None).await?,
            b: seek(reads, b, None).await?,
        },
    };
    let a_page = read_operand(reads, a, cursor.a.clone(), count).await?;
    let b_page = read_operand(reads, b, cursor.b.clone(), count).await?;
    Ok(align(cursor, a_page, b_page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::Timestamp;
    use golem_common::model::account::AccountId;
    use golem_common::model::caller::{
        AccountAuthentication, Pair, PublicAccountPrincipal, PublicCaller, PublicPrincipal,
    };
    use golem_common::model::card::{PublicInvocationWalletPin, WalletVersionToken};
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::oplog::payload::HostResponseP3HttpClientSendResult;
    use golem_common::model::oplog::payload::types::{
        SerializableP3HttpClientSendResult, SerializableResponseHeaders,
    };
    use golem_common::model::oplog::public_oplog_entry::*;
    use golem_common::model::oplog::{
        AgentMethodInvocationParameters, DurableInvocationId, PublicAgentInvocation,
        PublicDurableFunctionType,
    };
    use golem_common::schema::IntoTypedSchemaValue;
    use golem_common::schema::validation::validate_value;
    use golem_schema::Empty;
    use pretty_assertions::assert_eq;
    use std::collections::BTreeMap;
    use test_r::test;
    use uuid::Uuid;

    fn at(index: u64) -> OplogIndex {
        OplogIndex::from_u64(index)
    }

    fn text_value(text: &str) -> TypedSchemaValue {
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String(text.to_string()),
        )
    }

    fn caller(n: u128) -> PublicCaller {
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

    // ── Entries of one page ─────────────────────────────────────────────

    fn started(index: u64, id: u128, input: &str) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
            timestamp: Timestamp::from(index * 1000 + id as u64),
            invocation: PublicAgentInvocation::AgentMethodInvocation(
                AgentMethodInvocationParameters {
                    invocation_id: InvocationId(Uuid::from_u128(id)),
                    method_name: "run".to_string(),
                    function_input: text_value(input),
                    trace_id: TraceId::generate(),
                    trace_states: vec![],
                    invocation_context: vec![],
                    caller: caller(id),
                },
            ),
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

    /// A `Start` of `function` with `request`, numbered under the record at `anchor`.
    fn start(
        index: u64,
        function: &str,
        request: &str,
        anchor: Option<u64>,
    ) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::Start(StartParams {
            timestamp: Timestamp::from(index * 1000),
            parent_start_index: None,
            function_name: function.to_string(),
            invocation_id: anchor.map(|anchor| DurableInvocationId::new(at(anchor), 0)),
            observational_owner: None,
            request: Some(text_value(request)),
            durable_function_type: PublicDurableFunctionType::WriteRemote(Empty {}),
            span_started: None,
            denial: None,
        });
        (at(index), entry)
    }

    fn end(index: u64, start: u64, response: &str) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::End(EndParams {
            timestamp: Timestamp::from(index * 1000),
            start_index: at(start),
            response: Some(text_value(response)),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
        });
        (at(index), entry)
    }

    fn suspend(index: u64) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::Suspend(SuspendParams {
            timestamp: Timestamp::from(index * 1000),
        });
        (at(index), entry)
    }

    fn delivered(index: u64, start: u64) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::CompletionDelivered(CompletionDeliveredParams {
            timestamp: Timestamp::from(index * 1000),
            start_index: at(start),
        });
        (at(index), entry)
    }

    fn cancelled(index: u64, start: u64, partial: &str) -> (OplogIndex, PublicOplogEntry) {
        let entry = PublicOplogEntry::Cancelled(CancelledParams {
            timestamp: Timestamp::from(index * 1000),
            start_index: at(start),
            partial: Some(text_value(partial)),
            span_finished: None,
        });
        (at(index), entry)
    }

    /// The item of a call: its `Start` at `index`, and the entry that ends it at `end`.
    fn call(
        index: u64,
        end: Option<u64>,
        kind: &str,
        function: &str,
        request: &str,
        result: Option<&str>,
    ) -> DiffEntry {
        DiffEntry {
            end_index: end.map(at),
            ..entry(index, kind, function, Some(request), result)
        }
    }

    fn entry(
        index: u64,
        kind: &str,
        function: &str,
        request: Option<&str>,
        result: Option<&str>,
    ) -> DiffEntry {
        DiffEntry {
            oplog_index: at(index),
            end_index: None,
            kind: kind.to_string(),
            function: Some(function.to_string()),
            request: request.map(text_value),
            result: result.map(|result| DiffResult::Value(text_value(result))),
        }
    }

    /// The items of `page` for `invocation`, reading the entries outside the page from `oplog`.
    /// Returns the items and the indexes that it read.
    async fn entries_of(
        invocation: Option<u128>,
        page: Vec<(OplogIndex, PublicOplogEntry)>,
        oplog: Vec<(OplogIndex, PublicOplogEntry)>,
    ) -> (Vec<DiffEntry>, Vec<OplogIndex>) {
        let oplog = oplog.into_iter().collect::<BTreeMap<_, _>>();
        let mut entries = OperandEntries::default();
        for (index, entry) in &page {
            entries.add(*index, entry);
        }
        let mut reads = Vec::new();
        let entries = entries
            .of(
                invocation.map(|id| InvocationId(Uuid::from_u128(id))),
                async |index| {
                    assert!(!reads.contains(&index), "{index} is read twice");
                    reads.push(index);
                    Ok(oplog.get(&index).cloned())
                },
            )
            .await
            .unwrap();
        (entries, reads)
    }

    /// A call is one item: its `Start` with the request, and the `End` or `Cancelled` that ends
    /// it with the result and its index. The completion hints of the call fold into it, and an
    /// entry that ends a call whose `Start` is before the page belongs to an item of an earlier
    /// page. Two items are the same when their kind, host function, request and result are,
    /// whatever their indexes, timestamps and invocations.
    #[test]
    async fn a_call_is_one_item_that_compares_by_function_request_and_result() {
        let (first, reads) = entries_of(
            None,
            vec![
                started(4, 0xa, "input"),
                start(5, "http::client::send", "GET /a", Some(4)),
                delivered(6, 5),
                end(7, 5, "200"),
                end(8, 2, "late"),
                start(9, "golem::api::get_promise_result", "promise", Some(4)),
                cancelled(10, 9, "half"),
                delivered(11, 9),
            ],
            vec![start(2, "golem::api::get_promise_result", "promise", None)],
        )
        .await;
        let (second, _) = entries_of(
            None,
            vec![
                started(14, 0xb, "input"),
                start(15, "http::client::send", "GET /a", Some(14)),
                end(16, 15, "500"),
            ],
            vec![],
        )
        .await;

        assert_eq!(reads, vec![]);
        assert_eq!(
            first[1..],
            [
                call(
                    5,
                    Some(7),
                    "End",
                    "http::client::send",
                    "GET /a",
                    Some("200")
                ),
                call(
                    9,
                    Some(10),
                    "Cancelled",
                    "golem::api::get_promise_result",
                    "promise",
                    Some("half")
                ),
            ]
        );
        assert_eq!(first[0].function.as_deref(), Some("run"));
        assert!(
            first[0].same(&second[0]),
            "two starts of one method with one input"
        );
        assert!(!first[1].same(&second[1]), "two results of one call");
        assert!(
            first[1].same(&DiffEntry {
                result: Some(DiffResult::Value(text_value("200"))),
                ..second[1].clone()
            }),
            "two calls with one request and one result"
        );
    }

    /// A control is the entry of its effect with a requester. The requested cancel of a pending
    /// invocation is an item of that invocation; a requested interrupt, resume and crash are
    /// items of the agent and of no invocation. A resume that continues no interrupted
    /// invocation writes a `ResumeRequested`, which is also an item of the agent.
    #[test]
    async fn a_requested_cancel_is_an_item_of_its_invocation_and_other_controls_of_the_agent() {
        let interrupted = PublicOplogEntry::Interrupted(InterruptedParams {
            timestamp: Timestamp::from(2),
            requester: Some(caller(7)),
        });
        let resumed = PublicOplogEntry::Resumed(ResumedParams {
            timestamp: Timestamp::from(3),
            requester: Some(caller(7)),
        });
        let crashed = PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
            timestamp: Timestamp::from(4),
            requester: caller(6),
        });
        let resume_requested = PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
            timestamp: Timestamp::from(5),
            requester: caller(7),
        });
        let cancelled = PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
            timestamp: Timestamp::from(6),
            invocation_id: InvocationId(Uuid::from_u128(0xd)),
            requester: Some(caller(8)),
        });
        let started = started(1, 0xa, "input");
        let page = vec![
            started.clone(),
            (at(2), interrupted.clone()),
            (at(3), resumed.clone()),
            (at(4), crashed.clone()),
            (at(5), resume_requested.clone()),
            (at(6), cancelled.clone()),
        ];

        let (of_agent, _) = entries_of(None, page.clone(), vec![]).await;
        let (of_running, _) = entries_of(Some(0xa), page.clone(), vec![]).await;
        let (of_cancelled, _) = entries_of(Some(0xd), page, vec![]).await;

        assert_eq!(
            of_agent,
            vec![
                project(started.0, &started.1),
                project(at(2), &interrupted),
                project(at(3), &resumed),
                project(at(4), &crashed),
                project(at(5), &resume_requested),
                project(at(6), &cancelled),
            ]
        );
        assert_eq!(of_running, vec![project(started.0, &started.1)]);
        assert_eq!(of_cancelled, vec![project(at(6), &cancelled)]);
    }

    /// The result of an HTTP `send` holds whether the recording of its request body had ended
    /// when the call ended. The worker decides that by timing, and the guest does not see it. The
    /// item of a send leaves it out, both from the result of an `End` and from the partial
    /// result of a `Cancelled`, so two sends that differ only in it are the same; a send with
    /// another response is not.
    #[test]
    async fn the_item_of_a_send_leaves_out_whether_the_request_body_recording_had_ended() {
        for cancelled_send in [false, true] {
            the_item_of_a_send_leaves_out_the_recording_flag(cancelled_send).await;
        }
    }

    async fn the_item_of_a_send_leaves_out_the_recording_flag(cancelled_send: bool) {
        let send = |index: u64, status: u16, recording_complete_at_end: bool| {
            let response = HostResponseP3HttpClientSendResult {
                result: SerializableP3HttpClientSendResult::SuccessWithRecordedRequestBody {
                    headers: SerializableResponseHeaders {
                        status,
                        headers: HashMap::new(),
                    },
                    recording_complete_at_end,
                },
            }
            .into_typed_schema_value()
            .unwrap();
            let (end_index, mut end) = match cancelled_send {
                false => end(index + 1, index, ""),
                true => cancelled(index + 1, index, ""),
            };
            match &mut end {
                PublicOplogEntry::End(params) => params.response = Some(response),
                PublicOplogEntry::Cancelled(params) => params.partial = Some(response),
                _ => unreachable!(),
            }
            vec![
                start(index, "http::client::send", "request", None),
                (end_index, end),
            ]
        };

        let (ended, _) = entries_of(None, send(1, 200, true), vec![]).await;
        let (streaming, _) = entries_of(None, send(5, 200, false), vec![]).await;
        let (failed, _) = entries_of(None, send(9, 500, true), vec![]).await;

        assert!(ended[0].same(&streaming[0]), "one request and one response");
        assert!(!ended[0].same(&failed[0]), "two statuses");
        for item in [&ended[0], &streaming[0], &failed[0]] {
            let kind = if cancelled_send { "Cancelled" } else { "End" };
            assert_eq!(item.kind, kind);
            let Some(DiffResult::Value(result)) = &item.result else {
                panic!("the item of a send holds its result: {item:?}");
            };
            validate_value(result.graph(), result.root_type(), result.value()).unwrap();
            let json = serde_json::to_string(result).unwrap();
            assert!(json.contains("SuccessWithRecordedRequestBody"), "{json}");
            assert!(!json.contains("recording_complete_at_end"), "{json}");
        }
    }

    /// The items of an invocation are its own steps and its calls; the calls of an overlapping
    /// invocation and the entries of the agent are not.
    #[test]
    async fn the_items_of_an_invocation_are_its_steps_and_its_calls() {
        let page = vec![
            end(10, 3, "first"),
            started(11, 0xb, "other"),
            start(12, "http::client::send", "mine", Some(3)),
            start(13, "http::client::send", "theirs", Some(11)),
            suspend(14),
            end(15, 13, "theirs"),
            end(16, 12, "mine"),
        ];
        let oplog = vec![
            started(2, 0xa, "input"),
            start(3, "golem::rpc::wasm-rpc::invoke_and_await", "call", Some(2)),
        ];

        let (entries, reads) = entries_of(Some(0xa), page, oplog).await;

        assert_eq!(
            entries,
            vec![call(
                12,
                Some(16),
                "End",
                "http::client::send",
                "mine",
                Some("mine")
            )]
        );
        assert_eq!(reads, vec![at(3), at(2)]);
    }

    /// The diff of two oplogs read whole, each on one page.
    async fn diff_of(
        a: Vec<(OplogIndex, PublicOplogEntry)>,
        b: Vec<(OplogIndex, PublicOplogEntry)>,
    ) -> (u64, Vec<DiffPair>) {
        let start = || OperandPosition::At {
            start: PageStart::RetainedStart,
            scanned: None,
            end: None,
        };
        let page = async |oplog| OperandPage {
            items: entries_of(None, oplog, vec![]).await.0,
            starts: Vec::new(),
            ready: usize::MAX,
            ended: true,
            after: start(),
            end: None,
            scanned: None,
        };
        let cursor = DiffCursor {
            position: 0,
            common: 0,
            a: start(),
            b: start(),
        };
        let page = align(cursor, page(a).await, page(b).await);
        assert_eq!(page.cursor, None);
        (page.common, page.pairs)
    }

    /// Two runs that did the same have no pairs, also when the worker recorded the end of a
    /// call and the delivery of its completion, or the ends of two concurrent calls, in another
    /// order.
    #[test]
    async fn two_runs_whose_ends_and_completions_reorder_have_no_pairs() {
        let send = "http::client::send";
        let a = vec![
            started(1, 0xa, "input"),
            start(2, send, "1", Some(1)),
            end(3, 2, "200"),
            delivered(4, 2),
            start(5, send, "2", Some(1)),
            start(6, send, "3", Some(1)),
            end(7, 5, "201"),
            end(8, 6, "202"),
        ];
        let b = vec![
            started(11, 0xb, "input"),
            start(12, send, "1", Some(11)),
            delivered(13, 12),
            end(14, 12, "200"),
            start(15, send, "2", Some(11)),
            start(16, send, "3", Some(11)),
            end(17, 16, "202"),
            end(18, 15, "201"),
        ];

        assert_eq!(diff_of(a, b).await, (4, vec![]));
    }

    /// Where two runs part, the pair holds the item of each run, with the indexes of its
    /// `Start` and its `End`.
    #[test]
    async fn the_pair_where_two_runs_part_holds_both_calls() {
        let send = "http::client::send";
        let a = vec![
            started(1, 0xa, "input"),
            start(2, send, "1", Some(1)),
            delivered(3, 2),
            end(4, 2, "200"),
        ];
        let b = vec![
            started(11, 0xb, "input"),
            start(12, send, "1", Some(11)),
            end(13, 12, "500"),
        ];

        assert_eq!(
            diff_of(a, b).await,
            (
                1,
                vec![DiffPair {
                    position: 2,
                    a: Some(call(2, Some(4), "End", send, "1", Some("200"))),
                    b: Some(call(12, Some(13), "End", send, "1", Some("500"))),
                }]
            )
        );
    }

    /// A call whose end is on a later oplog page has its result, and a call that does not end
    /// stays a `Start` without a result.
    #[test]
    async fn a_call_whose_end_is_on_a_later_page_has_its_result() {
        let send = "http::client::send";
        let run = |result: Option<&str>| {
            let mut oplog = vec![start(1, send, "r", None).1];
            oplog.extend(items(&["x", "y"]));
            oplog.extend(result.map(|result| end(4, 1, result).1));
            oplog
        };
        let mut oplogs = FakeOplogs::new(vec![(1, run(Some("a"))), (2, run(Some("b")))]);
        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 2,
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(
            result(&pages).1[0],
            DiffPair {
                position: 1,
                a: Some(call(1, Some(4), "End", send, "r", Some("a"))),
                b: Some(call(1, Some(4), "End", send, "r", Some("b"))),
            }
        );

        let mut oplogs = FakeOplogs::new(vec![(1, run(None)), (2, run(Some("b")))]);
        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 2,
            |_, _| {},
        )
        .await
        .unwrap();
        let (common, pairs) = result(&pages);
        assert_eq!(common, 0);
        assert_eq!(
            pairs[0],
            DiffPair {
                position: 1,
                a: Some(call(1, None, "Start", send, "r", None)),
                b: Some(call(1, Some(4), "End", send, "r", Some("b"))),
            }
        );
    }

    /// The query of the first entry of an invocation matches the acceptance, the start and the
    /// end of that invocation, and not those of another.
    #[test]
    fn the_query_of_an_invocation_matches_its_entries() {
        use golem_common::model::lucene::CompiledQuery;
        let query =
            CompiledQuery::parse(&invocation_query(InvocationId(Uuid::from_u128(0xa)))).unwrap();
        let finished = |id: u128| {
            PublicOplogEntry::AgentInvocationSettled(AgentInvocationSettledParams {
                timestamp: Timestamp::from(0),
                invocation_id: InvocationId(Uuid::from_u128(id)),
                consumed_fuel: 0,
            })
        };

        assert!(started(1, 0xa, "input").1.matches(&query));
        assert!(finished(0xa).matches(&query));
        assert!(!started(1, 0xb, "input").1.matches(&query));
        assert!(!finished(0xb).matches(&query));
    }

    // ── Alignment over pages ────────────────────────────────────────────

    /// A made-up oplog entry: `result` is what the diff compares, and `mine` says whether it is
    /// an entry of the invocation of the operand.
    #[derive(Clone)]
    struct Fake {
        result: &'static str,
        mine: bool,
    }

    fn fake(result: &'static str) -> Fake {
        Fake { result, mine: true }
    }

    fn other() -> Fake {
        Fake {
            result: "other",
            mine: false,
        }
    }

    /// The oplog of `fakes`: the start of an invocation for each, of invocation `0xa` for the
    /// entries of the operand and of `0xb` for the others.
    fn oplog_of(fakes: &[Fake]) -> Vec<PublicOplogEntry> {
        fakes
            .iter()
            .map(|fake| item(if fake.mine { 0xa } else { 0xb }, fake.result))
            .collect()
    }

    /// Follows the cursors of the diff of the invocations `0xa` in `a` and `b` with oplog pages
    /// of `count` entries, and returns the common part, every pair and the number of diff pages.
    async fn paged(a: &[Fake], b: &[Fake], count: u64) -> (u64, Vec<DiffPair>, usize) {
        let mut oplogs = FakeOplogs::new(vec![(1, oplog_of(a)), (2, oplog_of(b))]);
        let pages = follow(
            &mut oplogs,
            &invocation_operand(1, 0xa),
            &invocation_operand(2, 0xa),
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();
        let (common, pairs) = result(&pages);
        (common, pairs, pages.len())
    }

    /// The diff of `a` and `b` read whole: the entries of the operand in each, in order, the
    /// length of their equal start, and every position from there as a pair.
    fn whole(a: &[Fake], b: &[Fake]) -> (u64, Vec<DiffPair>) {
        let mine = |fakes: &[Fake]| {
            oplog_of(fakes)
                .iter()
                .enumerate()
                .filter(|(index, _)| fakes[*index].mine)
                .map(|(index, entry)| project(at(index as u64 + 1), entry))
                .collect::<Vec<_>>()
        };
        let (a, b) = (mine(a), mine(b));
        let common = a
            .iter()
            .zip(&b)
            .take_while(|(a, b)| a.request == b.request)
            .count();
        let pairs = (common..a.len().max(b.len()))
            .map(|position| DiffPair {
                position: position as u64 + 1,
                a: a.get(position).cloned(),
                b: b.get(position).cloned(),
            })
            .collect();
        (common as u64, pairs)
    }

    fn run(results: &[&'static str]) -> Vec<Fake> {
        results.iter().map(|result| fake(result)).collect()
    }

    /// Two operands that part report the length of their common part and every position from
    /// the first that differs as a pair, also the positions after it that are equal again.
    #[test]
    async fn a_diff_reports_the_common_part_and_the_pairs_from_where_the_operands_part() {
        let a = run(&["x", "x", "x", "y", "x"]);
        let b = run(&["x", "x", "x", "z", "x"]);

        let (common, pairs, pages) = paged(&a, &b, 10).await;

        assert_eq!(common, 3);
        assert_eq!(
            pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(pages, 1);
        assert_eq!((common, pairs), whole(&a, &b));
    }

    /// Two equal operands have no pairs, and their common part is their length.
    #[test]
    async fn equal_operands_have_no_pairs() {
        let a = run(&["x", "y", "z"]);

        assert_eq!(paged(&a, &a, 2).await, (3, vec![], 2));
    }

    /// Pages of any size give the diff that the whole oplogs give: when the operands' pages hold
    /// different numbers of their entries, when one operand ends first, and when the entries of
    /// an invocation lie between other entries of its agent.
    #[test]
    async fn pages_of_any_size_give_the_diff_of_the_whole_oplogs() {
        let mut a = run(&["s", "c", "c", "c", "c", "c", "c", "p", "c", "c"]);
        a.insert(2, other());
        a.insert(3, other());
        a.insert(9, other());
        let b = run(&["s", "c", "c", "c", "c", "c", "c", "q", "c", "c", "c", "c"]);
        let mut sparse = vec![other(); 3];
        for result in ["s", "c", "c", "c"] {
            sparse.push(fake(result));
            sparse.extend([other(), other()]);
        }
        let cases = [
            ("parted, a has gaps", a.clone(), b.clone()),
            ("parted, b is longer", b.clone(), a.clone()),
            ("a ends first", sparse.clone(), b.clone()),
            ("b ends first", b.clone(), sparse.clone()),
        ];
        for (name, a, b) in cases {
            let expected = whole(&a, &b);
            for count in 1..=8 {
                let (common, pairs, _) = paged(&a, &b, count).await;
                assert_eq!((common, pairs), expected, "{name}, pages of {count}");
            }
        }
    }

    /// A cursor reads back as itself, and a cursor that is not one is refused.
    #[test]
    fn a_cursor_reads_back_as_itself() {
        let cursor = DiffCursor {
            position: 41,
            common: 40,
            a: OperandPosition::At {
                start: PageStart::Cursor(OplogCursor {
                    next_oplog_index: 101,
                    current_component_revision: 2,
                    query_hash: String::new(),
                }),
                scanned: Some(cursor_at(205)),
                end: None,
            },
            b: OperandPosition::At {
                start: PageStart::From(at(7)),
                scanned: None,
                end: Some(at(9)),
            },
        };
        let seeking = DiffCursor {
            position: 0,
            common: 0,
            a: OperandPosition::Seeking(OplogCursor {
                next_oplog_index: 5,
                current_component_revision: 0,
                query_hash: "0123456789abcdef".to_string(),
            }),
            b: OperandPosition::At {
                start: PageStart::RetainedStart,
                scanned: None,
                end: None,
            },
        };

        assert_eq!(cursor.to_string(), "41.40.c101-2-.c205-0-.n.f7.n.9");
        assert_eq!(seeking.to_string(), "0.0.s5-0-0123456789abcdef.n.n.r.n.n");
        for cursor in [cursor, seeking] {
            assert_eq!(DiffCursor::from_str(&cursor.to_string()), Ok(cursor));
        }
        for invalid in [
            "",
            "1.1.r.n.n.r.n",
            "1.2.r.n.n.r.n.n",
            "1.1.x.n.n.r.n.n",
            "1.1.r.x.n.r.n.n",
            "1.1.r.n.a.r.n.n",
            "1.1.s5-0-.c3-0-.n.r.n.n",
        ] {
            assert!(DiffCursor::from_str(invalid).is_err(), "{invalid}");
        }
    }

    fn cursor_at(index: u64) -> OplogCursor {
        OplogCursor {
            next_oplog_index: index,
            current_component_revision: 0,
            query_hash: String::new(),
        }
    }

    // ── Pages over oplogs in memory ─────────────────────────────────────

    /// Oplogs in memory, one for each agent, with entries from index 1. A read with a query
    /// returns the entries that match it, and scans at most `scan` entries. `read` counts the
    /// entries that the reads returned.
    struct FakeOplogs {
        oplogs: HashMap<AgentId, Vec<PublicOplogEntry>>,
        scan: usize,
        read: usize,
        /// The page reads that started at an index without a cursor, which make the worker scan
        /// the oplog before the index for the component revision.
        from_reads: usize,
        /// The agents whose oplogs the caller may not read.
        denied: Vec<AgentId>,
        /// The indexes of the entries read one by one, outside an oplog page.
        entries: Vec<OplogIndex>,
    }

    impl FakeOplogs {
        fn new(oplogs: Vec<(u128, Vec<PublicOplogEntry>)>) -> Self {
            Self {
                oplogs: oplogs
                    .into_iter()
                    .map(|(agent, oplog)| (AgentId(Uuid::from_u128(agent)), oplog))
                    .collect(),
                scan: usize::MAX,
                read: 0,
                from_reads: 0,
                denied: Vec::new(),
                entries: Vec::new(),
            }
        }
    }

    impl OplogReads for FakeOplogs {
        async fn page(
            &mut self,
            operand: &DiffOperand,
            start: &PageStart,
            query: Option<&str>,
            count: u64,
        ) -> anyhow::Result<(Vec<(OplogIndex, PublicOplogEntry)>, Option<OplogCursor>)> {
            if self.denied.contains(&operand.agent_id) {
                bail!("denied");
            }
            let oplog = &self.oplogs[&operand.agent_id];
            if matches!(start, PageStart::From(_)) {
                self.from_reads += 1;
            }
            // The component revision before the entry at `index`: the last that an entry before
            // it set. It does not use `sets_revision`, so that the tests check that function.
            let revision_at = |index: usize| {
                oplog[..index - 1]
                    .iter()
                    .rev()
                    .find_map(|entry| match entry {
                        PublicOplogEntry::Create(params) => Some(params.component_revision),
                        PublicOplogEntry::SuccessfulUpdate(params) => Some(params.target_revision),
                        PublicOplogEntry::Revert(params) => Some(params.restored_revision),
                        _ => None,
                    })
                    .map_or(0, u64::from)
            };
            if let PageStart::Cursor(cursor) = start
                && (cursor.next_oplog_index as usize) <= oplog.len()
                && cursor.current_component_revision
                    != revision_at(cursor.next_oplog_index as usize)
            {
                bail!("the cursor {cursor} has the wrong component revision");
            }
            let mut at = match start {
                PageStart::Cursor(cursor) => cursor.next_oplog_index as usize,
                PageStart::From(index) => index.as_u64() as usize,
                PageStart::RetainedStart => 1,
            };
            let query = query
                .map(|query| golem_common::model::lucene::CompiledQuery::parse(query).unwrap());
            let (mut entries, mut scanned) = (Vec::new(), 0);
            while at <= oplog.len() && entries.len() < count as usize && scanned < self.scan {
                let entry = &oplog[at - 1];
                if query.as_ref().is_none_or(|query| entry.matches(query)) {
                    entries.push((OplogIndex::from_u64(at as u64), entry.clone()));
                }
                at += 1;
                scanned += 1;
            }
            self.read += entries.len();
            let next = (at <= oplog.len()).then(|| OplogCursor {
                next_oplog_index: at as u64,
                current_component_revision: revision_at(at),
                query_hash: String::new(),
            });
            Ok((entries, next))
        }

        async fn entry(
            &mut self,
            operand: &DiffOperand,
            index: OplogIndex,
        ) -> anyhow::Result<Option<PublicOplogEntry>> {
            self.entries.push(index);
            Ok(self.oplogs[&operand.agent_id]
                .get(index.as_u64() as usize - 1)
                .cloned())
        }
    }

    fn agent_operand(agent: u128) -> DiffOperand {
        DiffOperand {
            environment_id: EnvironmentId(Uuid::from_u128(1)),
            agent_id: AgentId(Uuid::from_u128(agent)),
            invocation: None,
        }
    }

    fn invocation_operand(agent: u128, invocation: u128) -> DiffOperand {
        DiffOperand {
            invocation: Some(InvocationId(Uuid::from_u128(invocation))),
            ..agent_operand(agent)
        }
    }

    /// The start of invocation `invocation` with the input `text`.
    fn item(invocation: u128, text: &str) -> PublicOplogEntry {
        started(0, invocation, text).1
    }

    fn items(texts: &[&str]) -> Vec<PublicOplogEntry> {
        texts.iter().map(|text| item(0xa, text)).collect()
    }

    /// A diff page as `diff_page` reads it, the entries that the page read on oplog pages, and
    /// the indexes of the entries that it read one by one.
    struct ReadPage {
        page: DiffPage,
        read: usize,
        entries: Vec<OplogIndex>,
    }

    /// Follows the cursors of the diff of `a` and `b`, reading the next page with the next of
    /// `counts`, and calls `between` with the oplogs after each page. Returns every page.
    async fn follow(
        oplogs: &mut FakeOplogs,
        a: &DiffOperand,
        b: &DiffOperand,
        mut counts: impl FnMut(usize) -> u64,
        mut between: impl FnMut(usize, &mut FakeOplogs),
    ) -> anyhow::Result<Vec<ReadPage>> {
        let mut pages = Vec::new();
        let mut cursor = None;
        loop {
            assert!(pages.len() < 1000, "the diff does not end");
            oplogs.read = 0;
            let page = diff_page(oplogs, a, b, cursor.as_ref(), counts(pages.len())).await?;
            let next = page.cursor.clone();
            pages.push(ReadPage {
                page,
                read: oplogs.read,
                entries: std::mem::take(&mut oplogs.entries),
            });
            between(pages.len(), oplogs);
            match next {
                Some(next) => {
                    assert_eq!(DiffCursor::from_str(&next.to_string()), Ok(next.clone()));
                    cursor = Some(next);
                }
                None => return Ok(pages),
            }
        }
    }

    /// The common part and every pair of a diff.
    fn result(pages: &[ReadPage]) -> (u64, Vec<DiffPair>) {
        let common = pages.last().unwrap().page.common;
        let pairs = pages
            .iter()
            .flat_map(|page| page.page.pairs.clone())
            .collect();
        (common, pairs)
    }

    /// A page of a diff reads a bounded part of each oplog, also behind a call that does not end
    /// for a long time, and the call has its result once the diff reads its end.
    #[test]
    async fn a_page_reads_a_bounded_part_of_each_oplog() {
        let send = "http::client::send";
        let mut oplog = vec![start(1, send, "r", None).1];
        oplog.extend(items(&["x"; 60]));
        oplog.push(end(62, 1, "done").1);
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog)]);
        let count = 4;

        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| count,
            |_, _| {},
        )
        .await
        .unwrap();

        assert_eq!(result(&pages), (61, vec![]));
        for page in &pages {
            assert!(
                page.read <= 2 * 2 * count as usize,
                "a page reads at most two oplog pages of each operand, but read {}",
                page.read
            );
        }
    }

    /// A call without an invocation ID belongs to the invocation of its owner: the custom durable
    /// operation that observes it, or the scope that its host task runs in. An owner that is not
    /// on the oplog page of the call is read by its index, up the chain to the start of the
    /// invocation. These reads come on top of the bounded oplog pages of a diff page, and pages
    /// of any size give the diff of the whole oplogs.
    #[test]
    async fn the_calls_of_an_invocation_include_the_calls_of_their_owners_across_pages() {
        let send = "http::client::send";
        let entity = "golem::entity::invoke";
        let owned = |index: u64, function: &str, observer: Option<u64>, scope: Option<u64>| {
            let (_, mut entry) = start(index, function, "req", None);
            if let PublicOplogEntry::Start(params) = &mut entry {
                params.observational_owner = observer.map(at);
                params.parent_start_index = scope.map(at);
            }
            entry
        };
        let run = |response: &str| {
            vec![
                item(0xc, "in"),
                start(2, "golem-it::custom", "c", Some(1)).1,
                end(3, 2, "c").1,
                owned(4, "golem-it::nested", Some(2), None),
                end(5, 4, "n").1,
                owned(6, send, Some(4), None),
                end(7, 6, response).1,
                owned(8, entity, None, Some(2)),
                end(9, 8, "e").1,
                item(0xb, "other"),
            ]
        };
        let operands = (invocation_operand(1, 0xc), invocation_operand(2, 0xc));
        let diff = async |count: u64| {
            let mut oplogs = FakeOplogs::new(vec![(1, run("ok")), (2, run("no"))]);
            follow(&mut oplogs, &operands.0, &operands.1, |_| count, |_, _| {})
                .await
                .unwrap()
        };

        let whole = diff(100).await;
        let paged = diff(2).await;

        assert_eq!(
            result(&whole),
            (
                3,
                vec![
                    DiffPair {
                        position: 4,
                        a: Some(call(6, Some(7), "End", send, "req", Some("ok"))),
                        b: Some(call(6, Some(7), "End", send, "req", Some("no"))),
                    },
                    DiffPair {
                        position: 5,
                        a: Some(call(8, Some(9), "End", entity, "req", Some("e"))),
                        b: Some(call(8, Some(9), "End", entity, "req", Some("e"))),
                    },
                ]
            )
        );
        assert_eq!(result(&paged), result(&whole));
        assert!(
            whole.iter().all(|page| page.entries.is_empty()),
            "every owner is on the page"
        );
        let owners = [at(1), at(2), at(4)];
        let entries = paged
            .iter()
            .flat_map(|page| page.entries.clone())
            .collect::<Vec<_>>();
        assert!(!entries.is_empty(), "an owner is on an earlier page");
        assert!(
            entries.iter().all(|index| owners.contains(index)),
            "only owners are read by their index: {entries:?}"
        );
        for page in &paged {
            assert!(
                page.read <= 2 * (2 + 2) * 2,
                "a page reads at most two oplog pages and two search pages of each operand, but \
                 read {}",
                page.read
            );
        }
    }

    /// While the look-ahead for a call that stays open goes on, a call after it whose end the
    /// look-ahead passed over still has its end.
    #[test]
    async fn a_call_after_a_long_open_call_has_its_end() {
        let send = "http::client::send";
        let mut a = vec![
            start(1, send, "r", None).1,
            start(2, send, "s", None).1,
            end(3, 2, "s done").1,
        ];
        a.extend(items(&["x"; 4]));
        a.push(end(8, 1, "r done").1);
        let mut oplogs = FakeOplogs::new(vec![(1, a), (2, items(&["z"]))]);

        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 2,
            |_, _| {},
        )
        .await
        .unwrap();

        let (common, pairs) = result(&pages);
        assert_eq!(common, 0);
        assert_eq!(
            pairs[..2]
                .iter()
                .map(|pair| pair.a.clone())
                .collect::<Vec<_>>(),
            vec![
                Some(call(1, Some(8), "End", send, "r", Some("r done"))),
                Some(call(2, Some(3), "End", send, "s", Some("s done"))),
            ]
        );
    }

    /// An operand whose look-ahead reached the end of its oplog stays ended, also when its agent
    /// adds entries before the next page, and also when the other operand holds the alignment
    /// before the operand's items.
    #[test]
    async fn an_operand_whose_look_ahead_reached_the_end_stays_ended() {
        let send = "http::client::send";
        let a = vec![start(1, send, "r", None).1, item(0xa, "old")];
        let others = [
            items(&["b1", "b2", "b3"]),
            vec![
                start(1, send, "r", None).1,
                item(0xa, "b2"),
                item(0xa, "b3"),
                end(4, 1, "x").1,
            ],
        ];
        for b in others {
            let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b)]);

            let pages = follow(
                &mut oplogs,
                &agent_operand(1),
                &agent_operand(2),
                |_| 1,
                |page, oplogs| {
                    if page == 1 {
                        let a = oplogs.oplogs.get_mut(&AgentId(Uuid::from_u128(1))).unwrap();
                        a.extend([end(3, 1, "done").1, item(0xa, "appended")]);
                    }
                },
            )
            .await
            .unwrap();

            let (_, pairs) = result(&pages);
            assert_eq!(
                pairs.iter().map(|pair| pair.a.clone()).collect::<Vec<_>>(),
                vec![
                    Some(call(1, None, "Start", send, "r", None)),
                    Some(project(at(2), &item(0xa, "old"))),
                    None,
                ]
            );
        }
    }

    /// A text that names an invocation, such as the request of a host call, is not an entry of
    /// the invocation: the diff of an invocation that only such texts name fails.
    #[test]
    async fn a_text_that_names_an_invocation_is_not_its_entry() {
        let named = Uuid::from_u128(0xc).to_string();
        let oplog = vec![
            item(0xa, "x"),
            start(2, "f", &named, None).1,
            item(0xa, "y"),
        ];
        let mut oplogs = FakeOplogs::new(vec![(1, oplog.clone()), (2, oplog)]);

        let diff = follow(
            &mut oplogs,
            &invocation_operand(1, 0xc),
            &invocation_operand(2, 0xc),
            |_| 2,
            |_, _| {},
        )
        .await;

        let error = diff
            .err()
            .expect("the oplog has no entry of the invocation");
        assert!(
            error.to_string().contains("has no entry of invocation"),
            "{error}"
        );
    }

    /// A diff resumes each operand from the cursor of an oplog page, not from an index: a read
    /// from an index makes the worker scan the oplog before it. This holds for the first entry of
    /// an invocation, for a call that stays open over many pages, and for an operand that ended.
    #[test]
    async fn a_diff_resumes_from_cursors_and_not_from_indexes() {
        let send = "http::client::send";
        let run = |result: &str, extra: bool| {
            let mut oplog = vec![
                item(0xb, "o"),
                item(0xc, "in"),
                start(3, send, "r", Some(2)).1,
            ];
            oplog.extend((0..6).map(|_| item(0xb, "x")));
            oplog.push(end(10, 3, result).1);
            oplog.extend(extra.then(|| item(0xc, "extra")));
            oplog
        };
        let mut oplogs = FakeOplogs::new(vec![(1, run("a", false)), (2, run("b", true))]);

        let pages = follow(
            &mut oplogs,
            &invocation_operand(1, 0xc),
            &invocation_operand(2, 0xc),
            |_| 2,
            |_, _| {},
        )
        .await
        .unwrap();

        let (common, pairs) = result(&pages);
        assert_eq!(common, 1);
        assert_eq!(
            pairs.iter().map(|pair| pair.position).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(oplogs.from_reads, 0, "reads from an index");
    }

    /// Every page reads both operands, also an operand whose items the diff aligned already: a
    /// caller who may no longer read it gets no page.
    #[test]
    async fn every_page_reads_both_operands() {
        let mut oplogs = FakeOplogs::new(vec![(1, items(&["1"])), (2, items(&["1", "2", "3"]))]);

        let diff = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 1,
            |page, oplogs| {
                if page == 1 {
                    oplogs.denied.push(AgentId(Uuid::from_u128(1)));
                }
            },
        )
        .await;

        assert_eq!(
            diff.err().map(|error| error.to_string()).as_deref(),
            Some("denied")
        );
    }

    fn update(index: u64, revision: u64) -> PublicOplogEntry {
        PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
            timestamp: Timestamp::from(index * 1000),
            target_revision: ComponentRevision::new(revision).unwrap(),
            new_component_size: 0,
            new_active_plugins: Default::default(),
            snapshot_assisted_details: None,
            bootstrap: None,
        })
    }

    fn revert(index: u64, revision: u64) -> PublicOplogEntry {
        PublicOplogEntry::Revert(RevertParams {
            timestamp: Timestamp::from(index * 1000),
            dropped_region: golem_common::model::regions::OplogRegion {
                start: at(1),
                end: at(1),
            },
            restored_revision: ComponentRevision::new(revision).unwrap(),
            requester: caller(1),
        })
    }

    /// A page that resumes at an item reads it with the component revision at the item: the
    /// revision of the entries before it, not of an update or a revert after the last entry
    /// that counts, which the agent added after the operand ended.
    #[test]
    async fn an_item_resumes_with_its_own_component_revision() {
        let send = "http::client::send";
        let mut held = vec![item(0xa, "1"), start(2, send, "r", None).1];
        held.extend(items(&["x"; 12]));
        held.push(end(15, 2, "done").1);
        for (name, changes) in [("update", update(3, 2)), ("revert", revert(3, 3))] {
            let mut oplogs = FakeOplogs::new(vec![(1, items(&["1", "2"])), (2, held.clone())]);

            let diff = follow(
                &mut oplogs,
                &agent_operand(1),
                &agent_operand(2),
                |_| 3,
                |page, oplogs| {
                    if page == 1 {
                        let a = oplogs.oplogs.get_mut(&AgentId(Uuid::from_u128(1))).unwrap();
                        a.extend([changes.clone(), item(0xa, "4"), item(0xa, "5")]);
                    }
                },
            )
            .await;

            let (common, pairs) = result(&diff.unwrap_or_else(|error| panic!("{name}: {error}")));
            assert_eq!(common, 1, "{name}");
            let a = pairs
                .iter()
                .map(|pair| pair.a.as_ref().map(|a| a.oplog_index))
                .collect::<Vec<_>>();
            let mut expected = vec![None; 13];
            expected[0] = Some(at(2));
            assert_eq!(a, expected, "{name}: the operand ended at its second item");
        }
    }

    /// The resume points of a page from a cursor follow the revisions that its entries set.
    #[test]
    fn resume_points_follow_the_revisions_of_the_page() {
        let page = vec![
            (at(5), item(0xa, "x")),
            (at(6), update(6, 2)),
            (at(7), item(0xa, "y")),
        ];
        let resume = |revision| {
            resume_starts(
                &PageStart::Cursor(cursor_at(5)),
                &page,
                Some(&OplogCursor {
                    next_oplog_index: 8,
                    current_component_revision: revision,
                    query_hash: String::new(),
                }),
            )
        };
        let starts = resume(2);
        let revision = |index: u64| match &starts[&at(index)] {
            PageStart::Cursor(cursor) => cursor.current_component_revision,
            other => panic!("{other:?}"),
        };
        assert_eq!((revision(5), revision(6), revision(7)), (0, 0, 2));

        let from = resume_starts(&PageStart::From(at(5)), &page, None);
        assert_eq!(
            from[&at(7)],
            PageStart::Cursor(OplogCursor {
                next_oplog_index: 7,
                current_component_revision: 2,
                query_hash: String::new(),
            })
        );
        assert_eq!(from[&at(5)], PageStart::From(at(5)));
    }

    /// A cursor goes on where the previous page ended, also when the next page has another size.
    #[test]
    async fn a_cursor_goes_on_with_another_page_size() {
        let send = "http::client::send";
        let a = items(&["1", "2", "3", "4", "5", "6"]);
        let mut b = vec![start(1, send, "r", None).1, end(2, 1, "done").1];
        b.extend(items(&["2", "3", "4", "5", "6"]));
        let whole = {
            let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b.clone())]);
            result(
                &follow(
                    &mut oplogs,
                    &agent_operand(1),
                    &agent_operand(2),
                    |_| 100,
                    |_, _| {},
                )
                .await
                .unwrap(),
            )
        };
        assert_eq!(whole.0, 0);
        assert_eq!(whole.1.len(), 6);

        for first in 1..=5 {
            for then in 1..=5 {
                let mut oplogs = FakeOplogs::new(vec![(1, a.clone()), (2, b.clone())]);
                let pages = follow(
                    &mut oplogs,
                    &agent_operand(1),
                    &agent_operand(2),
                    |page| if page == 0 { first } else { then },
                    |_, _| {},
                )
                .await
                .unwrap();
                assert_eq!(result(&pages), whole, "pages of {first}, then of {then}");
            }
        }
    }

    /// An operand whose oplog ended has no items after its last one, also when its agent adds
    /// entries before the next page.
    #[test]
    async fn an_operand_that_ended_stays_ended() {
        let mut oplogs = FakeOplogs::new(vec![(1, items(&["1"])), (2, items(&["1", "2", "3"]))]);

        let pages = follow(
            &mut oplogs,
            &agent_operand(1),
            &agent_operand(2),
            |_| 2,
            |page, oplogs| {
                if page == 1 {
                    oplogs
                        .oplogs
                        .get_mut(&AgentId(Uuid::from_u128(1)))
                        .unwrap()
                        .push(item(0xa, "2"));
                }
            },
        )
        .await
        .unwrap();

        let (common, pairs) = result(&pages);
        assert_eq!(common, 1);
        assert_eq!(
            pairs
                .iter()
                .map(|pair| (pair.position, pair.a.is_some()))
                .collect::<Vec<_>>(),
            vec![(2, false), (3, false)]
        );
    }

    /// A diff of an invocation that the oplog does not have fails, also when the search for its
    /// first entry ends at its scan budget; an invocation behind the scan budget is found.
    #[test]
    async fn a_missing_invocation_fails_also_behind_the_scan_budget() {
        let long = items(&["x"; 10]);
        let mut found = long.clone();
        found.push(item(0xc, "mine"));
        for (name, oplog) in [("short", items(&["x"; 3])), ("long", long)] {
            let mut oplogs = FakeOplogs::new(vec![(1, oplog), (2, found.clone())]);
            oplogs.scan = 4;
            let diff = follow(
                &mut oplogs,
                &invocation_operand(1, 0xc),
                &invocation_operand(2, 0xc),
                |_| 3,
                |_, _| {},
            )
            .await;
            let error = diff
                .err()
                .unwrap_or_else(|| panic!("the {name} oplog has no entry of the invocation"));
            assert!(
                error.to_string().contains("has no entry of invocation"),
                "{name}: {error}"
            );
        }

        let mut oplogs = FakeOplogs::new(vec![(1, found.clone()), (2, found)]);
        oplogs.scan = 4;
        let pages = follow(
            &mut oplogs,
            &invocation_operand(1, 0xc),
            &invocation_operand(2, 0xc),
            |_| 3,
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(result(&pages), (1, vec![]));
    }
}
