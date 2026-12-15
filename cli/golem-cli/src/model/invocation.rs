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

use crate::log::logln;
use crate::model::cli_output::StructuredOutput;
use crate::model::masking::Masked;
use crate::model::text_format::*;
use golem_client::model::{
    Invocation, InvocationOutcome, InvocationPage, InvocationState, InvocationSummary,
};
use serde::ser::{SerializeStruct, Serializer};
use serde_derive::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct InvocationGetView(pub Invocation);

impl serde::Serialize for InvocationGetView {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serializer
            .serialize_struct("Invocation", if self.0.caller.is_some() { 3 } else { 2 })?;
        value.serialize_field("summary", &self.0.summary)?;
        value.serialize_field("result", &self.0.result)?;
        if let Some(caller) = &self.0.caller {
            value.serialize_field("caller", caller)?;
        }
        value.end()
    }
}

impl Masked for InvocationGetView {}

impl MessageWithFields for InvocationGetView {
    fn message(&self) -> String {
        format!(
            "Invocation {} is {}",
            format_message_highlight(&self.0.summary.invocation_id),
            format_message_highlight(&self.0.summary.state.to_string())
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        let mut fields = summary_fields(&self.0.summary);
        if let Some(caller) = &self.0.caller {
            fields.push((
                "Caller".to_string(),
                crate::model::agent::oplog::render_caller_lines("", caller).join("\n"),
            ));
        }
        fields.extend(outcome_fields(&self.0.result));
        fields
    }
}

impl StructuredOutput for InvocationGetView {
    const KIND: &'static str = "invocation.get";
}

/// Every invocation that an idempotency key selects, each with its operation: the same key
/// used for several operations of an agent gives several invocations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationGetMatchesView {
    pub invocations: Vec<InvocationGetView>,
}

impl Masked for InvocationGetMatchesView {}

impl StructuredOutput for InvocationGetMatchesView {
    const KIND: &'static str = "invocation.get-matches";
}

