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

//! The exhaustive entry match. Every public entry case and every field has an explicit rule;
//! a field without a kept rule is a token (default deny).

use super::host::Direction;
use super::value::{Region, Walker, flag, kept_case, number, record, text};
use super::{ObfuscationContext, own_agent_reference};
use crate::oplog_export::model::{
    CaseKind, HostTypeMismatchRef, OmittedReason, ReportEntry, ReportField, ReportNode,
    ReportOmission, SchemaLessRpcValueRef, TimestampNode, TupleNode,
};
use golem_common::model::caller::{
    Pair, PublicAccountPrincipal, PublicAgentPrincipal, PublicCaller, PublicPrincipal,
    PublicTokenProvenance, PublicToolPrincipal, PublicUserPrincipal,
};
use golem_common::model::card::{
    AccountCardHolder, AgentCardHolder, ApplicationCardHolder, PublicCardHolder,
};
use golem_common::model::oplog::public_oplog_entry::*;
use golem_common::model::oplog::{
    AgentInvocationOutputParameters, DurableInvocationId, ExternalToolResultParameters,
    FallibleResultParameters, LoadSnapshotParameters, LogTraceContext, ManualUpdateParameters,
    MultipartPartData, OmittedOplogEntry, ProcessOplogEntriesParameters,
    ProcessOplogEntriesResultParameters, PublicAgentInvocation, PublicAgentInvocationResult,
    PublicEntityInvocation, PublicEntityInvocationContext, PublicEntityInvocationOperation,
    PublicExternalToolResult, PublicFailedSnapshotAssistedUpdateDetails, PublicOplogEntry,
    PublicOplogEntryAttribution, PublicOplogEntryWithIndex, PublicQueuedCardEvent,
    PublicQueuedCardEventCard, PublicQueuedCardEventTransfer,
    PublicQueuedCardEventTransferReceived, PublicRetryPolicyState,
    PublicSnapshotAssistedUpdateDetails, PublicSnapshotData, PublicSnapshotState,
    PublicSpanAttributes, PublicSpanFinished, PublicSpanStarted, PublicToolInvocationOperation,
    PublicTypedAgentConfigEntry, PublicUpdateDescription, ReplayDivergence, ReplayStart,
    ReplayStep, SaveSnapshotParameters, SaveSnapshotResultParameters, WebhookDeliveryParameters,
};
use golem_common::model::regions::OplogRegion;
use golem_common::model::{AgentId, OplogIndex, Timestamp};
use golem_common::schema::{
    IntoTypedSchemaValue, ResultValuePayload, SchemaValue, TypedSchemaValue, VariantValuePayload,
};
use serde::Serialize;
use uuid::Uuid;

/// One rendered entry with what the coverage document needs from it.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedEntry {
    pub entry: ReportEntry,
    /// `true` for an `End` or `Cancelled` with a value whose `Start` function is unknown.
    pub provenance_unknown: bool,
    pub schema_less_rpc_values: Vec<SchemaLessRpcValueRef>,
    pub host_type_mismatches: Vec<HostTypeMismatchRef>,
}

/// Renders one public oplog entry. `start_function` is the host function name of the `Start`
/// at the `start_index` of an `End` or `Cancelled`, or `None` when it is unknown; other entry
/// kinds ignore it.
pub fn render_entry(
    ctx: &ObfuscationContext,
    entry: &PublicOplogEntryWithIndex,
    start_function: Option<&str>,
) -> RenderedEntry {
    let PublicOplogEntryWithIndex {
        oplog_index,
        attribution,
        entry,
    } = entry;
    let mut walker = Walker::new(ctx);
    let attribution = walker.attribution(attribution);
    let (body, provenance_unknown) = walker.body(entry, start_function);
    let index = oplog_index.as_u64();
    RenderedEntry {
        entry: ReportEntry {
            index,
            timestamp: entry.timestamp(),
            kind: entry.entry_type().to_string(),
            attribution,
            body: Some(body),
            omitted: None,
        },
        provenance_unknown,
        schema_less_rpc_values: walker
            .rpc_values
            .into_iter()
            .map(|path| SchemaLessRpcValueRef {
                agent_id: ctx.own_agent().agent_id,
                index,
                path: path.to_string(),
            })
            .collect(),
        host_type_mismatches: walker
            .host_type_mismatches
            .into_iter()
            .map(|direction| HostTypeMismatchRef {
                agent_id: ctx.own_agent().agent_id,
                index,
                direction,
            })
            .collect(),
    }
}

/// Decodes canonical tagged schema-value JSON. The CLI sends stream arguments as
/// `{"kind":"stream",...}` references, which the external decoder rejects. Each one becomes a
/// stream leaf, which the obfuscator redacts.
fn tagged_method_input(json: &str) -> Option<SchemaValue> {
    fn mark_streams(json: &mut serde_json::Value, marker: &str) {
        match json {
            serde_json::Value::Object(object) => {
                if object.len() == 2
                    && object.contains_key("value")
                    && object.get("kind").and_then(|kind| kind.as_str()) == Some("stream")
                {
                    *json = serde_json::json!({"kind": "string", "value": marker});
                } else {
                    object
                        .values_mut()
                        .for_each(|value| mark_streams(value, marker));
                }
            }
            serde_json::Value::Array(values) => values
                .iter_mut()
                .for_each(|value| mark_streams(value, marker)),
            _ => {}
        }
    }
    fn restore_streams(value: &mut SchemaValue, marker: &str) {
        let restore = |value: &mut SchemaValue| restore_streams(value, marker);
        match value {
            SchemaValue::String(text) if text == marker => {
                *value = SchemaValue::Stream(
                    golem_common::schema::stream::SchemaValueStream::from_host_endpoint(()),
                )
            }
            SchemaValue::Record { fields: values }
            | SchemaValue::Tuple { elements: values }
            | SchemaValue::List { elements: values }
            | SchemaValue::FixedList { elements: values } => values.iter_mut().for_each(restore),
            SchemaValue::Map { entries } => entries.iter_mut().for_each(|(key, value)| {
                restore_streams(key, marker);
                restore_streams(value, marker);
            }),
            SchemaValue::Variant(VariantValuePayload {
                payload: Some(inner),
                ..
            })
            | SchemaValue::Option { inner: Some(inner) }
            | SchemaValue::Result(
                ResultValuePayload::Ok { value: Some(inner) }
                | ResultValuePayload::Err { value: Some(inner) },
            ) => restore(inner),
            SchemaValue::Union(union) => restore(&mut union.body),
            _ => {}
        }
    }
    let mut json = serde_json::from_str::<serde_json::Value>(json).ok()?;
    let marker = format!("stream:{}", Uuid::new_v4());
    mark_streams(&mut json, &marker);
    let mut value = serde_json::from_value::<golem_common::schema::ExternalSchemaValue>(json)
        .ok()?
        .into_inner();
    restore_streams(&mut value, &marker);
    Some(value)
}

/// An oplog region, Golem metadata in clear.
fn oplog_region(region: &OplogRegion) -> ReportNode {
    Fields::new()
        .add("start", idx(&region.start))
        .add("end", idx(&region.end))
        .build()
}

/// Renders an entry that the CLI did not read in full.
pub fn render_omitted(
    ctx: &ObfuscationContext,
    entry: &OmittedOplogEntry,
    reason: OmittedReason,
) -> ReportEntry {
    let OmittedOplogEntry {
        oplog_index,
        attribution,
        timestamp,
        entry_type,
        size,
        component_revision: _,
    } = entry;
    let mut walker = Walker::new(ctx);
    ReportEntry {
        index: oplog_index.as_u64(),
        timestamp: *timestamp,
        kind: entry_type.clone(),
        attribution: walker.attribution(attribution),
        body: None,
        omitted: Some(ReportOmission {
            reason,
            size: *size,
        }),
    }
}

/// The fields of one rendered record, in order. An absent optional field is left out.
struct Fields(Vec<ReportField>);

impl Fields {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn add(mut self, name: &str, value: ReportNode) -> Self {
        self.0.push(ReportField {
            name: Some(name.to_string()),
            value,
        });
        self
    }

