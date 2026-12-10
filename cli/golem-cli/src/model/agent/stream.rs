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

use crate::log::print_line;
use crate::model::agent::AgentLogStreamOptions;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::format_stderr;
use colored::Colorize;
use golem_common::model::{LogLevel, Timestamp};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStreamEvent {
    pub timestamp: Timestamp,
    pub kind: AgentStreamEventKind,
    pub level: String,
    pub context: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_name: Option<String>,
    /// The invocation that produced the event, as `<agent-id>.<uuid>`. Output written outside
    /// an invocation, such as during initialization, has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_of_missed_messages: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl StructuredOutput for AgentStreamEvent {
    const KIND: &'static str = "agent.stream";
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentStreamEventKind {
    Log,
    Stdout,
    Stderr,
    StreamClosed,
    StreamError,
    InvocationStarted,
    InvocationFinished,
    MissedMessages,
}

impl AgentStreamEvent {
    pub fn new(
        timestamp: Timestamp,
        kind: AgentStreamEventKind,
        level: impl Into<String>,
        context: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            timestamp,
            kind,
            level: level.into(),
            context: context.into(),
            message: message.into(),
            function_name: None,
            invocation_id: None,
            number_of_missed_messages: None,
            error: None,
        }
    }

    pub fn log(
        timestamp: Timestamp,
        level: &str,
        context: String,
        message: String,
        invocation_id: Option<String>,
    ) -> Self {
        Self::new(
            timestamp,
            AgentStreamEventKind::Log,
            level,
            context,
            message,
        )
        .with_invocation_id(invocation_id)
    }

    pub fn stdout(timestamp: Timestamp, message: &str, invocation_id: Option<String>) -> Self {
        Self::new(
            timestamp,
            AgentStreamEventKind::Stdout,
            "STDOUT",
            "",
            message,
        )
        .with_invocation_id(invocation_id)
    }

    pub fn stderr(timestamp: Timestamp, message: &str, invocation_id: Option<String>) -> Self {
        Self::new(
            timestamp,
            AgentStreamEventKind::Stderr,
            "STDERR",
            "",
            message,
        )
        .with_invocation_id(invocation_id)
    }

    fn with_invocation_id(mut self, invocation_id: Option<String>) -> Self {
        self.invocation_id = invocation_id;
        self
    }

    pub fn stream_closed(timestamp: Timestamp) -> Self {
        Self::new(
            timestamp,
            AgentStreamEventKind::StreamClosed,
            "STREAM",
            "",
            "Stream closed",
        )
    }

    pub fn stream_error(timestamp: Timestamp, error: impl ToString) -> Self {
        let error = error.to_string();
        let mut event = Self::new(
            timestamp,
            AgentStreamEventKind::StreamError,
            "WARN",
            "",
            format!("Stream failed with error: {error}"),
        );
        event.error = Some(error);
        event
    }

    pub fn invocation_started(
        timestamp: Timestamp,
        function_name: String,
        invocation_id: String,
    ) -> Self {
        let mut event = Self::new(
            timestamp,
            AgentStreamEventKind::InvocationStarted,
            "TRACE",
            "",
            "Invocation started",
        );
        event.function_name = Some(function_name);
        event.invocation_id = Some(invocation_id);
        event
    }

    pub fn invocation_finished(
        timestamp: Timestamp,
        function_name: String,
        invocation_id: String,
    ) -> Self {
        let mut event = Self::new(
            timestamp,
            AgentStreamEventKind::InvocationFinished,
            "TRACE",
            "",
            "Invocation finished",
        );
        event.function_name = Some(function_name);
        event.invocation_id = Some(invocation_id);
        event
    }

    pub fn missed_messages(timestamp: Timestamp, number_of_missed_messages: u64) -> Self {
        let mut event = Self::new(
            timestamp,
            AgentStreamEventKind::MissedMessages,
            "WARN",
            "",
            format!(
                "Stream output fell behind the server and {number_of_missed_messages} messages were missed"
            ),
        );
        event.number_of_missed_messages = Some(number_of_missed_messages);
        event
    }

    pub fn text_log_level(&self) -> LogLevel {
        match self.kind {
            AgentStreamEventKind::Log => match self.level.as_str() {
                "TRACE" => LogLevel::Trace,
                "DEBUG" => LogLevel::Debug,
                "INFO" => LogLevel::Info,
                "WARN" => LogLevel::Warn,
                "ERROR" => LogLevel::Error,
                "CRITICAL" => LogLevel::Critical,
                _ => LogLevel::Info,
            },
            AgentStreamEventKind::Stdout => LogLevel::Info,
            AgentStreamEventKind::Stderr => LogLevel::Error,
            AgentStreamEventKind::StreamClosed => LogLevel::Debug,
            AgentStreamEventKind::StreamError | AgentStreamEventKind::MissedMessages => {
                LogLevel::Warn
            }
            AgentStreamEventKind::InvocationStarted | AgentStreamEventKind::InvocationFinished => {
                LogLevel::Trace
            }
        }
    }

    pub fn render_text(&self, options: &AgentLogStreamOptions) -> String {
        let mut result = String::new();
        if options.show_timestamp {
            result.push_str(&format!("[{}] ", self.timestamp));
        }
        if options.show_level {
            let level = self.text_level_label();
            result.push('[');
            result.push_str(level);
            for _ in level.len()..8 {
                result.push(' ');
            }
            result.push_str("] ");
        }
        if !options.logs_only
            && matches!(
                self.kind,
                AgentStreamEventKind::Log
                    | AgentStreamEventKind::Stdout
                    | AgentStreamEventKind::Stderr
            )
            && let Some(invocation_id) = &self.invocation_id
        {
            result.push_str(&format!("[{invocation_id}] "));
        }
        if options.colors && matches!(self.kind, AgentStreamEventKind::Stderr) {
            result.push_str(&format_stderr(&self.text_message()))
        } else {
            result.push_str(&self.text_message());
        }
        result
    }

    fn text_level_label(&self) -> &str {
        match self.kind {
            AgentStreamEventKind::Log => &self.level,
            AgentStreamEventKind::Stdout => "STDOUT",
            AgentStreamEventKind::Stderr => "STDERR",
            AgentStreamEventKind::StreamClosed
            | AgentStreamEventKind::StreamError
            | AgentStreamEventKind::MissedMessages => "STREAM",
            AgentStreamEventKind::InvocationStarted | AgentStreamEventKind::InvocationFinished => {
                "INVOKE"
            }
        }
    }

    fn text_message(&self) -> String {
        match self.kind {
            AgentStreamEventKind::Log => format!("[{}] {}", self.context, self.message),
            AgentStreamEventKind::Stdout
            | AgentStreamEventKind::Stderr
            | AgentStreamEventKind::StreamClosed
            | AgentStreamEventKind::StreamError
            | AgentStreamEventKind::MissedMessages => self.message.clone(),
            AgentStreamEventKind::InvocationStarted => format!(
                "STARTED  {} ({})",
                self.function_name.as_deref().unwrap_or_default(),
                self.invocation_id.as_deref().unwrap_or_default()
            ),
            AgentStreamEventKind::InvocationFinished => format!(
                "FINISHED {} ({})",
                self.function_name.as_deref().unwrap_or_default(),
                self.invocation_id.as_deref().unwrap_or_default()
            ),
        }
    }
}

