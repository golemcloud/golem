//! Project owner bindings into shell commands without copying the CLI argument grammar.

#[cfg(target_arch = "wasm32")]
use bash_shell::commands::CommandDescriptor;
use bash_shell::commands::{
    CommandFuture, CommandInvoker, CommandOutput, OutputWriter, PreparedCommand,
};
#[cfg(target_arch = "wasm32")]
use bash_shell::session::Session;
use golem_rust::bindings::golem::tool::streams::{
    ByteStreamCloseCause, ByteStreamFailure, StreamWriteError,
};
use golem_schema::tool::{
    Tool,
    process::{
        ParsedProcessCommand, command_line_error, parse_command, process_status_type,
        render_custom_error, render_result,
    },
};
use golem_schema::{SchemaGraph, TypedSchemaValue};
use std::collections::{BTreeMap, HashMap};
#[cfg(target_arch = "wasm32")]
use std::sync::Arc;

/// The most stdin a bound command takes; its output has no limit and streams as it arrives.
#[cfg(target_arch = "wasm32")]
pub(crate) const MAX_STDIN_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct Catalog {
    tools: BTreeMap<String, Tool>,
}

impl Catalog {
    pub(crate) fn new(tools: BTreeMap<String, Tool>) -> Result<Self, String> {
        for (name, tool) in &tools {
            golem_schema::tool::validation::validate_tool(tool).map_err(|errors| {
                let errors = errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                format!("invalid tool {name:?}: {errors}")
            })?;
            for command in &tool.commands.nodes {
                if let Some(result) = command.body.as_ref().and_then(|body| body.result.as_ref()) {
                    process_status_type(&tool.schema, &result.type_)
                        .map_err(|error| format!("invalid tool {name:?}: {error}"))?;
                }
            }
        }
        Ok(Self { tools })
    }
}

impl Catalog {
    fn prepare_invocation(
        &self,
        name: &str,
        args: &[String],
        variables: &HashMap<String, String>,
    ) -> Result<Invocation, CommandOutput> {
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| failure(127, "tool is not bound"))?;
        let parsed = parse_command(tool, args, variables)
            .map_err(|message| failure(2, command_line_error(message)))?;
        match parsed {
            ParsedProcessCommand::Help(text) => Err(CommandOutput {
                stdout: text.into_bytes(),
                stderr: vec![],
                exit_code: 0,
            }),
            ParsedProcessCommand::Invoke {
                command_path,
                input,
                stdin,
                stdout,
                stderr,
                result,
                result_is_status,
                errors,
            } => Ok(Invocation {
                name: name.into(),
                path: command_path,
                input: *input,
                stdin,
                stdout,
                stderr,
                result,
                result_is_status,
                errors,
            }),
        }
    }
}

impl CommandInvoker for Catalog {
    fn prepare(
        &self,
        name: &str,
        args: &[String],
        variables: &HashMap<String, String>,
    ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
        self.prepare_invocation(name, args, variables)
            .map(|invocation| Box::new(invocation) as Box<dyn PreparedCommand>)
    }
}

// RPC-only fields are still exercised by native argument-parity tests.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
struct Invocation {
    name: String,
    path: Vec<String>,
    input: TypedSchemaValue,
    stdin: bool,
    stdout: bool,
    stderr: bool,
    result: Option<Box<SchemaGraph>>,
    result_is_status: bool,
    errors: BTreeMap<String, u8>,
}

impl PreparedCommand for Invocation {
    fn takes_stdin(&self) -> bool {
        self.stdin
    }

    fn invoke<'a>(
        &'a self,
        stdin: Option<Vec<u8>>,
        stdout: OutputWriter<'a>,
        stderr: OutputWriter<'a>,
    ) -> CommandFuture<'a> {
        Box::pin(async move {
            #[cfg(target_arch = "wasm32")]
            {
                transport::invoke(self, stdin, stdout, stderr).await
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let _ = (stdin, stdout, stderr);
                Ok(failure(1, "bound tools require a Golem host"))
            }
        })
    }
}

/// The exit status and stderr line for a failed tool call: denied 3, not found 127, cancelled
/// 130, invalid input 2, a declared error's own status (1 when undeclared), anything else 1.
/// A custom error's payload is rendered redacted and never debug-printed: it may carry
/// capabilities.
fn rpc_failure(
    error: golem_rust::schema::wit::wire::RpcError,
    declared: &BTreeMap<String, u8>,
) -> (u8, String) {
    use golem_rust::schema::wit::wire::{AgentError, RpcError, ToolError};
    match error {
        RpcError::Denied(message) => (3, message),
        RpcError::NotFound(message) => (127, message),
        RpcError::Cancelled(message) => (130, message),
        RpcError::RemoteToolError(ToolError::Cancelled) => {
            (130, "tool invocation was cancelled".into())
        }
        RpcError::RemoteAgentError(AgentError::Cancelled) => {
            (130, "invocation was cancelled".into())
        }
        RpcError::RemoteToolError(
            ToolError::InvalidInput(message) | ToolError::ConstraintViolation(message),
        ) => (2, message),
        RpcError::RemoteToolError(ToolError::CustomError(custom)) => {
            let payload = golem_rust::decode_typed_schema_value(&custom.payload).ok();
            render_custom_error(&custom.name, payload.as_ref(), declared)
        }
        RpcError::RemoteToolError(ToolError::InvalidToolName(name)) => {
            (1, format!("invalid tool name: {name}"))
        }
        RpcError::RemoteToolError(ToolError::InvalidCommandPath(path)) => {
            (1, format!("invalid command path: {}", path.join(" ")))
        }
        RpcError::ProtocolError(message)
        | RpcError::RemoteInternalError(message)
        | RpcError::Conflict(message)
        | RpcError::ReentrantCall(message)
        | RpcError::ResourceExhausted(message)
        | RpcError::RemoteToolError(ToolError::InvalidResult(message))
        | RpcError::RemoteAgentError(
            AgentError::InvalidInput(message)
            | AgentError::InvalidMethod(message)
            | AgentError::InvalidType(message)
            | AgentError::InvalidAgentId(message),
        ) => (1, message),
        // A tool call cannot return an agent's custom error. Do not debug-print its payload:
        // the shared RPC error can carry capabilities here as well.
        RpcError::RemoteAgentError(AgentError::CustomError(_)) => {
            (1, "unexpected remote agent custom error".into())
        }
    }
}