    fn opt(self, name: &str, value: Option<ReportNode>) -> Self {
        match value {
            Some(value) => self.add(name, value),
            None => self,
        }
    }

    fn build(self) -> ReportNode {
        record(None, self.0)
    }
}

fn idx(index: &OplogIndex) -> ReportNode {
    number(index.as_u64())
}

fn durable_invocation_id(
    DurableInvocationId { anchor, ordinal }: &DurableInvocationId,
) -> ReportNode {
    Fields::new()
        .add("anchor", idx(anchor))
        .add("ordinal", number(*ordinal))
        .build()
}

fn timestamp(value: &Timestamp) -> ReportNode {
    ReportNode::Timestamp(TimestampNode { value: *value })
}

fn tuple(elements: Vec<ReportNode>) -> ReportNode {
    ReportNode::Tuple(TupleNode { elements })
}

/// The serde name of a Golem enum value: its string form, or the `type` tag of a tagged
/// enum.
fn serde_name<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        Ok(serde_json::Value::Object(map)) => map
            .get("type")
            .and_then(|tag| tag.as_str())
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

fn name<T: Serialize>(value: &T) -> ReportNode {
    text(serde_name(value))
}

/// Kept Golem metadata of a nested structure (retry policy state): names, numbers and flags
/// as they are. Only used for structures that hold no customer data.
fn kept_json(value: &serde_json::Value) -> ReportNode {
    match value {
        serde_json::Value::Null => tuple(Vec::new()),
        serde_json::Value::Bool(value) => flag(*value),
        serde_json::Value::Number(n) => match n.as_u64() {
            Some(n) => number(n),
            None => text(n.to_string()),
        },
        serde_json::Value::String(s) => text(s.clone()),
        serde_json::Value::Array(elements) => tuple(elements.iter().map(kept_json).collect()),
        serde_json::Value::Object(map) => {
            let fields: Vec<ReportField> = map
                .iter()
                .filter(|(key, _)| key.as_str() != "type")
                .map(|(key, value)| ReportField {
                    name: Some(key.clone()),
                    value: kept_json(value),
                })
                .collect();
            match map.get("type").and_then(|tag| tag.as_str()) {
                Some(case) => kept_case(
                    CaseKind::Variant,
                    None,
                    case,
                    None,
                    (!fields.is_empty()).then(|| record(None, fields)),
                ),
                None => record(None, fields),
            }
        }
    }
}

/// A kept Golem enum or structure: a tagged enum is a case node with its serde `type` tag.
fn kept<T: Serialize>(value: &T) -> ReportNode {
    kept_json(&serde_json::to_value(value).unwrap_or_default())
}

/// The serialised form of a Golem value as one text: its string form, or its JSON text.
fn serde_text<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

fn snapshot_size(data: &PublicSnapshotData) -> (u64, Option<String>) {
    fn part_size(data: &MultipartPartData) -> u64 {
        match data {
            MultipartPartData::Raw(raw) => raw.data.len() as u64,
            MultipartPartData::Json(json) => json.data.to_string().len() as u64,
        }
    }
    match data {
        PublicSnapshotData::Raw(raw) => (raw.data.len() as u64, Some(raw.mime_type.clone())),
        PublicSnapshotData::Json(json) => (json.data.to_string().len() as u64, None),
        PublicSnapshotData::Multipart(multipart) => (
            multipart
                .parts
                .iter()
                .map(|part| part_size(&part.data))
                .sum(),
            Some(multipart.mime_type.clone()),
        ),
    }
}

/// Snapshot data is removed; its case, size and MIME type stay.
fn removed_snapshot(data: &PublicSnapshotData) -> ReportNode {
    let (size, mime_type) = snapshot_size(data);
    kept_case(
        CaseKind::Variant,
        None,
        &serde_name(data),
        None,
        Some(
            Fields::new()
                .add("size", number(size))
                .opt("mimeType", mime_type.map(text))
                .build(),
        ),
    )
}

fn snapshot_assisted(details: &PublicSnapshotAssistedUpdateDetails) -> ReportNode {
    let PublicSnapshotAssistedUpdateDetails {
        pending_update_index,
        source_component_revision,
        source_revision_start_index,
        snapshot_index,
    } = details;
    Fields::new()
        .add("pendingUpdateIndex", idx(pending_update_index))
        .add(
            "sourceComponentRevision",
            number(source_component_revision.get()),
        )
        .add("sourceRevisionStartIndex", idx(source_revision_start_index))
        .add("snapshotIndex", idx(snapshot_index))
        .build()
}

fn failed_snapshot_assisted(details: &PublicFailedSnapshotAssistedUpdateDetails) -> ReportNode {
    let PublicFailedSnapshotAssistedUpdateDetails {
        pending_update_index,
        source_component_revision,
        source_revision_start_index,
        snapshot_index,
    } = details;
    Fields::new()
        .add("pendingUpdateIndex", idx(pending_update_index))
        .add(
            "sourceComponentRevision",
            number(source_component_revision.get()),
        )
        .add("sourceRevisionStartIndex", idx(source_revision_start_index))
        .add("snapshotIndex", idx(snapshot_index))
        .build()
}

/// A schema-less value for raw public JSON method input: objects are records in key order,
/// arrays are lists, and numbers keep their integer or float form. JSON has no byte type, so
/// a non-empty array of integers that all fit a byte is a byte list, which is obfuscated as
/// one token rather than element by element.
fn json_schema_value(json: serde_json::Value) -> SchemaValue {
    if let serde_json::Value::Array(elements) = &json
        && let Some(bytes) = elements
            .iter()
            .map(|element| element.as_u64().and_then(|byte| u8::try_from(byte).ok()))
            .collect::<Option<Vec<_>>>()
        && !bytes.is_empty()
    {
        return SchemaValue::List {
            elements: bytes.into_iter().map(SchemaValue::U8).collect(),
        };
    }
    match json {
        serde_json::Value::Null => SchemaValue::Option { inner: None },
        serde_json::Value::Bool(value) => SchemaValue::Bool(value),
        serde_json::Value::Number(number) => number
            .as_u64()
            .map(SchemaValue::U64)
            .or_else(|| number.as_i64().map(SchemaValue::S64))
            .unwrap_or_else(|| SchemaValue::F64(number.as_f64().unwrap_or(f64::NAN))),
        serde_json::Value::String(value) => SchemaValue::String(value),
        serde_json::Value::Array(elements) => SchemaValue::List {
            elements: elements.into_iter().map(json_schema_value).collect(),
        },
        serde_json::Value::Object(fields) => SchemaValue::Record {
            fields: fields
                .into_iter()
                .map(|(_, value)| json_schema_value(value))
                .collect(),
        },
    }
}

fn retry_state(state: &PublicRetryPolicyState) -> ReportNode {
    kept(state)
}

impl Walker<'_, '_> {
    /// The original method input is a component-independent envelope. Its case names the
    /// captured representation, which is not customer data, so it stays in clear and the
    /// captured value inside it is obfuscated schema-less.
    fn method_input(&mut self, input: &TypedSchemaValue) -> ReportNode {
        use golem_common::model::agent::PublicMethodInput;
        use golem_common::schema::FromSchema;
        const TYPE_NAME: &str = "original-method-input";
        let case = |name: &str, index: u32, payload: ReportNode| {
            kept_case(
                CaseKind::Variant,
                Some(TYPE_NAME.to_string()),
                name,
                Some(index),
                Some(payload),
            )
        };
        match PublicMethodInput::from_value(input.value()) {
            Ok(PublicMethodInput::Native { value, .. }) => {
                case("Native", 0, self.schemaless(&value, Region::Customer))
            }
            Ok(PublicMethodInput::PublicJson(json)) => {
                // Canonical tagged schema-value JSON, as the CLI sends, keeps its value types and
                // is obfuscated as a native input is. Other public JSON has no value types.
                let payload = if let Some(value) = tagged_method_input(&json) {
                    self.schemaless(&value, Region::Customer)
                } else {
                    match serde_json::from_str::<serde_json::Value>(&json) {
                        Ok(json) => self.schemaless(&json_schema_value(json), Region::Customer),
                        Err(_) => self.str_leaf(&json, Region::Customer),
                    }
                };
                case("PublicJson", 1, payload)
            }
            Err(_) => self.customer(input),
        }
    }

