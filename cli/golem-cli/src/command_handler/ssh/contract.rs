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

//! The `run` contract a bound tool must offer for `golem ssh`, and the pure parts of a session:
//! building a submission, decoding its result, local commands, the prompt and exit statuses.

use super::look::shown;
use super::syntax::{TokenKind, is_complete, scan};
use crate::context::GlobalEnvironmentSelector;
use golem_client::invocation_session::SessionTransportError;
use golem_client::model::{NativeToolFailure, NativeToolResult, NativeToolSuccess};
use golem_common::base_model::api;
use golem_common::model::invocation_session_public::{
    PublicErrorCode, PublicInvocationResult, PublicTypedValue,
};
use golem_common::model::tool::{SerializableToolError, SerializableToolRpcError};
use golem_common::schema::public_json::{
    PublicSchemaValueError, PublicStreamReferencePolicy, decode_public_schema_value,
};
use golem_common::schema::tool::{CommandBody, OptionShape, Tool};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue};
use golem_schema::render::json_value::to_json_value;
use golem_schema::tool::argv::{self, ParsedToolArguments};
use serde::Deserialize;
use std::path::Path;

/// The command every submission calls.
pub const RUN: &str = "run";

/// The process status when no command ran, following OpenSSH.
pub const NOT_RUN_EXIT: u8 = 255;

/// The process status after Ctrl+C stopped waiting for a command, and the status of a script
/// that Ctrl+C stopped.
pub const INTERRUPTED_EXIT: u8 = 130;

/// The result of one `run` call. Its output arrives on the stdout and stderr streams while it
/// runs. Fields beyond these two are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BashResult {
    pub exit_code: u8,
    pub cwd: String,
}

/// Why a submission produced no [`BashResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallFailure {
    /// The tool refused the call with one of its declared errors, before running anything.
    Named { name: String, detail: String },
    /// Golem refused the call: authorization, middleware or filesystem policy.
    Denied(String),
    /// The call failed without a result.
    Rpc(String),
    /// A result came back, but it is not a `run` result, so the final directory is unknown.
    Undecodable(String),
    /// The request failed without a definite answer, so the command may or may not have run.
    Unknown(String),
}

/// How a submission ended, for the process exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The script ran and exited with this status.
    Ran(u8),
    /// Nothing ran: the call was refused, failed, or returned no usable result.
    NotRun,
    /// Ctrl+C stopped waiting; the command may still be running on the agent.
    Interrupted,
}

/// A line the session handles itself instead of sending it to the tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCommand {
    /// `exit` leaves with the last command's status; `exit N` leaves with `N`.
    Exit(Option<u8>),
    /// `help` explains how the session works.
    Help,
    /// `tools` lists the tools bound to the agent.
    Tools,
}

/// The `run` command of `tool`, when it has one that can be called.
fn run_command(tool: &Tool) -> Option<&CommandBody> {
    let nodes = &tool.commands.nodes;
    nodes
        .first()
        .into_iter()
        .flat_map(|root| &root.subcommands)
        .filter_map(|index| {
            usize::try_from(index.0)
                .ok()
                .and_then(|index| nodes.get(index))
        })
        .find(|node| node.name == RUN)
        .and_then(|node| node.body.as_ref())
}

/// True when `run` declares an input stream that a caller may leave out: the session then runs
/// commands through the live session and Ctrl+C stops them.
pub fn run_can_be_stopped(tool: &Tool) -> bool {
    run_command(tool)
        .and_then(|run| run.stdin.as_ref())
        .is_some_and(|stdin| !stdin.required)
}

/// Checks that `tool` offers the `run` command `golem ssh` submits to, before anything is
/// submitted: a `--cwd` string option, a `script` string positional, a `--timeout` integer option
/// when one will be passed, stdout and stderr streams, and a record result with a `cwd` string
/// and an 8-bit unsigned `exit_code`, as a process status is. Every other input must have a
/// default, and an input stream must be one a caller may leave out.
pub fn check_run_contract(tool: &Tool, with_timeout: bool) -> Result<(), String> {
    let schema = &tool.schema;
    let run = run_command(tool).ok_or_else(|| format!("it has no `{RUN}` command"))?;
    if run.stdin.as_ref().is_some_and(|stdin| stdin.required) {
        return Err(format!("`{RUN}` needs an input stream"));
    }
    for (name, stream) in [("stdout", &run.stdout), ("stderr", &run.stderr)] {
        if stream.is_none() {
            return Err(format!("`{RUN}` has no {name} stream"));
        }
    }
    let scalar_option = |long: &str| {
        run.options
            .iter()
            .find(|option| option.long == long)
            .and_then(|option| match &option.shape {
                OptionShape::Scalar(ty) | OptionShape::OptionalScalar(ty) => Some(ty),
                _ => None,
            })
    };
    if !scalar_option("cwd").is_some_and(|ty| resolves_to(schema, ty, is_string)) {
        return Err(format!("`{RUN}` has no `--cwd` string option"));
    }
    if !run.positionals.fixed.iter().any(|positional| {
        positional.name == "script" && resolves_to(schema, &positional.type_, is_string)
    }) {
        return Err(format!("`{RUN}` has no `script` string positional"));
    }
    if with_timeout
        && !scalar_option("timeout").is_some_and(|ty| resolves_to(schema, ty, is_integer))
    {
        return Err(format!("`{RUN}` has no `--timeout` integer option"));
    }
    let result = run
        .result
        .as_ref()
        .ok_or_else(|| format!("`{RUN}` declares no result"))?;
    let Ok(SchemaType::Record { fields, .. }) = schema.resolve_ref(&result.type_) else {
        return Err(format!("the `{RUN}` result is not a record"));
    };
    for (name, kind, accept) in RESULT_FIELDS {
        if !fields
            .iter()
            .any(|field| field.name == name && resolves_to(schema, &field.body, accept))
        {
            return Err(format!("the `{RUN}` result has no `{name}` {kind} field"));
        }
    }
    match argv::parse(tool, &run_argv("/", with_timeout.then_some(1), "true")) {
        Ok(ParsedToolArguments::Invoke { .. }) => Ok(()),
        Ok(ParsedToolArguments::Help(_)) => Err(format!("`{RUN}` shows help instead of running")),
        Err(error) => Err(format!(
            "`{RUN}` needs more than a directory and a script: {error}"
        )),
    }
}

/// A result field `golem ssh` reads: its name, the kind named in diagnostics, and its type check.
type ResultField = (&'static str, &'static str, fn(&SchemaType) -> bool);

const RESULT_FIELDS: [ResultField; 2] = [
    ("exit_code", "8-bit unsigned integer", is_u8),
    ("cwd", "string", is_string),
];

fn resolves_to(schema: &SchemaGraph, ty: &SchemaType, accept: fn(&SchemaType) -> bool) -> bool {
    schema.resolve_ref(ty).is_ok_and(accept)
}

fn is_string(ty: &SchemaType) -> bool {
    matches!(ty, SchemaType::String { .. })
}

fn is_u8(ty: &SchemaType) -> bool {
    matches!(ty, SchemaType::U8 { .. })
}

fn is_integer(ty: &SchemaType) -> bool {
    matches!(
        ty,
        SchemaType::S8 { .. }
            | SchemaType::S16 { .. }
            | SchemaType::S32 { .. }
            | SchemaType::S64 { .. }
            | SchemaType::U8 { .. }
            | SchemaType::U16 { .. }
            | SchemaType::U32 { .. }
            | SchemaType::U64 { .. }
    )
}

/// Builds the argument list of one submission. The options use the attached `--name=value`
/// form, which every scalar option shape reads as its value, and `--` keeps a script that starts
/// with `-` a positional.
pub fn run_argv(cwd: &str, timeout: Option<u32>, script: &str) -> Vec<String> {
    let mut argv = vec![RUN.to_string()];
    if !cwd.is_empty() {
        argv.push(format!("--cwd={cwd}"));
    }
    if let Some(timeout) = timeout {
        argv.push(format!("--timeout={timeout}"));
    }
    argv.push("--".to_string());
    argv.push(script.to_string());
    argv
}

