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

//! The report model of the obfuscated oplog export.
//!
//! A customer value becomes a node that shows only its token, unless a keep flag adds the
//! fields that the flag names. Golem metadata becomes a `text`, `number`, `timestamp` or `flag`
//! node.

use crate::model::agent::agent_id_display;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::{AgentId, Timestamp};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

/// A keyed token, written `<domain>:<32 lower-case hex chars>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReportToken(pub String);

impl ReportToken {
    /// The hex part of the token, after the last `:`.
    pub fn hex(&self) -> &str {
        self.0.rsplit(':').next().unwrap_or_default()
    }
}

impl Display for ReportToken {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One node of a rendered value or of the rendered entry structure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ReportNode {
    Record(RecordNode),
    Tuple(TupleNode),
    Case(CaseNode),
    List(ListNode),
    Map(MapNode),
    Bytes(BytesNode),
    Scalar(ScalarNode),
    Quantity(QuantityNode),
    Str(StrNode),
    Agent(ReportAgentRef),
    Redacted(RedactedNode),
    TypeDescription(TypeDescriptionNode),
    Text(TextNode),
    Number(NumberNode),
    Timestamp(TimestampNode),
    Flag(FlagNode),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<KnownRole>,
    pub fields: Vec<ReportField>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportField {
    /// The field name; absent for the fields of a schema-less record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub value: ReportNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TupleNode {
    pub elements: Vec<ReportNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaseKind {
    Variant,
    Enum,
    Flags,
    Union,
    Option,
    Result,
}

/// A sum-type node. Without `--keep-shape`, and unless the case is kept Golem metadata, it holds
/// only `token`; otherwise `case`, `caseIndex` and `payload` show the case. A union without a
/// type to check its tag against has `tagToken`, a `str` token of the tag, instead of `case`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseNode {
    pub case_kind: CaseKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<KnownRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Box<ReportNode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_token: Option<ReportToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    /// The token of the list; absent in a raw report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<ReportNode>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MapNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    /// The token of the map; absent in a raw report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<MapEntryNode>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MapEntryNode {
    pub key: ReportNode,
    pub value: ReportNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BytesNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    /// The bytes, only in a raw report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<u8>>,
    /// The token of the bytes; absent in a raw report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScalarKind {
    Int,
    Float,
    Bool,
    Datetime,
    Duration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScalarNode {
    pub scalar_kind: ScalarKind,
    /// The value, only with `--keep-scalars` and in a raw report: a JSON number for integers and floats (a string
    /// for a non-finite float), a boolean, an RFC 3339 text for a datetime and nanoseconds for a
    /// duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    /// The token of the value; absent in a raw report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuantityNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mantissa: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<i32>,
    /// A declared unit of a typed quantity, only with `--keep-scalars`; every unit in a raw
    /// report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The token of the free-text unit of a schema-less quantity, only with `--keep-scalars`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_token: Option<ReportToken>,
    /// The token of the quantity; absent in a raw report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
}

/// A string. `value` shows only for error text with `--keep-error-text`, and for every string
/// of a raw report; otherwise the node holds the token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<ReportToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// A reference to an agent, in clear: the agent ID, and the agent type name only on the own
/// reference of the exported agent.
///
/// The agent ID is an opaque UUID that holds the type tag and no constructor parameter. The ID
/// of a keyed agent is an unkeyed hash of the environment ID, the type ID and the canonical key,
/// so a reader who knows the environment ID and the type ID can test a guessed key. The report
/// never holds the environment ID in token mode. The identity fields of the report, such as the
/// header `root`, never hold a component ID or an environment ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportAgentRef {
    pub agent_id: AgentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<AgentTypeName>,
}

impl ReportAgentRef {
    /// The display form: `Type[<uuid>]`, or the bare UUID without an agent type.
    pub fn label(&self) -> String {
        agent_id_display(self.agent_type.as_ref(), &self.agent_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RedactionReason {
    Secret,
    QuotaToken,
    PermissionCard,
    Stream,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactedNode {
    pub reason: RedactionReason,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeDescriptionNode {
    pub description: TypeDescription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KnownRole {
    Multimodal,
    UnstructuredText,
    UnstructuredBinary,
    StandardMultimodal,
    TaskUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TypeKind {
    Ref,
    Bool,
    S8,
    S16,
    S32,
    S64,
    U8,
    U16,
    U32,
    U64,
    F32,
    F64,
    Char,
    String,
    Json,
    Record,
    Variant,
    Enum,
    Flags,
    Tuple,
    List,
    FixedList,
    Map,
    Option,
    Result,
    Text,
    Binary,
    Path,
    Url,
    Uuid,
    Datetime,
    Duration,
    Quantity,
    Union,
    Secret,
    QuotaToken,
    PermissionCard,
    Future,
    Stream,
}

/// A schema held as data, without its metadata texts, restrictions and discriminator
/// literals. A recursive definition is described once in `definitions` and referred to by its
/// name from `ref` nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeDescription {
    pub kind: TypeKind,
    /// The type name of a named definition, or the referred name of a `ref` node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<KnownRole>,
    /// Record fields, variant cases and union branches (by tag).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<NamedTypeDescription>,
    /// Tuple elements, the list, fixed-list, option, future or stream element, the map key and
    /// value, the result `ok` and `err` types and the secret inner type, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<TypeDescription>,
    /// Enum case names and flag names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_suffixes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definitions: Vec<NamedTypeDescription>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedTypeDescription {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<TypeDescription>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextNode {
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NumberNode {
    pub value: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimestampNode {
    pub value: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlagNode {
    pub value: bool,
}

/// One oplog entry of the report: either a rendered `body` or an `omitted` marker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportEntry {
    pub index: u64,
    pub timestamp: Timestamp,
    /// The entry type: the `type` field of the public oplog entry.
    pub kind: String,
    /// The rendered entity attribution; absent for the attribution to the agent itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ReportNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<ReportNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<ReportOmission>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportOmission {
    pub reason: OmittedReason,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OmittedReason {
    /// The entry is larger than the hydration limit, so the CLI did not read it in full.
    TooLarge,
    /// The read of the full entry failed.
    HydrationFailed,
}

/// One position of a rendered entry that holds an RPC value without its schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaLessRpcValueRef {
    /// The agent whose entry the item names.
    pub agent_id: AgentId,
    pub index: u64,
    pub path: String,
}

/// The direction of a host payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostPayloadDirection {
    Request,
    Response,
}

/// A payload of a known host function whose type graph is not the graph that this CLI
/// expects, for example because the server runs another Golem version. The whole payload is
/// customer data, so it becomes tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTypeMismatchRef {
    /// The agent whose entry the item names.
    pub agent_id: AgentId,
    pub index: u64,
    pub direction: HostPayloadDirection,
}

/// The first document of an export: the keep flags, the root reference and the provenance of
/// the report. It never holds the query text, an agent ID or a component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogExportHeader {
    pub obfuscate: bool,
    pub keep_scalars: bool,
    pub keep_shape: bool,
    pub keep_error_text: bool,
    /// `true` when the export read only the entries that matched a query.
    pub filtered: bool,
    pub root: ReportAgentRef,
    pub cli_version: String,
    pub generated_at: String,
}

/// The header of a bounded report: the fields of the export header and the selected range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogReportHeader {
    #[serde(flatten)]
    pub export: OplogExportHeader,
    /// The first oplog index of the range, inclusive.
    pub from: u64,
    /// The last oplog index of the range, inclusive.
    pub to: u64,
}

/// One complete obfuscated report of a closed range of the oplog: the header, every entry of the
/// range in index order, and the coverage of the whole range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogExportReport {
    pub header: OplogReportHeader,
    pub entries: Vec<ReportEntry>,
    pub coverage: OplogExportCoverage,
}

/// The number of items each coverage list shows; `discovered` counts every item.
pub const COVERAGE_LIST_CAP: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageList<T> {
    pub shown: Vec<T>,
    pub discovered: u64,
}

impl<T> Default for CoverageList<T> {
    fn default() -> Self {
        Self {
            shown: Vec::new(),
            discovered: 0,
        }
    }
}

impl<T> CoverageList<T> {
    pub fn push(&mut self, item: T) {
        self.discovered += 1;
        if self.shown.len() < COVERAGE_LIST_CAP {
            self.shown.push(item);
        }
    }

    pub fn merge(&mut self, other: CoverageList<T>) {
        self.discovered += other.discovered;
        let room = COVERAGE_LIST_CAP.saturating_sub(self.shown.len());
        self.shown.extend(other.shown.into_iter().take(room));
    }
}

/// An omitted entry that the report shows without its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmittedEntryRef {
    /// The agent whose entry the item names.
    pub agent_id: AgentId,
    pub index: u64,
    pub kind: String,
    pub size: u64,
    pub reason: OmittedReason,
}

/// An `End` or `Cancelled` whose `Start` function is unknown, so its value stayed a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartUnknownRef {
    /// The agent whose entry the item names.
    pub agent_id: AgentId,
    pub index: u64,
    pub start_index: u64,
}

/// The last document of an export: what the report does not show in full.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OplogExportCoverage {
    pub incomplete: bool,
    pub hydration_failures: CoverageList<OmittedEntryRef>,
    pub start_unknown: CoverageList<StartUnknownRef>,
    pub schema_less_rpc_values: CoverageList<SchemaLessRpcValueRef>,
    pub host_type_mismatches: CoverageList<HostTypeMismatchRef>,
    pub notes: Vec<String>,
    /// The coverage of the agent graph; only a graph export has it.
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<Box<GraphCoverage>>,
}

/// The note of `--keep-scalars` without `--keep-shape`.
pub const KEEP_SCALARS_WITHOUT_SHAPE_NOTE: &str = "Numbers inside lists, maps, variants, options, results and unions stay inside the token of their container; add --keep-shape to show them.";

impl OplogExportCoverage {
    pub fn new(notes: Vec<String>) -> Self {
        Self {
            incomplete: false,
            hydration_failures: CoverageList::default(),
            start_unknown: CoverageList::default(),
            schema_less_rpc_values: CoverageList::default(),
            host_type_mismatches: CoverageList::default(),
            notes,
            graph: None,
        }
    }

