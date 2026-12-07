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
//! one method, or an agent and its fork, compare equal where they did the same.
//!
//! One page of a diff reads one oplog page of each operand, and aligns the items of both operands
//! that start on the two pages. When a call on a page ends after the page, the page reads the
//! next oplog pages until the call ends. Each page reads both operands, so a page needs `oplog :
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
use golem_common::schema::TypedSchemaValue;
use serde::Serialize;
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
    /// read or log line holds.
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
        item.result = result.clone().map(DiffResult::Value);
    }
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

/// Where the next page of a diff goes on in the oplog of one operand: the start of the oplog page
/// that the previous diff page read, and how many items of the operand on that oplog page the
/// diff aligned already.
#[derive(Debug, Clone, PartialEq)]
struct OperandPosition {
    start: PageStart,
    skip: u64,
}

/// The cursor of a diff page. It reads `<position>.<common>.<start of a>.<skip of a>.<start of
/// b>.<skip of b>`.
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
        let start = |start: &PageStart| match start {
            PageStart::Cursor(cursor) => format!("c{cursor}"),
            PageStart::From(index) => format!("f{index}"),
            PageStart::RetainedStart => "r".to_string(),
        };
        write!(
            f,
            "{}.{}.{}.{}.{}.{}",
            self.position,
            self.common,
            start(&self.a.start),
            self.a.skip,
            start(&self.b.start),
            self.b.skip
        )
    }
}

impl FromStr for DiffCursor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("Invalid diff cursor: {value}");
        let number = |part: &str| part.parse::<u64>().map_err(|_| invalid());
        let start = |part: &str| match part.split_at_checked(1) {
            Some(("c", cursor)) => OplogCursor::from_str(cursor)
                .map(PageStart::Cursor)
                .map_err(|_| invalid()),
            Some(("f", index)) => {
                number(index).map(|index| PageStart::From(OplogIndex::from_u64(index)))
            }
            Some(("r", "")) => Ok(PageStart::RetainedStart),
            _ => Err(invalid()),
        };
        let [position, common, a_start, a_skip, b_start, b_skip] =
            value.split('.').collect::<Vec<_>>()[..]
        else {
            return Err(invalid());
        };
        let cursor = DiffCursor {
            position: number(position)?,
            common: number(common)?,
            a: OperandPosition {
                start: start(a_start)?,
                skip: number(a_skip)?,
            },
            b: OperandPosition {
                start: start(b_start)?,
                skip: number(b_skip)?,
            },
        };
        if cursor.common > cursor.position {
            return Err(invalid());
        }
        Ok(cursor)
    }
}

/// What a diff page read of one operand: its items that start on one oplog page, and the cursor
/// of the next oplog page, `None` when the page reached the end of the oplog.
struct OperandPage {
    entries: Vec<DiffEntry>,
    next: Option<OplogCursor>,
}