/// Decodes the result of a scalar `run` call.
pub fn decode_result(result: Option<NativeToolResult>) -> Result<BashResult, CallFailure> {
    match result {
        Some(NativeToolResult::Success(NativeToolSuccess {
            result: Some(value),
        })) => {
            let typed = value.as_inner();
            run_result(typed.graph(), typed.value())
        }
        Some(NativeToolResult::Success(NativeToolSuccess { result: None })) => Err(
            CallFailure::Undecodable("the call succeeded without a result".to_string()),
        ),
        Some(NativeToolResult::Failure(NativeToolFailure { error })) => Err(match error {
            SerializableToolRpcError::RemoteToolError(error) => match *error {
                SerializableToolError::CustomError(error) => CallFailure::Named {
                    detail: error_detail(&error.payload),
                    name: error.name,
                },
                SerializableToolError::InvalidToolName(name) => {
                    CallFailure::Rpc(format!("invalid tool name: {name}"))
                }
                SerializableToolError::InvalidCommandPath(path) => {
                    CallFailure::Rpc(format!("invalid command path: {}", path.join(" ")))
                }
                SerializableToolError::InvalidInput(message) => {
                    CallFailure::Rpc(format!("invalid input: {message}"))
                }
                SerializableToolError::ConstraintViolation(message) => {
                    CallFailure::Rpc(format!("constraint violation: {message}"))
                }
                SerializableToolError::InvalidResult(message) => {
                    CallFailure::Rpc(format!("invalid result: {message}"))
                }
            },
            SerializableToolRpcError::Denied(message) => CallFailure::Denied(message),
            SerializableToolRpcError::ProtocolError(message) => {
                CallFailure::Rpc(format!("protocol error: {message}"))
            }
            SerializableToolRpcError::NotFound(message) => {
                CallFailure::Rpc(format!("not found: {message}"))
            }
            SerializableToolRpcError::RemoteInternalError(message) => {
                CallFailure::Rpc(format!("internal error: {message}"))
            }
            SerializableToolRpcError::Cancelled => CallFailure::Rpc("cancelled".to_string()),
            SerializableToolRpcError::ResourceExhausted(message) => {
                CallFailure::Rpc(format!("resource exhausted: {message}"))
            }
        }),
        None => Err(CallFailure::Undecodable(
            "the response carried no result".to_string(),
        )),
    }
}

/// Decodes the result of a `run` call made through the live session into what a scalar call
/// gives.
pub fn decode_live_result(result: PublicInvocationResult) -> Result<BashResult, CallFailure> {
    match result {
        PublicInvocationResult::ToolSuccess {
            result: Some(value),
        } => {
            let typed =
                typed(value).map_err(|error| CallFailure::Undecodable(error.to_string()))?;
            run_result(typed.graph(), typed.value())
        }
        PublicInvocationResult::ToolSuccess { result: None } => Err(CallFailure::Undecodable(
            "the call succeeded without a result".to_string(),
        )),
        PublicInvocationResult::ToolFailure {
            code,
            message,
            custom_error,
        } => {
            let message = message.unwrap_or_default();
            // The codes and what follows them are those of the scalar call's errors.
            Err(match code.as_str() {
                "custom-error" => CallFailure::Named {
                    detail: match custom_error.map(typed) {
                        Some(Ok(payload)) => error_detail(&payload),
                        Some(Err(error)) => error.to_string(),
                        None => String::new(),
                    },
                    name: message,
                },
                "denied" => CallFailure::Denied(message),
                "protocol-error" => CallFailure::Rpc(format!("protocol error: {message}")),
                "not-found" => CallFailure::Rpc(format!("not found: {message}")),
                "remote-internal-error" => CallFailure::Rpc(format!("internal error: {message}")),
                "resource-exhausted" => CallFailure::Rpc(format!("resource exhausted: {message}")),
                "invalid-tool-name" => CallFailure::Rpc(format!("invalid tool name: {message}")),
                "invalid-command-path" => {
                    CallFailure::Rpc(format!("invalid command path: {message}"))
                }
                "invalid-input" => CallFailure::Rpc(format!("invalid input: {message}")),
                "constraint-violation" => {
                    CallFailure::Rpc(format!("constraint violation: {message}"))
                }
                "invalid-result" => CallFailure::Rpc(format!("invalid result: {message}")),
                // `cancelled` has no message, and a code from a newer server names itself.
                _ => CallFailure::Rpc(code),
            })
        }
        PublicInvocationResult::None | PublicInvocationResult::Value { .. } => Err(
            CallFailure::Undecodable("the response carried no result".to_string()),
        ),
    }
}

/// Reads the `run` result out of the value a call returned.
fn run_result(graph: &SchemaGraph, value: &SchemaValue) -> Result<BashResult, CallFailure> {
    let json = to_json_value(graph, &graph.root, value)
        .map_err(|error| CallFailure::Undecodable(error.to_string()))?;
    serde_json::from_value(json)
        .map_err(|error| CallFailure::Undecodable(format!("not a `{RUN}` result: {error}")))
}

/// A value of the live session as a scalar call carries it. What `run` returns holds no streams.
fn typed(value: PublicTypedValue) -> Result<TypedSchemaValue, PublicSchemaValueError> {
    let decoded = decode_public_schema_value(
        &value.graph,
        &value.graph.root,
        &value.value,
        PublicStreamReferencePolicy::None,
        |_, _| {
            Err(PublicSchemaValueError::new(
                PublicErrorCode::UnsupportedValue,
                "stream references are not allowed in this value",
            ))
        },
    )?;
    Ok(TypedSchemaValue::new(value.graph, decoded))
}

/// A declared error's payload as text: the string itself, a record's `reason`, or its JSON.
fn error_detail(payload: &TypedSchemaValue) -> String {
    match to_json_value(payload.graph(), &payload.graph().root, payload.value()) {
        Ok(serde_json::Value::String(text)) => text,
        Ok(serde_json::Value::Object(fields))
            if fields.get("reason").is_some_and(|r| r.is_string()) =>
        {
            fields["reason"].as_str().unwrap_or_default().to_string()
        }
        Ok(value) => value.to_string(),
        Err(error) => error.to_string(),
    }
}

/// Recognises the lines the session answers itself, each alone on its line and ignoring
/// surrounding whitespace: `exit` or `exit N` (as in bash, `N` is taken modulo 256), `help`
/// and `tools`. Anything more, such as `help cd` or `builtin help`, is a command for the tool.
///
/// `exit` is also recognised with what bash allows around it and cannot change its meaning: a
/// closing `;`, a comment, quotes around the number. Every other use of `exit`, such as
/// `false || exit 4` or `exit $status`, runs in the command's own shell like anything else: it
/// ends that shell, not the session.
pub fn local_command(line: &str) -> Option<LocalCommand> {
    let mut words = line.split_whitespace();
    match (words.next(), words.next()) {
        (Some("help"), None) => return Some(LocalCommand::Help),
        (Some("tools"), None) => return Some(LocalCommand::Tools),
        _ => {}
    }
    let mut tokens: Vec<_> = scan(line)
        .tokens
        .into_iter()
        .filter(|token| token.kind != TokenKind::Comment)
        .collect();
    if tokens.last().is_some_and(|token| {
        token.kind == TokenKind::Operator && &line[token.start..token.end] == ";"
    }) {
        tokens.pop();
    }
    let (command, argument) = tokens.split_first()?;
    if command.kind != (TokenKind::Word { command: true })
        || &line[command.start..command.end] != "exit"
    {
        return None;
    }
    let (Some(first), Some(last)) = (argument.first(), argument.last()) else {
        return Some(LocalCommand::Exit(None));
    };
    // One word: a bare number, or a quoted one, which the lexer gives in its parts.
    let one_word = argument.windows(2).all(|pair| pair[0].end == pair[1].start);
    let status = &line[first.start..last.end];
    let status = match first.kind {
        TokenKind::Word { .. } if argument.len() == 1 => status,
        TokenKind::Quoted
            if one_word && argument.iter().all(|token| token.kind == TokenKind::Quoted) =>
        {
            status
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .or_else(|| {
                    status
                        .strip_prefix('\'')
                        .and_then(|rest| rest.strip_suffix('\''))
                })?
        }
        _ => return None,
    };
    (!status.is_empty() && status.bytes().all(|byte| byte.is_ascii_digit())).then(|| {
        LocalCommand::Exit(Some(status.bytes().fold(0u8, |status, digit| {
            status.wrapping_mul(10).wrapping_add(digit - b'0')
        })))
    })
}

/// Whether `command` is only blank lines and comments, which there is no reason to send.
pub fn runs_nothing(command: &str) -> bool {
    scan(command)
        .tokens
        .iter()
        .all(|token| token.kind == TokenKind::Comment)
}

