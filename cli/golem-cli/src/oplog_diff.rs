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

//! The diff of two agents, or of two invocations (7.5, D17): the two oplogs aligned entry by
//! entry from the start, the length of their common part, and the entries from where they part
//! as pairs.
//!
//! A diff is a view over oplog pages (D21). The entries of an agent are the entries of its
//! retained oplog. The entries of an invocation are the entries that the timeline attributes to
//! it ([`crate::timeline`]), and the entries that complete or continue one of its calls, such as
//! an `End`. Two entries are the same when their kind, host function, request and result are the
//! same; their oplog indexes, timestamps and IDs do not count, so that two runs of one method, or
//! an agent and its fork, compare equal where they did the same.
//!
//! One page of a diff reads one oplog page of each operand, and aligns the entries of both
//! operands that the two pages hold. Each page reads both operands, so a page needs `oplog :
//! read` on both.

use crate::error::service::MapServiceError;
use crate::timeline::{
    Anchors, Owner, PageStart, call_start, operation, owner, read_entry, read_page,
};
use anyhow::bail;
use golem_client::api::WorkerClient;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{
    OplogCursor, OplogIndex, PublicAgentInvocationResult, PublicOplogEntry, PublicOplogPageEntry,
};
use golem_common::model::{AgentId, InvocationId};
use golem_common::schema::TypedSchemaValue;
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
    /// operands have the same entry. While the page has no pairs and has a cursor, the common
    /// part can go on after the page.
    pub common: u64,
    /// The pairs of the page, from the first position at which the operands part.
    pub pairs: Vec<DiffPair>,
    /// The cursor of the next page, when an operand has entries after this page.
    pub cursor: Option<DiffCursor>,
}

/// The entries of both operands at one position.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffPair {
    /// The position, counted from 1 at the first entry of each operand.
    pub position: u64,
    /// The entry of the first operand, or `None` when it has no entry at the position.
    pub a: Option<DiffEntry>,
    /// The entry of the second operand, or `None` when it has no entry at the position.
    pub b: Option<DiffEntry>,
}

/// What a diff compares of an oplog entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEntry {
    pub oplog_index: OplogIndex,
    /// The type of the oplog entry, as the `type` field of the oplog entry spells it.
    pub kind: String,
    /// The host function of a call, also on the entries that complete or continue it, or the
    /// operation of an invocation step.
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
    /// Whether the two entries have the same kind, host function, request and result.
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

/// What a diff compares of `entry`. The host function of an entry that completes or continues a
/// call is the function of the call's `Start`, which `entry` does not hold.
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
        E::End(params) => (None, None, params.response.as_ref().and_then(value)),
        E::Cancelled(params) => (None, None, params.partial.as_ref().and_then(value)),
        E::HostStreamFrame(params) => (None, None, value(&params.payload)),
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

/// The entries of one oplog page of an operand, before the invocations of their calls are
/// resolved.
#[derive(Default)]
struct OperandEntries {
    anchors: Anchors,
    /// The host function of each `Start` that is known.
    functions: HashMap<OplogIndex, String>,
    entries: Vec<(DiffEntry, Owner, Option<OplogIndex>)>,
}

impl OperandEntries {
    /// Adds the next entry of the page, in oplog order.
    fn add(&mut self, index: OplogIndex, entry: &PublicOplogEntry) {
        self.anchors.learn(index, entry);
        if let PublicOplogEntry::Start(params) = entry {
            self.functions.insert(index, params.function_name.clone());
        }
        self.entries
            .push((project(index, entry), owner(entry), call_start(entry)));
    }

    /// The entries of the operand: with `invocation`, only the entries of that invocation. It
    /// reads the `Start` of a call that is not on the page, and each anchor that is not on the
    /// page, by its index; `read` returns `None` for an entry below the retained start.
    async fn of(
        self,
        invocation: Option<InvocationId>,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<PublicOplogEntry>>,
    ) -> anyhow::Result<Vec<DiffEntry>> {
        let Self {
            mut anchors,
            mut functions,
            entries,
        } = self;
        let mut matched = Vec::new();
        for (mut entry, owner, start) in entries {
            if let Some(start) = start {
                if !functions.contains_key(&start)
                    && let Some(read) = read(start).await?
                {
                    anchors.learn(start, &read);
                    if let PublicOplogEntry::Start(params) = &read {
                        functions.insert(start, params.function_name.clone());
                    }
                }
                entry.function = functions.get(&start).cloned();
            }
            if let Some(invocation) = invocation {
                let owner = match owner {
                    Owner::Agent => None,
                    Owner::Invocation(id) => Some(id),
                    Owner::Anchor(anchor) => anchors.invocation_of(anchor, &mut read).await?,
                };
                if owner != Some(invocation) {
                    continue;
                }
            }
            matched.push(entry);
        }
        Ok(matched)
    }
}

/// Where the next page of a diff goes on in the oplog of one operand: the start of the oplog page
/// that the previous diff page read, and how many entries of the operand on that oplog page the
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