/// The writes to one output stream of an agent, stdout or stderr, assembled into the lines that
/// `golem agent stream` and `golem agent log` show.
pub struct OutputLines {
    pending: String,
    pending_invocation_id: Option<String>,
    /// The time of the last write, which the pending line shows when it is flushed.
    pub last_timestamp: Timestamp,
}

impl Default for OutputLines {
    fn default() -> Self {
        Self {
            pending: String::new(),
            pending_invocation_id: None,
            last_timestamp: Timestamp::now_utc(),
        }
    }
}

impl OutputLines {
    /// Splits a write into complete lines, each with its invocation ID. A line split across
    /// several writes of one invocation keeps the invocation ID of the write that started it; a
    /// pending line of another invocation is completed first. An unterminated last line stays
    /// pending.
    pub fn write(
        &mut self,
        message: &str,
        invocation_id: Option<String>,
    ) -> Vec<(String, Option<String>)> {
        let mut complete = Vec::new();
        if !self.pending.is_empty() && self.pending_invocation_id != invocation_id {
            complete.push((
                std::mem::take(&mut self.pending),
                self.pending_invocation_id.take(),
            ));
        }
        let continues_pending = !self.pending.is_empty();
        let lines = message.lines().collect::<Vec<_>>();
        for (idx, line) in lines.iter().enumerate() {
            let stays_pending = idx == lines.len() - 1 && !message.ends_with('\n');
            if idx == 0 && continues_pending {
                self.pending.push_str(line);
                if !stays_pending {
                    complete.push((
                        std::mem::take(&mut self.pending),
                        self.pending_invocation_id.take(),
                    ));
                }
            } else if stays_pending {
                self.pending = line.to_string();
                self.pending_invocation_id = invocation_id.clone();
            } else {
                complete.push((line.to_string(), invocation_id.clone()));
            }
        }
        complete
    }

    /// The pending line, which no write completed yet.
    pub fn flush(&mut self) -> Option<(String, Option<String>)> {
        (!self.pending.is_empty()).then(|| {
            (
                std::mem::take(&mut self.pending),
                self.pending_invocation_id.take(),
            )
        })
    }
}