/// The lines of piped input gathered into whole commands. An `if`, a loop or a here-document
/// takes several lines, and each line on its own would be another command.
#[derive(Debug, Default)]
pub struct Gathered {
    command: String,
    open: bool,
}

impl Gathered {
    /// Adds a line, and gives the command it finishes.
    pub fn push(&mut self, line: &str) -> Option<String> {
        if self.open {
            self.command.push('\n');
        }
        self.command.push_str(line);
        self.open = !is_complete(&self.command);
        (!self.open).then(|| std::mem::take(&mut self.command))
    }

    /// The command the input ended in the middle of, if any. Bash is given it as it is.
    pub fn finish(&mut self) -> Option<String> {
        std::mem::take(&mut self.open).then(|| std::mem::take(&mut self.command))
    }

    /// Whether no command is being gathered.
    pub fn is_empty(&self) -> bool {
        !self.open
    }
}

/// The parts of the prompt, so a terminal can style each one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptPart {
    Agent,
    Cwd,
    Status,
    /// The trailing marker; `ok` is whether the last command exited 0.
    Marker {
        ok: bool,
    },
}

/// The interactive prompt: the agent, the remembered directory once known, the last status when
/// it was not zero (because `$?` does not carry to the next command), and a marker. `paint`
/// styles each part.
pub fn prompt(
    agent: &str,
    cwd: &str,
    last_status: u8,
    paint: impl Fn(PromptPart, &str) -> String,
) -> String {
    // The directory is the agent's to name: nothing in it may act on the terminal.
    let mut prompt = paint(PromptPart::Agent, &shown(agent));
    if !cwd.is_empty() {
        prompt.push(' ');
        prompt.push_str(&paint(PromptPart::Cwd, &shown(cwd)));
    }
    if last_status != 0 {
        prompt.push(' ');
        prompt.push_str(&paint(PromptPart::Status, &format!("[{last_status}]")));
    }
    prompt.push(' ');
    prompt.push_str(&paint(
        PromptPart::Marker {
            ok: last_status == 0,
        },
        "\u{276f}",
    ));
    prompt.push(' ');
    prompt
}

/// The command that looks up a submission's result later under its idempotency key, without
/// running it again. `global_args` are the profile and environment flags of this session.
pub fn lookup_command(executable: &str, global_args: &[String], agent: &str, key: &str) -> String {
    let mut args = vec![executable.to_string()];
    args.extend(global_args.iter().cloned());
    args.extend([
        "invocation".to_string(),
        "get".to_string(),
        format!("{agent}.{key}"),
    ]);
    args.iter()
        .map(|arg| shlex::try_quote(arg).map_or_else(|_| arg.clone(), |quoted| quoted.into_owned()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The global options that select where the session's agent lives: the configuration directory
/// when it is not the default, the profile, and the environment selector.
pub fn global_args(
    config_dir: Option<&Path>,
    profile: Option<&str>,
    environment: Option<&GlobalEnvironmentSelector>,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(config_dir) = config_dir {
        args.extend(["--config-dir".to_string(), config_dir.display().to_string()]);
    }
    if let Some(profile) = profile {
        args.extend(["--profile".to_string(), profile.to_string()]);
    }
    match environment {
        Some(GlobalEnvironmentSelector::Environment(environment)) => {
            args.extend(["--environment".to_string(), environment.to_string()]);
        }
        Some(GlobalEnvironmentSelector::Local) => args.push("--local".to_string()),
        Some(GlobalEnvironmentSelector::Cloud) => args.push("--cloud".to_string()),
        None => {}
    }
    args
}

/// Removes terminal cursor-position reports (`ESC [ row ; col R`) from a line read without the
/// line editor. A terminal that answers the editor's query too late delivers its answer as input.
pub fn strip_cursor_reports(line: &str) -> String {
    let mut rest = line;
    let mut stripped = String::with_capacity(line.len());
    while let Some(start) = rest.find("\x1b[") {
        stripped.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match cursor_report_len(after) {
            Some(len) => rest = &after[len..],
            None => {
                stripped.push_str("\x1b[");
                rest = after;
            }
        }
    }
    stripped.push_str(rest);
    stripped
}

/// The length of `row;colR` at the start of `text`, when it is one.
fn cursor_report_len(text: &str) -> Option<usize> {
    let row = text.bytes().take_while(u8::is_ascii_digit).count();
    let after_row = text[row..].strip_prefix(';')?;
    let col = after_row.bytes().take_while(u8::is_ascii_digit).count();
    (row > 0 && col > 0 && after_row[col..].starts_with('R')).then_some(row + 1 + col + 1)
}

/// Reads a failed request to the invoke endpoint. `status` is the HTTP status when the server
/// answered: a 4xx is a definite refusal, while no answer or a 5xx leaves the outcome unknown.
pub fn classify_invoke_error(status: Option<u16>, message: String) -> CallFailure {
    match status {
        Some(403) => CallFailure::Denied(message),
        Some(status) if (400..500).contains(&status) => CallFailure::Rpc(message),
        _ => CallFailure::Unknown(message),
    }
}

/// Reads a live call that ended without a result. A rejection is the server's answer to the
/// call, read as the HTTP status of the same refusal is for a scalar call. Anything else leaves
/// the outcome unknown.
pub fn classify_live_error(error: SessionTransportError) -> CallFailure {
    match error {
        SessionTransportError::Rejected { code, message } => {
            let status = match code {
                PublicErrorCode::Unauthorized => 403,
                // The server's own failure. It does not say whether the call started.
                PublicErrorCode::InternalError
                | PublicErrorCode::InvocationFailed
                | PublicErrorCode::ProducerError => 500,
                _ => 400,
            };
            classify_invoke_error(Some(status), message)
        }
        error => CallFailure::Unknown(error.to_string()),
    }
}

/// The status a session ends with. Output that could not be written is this process failing,
/// so then it is never 0.
pub fn ended(status: u8, lost_output: bool) -> u8 {
    if lost_output && status == 0 {
        1
    } else {
        status
    }
}

/// How the session reads its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// The line editor, with history and hints.
    Editor,
    /// Plain lines after a prompt on stderr.
    PromptedLines,
    /// Plain lines with no prompt, for piped input.
    Lines,
}

/// The editor queries the cursor position on stdout, so it is used only when stdout is the
/// terminal as well, and only for a person: an AI agent driving the session gets plain lines,
/// which redraw nothing and ask the terminal nothing.
pub fn input_mode(stdin_is_terminal: bool, stdout_is_terminal: bool, agent: bool) -> InputMode {
    match (stdin_is_terminal, stdout_is_terminal) {
        (false, _) => InputMode::Lines,
        (true, true) if !agent => InputMode::Editor,
        (true, _) => InputMode::PromptedLines,
    }
}

/// Whether the session draws colours, and with them the loader while a command runs: for a
/// person at a terminal, when the CLI colours its output. An AI agent reads every byte it is
/// sent, so it gets neither.
pub fn decorated(mode: InputMode, should_colorize: bool, agent: bool) -> bool {
    mode != InputMode::Lines && should_colorize && !agent
}

pub fn exit_code(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Ran(status) => status,
        Outcome::NotRun => NOT_RUN_EXIT,
        Outcome::Interrupted => INTERRUPTED_EXIT,
    }
}

/// What the cancel request did to a call that Ctrl+C stopped waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The call was still queued and will not run.
    Cancelled,
    /// The call had already finished, so there was nothing to cancel and its result exists.
    Finished,
    /// The call had started and runs on; `error` is set when the request itself failed.
    Running { error: Option<String> },
}

/// Reads the answer to a cancel request: whether it cancelled, or the failed request's error code
/// and message. Golem cancels a call only while it is queued. For one that already has its result
/// it answers that nothing was cancelled, and for a running one that it cannot cancel it yet
/// (`CANNOT_CANCEL_RUNNING_INVOCATION`), which is an answer and not a failure.
pub fn classify_cancel(answer: Result<bool, (Option<String>, String)>) -> CancelOutcome {
    match answer {
        Ok(true) => CancelOutcome::Cancelled,
        Ok(false) => CancelOutcome::Finished,
        Err((Some(code), _)) if code == api::error_code::CANNOT_CANCEL_RUNNING_INVOCATION => {
            CancelOutcome::Running { error: None }
        }
        Err((_, message)) => CancelOutcome::Running {
            error: Some(message),
        },
    }
}