/// What a diff page read of one operand: its entries on one oplog page, and the cursor of the
/// next oplog page, `None` when the page reached the end of the oplog.
struct OperandPage {
    entries: Vec<DiffEntry>,
    next: Option<OplogCursor>,
}

/// Aligns the entries of both operands that two oplog pages hold, after the positions of
/// `cursor`. An operand whose oplog ends on its page has no entry at the positions after its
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

/// Where the entries of `operand` start: the retained start of an agent's oplog, or the first
/// entry that names the invocation. An entry of an invocation never comes before the first entry
/// that names it, which the oplog query finds.
async fn first_start(
    client: &impl WorkerClient,
    operand: &DiffOperand,
) -> anyhow::Result<PageStart> {
    let Some(invocation) = operand.invocation else {
        return Ok(PageStart::RetainedStart);
    };
    let page = client
        .get_oplog(
            &operand.environment_id.0,
            &operand.agent_id.0,
            None,
            1,
            None,
            Some(&invocation_query(invocation)),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .map_service_error()?;
    let first = page.entries.first().map(|entry| match entry {
        PublicOplogPageEntry::Included(entry) => entry.oplog_index,
        PublicOplogPageEntry::Omitted(omitted) => omitted.oplog_index,
    });
    match (first, page.next) {
        (Some(index), _) => Ok(PageStart::From(index)),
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

/// Reads the entries of `operand` on the oplog page at `start`.
async fn read_operand(
    client: &impl WorkerClient,
    operand: &DiffOperand,
    start: &PageStart,
    count: u64,
) -> anyhow::Result<OperandPage> {
    let mut entries = OperandEntries::default();
    let next = read_page(
        client,
        &operand.environment_id,
        &operand.agent_id,
        start,
        None,
        count,
        |index, entry| entries.add(index, entry),
    )
    .await?;
    let entries = entries
        .of(operand.invocation, async |index| {
            read_entry(client, &operand.environment_id, &operand.agent_id, index).await
        })
        .await?;
    Ok(OperandPage { entries, next })
}

/// Reads one page of the diff of `a` and `b`, after `cursor`: one oplog page of at most `count`
/// entries of each operand. It reads both operands on every page.
pub async fn read_diff_page(
    client: &impl WorkerClient,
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
                start: first_start(client, a).await?,
                skip: 0,
            },
            b: OperandPosition {
                start: first_start(client, b).await?,
                skip: 0,
            },
        },
    };
    let a_page = read_operand(client, a, &cursor.a.start, count).await?;
    let b_page = read_operand(client, b, &cursor.b.start, count).await?;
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

    fn entry(
        index: u64,
        kind: &str,
        function: &str,
        request: Option<&str>,
        result: Option<&str>,
    ) -> DiffEntry {
        DiffEntry {
            oplog_index: at(index),
            kind: kind.to_string(),
            function: Some(function.to_string()),
            request: request.map(text_value),
            result: result.map(|result| DiffResult::Value(text_value(result))),
        }
    }

    /// The diff entries of `page` for `invocation`, reading the entries outside the page from
    /// `oplog`. Returns the entries and the indexes that it read.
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

    /// An `End` has the host function of its call, from the `Start` on the page or read by its
    /// index, and two entries are the same when their kind, host function, request and result
    /// are, whatever their indexes, timestamps and invocations.
    #[test]
    async fn entries_compare_by_kind_function_request_and_result() {
        let (first, reads) = entries_of(
            None,
            vec![
                started(4, 0xa, "input"),
                start(5, "http::client::send", "GET /a", Some(4)),
                end(6, 5, "200"),
                end(7, 2, "late"),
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

        assert_eq!(reads, vec![at(2)]);
        assert_eq!(
            first[1..],
            [
                entry(5, "Start", "http::client::send", Some("GET /a"), None),
                entry(6, "End", "http::client::send", None, Some("200")),
                entry(
                    7,
                    "End",
                    "golem::api::get_promise_result",
                    None,
                    Some("late")
                ),
            ]
        );
        assert_eq!(first[0].function.as_deref(), Some("run"));
        assert!(
            first[0].same(&second[0]),
            "two starts of one method with one input"
        );
        assert!(first[1].same(&second[1]), "two calls with one request");
        assert!(!first[2].same(&second[2]), "two results of one call");
    }

    /// The entries of an invocation are its own steps, its calls and the entries that complete
    /// them, also when their `Start` is outside the page; the entries of an overlapping
    /// invocation and of the agent are not.
    #[test]
    async fn the_entries_of_an_invocation_are_its_steps_calls_and_their_ends() {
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
            entries
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            vec![at(10), at(12), at(16)]
        );
        assert_eq!(
            entries[0].function.as_deref(),
            Some("golem::rpc::wasm-rpc::invoke_and_await")
        );
        assert_eq!(reads, vec![at(3), at(2)]);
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
