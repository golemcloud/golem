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
use crate::model::text_format::*;
use crate::timeline::{TimelineEntry, TimelineEvent, TimelinePage};
use serde::Serialize;

/// One page of a timeline, as `agent timeline` and `invocation timeline` print it.
#[derive(Debug, Clone, Serialize)]
pub struct TimelinePageView {
    pub entries: Vec<TimelineEntry>,
    /// The cursor of the next page, when the oplog has entries after this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl From<TimelinePage> for TimelinePageView {
    fn from(page: TimelinePage) -> Self {
        Self {
            entries: page.entries,
            cursor: page.cursor.map(|cursor| cursor.to_string()),
        }
    }
}

impl TextOutput for TimelinePageView {
    fn log(&self) {
        let mut table = new_table_full_condensed(vec![
            Column::new("Index").fixed(),
            Column::new("Time").fixed(),
            Column::new("Invocation").fixed(),
            Column::new("Event"),
        ]);
        for entry in &self.entries {
            table.add_row(vec![
                entry.oplog_index.to_string(),
                entry.timestamp.to_string(),
                // The agent is the command's target; its ID is the prefix of the invocation ID.
                entry
                    .invocation_id
                    .as_deref()
                    .and_then(|id| id.rsplit_once('.'))
                    .map(|(_, uuid)| uuid.to_string())
                    .unwrap_or_default(),
                describe(&entry.event),
            ]);
        }
        log_table(table);
        if let Some(cursor) = &self.cursor {
            logln("");
            logln(format!(
                "Next page: --cursor {}",
                format_message_highlight(cursor)
            ));
        }
    }
}

fn describe(event: &TimelineEvent) -> String {
    match event {
        TimelineEvent::Invocation {
            phase,
            operation,
            caller,
            error,
        } => {
            let mut text = serde_json::to_value(phase)
                .ok()
                .and_then(|phase| phase.as_str().map(str::to_string))
                .unwrap_or_default();
            if let Some(operation) = operation {
                text.push_str(&format!(" {operation}"));
            }
            if let Some(caller) = caller {
                text.push_str(&format!(" by {}", caller.original));
            }
            if let Some(error) = error {
                text.push_str(&format!(": {error}"));
            }
            text
        }
        TimelineEvent::Wait { function } => format!("wait {function}"),
        TimelineEvent::Call { function } => format!("call {function}"),
        TimelineEvent::Control { action, actor } => {
            format!("control {action} by {}", actor.original)
        }
        TimelineEvent::Error { error } => format!("error: {error}"),
    }
}

/// One page of the timeline of an agent.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct AgentTimelineView(pub TimelinePageView);

impl StructuredOutput for AgentTimelineView {
    const KIND: &'static str = "agent.timeline";
}

impl TextOutput for AgentTimelineView {
    fn log(&self) {
        self.0.log()
    }
}

/// One page of the timeline of an invocation.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct InvocationTimelineView(pub TimelinePageView);

impl StructuredOutput for InvocationTimelineView {
    const KIND: &'static str = "invocation.timeline";
}

impl TextOutput for InvocationTimelineView {
    fn log(&self) {
        self.0.log()
    }
}