/// Prints a line of agent output, colored by its level when `colors` is set.
pub fn print_colored_line(level: LogLevel, line: &str, colors: bool) {
    if colors {
        let colored = match level {
            LogLevel::Trace => line.blue(),
            LogLevel::Debug => line.green(),
            LogLevel::Info => line.white(),
            LogLevel::Warn => line.yellow(),
            LogLevel::Error => line.red(),
            LogLevel::Critical => line.red().bold(),
        };
        print_line(colored);
    } else {
        print_line(line);
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentStreamEvent, AgentStreamEventKind, OutputLines};
    use crate::model::agent::AgentLogStreamOptions;
    use golem_common::model::Timestamp;
    use std::str::FromStr;
    use test_r::test;

    #[test]
    fn agent_stream_event_contains_common_and_extra_fields() {
        let timestamp = Timestamp::from_str("2026-01-01T00:00:00Z").unwrap();
        let event = AgentStreamEvent::new(
            timestamp,
            AgentStreamEventKind::InvocationStarted,
            "TRACE",
            "",
            "Invocation started",
        );
        let event = AgentStreamEvent {
            function_name: Some("run".to_string()),
            ..event
        };
        let event = serde_json::to_value(event).unwrap();

        assert_eq!(event["kind"], "invocation-started");
        assert_eq!(event["level"], "TRACE");
        assert_eq!(event["message"], "Invocation started");
        assert_eq!(event["functionName"], "run");
    }

    #[test]
    fn agent_stream_event_renders_text_with_prefix() {
        let timestamp = Timestamp::from_str("2026-01-01T00:00:00Z").unwrap();
        let event = AgentStreamEvent::stdout(timestamp, "hello", None);

        assert_eq!(
            event.render_text(&AgentLogStreamOptions {
                colors: false,
                show_timestamp: true,
                show_level: true,
                logs_only: false,
            }),
            "[2026-01-01T00:00:00.000Z] [STDOUT  ] hello"
        );

        let invocation_id = "Counter(\"a.b\").0f0e0d0c-0b0a-4908-8706-050403020100";
        let event = AgentStreamEvent::stdout(timestamp, "hello", Some(invocation_id.to_string()));
        let options = AgentLogStreamOptions {
            colors: false,
            show_timestamp: false,
            show_level: true,
            logs_only: false,
        };
        assert_eq!(
            event.render_text(&options),
            format!("[STDOUT  ] [{invocation_id}] hello")
        );
        assert_eq!(
            event.render_text(&AgentLogStreamOptions {
                logs_only: true,
                ..options
            }),
            "[STDOUT  ] hello"
        );
    }

    #[test]
    fn agent_stream_event_renders_invocation_text() {
        let timestamp = Timestamp::from_str("2026-01-01T00:00:00Z").unwrap();
        let invocation_id = "Counter(\"a\").0f0e0d0c-0b0a-4908-8706-050403020100";
        let event = AgentStreamEvent::invocation_started(
            timestamp,
            "run".to_string(),
            invocation_id.to_string(),
        );

        assert_eq!(
            event.render_text(&AgentLogStreamOptions {
                colors: false,
                show_timestamp: false,
                show_level: true,
                logs_only: false,
            }),
            format!("[INVOKE  ] STARTED  run ({invocation_id})")
        );
    }

    #[test]
    fn output_lines_attribute_each_line_to_the_invocation_that_wrote_it() {
        let (a, b) = (Some("a".to_string()), Some("b".to_string()));
        let mut lines = OutputLines::default();
        let mut write = |message: &str, id: &Option<String>| lines.write(message, id.clone());

        assert_eq!(
            write("one\ntwo\nthree\n", &a),
            vec![
                ("one".to_string(), a.clone()),
                ("two".to_string(), a.clone()),
                ("three".to_string(), a.clone())
            ]
        );
        assert_eq!(write("par", &a), vec![]);
        assert_eq!(
            write("tial\nnext", &a),
            vec![("partial".to_string(), a.clone())]
        );
        assert_eq!(
            write("done\n", &b),
            vec![
                ("next".to_string(), a.clone()),
                ("done".to_string(), b.clone())
            ]
        );
        assert_eq!(write("init ", &None), vec![]);
        assert_eq!(
            write("done\nfirst ", &None),
            vec![("init done".to_string(), None)]
        );
        assert_eq!(
            write("call\n", &a),
            vec![
                ("first ".to_string(), None),
                ("call".to_string(), a.clone())
            ]
        );
        assert_eq!(write("hel", &b), vec![]);
        assert_eq!(write("lo", &b), vec![]);
        assert_eq!(
            write(" world\n", &b),
            vec![("hello world".to_string(), b.clone())]
        );
        assert_eq!(write("ta", &a), vec![]);
        assert_eq!(write("il", &a), vec![]);
        assert_eq!(lines.flush(), Some(("tail".to_string(), a.clone())));
        assert_eq!(lines.flush(), None);
    }
}