impl TextOutput for InvocationGetMatchesView {
    fn log(&self) {
        for (index, invocation) in self.invocations.iter().enumerate() {
            if index > 0 {
                logln("");
            }
            invocation.log();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationListView(pub InvocationPage);

impl StructuredOutput for InvocationListView {
    const KIND: &'static str = "invocation.list";
}

impl TextOutput for InvocationListView {
    fn log(&self) {
        let mut table = new_table_full_condensed(vec![
            Column::new("Invocation ID").fixed(),
            Column::new("State").fixed(),
            Column::new("Kind").fixed(),
            Column::new("Operation").fixed(),
            Column::new("Changed at").fixed(),
        ]);
        for invocation in &self.0.invocations {
            table.add_row(vec![
                invocation.invocation_id.clone(),
                invocation.state.to_string(),
                invocation
                    .kind
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                invocation.operation.clone().unwrap_or_default(),
                invocation.changed_at.to_string(),
            ]);
        }
        log_table(table);
        if let Some(cursor) = &self.0.next_cursor {
            logln("");
            logln(format!(
                "Next page: --cursor {}",
                format_message_highlight(cursor)
            ));
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationCancelView(pub InvocationSummary);

impl Masked for InvocationCancelView {}

impl MessageWithFields for InvocationCancelView {
    fn message(&self) -> String {
        let id = format_message_highlight(&self.0.invocation_id);
        let state = format_message_highlight(&self.0.state.to_string());
        match self.0.state {
            InvocationState::Cancelled => format!("Cancelled invocation {id}"),
            InvocationState::Completed
            | InvocationState::BackgroundFailed
            | InvocationState::Failed => {
                if self.0.cancel_requested {
                    format!(
                        "Invocation {id} is {state}; the cancel request reaches its background work, which still runs"
                    )
                } else {
                    format!("Invocation {id} is {state} and was not cancelled")
                }
            }
            _ => format!("Requested the cancellation of invocation {id}, which is {state}"),
        }
    }

    fn fields(&self) -> Vec<(String, String)> {
        summary_fields(&self.0)
    }
}

impl StructuredOutput for InvocationCancelView {
    const KIND: &'static str = "invocation.cancel";
}

/// The new invocation that `golem invocation retry` made.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationRetryView(pub crate::invocation_retry::RetriedInvocation);

impl Masked for InvocationRetryView {}

impl MessageWithFields for InvocationRetryView {
    fn message(&self) -> String {
        format!(
            "Retried invocation {} as {}",
            format_message_highlight(&self.0.original_invocation_id),
            format_message_highlight(&self.0.invocation_id)
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        let mut fields = vec![
            (
                "Invocation ID".to_string(),
                format_main_id(&self.0.invocation_id),
            ),
            (
                "Idempotency key".to_string(),
                self.0.idempotency_key.clone(),
            ),
        ];
        fields.extend(outcome_fields(&self.0.result));
        fields
    }
}

impl StructuredOutput for InvocationRetryView {
    const KIND: &'static str = "invocation.retry";
}

fn summary_fields(summary: &InvocationSummary) -> Vec<(String, String)> {
    let mut fields = FieldsBuilder::new();
    fields
        .fmt_field("Invocation ID", &summary.invocation_id, format_main_id)
        .fmt_field("Agent", &summary.agent_id, format_id)
        .fmt_field("Environment ID", &summary.environment_id, format_id)
        .fmt_field("State", &summary.state, ToString::to_string)
        .fmt_field_option("Kind", &summary.kind, ToString::to_string)
        .fmt_field_option("Operation", &summary.operation, ToString::to_string)
        .fmt_field_option("Accepted at", &summary.accepted_at, ToString::to_string)
        .fmt_field(
            "Cancel requested",
            &summary.cancel_requested,
            ToString::to_string,
        )
        .fmt_field("Changed at", &summary.changed_at, ToString::to_string);
    fields.build()
}

/// The result or the error of an invocation outcome.
fn outcome_fields(result: &Option<InvocationOutcome>) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    match result {
        Some(InvocationOutcome::Method(method)) => fields.push((
            "Result".to_string(),
            pretty_json(
                &serde_json::to_value(&method.value)
                    .ok()
                    .and_then(|mut value| value.get_mut("value").map(serde_json::Value::take)),
            ),
        )),
        Some(InvocationOutcome::Tool(tool)) => fields.push((
            "Result".to_string(),
            pretty_json(&serde_json::to_value(&tool.result).ok()),
        )),
        Some(InvocationOutcome::Failure(failure)) => {
            fields.push(("Error".to_string(), format_error(&failure.error)))
        }
        Some(InvocationOutcome::BackgroundFailure(failure)) => {
            if let Some(value) = &failure.value {
                fields.push((
                    "Result".to_string(),
                    pretty_json(
                        &serde_json::to_value(value).ok().and_then(|mut value| {
                            value.get_mut("value").map(serde_json::Value::take)
                        }),
                    ),
                ));
            }
            fields.push(("Error".to_string(), format_error(&failure.error)))
        }
        None => {}
    }
    fields
}

fn pretty_json(value: &Option<serde_json::Value>) -> String {
    value
        .as_ref()
        .and_then(|value| serde_json::to_string_pretty(value).ok())
        .unwrap_or_default()
}

/// The call tree below an invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationTraceView(pub crate::call_tree::CallTree);

impl StructuredOutput for InvocationTraceView {
    const KIND: &'static str = "invocation.trace";
}

impl TextOutput for InvocationTraceView {
    fn log(&self) {
        log_trace_node(&self.0.root, "");
        if !self.0.complete {
            logln("");
            logln(format_warn(
                "The trace reached --max-nodes; the nodes marked partial can have more calls",
            ));
        }
    }
}

fn log_trace_node(node: &crate::call_tree::CallTreeNode, indent: &str) {
    let mut line = indent.to_string();
    if let Some(call) = node.call {
        line.push_str(&format!("[{}] ", enum_text(&call)));
    }
    match &node.invocation_id {
        Some(invocation_id) => line.push_str(&format_message_highlight(invocation_id)),
        None => line.push_str(&format_id(&node.agent_id)),
    }
    if let Some(operation) = &node.operation {
        line.push_str(&format!(" {operation}"));
    }
    if let Some(start_index) = node.start_index {
        line.push_str(&format!(" @{start_index}"));
    }
    if node.state != crate::call_tree::CallTreeNodeState::Read {
        line.push_str(&format!(" ({})", format_warn(&enum_text(&node.state))));
    }
    logln(line);
    let indent = format!("{indent}  ");
    for child in &node.children {
        log_trace_node(child, &indent);
    }
}

/// The serialized name of a unit enum value.
fn enum_text(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}
