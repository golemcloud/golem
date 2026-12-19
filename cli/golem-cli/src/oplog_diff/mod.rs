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
//! A diff aligns its operands in one of two ways ([`DiffAlignment`]), and positions count the
//! items of that alignment. Aligned by call (the default), an item is a host call, or one other
//! oplog entry, such as an invocation step. A call is one item: its `Start` with the request, and
//! the `End` or `Cancelled` that ends it with the result. The completion hints of a call fold
//! into it and do not count. The frames of the request body of an HTTP `send` fold into its
//! item as its request body ([`RequestBody`]): the bytes merged by offset, the trailers and the
//! terminal frame, whatever the worker cut the bytes into and in whatever order it recorded the
//! frames. The diff compares a body only when the oplog shows it complete: the result of the send
//! says that its recording was complete at the `End`, so every frame lies between the `Start` and
//! the `End`, and those frames hold the terminal frame and every byte, and the bytes after the
//! last full block of SHA-256 come from at most 16 frames. A body whose recording
//! finished after the `End`, and the body of a send that failed, are not compared. A page lists the common positions whose body it did
//! not compare in [`DiffPage::not_compared`]. Items are in the order of their first entry,
//! the `Start` of a call. This alignment answers which operation first had another request or
//! result: the worker records the delivery of a completion and the ends of concurrent calls in an
//! order that the guest does not decide, so two runs that did the same can have their entries in
//! another order. It does not show that the guest saw the same execution: replay keeps the order
//! in which the results of calls were delivered, and a guest that waits for the first result can
//! take another branch, but two runs whose deliveries came in another order have no pair.
//!
//! Aligned by entry (D17), each oplog entry is an item, in oplog order, also an `End` or
//! `Cancelled` with the result of its call, the delivery or discard of a completion, and a frame
//! of a request body with its payload. Such an entry names its call by the distance in items
//! back to the `Start` of the call, so the deliveries of two calls in another order differ, while
//! the same call at other indexes in two runs does not. In an invocation diff the distance counts
//! only the items of the invocation, so the entries of other invocations and of the agent between
//! the `Start` and the entry do not count. In an agent diff every entry is an item, so the
//! distance is the one in oplog indexes. In an invocation diff, the cursor keeps the item numbers
//! of at most [`MAX_NUMBERED_CALLS`] calls of each operand whose entries can still come
//! ([`CallNumbers`]); an entry of a call that left names no call, its call differs from no other call, and a page lists
//! its position in [`DiffPage::not_compared`] when it is in the common part. This alignment
//! answers where the recorded histories first differ. It also reports orders that differ only in
//! recording, such as an `End` before or after the delivery of another call's completion, so two
//! runs that did the same can part. A page aligned by entry needs no look-ahead.
//!
//! A diff is a view over oplog pages (D21). The items of an agent are the items of its retained
//! oplog. The items of an invocation are the items that the timeline attributes to it
//! ([`crate::timeline`]). Two items are the same when their kind, host function, request and
//! result are the same; their oplog indexes, timestamps and IDs do not count, so that two runs of
//! one method, or an agent and its fork, compare equal where they did the same. The result of an
//! HTTP `send` leaves out `recording_complete_at_end`: the worker sets it by timing, and the guest
//! does not see it. The entries of each map in a request or result are in the order of their
//! keys, because the worker records them in the order of a hash map; the values of one key keep
//! their order.
//!
//! One page of a diff reads one oplog page of each operand, and aligns the items of both operands
//! that start on the two pages. Aligned by call, when a call on a page is open at the end of the
//! page, the diff page reads one more oplog page of the operand to find its end. While the end is not found, the
//! alignment stops at the open call, and the next page goes on looking where this one stopped,
//! so each page reads a bounded number of oplog pages of each operand. It also reads again, one
//! entry each, the data frames of the request body of an open send that wait for the bytes
//! before them, at most 16, and the data frames that hold its bytes after the last full block of
//! SHA-256, at most 16, for each operand. Before it reads again a frame that it has no cursor
//! for, it reads the frame once by its index, so that the scan for its component revision gives
//! a cursor. Until the diff finds the
//! first entry of an invocation, a page also searches the oplog of its agent for the invocation
//! ID: at most twice on the first page, and once on a later page. The diff of an invocation also
//! reads, one by one, the owners of a call that are not on its oplog page, up the chain to the
//! start of the invocation, as the timeline does. These reads are not bounded by the page size:
//! they grow with the depth of the chain. A page reads the start of an item by its index too,
//! when it has no cursor there. The worker scans the oplog for the component revision of each
//! entry that a page reads by its index, within one scan budget for each operand on each page;
//! when the budget ends, the page stops, and the cursor keeps where the scan goes on and what the
//! page found about the owners of the items that the next page reads again. The cursor holds
//! where the next item of each operand starts, as an oplog cursor with the component revision
//! there when the page found it, so that the size of the next page does not matter, and
//! the alignment and the invocation of each operand, so that a cursor goes on only with the
//! alignment and the invocations that made it. It holds the
//! fingerprint of the agent of each operand, from the `Create` entry that the first page reads,
//! and every read of a page expects that incarnation, so a cursor fails as not found after an
//! agent was deleted and created again. It also holds the last index of an operand whose oplog
//! ended, on a page or in the look-ahead, so that an operand that ended stays ended. While the look-ahead for an open call goes on, the
//! cursor also holds what the diff read of the call before the look-ahead: the state of its
//! request body, a resumable SHA-256 of the full blocks of the bytes, the digests of the
//! trailers and the terminal frame, and where the data frames lie that hold the bytes after the
//! last full block and that wait for the bytes before them. It holds no byte of the body. The
//! next page reads the `Start` of the call and those frames again, one entry each, and no entry
//! between them, apart from the reads by index that find the component revisions of the frames. Each page reads both operands, so a page needs
//! `oplog : read` on both.

use crate::timeline::{
    AnchorLink, Anchors, EntryScan, Owner, PageStart, ScannedEntry, anchors_from_text,
    anchors_to_text, call_start, operation, owner, read_entry, read_page, read_scanned_entry,
};
use anyhow::bail;
use golem_client::api::WorkerClient;
use golem_common::model::AgentFingerprint;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{
    HostStreamKind, OplogCursor, OplogIndex, OplogRevisionScan, OplogScanAllowance,
    PublicAgentInvocationResult, PublicOplogEntry, PublicOplogEntryAttribution,
    PublicOplogEntryRead,
};
use golem_common::model::{AgentId, InvocationId};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::str::FromStr;
use uuid::Uuid;

/// One operand of a diff: an agent, or one of its invocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffOperand {
    pub environment_id: EnvironmentId,
    pub agent_id: AgentId,
    pub invocation: Option<InvocationId>,
}

/// An operand in the incarnation of its agent whose `Create` entry the first page of the diff
/// read. Every read of the operand expects that incarnation, so a read of an agent that was
/// deleted and created again since fails as not found.
struct Incarnation<'a> {
    operand: &'a DiffOperand,
    fingerprint: Uuid,
}

impl Deref for Incarnation<'_> {
    type Target = DiffOperand;

    fn deref(&self) -> &DiffOperand {
        self.operand
    }
}

