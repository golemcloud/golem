// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use crate::log::print_text;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::{TextOutput, logln};
use golem_client::model::{NativeToolInvocationResponse, NativeToolResult};
use golem_common::model::InvocationId;
use golem_common::model::invocation_session_public::{
    PublicInvocationResult, PublicNativeToolTarget,
};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvokeView {
    pub response: NativeToolInvocationResponse,
}

impl StructuredOutput for ToolInvokeView {
    const KIND: &'static str = "tool.invoke";
}

impl TextOutput for ToolInvokeView {
    fn log(&self) {
        match &self.response.result {
            Some(NativeToolResult::Success(success)) => {
                if let Some(value) = &success.result {
                    let value = value.clone().into_inner();
                    logln(
                        golem_schema::render::json_value::to_json_value_redacted(
                            value.graph(),
                            value.root_type(),
                            value.value(),
                        )
                        .expect("valid tool result")
                        .to_string(),
                    );
                }
            }
            Some(NativeToolResult::Failure(failure)) => logln(format!("{:?}", failure.error)),
            None => logln(&self.response.invocation_id),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationSessionView {
    pub target: PublicNativeToolTarget,
    pub invocation_id: String,
    pub idempotency_key: InvocationId,
    pub result: PublicInvocationResult,
}

impl StructuredOutput for ToolInvocationSessionView {
    const KIND: &'static str = "tool.invoke-session";
}

impl TextOutput for ToolInvocationSessionView {
    fn log(&self) {
        let text = session_result_text(&self.result).expect("valid tool session result");
        if !text.is_empty() {
            logln(text);
        }
    }
}

pub(crate) fn session_result_value(
    value: &golem_common::model::invocation_session_public::PublicTypedValue,
) -> anyhow::Result<golem_common::schema::TypedSchemaValue> {
    golem_common::schema::TypedSchemaValue::try_from(value.clone()).map_err(anyhow::Error::msg)
}

pub(crate) fn session_result_text(result: &PublicInvocationResult) -> anyhow::Result<String> {
    match result {
        PublicInvocationResult::ToolSuccess {
            result: Some(value),
        } => {
            let value = session_result_value(value)?;
            let json = golem_schema::render::json_value::to_json_value_redacted(
                value.graph(),
                value.root_type(),
                value.value(),
            )
            .map_err(|error| anyhow::anyhow!("invalid tool result: {error:?}"))?;
            Ok(serde_json::to_string_pretty(&json)?)
        }
        PublicInvocationResult::ToolFailure { code, message, .. } => Ok(format!(
            "{code}: {}",
            message.as_deref().unwrap_or("tool failed")
        )),
        _ => Ok(String::new()),
    }
}

/// The help of a tool or of one of its subcommands, which `tool invoke` returns
/// for `--help` after the tool name instead of invoking the tool.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvokeHelpView {
    pub help: String,
}

impl StructuredOutput for ToolInvokeHelpView {
    const KIND: &'static str = "tool.invoke-help";
}

impl TextOutput for ToolInvokeHelpView {
    fn log(&self) {
        print_text(&self.help);
    }
}

/// The client terminal of an interactive start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientTerminal {
    pub term: Option<String>,
    pub columns: u16,
    pub lines: u16,
}

impl ClientTerminal {
    /// The terminal that stdin and stdout are both attached to, or none.
    pub fn current() -> Option<Self> {
        use std::io::IsTerminal;

        if !crate::command_handler::interactive::stdin_is_terminal()
            || !std::io::stdout().is_terminal()
        {
            return None;
        }
        let (columns, lines) = crossterm::terminal::size().ok()?;
        Some(Self {
            term: std::env::var("TERM").ok().filter(|term| !term.is_empty()),
            columns,
            lines,
        })
    }
}

/// The env overlay that an interactive start sends, once and never on attach: exactly the
/// client terminal's `TERM`, `COLUMNS` and `LINES`, and nothing without a terminal. Golem
/// passes them on as ordinary environment variables, so the overlay carries no other variable
/// of the client.
pub fn terminal_env_overlay(terminal: Option<&ClientTerminal>) -> BTreeMap<String, String> {
    let Some(terminal) = terminal else {
        return BTreeMap::new();
    };
    let mut overlay = BTreeMap::from([
        ("COLUMNS".to_string(), terminal.columns.to_string()),
        ("LINES".to_string(), terminal.lines.to_string()),
    ]);
    if let Some(term) = &terminal.term {
        overlay.insert("TERM".to_string(), term.clone());
    }
    overlay
}

#[cfg(test)]
mod tests {
    use super::{ClientTerminal, terminal_env_overlay};
    use std::collections::BTreeMap;
    use test_r::test;

    #[test]
    fn terminal_env_overlay_is_exactly_the_terminal_values() {
        let terminal = ClientTerminal {
            term: Some("xterm-256color".to_string()),
            columns: 132,
            lines: 41,
        };
        assert_eq!(
            terminal_env_overlay(Some(&terminal)),
            BTreeMap::from([
                ("COLUMNS".to_string(), "132".to_string()),
                ("LINES".to_string(), "41".to_string()),
                ("TERM".to_string(), "xterm-256color".to_string()),
            ])
        );
        let without_term = ClientTerminal {
            term: None,
            ..terminal
        };
        assert_eq!(
            terminal_env_overlay(Some(&without_term))
                .into_keys()
                .collect::<Vec<_>>(),
            ["COLUMNS", "LINES"]
        );
        assert!(terminal_env_overlay(None).is_empty());
    }
}