    /// Adds the lists of `other`, keeping the cap, and the notes that `self` does not hold yet.
    pub fn merge(&mut self, other: OplogExportCoverage) {
        self.hydration_failures.merge(other.hydration_failures);
        self.start_unknown.merge(other.start_unknown);
        self.schema_less_rpc_values
            .merge(other.schema_less_rpc_values);
        self.host_type_mismatches.merge(other.host_type_mismatches);
        for note in other.notes {
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
        self.update_incomplete();
    }

    pub fn update_incomplete(&mut self) {
        self.incomplete =
            self.hydration_failures.discovered > 0 || self.start_unknown.discovered > 0;
    }
}

/// The note of a graph export that reads the root only in part, with `--from` or a query, and
/// finds no link in the entries that it reads.
pub const FILTER_WITHOUT_LINKS_NOTE: &str =
    "The exported part of the root has no RPC links, so callees can be missing.";

/// The note of a graph export whose root has no link.
pub const ROOT_WITHOUT_LINKS_NOTE: &str = "The root has no RPC links.";

/// The coverage of the agent graph of a graph export. The lists `notExported` and `notPaired`
/// are capped summaries: the link documents carry the outcome of every link.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphCoverage {
    pub follow_rpc: FollowRpcCoverage,
    pub truncated_agents: CoverageList<TruncatedAgent>,
    pub not_exported: CoverageList<NotExportedLink>,
    pub links_unknown: CoverageList<LinksUnknownRef>,
    pub not_paired: CoverageList<NotPairedCall>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FollowRpcCoverage {
    /// The depth that the export was asked to follow.
    pub requested: u32,
    /// The largest depth of an exported invocation.
    pub reached: u32,
}

/// An exported agent whose history, or whose callee invocation, the export read only up to
/// `lastExportedIndex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncatedAgent {
    pub agent_id: AgentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exported_index: Option<u64>,
    pub reason: TruncationReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TruncationReason {
    /// The agent was deleted and created again during the export.
    Changed,
    /// A later read found no agent: the agent was deleted, or the user may no longer read it.
    Unavailable,
    /// A later read failed for another reason. The export exits with an error.
    ReadFailed,
}

/// A link whose callee invocation the report does not hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotExportedLink {
    pub source_agent_id: AgentId,
    pub oplog_index: u64,
    pub target: AgentId,
    pub kind: ReportLinkKind,
    pub reason: NotExportedReason,
}

/// An entry that stayed omitted and can hold a link that the export could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinksUnknownRef {
    pub agent_id: AgentId,
    pub index: u64,
    /// The entry type of the entry.
    pub kind: String,
}

/// A call link without a paired callee invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotPairedCall {
    pub caller_agent_id: AgentId,
    pub caller_index: u64,
    pub reason: NotPairedReason,
}

