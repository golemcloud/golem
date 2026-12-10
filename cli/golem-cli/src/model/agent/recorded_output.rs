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
use crate::model::agent::stream::{AgentStreamEvent, OutputLines, print_colored_line};
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::TextOutput;
use colored::control::SHOULD_COLORIZE;
use golem_common::model::oplog::{LogLevel, OplogCursor, PublicOplogEntry, PublicOplogPageEntry};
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

    /// The entries of a page of a read of the whole recorded output that lie at or before `end`,
    /// the last oplog index when the read started, and the cursor of the next page when that page
    /// starts at or before `end`. The read stops at `end`, so output that the agent writes while
    /// the read runs does not make the read longer.
    pub fn page_up_to(
        entries: Vec<PublicOplogPageEntry>,
        next: Option<OplogCursor>,
        end: u64,
    ) -> (Vec<Self>, Option<OplogCursor>) {
        let entries = entries
            .into_iter()
            .filter_map(Self::from_page_entry)
            .take_while(|entry| entry.oplog_index <= end)
            .collect();
        (entries, next.filter(|next| next.next_oplog_index <= end))
    }
}

/// The text of an agent's recorded output as `golem agent stream` shows it: the writes to stdout
/// and stderr assembled into lines, each line with the invocation that wrote it. A line that a
/// write leaves open stays pending until a later write completes it or `finish` shows it, so one
/// instance assembles the lines of all pages of a read.
pub struct AgentLogText {
    agent_name: Option<String>,
    options: AgentLogStreamOptions,
    stdout: OutputLines,
    stderr: OutputLines,
}

impl AgentLogText {
    /// `agent_name` is the agent's display form, which the invocation IDs show as in
    /// `golem agent stream`; without it they show only the invocation ID.
    pub fn new(agent_name: Option<String>) -> Self {
        Self {
            agent_name,
            options: AgentLogStreamOptions {
                colors: SHOULD_COLORIZE.should_colorize(),
                show_timestamp: true,
                show_level: true,
                logs_only: false,
            },
            stdout: OutputLines::default(),
            stderr: OutputLines::default(),
        }
    }

    /// Prints the lines that the entry completes.
    pub fn print(&mut self, entry: &AgentLogEntryView) {
        let lines = self.lines(entry);
        self.print_lines(lines);
    }

    /// Prints the lines that are still pending.
    pub fn finish(&mut self) {
        let lines = self.finish_lines();
        self.print_lines(lines);
    }

    fn print_lines(&self, lines: Vec<(golem_common::model::LogLevel, AgentStreamEvent)>) {
        for (level, event) in lines {
            print_colored_line(
                level,
                &event.render_text(&self.options),
                self.options.colors,
            );
        }
    }

    /// The lines that the entry completes, each with the level that colors it.
    fn lines(
        &mut self,
        entry: &AgentLogEntryView,
    ) -> Vec<(golem_common::model::LogLevel, AgentStreamEvent)> {
        let invocation_id = entry
            .invocation_id
            .as_ref()
            .map(|id| match &self.agent_name {
                Some(agent_name) => format!("{agent_name}.{id}"),
                None => id.to_string(),
            });
        let timestamp = entry.timestamp;
        let colored = |event: AgentStreamEvent| (event.text_log_level(), event);
        match entry.kind {
            AgentLogEntryKind::Stdout => {
                self.stdout.last_timestamp = timestamp;
                self.stdout
                    .write(&entry.message, invocation_id)
                    .into_iter()
                    .map(|(line, id)| colored(AgentStreamEvent::stdout(timestamp, &line, id)))
                    .collect()
            }
            AgentLogEntryKind::Stderr => {
                self.stderr.last_timestamp = timestamp;
                self.stderr
                    .write(&entry.message, invocation_id)
                    .into_iter()
                    .map(|(line, id)| colored(AgentStreamEvent::stderr(timestamp, &line, id)))
                    .collect()
            }
            AgentLogEntryKind::Log => vec![colored(AgentStreamEvent::log(
                timestamp,
                &entry.level,
                entry.context.clone(),
                entry.message.clone(),
                invocation_id,
            ))],
            AgentLogEntryKind::Omitted => {
                // The omitted entry can hold the rest of a pending line, so the pending lines end
                // before it and no line joins the text on both sides of it.
                let mut lines = self.finish_lines();
                lines.push((
                    golem_common::model::LogLevel::Warn,
                    AgentStreamEvent::log(
                        timestamp,
                        "OMITTED",
                        String::new(),
                        format!(
                            "The entry at oplog index {index} has {size} bytes, more than an oplog page holds; read it with `golem agent oplog --from {index}`",
                            index = entry.oplog_index,
                            size = entry.size.unwrap_or_default(),
                        ),
                        None,
                    ),
                ));
                lines
            }
        }
    }