    /// A token over the serialised form of a Golem value: over its text when it serialises
    /// to a string, otherwise over its JSON text.
    fn tok<T: Serialize>(&self, value: &T) -> ReportNode {
        self.str_leaf(&serde_text(value), Region::Customer)
    }

    /// The state of a snapshot entry. Application snapshot data is removed; its case, size and
    /// MIME type stay. A runtime image keeps its kind, base, size, component revision and format
    /// version. Its Wasm hash and its digest are tokens: they are the same in every export of
    /// the agent, so in clear they would link reports to each other and to the component.
    fn snapshot_state(&self, state: &PublicSnapshotState) -> ReportNode {
        match state {
            PublicSnapshotState::Application(application) => kept_case(
                CaseKind::Variant,
                None,
                "Application",
                None,
                Some(
                    Fields::new()
                        .add("data", removed_snapshot(&application.data))
                        .build(),
                ),
            ),
            PublicSnapshotState::RuntimeImage(image) => kept_case(
                CaseKind::Variant,
                None,
                "RuntimeImage",
                None,
                Some(
                    Fields::new()
                        .add(
                            "binding",
                            Fields::new()
                                .add(
                                    "componentRevision",
                                    number(image.binding.component_revision.get()),
                                )
                                .add("wasmHash", self.tok(&image.binding.wasm_hash))
                                .add("formatVersion", number(image.binding.format_version.into()))
                                .build(),
                        )
                        .add("base", kept(&image.base))
                        .add("size", number(image.size))
                        .add("digest", self.tok(&image.digest))
                        .add("openEntries", kept(&image.open_entries))
                        .build(),
                ),
            ),
        }
    }

    /// A collection of Golem values as one `list` token; with `--keep-shape` its length and an
    /// element token per value.
    fn tok_list<'v, T: Serialize + 'v>(
        &mut self,
        values: impl IntoIterator<Item = &'v T>,
    ) -> ReportNode {
        let elements = values
            .into_iter()
            .map(|value| SchemaValue::String(serde_text(value)))
            .collect();
        self.schemaless(&SchemaValue::List { elements }, Region::Customer)
    }

    /// A number or bool that Golem writes, such as consumed fuel: a token in a `golem` domain
    /// that `--keep-scalars` shows.
    fn int(&mut self, value: i64) -> ReportNode {
        self.schemaless(&SchemaValue::S64(value), Region::Golem)
    }

    fn uint(&mut self, value: u64) -> ReportNode {
        self.schemaless(&SchemaValue::U64(value), Region::Golem)
    }

    /// A time chosen by the guest, such as when a scheduled invocation may start: a datetime
    /// token that `--keep-scalars` shows.
    fn datetime(&mut self, value: &Timestamp) -> ReportNode {
        match jiff::Timestamp::from_millisecond(value.to_millis() as i64) {
            Ok(datetime) => {
                self.schemaless(&SchemaValue::Datetime { value: datetime }, Region::Customer)
            }
            Err(_) => self.tok(value),
        }
    }

    fn boolean(&mut self, value: bool) -> ReportNode {
        self.schemaless(&SchemaValue::Bool(value), Region::Golem)
    }

    fn err_text(&self, value: &str) -> ReportNode {
        self.str_leaf(value, Region::Error)
    }

    /// A replay divergence: the indexes, function names, function types and identity fields as
    /// they are, the request of a host call as a host request of its function, and the text of
    /// another step as an error text.
    fn replay_divergence(&mut self, divergence: &ReplayDivergence) -> ReportNode {
        let expected = self.replay_step(&divergence.expected);
        let actual = self.replay_step(&divergence.actual);
        Fields::new()
            .add("oplogIndex", idx(&divergence.oplog_index))
            .add("expected", expected)
            .add("actual", actual)
            .add(
                "mismatched",
                tuple(divergence.mismatched.iter().map(name).collect()),
            )
            .opt(
                "replayStart",
                divergence.replay_start.as_ref().map(|start| match start {
                    ReplayStart::Snapshot(start) => Fields::new()
                        .add(
                            "snapshot",
                            Fields::new()
                                .add("snapshotIndex", idx(&start.snapshot_index))
                                .add(
                                    "rejectedSnapshots",
                                    tuple(start.rejected_snapshots.iter().map(idx).collect()),
                                )
                                .build(),
                        )
                        .build(),
                    ReplayStart::FullReplay(start) => Fields::new()
                        .add(
                            "fullReplay",
                            Fields::new()
                                .add(
                                    "rejectedSnapshots",
                                    tuple(start.rejected_snapshots.iter().map(idx).collect()),
                                )
                                .build(),
                        )
                        .build(),
                }),
            )
            .build()
    }

    fn replay_step(&mut self, step: &ReplayStep) -> ReportNode {
        match step {
            ReplayStep::HostCall(call) => {
                let request = call.request.as_ref().map(|request| {
                    self.host(Some(&call.function_name), Direction::Request, request)
                });
                let host_call = Fields::new()
                    .add("functionName", text(call.function_name.clone()))
                    .add("durableFunctionType", kept(&call.durable_function_type))
                    .opt(
                        "parentStartIndex",
                        call.parent_start_index.as_ref().map(idx),
                    )
                    .opt(
                        "invocationId",
                        call.invocation_id.as_ref().map(durable_invocation_id),
                    )
                    .opt(
                        "observationalOwner",
                        call.observational_owner.as_ref().map(idx),
                    )
                    .add("carriesRequest", flag(call.carries_request))
                    .opt("request", request)
                    .build();
                Fields::new().add("hostCall", host_call).build()
            }
            ReplayStep::InvocationEnd(_) => text("invocation-end"),
            ReplayStep::EndOfHistory(_) => text("end-of-history"),
            ReplayStep::Other(description) => Fields::new()
                .add("other", self.err_text(&description.description))
                .build(),
        }
    }

    fn agent(&self, agent_id: &AgentId) -> ReportNode {
        self.agent_node(agent_id)
    }

    fn host(
        &mut self,
        function: Option<&str>,
        direction: Direction,
        value: &TypedSchemaValue,
    ) -> ReportNode {
        self.host_payload(function, direction, value).0
    }

    fn attribution(&mut self, attribution: &PublicOplogEntryAttribution) -> Option<ReportNode> {
        match attribution {
            PublicOplogEntryAttribution::Agent(_) => None,
            PublicOplogEntryAttribution::Entity(PublicEntityInvocationContext {
                invocation,
                ancestors,
            }) => {
                let payload = Fields::new()
                    .add("invocation", self.entity_invocation(invocation))
                    .add(
                        "ancestors",
                        tuple(
                            ancestors
                                .iter()
                                .map(|ancestor| self.entity_invocation(ancestor))
                                .collect(),
                        ),
                    )
                    .build();
                Some(kept_case(
                    CaseKind::Variant,
                    None,
                    "Entity",
                    None,
                    Some(payload),
                ))
            }
        }
    }

    fn entity_invocation(&mut self, invocation: &PublicEntityInvocation) -> ReportNode {
        let PublicEntityInvocation {
            entity,
            start_index,
            call_mode,
            operation,
            env_overlay,
        } = invocation;
        let env_overlay = env_overlay.as_ref().map(|env_overlay| {
            record(
                None,
                env_overlay
                    .iter()
                    .map(|(key, value)| ReportField {
                        name: Some(key.clone()),
                        value: self.str_leaf(value, Region::Customer),
                    })
                    .collect(),
            )
        });
        let operation = operation.as_ref().map(|operation| match operation {
            PublicEntityInvocationOperation::Tool(PublicToolInvocationOperation {
                command_path,
                has_stdin,
                has_stdout,
                declares_stdout,
                has_stderr,
                declares_stderr,
            }) => kept_case(
                CaseKind::Variant,
                None,
                "Tool",
                None,
                Some(
                    Fields::new()
                        .add("commandPath", self.tok(command_path))
                        .add("hasStdin", self.boolean(*has_stdin))
                        .add("hasStdout", self.boolean(*has_stdout))
                        .add("declaresStdout", self.boolean(*declares_stdout))
                        .add("hasStderr", self.boolean(*has_stderr))
                        .add("declaresStderr", self.boolean(*declares_stderr))
                        .build(),
                ),
            ),
        });
        Fields::new()
            .add(
                "entity",
                Fields::new()
                    .add("kind", name(&entity.kind))
                    .add("name", self.str_leaf(&entity.name, Region::Customer))
                    .build(),
            )
            .add("startIndex", idx(start_index))
            .add("callMode", name(call_mode))
            .opt("operation", operation)
            .opt("envOverlay", env_overlay)
            .build()
    }