/// What to tell the user after Ctrl+C stopped waiting for a command.
pub fn interrupted_message(outcome: &CancelOutcome, agent: &str, timeout: Option<u32>) -> String {
    match outcome {
        CancelOutcome::Cancelled => "Cancelled before it started.".to_string(),
        CancelOutcome::Finished => "The command had already finished.".to_string(),
        CancelOutcome::Running { error } => {
            let failed = error
                .as_ref()
                .map(|error| format!("The cancel request failed: {}. ", shown(error)))
                .unwrap_or_default();
            let limit = time_limit(timeout);
            let agent = shown(agent);
            format!(
                "{failed}Stopped waiting. The command is still running on {agent} and stops at \
                 {limit} at the latest. Your next command will wait behind it."
            )
        }
    }
}

/// When a command left running stops at the latest, as the notices after Ctrl+C put it.
pub fn time_limit(timeout: Option<u32>) -> String {
    match timeout {
        Some(seconds) => format!("its time limit ({seconds} s)"),
        None => "the tool's time limit".to_string(),
    }
}

/// What to say when a command could not run because the agent has failed.
pub fn failed_agent_notice(agent: &str) -> String {
    format!(
        "{} has failed and runs no commands until it is recovered or made again.",
        shown(agent)
    )
}

/// What to say when a session cannot start because the agent is a never-live sandbox.
pub fn sandboxed_agent_notice(agent: &str) -> String {
    format!(
        "{} is a never-live sandbox. It only replays its history and runs no commands.",
        shown(agent)
    )
}

/// The first lines of an interactive session.
pub fn banner(agent: &str, tool: &str) -> String {
    let (agent, tool) = (shown(agent), shown(tool));
    format!(
        "Connected to {agent} via `{tool}`. Each command runs in a fresh shell; only the \
         directory carries over. Type `help` for how this session works; `exit` or Ctrl+D to \
         leave."
    )
}

/// What `help` prints. `stoppable` is whether Ctrl+C stops a running command of this tool.
pub fn help_text(tool: &str, timeout: Option<u32>, stoppable: bool) -> String {
    // The limits are the built-in bash tool's own; another binding has whatever it has.
    let builtin = tool == "bash";
    let limit = match timeout {
        Some(seconds) => format!("This session stops a command after {seconds} seconds."),
        None if builtin => "The built-in bash tool stops a command after 600 seconds; \
                            `--timeout` changes that."
            .to_string(),
        None => "`--timeout` sets how long a command may run.".to_string(),
    };
    let output = if builtin {
        "Output appears when the command finishes; the built-in bash tool cuts each stream at 2 MiB."
    } else {
        "Output appears when the command finishes."
    };
    let ctrl_c = if stoppable {
        "stop it; again, stop waiting"
    } else {
        "stop waiting for it"
    };
    let tool = shown(tool);
    format!(
        "How this session works
  Each command runs in a fresh shell on the agent, through its `{tool}` tool.
  Only the directory carries over: variables, functions, aliases and `$?` do not.
  Keep anything that must last in the agent's files.
  {output}
  {limit}

Keys
  Enter       run the command; an open quote or here-document continues on a new line
  Tab         complete a command name or a path on the agent
  Up, Ctrl+R  recall and search earlier commands, kept per agent across sessions
  Ctrl+C      clear the line; while a command runs, {ctrl_c}
  Ctrl+D      leave

Session commands
  help        this text; `help NAME` asks bash
  tools       the tools bound to this agent
  exit [N]    leave, with status N or else the last command's"
    )
}

/// What `tools` prints: each bound tool with its summary, when it has one.
pub fn tools_listing(tools: &[(String, String)]) -> String {
    if tools.is_empty() {
        return "No tools are bound to this agent.".to_string();
    }
    // The names and summaries are the agent's to choose.
    let tools: Vec<_> = tools
        .iter()
        .map(|(name, summary)| (shown(name), shown(summary)))
        .collect();
    let width = tools.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    let mut listing = String::new();
    for (name, summary) in &tools {
        listing.push_str(format!("  {name:width$}  {summary}").trim_end());
        listing.push('\n');
    }
    listing.push_str("Run `NAME --help` at the prompt for a tool's commands.");
    listing
}

/// Dims a command's stderr at the prompt so it reads apart from stdout. The dim spans stderr's
/// chunks and ends only where stdout output comes next or the command ends, so nothing is put
/// inside a character or an escape sequence that a chunk boundary splits. Once stderr carries its
/// own escape codes, it is left alone for the rest of the command.
#[derive(Debug, Default)]
pub struct Dimming {
    /// Whether the dim code is in effect.
    on: bool,
    /// Whether stderr carried its own escape codes.
    styled: bool,
}

impl Dimming {
    const DIM: &[u8] = b"\x1b[2m";
    const RESET: &[u8] = b"\x1b[0m";

