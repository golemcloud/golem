use super::{CommandOutput, Invocation, MAX_STDIN_ATTACHMENT_BYTES, failure};
use bash_shell::commands::OutputWriter;
use futures::{FutureExt, io::AsyncWriteExt};
use golem_rust::bindings::golem::tool::{host, streams};

type OutputReader = wit_bindgen::StreamReader<Result<Vec<u8>, streams::ByteStreamFailure>>;

/// Runs one bound command and writes its declared output to the shell's `stdout` and `stderr`
/// as each chunk arrives. A write that fails cancels the call and returns the write's error.
pub(super) async fn invoke(
    call: &Invocation,
    stdin: Option<Vec<u8>>,
    stdout: OutputWriter<'_>,
    stderr: OutputWriter<'_>,
) -> std::io::Result<CommandOutput> {
    let input = match golem_rust::encode_typed_schema_value(&call.input) {
        Ok(input) => input,
        Err(error) => return Ok(failure(2, format!("invalid canonical input: {error:?}"))),
    };
    let rpc = host::ToolRpc::new(&call.name);
    let (writer, stdin) = match stdin {
        Some(bytes) => {
            if bytes.len() > MAX_STDIN_ATTACHMENT_BYTES {
                log::warn!("{}: stdin attachment limit exceeded", call.path.join(" "));
                return Ok(failure(1, "stdin attachment limit exceeded"));
            }
            let (writer, source, watcher) = host::create_stdin().await;
            // No native read is outstanding: the finite pump owns the bytes.
            drop(watcher);
            (Some((writer, bytes)), Some(source))
        }
        None => (None, None),
    };
    let (stdout_target, reader) = if call.stdout {
        let (target, reader) = host::create_output().await;
        (Some(target), Some(reader))
    } else {
        (None, None)
    };
    // Attached only when the tool declares stderr: the host rejects an undeclared attachment.
    let (stderr_target, error_reader) = if call.stderr {
        let (target, reader) = host::create_output().await;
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
    // Every reader is forwarded in the same join as the terminal wait: an unread one would stall
    // the provider once its buffer fills. A failed write ends the join, and dropping the terminal
    // wait cancels the call.
    let (terminal, pumped, stdout_failure, stderr_failure) = futures::try_join!(
        rpc.invoke_and_await(
            call.path.clone(),
            input,
            stdin,
            stdout_target,
            stderr_target
        )
        .map(Ok),
        pump.map(Ok),
        forward(reader, stdout),
        forward(error_reader, stderr)
    )?;
    let command = super::command_label(&call.name, &call.path);
    let terminal = terminal.map_err(|error| super::rpc_failure(error, &call.errors));
    let call_error = terminal.as_ref().err().map(|(_, message)| message.as_str());
    // The provider's own stderr is already written; the shell's diagnostics about the call follow.
    let mut output = CommandOutput::default();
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
                call.result.as_deref(),
                result,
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
    Ok(output)
}

/// Writes each chunk of one declared output channel to `writer` as it arrives, unchanged, and
/// gives the failure item the channel ended with.
async fn forward(
    reader: Option<OutputReader>,
    writer: OutputWriter<'_>,
) -> std::io::Result<Option<streams::ByteStreamFailure>> {
    let Some(mut reader) = reader else {
        return Ok(None);
    };
    while let Some(item) = reader.next().await {
        match item {
            Ok(chunk) => writer.write_all(&chunk).await?,
            Err(failure) => return Ok(Some(failure)),
        }
    }
    Ok(None)
}