    fn span_started(&self, span: &PublicSpanStarted) -> ReportNode {
        let PublicSpanStarted {
            span_id,
            trace_id,
            trace_states,
            parent_span_id,
            links,
            started_at,
            attributes,
            kind,
        } = span;
        Fields::new()
            .add("spanId", self.tok(span_id))
            .add("traceId", self.tok(trace_id))
            .add("traceStates", self.tok(trace_states))
            .opt(
                "parentSpanId",
                parent_span_id.as_ref().map(|id| self.tok(id)),
            )
            .add("links", self.tok(links))
            .add("startedAt", timestamp(started_at))
            .add("attributes", self.tok(attributes))
            .add("kind", name(kind))
            .build()
    }

    fn span_finished(&self, span: &PublicSpanFinished) -> ReportNode {
        let PublicSpanFinished {
            span_id,
            finished_at,
            outcome,
        } = span;
        Fields::new()
            .add("spanId", self.tok(span_id))
            .add("finishedAt", timestamp(finished_at))
            .add("outcome", name(outcome))
            .build()
    }

    fn span_attributes(&self, span: &PublicSpanAttributes) -> ReportNode {
        let PublicSpanAttributes {
            span_id,
            attributes,
        } = span;
        Fields::new()
            .add("spanId", self.tok(span_id))
            .add("attributes", self.tok(attributes))
            .build()
    }

    fn card_holder(&self, holder: &PublicCardHolder) -> ReportNode {
        let payload = match holder {
            PublicCardHolder::Account(AccountCardHolder { account_id }) => {
                Fields::new().add("accountId", self.tok(account_id)).build()
            }
            PublicCardHolder::Application(ApplicationCardHolder { application_id }) => {
                Fields::new()
                    .add("applicationId", self.tok(application_id))
                    .build()
            }
            PublicCardHolder::Agent(AgentCardHolder {
                environment_id,
                agent_id,
            }) => Fields::new()
                .add("environmentId", self.tok(environment_id))
                .add("agentId", self.agent(agent_id))
                .build(),
        };
        kept_case(
            CaseKind::Variant,
            None,
            &serde_name(holder),
            None,
            Some(payload),
        )
    }

    fn invocation(&mut self, invocation: &PublicAgentInvocation) -> ReportNode {
        let payload = match invocation {
            PublicAgentInvocation::AgentInitialization(params) => {
                let golem_common::model::oplog::AgentInitializationParameters {
                    invocation_id,
                    constructor_parameters,
                    trace_id,
                    trace_states,
                    invocation_context,
                    caller,
                } = params;
                Some(
                    Fields::new()
                        .add("invocationId", self.tok(invocation_id))
                        .add(
                            "constructorParameters",
                            self.customer(constructor_parameters),
                        )
                        .add("traceId", self.tok(trace_id))
                        .add("traceStates", self.tok(trace_states))
                        .add("invocationContext", self.tok(invocation_context))
                        .add("caller", self.caller(caller))
                        .build(),
                )
            }
            PublicAgentInvocation::AgentMethodInvocation(params) => {
                let golem_common::model::oplog::AgentMethodInvocationParameters {
                    invocation_id,
                    method_name,
                    function_input,
                    trace_id,
                    trace_states,
                    invocation_context,
                    caller,
                } = params;
                Some(
                    Fields::new()
                        .add("invocationId", self.tok(invocation_id))
                        .add("methodName", text(method_name.clone()))
                        .add("functionInput", self.method_input(function_input))
                        .add("traceId", self.tok(trace_id))
                        .add("traceStates", self.tok(trace_states))
                        .add("invocationContext", self.tok(invocation_context))
                        .add("caller", self.caller(caller))
                        .build(),
                )
            }
            PublicAgentInvocation::ExternalTool(params) => {
                let golem_common::model::oplog::ExternalToolInvocationParameters {
                    invocation_id,
                    tool_name,
                    command_path,
                    input,
                    trace_id,
                    trace_states,
                    invocation_context,
                    caller,
                } = params;
                Some(
                    Fields::new()
                        .add("invocationId", self.tok(invocation_id))
                        .add("toolName", self.str_leaf(tool_name, Region::Customer))
                        .add("commandPath", self.tok(command_path))
                        .add("input", self.customer(input))
                        .add("traceId", self.tok(trace_id))
                        .add("traceStates", self.tok(trace_states))
                        .add("invocationContext", self.tok(invocation_context))
                        .add("caller", self.caller(caller))
                        .build(),
                )
            }
            PublicAgentInvocation::SaveSnapshot(SaveSnapshotParameters { caller }) => {
                Some(Fields::new().add("caller", self.caller(caller)).build())
            }
            PublicAgentInvocation::LoadSnapshot(LoadSnapshotParameters { snapshot, caller }) => {
                Some(
                    Fields::new()
                        .add("snapshot", removed_snapshot(snapshot))
                        .add("caller", self.caller(caller))
                        .build(),
                )
            }
            PublicAgentInvocation::ProcessOplogEntries(ProcessOplogEntriesParameters {
                invocation_id,
                caller,
            }) => Some(
                Fields::new()
                    .add("invocationId", self.tok(invocation_id))
                    .add("caller", self.caller(caller))
                    .build(),
            ),
            PublicAgentInvocation::ManualUpdate(ManualUpdateParameters {
                target_revision,
                requester,
            }) => Some(
                Fields::new()
                    .add("targetRevision", number(target_revision.get()))
                    .add("requester", self.caller(requester))
                    .build(),
            ),
            PublicAgentInvocation::WebhookDelivery(WebhookDeliveryParameters {
                invocation_id,
                webhook_number,
                accepted_at,
                request,
                caller,
            }) => Some(
                Fields::new()
                    .add("invocationId", self.tok(invocation_id))
                    .add("webhookNumber", number(*webhook_number))
                    .add("acceptedAt", self.tok(accepted_at))
                    .add("request", self.tok(request))
                    .add("caller", self.caller(caller))
                    .build(),
            ),
        };
        kept_case(
            CaseKind::Variant,
            None,
            &serde_name(invocation),
            None,
            payload,
        )
    }

    /// A caller: the kind of each principal and the authentication of an account stay; pairs,
    /// account and environment IDs, agent types, tool names, authentication times and token IDs
    /// are tokens; an agent's ID is an agent reference. Claims never reach the report.
    fn caller(&mut self, caller: &PublicCaller) -> ReportNode {
        let PublicCaller {
            original,
            immediate,
            tokens,
        } = caller;
        let tokens = tokens
            .iter()
            .map(|token| self.token_provenance(token))
            .collect();
        Fields::new()
            .add("original", self.principal(original))
            .add("immediate", self.principal(immediate))
            .add("tokens", tuple(tokens))
            .build()
    }