/// Aligns the items of both operands that start on two oplog pages, after the positions of
/// `cursor`. An operand whose oplog ends on its page has no item at the positions after its
/// last one; while an operand's oplog goes on after its page, the diff aligns no more positions
/// than its page holds.
fn align(cursor: DiffCursor, a: OperandPage, b: OperandPage) -> DiffPage {
    let rest = |page: &OperandPage, position: &OperandPosition| {
        page.entries.len().saturating_sub(position.skip as usize)
    };
    let (rest_a, rest_b) = (rest(&a, &cursor.a), rest(&b, &cursor.b));
    let aligned = match (a.next.is_none(), b.next.is_none()) {
        (true, true) => rest_a.max(rest_b),
        (true, false) => rest_b,
        (false, true) => rest_a,
        (false, false) => rest_a.min(rest_b),
    };
    let DiffCursor {
        mut position,
        mut common,
        ..
    } = cursor;
    let mut pairs = Vec::new();
    let mut a_entries = a.entries.iter().skip(cursor.a.skip as usize);
    let mut b_entries = b.entries.iter().skip(cursor.b.skip as usize);
    for _ in 0..aligned {
        let (a_entry, b_entry) = (a_entries.next(), b_entries.next());
        let parted = common < position;
        position += 1;
        match (a_entry, b_entry) {
            (Some(a_entry), Some(b_entry)) if !parted && a_entry.same(b_entry) => common += 1,
            _ => pairs.push(DiffPair {
                position,
                a: a_entry.cloned(),
                b: b_entry.cloned(),
            }),
        }
    }
    let advance = |page: OperandPage, at: OperandPosition, rest: usize| {
        let consumed = rest.min(aligned);
        let ended = page.next.is_none();
        let position = match page.next {
            Some(next) if consumed == rest => OperandPosition {
                start: PageStart::Cursor(next),
                skip: 0,
            },
            _ => OperandPosition {
                start: at.start,
                skip: at.skip + consumed as u64,
            },
        };
        (position, ended && consumed == rest)
    };
    let (a_at, a_done) = advance(a, cursor.a, rest_a);
    let (b_at, b_done) = advance(b, cursor.b, rest_b);
    DiffPage {
        common,
        pairs,
        cursor: (!(a_done && b_done)).then_some(DiffCursor {
            position,
            common,
            a: a_at,
            b: b_at,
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

/// Where the items of `operand` start: the retained start of an agent's oplog, or the first
/// entry that names the invocation. An item of an invocation never comes before the first entry
/// that names it, which the oplog query finds.
async fn first_start(
    reads: &mut impl OplogReads,
    operand: &DiffOperand,
) -> anyhow::Result<PageStart> {
    let Some(invocation) = operand.invocation else {
        return Ok(PageStart::RetainedStart);
    };
    let (entries, next) = reads
        .page(
            operand,
            &PageStart::RetainedStart,
            Some(&invocation_query(invocation)),
            1,
        )
        .await?;
    match (entries.first(), next) {
        (Some((index, _)), _) => Ok(PageStart::From(*index)),
        // The search ended at its scan budget before a match: no entry before the cursor names
        // the invocation.
        (None, Some(next)) => Ok(PageStart::From(OplogIndex::from_u64(next.next_oplog_index))),
        (None, None) => bail!(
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

/// Reads the oplog pages from `next` with `read`, and folds the entries that end the open calls
/// of `items` into them, until no call of `items` is open or the oplog ends.
async fn look_ahead(
    items: &mut [DiffEntry],
    mut next: Option<OplogCursor>,
    mut read: impl AsyncFnMut(
        OplogCursor,
    ) -> anyhow::Result<(
        Vec<(OplogIndex, PublicOplogEntry)>,
        Option<OplogCursor>,
    )>,
) -> anyhow::Result<()> {
    let open = |items: &[DiffEntry]| items.iter().any(|item| item.kind == "Start");
    while open(items)
        && let Some(cursor) = next
    {
        let (entries, after) = read(cursor).await?;
        for (index, entry) in &entries {
            if let Some(start) = call_start(entry) {
                fold(items, start, *index, entry);
            }
        }
        next = after;
    }
    Ok(())
}

/// Reads the items of `operand` that start on the oplog page at `at`, and the entries that end
/// the calls among them after the item `at.skip`.
async fn read_operand(
    reads: &mut impl OplogReads,
    operand: &DiffOperand,
    at: &OperandPosition,
    count: u64,
) -> anyhow::Result<OperandPage> {
    let mut entries = OperandEntries::default();
    let (page, next) = reads.page(operand, &at.start, None, count).await?;
    for (index, entry) in &page {
        entries.add(*index, entry);
    }
    let mut entries = entries
        .of(operand.invocation, async |index| {
            reads.entry(operand, index).await
        })
        .await?;
    let skip = (at.skip as usize).min(entries.len());
    look_ahead(&mut entries[skip..], next.clone(), async |cursor| {
        reads
            .page(operand, &PageStart::Cursor(cursor), None, count)
            .await
    })
    .await?;
    Ok(OperandPage { entries, next })
}

/// Reads one page of the diff of `a` and `b`, after `cursor`: the items that start on one oplog
/// page of at most `count` entries of each operand. It reads both operands on every page.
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
            a: OperandPosition {
                start: first_start(reads, a).await?,
                skip: 0,
            },
            b: OperandPosition {
                start: first_start(reads, b).await?,
                skip: 0,
            },
        },
    };
    let a_page = read_operand(reads, a, &cursor.a, count).await?;
    let b_page = read_operand(reads, b, &cursor.b, count).await?;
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
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::oplog::public_oplog_entry::*;
    use golem_common::model::oplog::{
        AgentMethodInvocationParameters, DurableInvocationId, PublicAgentInvocation,
        PublicDurableFunctionType,
    };
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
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
        let page = async |oplog| OperandPage {
            entries: entries_of(None, oplog, vec![]).await.0,
            next: None,
        };
        let cursor = DiffCursor {
            position: 0,
            common: 0,
            a: OperandPosition {
                start: PageStart::RetainedStart,
                skip: 0,
            },
            b: OperandPosition {
                start: PageStart::RetainedStart,
                skip: 0,
            },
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

    fn cursor_at(index: u64) -> OplogCursor {
        OplogCursor {
            next_oplog_index: index,
            current_component_revision: 0,
            query_hash: String::new(),
        }
    }

    /// Looks ahead for the ends of the open calls of `items` in the pages of `oplog`, which
    /// start at the indexes of its keys. Returns the pages that it read.
    async fn looked_ahead(
        items: &mut [DiffEntry],
        next: Option<u64>,
        oplog: Vec<(u64, Vec<(OplogIndex, PublicOplogEntry)>, Option<u64>)>,
    ) -> Vec<u64> {
        let oplog = oplog
            .into_iter()
            .map(|(start, entries, next)| (start, (entries, next.map(cursor_at))))
            .collect::<BTreeMap<_, _>>();
        let mut reads = Vec::new();
        look_ahead(items, next.map(cursor_at), async |cursor| {
            reads.push(cursor.next_oplog_index);
            Ok(oplog[&cursor.next_oplog_index].clone())
        })
        .await
        .unwrap();
        reads
    }

    /// A call whose end is on a later page has its result: the page reads on until the open
    /// calls end, and no further. A call that is still open where the oplog ends stays a
    /// `Start`.
    #[test]
    async fn a_call_whose_end_is_on_a_later_page_has_its_result() {
        let send = "http::client::send";
        let open = |index| call(index, None, "Start", send, "r", None);
        let oplog = vec![
            (4, vec![end(4, 3, "b"), suspend(5)], Some(6)),
            (6, vec![delivered(6, 2), end(7, 2, "a")], Some(8)),
            (8, vec![end(8, 1, "c")], None),
        ];

        let mut items = vec![open(1), open(2), open(3)];
        let reads = looked_ahead(&mut items[1..], Some(4), oplog.clone()).await;
        assert_eq!(reads, vec![4, 6]);
        assert_eq!(
            items,
            vec![
                open(1),
                call(2, Some(7), "End", send, "r", Some("a")),
                call(3, Some(4), "End", send, "r", Some("b")),
            ]
        );

        let mut items = vec![open(1), open(9)];
        let reads = looked_ahead(&mut items, Some(4), oplog).await;
        assert_eq!(reads, vec![4, 6, 8]);
        assert_eq!(
            items,
            vec![call(1, Some(8), "End", send, "r", Some("c")), open(9)]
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

    /// A made-up oplog entry: `kind` and `result` are what the diff compares, and `mine` says
    /// whether it is an entry of the operand.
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

    fn diff_entry(index: usize, fake: &Fake) -> DiffEntry {
        DiffEntry {
            oplog_index: at(index as u64 + 1),
            end_index: None,
            kind: "End".to_string(),
            function: None,
            request: None,
            result: Some(DiffResult::Text(fake.result.to_string())),
        }
    }

    /// The oplog page of `oplog` at `start`, as `read_operand` gives it: its entries of the
    /// operand, and the cursor of the next page.
    fn fake_page(oplog: &[Fake], start: &PageStart, count: usize) -> OperandPage {
        let first = match start {
            PageStart::Cursor(cursor) => cursor.next_oplog_index as usize - 1,
            PageStart::From(index) => index.as_u64() as usize - 1,
            PageStart::RetainedStart => 0,
        };
        let end = (first + count).min(oplog.len());
        OperandPage {
            entries: (first..end)
                .filter(|index| oplog[*index].mine)
                .map(|index| diff_entry(index, &oplog[index]))
                .collect(),
            next: (end < oplog.len()).then(|| OplogCursor {
                next_oplog_index: end as u64 + 1,
                current_component_revision: 0,
                query_hash: String::new(),
            }),
        }
    }

    /// Follows the cursors of the diff of `a` and `b` with oplog pages of `count` entries, and
    /// returns the common part, every pair and the number of diff pages.
    fn paged(a: &[Fake], b: &[Fake], count: usize) -> (u64, Vec<DiffPair>, usize) {
        let mut cursor = DiffCursor {
            position: 0,
            common: 0,
            a: OperandPosition {
                start: PageStart::RetainedStart,
                skip: 0,
            },
            b: OperandPosition {
                start: PageStart::RetainedStart,
                skip: 0,
            },
        };
        let mut pairs = Vec::new();
        for pages in 1.. {
            assert!(pages < 1000, "the diff does not end");
            let restarted = DiffCursor::from_str(&cursor.to_string()).unwrap();
            assert_eq!(restarted, cursor);
            let page = align(
                cursor.clone(),
                fake_page(a, &cursor.a.start, count),
                fake_page(b, &cursor.b.start, count),
            );
            pairs.extend(page.pairs);
            match page.cursor {
                Some(next) => cursor = next,
                None => return (page.common, pairs, pages),
            }
        }
        unreachable!()
    }

    /// The diff of `a` and `b` read whole: the entries of each operand in order, the length of
    /// their equal start, and every position from there as a pair.
    fn whole(a: &[Fake], b: &[Fake]) -> (u64, Vec<DiffPair>) {
        let mine = |oplog: &[Fake]| {
            oplog
                .iter()
                .enumerate()
                .filter(|(_, fake)| fake.mine)
                .map(|(index, fake)| diff_entry(index, fake))
                .collect::<Vec<_>>()
        };
        let (a, b) = (mine(a), mine(b));
        let common = a
            .iter()
            .zip(&b)
            .take_while(|(a, b)| a.result == b.result)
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
    fn a_diff_reports_the_common_part_and_the_pairs_from_where_the_operands_part() {
        let a = run(&["x", "x", "x", "y", "x"]);
        let b = run(&["x", "x", "x", "z", "x"]);

        let (common, pairs, pages) = paged(&a, &b, 10);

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
    fn equal_operands_have_no_pairs() {
        let a = run(&["x", "y", "z"]);

        assert_eq!(paged(&a, &a, 2), (3, vec![], 2));
    }

    /// Pages of any size give the diff that the whole oplogs give: when the operands' pages hold
    /// different numbers of their entries, when one operand ends first, and when the entries of
    /// an invocation lie between other entries of its agent.
    #[test]
    fn pages_of_any_size_give_the_diff_of_the_whole_oplogs() {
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
            ("a is empty", vec![other(); 4], b.clone()),
        ];
        for (name, a, b) in cases {
            let expected = whole(&a, &b);
            for count in 1..=8 {
                let (common, pairs, _) = paged(&a, &b, count);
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
            a: OperandPosition {
                start: PageStart::Cursor(OplogCursor {
                    next_oplog_index: 101,
                    current_component_revision: 2,
                    query_hash: String::new(),
                }),
                skip: 3,
            },
            b: OperandPosition {
                start: PageStart::From(at(7)),
                skip: 0,
            },
        };

        assert_eq!(cursor.to_string(), "41.40.c101-2-.3.f7.0");
        assert_eq!(DiffCursor::from_str(&cursor.to_string()), Ok(cursor));
        for invalid in ["", "1.2.r.0.r", "1.2.x.0.r.0", "1.2.r.0.r.0", "4.3.r.a.r.0"] {
            assert!(DiffCursor::from_str(invalid).is_err(), "{invalid}");
        }
    }
}