/// How a diff aligns its operands, and so what `common` and `position` count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "camelCase")]
pub enum DiffAlignment {
    /// Each oplog entry is an item, in oplog order, also the entries that end or continue a
    /// call.
    Entry,
    /// A host call, from its `Start` to the entry that ends it, is one item.
    #[default]
    Call,
}

impl Display for DiffAlignment {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DiffAlignment::Entry => "entry",
            DiffAlignment::Call => "call",
        })
    }
}

/// One page of a diff.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffPage {
    /// How the diff aligns the operands.
    pub alignment: DiffAlignment,
    /// The length of the common part: the number of positions, from the start, at which both
    /// operands have the same item. While the page has no pairs and has a cursor, the common
    /// part can go on after the page.
    pub common: u64,
    /// The pairs of the page, from the first position at which the operands part.
    pub pairs: Vec<DiffPair>,
    /// The positions of the common part on this page at which the diff did not compare all of
    /// an item, so that the common part does not hide them.
    pub not_compared: Vec<NotCompared>,
    /// The cursor of the next page, when an operand has items after this page or the page is
    /// incomplete.
    pub cursor: Option<DiffCursor>,
    /// The scan budget of the page ended before the page found where an operand starts or the
    /// invocation of each of its items. The page ends before the first such item, and the cursor
    /// continues the scan where it stopped. Such a page can have no pairs.
    pub incomplete: bool,
}

/// A position of the common part at which the diff did not compare all of the items: the
/// request body of a send that the diff could not compare, or, aligned by entry, the call of an
/// entry whose call the diff no longer numbers.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotCompared {
    pub position: u64,
    /// The oplog index of the item of the first operand.
    pub a: OplogIndex,
    /// The oplog index of the item of the second operand.
    pub b: OplogIndex,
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
    /// The type of the oplog entry, as the `type` field of the oplog entry spells it. Aligned by
    /// call, the kind of a call is the kind of the entry that ends it, or `Start` while it is open.
    pub kind: String,
    /// The host function of a call, or the operation of an invocation step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// The request of a host call, the input of an invocation, or, aligned by entry, the payload
    /// of a frame of a request body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<TypedSchemaValue>,
    /// The result of a host call or of an invocation, the error of a failure, or what a recorded
    /// read or log line holds. Aligned by entry, an `End` or `Cancelled` holds the result of its
    /// call. The result of an HTTP `send` leaves out `recording_complete_at_end`, which the
    /// worker sets by timing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<DiffResult>,
    /// Aligned by call, the request body of an HTTP `send`, from the frames under its `Start`
    /// before its `End`. The diff compares it only when the oplog shows it complete: the result
    /// of the send says that its recording was complete at the `End`, and those frames hold its
    /// terminal frame and every byte. The result of a send that failed does not say so. The
    /// output shows its length and digests, or that the diff did not compare it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_body: Option<RequestBody>,
    /// Aligned by entry, the call of an entry that ends or continues a call, such as an `End` or
    /// the delivery of a completion: the distance in items back to the `Start` of the call. In an
    /// invocation diff it counts only the items of the invocation, so the entries of other
    /// invocations and of the agent between the `Start` and the entry do not count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_offset: Option<u64>,
    /// Aligned by entry, `false` for an entry that ends or continues a call that the diff no
    /// longer knows the position of: its `startOffset` is absent, and its call differs from no
    /// other call.
    #[serde(skip_serializing_if = "is_true")]
    pub call_compared: bool,
}

fn is_true(value: &bool) -> bool {
    *value
}

impl DiffEntry {
    /// Whether the two items have the same kind, host function, request, result, request body
    /// and call.
    pub fn same(&self, other: &DiffEntry) -> bool {
        (&self.kind, &self.function, &self.request, &self.result)
            == (&other.kind, &other.function, &other.request, &other.result)
            && !self.call_differs(other)
            && !self.request_body_differs(other)
    }

    /// Whether the diff compared all of the item: not when it holds a request body that the diff
    /// could not compare, or names a call whose position the diff no longer knows.
    pub fn compared(&self) -> bool {
        self.call_compared && self.request_body.as_ref().is_none_or(RequestBody::compared)
    }

    /// Whether the two items name other calls: a call that the diff does not compare differs
    /// from no other call.
    pub fn call_differs(&self, other: &DiffEntry) -> bool {
        self.call_compared && other.call_compared && self.start_offset != other.start_offset
    }