    fn principal(&mut self, principal: &PublicPrincipal) -> ReportNode {
        let payload = match principal {
            PublicPrincipal::User(PublicUserPrincipal {
                pair,
                authenticated_at,
                claims: _,
            }) => Some(
                Fields::new()
                    .add("pair", self.pair(pair))
                    .add("authenticatedAt", self.tok(authenticated_at))
                    .build(),
            ),
            PublicPrincipal::Account(PublicAccountPrincipal {
                pair,
                account_id,
                authentication,
            }) => Some(
                Fields::new()
                    .add("pair", self.pair(pair))
                    .add("accountId", self.tok(account_id))
                    .add("authentication", name(authentication))
                    .build(),
            ),
            PublicPrincipal::Agent(PublicAgentPrincipal {
                pair,
                agent_id,
                agent_type,
                environment_id,
            }) => Some(
                Fields::new()
                    .add("pair", self.pair(pair))
                    .add("agentId", self.agent(agent_id))
                    .add("agentType", self.tok(agent_type))
                    .add("environmentId", self.tok(environment_id))
                    .build(),
            ),
            PublicPrincipal::Tool(PublicToolPrincipal {
                pair,
                environment_id,
                tool_name,
            }) => Some(
                Fields::new()
                    .add("pair", self.pair(pair))
                    .add("environmentId", self.tok(environment_id))
                    .add("toolName", self.str_leaf(tool_name, Region::Customer))
                    .build(),
            ),
            PublicPrincipal::Anonymous(golem_schema::Empty {}) => None,
        };
        kept_case(
            CaseKind::Variant,
            None,
            principal.kind().as_str(),
            None,
            payload,
        )
    }

    fn pair(&self, pair: &Pair) -> ReportNode {
        let Pair { issuer, subject } = pair;
        Fields::new()
            .add("issuer", self.tok(issuer))
            .add("subject", self.tok(subject))
            .build()
    }

    fn token_provenance(&self, token: &PublicTokenProvenance) -> ReportNode {
        let PublicTokenProvenance { id, maker } = token;
        Fields::new()
            .add("id", self.tok(id))
            .opt("maker", maker.as_ref().map(|maker| self.pair(maker)))
            .build()
    }

    fn invocation_result(&mut self, result: &PublicAgentInvocationResult) -> ReportNode {
        let payload = match result {
            PublicAgentInvocationResult::AgentInitialization(AgentInvocationOutputParameters {
                output,
            })
            | PublicAgentInvocationResult::AgentMethod(AgentInvocationOutputParameters {
                output,
            }) => Some(Fields::new().add("output", self.customer(output)).build()),
            PublicAgentInvocationResult::ExternalTool(ExternalToolResultParameters { result }) => {
                let result = match result {
                    PublicExternalToolResult::Success(success) => {
                        let node = match success.into_typed_schema_value() {
                            Ok(typed) => self.customer(&typed),
                            Err(_) => self.tok(success),
                        };
                        kept_case(CaseKind::Variant, None, "Success", None, Some(node))
                    }
                    PublicExternalToolResult::Failure(failure) => {
                        let node = match failure.into_typed_schema_value() {
                            Ok(typed) => self.typed(
                                typed.graph(),
                                typed.root_type(),
                                typed.value(),
                                Region::Error,
                            ),
                            Err(_) => self.tok(failure),
                        };
                        kept_case(CaseKind::Variant, None, "Failure", None, Some(node))
                    }
                };
                Some(Fields::new().add("result", result).build())
            }
            PublicAgentInvocationResult::ManualUpdate(golem_schema::Empty {}) => None,
            PublicAgentInvocationResult::LoadSnapshot(FallibleResultParameters { error }) => Some(
                Fields::new()
                    .opt("error", error.as_deref().map(|e| self.err_text(e)))
                    .build(),
            ),
            PublicAgentInvocationResult::SaveSnapshot(SaveSnapshotResultParameters {
                snapshot,
            }) => Some(
                Fields::new()
                    .add("snapshot", removed_snapshot(snapshot))
                    .build(),
            ),
            PublicAgentInvocationResult::ProcessOplogEntries(
                ProcessOplogEntriesResultParameters { error },
            ) => Some(
                Fields::new()
                    .opt("error", error.as_deref().map(|e| self.err_text(e)))
                    .build(),
            ),
        };
        kept_case(CaseKind::Variant, None, &serde_name(result), None, payload)
    }

    fn update_description(&self, description: &PublicUpdateDescription) -> ReportNode {
        let payload = match description {
            PublicUpdateDescription::Automatic(golem_schema::Empty {}) => None,
            PublicUpdateDescription::SnapshotAssistedAutomatic(
                golem_common::model::oplog::SnapshotAssistedAutomaticUpdateParameters {},
            ) => None,
            PublicUpdateDescription::SnapshotBased(params) => {
                let golem_common::model::oplog::SnapshotBasedUpdateParameters {
                    payload,
                    mime_type,
                    filesystem_snapshot,
                } = params;
                Some(
                    Fields::new()
                        .add("size", number(payload.len() as u64))
                        .add("mimeType", text(mime_type.clone()))
                        .opt(
                            "filesystemSnapshot",
                            filesystem_snapshot.as_ref().map(|s| self.tok(s)),
                        )
                        .build(),
                )
            }
        };
        kept_case(
            CaseKind::Variant,
            None,
            &serde_name(description),
            None,
            payload,
        )
    }

    fn queued_card_event(&self, event: &PublicQueuedCardEvent) -> ReportNode {
        let payload = match event {
            PublicQueuedCardEvent::Install(PublicQueuedCardEventCard { card_id })
            | PublicQueuedCardEvent::Revoke(PublicQueuedCardEventCard { card_id }) => {
                Fields::new().add("cardId", self.tok(card_id)).build()
            }
            PublicQueuedCardEvent::TransferStarted(PublicQueuedCardEventTransfer {
                transfer_id,
                card_id,
                target_holder,
            }) => Fields::new()
                .add("transferId", self.tok(transfer_id))
                .add("cardId", self.tok(card_id))
                .add("targetHolder", self.card_holder(target_holder))
                .build(),
            PublicQueuedCardEvent::TransferReceived(PublicQueuedCardEventTransferReceived {
                transfer_id,
                card_id,
            }) => Fields::new()
                .add("transferId", self.tok(transfer_id))
                .add("cardId", self.tok(card_id))
                .build(),
        };
        kept_case(
            CaseKind::Variant,
            None,
            &serde_name(event),
            None,
            Some(payload),
        )
    }

    fn trace_context(&self, context: &LogTraceContext) -> ReportNode {
        let LogTraceContext { trace_id, span_id } = context;
        Fields::new()
            .add("traceId", self.tok(trace_id))
            .add("spanId", self.tok(span_id))
            .build()
    }