    /// The bytes to write to stderr for one chunk of it.
    pub fn stderr<'c>(&mut self, chunk: &'c [u8]) -> std::borrow::Cow<'c, [u8]> {
        use std::borrow::Cow;
        if chunk.is_empty() || self.styled {
            return Cow::Borrowed(chunk);
        }
        match chunk.iter().position(|&byte| byte == 0x1b) {
            // The first escape byte starts the command's own styling. Every byte before it was
            // seen without one, so no escape sequence is open there, and a character never
            // continues past an escape byte: the reset goes right before it.
            Some(at) => {
                self.styled = true;
                if !std::mem::take(&mut self.on) {
                    return Cow::Borrowed(chunk);
                }
                Cow::Owned([&chunk[..at], Self::RESET, &chunk[at..]].concat())
            }
            None if self.on => Cow::Borrowed(chunk),
            None => {
                self.on = true;
                Cow::Owned([Self::DIM, chunk].concat())
            }
        }
    }

    /// The bytes to write to stderr before stdout output, and at the end of the command.
    pub fn end(&mut self) -> &'static [u8] {
        if std::mem::take(&mut self.on) {
            Self::RESET
        } else {
            b""
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BashResult, CallFailure, CancelOutcome, Dimming, Gathered, INTERRUPTED_EXIT, InputMode,
        LocalCommand, NOT_RUN_EXIT, Outcome, PromptPart, banner, check_run_contract,
        classify_cancel, classify_invoke_error, classify_live_error, decode_live_result,
        decode_result, decorated, ended, exit_code, failed_agent_notice, global_args, help_text,
        input_mode, interrupted_message, local_command, lookup_command, prompt, run_argv,
        run_can_be_stopped, runs_nothing, sandboxed_agent_notice, strip_cursor_reports,
        tools_listing,
    };
    use crate::context::GlobalEnvironmentSelector;
    use golem_client::invocation_session::SessionTransportError;
    use golem_client::model::{NativeToolFailure, NativeToolResult, NativeToolSuccess};
    use golem_common::model::invocation_session_public::{
        PublicErrorCode, PublicInvocationResult, PublicTypedValue,
    };
    use golem_common::model::tool::{
        SerializableCustomToolError, SerializableToolError, SerializableToolRpcError,
    };
    use golem_common::schema::public_json::encode_public_schema_value;
    use golem_common::schema::tool::Tool;
    use golem_common::schema::{
        NamedFieldType, SchemaGraph, SchemaType, SchemaValue, TypedSchemaValue,
    };
    use serde_json::{Value, json};
    use std::path::Path;
    use test_r::test;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// The effective definition of the bash 0.4.0 release, as `describe_tool` returns it: `run`
    /// streams stdout and stderr and declares no input stream.
    fn pinned() -> Value {
        serde_json::from_str(include_str!("bash-0.4.0.json")).unwrap()
    }

    fn check(definition: Value, with_timeout: bool) -> Result<(), String> {
        let tool: Tool = serde_json::from_value(definition).unwrap();
        check_run_contract(&tool, with_timeout)
    }

    fn run_body(definition: &mut Value) -> &mut Value {
        &mut definition["commands"]["nodes"][1]["body"]
    }

    fn option<'a>(definition: &'a mut Value, long: &str) -> &'a mut Value {
        run_body(definition)["options"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|option| option["long"] == long)
            .unwrap()
    }

    fn remove_option(definition: &mut Value, long: &str) {
        run_body(definition)["options"]
            .as_array_mut()
            .unwrap()
            .retain(|option| option["long"] != long);
    }

    fn result_fields(definition: &mut Value) -> &mut Vec<Value> {
        definition["schema"]["defs"][0]["body"]["value"]["fields"]
            .as_array_mut()
            .unwrap()
    }

    fn rejected(definition: Value, with_timeout: bool, mentions: &str) {
        let reason = check(definition, with_timeout).unwrap_err();
        assert!(reason.contains(mentions), "{reason}");
    }

    #[test]
    fn the_bash_release_is_compatible() {
        assert_eq!(check(pinned(), false), Ok(()));
        assert_eq!(check(pinned(), true), Ok(()));
    }

    #[test]
    fn a_tool_without_run_is_rejected() {
        let mut definition = pinned();
        definition["commands"]["nodes"][1]["name"] = json!("exec");
        rejected(definition, false, "run");
    }

    #[test]
    fn a_missing_or_mistyped_cwd_is_rejected() {
        let mut definition = pinned();
        remove_option(&mut definition, "cwd");
        rejected(definition, false, "cwd");

        let mut definition = pinned();
        let cwd = option(&mut definition, "cwd");
        cwd["shape"]["value"] = json!({"kind": "u32", "value": {}});
        cwd["default"] = json!({"kind": "u32", "value": 0});
        rejected(definition, false, "cwd");
    }

    #[test]
    fn a_missing_or_mistyped_script_is_rejected() {
        let mut definition = pinned();
        run_body(&mut definition)["positionals"]["fixed"][0]["name"] = json!("command");
        rejected(definition, false, "script");

        let mut definition = pinned();
        run_body(&mut definition)["positionals"]["fixed"][0]["type_"] =
            json!({"kind": "u32", "value": {}});
        rejected(definition, false, "script");
    }

    #[test]
    fn a_result_missing_a_field_or_with_a_wrong_type_is_rejected() {
        let mut definition = pinned();
        result_fields(&mut definition).retain(|field| field["name"] != "cwd");
        rejected(definition, false, "cwd");

        let mut definition = pinned();
        result_fields(&mut definition)
            .iter_mut()
            .find(|field| field["name"] == "exit_code")
            .unwrap()["body"] = json!({"kind": "string", "value": {}});
        rejected(definition, false, "exit_code");

        // A process status is eight bits: a wider or signed type could carry a value the
        // session cannot pass on, so it is refused before anything runs.
        for kind in ["u32", "s8", "s32", "u64"] {
            let mut definition = pinned();
            result_fields(&mut definition)
                .iter_mut()
                .find(|field| field["name"] == "exit_code")
                .unwrap()["body"] = json!({"kind": kind, "value": {}});
            rejected(definition, false, "`exit_code` 8-bit unsigned integer");
        }

        let mut definition = pinned();
        run_body(&mut definition)["result"] = Value::Null;
        rejected(definition, false, "result");
    }

    #[test]
    fn a_timeout_is_needed_only_when_requested() {
        let mut definition = pinned();
        remove_option(&mut definition, "timeout");
        assert_eq!(check(definition.clone(), false), Ok(()));
        rejected(definition, true, "timeout");
    }

    #[test]
    fn another_required_input_is_rejected() {
        let mut definition = pinned();
        let mut extra = option(&mut definition, "cwd").clone();
        extra["long"] = json!("user");
        extra["default"] = Value::Null;
        extra["required"] = json!(true);
        run_body(&mut definition)["options"]
            .as_array_mut()
            .unwrap()
            .push(extra);
        rejected(definition, false, "user");
    }

    fn can_be_stopped(definition: Value) -> bool {
        run_can_be_stopped(&serde_json::from_value(definition).unwrap())
    }

    /// An input stream that `run` declares, with whether a caller must attach it.
    fn stdin(required: bool) -> Value {
        json!({
            "doc": {"description": "", "examples": [], "summary": ""},
            "mime": [],
            "required": required,
        })
    }

    #[test]
    fn a_run_with_an_input_stream_that_may_be_left_out_can_be_stopped() {
        assert!(!can_be_stopped(pinned()));
        let mut definition = pinned();
        run_body(&mut definition)["stdin"] = stdin(false);
        assert!(can_be_stopped(definition.clone()));
        // With the stream or without it, the tool is one a session can use.
        assert_eq!(check(definition.clone(), false), Ok(()));
        assert_eq!(check(definition, true), Ok(()));
    }

    #[test]
    fn a_run_that_needs_an_input_stream_is_rejected() {
        let mut definition = pinned();
        run_body(&mut definition)["stdin"] = stdin(true);
        assert!(!can_be_stopped(definition.clone()));
        rejected(definition, false, "`run` needs an input stream");
    }

    #[test]
    fn a_run_without_an_output_stream_is_rejected() {
        // A `run` that returns its output in the result, as bash before 0.4.0 does, has no
        // streams: the session would show nothing.
        for channel in ["stdout", "stderr"] {
            let mut definition = pinned();
            run_body(&mut definition)[channel] = Value::Null;
            rejected(definition, false, &format!("`run` has no {channel} stream"));
        }
    }

    fn record(fields: Vec<(&str, SchemaType, SchemaValue)>) -> TypedSchemaValue {
        let (types, values): (Vec<_>, Vec<_>) = fields
            .into_iter()
            .map(|(name, body, value)| {
                (
                    NamedFieldType {
                        name: name.to_string(),
                        body,
                        metadata: Default::default(),
                    },
                    value,
                )
            })
            .unzip();
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(types)),
            SchemaValue::Record { fields: values },
        )
    }

    fn success(value: TypedSchemaValue) -> Option<NativeToolResult> {
        Some(NativeToolResult::Success(NativeToolSuccess {
            result: Some(value.try_into().unwrap()),
        }))
    }

    fn failure(error: SerializableToolRpcError) -> Option<NativeToolResult> {
        Some(NativeToolResult::Failure(NativeToolFailure { error }))
    }

    fn bash_result(cwd: &str, exit_code: u8) -> TypedSchemaValue {
        record(vec![
            ("exit_code", SchemaType::u8(), SchemaValue::U8(exit_code)),
            (
                "cwd",
                SchemaType::string(),
                SchemaValue::String(cwd.to_string()),
            ),
        ])
    }

    #[test]
    fn argv_omits_an_empty_cwd() {
        assert_eq!(run_argv("", None, "pwd"), strings(&["run", "--", "pwd"]));
    }

    #[test]
    fn argv_attaches_the_cwd_and_timeout() {
        assert_eq!(
            run_argv("/tmp", Some(5), "pwd"),
            strings(&["run", "--cwd=/tmp", "--timeout=5", "--", "pwd"])
        );
    }

    #[test]
    fn argv_keeps_a_dash_script_and_newlines_as_one_positional() {
        assert_eq!(
            run_argv("/", None, "-x"),
            strings(&["run", "--cwd=/", "--", "-x"])
        );
        assert_eq!(
            run_argv("", None, "echo a\necho b"),
            strings(&["run", "--", "echo a\necho b"])
        );
    }

    #[test]
    fn exit_alone_or_with_a_status_is_local() {
        assert_eq!(local_command("exit"), Some(LocalCommand::Exit(None)));
        assert_eq!(local_command("  exit  "), Some(LocalCommand::Exit(None)));
        assert_eq!(local_command("exit 3"), Some(LocalCommand::Exit(Some(3))));
        assert_eq!(
            local_command("exit 300"),
            Some(LocalCommand::Exit(Some(44)))
        );
        // The same command as bash reads it: with a terminator, a comment or a quoted status.
        for (line, status) in [
            ("exit;", None),
            ("exit # done", None),
            ("exit 3;", Some(3)),
            ("exit 3 # stop here", Some(3)),
            ("exit \"5\"", Some(5)),
            ("exit '7' ; # bye", Some(7)),
        ] {
            assert_eq!(
                local_command(line),
                Some(LocalCommand::Exit(status)),
                "{line:?}"
            );
        }
    }

    #[test]
    fn anything_else_goes_to_the_tool() {
        for line in [
            "exit3",
            "echo exit",
            "exit 3; ls",
            "exit abc",
            "exit 1 2",
            "exit -1",
            "exit $((1+2))",
            "exit \"$status\"",
            "false || exit 4",
            "true && exit",
            "exit 3 > /dev/null",
            "",
        ] {
            assert_eq!(local_command(line), None, "{line:?}");
        }
    }

    fn plain(_: PromptPart, text: &str) -> String {
        text.to_string()
    }

    #[test]
    fn prompt_shows_the_directory_once_known() {
        assert_eq!(prompt("A(\"m1\")", "", 0, plain), "A(\"m1\") \u{276f} ");
        assert_eq!(
            prompt("A(\"m1\")", "/tmp", 0, plain),
            "A(\"m1\") /tmp \u{276f} "
        );
    }

    #[test]
    fn prompt_spells_out_what_would_act_on_the_terminal() {
        assert_eq!(
            prompt("A(\"m1\")", "/tmp/x\x1b]0;title\x07\x1b[2J", 0, plain),
            "A(\"m1\") /tmp/x^[]0;title^G^[[2J \u{276f} "
        );
        assert_eq!(
            prompt("A(\"\x1b[8m\")", "/a\u{202e}b", 0, plain),
            "A(\"^[[8m\") /a\\u{202e}b \u{276f} "
        );
    }

    #[test]
    fn prompt_shows_a_nonzero_status() {
        assert_eq!(prompt("a", "/tmp", 7, plain), "a /tmp [7] \u{276f} ");
        assert_eq!(prompt("a", "", 255, plain), "a [255] \u{276f} ");
    }

    #[test]
    fn prompt_paints_each_part() {
        let tagged = |part: PromptPart, text: &str| format!("<{part:?}:{text}>");
        assert_eq!(
            prompt("a", "/tmp", 7, tagged),
            "<Agent:a> <Cwd:/tmp> <Status:[7]> <Marker { ok: false }:\u{276f}> "
        );
        assert_eq!(
            prompt("a", "/", 0, tagged),
            "<Agent:a> <Cwd:/> <Marker { ok: true }:\u{276f}> "
        );
    }

    #[test]
    fn lookup_command_quotes_what_the_shell_would_split() {
        assert_eq!(
            lookup_command(
                "golem",
                &strings(&["--profile", "my profile"]),
                "A(\"m1\")",
                "k-1",
            ),
            "golem --profile 'my profile' invocation get 'A(\"m1\").k-1'"
        );
    }

    #[test]
    fn global_args_select_the_same_agent() {
        assert_eq!(global_args(None, None, None), Vec::<String>::new());
        assert_eq!(
            global_args(
                Some(Path::new("/etc/golem")),
                Some("staging"),
                Some(&GlobalEnvironmentSelector::Local)
            ),
            strings(&[
                "--config-dir",
                "/etc/golem",
                "--profile",
                "staging",
                "--local"
            ])
        );
        assert_eq!(
            global_args(None, None, Some(&GlobalEnvironmentSelector::Cloud)),
            strings(&["--cloud"])
        );
    }

    #[test]
    fn late_cursor_reports_are_removed_from_plain_lines() {
        assert_eq!(strip_cursor_reports("\x1b[12;1Rpwd"), "pwd");
        assert_eq!(strip_cursor_reports("ec\x1b[3;40Rho x"), "echo x");
        assert_eq!(strip_cursor_reports("ls\x1b[1;1R\x1b[1;1R"), "ls");
    }

    #[test]
    fn a_session_that_lost_output_does_not_end_with_success() {
        assert_eq!(ended(0, false), 0);
        assert_eq!(ended(7, false), 7);
        // The commands ran, but this process failed to deliver what they wrote.
        assert_eq!(ended(0, true), 1);
        assert_eq!(ended(7, true), 7);
    }

    #[test]
    fn other_escapes_stay_in_plain_lines() {
        for line in [
            "printf '\x1b[1m'",
            "echo \x1b[12;R",
            "echo [3;4R",
            "pwd",
            "",
        ] {
            assert_eq!(strip_cursor_reports(line), line, "{line:?}");
        }
    }

    #[test]
    fn an_unanswered_or_failed_request_leaves_the_outcome_unknown() {
        for status in [None, Some(500), Some(502), Some(503)] {
            assert_eq!(
                classify_invoke_error(status, "lost".to_string()),
                CallFailure::Unknown("lost".to_string()),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_refused_request_is_a_definite_failure() {
        assert_eq!(
            classify_invoke_error(Some(403), "no".to_string()),
            CallFailure::Denied("no".to_string())
        );
        for status in [400, 404, 409, 422] {
            assert_eq!(
                classify_invoke_error(Some(status), "bad".to_string()),
                CallFailure::Rpc("bad".to_string()),
                "{status}"
            );
        }
    }

    fn rejection(code: PublicErrorCode) -> CallFailure {
        classify_live_error(SessionTransportError::Rejected {
            code,
            message: "no".to_string(),
        })
    }

    #[test]
    fn a_rejected_live_call_is_a_definite_failure_as_a_refused_request_is() {
        // The live form of a 403.
        assert_eq!(
            rejection(PublicErrorCode::Unauthorized),
            CallFailure::Denied("no".to_string())
        );
        // The live forms of the other refusals.
        for code in [
            PublicErrorCode::AuthenticationFailed,
            PublicErrorCode::NotFound,
            PublicErrorCode::ValidationError,
            PublicErrorCode::ResourceExhausted,
            PublicErrorCode::RoutingMiss,
        ] {
            assert_eq!(
                rejection(code),
                CallFailure::Rpc("no".to_string()),
                "{code:?}"
            );
        }
    }

    #[test]
    fn a_live_call_that_failed_on_the_server_or_on_the_way_leaves_the_outcome_unknown() {
        // The server's own failure, as a 5xx is one.
        for code in [
            PublicErrorCode::InternalError,
            PublicErrorCode::InvocationFailed,
            PublicErrorCode::ProducerError,
        ] {
            assert_eq!(
                rejection(code),
                CallFailure::Unknown("no".to_string()),
                "{code:?}"
            );
        }
        // No answer at all.
        assert_eq!(
            classify_live_error(SessionTransportError::Closed),
            CallFailure::Unknown("invocation session connection closed".to_string())
        );
    }

    #[test]
    fn the_editor_needs_both_stdin_and_stdout_on_a_terminal() {
        assert_eq!(input_mode(true, true, false), InputMode::Editor);
        assert_eq!(input_mode(true, false, false), InputMode::PromptedLines);
        assert_eq!(input_mode(false, true, false), InputMode::Lines);
        assert_eq!(input_mode(false, false, false), InputMode::Lines);
    }

    #[test]
    fn an_ai_agent_at_a_terminal_gets_plain_lines_after_a_prompt() {
        // The editor would redraw its line and ask the terminal where the cursor is.
        assert_eq!(input_mode(true, true, true), InputMode::PromptedLines);
        assert_eq!(input_mode(true, false, true), InputMode::PromptedLines);
        assert_eq!(input_mode(false, true, true), InputMode::Lines);
        assert_eq!(input_mode(false, false, true), InputMode::Lines);
    }

    #[test]
    fn colours_are_for_a_person_at_a_terminal_when_the_cli_colours_its_output() {
        assert!(decorated(InputMode::Editor, true, false));
        assert!(decorated(InputMode::PromptedLines, true, false));
        // Piped input, the CLI's colours switched off, and an AI agent driving the session.
        assert!(!decorated(InputMode::Lines, true, false));
        assert!(!decorated(InputMode::Editor, false, false));
        assert!(!decorated(InputMode::PromptedLines, true, true));
        assert!(!decorated(InputMode::Editor, true, true));
    }

    #[test]
    fn exit_status_follows_the_outcome() {
        assert_eq!(exit_code(Outcome::Ran(0)), 0);
        assert_eq!(exit_code(Outcome::Ran(7)), 7);
        assert_eq!(exit_code(Outcome::NotRun), NOT_RUN_EXIT);
        assert_eq!(exit_code(Outcome::Interrupted), INTERRUPTED_EXIT);
    }

    #[test]
    fn a_run_result_decodes_including_nonzero_status() {
        assert_eq!(
            decode_result(success(bash_result("/tmp", 7))),
            Ok(BashResult {
                exit_code: 7,
                cwd: "/tmp".to_string(),
            })
        );
    }

    #[test]
    fn extra_result_fields_are_ignored() {
        let mut value = bash_result("/", 0);
        let (graph, SchemaValue::Record { mut fields }) = value.clone().into_parts() else {
            unreachable!()
        };
        let SchemaType::Record {
            fields: mut types, ..
        } = graph.root.clone()
        else {
            unreachable!()
        };
        types.push(NamedFieldType {
            name: "extra".to_string(),
            body: SchemaType::bool(),
            metadata: Default::default(),
        });
        fields.push(SchemaValue::Bool(true));
        value = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::record(types)),
            SchemaValue::Record { fields },
        );
        assert_eq!(decode_result(success(value)).unwrap().cwd, "/");
    }

    #[test]
    fn a_result_without_a_directory_is_undecodable() {
        let value = record(vec![("exit_code", SchemaType::u8(), SchemaValue::U8(0))]);
        assert!(matches!(
            decode_result(success(value)),
            Err(CallFailure::Undecodable(_))
        ));
    }

    #[test]
    fn a_mistyped_or_missing_result_is_undecodable() {
        let mistyped = record(vec![("cwd", SchemaType::u32(), SchemaValue::U32(1))]);
        assert!(matches!(
            decode_result(success(mistyped)),
            Err(CallFailure::Undecodable(_))
        ));
        let empty = Some(NativeToolResult::Success(NativeToolSuccess {
            result: None,
        }));
        assert!(matches!(
            decode_result(empty),
            Err(CallFailure::Undecodable(_))
        ));
        assert!(matches!(
            decode_result(None),
            Err(CallFailure::Undecodable(_))
        ));
    }

    #[test]
    fn a_declared_tool_error_keeps_its_name_and_reason() {
        let error = SerializableToolRpcError::RemoteToolError(Box::new(
            SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                name: "invalid-cwd".to_string(),
                payload: TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::string()),
                    SchemaValue::String("/gone: no such directory".to_string()),
                ),
            })),
        ));
        assert_eq!(
            decode_result(failure(error)),
            Err(CallFailure::Named {
                name: "invalid-cwd".to_string(),
                detail: "/gone: no such directory".to_string(),
            })
        );
    }

    #[test]
    fn denials_and_other_failures_stay_distinct() {
        assert_eq!(
            decode_result(failure(SerializableToolRpcError::Denied(
                "filesystem access denied".to_string()
            ))),
            Err(CallFailure::Denied("filesystem access denied".to_string()))
        );
        for error in [
            SerializableToolRpcError::RemoteInternalError("trap".to_string()),
            SerializableToolRpcError::NotFound("gone".to_string()),
            SerializableToolRpcError::Cancelled,
            SerializableToolRpcError::RemoteToolError(Box::new(
                SerializableToolError::InvalidInput("bad".to_string()),
            )),
        ] {
            assert!(
                matches!(
                    decode_result(failure(error.clone())),
                    Err(CallFailure::Rpc(_))
                ),
                "{error:?}"
            );
        }
    }

    /// A typed value as a live session carries it.
    fn public(value: TypedSchemaValue) -> PublicTypedValue {
        let (graph, value) = value.into_parts();
        let value = encode_public_schema_value(&graph, &graph.root, &value, |_, _| {
            unreachable!("these values hold no streams")
        })
        .unwrap();
        PublicTypedValue { graph, value }
    }

    fn live_success(value: TypedSchemaValue) -> PublicInvocationResult {
        PublicInvocationResult::ToolSuccess {
            result: Some(public(value)),
        }
    }

    fn live_failure(code: &str, message: Option<&str>) -> PublicInvocationResult {
        PublicInvocationResult::ToolFailure {
            code: code.to_string(),
            message: message.map(str::to_string),
            custom_error: None,
        }
    }

    #[test]
    fn a_live_run_result_decodes_as_a_scalar_one_does() {
        assert_eq!(
            decode_live_result(live_success(bash_result("/tmp", 130))),
            Ok(BashResult {
                exit_code: 130,
                cwd: "/tmp".to_string(),
            })
        );
    }

    #[test]
    fn a_live_success_without_a_result_is_undecodable() {
        assert_eq!(
            decode_live_result(PublicInvocationResult::ToolSuccess { result: None }),
            Err(CallFailure::Undecodable(
                "the call succeeded without a result".to_string()
            ))
        );
    }

    #[test]
    fn a_live_result_of_another_shape_is_undecodable() {
        let other = record(vec![("cwd", SchemaType::u32(), SchemaValue::U32(1))]);
        let Err(CallFailure::Undecodable(reason)) = decode_live_result(live_success(other)) else {
            panic!("a record that is not a `run` result was decoded");
        };
        assert!(reason.starts_with("not a `run` result"), "{reason}");
    }

    #[test]
    fn a_live_answer_that_is_no_tool_result_is_undecodable() {
        assert_eq!(
            decode_live_result(PublicInvocationResult::None),
            Err(CallFailure::Undecodable(
                "the response carried no result".to_string()
            ))
        );
    }

    #[test]
    fn a_live_declared_tool_error_keeps_its_name_and_reason() {
        let payload = TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::string()),
            SchemaValue::String("/gone: no such directory".to_string()),
        );
        assert_eq!(
            decode_live_result(PublicInvocationResult::ToolFailure {
                code: "custom-error".to_string(),
                message: Some("invalid-cwd".to_string()),
                custom_error: Some(public(payload)),
            }),
            Err(CallFailure::Named {
                name: "invalid-cwd".to_string(),
                detail: "/gone: no such directory".to_string(),
            })
        );
    }

    #[test]
    fn a_live_denial_stays_a_denial() {
        assert_eq!(
            decode_live_result(live_failure("denied", Some("filesystem access denied"))),
            Err(CallFailure::Denied("filesystem access denied".to_string()))
        );
    }

    #[test]
    fn a_live_failure_is_worded_as_the_scalar_one() {
        for (code, words) in [
            ("protocol-error", "protocol error"),
            ("not-found", "not found"),
            ("remote-internal-error", "internal error"),
            ("resource-exhausted", "resource exhausted"),
            ("invalid-tool-name", "invalid tool name"),
            ("invalid-command-path", "invalid command path"),
            ("invalid-input", "invalid input"),
            ("constraint-violation", "constraint violation"),
            ("invalid-result", "invalid result"),
        ] {
            assert_eq!(
                decode_live_result(live_failure(code, Some("why"))),
                Err(CallFailure::Rpc(format!("{words}: why"))),
                "{code}"
            );
        }
    }

    #[test]
    fn a_live_cancelled_call_is_a_failed_call() {
        assert_eq!(
            decode_live_result(live_failure("cancelled", None)),
            Err(CallFailure::Rpc("cancelled".to_string()))
        );
    }

    #[test]
    fn a_live_failure_with_an_unknown_code_is_named_by_the_code() {
        assert_eq!(
            decode_live_result(live_failure("something-new", Some("why"))),
            Err(CallFailure::Rpc("something-new".to_string()))
        );
    }

    #[test]
    fn help_and_tools_alone_are_local() {
        assert_eq!(local_command("help"), Some(LocalCommand::Help));
        assert_eq!(local_command("  tools "), Some(LocalCommand::Tools));
        // Anything more is a command for bash, which has its own `help`.
        for line in [
            "help cd",
            "builtin help",
            "command tools",
            "tools --help",
            "help; ls",
        ] {
            assert_eq!(local_command(line), None, "{line:?}");
        }
    }

    #[test]
    fn a_cancel_answer_says_whether_the_command_still_runs() {
        assert_eq!(classify_cancel(Ok(true)), CancelOutcome::Cancelled);
        // Golem answers "not cancelled" only for a call that already has its result.
        assert_eq!(classify_cancel(Ok(false)), CancelOutcome::Finished);
        assert_eq!(
            classify_cancel(Err((
                Some("CANNOT_CANCEL_RUNNING_INVOCATION".to_string()),
                "Cannot cancel a running invocation".to_string()
            ))),
            CancelOutcome::Running { error: None }
        );
        assert_eq!(
            classify_cancel(Err((
                Some("INVOCATION_NOT_FOUND".to_string()),
                "Invocation not found".to_string()
            ))),
            CancelOutcome::Running {
                error: Some("Invocation not found".to_string())
            }
        );
        assert_eq!(
            classify_cancel(Err((None, "connection refused".to_string()))),
            CancelOutcome::Running {
                error: Some("connection refused".to_string())
            }
        );
    }

    #[test]
    fn the_interruption_message_names_what_happens_next() {
        assert_eq!(
            interrupted_message(&CancelOutcome::Cancelled, "A(\"a\")", Some(30)),
            "Cancelled before it started."
        );
        assert_eq!(
            interrupted_message(&CancelOutcome::Finished, "A(\"a\")", Some(30)),
            "The command had already finished."
        );
        assert_eq!(
            interrupted_message(
                &CancelOutcome::Running {
                    error: Some("no\x1b[2J answer".to_string())
                },
                "A(\"\x1b[8m\")",
                None
            ),
            "The cancel request failed: no^[[2J answer. Stopped waiting. The command is still \
             running on A(\"^[[8m\") and stops at the tool's time limit at the latest. Your next \
             command will wait behind it."
        );
        assert_eq!(
            interrupted_message(
                &CancelOutcome::Running { error: None },
                "A(\"a\")",
                Some(30)
            ),
            "Stopped waiting. The command is still running on A(\"a\") and stops at its time \
             limit (30 s) at the latest. Your next command will wait behind it."
        );
        assert_eq!(
            interrupted_message(
                &CancelOutcome::Running {
                    error: Some("connection refused".to_string())
                },
                "A(\"a\")",
                None
            ),
            "The cancel request failed: connection refused. Stopped waiting. The command is \
             still running on A(\"a\") and stops at the tool's time limit at the latest. Your \
             next command will wait behind it."
        );
    }

    #[test]
    fn help_says_what_ctrl_c_does_to_a_running_command() {
        // A tool that cannot stop a command: the session stops waiting for it.
        let waiting = help_text("bash", None, false);
        assert!(
            waiting.contains(
                "  Ctrl+C      clear the line; while a command runs, stop waiting for it\n"
            ),
            "{waiting}"
        );
        // A tool that can: the first Ctrl+C stops the command.
        let stopping = help_text("bash", None, true);
        assert!(
            stopping.contains(
                "  Ctrl+C      clear the line; while a command runs, stop it; again, stop waiting\n"
            ),
            "{stopping}"
        );
        // Nothing else in the text depends on it.
        assert_eq!(
            waiting.replace("stop waiting for it", ""),
            stopping.replace("stop it; again, stop waiting", "")
        );
    }

    #[test]
    fn help_explains_the_session_and_its_limits() {
        let text = help_text("bash", None, false);
        for expected in [
            "fresh shell on the agent, through its `bash` tool",
            "Only the directory carries over",
            "after 600 seconds",
            "2 MiB",
            "Tab ",
            "Ctrl+C ",
            "tools ",
            "exit [N]",
        ] {
            assert!(
                text.contains(expected),
                "{expected:?} is missing from:\n{text}"
            );
        }
        assert!(help_text("sh", Some(45), false).contains("stops a command after 45 seconds"));
        assert!(!text.ends_with('\n'));
        assert!(
            text.contains("exit [N]    leave, with status N or else the last command's"),
            "{text}"
        );

        // The limits are the built-in bash tool's; another binding has its own.
        let other = help_text("sh", None, false);
        assert!(
            !other.contains("600 seconds") && !other.contains("2 MiB"),
            "{other}"
        );
        assert!(
            other.contains("`--timeout` sets how long a command may run"),
            "{other}"
        );
        assert!(help_text("s\x1b[2Jh", None, false).contains("its `s^[[2Jh` tool"));
    }

    #[test]
    fn a_failed_agent_is_named_as_the_reason() {
        assert_eq!(
            failed_agent_notice("A(\"a\")"),
            "A(\"a\") has failed and runs no commands until it is recovered or made again."
        );
    }

    #[test]
    fn a_sandboxed_agent_is_named_as_the_reason() {
        assert_eq!(
            sandboxed_agent_notice("A(\"a\")"),
            "A(\"a\") is a never-live sandbox. It only replays its history and runs no commands."
        );
    }

    #[test]
    fn piped_lines_are_gathered_into_whole_commands() {
        let mut gathered = Gathered::default();
        assert_eq!(gathered.push("echo one").as_deref(), Some("echo one"));
        assert!(gathered.is_empty());

        // An open construct is held until the line that closes it.
        assert_eq!(gathered.push("if false; then"), None);
        assert!(!gathered.is_empty());
        assert_eq!(gathered.push("  rm keep-me"), None);
        assert_eq!(
            gathered.push("fi").as_deref(),
            Some("if false; then\n  rm keep-me\nfi")
        );

        // A here-document's text belongs to its command, blank lines included.
        assert_eq!(gathered.push("cat > notes <<EOF"), None);
        assert_eq!(gathered.push("rm precious"), None);
        assert_eq!(gathered.push(""), None);
        assert_eq!(
            gathered.push("EOF").as_deref(),
            Some("cat > notes <<EOF\nrm precious\n\nEOF")
        );

        assert_eq!(gathered.push("echo one \\"), None);
        assert_eq!(gathered.push("two").as_deref(), Some("echo one \\\ntwo"));

        // Input that ends inside a command: bash is given what there is, and reports it.
        assert_eq!(gathered.push("for f in a b; do"), None);
        assert_eq!(gathered.finish().as_deref(), Some("for f in a b; do"));
        assert_eq!(gathered.finish(), None);
    }

    #[test]
    fn a_line_of_blanks_or_comments_runs_nothing() {
        for line in ["", "   ", "# end of script", "  # a\n# b\n"] {
            assert!(runs_nothing(line), "{line:?}");
        }
        for line in [
            "echo # not all comment",
            "echo '#'",
            ": # no-op",
            "#!/bin/sh\necho hi",
        ] {
            assert!(!runs_nothing(line), "{line:?}");
        }
    }

    #[test]
    fn the_banner_points_at_help() {
        let text = banner("A(\"a\")", "bash");
        assert!(
            text.starts_with("Connected to A(\"a\") via `bash`."),
            "{text}"
        );
        assert!(text.contains("Type `help`"), "{text}");
        assert!(banner("A(\"\x1b[2J\")", "bash").starts_with("Connected to A(\"^[[2J\")"));
    }

    #[test]
    fn tools_are_listed_with_their_summaries() {
        assert_eq!(tools_listing(&[]), "No tools are bound to this agent.");
        assert_eq!(
            tools_listing(&[
                ("bash".to_string(), String::new()),
                ("fixture".to_string(), "Test commands".to_string()),
            ]),
            "  bash\n  fixture  Test commands\nRun `NAME --help` at the prompt for a tool's \
             commands."
        );
        // A tool's name and summary are the agent's to choose.
        assert_eq!(
            tools_listing(&[("x\x1b[2J".to_string(), "a\x1b]0;t\x07b\nc".to_string())]),
            "  x^[[2J  a^[]0;t^Gb^Jc\nRun `NAME --help` at the prompt for a tool's commands."
        );
    }

    /// What the screen gets for `pieces`: `true` for a chunk of stderr, `false` for stdout, with
    /// stdout written as it is.
    fn dimmed(pieces: &[(bool, &[u8])]) -> Vec<u8> {
        let mut dimming = Dimming::default();
        let mut screen = Vec::new();
        for (stderr, chunk) in pieces {
            if *stderr {
                screen.extend_from_slice(&dimming.stderr(chunk));
            } else {
                screen.extend_from_slice(dimming.end());
                screen.extend_from_slice(chunk);
            }
        }
        screen.extend_from_slice(dimming.end());
        screen
    }

    #[test]
    fn stderr_is_dimmed_as_one_run_that_ends_at_stdout_and_at_the_end() {
        assert_eq!(dimmed(&[]), b"");
        assert_eq!(dimmed(&[(true, b"")]), b"");
        assert_eq!(dimmed(&[(true, b"warn\n")]), b"\x1b[2mwarn\n\x1b[0m");
        assert_eq!(
            dimmed(&[
                (true, b"a\n"),
                (true, b"b\n"),
                (false, b"out\n"),
                (true, b"c\n")
            ]),
            b"\x1b[2ma\nb\n\x1b[0mout\n\x1b[2mc\n\x1b[0m"
        );
        // Bytes that are not UTF-8 pass through inside the dim.
        assert_eq!(dimmed(&[(true, b"\xff\n")]), b"\x1b[2m\xff\n\x1b[0m");
    }

    #[test]
    fn a_character_split_over_two_chunks_of_stderr_stays_whole() {
        // "é" is 0xC3 0xA9.
        assert_eq!(
            dimmed(&[(true, b"caf\xc3"), (true, b"\xa9\n")]),
            b"\x1b[2mcaf\xc3\xa9\n\x1b[0m"
        );
    }

    #[test]
    fn stderr_with_its_own_escape_codes_is_left_alone_from_its_first_escape_byte() {
        assert_eq!(
            dimmed(&[(true, b"\x1b[31mred\x1b[0m\n")]),
            b"\x1b[31mred\x1b[0m\n"
        );
        // An escape sequence split over two chunks gets nothing inside it.
        assert_eq!(
            dimmed(&[
                (true, b"warn "),
                (true, b"\x1b[3"),
                (true, b"1mred\n"),
                (true, b"x\n")
            ]),
            b"\x1b[2mwarn \x1b[0m\x1b[31mred\nx\n"
        );
        // The reset goes right before the first escape byte of a chunk.
        assert_eq!(
            dimmed(&[(true, b"a\n"), (true, b"b\x1b[1mc\n")]),
            b"\x1b[2ma\nb\x1b[0m\x1b[1mc\n"
        );
    }
}