    /// Whether the request bodies of the two items differ: a body that the diff does not
    /// compare differs from no other body.
    pub fn request_body_differs(&self, other: &DiffEntry) -> bool {
        match (&self.request_body, &other.request_body) {
            (Some(a), _) | (_, Some(a)) if !a.compared() => false,
            (a, b) => a != b,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum DiffResult {
    Value(TypedSchemaValue),
    Invocation(PublicAgentInvocationResult),
    Text(String),
}

/// The item of `entry`. Aligned by entry, an entry that ends or continues a call holds the
/// distance in oplog indexes back to the `Start` of its call in `start_offset` until [`align`]
/// replaces it with the distance in items ([`number_calls`]).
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
        E::End(params) => (None, None, params.response.clone().map(send_result)),
        E::Cancelled(params) => (None, None, params.partial.clone().map(send_result)),
        E::HostStreamFrame(params) => (None, Some(params.payload.clone()), None),
        _ => (None, None, None),
    };
    DiffEntry {
        oplog_index: index,
        end_index: None,
        kind: entry.entry_type().to_string(),
        function,
        request: request.map(with_sorted_maps),
        result: result.map(result_with_sorted_maps),
        request_body: None,
        start_offset: call_start(entry).map(|start| index.as_u64().saturating_sub(start.as_u64())),
        call_compared: true,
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
    let Ok(position) = items.binary_search_by_key(&start, |item| item.oplog_index) else {
        return;
    };
    let item = &mut items[position];
    let result = match entry {
        PublicOplogEntry::End(params) => &params.response,
        PublicOplogEntry::Cancelled(params) => &params.partial,
        // A frame counts while the call is open. A frame after the end does not count: the
        // diff compares a body only when every frame of it came before the end.
        PublicOplogEntry::HostStreamFrame(params)
            if params.kind == HostStreamKind::P3HttpRequestBody && open(item) =>
        {
            item.request_body
                .get_or_insert_default()
                .add(index, &params.payload);
            return;
        }
        _ => return,
    };
    if item.kind == "Start" {
        item.kind = entry.entry_type().to_string();
        item.end_index = Some(index);
        let complete = result.as_ref().and_then(recording_complete);
        // A send that failed has no `recording_complete_at_end`, and the worker can append the
        // frames of its body after its `End`, so the diff does not compare its body.
        if item.function.as_deref() == Some(SEND) {
            item.request_body.get_or_insert_default();
        }
        if let Some(body) = &mut item.request_body {
            body.finish(complete);
        }
        item.result = result.clone().map(|result| match item.function.as_deref() {
            Some(SEND) => DiffResult::Value(with_sorted_maps(without_recording_progress(result))),
            _ => DiffResult::Value(with_sorted_maps(result)),
        });
    }
}

/// The `recording_complete_at_end` flag of the result of a send that recorded its request body.
fn recording_complete(result: &TypedSchemaValue) -> Option<bool> {
    let (_, case, field) = recording_progress(result.graph())?;
    if let SchemaValue::Record { fields } = result.value()
        && let [SchemaValue::Variant(variant)] = fields.as_slice()
        && variant.case as usize == case
        && let Some(payload) = &variant.payload
        && let SchemaValue::Record { fields } = payload.as_ref()
        && let Some(SchemaValue::Bool(complete)) = fields.get(field)
    {
        Some(*complete)
    } else {
        None
    }
}

/// `result` with the entries of each map in the order of their keys, as
/// [`with_sorted_maps`] gives them.
fn result_with_sorted_maps(result: DiffResult) -> DiffResult {
    use golem_common::model::oplog::{PublicAgentInvocationResult as R, PublicExternalToolResult};
    match result {
        DiffResult::Value(value) => DiffResult::Value(with_sorted_maps(value)),
        DiffResult::Invocation(mut result) => {
            match &mut result {
                R::AgentInitialization(params) | R::AgentMethod(params) => {
                    params.output = with_sorted_maps(params.output.clone());
                }
                R::ExternalTool(params) => {
                    if let PublicExternalToolResult::Success(success) = &mut params.result
                        && let Some(value) = &mut success.result
                    {
                        **value = with_sorted_maps((**value).clone());
                    }
                }
                _ => {}
            }
            DiffResult::Invocation(result)
        }
        DiffResult::Text(text) => DiffResult::Text(text),
    }
}

/// `value` with the entries of each map, at any depth, in the order of the canonical JSON of
/// their keys. A map value holds its entries in the order the worker read them from a hash
/// map, so two runs that saw the same map can record its entries in different orders. The sort
/// is stable, so entries with equal keys keep their order.
fn with_sorted_maps(value: TypedSchemaValue) -> TypedSchemaValue {
    let (graph, mut value) = value.into_parts();
    sort_maps(&mut value);
    TypedSchemaValue::new(graph, value)
}

fn sort_maps(value: &mut SchemaValue) {
    use golem_common::schema::schema_value::ResultValuePayload as R;
    match value {
        SchemaValue::Record { fields: values }
        | SchemaValue::Tuple { elements: values }
        | SchemaValue::List { elements: values }
        | SchemaValue::FixedList { elements: values } => values.iter_mut().for_each(sort_maps),
        SchemaValue::Map { entries } => {
            for (key, value) in entries.iter_mut() {
                sort_maps(key);
                sort_maps(value);
            }
            entries.sort_by_cached_key(|(key, _)| serde_json::to_string(key).unwrap_or_default());
        }
        SchemaValue::Option { inner: Some(value) }
        | SchemaValue::Result(R::Ok { value: Some(value) } | R::Err { value: Some(value) }) => {
            sort_maps(value)
        }
        SchemaValue::Variant(variant) => {
            if let Some(value) = &mut variant.payload {
                sort_maps(value)
            }
        }
        SchemaValue::Union(union) => sort_maps(&mut union.body),
        _ => {}
    }
}

/// The host function of an HTTP request.
const SEND: &str = "http::client::send";

/// The result of an entry that ends a call, as its own item: the item does not hold the host
/// function of its call, so the result of any call leaves out `recording_complete_at_end` where
/// it has the shape of the result of a send.
fn send_result(result: TypedSchemaValue) -> DiffResult {
    DiffResult::Value(without_recording_progress(result))
}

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
struct OperandEntries {
    alignment: DiffAlignment,
    anchors: Anchors,
    items: Vec<DiffEntry>,
    owners: Vec<Owner>,
}

impl OperandEntries {
    /// The entries of a page that knows the anchors that its cursor `carried`.
    fn new(alignment: DiffAlignment, carried: &BTreeMap<OplogIndex, AnchorLink>) -> Self {
        Self {
            alignment,
            anchors: Anchors::carrying(carried),
            items: Vec::new(),
            owners: Vec::new(),
        }
    }

    /// Adds the next entry of the page, in oplog order. Aligned by entry, each entry is an item;
    /// aligned by call, an entry that ends or continues a call folds into the item of the call.
    fn add(
        &mut self,
        index: OplogIndex,
        attribution: &PublicOplogEntryAttribution,
        entry: &PublicOplogEntry,
    ) {
        self.anchors.learn(index, entry);
        match (self.alignment, call_start(entry)) {
            (DiffAlignment::Call, Some(start)) => fold(&mut self.items, start, index, entry),
            _ => {
                self.items.push(project(index, entry));
                self.owners.push(owner(attribution, entry));
            }
        }
    }

    /// The items of the operand: with `invocation`, only the items of that invocation. It reads
    /// each anchor that is not known by its index; `read` gives the link of the anchor, or `None` when the scan budget of the page
    /// ended before the read found the entry. Then the items end before the first item whose
    /// invocation is not known.
    async fn of(
        self,
        invocation: Option<InvocationId>,
        mut read: impl AsyncFnMut(OplogIndex) -> anyhow::Result<Option<AnchorLink>>,
    ) -> anyhow::Result<OperandItems> {
        let Self {
            mut anchors,
            items,
            owners,
            ..
        } = self;
        let Some(invocation) = invocation else {
            return Ok(OperandItems {
                items,
                stop: None,
                anchors: CarriedAnchors::default(),
            });
        };
        let anchored = items
            .iter()
            .zip(&owners)
            .filter_map(|(item, owner)| match owner {
                Owner::Anchor(anchor) => Some((item.oplog_index, *anchor)),
                _ => None,
            })
            .collect();
        let mut matched = Vec::new();
        let mut stop = None;
        for (item, owner) in items.into_iter().zip(owners) {
            let owner = match owner {
                Owner::Agent => None,
                Owner::Invocation(id) => Some(id),
                Owner::Anchor(anchor) => match anchors.invocation_of(anchor, &mut read).await? {
                    Some(owner) => owner,
                    None => {
                        stop = Some(item.oplog_index);
                        break;
                    }
                },
            };
            if owner == Some(invocation) {
                matched.push(item);
            }
        }
        Ok(OperandItems {
            items: matched,
            stop,
            anchors: CarriedAnchors::Read { anchors, anchored },
        })
    }
}

/// The items of one oplog page of an operand, after the invocations of their calls are
/// resolved.
struct OperandItems {
    items: Vec<DiffEntry>,
    /// The first item whose invocation the scan budget of the page did not reach.
    stop: Option<OplogIndex>,
    anchors: CarriedAnchors,
}

/// What a page knows about the anchors of the items of an operand that a later page reads again.
enum CarriedAnchors {
    /// The page did not resolve the items: it keeps the anchors that its cursor carried.
    Kept(BTreeMap<OplogIndex, AnchorLink>),
    /// The page resolved the items: the anchors that it knows, and the anchor of each item
    /// whose owner is an anchor, by the index of the item.
    Read {
        anchors: Anchors,
        anchored: Vec<(OplogIndex, OplogIndex)>,
    },
}

impl Default for CarriedAnchors {
    fn default() -> Self {
        Self::Kept(BTreeMap::new())
    }
}

impl CarriedAnchors {
    /// What a later page needs to know about the anchors of the items from `from`, or of every
    /// item without `from`.
    fn from(self, from: Option<OplogIndex>) -> BTreeMap<OplogIndex, AnchorLink> {
        match self {
            Self::Kept(anchors) => anchors,
            Self::Read { anchors, anchored } => anchored
                .into_iter()
                .filter(|(item, _)| from.is_none_or(|from| *item >= from))
                .filter_map(|(_, anchor)| anchors.carried(anchor).map(|link| (anchor, link)))
                .collect(),
        }
    }
}

/// The state of the scans of a diff for the component revisions of the entries of one operand
/// that it reads by index: where the scan continues, and what the pages found about the anchors
/// of the items that a later page reads again. A page reads such an entry for the owner of an
/// item that is not on its oplog page, and at an index where an item starts without a cursor.
#[derive(Debug, Clone, Default, PartialEq)]
struct OperandScan {
    point: Option<OplogRevisionScan>,
    anchors: BTreeMap<OplogIndex, AnchorLink>,
}

impl OperandScan {
    /// The text of the scan in a cursor: `<point>.<anchors>`, with `n` for no point and for no
    /// anchors.
    fn to_cursor(&self) -> String {
        let point = self
            .point
            .map_or("n".to_string(), |point| point.to_string());
        let anchors = match self.anchors.is_empty() {
            true => "n".to_string(),
            false => anchors_to_text(&self.anchors),
        };
        format!("{point}.{anchors}")
    }

    /// The scan of the text of [`Self::to_cursor`].
    fn from_cursor(point: &str, anchors: &str) -> Option<Self> {
        Some(Self {
            point: match point {
                "n" => None,
                point => Some(point.parse().ok()?),
            },
            anchors: match anchors {
                "n" => BTreeMap::new(),
                anchors => {
                    Some(anchors_from_text(anchors).ok()?).filter(|anchors| !anchors.is_empty())?
                }
            },
        })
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
        /// What the diff read of the open call at `start` before `scanned`.
        progress: CallProgress,
        /// The last index of the oplog when the diff reached its end. The entries after it do
        /// not count, so that an operand that ended stays ended.
        end: Option<OplogIndex>,
    },
}

/// What a diff read of an open call before where its look-ahead goes on: its request body. A
/// page that starts at the call reads its `Start` again, and takes the body instead of the
/// entries between the `Start` and the look-ahead, so the call keeps every frame of its body.
#[derive(Debug, Clone, Default, PartialEq)]
struct CallProgress {
    body: Option<Box<RequestBody>>,
}

impl CallProgress {
    fn of(item: &DiffEntry) -> Self {
        Self {
            body: item.request_body.clone().map(Box::new),
        }
    }
}

/// The cursor of a diff page. It reads `<alignment>.<a fingerprint>.<b fingerprint>.<a
/// invocation>.<b invocation>.<position>.<common>.<a>.<b>.<a calls>.<b calls>.<a scan>.<b scan>`,
/// where each fingerprint is the one of the agent of the operand at the first page, each
/// invocation is the invocation ID of the operand, or `n` for an agent, each operand is `<start>.<scanned>.<end>`, with
/// `n` for an absent part, the calls of each operand are its [`CallNumbers`], and the scan of
/// each operand is its [`OperandScan`]. A `scanned` part with the request body of its call reads
/// `c<cursor>~<body>`.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffCursor {
    /// How the diff aligns the operands: a cursor goes on only with the same alignment.
    alignment: DiffAlignment,
    /// The fingerprints of the agents of the operands at the first page: a cursor goes on only
    /// with the same incarnations.
    a_fingerprint: Uuid,
    b_fingerprint: Uuid,
    /// The invocations of the operands, or `None` for an agent: a cursor goes on only with the
    /// same invocations.
    a_invocation: Option<InvocationId>,
    b_invocation: Option<InvocationId>,
    /// The positions that the diff aligned so far.
    position: u64,
    common: u64,
    a: OperandPosition,
    b: OperandPosition,
    /// Aligned by entry, the item numbers of the calls of each operand whose entries can still
    /// come.
    a_calls: CallNumbers,
    b_calls: CallNumbers,
    /// The scans of each operand for the component revisions of the entries that the diff reads
    /// by index.
    a_scan: OperandScan,
    b_scan: OperandScan,
}

/// The most calls whose item numbers a diff aligned by entry keeps for each operand.
const MAX_NUMBERED_CALLS: usize = 64;

/// Aligned by entry, the calls of an operand whose entries can still come, each as the index of
/// its `Start` and the number of the item of the `Start`, in the order of their `Start`s. A call
/// leaves at the delivery or discard of its completion, and the oldest call leaves when a call
/// after the last [`MAX_NUMBERED_CALLS`] starts. A cursor reads them as `<start>:<item>`,
/// separated by `,`, or `n` for none.
#[derive(Debug, Clone, Default, PartialEq)]
struct CallNumbers(Vec<(OplogIndex, u64)>);

impl CallNumbers {
    fn start(&mut self, start: OplogIndex, item: u64) {
        if self.0.len() == MAX_NUMBERED_CALLS {
            self.0.remove(0);
        }
        self.0.push((start, item));
    }