/// How a bound command is named in its diagnostics: the tool, then its subcommand path.
fn command_label(name: &str, path: &[String]) -> String {
    std::iter::once(name)
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The stderr line for an output channel that ended with a failure item. A crashed tool's
/// streams and its call error carry the same text, and the call error follows on stderr, so the
/// line leaves out a text that `call_error` repeats.
fn output_failure_line(
    command: &str,
    channel: &str,
    failure: &ByteStreamFailure,
    call_error: Option<&str>,
) -> String {
    format!(
        "{command}: {channel}: {}",
        stream_failure_text(failure, call_error)
    )
}

/// The stderr line for a write to a bound command's stdin that failed.
fn stdin_failure_line(command: &str, error: &StreamWriteError) -> String {
    let reason = match error {
        StreamWriteError::Closed(ByteStreamCloseCause::Finished) => "closed".to_string(),
        StreamWriteError::Closed(ByteStreamCloseCause::ConsumerCancelled) => {
            "closed by the tool".to_string()
        }
        StreamWriteError::Closed(ByteStreamCloseCause::Failed(failure)) => {
            stream_failure_text(failure, None)
        }
        StreamWriteError::ConcurrentOperation => "concurrent write".to_string(),
    };
    format!("{command}: stdin: {reason}")
}

/// A stream failure in plain words, never debug-printed. `repeated` is a text that the caller
/// writes anyway; a failure text equal to it is left out.
fn stream_failure_text(failure: &ByteStreamFailure, repeated: Option<&str>) -> String {
    match failure {
        ByteStreamFailure::Cancelled => "cancelled".to_string(),
        ByteStreamFailure::Abandoned => "abandoned".to_string(),
        ByteStreamFailure::ResourceExhausted => "resource exhausted".to_string(),
        ByteStreamFailure::Failed(details) if repeated == Some(details.as_str()) => {
            "failed".to_string()
        }
        ByteStreamFailure::Failed(details) => format!("failed: {details}"),
    }
}

/// ProcessExitStatus controls shell status; all other results retain their rendering behavior.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn apply_result(
    output: &mut CommandOutput,
    stdout: bool,
    result_is_status: bool,
    declared: Option<&SchemaGraph>,
    wire: Option<golem_rust::schema::wit::wire::SchemaValueTree>,
) {
    if stdout && !result_is_status {
        return;
    }
    let result = wire
        .map(golem_rust::decode_schema_value)
        .transpose()
        .map_err(|error| format!("result: {error:?}"))
        .and_then(|value| render_result(stdout, result_is_status, declared, value.as_ref()));
    match result {
        Ok(result) => {
            if output.exit_code == 0 {
                output.exit_code = result.exit_code;
            }
            if let Some(stdout) = result.stdout {
                output.stdout = stdout;
            }
        }
        Err(error) => {
            output.exit_code = 1;
            output.stderr.extend(format!("{error}\n").bytes());
        }
    }
}

fn failure(exit_code: u8, message: impl std::fmt::Display) -> CommandOutput {
    CommandOutput {
        stdout: vec![],
        stderr: format!("{message}\n").into_bytes(),
        exit_code,
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn install(session: &mut Session) -> Result<Vec<String>, String> {
    use golem_rust::bindings::golem::tool::host;
    use golem_schema::tool::wit::decode_tool;
    let mut tools = BTreeMap::new();
    for registered in host::get_all_tools().await {
        let tool = decode_tool(registered.definition).map_err(|error| {
            log::error!("tool discovery failed: {error:?}");
            format!("tool discovery failed: {error:?}")
        })?;
        if tools.insert(registered.lookup_name, tool).is_some() {
            return Err("duplicate bound tool name".into());
        }
    }
    install_catalog(session, Catalog::new(tools)?)
}

#[cfg(target_arch = "wasm32")]
fn install_catalog(session: &mut Session, catalog: Catalog) -> Result<Vec<String>, String> {
    let descriptors = catalog
        .tools
        .keys()
        .map(|name| CommandDescriptor {
            name: name.clone(),
            help: format!("Invoke the bound {name} tool; use --help for its command metadata."),
        })
        .collect();
    session.register_commands(descriptors, Arc::new(catalog))
}

#[cfg(target_arch = "wasm32")]
#[path = "transport.rs"]
mod transport;

#[cfg(test)]
mod tests;
