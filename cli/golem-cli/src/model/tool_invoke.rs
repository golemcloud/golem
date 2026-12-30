// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use crate::log::print_text;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::{TextOutput, logln};
use golem_client::model::NativeToolInvocationResponse;
use golem_common::model::InvocationId;
use golem_common::model::invocation_session_public::{
    PublicInvocationResult, PublicNativeToolTarget, PublicTypedValue,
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
        logln(serde_json::to_string_pretty(&self.response).expect("serializable tool response"));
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

pub(crate) fn session_result_text(result: &PublicInvocationResult) -> anyhow::Result<String> {
    match result {
        PublicInvocationResult::ToolSuccess {
            result: Some(value),
        } => typed_value_text(value),
        PublicInvocationResult::ToolFailure {
            code,
            message,
            custom_error,
        } => {
            let mut text = format!("{code}: {}", message.as_deref().unwrap_or("tool failed"));
            if let Some(value) = custom_error {
                text.push('\n');
                text.push_str(&typed_value_text(value)?);
            }
            Ok(text)
        }
        PublicInvocationResult::ToolSuccess { result: None } => Ok(String::new()),
        _ => anyhow::bail!("tool invocation returned a non-tool result"),
    }
}

fn typed_value_text(value: &PublicTypedValue) -> anyhow::Result<String> {
    let value = golem_common::schema::TypedSchemaValue::try_from(value.clone())
        .map_err(anyhow::Error::msg)?;
    let json = golem_schema::render::json_value::to_json_value_redacted(
        value.graph(),
        value.root_type(),
        value.value(),
    )
    .map_err(|error| anyhow::anyhow!("invalid tool result: {error:?}"))?;
    Ok(serde_json::to_string_pretty(&json)?)
}

/// The help of a tool or of one of its subcommands, which `tool invoke` returns
/// for `<tool> --help` instead of invoking the tool.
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
