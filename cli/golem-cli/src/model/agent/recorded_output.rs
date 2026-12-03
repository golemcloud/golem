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

//! The recorded output of an agent, which `golem agent log` reads from the agent's oplog.

use crate::log::print_line;
use crate::model::agent::AgentLogStreamOptions;
use crate::model::agent::stream::AgentStreamEvent;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::TextOutput;
use colored::Colorize;
use colored::control::SHOULD_COLORIZE;
use golem_common::model::oplog::{LogLevel, PublicOplogEntry, PublicOplogPageEntry};
use golem_common::model::{InvocationId, Timestamp};
use serde::{Deserialize, Serialize};

/// One entry of an agent's recorded output: one write to stdout or stderr, or one
/// `wasi:logging` record, as the oplog recorded it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLogEntryView {
    pub oplog_index: u64,
    pub timestamp: Timestamp,
    pub kind: AgentLogEntryKind,
    /// The invocation that wrote the entry; absent for output written outside any invocation,
    /// and for an omitted entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<InvocationId>,
    pub level: String,
    pub context: String,
    pub message: String,
    /// The size of an omitted entry, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentLogEntryKind {
    Stdout,
    Stderr,
    Log,
    /// An entry that the page omitted because it is larger than the server limit.
    Omitted,
}

impl AgentLogEntryView {
    /// The view of an entry of a recorded-output page; `None` for an entry that is not a `Log`
    /// entry, which such a page does not hold.
    pub fn from_page_entry(entry: PublicOplogPageEntry) -> Option<Self> {
        match entry {
            PublicOplogPageEntry::Included(entry) => {
                let PublicOplogEntry::Log(log) = entry.entry else {
                    return None;
                };
                let (kind, level) = match log.level {
                    LogLevel::Stdout => (AgentLogEntryKind::Stdout, "STDOUT"),
                    LogLevel::Stderr => (AgentLogEntryKind::Stderr, "STDERR"),
                    LogLevel::Trace => (AgentLogEntryKind::Log, "TRACE"),
                    LogLevel::Debug => (AgentLogEntryKind::Log, "DEBUG"),
                    LogLevel::Info => (AgentLogEntryKind::Log, "INFO"),
                    LogLevel::Warn => (AgentLogEntryKind::Log, "WARN"),
                    LogLevel::Error => (AgentLogEntryKind::Log, "ERROR"),
                    LogLevel::Critical => (AgentLogEntryKind::Log, "CRITICAL"),
                };
                Some(Self {
                    oplog_index: entry.oplog_index.as_u64(),
                    timestamp: log.timestamp,
                    kind,
                    invocation_id: log.invocation_id,
                    level: level.to_string(),
                    context: log.context,
                    message: log.message,
                    size: None,
                })
            }
            PublicOplogPageEntry::Omitted(entry) => Some(Self {
                oplog_index: entry.oplog_index.as_u64(),
                timestamp: entry.timestamp,
                kind: AgentLogEntryKind::Omitted,
                invocation_id: None,
                level: String::new(),
                context: String::new(),
                message: String::new(),
                size: Some(entry.size),
            }),
        }
    }

    /// The lines of the entry as `golem agent stream` shows them.
    fn text_lines(&self) -> Vec<(AgentStreamEvent, String)> {
        let options = AgentLogStreamOptions {
            colors: SHOULD_COLORIZE.should_colorize(),
            show_timestamp: true,
            show_level: true,
            logs_only: false,
        };
        let event = |message: &str| match self.kind {
            AgentLogEntryKind::Stdout => AgentStreamEvent::stdout(self.timestamp, message, None),
            AgentLogEntryKind::Stderr => AgentStreamEvent::stderr(self.timestamp, message, None),
            AgentLogEntryKind::Log | AgentLogEntryKind::Omitted => AgentStreamEvent::log(
                self.timestamp,
                &self.level,
                self.context.clone(),
                message.to_string(),
                None,
            ),
        };
        if self.kind == AgentLogEntryKind::Omitted {
            let event = AgentStreamEvent::log(
                self.timestamp,
                "OMITTED",
                String::new(),
                format!(
                    "The entry at oplog index {index} has {size} bytes, more than an oplog page holds; read it with `golem agent oplog --from {index}`",
                    index = self.oplog_index,
                    size = self.size.unwrap_or_default(),
                ),
                None,
            );
            let text = event.render_text(&options);
            return vec![(event, text)];
        }
        self.message
            .lines()
            .map(|line| {
                let event = event(line);
                let text = event.render_text(&options);
                (event, text)
            })
            .collect()
    }
}

impl StructuredOutput for AgentLogEntryView {
    const KIND: &'static str = "agent.log";
}

impl TextOutput for AgentLogEntryView {
    fn log(&self) {
        for (event, text) in self.text_lines() {
            if SHOULD_COLORIZE.should_colorize() {
                let colored = match self.kind {
                    AgentLogEntryKind::Omitted => text.yellow(),
                    _ => match event.text_log_level() {
                        golem_common::model::LogLevel::Trace => text.blue(),
                        golem_common::model::LogLevel::Debug => text.green(),
                        golem_common::model::LogLevel::Info => text.white(),
                        golem_common::model::LogLevel::Warn => text.yellow(),
                        golem_common::model::LogLevel::Error => text.red(),
                        golem_common::model::LogLevel::Critical => text.red().bold(),
                    },
                };
                print_line(colored);
            } else {
                print_line(text);
            }
        }
    }
}

/// One page of an agent's recorded output, which `golem agent log --page` emits. Each entry is
/// the `agent.log` document that `golem agent log` streams for it, so the entries of every page,
/// in order, are the stream.
#[derive(Debug, Clone, Serialize)]
pub struct AgentLogPageView {
    #[serde(serialize_with = "serialize_log_documents")]
    pub entries: Vec<AgentLogEntryView>,
    /// The cursor of the next page, when the oplog has entries after this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

fn serialize_log_documents<S: serde::Serializer>(
    entries: &[AgentLogEntryView],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::{Error, SerializeSeq};
    let mut documents = serializer.serialize_seq(Some(entries.len()))?;
    for entry in entries {
        let document = crate::model::cli_output::to_structured_output_value(entry.clone())
            .map_err(S::Error::custom)?;
        documents.serialize_element(&document)?;
    }
    documents.end()
}

impl StructuredOutput for AgentLogPageView {
    const KIND: &'static str = "agent.log-page";
}

impl TextOutput for AgentLogPageView {
    fn log(&self) {
        for entry in &self.entries {
            entry.log();
        }
        if let Some(cursor) = &self.cursor {
            print_line("");
            print_line(format!("Cursor of the next page: {cursor}"));
        }
    }
}