/// The agent of the entries that follow in a graph export, up to the next agent document. The
/// export walks depth first: after the entry of a call, the entries of the invocation that the
/// call started follow, one level deeper. Then the agent document of the caller comes again,
/// and the entries of the caller continue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportAgentDocument {
    pub agent: ReportAgentRef,
    /// The number of calls from the root to the invocation along the walk.
    pub depth: u32,
    /// The call that started the invocation whose entries follow; absent for the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<ReportCallRef>,
}

/// The entry of a call in the history of the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportCallRef {
    pub caller_agent_id: AgentId,
    /// The index of the call's `Start` entry.
    pub caller_index: u64,
}

/// A link that an entry of the agent of the current agent document records to another agent,
/// or to the agent itself. It follows the entry that records it; the link of a trigger or a
/// schedule follows the `End` of the call. The callee invocation of a followed call follows the
/// link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportLink {
    pub target: AgentId,
    /// The index of the entry that records the target.
    pub oplog_index: u64,
    pub kind: ReportLinkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_exported: Option<NotExportedReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<Pairing>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportLinkKind {
    RpcInvoke,
    RpcScheduled,
    RpcRejected,
    RpcCreate,
    RpcActivate,
    Fork,
    Parent,
}

/// Why the report does not hold the callee invocation of a link. A `create`, `activate`, `fork`
/// or rejected link starts no invocation and has no reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotExportedReason {
    /// The call is at the requested depth.
    Depth,
    /// The user may not read the target, or the target does not exist; the two look the same.
    Unavailable,
    /// The export reached the largest number of agents.
    Limit,
    /// The target's current incarnation, which the user may read, is not the incarnation that
    /// the call reached: its fingerprint is not the one that the caller's history recorded
    /// before the call, or it does not derive the invocation ID that the callee accepted.
    Replaced,
    /// A parent link. An oplog records the calling agent, but not the calling invocation, so the
    /// export does not follow it.
    NotFollowed,
    /// The `Create` entry of the target is larger than `--max-entry-bytes`.
    TooLarge,
    /// A read of the target failed for another reason. The export exits with an error.
    ReadFailed,
}

/// The callee invocation of a call link. The report makes no revision verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Pairing {
    /// The callee invocation follows the link.
    #[serde(rename_all = "camelCase")]
    Paired {
        /// The index of the callee's `AgentInvocationStarted` entry.
        callee_index: u64,
    },
    NotPaired {
        reason: NotPairedReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotPairedReason {
    /// The link has `notExported`.
    NotExported,
    /// The export cannot tell which invocation the call started: it did not read the `End` of a
    /// trigger or a schedule, the caller's history recorded no fingerprint of the callee before
    /// an awaited call whose invocation the callee does not hold, or an entry that the export
    /// needed stays omitted.
    Incomplete,
    /// The callee holds no start of the invocation of the call: it is pending or scheduled, or
    /// it never arrived.
    NoMatch,
}