    fn finish_lines(&mut self) -> Vec<(golem_common::model::LogLevel, AgentStreamEvent)> {
        let mut lines = Vec::new();
        if let Some((line, id)) = self.stdout.flush() {
            let event = AgentStreamEvent::stdout(self.stdout.last_timestamp, &line, id);
            lines.push((event.text_log_level(), event));
        }
        if let Some((line, id)) = self.stderr.flush() {
            let event = AgentStreamEvent::stderr(self.stderr.last_timestamp, &line, id);
            lines.push((event.text_log_level(), event));
        }
        lines
    }
}

impl StructuredOutput for AgentLogEntryView {
    const KIND: &'static str = "agent.log";
}

impl TextOutput for AgentLogEntryView {
    fn log(&self) {
        let mut text = AgentLogText::new(None);
        text.print(self);
        text.finish();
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
    /// The agent's display form, which the text output shows with the invocation IDs.
    #[serde(skip)]
    pub agent_name: Option<String>,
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
        let mut text = AgentLogText::new(self.agent_name.clone());
        for entry in &self.entries {
            text.print(entry);
        }
        text.finish();
        if let Some(cursor) = &self.cursor {
            print_line("");
            print_line(format!("Cursor of the next page: {cursor}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::oplog::{OmittedOplogEntry, OplogIndex, PublicOplogEntryAttribution};
    use test_r::test;

    fn omitted(oplog_index: u64) -> PublicOplogPageEntry {
        PublicOplogPageEntry::Omitted(OmittedOplogEntry {
            oplog_index: OplogIndex::from_u64(oplog_index),
            attribution: PublicOplogEntryAttribution::agent(),
            timestamp: Timestamp::now_utc(),
            entry_type: "Log".to_string(),
            size: 1,
            component_revision: ComponentRevision::INITIAL,
        })
    }

    fn cursor(next_oplog_index: u64) -> OplogCursor {
        OplogCursor {
            next_oplog_index,
            current_component_revision: 0,
            query_hash: String::new(),
        }
    }

    #[test]
    fn a_read_of_the_whole_output_stops_at_the_end_of_the_oplog_when_it_started() {
        let (entries, next) = AgentLogEntryView::page_up_to(
            vec![omitted(3), omitted(7), omitted(9)],
            Some(cursor(10)),
            7,
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            vec![3, 7],
            "entries written after the read started are not shown"
        );
        assert!(next.is_none(), "the read does not go on past its end");

        let (entries, next) = AgentLogEntryView::page_up_to(vec![omitted(3)], Some(cursor(8)), 8);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            next.map(|next| next.next_oplog_index),
            Some(8),
            "the read goes on while the next page starts at or before its end"
        );
    }

    #[test]
    fn a_cursor_is_refused_without_page() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            <crate::command::GolemCliCommand as Parser>::try_parse_from(
                ["golem", "agent", "log", "CounterAgent(\"c\")"]
                    .iter()
                    .chain(args),
            )
        };

        let error = parse(&["--cursor", "7-0-"])
            .expect_err("a cursor without --page would be ignored, so it must be refused");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{error}"
        );
        parse(&["--page", "--cursor", "7-0-"]).expect("a cursor with --page reads the next page");
    }