    fn leave(&mut self, start: OplogIndex) {
        self.0.retain(|(call, _)| *call != start);
    }

    fn item_of(&self, start: OplogIndex) -> Option<u64> {
        self.0
            .iter()
            .find(|(call, _)| *call == start)
            .map(|(_, item)| *item)
    }

    fn to_cursor(&self) -> String {
        if self.0.is_empty() {
            return "n".to_string();
        }
        self.0
            .iter()
            .map(|(start, item)| format!("{start}:{item}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// The calls that [`CallNumbers::to_cursor`] wrote, when `value` is one whose items come
    /// before `position`.
    fn from_cursor(value: &str, position: u64) -> Option<Self> {
        if value == "n" {
            return Some(Self::default());
        }
        let calls = value
            .split(',')
            .map(|call| {
                let (start, item) = call.split_once(':')?;
                Some((
                    OplogIndex::from_u64(start.parse().ok()?),
                    item.parse::<u64>().ok()?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let ordered = calls
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 < pair[1].1);
        (calls.len() <= MAX_NUMBERED_CALLS
            && ordered
            && calls.iter().all(|(_, item)| (1..=position).contains(item)))
        .then_some(Self(calls))
    }
}

/// Aligned by entry, names the call of each of `items`, the items of an invocation from item
/// number `first`, by the distance in items back to the `Start` of the call, with the calls of
/// `calls`, and updates `calls`. An entry of a call that is not in `calls` names no call.
fn number_calls(items: &mut [DiffEntry], calls: &mut CallNumbers, first: u64) {
    for (at, item) in items.iter_mut().enumerate() {
        let number = first + at as u64;
        let Some(offset) = item.start_offset else {
            if item.kind == "Start" {
                calls.start(item.oplog_index, number);
            }
            continue;
        };
        let start = OplogIndex::from_u64(item.oplog_index.as_u64() - offset);
        match calls.item_of(start) {
            Some(start_number) => item.start_offset = Some(number - start_number),
            None => {
                item.start_offset = None;
                item.call_compared = false;
            }
        }
        if matches!(
            item.kind.as_str(),
            "CompletionDelivered" | "CompletionDiscarded"
        ) {
            calls.leave(start);
        }
    }
}

/// The parser of `--cursor`. Its error does not repeat the cursor, as clap does for a value that
/// it refuses: a cursor is long and names where the frames of a request body lie.
#[derive(Clone)]
pub struct DiffCursorParser;

impl clap::builder::TypedValueParser for DiffCursorParser {
    type Value = Box<DiffCursor>;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        _arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        value
            .to_str()
            .ok_or_else(|| DiffCursor::from_str("").unwrap_err())
            .and_then(DiffCursor::from_str)
            .map(Box::new)
            .map_err(|error| {
                clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    format!("{error}\n"),
                )
                .with_cmd(cmd)
            })
    }
}

impl Display for DiffCursor {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let operand = |position: &OperandPosition| match position {
            OperandPosition::Seeking(cursor) => format!("s{cursor}.n.n"),
            OperandPosition::At {
                start,
                scanned,
                progress,
                end,
            } => {
                let start = match start {
                    PageStart::Cursor(cursor) => format!("c{cursor}"),
                    PageStart::From(index) => format!("f{index}"),
                    PageStart::RetainedStart => "r".to_string(),
                };
                let scanned = match (scanned, &progress.body) {
                    (None, _) => "n".to_string(),
                    (Some(cursor), None) => format!("c{cursor}"),
                    (Some(cursor), Some(body)) => format!("c{cursor}~{}", body.to_cursor()),
                };
                let end = end.map_or("n".to_string(), |end| end.to_string());
                format!("{start}.{scanned}.{end}")
            }
        };
        let invocation = |invocation: &Option<InvocationId>| {
            invocation.map_or("n".to_string(), |invocation| invocation.0.to_string())
        };
        write!(
            f,
            "{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}",
            self.alignment,
            self.a_fingerprint,
            self.b_fingerprint,
            invocation(&self.a_invocation),
            invocation(&self.b_invocation),
            self.position,
            self.common,
            operand(&self.a),
            operand(&self.b),
            self.a_calls.to_cursor(),
            self.b_calls.to_cursor(),
            self.a_scan.to_cursor(),
            self.b_scan.to_cursor()
        )
    }
}

impl FromStr for DiffCursor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // A cursor is long and names where the frames of a request body lie, so the error does
        // not repeat it.
        let invalid = || "Invalid diff cursor: it is not a cursor that a diff printed".to_string();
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
            let (scanned, progress) = match scanned {
                "n" => (None, CallProgress::default()),
                scanned => {
                    let (scanned, body) = match scanned.split_once('~') {
                        Some((scanned, body)) => (
                            scanned,
                            Some(Box::new(
                                RequestBody::from_cursor(body).ok_or_else(invalid)?,
                            )),
                        ),
                        None => (scanned, None),
                    };
                    let scanned = cursor(scanned.strip_prefix('c').ok_or_else(invalid)?)?;
                    (Some(scanned), CallProgress { body })
                }
            };
            let end = match end {
                "n" => None,
                end => Some(OplogIndex::from_u64(number(end)?)),
            };
            Ok(OperandPosition::At {
                start,
                scanned,
                progress,
                end,
            })
        };
        let [
            alignment,
            a_fingerprint,
            b_fingerprint,
            a_invocation,
            b_invocation,
            position,
            common,
            a_start,
            a_scanned,
            a_end,
            b_start,
            b_scanned,
            b_end,
            a_calls,
            b_calls,
            a_point,
            a_anchors,
            b_point,
            b_anchors,
        ] = value.split('.').collect::<Vec<_>>()[..]
        else {
            return Err(invalid());
        };
        let alignment = match alignment {
            "entry" => DiffAlignment::Entry,
            "call" => DiffAlignment::Call,
            _ => return Err(invalid()),
        };
        let position = number(position)?;
        let calls = |calls: &str| CallNumbers::from_cursor(calls, position).ok_or_else(invalid);
        let fingerprint = |part: &str| Uuid::try_parse(part).map_err(|_| invalid());
        let invocation = |part: &str| match part {
            "n" => Ok(None),
            part => fingerprint(part).map(|id| Some(InvocationId(id))),
        };
        let cursor = DiffCursor {
            alignment,
            a_fingerprint: fingerprint(a_fingerprint)?,
            b_fingerprint: fingerprint(b_fingerprint)?,
            a_invocation: invocation(a_invocation)?,
            b_invocation: invocation(b_invocation)?,
            position,
            common: number(common)?,
            a: operand(a_start, a_scanned, a_end)?,
            b: operand(b_start, b_scanned, b_end)?,
            a_calls: calls(a_calls)?,
            b_calls: calls(b_calls)?,
            a_scan: OperandScan::from_cursor(a_point, a_anchors).ok_or_else(invalid)?,
            b_scan: OperandScan::from_cursor(b_point, b_anchors).ok_or_else(invalid)?,
        };
        if cursor.common > cursor.position {
            return Err(invalid());
        }
        // Aligned by entry, the diff never looks ahead for the end of a call.
        let looks_ahead = |operand: &OperandPosition| {
            matches!(
                operand,
                OperandPosition::At {
                    scanned: Some(_),
                    ..
                }
            )
        };
        if cursor.alignment == DiffAlignment::Entry
            && (looks_ahead(&cursor.a) || looks_ahead(&cursor.b))
        {
            return Err(invalid());
        }
        // Aligned by call, the diff numbers no calls.
        if cursor.alignment == DiffAlignment::Call
            && (cursor.a_calls != CallNumbers::default()
                || cursor.b_calls != CallNumbers::default())
        {
            return Err(invalid());
        }
        Ok(cursor)
    }
}

/// What a diff page read of one operand.
struct OperandPage {
    /// The items that start on the oplog page.
    items: Vec<DiffEntry>,
    /// Whether the items are the items of an invocation, which a diff aligned by entry numbers,
    /// and not every entry of the oplog, whose distance in oplog indexes is the distance in items.
    of_invocation: bool,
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
    /// What the diff read of the first open call before `scanned`.
    progress: CallProgress,
    /// Where the look-ahead that made the first item, an open call, ready started: the look-ahead
    /// that read the end of the call, or the end of the oplog. A page that aligns none of the
    /// items reads that end again from there.
    resolved_from: Option<OplogCursor>,
    /// What the diff read of the first item before `resolved_from`.
    resolved_progress: CallProgress,
    /// The scan budget of the page ended before the page found where the operand starts or the
    /// invocation of each of its items: the items end before the first item whose invocation it
    /// did not find, and `after` is where that item starts.
    stopped: bool,
    /// Where the scan for the component revisions of the entries that the page read by index
    /// continues.
    point: Option<OplogRevisionScan>,
    /// What the page knows about the anchors of its items.
    anchors: CarriedAnchors,
}

impl OperandPage {
    /// Where the operand goes on after the diff aligned `consumed` of its items, and the state of
    /// its scan there.
    fn advance(self, consumed: usize) -> (OperandPosition, OperandScan) {
        let position = match self.items.get(consumed) {
            Some(_) => {
                let (scanned, progress) = if consumed == self.ready {
                    (self.scanned, self.progress)
                } else if consumed == 0 {
                    (self.resolved_from, self.resolved_progress)
                } else {
                    (None, CallProgress::default())
                };
                OperandPosition::At {
                    start: self.starts[consumed].clone(),
                    scanned,
                    progress,
                    end: self.end,
                }
            }
            None => self.after,
        };
        let from = match &position {
            OperandPosition::At { start, .. } => start_index(start),
            OperandPosition::Seeking(_) => None,
        };
        let scan = OperandScan {
            point: self.point,
            anchors: self.anchors.from(from),
        };
        (position, scan)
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
fn align(cursor: DiffCursor, mut a: OperandPage, mut b: OperandPage) -> DiffPage {
    let aligned = match (a.ended, b.ended) {
        (true, true) => a.items.len().max(b.items.len()),
        (true, false) => b.ready,
        (false, true) => a.ready,
        (false, false) => a.ready.min(b.ready),
    };
    let DiffCursor {
        alignment,
        a_fingerprint,
        b_fingerprint,
        a_invocation,
        b_invocation,
        mut position,
        mut common,
        mut a_calls,
        mut b_calls,
        ..
    } = cursor;
    let (a_consumed, b_consumed) = (aligned.min(a.items.len()), aligned.min(b.items.len()));
    // Aligned by call, a send that is still open when the diff aligns it has no `End` in the
    // oplog, so the oplog does not show its request body complete, also before its first frame.
    if alignment == DiffAlignment::Call {
        for (page, consumed) in [(&mut a, a_consumed), (&mut b, b_consumed)] {
            for item in page.items[..consumed].iter_mut().filter(|item| open(item)) {
                if item.function.as_deref() == Some(SEND) {
                    item.request_body.get_or_insert_default().finish(None);
                }
            }
        }
    }
    if alignment == DiffAlignment::Entry {
        for (page, consumed, calls) in [
            (&mut a, a_consumed, &mut a_calls),
            (&mut b, b_consumed, &mut b_calls),
        ] {
            if page.of_invocation {
                number_calls(&mut page.items[..consumed], calls, position + 1);
            }
        }
    }
    let mut pairs = Vec::new();
    let mut not_compared = Vec::new();
    for at in 0..aligned {
        let (a_item, b_item) = (a.items.get(at), b.items.get(at));
        let parted = common < position;
        position += 1;
        match (a_item, b_item) {
            (Some(a_item), Some(b_item)) if !parted && a_item.same(b_item) => {
                common += 1;
                if !a_item.compared() || !b_item.compared() {
                    not_compared.push(NotCompared {
                        position,
                        a: a_item.oplog_index,
                        b: b_item.oplog_index,
                    });
                }
            }
            _ => pairs.push(DiffPair {
                position,
                a: a_item.cloned(),
                b: b_item.cloned(),
            }),
        }
    }
    let done = a.done(a_consumed) && b.done(b_consumed);
    let incomplete = a.stopped || b.stopped;
    let (a_after, a_scan) = a.advance(a_consumed);
    let (b_after, b_scan) = b.advance(b_consumed);
    DiffPage {
        alignment,
        common,
        pairs,
        not_compared,
        incomplete,
        cursor: (!done).then_some(DiffCursor {
            alignment,
            a_fingerprint,
            b_fingerprint,
            a_invocation,
            b_invocation,
            position,
            common,
            a: a_after,
            b: b_after,
            a_calls,
            b_calls,
            a_scan,
            b_scan,
        }),
    }
}

/// An entry of an oplog page: its index, what it is attributed to, and the entry in full.
type PageEntry = (OplogIndex, PublicOplogEntryAttribution, PublicOplogEntry);

/// What a diff reads of the oplog of an operand.
trait OplogReads {
    /// The fingerprint of the agent of `operand`, from the `instance_id` of its `Create` entry.
    async fn fingerprint(&mut self, operand: &DiffOperand) -> anyhow::Result<Uuid>;

    /// One page of at most `count` entries of the oplog of `operand` at `start`, of the oplog
    /// query `query` when it is given, each entry in full, and the cursor of the next page when
    /// the oplog has entries after the page.
    async fn page(
        &mut self,
        operand: &Incarnation<'_>,
        start: &PageStart,
        query: Option<&str>,
        count: u64,
    ) -> anyhow::Result<(Vec<PageEntry>, Option<OplogCursor>)>;

    /// The read of the entry of the oplog of `operand` at `index`, whose scan for the component
    /// revision of the entry continues from `resume` within `allowance`: `None` when the entry is
    /// below the retained start of the oplog.
    async fn entry(
        &mut self,
        operand: &Incarnation<'_>,
        index: OplogIndex,
        resume: Option<&OplogRevisionScan>,
        allowance: Option<OplogScanAllowance>,
    ) -> anyhow::Result<Option<PublicOplogEntryRead>>;
}

/// The oplog reads of a diff through the worker service.
struct ClientReads<'a, C>(&'a C);

impl<C: WorkerClient> OplogReads for ClientReads<'_, C> {
    async fn fingerprint(&mut self, operand: &DiffOperand) -> anyhow::Result<Uuid> {
        // The entry endpoint reads `Create` also after the entries before the retained start
        // of the oplog expired.
        match read_entry(
            self.0,
            &operand.environment_id,
            &operand.agent_id,
            OplogIndex::INITIAL,
            None,
        )
        .await?
        {
            Some(PublicOplogEntry::Create(create)) => Ok(create.instance_id),
            _ => bail!(
                "the oplog of agent {} has no Create entry at index 1",
                operand.agent_id
            ),
        }
    }

