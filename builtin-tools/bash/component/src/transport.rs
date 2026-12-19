use super::{CommandOutput, Invocation, MAX_ATTACHMENT_BYTES, OutputFailure, failure};
use golem_rust::bindings::golem::tool::{host, streams};

type OutputReader = wit_bindgen::StreamReader<Result<Vec<u8>, streams::ByteStreamFailure>>;

pub(super) async fn invoke(call: &Invocation, stdin: Option<Vec<u8>>) -> CommandOutput {
    let input = match golem_rust::encode_typed_schema_value(&call.input) {
        Ok(input) => input,
        Err(error) => return failure(2, format!("invalid canonical input: {error:?}")),
    };
    let rpc = host::ToolRpc::new(&call.name);
    let (writer, stdin) = match stdin {
        Some(bytes) => {
            if bytes.len() > MAX_ATTACHMENT_BYTES {
                log::warn!("{}: stdin attachment limit exceeded", call.path.join(" "));
                return failure(1, "stdin attachment limit exceeded");
            }
            let (writer, source, watcher) = host::create_stdin();
            // No native read is outstanding: the finite pump owns the bytes.
            drop(watcher);
            (Some((writer, bytes)), Some(source))
        }
        None => (None, None),
    };
    let (stdout, reader) = if call.stdout {
        let (target, reader) = host::create_output();
        (Some(target), Some(reader))
    } else {
        (None, None)
    };
    // Attached only when the tool declares stderr: the host rejects an undeclared attachment.
    let (stderr, error_reader) = if call.stderr {
        let (target, reader) = host::create_output();
        (Some(target), Some(reader))
    } else {
        (None, None)
    };
    let pump = async {
        if let Some((writer, bytes)) = writer {
            for chunk in bytes.chunks(64 * 1024) {
                writer.write(chunk.to_vec()).await?;
            }
            writer.finish().await?;
        }
        Ok::<_, streams::StreamWriteError>(())
    };
    // Every reader is drained in the same join as the terminal wait: an undrained one would stall
    // the provider once its buffer fills. Dropping this native async call cancels the nested
    // operation when kill or the end of run terminates the owning shell process.
    let (terminal, pumped, (stdout, stdout_failure), (stderr, stderr_failure)) = futures::join!(
        rpc.invoke_and_await(call.path.clone(), input, stdin, stdout, stderr),
        pump,
        drain(reader),
        drain(error_reader)
    );
    let command = super::command_label(&call.name, &call.path);
    let terminal = terminal.map_err(|error| super::rpc_failure(error, &call.errors));
    let call_error = terminal.as_ref().err().map(|(_, message)| message.as_str());
    // The provider's own stderr comes first, then the shell's diagnostics about the call.
    let mut output = CommandOutput {
        stdout,
        stderr,
        ..Default::default()
    };
    for (channel, failure) in [("stdout", stdout_failure), ("stderr", stderr_failure)] {
        if let Some(failure) = failure {
            let line = super::output_failure_line(&command, channel, &failure, call_error);
            log::warn!("{line}");
            output.stderr.extend(format!("{line}\n").bytes());
            output.exit_code = 1;
        }
    }
    match terminal {
        Ok(result) => {
            super::apply_result(
                &mut output,
                call.stdout,
                call.result_is_status,
                result.result,
            );
            if let Err(error) = pumped {
                let line = super::stdin_failure_line(&command, &error);
                log::warn!("{line}");
                output.stderr.extend(format!("{line}\n").bytes());
                output.exit_code = 1;
            }
        }
        Err((code, message)) => {
            log::warn!("{command}: exit {code}: {message}");
            output.exit_code = code;
            output.stderr.extend(format!("{message}\n").bytes());
        }
    }
    output
}

/// Reads one declared output channel to its end, keeping at most [`MAX_ATTACHMENT_BYTES`].
async fn drain(reader: Option<OutputReader>) -> (Vec<u8>, Option<OutputFailure>) {
    let mut bytes = Vec::new();
    let Some(mut reader) = reader else {
        return (bytes, None);
    };
    while let Some(item) = reader.next().await {
        let chunk = match item {
            Ok(chunk) => chunk,
            Err(error) => return (bytes, Some(OutputFailure::Stream(error))),
        };
        let remaining = MAX_ATTACHMENT_BYTES - bytes.len();
        bytes.extend(&chunk[..chunk.len().min(remaining)]);
        if chunk.len() > remaining {
            return (bytes, Some(OutputFailure::LimitExceeded));
        }
    }
    (bytes, None)
}