    #[test]
    fn a_log_record_without_a_message_shows_one_line() {
        let entry = AgentLogEntryView {
            oplog_index: 5,
            timestamp: Timestamp::now_utc(),
            kind: AgentLogEntryKind::Log,
            invocation_id: None,
            level: "ERROR".to_string(),
            context: "alarm".to_string(),
            message: String::new(),
            size: None,
        };
        let lines = AgentLogText::new(None).lines(&entry);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].1.context, "alarm", "{lines:?}");
    }

    #[test]
    fn the_text_assembles_the_writes_of_an_invocation_into_lines_across_pages() {
        let (a, b) = (
            InvocationId(uuid::Uuid::new_v4()),
            InvocationId(uuid::Uuid::new_v4()),
        );
        let write = |kind, message: &str, invocation_id: InvocationId| AgentLogEntryView {
            oplog_index: 1,
            timestamp: Timestamp::now_utc(),
            kind,
            invocation_id: Some(invocation_id),
            level: String::new(),
            context: String::new(),
            message: message.to_string(),
            size: None,
        };
        let shown = |lines: Vec<(golem_common::model::LogLevel, AgentStreamEvent)>| {
            lines
                .into_iter()
                .map(|(_, event)| (event.message, event.invocation_id))
                .collect::<Vec<_>>()
        };
        let label = |id: &InvocationId| Some(format!("Counter(\"c\").{id}"));
        let mut text = AgentLogText::new(Some("Counter(\"c\")".to_string()));

        // The first page ends inside a line of invocation A.
        assert_eq!(
            shown(text.lines(&write(AgentLogEntryKind::Stdout, "hel", a))),
            vec![]
        );
        assert_eq!(
            shown(text.lines(&write(AgentLogEntryKind::Stdout, "lo\nwor", a))),
            vec![("hello".to_string(), label(&a))]
        );
        assert_eq!(
            shown(text.lines(&write(AgentLogEntryKind::Stderr, "oops", b))),
            vec![]
        );
        // The second page completes it.
        assert_eq!(
            shown(text.lines(&write(AgentLogEntryKind::Stdout, "ld\n", a))),
            vec![("world".to_string(), label(&a))]
        );
        assert_eq!(
            shown(text.finish_lines()),
            vec![("oops".to_string(), label(&b))],
            "the end of the read shows the line that no write completed"
        );
    }

    #[test]
    fn an_omitted_entry_ends_the_pending_lines() {
        let a = InvocationId(uuid::Uuid::new_v4());
        let entry = |kind, message: &str| AgentLogEntryView {
            oplog_index: 1,
            timestamp: Timestamp::now_utc(),
            kind,
            invocation_id: (kind != AgentLogEntryKind::Omitted).then_some(a),
            level: String::new(),
            context: String::new(),
            message: message.to_string(),
            size: (kind == AgentLogEntryKind::Omitted).then_some(1_000_000),
        };
        let mut text = AgentLogText::new(None);
        let mut shown = Vec::new();
        for (kind, message) in [
            (AgentLogEntryKind::Stdout, "hel"),
            (AgentLogEntryKind::Stderr, "err"),
            (AgentLogEntryKind::Omitted, ""),
            (AgentLogEntryKind::Stdout, "lo\n"),
        ] {
            shown.extend(
                text.lines(&entry(kind, message))
                    .into_iter()
                    .map(|(_, event)| {
                        let message = if event.level == "OMITTED" {
                            String::new()
                        } else {
                            event.message
                        };
                        (event.level, message)
                    }),
            );
        }
        assert_eq!(
            shown,
            [
                ("STDOUT", "hel"),
                ("STDERR", "err"),
                ("OMITTED", ""),
                ("STDOUT", "lo")
            ]
            .map(|(level, message)| (level.to_string(), message.to_string())),
            "the text before the omitted entry does not join the text after it"
        );
    }
}