    /// The body of an entry and whether it is an `End` or `Cancelled` with a value whose
    /// `Start` function is unknown.
    fn body(
        &mut self,
        entry: &PublicOplogEntry,
        start_function: Option<&str>,
    ) -> (ReportNode, bool) {
        let mut provenance_unknown = false;
        let body = match entry {
            PublicOplogEntry::Create(CreateParams {
                timestamp: _,
                agent_id,
                agent_type_name,
                owner_kind,
                agent_mode,
                component_revision,
                env,
                created_by,
                environment_id,
                parent,
                component_size,
                initial_total_linear_memory_size,
                initial_active_plugins,
                local_agent_config,
                instance_id,
                never_live,
                standalone_tool,
            }) => Fields::new()
                .add(
                    "agentId",
                    if *agent_id == self.ctx.own_agent().agent_id {
                        ReportNode::Agent(own_agent_reference(self.ctx))
                    } else {
                        self.agent(agent_id)
                    },
                )
                .opt(
                    "agentTypeName",
                    agent_type_name.as_ref().map(|name| text(name.0.clone())),
                )
                .add("ownerKind", name(owner_kind))
                .add("agentMode", name(agent_mode))
                .add("componentRevision", number(component_revision.get()))
                .add(
                    "env",
                    record(
                        None,
                        env.iter()
                            .map(|(key, value)| ReportField {
                                name: Some(key.clone()),
                                value: self.str_leaf(value, Region::Customer),
                            })
                            .collect(),
                    ),
                )
                .add("createdBy", self.tok(created_by))
                .add("environmentId", self.tok(environment_id))
                .opt("parent", parent.as_ref().map(|parent| self.agent(parent)))
                .add("componentSize", number(*component_size))
                .add(
                    "initialTotalLinearMemorySize",
                    number(*initial_total_linear_memory_size),
                )
                .add(
                    "initialActivePlugins",
                    self.tok_list(initial_active_plugins),
                )
                .add(
                    "localAgentConfig",
                    tuple(
                        local_agent_config
                            .iter()
                            .map(|PublicTypedAgentConfigEntry { path, value }| {
                                Fields::new()
                                    .add(
                                        "path",
                                        tuple(path.iter().map(|p| text(p.clone())).collect()),
                                    )
                                    .add("value", self.customer(value))
                                    .build()
                            })
                            .collect(),
                    ),
                )
                .add("instanceId", text(instance_id.to_string()))
                .add("neverLive", self.boolean(*never_live))
                .opt(
                    "standaloneTool",
                    standalone_tool.as_ref().map(|tool| {
                        Fields::new()
                            .add(
                                "toolName",
                                self.str_leaf(tool.tool_name.as_str(), Region::Customer),
                            )
                            .add("commandPath", self.tok(&tool.command_path))
                            .add("invocationId", self.tok(&tool.invocation_id))
                            .add("caller", self.caller(&tool.caller))
                            .build()
                    }),
                )
                .build(),
            PublicOplogEntry::Start(StartParams {
                timestamp: _,
                parent_start_index,
                function_name,
                invocation_id,
                observational_owner,
                request,
                durable_function_type,
                span_started,
                denial,
            }) => Fields::new()
                .opt("parentStartIndex", parent_start_index.as_ref().map(idx))
                .add("functionName", text(function_name.clone()))
                .opt(
                    "invocationId",
                    invocation_id.as_ref().map(durable_invocation_id),
                )
                .opt("observationalOwner", observational_owner.as_ref().map(idx))
                .opt(
                    "request",
                    request
                        .as_ref()
                        .map(|r| self.host(Some(function_name), Direction::Request, r)),
                )
                .add("durableFunctionType", kept(durable_function_type))
                .opt(
                    "spanStarted",
                    span_started.as_ref().map(|s| self.span_started(s)),
                )
                .opt("denial", denial.as_deref().map(|d| self.err_text(d)))
                .build(),
            PublicOplogEntry::End(EndParams {
                timestamp: _,
                start_index,
                response,
                forced_commit,
                span_finished,
                span_attributes,
            }) => {
                provenance_unknown = start_function.is_none() && response.is_some();
                Fields::new()
                    .add("startIndex", idx(start_index))
                    .opt(
                        "response",
                        response
                            .as_ref()
                            .map(|r| self.host(start_function, Direction::Response, r)),
                    )
                    .add("forcedCommit", flag(*forced_commit))
                    .opt(
                        "spanFinished",
                        span_finished.as_ref().map(|s| self.span_finished(s)),
                    )
                    .opt(
                        "spanAttributes",
                        span_attributes.as_ref().map(|s| self.span_attributes(s)),
                    )
                    .build()
            }
            PublicOplogEntry::Cancelled(CancelledParams {
                timestamp: _,
                start_index,
                partial,
                span_finished,
            }) => {
                provenance_unknown = start_function.is_none() && partial.is_some();
                Fields::new()
                    .add("startIndex", idx(start_index))
                    .opt(
                        "partial",
                        partial
                            .as_ref()
                            .map(|p| self.host(start_function, Direction::Response, p)),
                    )
                    .opt(
                        "spanFinished",
                        span_finished.as_ref().map(|s| self.span_finished(s)),
                    )
                    .build()
            }
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                ancestors,
                timestamp: _,
                invocation_id,
                invocation,
                wallet_pin,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("invocation", self.invocation(invocation))
                .add("walletPin", self.tok(wallet_pin))
                .add("ancestors", self.tok_list(ancestors))
                .build(),
            PublicOplogEntry::AgentInvocationReturned(AgentInvocationReturnedParams {
                timestamp: _,
                invocation_id,
                result,
                method_name,
                component_revision,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("result", self.customer(result))
                .opt("methodName", method_name.as_ref().map(|m| text(m.clone())))
                .add("componentRevision", number(component_revision.get()))
                .build(),
            PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
                timestamp: _,
                invocation_id,
                result,
                method_name,
                consumed_fuel,
                component_revision,
                awaits_settlement,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("result", self.invocation_result(result))
                .opt("methodName", method_name.as_ref().map(|m| text(m.clone())))
                .add("consumedFuel", self.int(*consumed_fuel))
                .add("componentRevision", number(component_revision.get()))
                .add("awaitsSettlement", flag(*awaits_settlement))
                .build(),
            PublicOplogEntry::AgentInvocationFailed(AgentInvocationFailedParams {
                timestamp: _,
                invocation_id,
                error,
                start_index,
                awaits_settlement,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("error", self.agent_error_message(error))
                .add("startIndex", idx(start_index))
                .add("awaitsSettlement", flag(*awaits_settlement))
                .build(),
            PublicOplogEntry::AgentInvocationSettled(AgentInvocationSettledParams {
                timestamp: _,
                invocation_id,
                consumed_fuel,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("consumedFuel", self.int(*consumed_fuel))
                .build(),
            PublicOplogEntry::Suspend(SuspendParams { timestamp: _ })
            | PublicOplogEntry::RecoverySucceeded(RecoverySucceededParams { timestamp: _ })
            | PublicOplogEntry::Interrupted(InterruptedParams { timestamp: _ })
            | PublicOplogEntry::Exited(ExitedParams { timestamp: _ })
            | PublicOplogEntry::Restart(RestartParams { timestamp: _ }) => Fields::new().build(),
            PublicOplogEntry::Resumed(ResumedParams {
                timestamp: _,
                requester,
            }) => {
                let requester = requester.as_ref().map(|requester| self.caller(requester));
                Fields::new().opt("requester", requester).build()
            }
            PublicOplogEntry::Error(ErrorParams {
                timestamp: _,
                kind,
                error,
                retry_from,
                retry_policy_state,
                retry_at: _,
                retrying_start_index,
                invocation_id,
            }) => Fields::new()
                .add("kind", name(kind))
                .add("error", self.agent_error_message(error))
                .add("retryFrom", idx(retry_from))
                .opt("retryingStartIndex", retrying_start_index.as_ref().map(idx))
                .opt(
                    "retryPolicyState",
                    retry_policy_state.as_ref().map(retry_state),
                )
                .opt(
                    "invocationId",
                    invocation_id.as_ref().map(|id| self.tok(id)),
                )
                .build(),
            PublicOplogEntry::Revert(RevertParams {
                timestamp: _,
                dropped_region,
                restored_revision,
                requester,
            }) => Fields::new()
                .add("droppedRegion", oplog_region(dropped_region))
                .add("restoredRevision", number(restored_revision.get()))
                .add("requester", self.caller(requester))
                .build(),
            PublicOplogEntry::SimulatedCrash(SimulatedCrashParams {
                timestamp: _,
                requester,
            }) => Fields::new()
                .add("requester", self.caller(requester))
                .build(),
            PublicOplogEntry::ResumeRequested(ResumeRequestedParams {
                timestamp: _,
                requester,
            }) => Fields::new()
                .add("requester", self.caller(requester))
                .build(),
            PublicOplogEntry::PendingAgentInvocation(PendingAgentInvocationParams {
                ancestors,
                timestamp: _,
                invocation,
                not_before,
            }) => Fields::new()
                .add("invocation", self.invocation(invocation))
                .opt("notBefore", not_before.as_ref().map(|t| self.datetime(t)))
                .add("ancestors", self.tok_list(ancestors))
                .build(),
            PublicOplogEntry::PendingUpdate(PendingUpdateParams {
                timestamp: _,
                target_revision,
                description,
                update_attempt_index,
                requester,
            }) => Fields::new()
                .add("targetRevision", number(target_revision.get()))
                .add("description", self.update_description(description))
                .add("updateAttemptIndex", idx(update_attempt_index))
                .add("requester", self.caller(requester))
                .build(),
            PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
                timestamp: _,
                target_revision,
                new_component_size,
                new_active_plugins,
                snapshot_assisted_details,
                bootstrap,
            }) => Fields::new()
                .add("targetRevision", number(target_revision.get()))
                .add("newComponentSize", number(*new_component_size))
                .add("newActivePlugins", self.tok_list(new_active_plugins))
                .opt(
                    "snapshotAssistedDetails",
                    snapshot_assisted_details.as_ref().map(snapshot_assisted),
                )
                .opt("bootstrap", bootstrap.as_ref().map(oplog_region))
                .build(),
            PublicOplogEntry::FailedUpdate(FailedUpdateParams {
                timestamp: _,
                target_revision,
                details,
                snapshot_assisted_details,
                update_attempt_index,
                failure_class,
                divergence,
            }) => Fields::new()
                .add("targetRevision", number(target_revision.get()))
                .add("failureClass", name(failure_class))
                .opt(
                    "divergence",
                    divergence.as_ref().map(|d| self.replay_divergence(d)),
                )
                .opt(
                    "details",
                    details.as_deref().map(|d| self.failed_update_details(d)),
                )
                .opt(
                    "snapshotAssistedDetails",
                    snapshot_assisted_details
                        .as_ref()
                        .map(failed_snapshot_assisted),
                )
                .opt("updateAttemptIndex", update_attempt_index.as_ref().map(idx))
                .build(),
            PublicOplogEntry::GrowMemory(GrowMemoryParams {
                timestamp: _,
                delta,
            }) => Fields::new().add("delta", number(*delta)).build(),
            PublicOplogEntry::MemorySizeReconciled(MemorySizeReconciledParams {
                timestamp: _,
                bytes,
            }) => Fields::new().add("bytes", number(*bytes)).build(),
            PublicOplogEntry::CreateResource(CreateResourceParams {
                timestamp: _,
                id,
                name: resource_name,
                owner,
            })
            | PublicOplogEntry::DropResource(DropResourceParams {
                timestamp: _,
                id,
                name: resource_name,
                owner,
            }) => Fields::new()
                .add(
                    "id",
                    self.schemaless(&SchemaValue::U64(id.0), Region::Golem),
                )
                .add("name", text(resource_name.clone()))
                .add("owner", text(owner.clone()))
                .build(),
            PublicOplogEntry::Log(LogParams {
                timestamp: _,
                invocation_id,
                level,
                context,
                message,
                trace_context,
            }) => Fields::new()
                .opt(
                    "invocationId",
                    invocation_id.as_ref().map(|id| self.tok(id)),
                )
                .add("level", name(level))
                .add("context", self.str_leaf(context, Region::Customer))
                .add("message", self.str_leaf(message, Region::Customer))
                .opt(
                    "traceContext",
                    trace_context.as_ref().map(|c| self.trace_context(c)),
                )
                .build(),
            PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
                timestamp: _,
                plugin,
                requester,
            })
            | PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
                timestamp: _,
                plugin,
                requester,
            }) => Fields::new()
                .add("plugin", self.tok(plugin))
                .add("requester", self.caller(requester))
                .build(),
            PublicOplogEntry::CancelPendingInvocation(CancelPendingInvocationParams {
                timestamp: _,
                invocation_id,
                requester,
                removal_reason,
            }) => {
                let requester = requester.as_ref().map(|requester| self.caller(requester));
                Fields::new()
                    .add("invocationId", self.tok(invocation_id))
                    .opt("requester", requester)
                    .opt("removalReason", removal_reason.as_ref().map(name))
                    .build()
            }
            PublicOplogEntry::AwaitedRpc(AwaitedRpcParams {
                timestamp: _,
                invocation_id,
                record_kind,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("recordKind", self.tok(record_kind))
                .build(),
            PublicOplogEntry::InvocationCancelRequested(InvocationCancelRequestedParams {
                timestamp: _,
                invocation_id,
                entity_parent_start_index,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .opt(
                    "entityParentStartIndex",
                    entity_parent_start_index.as_ref().map(idx),
                )
                .build(),
            PublicOplogEntry::InvocationCancelDelivered(InvocationCancelDeliveredParams {
                timestamp: _,
                invocation_id,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .build(),
            PublicOplogEntry::BeginRemoteTransaction(BeginRemoteTransactionParams {
                timestamp: _,
                transaction_id,
            }) => Fields::new()
                .add("transactionId", self.tok(transaction_id))
                .build(),
            PublicOplogEntry::PreCommitRemoteTransaction(PreCommitRemoteTransactionParams {
                timestamp: _,
                begin_index,
            })
            | PublicOplogEntry::PreRollbackRemoteTransaction(
                PreRollbackRemoteTransactionParams {
                    timestamp: _,
                    begin_index,
                },
            )
            | PublicOplogEntry::CommittedRemoteTransaction(CommittedRemoteTransactionParams {
                timestamp: _,
                begin_index,
            })
            | PublicOplogEntry::RolledBackRemoteTransaction(RolledBackRemoteTransactionParams {
                timestamp: _,
                begin_index,
            }) => Fields::new().add("beginIndex", idx(begin_index)).build(),
            PublicOplogEntry::Snapshot(SnapshotParams {
                timestamp: _,
                state,
                filesystem_snapshot,
                bootstrap,
            }) => Fields::new()
                .add("state", self.snapshot_state(state))
                .opt(
                    "filesystemSnapshot",
                    filesystem_snapshot.as_ref().map(|s| self.tok(s)),
                )
                .opt("bootstrap", bootstrap.as_ref().map(oplog_region))
                .build(),
            PublicOplogEntry::OplogProcessorCheckpoint(OplogProcessorCheckpointParams {
                timestamp: _,
                plugin,
                target_agent_id,
                confirmed_up_to,
                sending_up_to,
                last_batch_start,
                source_component_revision,
            }) => Fields::new()
                .add("plugin", self.tok(plugin))
                .add("targetAgentId", self.agent(target_agent_id))
                .add(
                    "sourceComponentRevision",
                    number(source_component_revision.get()),
                )
                .add("confirmedUpTo", idx(confirmed_up_to))
                .add("sendingUpTo", idx(sending_up_to))
                .add("lastBatchStart", idx(last_batch_start))
                .build(),
            PublicOplogEntry::SetRetryPolicy(SetRetryPolicyParams {
                timestamp: _,
                invocation_id,
                policy,
            }) => {
                let golem_common::model::oplog::PublicNamedRetryPolicy {
                    name: policy_name,
                    priority,
                    predicate,
                    policy,
                } = policy;
                Fields::new()
                    .opt(
                        "invocationId",
                        invocation_id.as_ref().map(durable_invocation_id),
                    )
                    .add(
                        "policy",
                        Fields::new()
                            .add("name", self.str_leaf(policy_name, Region::Customer))
                            .add(
                                "priority",
                                self.schemaless(&SchemaValue::U32(*priority), Region::Golem),
                            )
                            .add("predicate", self.tok(predicate))
                            .add("policy", self.tok(policy))
                            .build(),
                    )
                    .build()
            }
            PublicOplogEntry::RemoveRetryPolicy(RemoveRetryPolicyParams {
                timestamp: _,
                invocation_id,
                name: policy_name,
            }) => Fields::new()
                .opt(
                    "invocationId",
                    invocation_id.as_ref().map(durable_invocation_id),
                )
                .add("name", self.str_leaf(policy_name, Region::Customer))
                .build(),
            PublicOplogEntry::CardEventQueued(CardEventQueuedParams {
                timestamp: _,
                event,
            }) => Fields::new()
                .add("event", self.queued_card_event(event))
                .build(),
            PublicOplogEntry::CardInstalled(CardInstalledParams {
                timestamp: _,
                queued_event_index,
                card_id,
                wallet_generation,
            }) => Fields::new()
                .opt("queuedEventIndex", queued_event_index.as_ref().map(idx))
                .add("cardId", self.tok(card_id))
                .add("walletGeneration", self.uint(*wallet_generation))
                .build(),
            PublicOplogEntry::CardInstallFailed(CardInstallFailedParams {
                timestamp: _,
                queued_event_index,
                card_id,
                reason,
            }) => Fields::new()
                .add("queuedEventIndex", idx(queued_event_index))
                .add("cardId", self.tok(card_id))
                .add("reason", name(reason))
                .build(),
            PublicOplogEntry::CardRevoked(CardRevokedParams {
                timestamp: _,
                queued_event_index,
                card_id,
                wallet_generation,
            }) => Fields::new()
                .add("queuedEventIndex", idx(queued_event_index))
                .add("cardId", self.tok(card_id))
                .add("walletGeneration", self.uint(*wallet_generation))
                .build(),
            PublicOplogEntry::CardExpired(CardExpiredParams {
                timestamp: _,
                card_id,
                wallet_generation,
            }) => Fields::new()
                .add("cardId", self.tok(card_id))
                .add("walletGeneration", self.uint(*wallet_generation))
                .build(),
            PublicOplogEntry::CardDerived(CardDerivedParams {
                timestamp: _,
                card_id,
                parent_ids,
                wallet_generation,
            }) => Fields::new()
                .add("cardId", self.tok(card_id))
                .add("parentIds", self.tok_list(parent_ids))
                .add("walletGeneration", self.uint(*wallet_generation))
                .build(),
            PublicOplogEntry::CardTransferStarted(CardTransferStartedParams {
                timestamp: _,
                transfer_id,
                card_id,
                target_holder,
                source_wallet_generation,
            }) => Fields::new()
                .add("transferId", self.tok(transfer_id))
                .add("cardId", self.tok(card_id))
                .add("targetHolder", self.card_holder(target_holder))
                .add(
                    "sourceWalletGeneration",
                    self.uint(*source_wallet_generation),
                )
                .build(),
            PublicOplogEntry::CardTransferred(CardTransferredParams {
                timestamp: _,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                target_wallet_generation,
            }) => Fields::new()
                .add("transferId", self.tok(transfer_id))
                .add("sourceCardId", self.tok(source_card_id))
                .add("installedCardId", self.tok(installed_card_id))
                .add("targetHolder", self.card_holder(target_holder))
                .add(
                    "targetWalletGeneration",
                    self.uint(*target_wallet_generation),
                )
                .build(),
            PublicOplogEntry::CardRevokedCascade(CardRevokedCascadeParams {
                timestamp: _,
                revoked_card_ids,
                local_wallet_generation,
            }) => Fields::new()
                .add("revokedCardIds", self.tok_list(revoked_card_ids))
                .add("localWalletGeneration", self.uint(*local_wallet_generation))
                .build(),
            PublicOplogEntry::CardTransferConfirmed(CardTransferConfirmedParams {
                timestamp: _,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
            }) => Fields::new()
                .add("transferId", self.tok(transfer_id))
                .add("sourceCardId", self.tok(source_card_id))
                .add("installedCardId", self.tok(installed_card_id))
                .add("targetHolder", self.card_holder(target_holder))
                .build(),
            PublicOplogEntry::HostStreamFrame(HostStreamFrameParams {
                timestamp: _,
                parent_start_index,
                kind,
                payload,
            }) => Fields::new()
                .add("parentStartIndex", idx(parent_start_index))
                .add("kind", name(kind))
                .add("payload", self.customer(payload))
                .build(),
            PublicOplogEntry::ToolAttachmentRead(ToolAttachmentReadParams {
                timestamp: _,
                observation,
                payload,
            }) => Fields::new()
                .add("observation", self.customer(observation))
                .opt(
                    "payload",
                    payload.as_ref().map(|bytes| {
                        self.schemaless(
                            &golem_common::schema::conversion::binary_to_value(bytes.clone(), None),
                            Region::Customer,
                        )
                    }),
                )
                .build(),
            PublicOplogEntry::ToolAttachmentControl(ToolAttachmentControlParams {
                timestamp: _,
                attachment,
                transition,
            }) => Fields::new()
                .add("attachment", self.customer(attachment))
                .add("transition", self.customer(transition))
                .build(),
            PublicOplogEntry::StreamRegistered(StreamRegisteredParams {
                timestamp: _,
                record,
            })
            | PublicOplogEntry::StreamItems(StreamItemsParams {
                timestamp: _,
                record,
            })
            | PublicOplogEntry::StreamTerminal(StreamTerminalParams {
                timestamp: _,
                record,
            })
            | PublicOplogEntry::StreamSession(StreamSessionParams {
                timestamp: _,
                record,
            }) => Fields::new().add("record", self.customer(record)).build(),
            PublicOplogEntry::CompletionDiscarded(CompletionDiscardedParams {
                timestamp: _,
                start_index,
            })
            | PublicOplogEntry::CompletionDelivered(CompletionDeliveredParams {
                timestamp: _,
                start_index,
            }) => Fields::new().add("startIndex", idx(start_index)).build(),
            PublicOplogEntry::FilesystemOrderingPoint(FilesystemOrderingPointParams {
                timestamp: _,
                anchor,
                point,
            }) => Fields::new()
                .add("anchor", idx(anchor))
                .add("point", number(*point))
                .build(),
            PublicOplogEntry::SnapshotConfirmed(SnapshotConfirmedParams {
                timestamp: _,
                filesystem_snapshot,
            }) => Fields::new()
                .add("filesystemSnapshot", self.tok(filesystem_snapshot))
                .build(),
            PublicOplogEntry::PeriodicSnapshotRejections(PeriodicSnapshotRejectionsParams {
                timestamp: _,
                indexes,
            }) => Fields::new()
                .add("indexes", tuple(indexes.iter().map(idx).collect()))
                .build(),
            PublicOplogEntry::SpanClosed(SpanClosedParams {
                timestamp: _,
                resource_start_index,
                span_finished,
            }) => Fields::new()
                .opt("resourceStartIndex", resource_start_index.as_ref().map(idx))
                .add("spanFinished", self.span_finished(span_finished))
                .build(),
            PublicOplogEntry::SecretStandInCreated(SecretStandInCreatedParams {
                timestamp: _,
                secret,
            }) => Fields::new().add("secret", self.tok(secret)).build(),
            PublicOplogEntry::RpcWaiterRegistered(RpcWaiterRegisteredParams {
                timestamp: _,
                invocation_id,
                waiter_agent_id,
                waiter_environment_id,
                waiter_fingerprint,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .add("waiterAgentId", self.agent(waiter_agent_id))
                .add("waiterEnvironmentId", self.tok(waiter_environment_id))
                .add("waiterFingerprint", self.tok(waiter_fingerprint))
                .build(),
            PublicOplogEntry::RpcWaitersWoken(RpcWaitersWokenParams {
                timestamp: _,
                invocation_id,
            }) => Fields::new()
                .add("invocationId", self.tok(invocation_id))
                .build(),
            PublicOplogEntry::WebhookCreated(WebhookCreatedParams {
                timestamp: _,
                number: webhook_number,
                kind,
                options,
                creation_card_id,
            }) => Fields::new()
                .add("number", number(*webhook_number))
                .add("kind", name(kind))
                .add("methods", self.tok_list(&options.methods))
                .add("maxBodyBytes", self.uint(options.max_body_bytes))
                .add("bufferedCount", self.uint(options.buffered_count))
                .opt(
                    "creationCardId",
                    creation_card_id.as_ref().map(|id| self.tok(id)),
                )
                .build(),
            PublicOplogEntry::PromiseCreated(PromiseCreatedParams {
                timestamp: _,
                number: promise_number,
                schema,
                creating_invocation_id,
                creation_card_id,
            }) => Fields::new()
                .add("number", number(*promise_number))
                .add("schema", self.tok(schema))
                .add("creatingInvocationId", self.tok(creating_invocation_id))
                .opt(
                    "creationCardId",
                    creation_card_id.as_ref().map(|id| self.tok(id)),
                )
                .build(),
            PublicOplogEntry::WebhookClosed(WebhookClosedParams {
                timestamp: _,
                number: webhook_number,
            }) => Fields::new().add("number", number(*webhook_number)).build(),
            PublicOplogEntry::PromiseCompleted(PromiseCompletedParams {
                timestamp: _,
                number: promise_number,
                value,
            }) => Fields::new()
                .add("number", number(*promise_number))
                .add("value", self.customer(value))
                .build(),
            PublicOplogEntry::WebhookGate(WebhookGateParams {
                timestamp: _,
                number: webhook_number,
                open,
            }) => Fields::new()
                .add("number", number(*webhook_number))
                .add("open", flag(*open))
                .build(),
        };
        (body, provenance_unknown)
    }
}