    async fn page(
        &mut self,
        operand: &Incarnation<'_>,
        start: &PageStart,
        query: Option<&str>,
        count: u64,
    ) -> anyhow::Result<(Vec<PageEntry>, Option<OplogCursor>)> {
        // The diff makes cursors of its own, at the start of an item, and keeps no query hash in
        // its cursor. The server refuses a cursor whose hash is not the one of the incarnation
        // and of the query, so every page read gets that hash here.
        let start = match start {
            PageStart::Cursor(cursor) => PageStart::Cursor(OplogCursor {
                query_hash: OplogCursor::query_hash(AgentFingerprint(operand.fingerprint), query),
                ..cursor.clone()
            }),
            start => start.clone(),
        };
        let mut entries = Vec::new();
        let next = read_page(
            self.0,
            &operand.environment_id,
            &operand.agent_id,
            &start,
            query,
            count,
            Some(&operand.fingerprint),
            |index, attribution, entry| entries.push((index, attribution.clone(), entry.clone())),
        )
        .await?;
        Ok((entries, next))
    }

    async fn entry(
        &mut self,
        operand: &Incarnation<'_>,
        index: OplogIndex,
        resume: Option<&OplogRevisionScan>,
        allowance: Option<OplogScanAllowance>,
    ) -> anyhow::Result<Option<PublicOplogEntryRead>> {
        read_scanned_entry(
            self.0,
            &operand.environment_id,
            &operand.agent_id,
            index,
            &operand.fingerprint,
            resume,
            allowance,
        )
        .await
    }
}

/// Where the items of `operand` start, from the search for the first entry of its invocation
/// at `search`: the retained start of an agent's oplog, or the first entry that names the
/// invocation. An item of an invocation never comes before the first entry that names it, which
/// the oplog query finds. When the search ends at its scan budget before a match, or matches an
/// entry that only mentions the invocation, it goes on at the next page.
async fn seek(
    reads: &mut impl OplogReads,
    operand: &Incarnation<'_>,
    search: Option<OplogCursor>,
) -> anyhow::Result<OperandPosition> {
    let Some(invocation) = operand.invocation else {
        return Ok(OperandPosition::At {
            start: PageStart::RetainedStart,
            scanned: None,
            progress: CallProgress::default(),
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
        (Some((index, attribution, entry)), next) if matches!(owner(attribution, entry), Owner::Invocation(id) if id == invocation) =>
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
                progress: CallProgress::default(),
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
    page: &[PageEntry],
    next: Option<&OplogCursor>,
) -> HashMap<OplogIndex, PageStart> {
    let unchanged = page
        .iter()
        .all(|(_, _, entry)| sets_revision(entry).is_none());
    let mut revision = match start {
        PageStart::Cursor(cursor) => Some(cursor.current_component_revision),
        _ => next
            .filter(|_| unchanged)
            .map(|next| next.current_component_revision),
    };
    let mut starts = HashMap::new();
    for (position, (index, _, entry)) in page.iter().enumerate() {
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
///
/// It reads the entries that it needs by index within the scan budget of the page, from the
/// point and with the anchors of `scan`: the start of an item at an index, the frames of a
/// request body that wait at an index, and the owners of the items. When the budget ends, the
/// operand stops: before its start, or before the first item whose owner the page did not find.
async fn read_operand(
    reads: &mut impl OplogReads,
    operand: &Incarnation<'_>,
    alignment: DiffAlignment,
    position: OperandPosition,
    scan: &OperandScan,
    count: u64,
) -> anyhow::Result<OperandPage> {
    let of_invocation = operand.invocation.is_some();
    let mut entry_scan = EntryScan::new(scan.point);
    // A page without items: the position goes on at `position`, and the anchors stay.
    let without_items = |position: OperandPosition,
                         end: Option<OplogIndex>,
                         stopped: bool,
                         point: Option<OplogRevisionScan>| OperandPage {
        items: Vec::new(),
        of_invocation,
        starts: Vec::new(),
        ready: 0,
        ended: false,
        after: position,
        end,
        scanned: None,
        progress: CallProgress::default(),
        resolved_from: None,
        resolved_progress: CallProgress::default(),
        stopped,
        point,
        anchors: CarriedAnchors::Kept(scan.anchors.clone()),
    };
    let seeking = |position: OperandPosition| without_items(position, None, false, scan.point);
    let (start, scanned, progress, end) = match position {
        OperandPosition::Seeking(search) => match seek(reads, operand, Some(search)).await? {
            OperandPosition::At {
                start,
                scanned,
                progress,
                end,
            } => (start, scanned, progress, end),
            seeking_on => return Ok(seeking(seeking_on)),
        },
        OperandPosition::At {
            start,
            scanned,
            progress,
            end,
        } => (start, scanned, progress, end),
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
            of_invocation,
            starts: Vec::new(),
            ready: 0,
            ended: true,
            after: OperandPosition::At {
                start,
                scanned: None,
                progress: CallProgress::default(),
                end: Some(end),
            },
            end: Some(end),
            scanned: None,
            progress: CallProgress::default(),
            resolved_from: None,
            resolved_progress: CallProgress::default(),
            stopped: false,
            point: scan.point,
            anchors: CarriedAnchors::default(),
        });
    }
    let mut progress = progress;
    let stop = |start: PageStart, progress: CallProgress, point: Option<OplogRevisionScan>| {
        without_items(
            OperandPosition::At {
                start,
                scanned: scanned.clone(),
                progress,
                end,
            },
            end,
            true,
            point,
        )
    };
    let Some(start) = resolve_start(reads, operand, &mut entry_scan, &start).await? else {
        return Ok(stop(start, progress, entry_scan.point));
    };
    // The frames of the body of the open call at `start` that the page reads again, each at a
    // cursor, in the order of their indexes, so that the scan for them goes on from one to the
    // next.
    if scanned.is_some()
        && let Some(body) = progress.body.as_mut()
    {
        let waiting = body
            .unread()
            .into_iter()
            .filter_map(|at| match at {
                PageStart::From(index) => Some(index),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let mut located = HashMap::new();
        let mut spent = false;
        for index in waiting {
            match resolve_start(reads, operand, &mut entry_scan, &PageStart::From(index)).await? {
                Some(at) => {
                    located.insert(index, at);
                }
                None => {
                    spent = true;
                    break;
                }
            }
        }
        body.locate(&located);
        if spent {
            return Ok(stop(start, progress, entry_scan.point));
        }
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
        .filter(|(index, _, _)| counts(index, end))
        .collect::<Vec<_>>();
    let last = page
        .last()
        .map_or(OplogIndex::from_u64(before_start), |(index, _, _)| *index);
    let ended = next.is_none() || end.is_some_and(|end| last >= end);
    end = end.or(next.is_none().then_some(last));
    let mut entries = OperandEntries::new(alignment, &scan.anchors);
    for (index, attribution, entry) in &page {
        entries.add(*index, attribution, entry);
    }
    let OperandItems {
        items,
        stop: owner_stop,
        anchors,
    } = entries
        .of(operand.invocation, async |index| {
            Ok(
                match read_scanned(reads, operand, &mut entry_scan, index).await? {
                    ScannedEntry::Spent => None,
                    ScannedEntry::Expired => Some(AnchorLink::of(index, None)),
                    ScannedEntry::Found(entry, _) => Some(AnchorLink::of(index, Some(&*entry))),
                },
            )
        })
        .await?;
    // An operand whose page stopped before an item has items after the page.
    let ended = ended && owner_stop.is_none();
    let starts = items
        .iter()
        .map(|item| resume[&item.oplog_index].clone())
        .collect();
    let mut items = items;
    for body in items
        .iter_mut()
        .filter_map(|item| item.request_body.as_mut())
    {
        body.locate(&resume);
    }
    // The page holds only the open call at `start`: the entries between its `Start` and
    // `scanned` count through what the previous page read of them. The data frames of its body
    // that wait for the bytes before them are read again, one oplog entry each.
    if scanned.is_some()
        && let Some(item) = items.first_mut()
        && let Some(mut body) = progress.body
    {
        for at in body.unread() {
            let (frame, _) = reads.page(operand, &at, None, 1).await?;
            let payload = frame.first().and_then(|(_, _, entry)| match entry {
                PublicOplogEntry::HostStreamFrame(params)
                    if params.parent_start_index == item.oplog_index
                        && params.kind == HostStreamKind::P3HttpRequestBody =>
                {
                    Some(&params.payload)
                }
                _ => None,
            });
            body.read_again(&at, payload);
        }
        item.request_body = Some(*body);
    }
    // Aligned by entry, no item waits for the end of a call.
    let mut ready = match alignment {
        DiffAlignment::Entry => items.len(),
        DiffAlignment::Call => items.iter().position(open).unwrap_or(items.len()),
    };
    let mut scanned_to = None;
    let mut scanned_progress = CallProgress::default();
    let mut resolved_from = None;
    let mut resolved_progress = CallProgress::default();
    if !ended
        && ready < items.len()
        && let Some(from) = scanned.clone().or(next.clone())
    {
        let (later, after) = reads
            .page(operand, &PageStart::Cursor(from.clone()), None, count)
            .await?;
        let first_open = items.first().is_some_and(open);
        let before = items.first().map(CallProgress::of).unwrap_or_default();
        for (index, _, entry) in later.iter().filter(|(index, _, _)| counts(index, end)) {
            if let Some(start) = call_start(entry) {
                fold(&mut items, start, *index, entry);
            }
        }
        let later_starts = resume_starts(&PageStart::Cursor(from.clone()), &later, after.as_ref());
        for body in items
            .iter_mut()
            .filter_map(|item| item.request_body.as_mut())
        {
            body.locate(&later_starts);
        }
        if after.is_none() && end.is_none() {
            // The look-ahead reached the end of the oplog: the entries that the agent adds
            // after it do not count, as for a page that reaches the end.
            end = Some(later.last().map_or(
                OplogIndex::from_u64(from.next_oplog_index.saturating_sub(1)),
                |(index, _, _)| *index,
            ));
        }
        let reached_end = after.is_none()
            || end.is_some_and(|end| later.last().is_some_and(|(index, _, _)| *index >= end));
        // The look-ahead made the first item ready: it read the end of the call, or the end of
        // the oplog with the call still open.
        if first_open && (reached_end || !open(&items[0])) {
            resolved_from = Some(from.clone());
            resolved_progress = before;
        }
        if reached_end {
            ready = items.len();
        } else {
            ready = items.iter().position(open).unwrap_or(items.len());
            scanned_to = after;
            scanned_progress = items.get(ready).map(CallProgress::of).unwrap_or_default();
        }
    }
    let after = OperandPosition::At {
        start: match (owner_stop, &next) {
            (Some(stop), _) => resume[&stop].clone(),
            (None, Some(next)) if !ended => PageStart::Cursor(next.clone()),
            _ => PageStart::From(last.next()),
        },
        scanned: None,
        progress: CallProgress::default(),
        end,
    };
    Ok(OperandPage {
        items,
        of_invocation,
        starts,
        ready: if ended { usize::MAX } else { ready },
        ended,
        after,
        end,
        scanned: scanned_to,
        progress: scanned_progress,
        resolved_from,
        resolved_progress,
        stopped: owner_stop.is_some(),
        point: entry_scan.point,
        anchors,
    })
}

/// Reads the entry of `operand` at `index` within the scan budget of the page.
async fn read_scanned(
    reads: &mut impl OplogReads,
    operand: &Incarnation<'_>,
    scan: &mut EntryScan,
    index: OplogIndex,
) -> anyhow::Result<ScannedEntry> {
    scan.read(index, async |resume, allowance| {
        reads.entry(operand, index, resume, allowance).await
    })
    .await
}

/// Where a page from `start` reads from. For a start at an index, it is a cursor with the
/// component revision at the index, which the scan finds within the budget of the page, so that
/// the worker does not scan the oplog before the index without a limit. `None` when the budget
/// ended first. A start below the retained start stays, so that its page fails as expired.
async fn resolve_start(
    reads: &mut impl OplogReads,
    operand: &Incarnation<'_>,
    scan: &mut EntryScan,
    start: &PageStart,
) -> anyhow::Result<Option<PageStart>> {
    let PageStart::From(index) = start else {
        return Ok(Some(start.clone()));
    };
    Ok(match read_scanned(reads, operand, scan, *index).await? {
        ScannedEntry::Found(_, revision) => Some(PageStart::Cursor(OplogCursor {
            next_oplog_index: index.as_u64(),
            current_component_revision: revision.into(),
            query_hash: String::new(),
        })),
        ScannedEntry::Expired => Some(start.clone()),
        ScannedEntry::Spent => None,
    })
}

/// Reads one page of the diff of `a` and `b`, after `cursor`: the items that start on one oplog
/// page of at most `count` entries of each operand, with at most one more oplog page of each to
/// read the ends of their calls, at most 32 single entries of each to read again the frames of a
/// request body that hold its bytes after the last full block of SHA-256 or that wait for the
/// bytes before them, each after one more read by its index when the page has no cursor there,
/// the reads by index of the owners and of an item start, and the searches of [`seek`] until it finds
/// the first entry of an invocation. It reads both operands on every page. The first page also
/// reads the `Create` entry of each agent, whose fingerprint every later read expects.
pub async fn read_diff_page(
    client: &impl WorkerClient,
    a: &DiffOperand,
    b: &DiffOperand,
    alignment: DiffAlignment,
    cursor: Option<&DiffCursor>,
    count: u64,
) -> anyhow::Result<DiffPage> {
    diff_page(&mut ClientReads(client), a, b, alignment, cursor, count).await
}

async fn diff_page(
    reads: &mut impl OplogReads,
    a: &DiffOperand,
    b: &DiffOperand,
    alignment: DiffAlignment,
    cursor: Option<&DiffCursor>,
    count: u64,
) -> anyhow::Result<DiffPage> {
    if count == 0 {
        bail!("The page size of a diff must be at least 1");
    }
    let cursor = match cursor {
        Some(cursor) if cursor.alignment != alignment => bail!(
            "The cursor is of a diff aligned by {}: pass it with `--align {}`",
            cursor.alignment,
            cursor.alignment
        ),
        Some(cursor)
            if (cursor.a_invocation, cursor.b_invocation) != (a.invocation, b.invocation) =>
        {
            bail!(
                "The cursor is of a diff of other invocations: pass it with the operands of the \
                 diff that printed it"
            )
        }
        Some(cursor) => cursor.clone(),
        None => {
            let a_fingerprint = reads.fingerprint(a).await?;
            let b_fingerprint = reads.fingerprint(b).await?;
            DiffCursor {
                alignment,
                a_fingerprint,
                b_fingerprint,
                a_invocation: a.invocation,
                b_invocation: b.invocation,
                position: 0,
                common: 0,
                a: seek(
                    reads,
                    &Incarnation {
                        operand: a,
                        fingerprint: a_fingerprint,
                    },
                    None,
                )
                .await?,
                b: seek(
                    reads,
                    &Incarnation {
                        operand: b,
                        fingerprint: b_fingerprint,
                    },
                    None,
                )
                .await?,
                a_calls: CallNumbers::default(),
                b_calls: CallNumbers::default(),
                a_scan: OperandScan::default(),
                b_scan: OperandScan::default(),
            }
        }
    };
    let (a, b) = (
        Incarnation {
            operand: a,
            fingerprint: cursor.a_fingerprint,
        },
        Incarnation {
            operand: b,
            fingerprint: cursor.b_fingerprint,
        },
    );
    // A page aligns at most `count` positions: each operand has at most one item for each entry
    // of its oplog page.
    if cursor.position.checked_add(count).is_none() {
        bail!("Invalid diff cursor: its position is too large for another page");
    }
    let a_page = read_operand(
        reads,
        &a,
        alignment,
        cursor.a.clone(),
        &cursor.a_scan,
        count,
    )
    .await?;
    let b_page = read_operand(
        reads,
        &b,
        alignment,
        cursor.b.clone(),
        &cursor.b_scan,
        count,
    )
    .await?;
    Ok(align(cursor, a_page, b_page))
}

mod request_body;
#[cfg(test)]
mod tests;

pub use request_body::RequestBody;
