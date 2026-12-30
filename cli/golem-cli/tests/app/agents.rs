use crate::app::{
    CLOSED_OUTPUT_EXIT, CloseWhen, ClosedStream, Output, TestContext, cmd, flag,
    merge_into_manifest,
};
use crate::{crate_path, workspace_path};
use std::path::PathBuf;

fn test_data_path() -> PathBuf {
    crate_path().join("test-data")
}
use crate::Tracing;
use anyhow::Context;

use goldenfile::Mint;
use golem_cli::fs;
use golem_cli::model::agent::oplog::{AgentOplogEntryContent, AgentOplogEntryView};
use golem_cli::model::language::GuestLanguage;
use golem_cli::versions;
use golem_common::model::durable_stream::{
    SessionStreamRole, StreamRegisteredRecord, StreamTerminal, StreamTerminalAuthor,
    StreamTerminalOrigin, StreamTerminalRecord,
};
use golem_common::model::oplog::PublicOplogEntry;
use golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION as BASH_VERSION;
use golem_common::schema::FromSchema;
use indoc::{formatdoc, indoc};
use poem::listener::{Acceptor, Listener};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, tag, test, timeout};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use uuid::Uuid;

inherit_test_dep!(Tracing);

pub(super) async fn streaming_invocation_context() -> TestContext {
    let started = std::time::Instant::now();
    let mut ctx = TestContext::new();
    let fixture = workspace_path().join("test-components/golem_it_agent_rpc_rust_release.wasm");
    assert!(
        fixture.is_file(),
        "build the benchmarks test-component group before running streaming tests"
    );
    fs::copy(&fixture, ctx.cwd_path_join("component.wasm")).unwrap();

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: streaming-invocation

            components:
              golem-it:agent-rpc-rust:
                componentWasm: component.wasm
                presets:
                  release: {{}}

            agents:
              ConfiguredRpcTarget:
                config:
                  count: 0
                  label: streaming-fixture

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed

            environments:
              local:
                server: local
                componentPresets: release
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    ctx.start_server().await;
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    eprintln!(
        "STREAMING_CONTEXT_READY directory={} seconds={:.3}",
        ctx.cwd_path_join("").display(),
        started.elapsed().as_secs_f64(),
    );
    ctx
}

pub(super) fn streaming_agent(name: &str) -> String {
    format!(r#"StreamingRpcTarget("{name}")"#)
}

#[test]
#[timeout("15 minutes")]
async fn terminology_synonyms_preserve_deployed_queries() {
    let ctx = streaming_invocation_context().await;
    for (old, new, output_type) in [
        ("agent-type", "actor-type", "agent-type.list"),
        ("tool", "function", "tool.list"),
    ] {
        let old_output = ctx.cli([old, "list", flag::FORMAT, "json"]).await;
        assert!(old_output.success_or_dump());
        let new_output = ctx.cli([new, "list", flag::FORMAT, "json"]).await;
        assert!(new_output.success_or_dump());
        let old_values = old_output.stdout_json::<serde_json::Value>();
        let new_values = new_output.stdout_json::<serde_json::Value>();
        assert!(old_values.iter().any(|value| value["$type"] == output_type));
        assert_eq!(new_values, old_values);
    }
}

async fn start_interrupting_websocket_proxy(
    upstream: &str,
    truncate_accepted_frame: bool,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = reqwest::Url::parse(upstream).unwrap();
    let upstream_host = upstream.host_str().unwrap().to_string();
    let upstream_port = upstream.port_or_known_default().unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    let websocket_claimed = Arc::new(AtomicBool::new(false));
    let interruption_observed = Arc::new(AtomicBool::new(false));
    let observed = interruption_observed.clone();
    let handle = tokio::spawn(async move {
        loop {
            let (mut downstream, _) = listener.accept().await.unwrap();
            let upstream_host = upstream_host.clone();
            let websocket_claimed = websocket_claimed.clone();
            let interruption_observed = interruption_observed.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = downstream.read(&mut buffer).await.unwrap();
                    if read == 0 || request.len() + read > 64 * 1024 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let websocket = String::from_utf8_lossy(&request)
                    .to_ascii_lowercase()
                    .contains("upgrade: websocket");
                let mut upstream =
                    tokio::net::TcpStream::connect((upstream_host.as_str(), upstream_port))
                        .await
                        .unwrap();
                upstream.write_all(&request).await.unwrap();

                let interrupt = websocket
                    && websocket_claimed
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok();
                if !interrupt {
                    let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
                    return;
                }

                let (mut downstream_read, mut downstream_write) = downstream.into_split();
                let (mut upstream_read, mut upstream_write) = upstream.into_split();
                let client_to_server = async {
                    let _ = tokio::io::copy(&mut downstream_read, &mut upstream_write).await;
                };
                let server_to_client = async {
                    let mut seen = Vec::new();
                    loop {
                        let read = upstream_read.read(&mut buffer).await.unwrap();
                        if read == 0 {
                            return;
                        }
                        let previous_len = seen.len();
                        seen.extend_from_slice(&buffer[..read]);
                        if let Some(accepted_offset) = seen
                            .windows(b"invocationAccepted".len())
                            .position(|window| window == b"invocationAccepted")
                        {
                            let write_len = if truncate_accepted_frame {
                                accepted_offset + b"invocationAccepted".len() - previous_len
                            } else {
                                read
                            };
                            downstream_write
                                .write_all(&buffer[..write_len])
                                .await
                                .unwrap();
                            interruption_observed.store(true, Ordering::SeqCst);
                            return;
                        }
                        downstream_write.write_all(&buffer[..read]).await.unwrap();
                        if seen.len() > 64 * 1024 {
                            seen.drain(..seen.len() - 4096);
                        }
                    }
                };
                tokio::select! {
                    _ = client_to_server => {}
                    _ = server_to_client => {}
                }
            });
        }
    });
    (proxy_url, observed, handle)
}

pub(super) async fn run_generated_driver(command: std::process::Command) -> std::process::Output {
    tokio::task::spawn_blocking(move || {
        let mut command = command;
        let program = Path::new(command.get_program())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let directory = command.get_current_dir().unwrap().display().to_string();
        let started = std::time::Instant::now();
        eprintln!("STREAMING_DRIVER_COMMAND start program={program} directory={directory}");
        let output = command.output().unwrap();
        eprintln!(
            "STREAMING_DRIVER_COMMAND end program={program} directory={directory} seconds={:.3} status={}",
            started.elapsed().as_secs_f64(),
            output.status,
        );
        for line in String::from_utf8_lossy(&output.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&output.stderr).lines())
            .filter(|line| line.starts_with("STREAMING_DRIVER_TIMING "))
        {
            eprintln!("{line}");
        }
        output
    })
    .await
    .unwrap()
}

pub(super) fn assert_generated_driver(output: std::process::Output, language: &str, marker: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{language} generated streaming driver failed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stdout.contains(marker),
        "{language} generated streaming driver omitted {marker}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
}

/// Each streamed line names the invocation that wrote it, and the stream of an invocation ends
/// at the finish of that invocation. `agent stream` names the invocation of each line in the same
/// way.
#[test]
#[timeout("15 minutes")]
async fn test_agent_invoke_stream_attributes_lines_to_their_invocation() {
    let ctx = streaming_invocation_context().await;
    let agent = format!(r#"RpcGlobalState("{}")"#, Uuid::new_v4());

    let first = invoke_logging(&ctx, &agent, "round 0").await;
    let second = invoke_logging(&ctx, &agent, "round 1").await;
    assert_ne!(first, second);

    let marker = format!("streamed {}", Uuid::new_v4());
    let stream = ctx.cli_process_after_line([cmd::AGENT, "stream", &agent], &marker);
    let invoked = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        invoke_logging(&ctx, &agent, &marker).await
    };
    let ((mut stream, line), streamed) = tokio::join!(stream, invoked);
    stream.kill().await.unwrap();
    assert!(line.contains(&format!("[{streamed}]")), "{line}");
}

/// Invokes `bug_golem1265`, which logs `Got <message>`, and returns the invocation ID that the
/// streamed log line and the invocation finish both carry.
async fn invoke_logging(ctx: &TestContext, agent: &str, message: &str) -> String {
    let invoked = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            agent,
            "bug_golem1265",
            &format!("\"{message}\""),
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(invoked.success_or_dump());
    let events = invoked
        .stdout_json::<serde_json::Value>()
        .into_iter()
        .filter(|document| document["$type"] == "agent.stream")
        .collect::<Vec<_>>();
    let id_of = |kind: &str, message: Option<&str>| {
        events
            .iter()
            .filter(|event| {
                event["kind"] == kind
                    && message.is_none_or(|message| {
                        event["message"]
                            .as_str()
                            .is_some_and(|text| text.ends_with(message))
                    })
            })
            .map(|event| {
                event["invocationId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    let logged = id_of("log", Some(&format!("Got {message}")));
    let finished = id_of("invocation-finished", None);
    assert_eq!(logged.len(), 1, "{events:#?}");
    assert_eq!(finished, logged, "{events:#?}");
    let (owner, uuid) = logged[0].split_at(logged[0].len() - 37);
    assert_eq!(owner, agent);
    assert!(Uuid::parse_str(&uuid[1..]).is_ok(), "{}", logged[0]);
    logged[0].clone()
}

#[test]
#[timeout("15 minutes")]
async fn test_agent_stream_ends_when_stdout_is_closed() {
    let ctx = streaming_invocation_context().await;
    let agent = format!(r#"RpcGlobalState("{}")"#, Uuid::new_v4());

    let created = ctx
        .cli([cmd::AGENT, cmd::INVOKE, &agent, "inc_global_by", "1"])
        .await;
    assert!(created.success_or_dump());

    let stream = tokio::time::timeout(
        Duration::from_secs(120),
        ctx.cli_with_broken_stdout([cmd::AGENT, "stream", &agent]),
    );
    let producer = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        for round in 0..6 {
            let logged = ctx
                .cli([
                    cmd::AGENT,
                    cmd::INVOKE,
                    &agent,
                    "bug_golem1265",
                    &format!("\"round {round}\""),
                ])
                .await;
            assert!(logged.success_or_dump());
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let (stream, ()) = tokio::join!(stream, producer);
    let stream = stream.expect("the agent stream kept running with a closed stdout");
    assert_eq!(
        stream.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "the agent stream with a closed stdout did not end with the exit code of SIGPIPE: {}",
        stream.stderr_text()
    );
    assert!(!stream.stderr_text().contains("panicked"));
}

/// The reader takes the first part of the output and then goes away, as `head` does.
#[test]
#[timeout("15 minutes")]
async fn test_reader_that_leaves_after_the_first_oplog_output_ends_agent_oplog_with_the_exit_code_of_sigpipe()
 {
    let ctx = streaming_invocation_context().await;

    // An oplog that is much longer than the buffer of a pipe, so that the CLI is still printing
    // when the reader leaves. The entry of a call holds its argument. Linux refuses a single
    // command line argument above 128 KiB, so several calls each carry a shorter one.
    let oplog_agent = format!(r#"RpcGlobalState("{}")"#, Uuid::new_v4());
    let long_argument = format!("\"{}\"", "x".repeat(100_000));
    for _ in 0..3 {
        let called = ctx
            .cli([
                cmd::AGENT,
                cmd::INVOKE,
                &oplog_agent,
                "bug_golem1265",
                &long_argument,
            ])
            .await;
        assert!(called.success_or_dump());
    }
    let complete = ctx.cli([cmd::AGENT, "oplog", &oplog_agent]).await;
    assert!(complete.success_or_dump());
    let complete_size: usize = complete.stdout().map(|line| line.len() + 1).sum();
    assert!(
        complete_size > 500_000,
        "the oplog is too short to still be printing when the reader leaves: {complete_size} bytes"
    );

    let oplog = tokio::time::timeout(
        Duration::from_secs(60),
        ctx.cli_closing_stdout_after_bytes([cmd::AGENT, "oplog", &oplog_agent], 1),
    )
    .await
    .expect("agent oplog kept running after the reader had left");
    assert_eq!(
        oplog.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "agent oplog after the reader left did not end with the exit code of SIGPIPE: {}",
        oplog.stderr_text()
    );
    assert!(!oplog.stderr_text().contains("panicked"));
    assert!(!oplog.stderr_text().contains("Broken pipe"));
}

/// Runs `agent invoke` with raw stdout and lets the reader of stdout leave after the first byte.
/// Asserts that the command ends with the exit code of SIGPIPE and that the server got the cancel
/// of the output stream from a consumer that dropped it.
async fn assert_agent_invoke_cancels_its_output_when_the_reader_leaves(
    ctx: &TestContext,
    method_and_arguments: &[&str],
) {
    let invoke_agent = streaming_agent(&Uuid::new_v4().to_string());
    let mut arguments = vec![cmd::AGENT, cmd::INVOKE, invoke_agent.as_str()];
    arguments.extend_from_slice(method_and_arguments);
    arguments.extend(["--stdout-format", "raw"]);
    let invoked = tokio::time::timeout(
        Duration::from_secs(120),
        ctx.cli_closing_stdout_after_bytes(arguments, 1),
    )
    .await
    .expect("agent invoke kept running after the reader had left");
    assert_eq!(
        invoked.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "agent invoke after the reader left did not end with the exit code of SIGPIPE: {}",
        invoked.stderr_text()
    );
    assert!(!invoked.stderr_text().contains("panicked"));
    assert!(!invoked.stderr_text().contains("Broken pipe"));

    let cancels = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            &invoke_agent,
            "--query",
            "stream-terminal OR stream-registered",
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(cancels.success_or_dump());
    let entries = cancels
        .stdout()
        .map(|line| serde_json::from_str::<AgentOplogEntryView>(line).unwrap())
        .collect::<Vec<_>>();
    let output_streams = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            AgentOplogEntryContent::Full(PublicOplogEntry::StreamRegistered(params)) => {
                let record = StreamRegisteredRecord::from_value(params.record.value()).unwrap();
                (record.session_role == Some(SessionStreamRole::Output)).then_some(entry.index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        entries.iter().any(|entry| match &entry.entry {
            AgentOplogEntryContent::Full(PublicOplogEntry::StreamTerminal(params)) => {
                let record = StreamTerminalRecord::from_value(params.record.value()).unwrap();
                output_streams.contains(&record.stream_id.0.as_u64())
                    && record.authored_by == StreamTerminalAuthor::Guest
                    && record.origin == StreamTerminalOrigin::Control
                    && matches!(record.terminal, StreamTerminal::ConsumerCancelled { .. })
            }
            _ => false,
        }),
        "the server received no guest-authored ConsumerCancelled control terminal for the dropped output stream: {entries:#?}"
    );
}

/// The invocation writes its first byte and then waits. Only the watch of stdout can end it
/// after the reader has left, because the command writes nothing more.
#[cfg(unix)]
mod reader_watch_tests {
    use super::*;
    use test_r::test;

    #[test]
    #[timeout("15 minutes")]
    async fn test_reader_that_leaves_after_the_first_byte_ends_agent_invoke_with_the_exit_code_of_sigpipe()
     {
        let ctx = streaming_invocation_context().await;
        assert_agent_invoke_cancels_its_output_when_the_reader_leaves(
            &ctx,
            &["produce_byte_then_wait"],
        )
        .await;
    }
}

/// The invocation goes on writing after the reader has left, so a failed write of the output
/// ends the command, not the watch.
#[test]
#[timeout("15 minutes")]
async fn test_reader_that_leaves_while_the_output_is_written_ends_agent_invoke_after_the_cancel() {
    let ctx = streaming_invocation_context().await;
    assert_agent_invoke_cancels_its_output_when_the_reader_leaves(
        &ctx,
        &["produce_many_bytes", "1000000"],
    )
    .await;
}

/// The server rejects an invocation that reuses an idempotency key with other arguments. The CLI
/// reports the rejection on stderr while the session runs. With a closed stderr, that report
/// fails while `agent invoke` holds back the end of the process, and the command must still end
/// with the exit code of SIGPIPE when the session is over.
#[test]
#[timeout("15 minutes")]
async fn test_rejected_agent_invoke_ends_with_the_exit_code_of_sigpipe_when_stderr_is_closed() {
    let ctx = streaming_invocation_context().await;
    let agent = streaming_agent(&Uuid::new_v4().to_string());
    let idempotency_key = Uuid::new_v4().to_string();
    let invoke_with = |count: &'static str| {
        [
            cmd::AGENT.to_string(),
            cmd::INVOKE.to_string(),
            agent.clone(),
            "produce_many_bytes".to_string(),
            count.to_string(),
            "--idempotency-key".to_string(),
            idempotency_key.clone(),
        ]
    };

    let first = ctx.cli(invoke_with("1")).await;
    assert!(first.success_or_dump());
    let rejected = ctx.cli(invoke_with("2")).await;
    assert!(
        !rejected.success() && rejected.stderr_contains("Invocation rejected ("),
        "the server did not reject the reuse of the idempotency key: {}",
        rejected.stderr_text()
    );

    let closed = tokio::time::timeout(
        Duration::from_secs(120),
        ctx.cli_closing_output(invoke_with("2"), ClosedStream::Stderr, CloseWhen::AtSpawn),
    )
    .await
    .expect("the rejected agent invoke kept running after the reader of stderr had left");
    assert_eq!(
        closed.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "the rejected agent invoke with a closed stderr did not end with the exit code of SIGPIPE: {}",
        String::from_utf8_lossy(closed.stdout())
    );
}

#[cfg(unix)]
mod idle_stream_tests {
    use super::*;
    use test_r::test;

    #[test]
    #[timeout("15 minutes")]
    async fn test_idle_agent_stream_ends_when_stdout_is_closed() {
        let ctx = streaming_invocation_context().await;
        let agent = format!(r#"RpcGlobalState("{}")"#, Uuid::new_v4());

        let created = ctx
            .cli([cmd::AGENT, cmd::INVOKE, &agent, "inc_global_by", "1"])
            .await;
        assert!(created.success_or_dump());

        let stream = tokio::time::timeout(
            Duration::from_secs(40),
            ctx.cli_closing_stdout_when_quiet([cmd::AGENT, "stream", &agent]),
        )
        .await
        .expect("an idle agent stream kept running with a closed stdout");
        assert_eq!(
            stream.exit_code(),
            Some(CLOSED_OUTPUT_EXIT),
            "the idle agent stream with a closed stdout did not end with the exit code of SIGPIPE: {}",
            stream.stderr_text()
        );
        assert!(!stream.stderr_text().contains("panicked"));
    }
}

#[test]
#[timeout("10 minutes")]
async fn test_streaming_invocation_cli_identity_and_fingerprint() {
    let ctx = streaming_invocation_context().await;
    let key = streaming_agent(&Uuid::new_v4().to_string());
    let mut previous_reference: Option<(String, String)> = None;

    for _ in 0..2 {
        let created = ctx
            .cli([
                flag::YES,
                flag::FORMAT,
                "json",
                cmd::AGENT,
                cmd::CREATE,
                &key,
                "--keyed",
            ])
            .await;
        assert!(created.success_or_dump());
        let reference = created
            .stdout_json::<serde_json::Value>()
            .into_iter()
            .find(|document| document["$type"] == "agent.create")
            .unwrap();
        let id = reference["agentId"].as_str().unwrap();
        let fingerprint = reference["agentFingerprint"].as_str().unwrap();
        let by_id = format!("StreamingRpcTarget[{id}]");

        if let Some((previous_id, previous_fingerprint)) = &previous_reference {
            assert_eq!(id, previous_id);
            assert_ne!(fingerprint, previous_fingerprint);
            for address in [&key, &by_id] {
                let stale = ctx
                    .cli_with_input(
                        [
                            cmd::AGENT,
                            cmd::INVOKE,
                            address,
                            "produce",
                            "[3, 7]",
                            "--expected-fingerprint",
                            previous_fingerprint,
                        ],
                        b"",
                    )
                    .await;
                assert!(
                    !stale.success(),
                    "a stale fingerprint must reject {address}"
                );
                assert!(
                    stale.stderr_text().contains("not-found"),
                    "{}",
                    stale.stderr_text()
                );
            }
        }

        for (address, expected) in [
            (&by_id, None),
            (&by_id, Some(fingerprint)),
            (&key, Some(fingerprint)),
        ] {
            let mut args = vec![
                cmd::AGENT,
                cmd::INVOKE,
                address.as_str(),
                "produce",
                "[3, 7]",
            ];
            if let Some(expected) = expected {
                args.extend(["--expected-fingerprint", expected]);
            }
            let output = ctx.cli_with_input(args, b"").await;
            assert!(output.success(), "{}", output.stderr_text());
            assert!(output.stdout_text().contains("3\n7\n"));
        }

        previous_reference = Some((id.to_string(), fingerprint.to_string()));
        let deleted = ctx.cli([flag::YES, cmd::AGENT, "delete", &key]).await;
        assert!(deleted.success_or_dump());
    }
}

#[test]
#[timeout("15 minutes")]
async fn test_streaming_invocation_cli_end_to_end() {
    let ctx = streaming_invocation_context().await;
    let agent = streaming_agent(&Uuid::new_v4().to_string());

    let scalar = ctx
        .cli([cmd::AGENT, cmd::INVOKE, &agent, "increment_scalar"])
        .await;
    assert!(scalar.success_or_dump());
    assert!(scalar.stdout_contains("Invocation result in Rust syntax:"));
    assert!(scalar.stdout_contains("1"));

    let unit = ctx.cli([cmd::AGENT, cmd::INVOKE, &agent, "noop"]).await;
    assert!(unit.success_or_dump());
    assert!(unit.stdout_contains("void"));

    let trigger_stream = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            &agent,
            "produce",
            "[1]",
            "--trigger",
        ])
        .await;
    assert!(!trigger_stream.success());
    assert!(
        trigger_stream
            .stderr_contains("Streaming agent methods require an attached invocation session")
    );

    let scheduled_stream = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            &agent,
            "produce",
            "[1]",
            "--trigger",
            "--schedule-at",
            "2030-01-01T00:00:00Z",
        ])
        .await;
    assert!(!scheduled_stream.success());
    assert!(
        scheduled_stream
            .stderr_contains("Streaming agent methods require an attached invocation session")
    );

    let value_input = ctx
        .cli_with_input(
            [cmd::AGENT, cmd::INVOKE, &agent, "consume", "-"],
            b"1\n2\n3\n",
        )
        .await;
    assert!(
        value_input.success(),
        "value stdin failed: {}",
        value_input.stderr_text()
    );
    assert!(value_input.stdout_text().contains("[1, 2, 3]"));

    let string_input = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "consume_strings",
                "-",
                "--no-stream",
            ],
            b"first\n\nthird\n",
        )
        .await;
    assert!(
        string_input.success(),
        "string stdin failed: {}",
        string_input.stderr_text()
    );
    assert!(
        string_input
            .stdout_text()
            .contains("[\"first\", \"\", \"third\"]\n")
    );

    let value_output = ctx
        .cli_with_input(
            [cmd::AGENT, cmd::INVOKE, &agent, "produce", "[4, 5, 6]"],
            b"",
        )
        .await;
    assert!(
        value_output.success(),
        "value stdout failed: {}",
        value_output.stderr_text()
    );
    assert!(value_output.stdout_text().contains("4\n5\n6\n"));

    let bidirectional = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "transform",
                "-",
                "--no-stream",
            ],
            b"7\n8\n",
        )
        .await;
    assert!(
        bidirectional.success(),
        "bidirectional invocation failed: {}",
        bidirectional.stderr_text()
    );
    assert!(bidirectional.stdout_text().contains("70\n80\n"));

    let raw_output = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce_bytes",
                "[0, 1, 2, 255]",
                "--stdout-format",
                "raw",
            ],
            b"",
        )
        .await;
    assert!(
        raw_output.success(),
        "raw stdout failed: {}",
        raw_output.stderr_text()
    );
    assert_eq!(raw_output.stdout(), &[0, 1, 2, 255]);

    let raw_input = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "consume_bytes",
                "-",
                "--stdin-format",
                "raw",
                "--no-stream",
            ],
            b"raw input",
        )
        .await;
    assert!(
        raw_input.success(),
        "raw stdin failed: {}",
        raw_input.stderr_text()
    );
    assert!(
        raw_input
            .stdout_text()
            .contains("[114, 97, 119, 32, 105, 110, 112, 117, 116]")
    );

    let raw_bidirectional = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "transform_bytes",
                "-",
                "--stdin-format",
                "raw",
                "--stdout-format",
                "raw",
            ],
            &[0, 9, 10, 255],
        )
        .await;
    assert!(
        raw_bidirectional.success(),
        "raw bidirectional invocation failed: {}",
        raw_bidirectional.stderr_text()
    );
    assert_eq!(raw_bidirectional.stdout(), &[0, 9, 10, 255]);

    let binary_input = (0..(64 * 1024 + 17))
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let raw_binary = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "transform_binary",
                "-",
                "--stdin-format",
                "raw",
                "--stdout-format",
                "raw",
            ],
            &binary_input,
        )
        .await;
    assert!(
        raw_binary.success(),
        "raw binary invocation failed: {}",
        raw_binary.stderr_text()
    );
    assert_eq!(raw_binary.stdout(), binary_input);

    let binary_chunks = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "consume_binary_chunks",
                "-",
                "--stdin-format",
                "raw",
                "--no-stream",
            ],
            &binary_input,
        )
        .await;
    assert!(
        binary_chunks.success(),
        "raw binary chunk check failed: {}",
        binary_chunks.stderr_text()
    );
    assert!(binary_chunks.stdout_text().contains("[65536, 17]\n"));

    let siblings = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce_siblings",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        siblings.success(),
        "sibling output failed: {}",
        siblings.stderr_text()
    );
    let sibling_stdout = siblings.stdout_text();
    assert!(sibling_stdout.contains("$[0]: \"a\""));
    assert!(sibling_stdout.contains("$[0]: \"b\""));
    assert!(sibling_stdout.contains("$[1]: 63"));

    let nested = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce_nested_items",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        nested.success(),
        "nested output failed: {}",
        nested.stderr_text()
    );
    let nested_stdout = nested.stdout_text();
    assert!(nested_stdout.contains("first"));
    assert!(nested_stdout.contains("second"));
    assert!(nested_stdout.contains("$[0].values"));
    assert!(nested_stdout.contains("$[1].values"));
    assert!(nested_stdout.contains("5"));

    let structured = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce",
                "[9, 10]",
                flag::FORMAT,
                "json",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        structured.success(),
        "structured invocation failed: {}",
        structured.stderr_text()
    );
    let events = structured
        .stdout_text()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .all(|event| event["$type"] == "agent.invoke-session")
    );
    let kinds = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        ["accepted", "result", "item", "item", "end", "finished"]
    );
    assert_eq!(events.last().unwrap()["outcome"], "success");

    let scalar_and_stream = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce_scalar_and_stream",
                flag::FORMAT,
                "json",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        scalar_and_stream.success(),
        "scalar-plus-stream invocation failed: {}",
        scalar_and_stream.stderr_text()
    );
    let scalar_and_stream_events = scalar_and_stream
        .stdout_text()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(scalar_and_stream_events[1]["value"][0], "metadata");
    assert_eq!(scalar_and_stream_events[2]["value"], 11);
    assert_eq!(scalar_and_stream_events[3]["value"], 12);
    assert_eq!(
        scalar_and_stream_events.last().unwrap()["outcome"],
        "success"
    );

    let yaml = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce",
                "[]",
                flag::FORMAT,
                "yaml",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        yaml.success(),
        "YAML invocation failed: {}",
        yaml.stderr_text()
    );
    assert_eq!(yaml.stdout_text().matches("---\n").count(), 4);

    let toon = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &agent,
                "produce",
                "[]",
                flag::FORMAT,
                "toon",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        toon.success(),
        "TOON invocation failed: {}",
        toon.stderr_text()
    );
    assert_eq!(toon.stdout_text().matches("@toon\n").count(), 4);
    assert_eq!(toon.stdout_text().matches("@end\n").count(), 4);

    let malformed_input_agent = streaming_agent(&Uuid::new_v4().to_string());
    let malformed_input = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &malformed_input_agent,
                "consume",
                "-",
                "--no-stream",
            ],
            b"1\nnot-a-u32\n3\n",
        )
        .await;
    assert!(!malformed_input.success());
    assert!(
        malformed_input
            .stderr_text()
            .contains("parameter 'input' at line 2")
    );

    let drop_input_agent = streaming_agent(&Uuid::new_v4().to_string());
    let saturated_malformed_input = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &drop_input_agent,
                "drop_input",
                "-",
                "--no-stream",
            ],
            format!("{}not-a-u32\n", "1\n".repeat(16)).as_bytes(),
        )
        .await;
    assert!(!saturated_malformed_input.success());
    assert!(
        saturated_malformed_input
            .stderr_text()
            .contains("parameter 'input' at line 17")
    );

    let cancelled_valid_input_agent = streaming_agent(&Uuid::new_v4().to_string());
    let cancelled_valid_input = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &cancelled_valid_input_agent,
                "drop_input",
                "-",
                "--no-stream",
            ],
            "1\n".repeat(64).as_bytes(),
        )
        .await;
    assert!(
        cancelled_valid_input.success(),
        "guest input cancellation failed with queued valid input: {}",
        cancelled_valid_input.stderr_text()
    );
    assert!(cancelled_valid_input.stdout_text().contains("42"));

    let cancelled_late_malformed_agent = streaming_agent(&Uuid::new_v4().to_string());
    let cancelled_late_malformed_input = format!("{}not-a-u32\n", "1\n".repeat(64));
    let cancelled_late_malformed = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &cancelled_late_malformed_agent,
                "drop_input",
                "-",
                "--no-stream",
            ],
            cancelled_late_malformed_input.as_bytes(),
        )
        .await;
    assert!(!cancelled_late_malformed.success());
    assert!(
        cancelled_late_malformed
            .stderr_text()
            .contains("parameter 'input' at line 65")
    );

    let held_input_agent = streaming_agent(&Uuid::new_v4().to_string());
    let held_input = format!("{}not-a-u32\n", "1\n".repeat(32));
    let held_malformed_input = tokio::time::timeout(
        Duration::from_secs(10),
        ctx.cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &held_input_agent,
                "hold_input",
                "-",
                "--no-stream",
            ],
            held_input.as_bytes(),
        ),
    )
    .await
    .expect("stdin parse failure remained blocked behind unacknowledged input");
    assert!(!held_malformed_input.success());
    assert!(
        held_malformed_input
            .stderr_text()
            .contains("parameter 'input' at line 33")
    );

    let producer_error_agent = streaming_agent(&Uuid::new_v4().to_string());
    let producer_error = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &producer_error_agent,
                "produce_error",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(!producer_error.success());
    assert!(
        producer_error.stderr_text().contains("Output stream"),
        "producer stream failure was not reported: {:?}",
        producer_error.stderr_text()
    );
    assert!(producer_error.stdout_text().lines().any(|line| line == "1"));

    let sibling_error_agent = streaming_agent(&Uuid::new_v4().to_string());
    let sibling_error = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &sibling_error_agent,
                "produce_sibling_error",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(!sibling_error.success());
    assert!(
        sibling_error.stderr_text().contains("Output stream"),
        "sibling failure output was unexpected\n--- stdout ---\n{}\n--- stderr ---\n{}",
        sibling_error.stdout_text(),
        sibling_error.stderr_text()
    );
    assert!(sibling_error.stdout_text().contains("$[1]: 63"));

    let sibling_error_closed_stderr_agent = streaming_agent(&Uuid::new_v4().to_string());
    let sibling_error_closed_stderr = ctx
        .cli_with_broken_stderr([
            cmd::AGENT,
            cmd::INVOKE,
            &sibling_error_closed_stderr_agent,
            "produce_sibling_error",
            "--no-stream",
        ])
        .await;
    assert!(sibling_error.exit_code().is_some_and(|code| code != 0));
    assert_eq!(
        sibling_error_closed_stderr.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "a failed invocation that reports to a closed stderr did not end with the exit code of SIGPIPE: {}",
        sibling_error_closed_stderr.stderr_text()
    );

    let broken_pipe_agent = streaming_agent(&Uuid::new_v4().to_string());
    let broken_pipe = ctx
        .cli_with_broken_stdout([
            cmd::AGENT,
            cmd::INVOKE,
            &broken_pipe_agent,
            "produce_byte_then_wait",
            "--stdout-format",
            "raw",
        ])
        .await;
    assert_eq!(
        broken_pipe.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "a closed stdout did not end the invocation with the exit code of SIGPIPE: {}",
        broken_pipe.stderr_text()
    );
    assert!(!broken_pipe.stderr_text().contains("Broken pipe"));

    for format in ["text", "json"] {
        let oplog_broken_pipe = ctx
            .cli_with_broken_stdout([
                cmd::AGENT,
                "oplog",
                &producer_error_agent,
                flag::FORMAT,
                format,
            ])
            .await;
        assert_eq!(
            oplog_broken_pipe.exit_code(),
            Some(CLOSED_OUTPUT_EXIT),
            "a closed stdout did not end the {format} oplog with the exit code of SIGPIPE: {}",
            oplog_broken_pipe.stderr_text()
        );
        assert!(
            !oplog_broken_pipe.stderr_text().contains("panicked"),
            "the {format} oplog panicked on a broken stdout pipe: {}",
            oplog_broken_pipe.stderr_text()
        );
        assert!(!oplog_broken_pipe.stderr_text().contains("Broken pipe"));
    }

    let checkpoint_values = serde_json::to_string(&(0..5_000_u32).collect::<Vec<_>>()).unwrap();
    let resume_agent = streaming_agent(&Uuid::new_v4().to_string());
    let resume_checkpoint = ctx.cwd_path_join("resume-invocation-session.json");
    let resume_checkpoint_args = vec![
        cmd::AGENT.to_string(),
        cmd::INVOKE.to_string(),
        resume_agent.clone(),
        "produce".to_string(),
        checkpoint_values.clone(),
        flag::FORMAT.to_string(),
        "json".to_string(),
        "--no-stream".to_string(),
        "--save-session".to_string(),
        resume_checkpoint.display().to_string(),
    ];
    let mut detached = ctx
        .cli_process_after(resume_checkpoint_args, "\"kind\":\"item\"", Duration::ZERO)
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let persisted = std::fs::read(&resume_checkpoint)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|checkpoint| {
                    checkpoint["deliveredOutputCursors"]
                        .as_object()
                        .is_some_and(|cursors| !cursors.is_empty())
                });
            if persisted {
                break;
            }
            assert!(
                detached.try_wait().unwrap().is_none(),
                "the initial invocation completed before a delivery checkpoint was persisted"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the resume checkpoint was not persisted");
    detached.start_kill().unwrap();
    detached.wait().await.unwrap();

    let saved_checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&resume_checkpoint).unwrap()).unwrap();
    assert!(
        saved_checkpoint["deliveredOutputCursors"]
            .as_object()
            .is_some_and(|cursors| !cursors.is_empty()),
        "checkpoint did not record the item emitted before interruption: {saved_checkpoint}"
    );
    let expected_idempotency_key = saved_checkpoint["idempotencyKey"]
        .as_str()
        .expect("checkpoint did not record the invocation idempotency key");
    let delivered_output_cursors = saved_checkpoint["deliveredOutputCursors"].clone();
    let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut resume_attempts = 0;
    let mut initial_rejections = 0;
    let resumed = loop {
        resume_attempts += 1;
        let resumed = ctx
            .cli([
                cmd::AGENT,
                cmd::INVOKE,
                &resume_agent,
                "produce",
                &checkpoint_values,
                flag::FORMAT,
                "json",
                "--no-stream",
                "--resume-session",
                resume_checkpoint.to_str().unwrap(),
            ])
            .await;
        let events = resumed.stdout_json::<serde_json::Value>();
        let retryable_initial_rejection = !resumed.success()
            && events.len() == 1
            && events[0]["$type"] == "agent.invoke-session"
            && events[0]["kind"] == "rejected"
            && events[0]["reason"] == "invalid-attachment-state"
            && events[0]["agentId"] == resume_agent
            && events[0]["idempotencyKey"] == expected_idempotency_key;
        if !retryable_initial_rejection {
            break resumed;
        }
        initial_rejections += 1;
        let retry_checkpoint: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&resume_checkpoint).unwrap()).unwrap();
        assert_eq!(
            retry_checkpoint["deliveredOutputCursors"], delivered_output_cursors,
            "resume rejection changed delivered cursors on attempt {resume_attempts}: {retry_checkpoint}"
        );
        if tokio::time::Instant::now() >= resume_deadline {
            panic!(
                "checkpoint resume exhausted retries after {resume_attempts} attempts \
                 ({initial_rejections} initial invalid-attachment-state rejections; exit {:?})\n\
                 --- stdout ---\n{}\n--- stderr ---\n{}",
                resumed.exit_code(),
                resumed.stdout_text(),
                resumed.stderr_text()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        resumed.success(),
        "checkpoint resume failed after {resume_attempts} attempts \
         ({initial_rejections} initial invalid-attachment-state rejections; exit {:?})\n\
         --- stdout ---\n{}\n--- stderr ---\n{}",
        resumed.exit_code(),
        resumed.stdout_text(),
        resumed.stderr_text()
    );
    if initial_rejections > 0 {
        eprintln!(
            "checkpoint resume succeeded after {resume_attempts} attempts with \
             {initial_rejections} initial invalid-attachment-state rejections"
        );
    }
    let resumed_events = resumed
        .stdout()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        resumed_events
            .iter()
            .any(|event| { event["kind"] == "finished" && event["outcome"] == "success" })
    );
    assert!(
        resumed_events
            .iter()
            .filter(|event| event["kind"] == "item")
            .all(|event| event["offset"].as_u64().is_some_and(|offset| offset > 0)),
        "resume replayed the item delivered before its checkpoint: {resumed_events:?}"
    );

    let takeover_agent = streaming_agent(&Uuid::new_v4().to_string());
    let takeover_checkpoint = ctx.cwd_path_join("takeover-invocation-session.json");
    let takeover_checkpoint_args = vec![
        cmd::AGENT.to_string(),
        cmd::INVOKE.to_string(),
        takeover_agent.clone(),
        "produce_byte_then_wait".to_string(),
        flag::FORMAT.to_string(),
        "json".to_string(),
        "--no-stream".to_string(),
        "--save-session".to_string(),
        takeover_checkpoint.display().to_string(),
    ];
    let mut original_attachment = ctx
        .cli_process_after(
            takeover_checkpoint_args,
            "\"kind\":\"item\"",
            Duration::from_millis(25),
        )
        .await;
    // The takeover revokes the original attachment and attaches to the same invocation. Its
    // acceptance or readiness carries the output stream that the original attachment read, and
    // the result that follows names that stream.
    let mut takeover = ctx
        .cli_process_after(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &takeover_agent,
                "produce_byte_then_wait",
                flag::FORMAT,
                "json",
                "--no-stream",
                "--takeover-session",
                takeover_checkpoint.to_str().unwrap(),
            ],
            "\"kind\":\"result\"",
            Duration::ZERO,
        )
        .await;
    assert!(
        !tokio::time::timeout(Duration::from_secs(40), original_attachment.wait())
            .await
            .expect("the original attachment was not revoked by takeover")
            .unwrap()
            .success(),
        "the revoked original attachment exited successfully"
    );
    assert!(
        takeover.try_wait().unwrap().is_none(),
        "the takeover attachment exited instead of staying attached"
    );
    takeover.start_kill().unwrap();
    takeover.wait().await.unwrap();

    let interrupted_agent = streaming_agent(&Uuid::new_v4().to_string());
    #[cfg(unix)]
    mod interruption {
        use super::*;
        pub(super) async fn run(ctx: &TestContext, interrupted_agent: &str) {
            let exit_code = ctx
                .cli_ctrl_c_after(
                    [
                        cmd::AGENT,
                        cmd::INVOKE,
                        interrupted_agent,
                        "transform",
                        "-",
                        flag::FORMAT,
                        "json",
                        "--no-stream",
                    ],
                    "\"kind\":\"accepted\"",
                    Duration::ZERO,
                )
                .await;
            assert_eq!(exit_code, 130);

            let backpressured_agent = streaming_agent(&Uuid::new_v4().to_string());
            let exit_code = ctx
                .cli_ctrl_c_after(
                    [
                        cmd::AGENT,
                        cmd::INVOKE,
                        &backpressured_agent,
                        "produce_many_bytes",
                        "200000",
                        flag::FORMAT,
                        "json",
                        "--no-stream",
                    ],
                    "\"kind\":\"accepted\"",
                    Duration::from_secs(1),
                )
                .await;
            assert_eq!(exit_code, 130);
        }
    }
    #[cfg(not(unix))]
    mod interruption {
        use super::*;
        pub(super) async fn run(ctx: &TestContext, interrupted_agent: &str) {
            let interactive_agent = interrupted_agent.to_string();
            ctx.cli_interactive(
                [
                    cmd::AGENT,
                    cmd::INVOKE,
                    &interactive_agent,
                    "transform",
                    "-",
                    flag::FORMAT,
                    "json",
                    "--no-stream",
                ],
                |session| {
                    session.set_expect_timeout(Some(Duration::from_secs(30)));
                    session.expect_str("\"kind\":\"accepted\"")?;
                    session.send("\u{3}")?;
                    session.expect_eof()
                },
            )
            .await;
        }
    }
    interruption::run(&ctx, &interrupted_agent).await;

    let after_interrupt = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            &interrupted_agent,
            "increment_scalar",
        ])
        .await;
    assert!(!after_interrupt.success());
    assert!(
        after_interrupt.stderr_contains("Previous Invocation Failed (previous-invocation-failed)")
    );
    assert!(after_interrupt.stderr_contains("invocation interrupted"));
}

/// The Go external bridge against the same streaming agent: inputs, outputs,
/// nested streams, binary lanes, cancellation and a reconnect after acceptance,
/// plus typed configuration on a plain call.
#[test]
#[tag(agents_streaming)]
#[timeout("20 minutes")]
async fn test_go_generated_streaming_bridge_end_to_end() {
    let ctx = streaming_invocation_context().await;
    let bridge_root = ctx.cwd_path_join("go-streaming-bridge");
    for agent_type in ["StreamingRpcTarget", "ConfiguredRpcTarget"] {
        let output = ctx
            .cli([
                cmd::GENERATE_BRIDGE,
                flag::LANGUAGE,
                "go",
                flag::AGENT_TYPE_NAME,
                agent_type,
                flag::OUTPUT_DIR,
                bridge_root.to_str().unwrap(),
            ])
            .await;
        assert!(output.success_or_dump());
    }

    let worker_service_url = ctx.worker_service_url();
    let token = golem_client::LOCAL_WELL_KNOWN_TOKEN;
    let (proxy, interrupted, proxy_task) =
        start_interrupting_websocket_proxy(&worker_service_url, false).await;

    let program_dir = ctx.cwd_path_join("go-streaming-e2e");
    std::fs::create_dir_all(&program_dir).unwrap();
    let sdks = workspace_path().join("sdks/go");
    std::fs::write(
        program_dir.join("go.mod"),
        formatdoc! {r#"
            module example.com/go-streaming-e2e

            go {go}

            require (
            	golem.local/bridge/streaming-rpc-target-client v0.0.0
            	golem.local/bridge/configured-rpc-target-client v0.0.0
            	github.com/golemcloud/golem/sdks/go/bridge v0.0.0
            	github.com/golemcloud/golem/sdks/go/core v0.0.0
            )

            replace golem.local/bridge/streaming-rpc-target-client => {target}

            replace golem.local/bridge/configured-rpc-target-client => {configured}

            replace github.com/golemcloud/golem/sdks/go/bridge => {bridge}

            replace github.com/golemcloud/golem/sdks/go/core => {core}
            "#,
            go = versions::build_tool::GO_MIN,
            target = bridge_root.join("streaming-rpc-target-client").display(),
            configured = bridge_root.join("configured-rpc-target-client").display(),
            bridge = sdks.join("bridge").display(),
            core = sdks.join("core").display(),
        },
    )
    .unwrap();
    std::fs::write(
        program_dir.join("main.go"),
        formatdoc! {r#"
            package main

            import (
            	"context"
                "errors"
            	"fmt"
            	"log"
            	"reflect"
            	"time"

            	"github.com/golemcloud/golem/sdks/go/bridge"
            	"github.com/golemcloud/golem/sdks/go/core/values"
            	configured "golem.local/bridge/configured-rpc-target-client"
            	target "golem.local/bridge/streaming-rpc-target-client"
            )

            func must[T any](v T, err error) T {{
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	return v
            }}

            func expect(what string, got, want any) {{
            	if !reflect.DeepEqual(got, want) {{
            		log.Fatalf("%s: got %v, want %v", what, got, want)
            	}}
            }}

            func main() {{
            	started := time.Now()
            	ctx := context.Background()
            	if err := bridge.Configure(bridge.Configuration{{
            		Server:  bridge.Custom("{proxy}", "{token}"),
            		AppName: "streaming-invocation",
            		EnvName: "local",
            	}}); err != nil {{
            		log.Fatal(err)
            	}}
            	agent := must(target.UpsertStreamingRPCTarget(target.StreamingRPCTargetID{{Name: "go-generated-e2e"}}))

            	expect("consume", must(agent.Consume(ctx, bridge.StreamOf[uint32](1, 2, 3))), []uint32{{1, 2, 3}})
            	expect("produce", must(must(agent.Produce(ctx, []uint32{{4, 5}})).Collect(ctx)), []uint32{{4, 5}})
            	expect("transform", must(must(agent.Transform(ctx, bridge.StreamOf[uint32](6, 7))).Collect(ctx)), []uint32{{60, 70}})

                firstCreated := must(target.CreateStreamingRPCTarget(ctx, target.StreamingRPCTargetID{{Name: "go-created"}}))
                secondCreated := must(target.CreateStreamingRPCTarget(ctx, target.StreamingRPCTargetID{{Name: "go-created"}}))
                firstID := must(firstCreated.AgentID(ctx))
                if firstID == must(secondCreated.AgentID(ctx)) {{
                    log.Fatal("unkeyed creates returned the same ID")
                }}
                found := must(target.GetStreamingRPCTargetByID(ctx, firstID))
                expect("get by ID stream", must(must(found.Transform(ctx, bridge.StreamOf[uint32](8, 9))).Collect(ctx)), []uint32{{80, 90}})
                expect("created stream", must(must(firstCreated.Produce(ctx, []uint32{{10}})).Collect(ctx)), []uint32{{10}})
                keyed := must(target.CreateStreamingRPCTarget(ctx, target.StreamingRPCTargetID{{Name: "go-keyed"}}, bridge.Keyed()))
                _, conflict := target.CreateStreamingRPCTarget(ctx, target.StreamingRPCTargetID{{Name: "go-keyed"}}, bridge.Keyed())
                if !errors.Is(conflict, bridge.ErrConflict) {{
                    log.Fatalf("keyed create: want typed conflict, got %v", conflict)
                }}
                expect("keyed created stream", must(must(keyed.Transform(ctx, bridge.StreamOf[uint32](11))).Collect(ctx)), []uint32{{110}})
                keyControl := must(target.UpsertStreamingRPCTarget(target.StreamingRPCTargetID{{Name: "go-keyed"}}))
                expect("keyed upsert ID", must(keyControl.AgentID(ctx)), must(keyed.AgentID(ctx)))
                expect("upsert after ID stream", must(must(keyControl.Produce(ctx, []uint32{{12}})).Collect(ctx)), []uint32{{12}})
                var missingID bridge.AgentID
                if err := missingID.UnmarshalText([]byte(firstID.String()[:8] + "-0000-8000-8000-000000000099")); err != nil {{
                    log.Fatal(err)
                }}
                _, missing := target.GetStreamingRPCTargetByID(ctx, missingID)
                if !errors.Is(missing, bridge.ErrNotFound) {{
                    log.Fatalf("get by ID must fail eagerly: %v", missing)
                }}

            	nested := must(agent.ConsumeNested(ctx, target.NestedStreamInput{{
            		Labels: bridge.StreamOf("left", "right"),
            		Values: values.Some(bridge.StreamOf[uint32](10, 11)),
            	}}))
            	expect("consume nested", nested, values.Tuple2[[]string, []uint32]{{A: []string{{"left", "right"}}, B: []uint32{{10, 11}}}})

            	var labels []string
            	var inner [][]uint32
            	for item, err := range must(agent.ProduceNestedItems(ctx)).All(ctx) {{
            		if err != nil {{
            			log.Fatal(err)
            		}}
            		labels = append(labels, item.Label)
            		inner = append(inner, must(item.Values.Collect(ctx)))
            	}}
            	expect("nested labels", labels, []string{{"first", "second"}})
            	expect("nested values", inner, [][]uint32{{{{1, 2}}, {{3, 4, 5}}}})

            	binary := values.Binary{{0, 1, 2, 253, 254, 255}}
            	expect("transform binary", must(must(agent.TransformBinary(ctx, bridge.StreamOf(binary))).Collect(ctx)), []values.Binary{{binary}})

            	bytes := make([]uint8, 2*1024*1024+17)
            	for i := range bytes {{
            		bytes[i] = uint8(i)
            	}}
            	bytesStarted := time.Now()
            	expect("transform bytes", must(must(agent.TransformBytes(ctx, bridge.StreamOf(bytes...))).Collect(ctx)), bytes)
            	fmt.Printf("STREAMING_DRIVER_TIMING go transform_bytes seconds=%.3f\n", time.Since(bytesStarted).Seconds())

            	cancelled := must(agent.ProduceByteThenWait(ctx))
            	waiting, cancel := context.WithTimeout(ctx, 10*time.Second)
            	first, ok, err := cancelled.Next(waiting)
            	cancel()
            	if err != nil || !ok || first != 1 {{
            		log.Fatalf("lone packed byte: %v %v %v", first, ok, err)
            	}}
            	if err := cancelled.Close(); err != nil {{
            		log.Fatal(err)
            	}}

            	described := must(must(configured.CreateConfiguredRPCTarget(
            		ctx,
            		configured.ConfiguredRPCTargetID{{Name: "go-configured"}},
            		bridge.Keyed(),
            		configured.WithConfiguredRPCTargetConfig(configured.ConfiguredRPCTargetConfig{{
            			Count: values.Some[uint32](7),
            			Label: values.Some("go-label"),
            		}}),
            	)).Describe(ctx))
            	expect("describe", described, values.Tuple3[string, string, uint32]{{A: "go-configured", B: "go-label", C: 7}})
            	fmt.Printf("STREAMING_DRIVER_TIMING go execution seconds=%.3f\n", time.Since(started).Seconds())
            	fmt.Println("GO_STREAMING_BRIDGE_E2E_OK")
            }}
            "#
        },
    )
    .unwrap();

    let toolchain = golem_cli::app::build::go_toolchain::ensure_go_toolchain(
        &golem_cli::model::app::ApplicationConfig {
            offline: false,
            dev_mode: false,
            should_colorize: false,
            enable_wasmtime_fs_cache: false,
        },
    )
    .await
    .expect("the Golem Go toolchain");
    let mut command = std::process::Command::new(&toolchain.go);
    command
        .args(["run", "."])
        .current_dir(&program_dir)
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-mod=mod");
    let output = run_generated_driver(command).await;
    proxy_task.abort();
    assert_generated_driver(output, "Go", "GO_STREAMING_BRIDGE_E2E_OK");
    assert!(
        interrupted.load(std::sync::atomic::Ordering::SeqCst),
        "Go driver did not reach post-acceptance reconnect coverage"
    );
}

#[test]
#[tag(agents_streaming)]
#[timeout("30 minutes")]
async fn test_generated_streaming_bridges_end_to_end() {
    let ctx = streaming_invocation_context().await;

    for language in ["rust", "typescript", "effect", "scala", "moonbit"] {
        let bridge_root = ctx.cwd_path_join(format!("{language}-streaming-bridge"));
        for (agent_type, package) in [
            ("StreamingRpcTarget", "streaming-rpc-target-client"),
            ("ConfiguredRpcTarget", "configured-rpc-target-client"),
        ] {
            let output = ctx
                .cli([
                    cmd::GENERATE_BRIDGE,
                    flag::LANGUAGE,
                    language,
                    flag::AGENT_TYPE_NAME,
                    agent_type,
                    flag::OUTPUT_DIR,
                    bridge_root.to_str().unwrap(),
                ])
                .await;
            assert!(output.success_or_dump());
            assert!(
                bridge_root.join(package).exists(),
                "generated {language} {agent_type} bridge is missing"
            );
        }
    }

    let worker_service_url = ctx.worker_service_url();
    let token = golem_client::LOCAL_WELL_KNOWN_TOKEN;

    let rust_client = ctx.cwd_path_join("rust-streaming-bridge/streaming-rpc-target-client");
    let mut rust_manifest = std::fs::OpenOptions::new()
        .append(true)
        .open(rust_client.join("Cargo.toml"))
        .unwrap();
    writeln!(
        rust_manifest,
        "\n[dev-dependencies]\nfutures-util = \"0.3\"\ntokio = {{ version = \"1\", features = [\"macros\", \"rt-multi-thread\", \"time\"] }}"
    )
    .unwrap();
    let (rust_proxy, rust_interrupted, rust_proxy_task) =
        start_interrupting_websocket_proxy(&worker_service_url, false).await;
    let rust_driver = formatdoc! {r#"
        use futures_util::{{stream, StreamExt, TryStreamExt}};
        use golem_client::invocation_session::AgentStream;
        use streaming_rpc_target_client::{{AgentBinary, configure, GolemServer, NestedStreamInput, StreamingRpcTarget}};

        fn input<T: Send + 'static>(values: Vec<T>) -> AgentStream<T> {{
            AgentStream::input(stream::iter(values.into_iter().map(Ok::<_, std::io::Error>)))
        }}

        #[tokio::main]
        async fn main() -> Result<(), Box<dyn std::error::Error>> {{
            let started = std::time::Instant::now();
            configure(
                GolemServer::Custom {{
                    url: "{rust_proxy}".parse()?,
                    token: "{token}".to_string(),
                }},
                "streaming-invocation",
                "local",
            );
            let agent = StreamingRpcTarget::upsert("rust-generated-e2e".to_string())?;

            assert_eq!(agent.consume(input(vec![1_u32, 2, 3])).await?, vec![1, 2, 3]);
            assert_eq!(agent.produce(vec![4, 5]).await?.try_collect::<Vec<_>>().await?, vec![4, 5]);
            assert_eq!(agent.transform(input(vec![6_u32, 7])).await?.try_collect::<Vec<_>>().await?, vec![60, 70]);

            let nested_input = NestedStreamInput {{
                labels: input(vec!["left".to_string(), "right".to_string()]),
                values: Some(input(vec![10_u32, 11])),
            }};
            assert_eq!(
                agent.consume_nested(nested_input).await?,
                (vec!["left".to_string(), "right".to_string()], vec![10, 11]),
            );

            let mut nested = agent.produce_nested_items().await?;
            let mut labels = Vec::new();
            let mut inner = Vec::new();
            while let Some(item) = nested.next().await.transpose()? {{
                labels.push(item.label);
                inner.push(item.values.try_collect::<Vec<_>>().await?);
            }}
            assert_eq!(labels, vec!["first", "second"]);
            assert_eq!(inner, vec![vec![1, 2], vec![3, 4, 5]]);

            let binary = AgentBinary {{
                bytes: vec![0, 1, 2, 253, 254, 255],
                mime_type: None,
            }};
            let transformed = agent
                .transform_binary(input(vec![binary.clone()]))
                .await?
                .try_collect::<Vec<_>>()
                .await?;
            assert_eq!(transformed, vec![binary]);

            let byte_count = 2 * 1024 * 1024 + 17;
            let bytes = (0..byte_count).map(|value| value as u8).collect::<Vec<_>>();
            let bytes_started = std::time::Instant::now();
            let transformed_bytes = agent
                .transform_bytes(input(bytes.clone()))
                .await?
                .try_collect::<Vec<_>>()
                .await?;
            assert_eq!(transformed_bytes, bytes);
            println!("STREAMING_DRIVER_TIMING rust transform_bytes seconds={{:.3}}", bytes_started.elapsed().as_secs_f64());

            let mut cancelled = agent.produce_byte_then_wait().await?;
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(10), cancelled.next())
                    .await
                    .map_err(|_| "timed out waiting for a lone packed output byte")?
                    .transpose()?,
                Some(1),
            );
            cancelled.cancel();
            println!("STREAMING_DRIVER_TIMING rust execution seconds={{:.3}}", started.elapsed().as_secs_f64());
            println!("RUST_STREAMING_BRIDGE_E2E_OK");
            Ok(())
        }}
        "#};
    std::fs::create_dir_all(rust_client.join("examples")).unwrap();
    std::fs::write(rust_client.join("examples/e2e.rs"), rust_driver).unwrap();
    let rust_target_dir = ctx.cwd_path_join("rust-bridge-target");
    let mut rust_command = std::process::Command::new("cargo");
    rust_command
        .args(["run", "--quiet", "--example", "e2e"])
        .env("CARGO_TARGET_DIR", &rust_target_dir)
        .current_dir(&rust_client);
    let rust_output = run_generated_driver(rust_command).await;
    rust_proxy_task.abort();
    assert_generated_driver(rust_output, "Rust", "RUST_STREAMING_BRIDGE_E2E_OK");
    assert!(
        rust_interrupted.load(std::sync::atomic::Ordering::SeqCst),
        "Rust driver did not reach post-acceptance reconnect coverage"
    );

    let rust_config_client =
        ctx.cwd_path_join("rust-streaming-bridge/configured-rpc-target-client");
    let mut rust_config_manifest = std::fs::OpenOptions::new()
        .append(true)
        .open(rust_config_client.join("Cargo.toml"))
        .unwrap();
    writeln!(
        rust_config_manifest,
        "\n[dev-dependencies]\ntokio = {{ version = \"1\", features = [\"macros\", \"rt-multi-thread\"] }}"
    )
    .unwrap();
    let rust_config_driver = formatdoc! {r#"
        use configured_rpc_target_client::{{configure, ConfiguredRpcTarget, CreateOptions, GolemServer}};

        #[tokio::main]
        async fn main() -> Result<(), Box<dyn std::error::Error>> {{
            configure(
                GolemServer::Custom {{
                    url: "{worker_service_url}".parse()?,
                    token: "{token}".to_string(),
                }},
                "streaming-invocation",
                "local",
            );
            let agent = ConfiguredRpcTarget::create(
                "rust-configured".to_string(),
                CreateOptions {{
                    keyed: true,
                    config: (Some(7), Some("rust-label".to_string())),
                    ..Default::default()
                }},
            ).await?;
            assert_eq!(
                agent.describe().await?,
                ("rust-configured".to_string(), "rust-label".to_string(), 7),
            );
            println!("RUST_CONFIG_BRIDGE_E2E_OK");
            Ok(())
        }}
        "#};
    std::fs::create_dir_all(rust_config_client.join("examples")).unwrap();
    std::fs::write(
        rust_config_client.join("examples/e2e.rs"),
        rust_config_driver,
    )
    .unwrap();
    let mut rust_config_command = std::process::Command::new("cargo");
    rust_config_command
        .args(["run", "--quiet", "--example", "e2e"])
        .env("CARGO_TARGET_DIR", &rust_target_dir)
        .current_dir(&rust_config_client);
    assert_generated_driver(
        run_generated_driver(rust_config_command).await,
        "Rust config",
        "RUST_CONFIG_BRIDGE_E2E_OK",
    );

    let typescript_client =
        ctx.cwd_path_join("typescript-streaming-bridge/streaming-rpc-target-client");
    let (typescript_proxy, typescript_interrupted, typescript_proxy_task) =
        start_interrupting_websocket_proxy(&worker_service_url, false).await;
    let typescript_driver = formatdoc! {r#"
        import assert from 'node:assert/strict'
        import {{ agentStream, GolemConflictError, GolemServiceError }} from '@golemcloud/golem-ts-bridge'
        import {{ configure, StreamingRpcTarget }} from './streaming-rpc-target-client.js'

        const input = <T>(values: T[]) => agentStream((async function* () {{
          for (const value of values) yield value
        }})())
        const collect = async <T>(values: AsyncIterable<T>) => {{
          const result: T[] = []
          for await (const value of values) result.push(value)
          return result
        }}

        configure({{
          server: {{ type: 'custom', url: '{typescript_proxy}', token: '{token}' }},
          application: 'streaming-invocation',
          environment: 'local',
        }})
        const agent = StreamingRpcTarget.upsert('typescript-generated-e2e')
        assert.deepEqual(await agent.consume(input([1, 2, 3])), [1, 2, 3])
        assert.deepEqual(await collect(await agent.produce([4, 5])), [4, 5])
        assert.deepEqual(await collect(await agent.transform(input([6, 7]))), [60, 70])
        const firstCreated = await StreamingRpcTarget.create('typescript-created')
        const secondCreated = await StreamingRpcTarget.create('typescript-created')
        assert.notEqual(await firstCreated.agentId(), await secondCreated.agentId())
        const found = await StreamingRpcTarget.getById(await firstCreated.agentId())
        assert.deepEqual(await collect(await found.transform(input([8, 9]))), [80, 90])
        assert.deepEqual(await collect(await firstCreated.produce([10])), [10])
        const keyed = await StreamingRpcTarget.create('typescript-keyed', {{ keyed: true }})
        await assert.rejects(
          StreamingRpcTarget.create('typescript-keyed', {{ keyed: true }}),
          (error: unknown) => error instanceof GolemConflictError,
        )
        assert.deepEqual(await collect(await keyed.transform(input([11]))), [110])
        const keyControl = StreamingRpcTarget.upsert('typescript-keyed')
        assert.equal(await keyControl.agentId(), await keyed.agentId())
        assert.deepEqual(await collect(await keyControl.produce([12])), [12])
        await assert.rejects(
          StreamingRpcTarget.getById((await firstCreated.agentId()).slice(0, 8) + '-0000-8000-8000-000000000099'),
          (error: unknown) => error instanceof GolemServiceError && error.status === 404 && error.operation === 'getAgent',
        )
        assert.deepEqual(
          await agent.consumeNested({{ labels: input(['left', 'right']), values: input([10, 11]) }}),
          [['left', 'right'], [10, 11]],
        )

        const labels: string[] = []
        const inner: number[][] = []
        for await (const item of await agent.produceNestedItems()) {{
          labels.push(item.label)
          inner.push(await collect(item.values))
        }}
        assert.deepEqual(labels, ['first', 'second'])
        assert.deepEqual(inner, [[1, 2], [3, 4, 5]])

        const binary = {{
          bytes: Uint8Array.from([0, 1, 2, 253, 254, 255]),
        }}
        const binaryResult = await collect(await agent.transformBinary(input([binary])))
        assert.deepEqual(Array.from(binaryResult[0].bytes), Array.from(binary.bytes))
        assert.equal(binaryResult[0].mimeType, undefined)

        const transformedBytes = await collect(await agent.transformBytes(input([0, 1, 127, 128, 255])))
        assert.deepEqual(transformedBytes, [0, 1, 127, 128, 255])

        const affine = await agent.produce([8, 9])
        const firstConsumer = affine[Symbol.asyncIterator]()
        assert.throws(() => affine[Symbol.asyncIterator](), /only be iterated once/)
        assert.equal((await firstConsumer.next()).value, 8)
        await firstConsumer.return?.()

        const attachment = new AbortController()
        try {{
          const cancelled = await agent.produceByteThenWait.abortable(attachment.signal)
          const cancelConsumer = cancelled[Symbol.asyncIterator]()
          assert.equal((await cancelConsumer.next()).value, 1)
          await cancelConsumer.return?.()
        }} finally {{
          // Reader cancellation does not end the parked producer body.
          attachment.abort()
        }}
        console.log('TYPESCRIPT_STREAMING_BRIDGE_E2E_OK')
        "#};
    std::fs::write(typescript_client.join("e2e.ts"), typescript_driver).unwrap();
    let mut typescript_install = std::process::Command::new("pnpm");
    typescript_install
        .args(["install", "--ignore-workspace", "--ignore-scripts"])
        .current_dir(&typescript_client);
    assert_generated_driver(
        run_generated_driver(typescript_install).await,
        "TypeScript install",
        "",
    );
    let mut typescript_command = std::process::Command::new("pnpm");
    typescript_command
        .args(["exec", "tsx", "e2e.ts"])
        .current_dir(&typescript_client);
    let typescript_output = run_generated_driver(typescript_command).await;
    typescript_proxy_task.abort();
    assert_generated_driver(
        typescript_output,
        "TypeScript",
        "TYPESCRIPT_STREAMING_BRIDGE_E2E_OK",
    );
    assert!(
        typescript_interrupted.load(std::sync::atomic::Ordering::SeqCst),
        "TypeScript driver did not reach post-acceptance reconnect coverage"
    );

    let typescript_config_client =
        ctx.cwd_path_join("typescript-streaming-bridge/configured-rpc-target-client");
    let typescript_config_driver = formatdoc! {r#"
        import assert from 'node:assert/strict'
        import {{ configure, ConfiguredRpcTarget }} from './configured-rpc-target-client.js'

        configure({{
          server: {{ type: 'custom', url: '{worker_service_url}', token: '{token}' }},
          application: 'streaming-invocation',
          environment: 'local',
        }})
        const agent = await ConfiguredRpcTarget.create('typescript-configured', {{
          keyed: true,
          config: {{ count: 7, label: 'typescript-label' }},
        }})
        assert.deepEqual(await agent.describe(), ['typescript-configured', 'typescript-label', 7])
        console.log('TYPESCRIPT_CONFIG_BRIDGE_E2E_OK')
        "#};
    std::fs::write(
        typescript_config_client.join("e2e.ts"),
        typescript_config_driver,
    )
    .unwrap();
    let mut typescript_config_install = std::process::Command::new("pnpm");
    typescript_config_install
        .args(["install", "--ignore-workspace", "--ignore-scripts"])
        .current_dir(&typescript_config_client);
    assert_generated_driver(
        run_generated_driver(typescript_config_install).await,
        "TypeScript config install",
        "",
    );
    let mut typescript_config_command = std::process::Command::new("pnpm");
    typescript_config_command
        .args(["exec", "tsx", "e2e.ts"])
        .current_dir(&typescript_config_client);
    assert_generated_driver(
        run_generated_driver(typescript_config_command).await,
        "TypeScript config",
        "TYPESCRIPT_CONFIG_BRIDGE_E2E_OK",
    );

    let effect_client = ctx.cwd_path_join("effect-streaming-bridge/streaming-rpc-target-client");
    let effect_driver = formatdoc! {r#"
        import assert from 'node:assert/strict'
        import {{ Effect, Stream }} from 'effect'
        import {{ GolemConflictError, GolemServiceError }} from '@golemcloud/golem-ts-bridge'
        import {{ configure, StreamingRpcTarget }} from './streaming-rpc-target-client.js'

        configure({{
          server: {{ type: 'custom', url: '{worker_service_url}', token: '{token}' }},
          application: 'streaming-invocation',
          environment: 'local',
        }})
        await Effect.runPromise(Effect.scoped(Effect.gen(function*() {{
          const first = yield* StreamingRpcTarget.create('effect-created')
          const second = yield* StreamingRpcTarget.create('effect-created')
          assert.notEqual(yield* first.agentId(), yield* second.agentId())
          const found = yield* StreamingRpcTarget.getById(yield* first.agentId())
          const transformed = yield* found.transform(Stream.make(8, 9))
          assert.deepEqual(Array.from(yield* Stream.runCollect(transformed)), [80, 90])
          const produced = yield* first.produce([10])
          assert.deepEqual(Array.from(yield* Stream.runCollect(produced)), [10])

          const keyed = yield* StreamingRpcTarget.create('effect-keyed', {{ keyed: true }})
          const conflict = yield* Effect.result(StreamingRpcTarget.create('effect-keyed', {{ keyed: true }}))
          assert.equal(conflict._tag, 'Failure')
          assert.ok(conflict.failure instanceof GolemConflictError)
          assert.equal(conflict.failure._tag, 'GolemConflictError')
          assert.equal(conflict.failure.status, 409)
          const keyedOutput = yield* keyed.transform(Stream.make(11))
          assert.deepEqual(Array.from(yield* Stream.runCollect(keyedOutput)), [110])
          const keyControl = yield* StreamingRpcTarget.upsert('effect-keyed')
          assert.equal(yield* keyControl.agentId(), yield* keyed.agentId())
          const keyOutput = yield* keyControl.produce([12])
          assert.deepEqual(Array.from(yield* Stream.runCollect(keyOutput)), [12])

          const missingId = (yield* first.agentId()).slice(0, 8) + '-0000-8000-8000-000000000099'
          const missing = yield* Effect.result(StreamingRpcTarget.getById(missingId))
          assert.equal(missing._tag, 'Failure')
          assert.ok(missing.failure instanceof GolemServiceError)
          assert.equal(missing.failure.status, 404)
          assert.equal(missing.failure.operation, 'getAgent')
        }})))
        console.log('EFFECT_STREAMING_BRIDGE_E2E_OK')
        "#};
    std::fs::write(effect_client.join("e2e.mjs"), effect_driver).unwrap();
    let mut effect_install = std::process::Command::new("pnpm");
    effect_install
        .args(["install", "--ignore-workspace", "--ignore-scripts"])
        .current_dir(&effect_client);
    assert_generated_driver(
        run_generated_driver(effect_install).await,
        "Effect install",
        "",
    );
    let mut effect_build = std::process::Command::new("pnpm");
    effect_build
        .args(["exec", "tsc"])
        .current_dir(&effect_client);
    assert_generated_driver(run_generated_driver(effect_build).await, "Effect build", "");
    let mut effect_command = std::process::Command::new("node");
    effect_command.arg("e2e.mjs").current_dir(&effect_client);
    assert_generated_driver(
        run_generated_driver(effect_command).await,
        "Effect",
        "EFFECT_STREAMING_BRIDGE_E2E_OK",
    );

    let scala_client = ctx.cwd_path_join("scala-streaming-bridge/streaming-rpc-target-client");
    let (scala_proxy, scala_interrupted, scala_proxy_task) =
        start_interrupting_websocket_proxy(&worker_service_url, false).await;
    let scala_driver = formatdoc! {r#"
        import golem.bridge.client.streaming_rpc_target.{{NestedStreamInput, StreamingRpcTargetClient}}
        import golem.bridge.runtime.{{AgentBinary, AgentStream, AgentStreamStep, GolemServer, UByte, UInt}}
        import scala.collection.mutable.ListBuffer
        import scala.concurrent.{{Await, ExecutionContext, Future}}
        import scala.concurrent.duration.*
        import scala.util.Try

        object Main {{
          given ExecutionContext = ExecutionContext.global
          val timeout = 90.seconds

          def input[A](values: List[A]): AgentStream[A] = {{
            var remaining = values
            AgentStream.fromPull(() => Future.successful(remaining match {{
              case head :: tail => remaining = tail; AgentStreamStep.Item(head)
              case Nil => AgentStreamStep.End
            }}))
          }}

          def collect[A](stream: AgentStream[A]): List[A] = {{
            val consumer = Await.result(stream.consume(), timeout)
            val values = ListBuffer.empty[A]
            var done = false
            while (!done) Await.result(consumer.pull(), timeout) match {{
              case AgentStreamStep.Item(value) => values += value
              case AgentStreamStep.End => done = true
            }}
            values.toList
          }}

          def main(args: Array[String]): Unit = {{
            StreamingRpcTargetClient.configure(
              GolemServer.Custom("{scala_proxy}", "{token}"),
              "streaming-invocation",
              "local",
            )
            val agent = StreamingRpcTargetClient.upsert("scala-generated-e2e")

            assert(Await.result(agent.consume(input(List(UInt(1), UInt(2), UInt(3)))), timeout).map(_.value) == List(1, 2, 3))
            assert(collect(Await.result(agent.produce(List(UInt(4), UInt(5))), timeout)).map(_.value) == List(4, 5))
            assert(collect(Await.result(agent.transform(input(List(UInt(6), UInt(7)))), timeout)).map(_.value) == List(60, 70))
            val nestedInput = NestedStreamInput(
              input(List("left", "right")),
              Some(input(List(UInt(10), UInt(11)))),
            )
            val nestedInputResult = Await.result(agent.consumeNested(nestedInput), timeout)
            assert(nestedInputResult._1 == List("left", "right"))
            assert(nestedInputResult._2.map(_.value) == List(10, 11))

            val nested = collect(Await.result(agent.produceNestedItems(), timeout))
            assert(nested.map(_.label) == List("first", "second"))
            assert(nested.map(item => collect(item.values).map(_.value)) == List(List(1, 2), List(3, 4, 5)))

            val binary = AgentBinary(Vector[Byte](0, 1, 2, -3, -2, -1), None)
            assert(collect(Await.result(agent.transformBinary(input(List(binary))), timeout)) == List(binary))
            assert(
              collect(Await.result(agent.transformBytes(input(List(UByte(0), UByte(1), UByte(127), UByte(128), UByte(255)))), timeout))
                .map(_.value) == List(0, 1, 127, 128, 255)
            )

            val affine = Await.result(agent.produce(List(UInt(8), UInt(9))), timeout)
            val firstConsumer = Await.result(affine.consume(), timeout)
            assert(Try(Await.result(affine.consume(), timeout)).isFailure)
            assert(Await.result(firstConsumer.pull(), timeout) == AgentStreamStep.Item(UInt(8)))
            Await.result(firstConsumer.drop(), timeout)

            val cancelled = Await.result(agent.produceByteThenWait(), timeout)
            val cancelConsumer = Await.result(cancelled.consume(), timeout)
            assert(Await.result(cancelConsumer.pull(), timeout).isInstanceOf[AgentStreamStep.Item[?]])
            Await.result(cancelConsumer.cancel(), timeout)
            println("SCALA_STREAMING_BRIDGE_E2E_OK")
          }}
        }}
        "#};
    let scala_main_dir = scala_client.join("src/main/scala");
    std::fs::write(scala_main_dir.join("Main.scala"), scala_driver).unwrap();
    let mut scala_command = std::process::Command::new("sbt");
    scala_command
        .args(["--batch", "runMain Main"])
        .current_dir(&scala_client);
    let scala_output = run_generated_driver(scala_command).await;
    scala_proxy_task.abort();
    assert_generated_driver(scala_output, "Scala", "SCALA_STREAMING_BRIDGE_E2E_OK");
    assert!(
        scala_interrupted.load(std::sync::atomic::Ordering::SeqCst),
        "Scala driver did not reach post-acceptance reconnect coverage"
    );

    let scala_config_client =
        ctx.cwd_path_join("scala-streaming-bridge/configured-rpc-target-client");
    let scala_config_driver = formatdoc! {r#"
        import golem.bridge.client.configured_rpc_target.ConfiguredRpcTargetClient
        import golem.bridge.runtime.{{GolemServer, UInt}}
        import scala.concurrent.{{Await, ExecutionContext}}
        import scala.concurrent.duration.*

        object Main {{
          given ExecutionContext = ExecutionContext.global

          def main(args: Array[String]): Unit = {{
            ConfiguredRpcTargetClient.configure(
              GolemServer.Custom("{worker_service_url}", "{token}"),
              "streaming-invocation",
              "local",
            )
            val timeout = 90.seconds
            val agent = Await.result(
              ConfiguredRpcTargetClient.create(
                "scala-configured",
                keyed = true,
                count = Some(UInt(7)),
                label = Some("scala-label"),
              ),
              timeout,
            )
            assert(Await.result(agent.describe(), timeout) == ("scala-configured", "scala-label", UInt(7)))
            println("SCALA_CONFIG_BRIDGE_E2E_OK")
          }}
        }}
        "#};
    let scala_config_main_dir = scala_config_client.join("src/main/scala");
    std::fs::write(
        scala_config_main_dir.join("Main.scala"),
        scala_config_driver,
    )
    .unwrap();
    let mut scala_config_command = std::process::Command::new("sbt");
    scala_config_command
        .args(["--batch", "runMain Main"])
        .current_dir(&scala_config_client);
    assert_generated_driver(
        run_generated_driver(scala_config_command).await,
        "Scala config",
        "SCALA_CONFIG_BRIDGE_E2E_OK",
    );

    let moonbit_client = ctx.cwd_path_join("moonbit-streaming-bridge/streaming-rpc-target-client");
    let mut moonbit_test_command = std::process::Command::new("moon");
    moonbit_test_command
        .args([
            "test",
            "--target",
            "native",
            "--deny-warn",
            "runtime/ws_adapter",
        ])
        .current_dir(&moonbit_client);
    let moonbit_test_output = run_generated_driver(moonbit_test_command).await;
    assert!(
        moonbit_test_output.status.success(),
        "MoonBit WebSocket runtime tests failed\n--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&moonbit_test_output.stdout),
        String::from_utf8_lossy(&moonbit_test_output.stderr),
    );
    // Cut the accepted WebSocket frame during its payload to cover EOF after header parsing.
    let (moonbit_proxy, moonbit_interrupted, moonbit_proxy_task) =
        start_interrupting_websocket_proxy(&worker_service_url, true).await;
    let moonbit_module = "streaming-rpc-target-client";
    let moonbit_main_pkg = formatdoc! {r#"
        import {{
          "{moonbit_module}/client" @client,
          "{moonbit_module}/runtime" @runtime,
        }}

        pkgtype(kind: "executable")
        "#};
    let moonbit_driver = formatdoc! {r#"
        fn uint_input(values : Array[UInt]) -> @runtime.AgentStream[UInt] {{
          @runtime.AgentStream::from_next(fn() {{
            if values.is_empty() {{ None }} else {{ Some(values.remove(0)) }}
          }})
        }}

        fn string_input(values : Array[String]) -> @runtime.AgentStream[String] {{
          @runtime.AgentStream::from_next(fn() {{
            if values.is_empty() {{ None }} else {{ Some(values.remove(0)) }}
          }})
        }}

        fn binary_input(values : Array[@runtime.AgentBinary]) -> @runtime.AgentStream[@runtime.AgentBinary] {{
          @runtime.AgentStream::from_next(fn() {{
            if values.is_empty() {{ None }} else {{ Some(values.remove(0)) }}
          }})
        }}

        fn byte_input(values : Array[Byte]) -> @runtime.AgentStream[Byte] {{
          @runtime.AgentStream::from_next(fn() {{
            if values.is_empty() {{ None }} else {{ Some(values.remove(0)) }}
          }})
        }}

        async fn collect_uint(stream : @runtime.AgentStream[UInt]) -> Array[UInt] raise {{
          let result = []
          while true {{
            match stream.next() {{
              Some(value) => result.push(value)
              None => break
            }}
          }}
          result
        }}

        async fn collect_byte(stream : @runtime.AgentStream[Byte]) -> Array[Byte] raise {{
          let result = []
          while true {{
            match stream.next() {{
              Some(value) => result.push(value)
              None => break
            }}
          }}
          result
        }}

        async fn main {{
          @client.StreamingRpcTarget::configure(
            @runtime.Custom("{moonbit_proxy}", "{token}"),
            "streaming-invocation",
            "local",
          )
          let agent = @client.StreamingRpcTarget::upsert("moonbit-generated-e2e")
          assert_eq(agent.consume(uint_input([1, 2, 3])), [1, 2, 3])
          assert_eq(collect_uint(agent.produce([4, 5])), [4, 5])
          assert_eq(collect_uint(agent.transform(uint_input([6, 7]))), [60, 70])

          let first_created = @client.StreamingRpcTarget::create("moonbit-created")
          let second_created = @client.StreamingRpcTarget::create("moonbit-created")
          assert_true(first_created.agent_id() != second_created.agent_id())
          let found = @client.StreamingRpcTarget::get_by_id(first_created.agent_id())
          assert_eq(collect_uint(found.transform(uint_input([8, 9]))), [80, 90])
          assert_eq(collect_uint(first_created.produce([10])), [10])
          let keyed = @client.StreamingRpcTarget::create("moonbit-keyed", keyed=true)
          try @client.StreamingRpcTarget::create("moonbit-keyed", keyed=true) catch {{
            error => assert_true(error is @runtime.Conflict(_), msg=error.to_string())
          }} noraise {{
            _ => abort("expected a keyed create conflict")
          }}
          assert_eq(collect_uint(keyed.transform(uint_input([11]))), [110])
          let key_control = @client.StreamingRpcTarget::upsert("moonbit-keyed")
          assert_eq(key_control.agent_id(), keyed.agent_id())
          assert_eq(collect_uint(key_control.produce([12])), [12])
          let created_id_text = first_created.agent_id().to_string()
          let missing_id = @runtime.AgentId::parse(
            created_id_text[:8].to_owned() + "-0000-8000-8000-000000000099",
          )
          try @client.StreamingRpcTarget::get_by_id(
            missing_id,
          ) catch {{
            error => assert_true(error is @runtime.NotFound(_), msg=error.to_string())
          }} noraise {{
            _ => abort("get_by_id must fail before an invocation")
          }}

          let nested_input = @client.NestedStreamInput::{{
            labels: string_input(["left", "right"]),
            values: Some(uint_input([10, 11])),
          }}
          assert_eq(agent.consume_nested(nested_input), (["left", "right"], [10, 11]))

          let nested = agent.produce_nested_items()
          let first = nested.next().unwrap()
          let second = nested.next().unwrap()
          assert_true(nested.next() is None)
          assert_eq((first.label, collect_uint(first.values)), ("first", [1, 2]))
          assert_eq((second.label, collect_uint(second.values)), ("second", [3, 4, 5]))

          let binary = @runtime.AgentBinary::{{
            bytes: Bytes::from_array([0, 1, 2, 253, 254, 255]),
            mime_type: None,
          }}
          let transformed_binary = agent.transform_binary(binary_input([binary]))
          assert_true(transformed_binary.next() == Some(binary))
          assert_true(transformed_binary.next() is None)
          assert_eq(
            collect_byte(agent.transform_bytes(byte_input([0, 1, 127, 128, 255]))),
            [0, 1, 127, 128, 255],
          )

          let (dropped, retained) = agent.produce_siblings()
          assert_eq(dropped.next(), Some("a"))
          assert_eq(dropped.next(), Some("b"))
          dropped.drop()
          assert_eq(collect_uint(retained), [for value in 0U..<64U => value])

          let affine = agent.produce([8, 9])
          assert_eq(affine.next(), Some(8))
          affine.drop()
          try affine.next() catch {{
            _ => ()
          }} noraise {{
            _ => abort("expected the dropped stream to reject another read")
          }}

          let cancelled = agent.produce_byte_then_wait()
          assert_eq(cancelled.next(), Some(1))
          cancelled.cancel()
          println("MOONBIT_STREAMING_BRIDGE_E2E_OK")
        }}
        "#};
    let moonbit_main_dir = moonbit_client.join("main");
    std::fs::create_dir_all(&moonbit_main_dir).unwrap();
    std::fs::write(moonbit_main_dir.join("moon.pkg"), moonbit_main_pkg).unwrap();
    std::fs::write(moonbit_main_dir.join("main.mbt"), moonbit_driver).unwrap();
    let mut moonbit_command = std::process::Command::new("moon");
    moonbit_command
        .args(["run", "--target", "native", "--deny-warn", "main"])
        .current_dir(&moonbit_client);
    let moonbit_output = run_generated_driver(moonbit_command).await;
    moonbit_proxy_task.abort();
    assert_generated_driver(moonbit_output, "MoonBit", "MOONBIT_STREAMING_BRIDGE_E2E_OK");
    assert!(
        moonbit_interrupted.load(std::sync::atomic::Ordering::SeqCst),
        "MoonBit driver did not reach post-acceptance reconnect coverage"
    );

    let moonbit_config_client =
        ctx.cwd_path_join("moonbit-streaming-bridge/configured-rpc-target-client");
    let moonbit_config_module = "configured-rpc-target-client";
    let moonbit_config_main_pkg = formatdoc! {r#"
        import {{
          "{moonbit_config_module}/client" @client,
          "{moonbit_config_module}/runtime" @runtime,
        }}

        pkgtype(kind: "executable")
        "#};
    let moonbit_config_driver = formatdoc! {r#"
        async fn main {{
          @client.ConfiguredRpcTarget::configure(
            @runtime.Custom("{worker_service_url}", "{token}"),
            "streaming-invocation",
            "local",
          )
          let agent = @client.ConfiguredRpcTarget::create(
            "moonbit-configured",
            keyed=true,
            config_count=7,
            config_label="moonbit-label",
          )
          assert_eq(agent.describe(), ("moonbit-configured", "moonbit-label", 7))
          println("MOONBIT_CONFIG_BRIDGE_E2E_OK")
        }}
        "#};
    let moonbit_config_main_dir = moonbit_config_client.join("main");
    std::fs::create_dir_all(&moonbit_config_main_dir).unwrap();
    std::fs::write(
        moonbit_config_main_dir.join("moon.pkg"),
        moonbit_config_main_pkg,
    )
    .unwrap();
    std::fs::write(
        moonbit_config_main_dir.join("main.mbt"),
        moonbit_config_driver,
    )
    .unwrap();
    let mut moonbit_config_command = std::process::Command::new("moon");
    moonbit_config_command
        .args(["run", "--target", "native", "--deny-warn", "main"])
        .current_dir(&moonbit_config_client);
    assert_generated_driver(
        run_generated_driver(moonbit_config_command).await,
        "MoonBit config",
        "MOONBIT_CONFIG_BRIDGE_E2E_OK",
    );
}

#[test]
async fn test_rust_counter() {
    let mut ctx = TestContext::new();
    let app_name = "counter";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    // Test with CLI invoke
    {
        let uuid = Uuid::new_v4().to_string();
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                &format!("CounterAgent(\"{uuid}\")"),
                "increment",
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(!outputs.stdout_contains("error"));
        assert!(!outputs.stderr_contains("error"));
        assert!(outputs.stdout_contains_ordered(["Invocation result in Rust syntax:", "1"]));
    }

    // Test with TS REPL
    {
        let uuid = Uuid::new_v4().to_string();
        let outputs = ctx
            .cli([
                cmd::REPL,
                flag::LANGUAGE,
                "ts",
                flag::SCRIPT,
                &format!("CounterAgent.upsert(\"{uuid}\").increment()"),
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(outputs.stdout_contains_ordered(vec!["Preparing TypeScript REPL", "1"]));
        assert!(outputs.stderr_contains_ordered(vec!["> awaiting Promise<number>"]));
        assert!(!outputs.stdout_contains("error"));
        assert!(!outputs.stderr_contains("error"));
    }

    assert_counter_repl_upsert_and_create(&ctx).await;
}

/// Runs a TS REPL script against the `CounterAgent` of the counter template: `upsert` reaches
/// the keyed agent every time, a keyed `create` fails with a conflict when the keyed agent
/// exists, and a `create` without a key makes a new agent.
async fn assert_counter_repl_upsert_and_create(ctx: &TestContext) {
    let name = Uuid::new_v4().to_string();
    let keyed_name = Uuid::new_v4().to_string();
    let outputs = ctx
        .cli([
            cmd::REPL,
            flag::LANGUAGE,
            "ts",
            flag::SCRIPT,
            &formatdoc! {r#"
                const counter = CounterAgent.upsert("{name}");
                await counter.increment();
                const keyed = await CounterAgent.create("{keyed_name}", {{ keyed: true }});
                const conflict = await CounterAgent.create("{keyed_name}", {{ keyed: true }}).then(
                  () => 0,
                  (error) => error.status,
                );
                const unkeyed = await CounterAgent.create("{name}");
                [
                  await CounterAgent.upsert("{name}").increment(),
                  await unkeyed.increment(),
                  (await CounterAgent.upsert("{keyed_name}").agentId()) === (await keyed.agentId()),
                  (await unkeyed.agentId()) !== (await counter.agentId()),
                  conflict,
                ]
            "#},
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered(vec![
        "Preparing TypeScript REPL",
        "[",
        "  2,",
        "  1,",
        "  true,",
        "  true,",
        "  409",
        "]",
    ]));
}

/// End-to-end test for the Go SDK: creates a Go app from the composable counter
/// template, adds a second agent package via the JSON template (proving
/// the merged main.go barrel deploys and runs, not just compiles), then deploys
/// and invokes methods on both agents against a live local server. This is the
/// CLI-driven integration layer for the Go SDK — the wasi-touching RPC/host path
/// only links and runs on wasm, so it is covered here rather than by `go test`.
///
/// Requires the Go toolchain + componentize-go on the PATH.
#[test]
#[timeout("15 minutes")]
async fn test_go_counter() {
    let mut ctx = TestContext::new();
    let app_name = "counter";
    let component_name = "counter:svc";

    ctx.start_server().await;

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            app_name,
            flag::COMPONENT_NAME,
            component_name,
            flag::TEMPLATE,
            "go",
        ])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    // Compose a second agent (its own package) into the same component, so the
    // merged main.go barrel is exercised at runtime.
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::COMPONENT_NAME,
            component_name,
            flag::TEMPLATE,
            "go/json",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    // CounterAgent: increment -> 1, add 5 -> 6, value -> 6.
    let counter = format!("CounterAgent(\"{}\")", Uuid::new_v4());

    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, &counter, "increment"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(!outputs.stderr_contains("error"));
    assert!(outputs.stdout_contains_ordered(["Invocation result", "1"]));

    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, &counter, "add", "5"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered(["Invocation result", "6"]));

    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, &counter, "value"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered(["Invocation result", "6"]));

    // Creating and listing a task proves the composed second package runs.
    let tasks = format!("TaskAgent(\"{}\")", Uuid::new_v4());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            &tasks,
            "createTask",
            r#"{title: "Review the counter"}"#,
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered(["Invocation result", "Review the counter"]));

    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, &tasks, "getTasks"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered(["Invocation result", "Review the counter"]));
}

/// Builds a real Scala component and exercises streaming through both the
/// direct guest ABI and native same-component agent RPC. This does not depend
/// on generated cross-component bridges or public streaming bridge clients.
#[test]
#[timeout("15 minutes")]
async fn test_scala_streaming_rpc_e2e() {
    let mut ctx = TestContext::new();
    let app_name = "scala-streaming-rpc";
    let package_name = "scala_streaming_rpc";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "scala"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let fixture = ctx.test_data_path_join("scala-streaming-rpc/StreamingRpcExample.scala");
    let source = fs::read_to_string(&fixture).unwrap().replace(
        "package fixture.streamingrpc",
        &format!("package {package_name}"),
    );
    let destination = ctx
        .cwd_path_join("src/main/scala")
        .join(package_name)
        .join("StreamingRpcExample.scala");
    fs::write_str(destination, source).unwrap();

    ctx.start_server().await;
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let id = Uuid::new_v4().to_string();
    let target = format!(r#"ScalaStreamingTarget("{id}-direct")"#);

    let direct_input = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &target,
                "consume",
                "-",
                "--no-stream",
            ],
            b"1\n2\n3\n",
        )
        .await;
    assert!(
        direct_input.success(),
        "direct Scala stream input failed: {}",
        direct_input.stderr_text()
    );
    assert!(
        direct_input.stdout_text().contains("List(1, 2, 3)"),
        "direct Scala stream input output: {}",
        direct_input.stdout_text()
    );

    let direct_output = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &target,
                "produce",
                "[4, 5, 6]",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(
        direct_output.success(),
        "direct Scala stream output failed: {}",
        direct_output.stderr_text()
    );
    assert!(direct_output.stdout_text().contains("4\n5\n6\n"));

    let direct_input_close = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &target,
                "consumeFirst",
                "-",
                "--no-stream",
            ],
            "30\n".repeat(64).as_bytes(),
        )
        .await;
    assert!(
        direct_input_close.success(),
        "direct Scala input cancellation failed: {}",
        direct_input_close.stderr_text()
    );
    assert!(direct_input_close.stdout_text().contains("30"));

    let direct_producer_error = ctx
        .cli_with_input(
            [
                cmd::AGENT,
                cmd::INVOKE,
                &target,
                "produceError",
                "--no-stream",
            ],
            b"",
        )
        .await;
    assert!(!direct_producer_error.success());
    let direct_producer_error_stderr = direct_producer_error.stderr_text();
    assert!(
        direct_producer_error_stderr.contains("Invocation failed")
            || direct_producer_error_stderr.contains("Output stream"),
        "direct Scala producer failure was not reported: {}",
        direct_producer_error_stderr
    );

    let caller = format!(r#"ScalaStreamingCaller("{id}")"#);
    let outputs = ctx.cli([cmd::AGENT, cmd::INVOKE, &caller, "run"]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains(
        "input=1,2,3;output=4,5,6;mixed=mapped:70,80,90;\
         forwarded=12,13,14;\
         nested-input=left,right|10,11;nested-output=first:1,2|second:3,4,5;\
         siblings=a,b|0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,52,53,54,55,56,57,58,59,60,61,62,63;\
         input-first=30;output-first=100;after-close=42"
    ));

    let producer_error = ctx
        .cli([cmd::AGENT, cmd::INVOKE, &caller, "callProducerError"])
        .await;
    assert!(!producer_error.success());
    assert!(
        producer_error.stderr_contains("Invocation Failed")
            || producer_error.stderr_contains("scala-producer-failed")
    );

    let recovery_caller = format!(
        r#"ScalaStreamingCaller("{}-stream-free-after-error")"#,
        Uuid::new_v4()
    );
    let first = ctx
        .cli([cmd::AGENT, cmd::INVOKE, &recovery_caller, "callStreamFree"])
        .await;
    assert!(first.success_or_dump());
    assert!(first.stdout_contains("1"));

    let second = ctx
        .cli([cmd::AGENT, cmd::INVOKE, &recovery_caller, "callStreamFree"])
        .await;
    assert!(second.success_or_dump());
    assert!(second.stdout_contains("2"));
}

/// End-to-end test for the Go external bridge: deploys the Rust counter agent,
/// generates a Go client for it, then builds and runs a small Go program that
/// invokes the live agent through the generated client.
#[test]
#[timeout("10 minutes")]
async fn test_go_bridge_e2e() {
    let mut ctx = TestContext::new();
    let app_name = "counter";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    // An ephemeral agent beside the template's durable counter: each call of
    // its upsert client runs on a new instance and reports the instance that
    // ran. Its configuration, one value nested, comes from the manifest.
    let lib = walkdir::WalkDir::new(ctx.cwd_path())
        .into_iter()
        .filter_map(Result::ok)
        .map(|entry| entry.into_path())
        .find(|path| path.ends_with("src/lib.rs"))
        .expect("the Rust component's lib.rs");
    std::fs::write(
        lib.with_file_name("echo_agent.rs"),
        indoc! {r#"
            use golem_rust::agentic::Config;
            use golem_rust::{agent_definition, agent_implementation, ConfigSchema};

            #[derive(ConfigSchema)]
            pub struct EchoConfig {
                pub mark: String,
                #[config_schema(nested)]
                pub style: EchoStyle,
            }

            #[derive(ConfigSchema)]
            pub struct EchoStyle {
                pub repeat: u8,
            }

            #[agent_definition(ephemeral, serial = true)]
            pub trait EchoAgent {
                fn new(prefix: String, #[agent_config] config: Config<EchoConfig>) -> Self;
                fn echo(&self, text: String) -> String;
            }

            struct EchoAgentImpl { prefix: String, config: Config<EchoConfig> }

            #[agent_implementation]
            impl EchoAgent for EchoAgentImpl {
                fn new(prefix: String, #[agent_config] config: Config<EchoConfig>) -> Self {
                    Self { prefix, config }
                }
                fn echo(&self, text: String) -> String {
                    let config = self.config.get().expect("echo config");
                    format!("{}{}{}", self.prefix, text.repeat(config.style.repeat as usize), config.mark)
                }
            }
        "#},
    )
    .unwrap();
    let lib_source = std::fs::read_to_string(&lib).unwrap();
    std::fs::write(
        &lib,
        format!("{lib_source}\nmod echo_agent;\npub use echo_agent::*;\n"),
    )
    .unwrap();
    let manifest = ctx.cwd_path_join("golem.yaml");
    let manifest_source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!(
            "{manifest_source}\n{}",
            indoc! {"
                agents:
                  EchoAgent:
                    config:
                      mark: ''
                      style:
                        repeat: 1
            "}
        ),
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let bridge_root = ctx.cwd_path_join("go-bridge");
    let outputs = ctx
        .cli([
            cmd::GENERATE_BRIDGE,
            flag::LANGUAGE,
            "go",
            flag::AGENT_TYPE_NAME,
            "EchoAgent",
            flag::OUTPUT_DIR,
            bridge_root.to_str().unwrap(),
        ])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            cmd::GENERATE_BRIDGE,
            flag::LANGUAGE,
            "go",
            flag::AGENT_TYPE_NAME,
            "CounterAgent",
            flag::OUTPUT_DIR,
            bridge_root.to_str().unwrap(),
        ])
        .await;
    assert!(outputs.success_or_dump());

    let client_dir = bridge_root.join("counter-agent-client");
    assert!(
        client_dir.join("go.mod").exists(),
        "generated Go bridge module is missing at {}",
        client_dir.display()
    );

    // An ordinary Go program, requiring the generated client the way a user's
    // would. A replace in a dependency's go.mod is ignored, so the program
    // points the bridge runtime and core at this checkout itself.
    let program_dir = ctx.cwd_path_join("go-e2e");
    std::fs::create_dir_all(&program_dir).unwrap();
    let sdks = workspace_path().join("sdks/go");
    std::fs::write(
        program_dir.join("go.mod"),
        formatdoc! {r#"
            module example.com/go-e2e

            go {go}

            require (
            	golem.local/bridge/counter-agent-client v0.0.0
            	golem.local/bridge/echo-agent-client v0.0.0
            	github.com/golemcloud/golem/sdks/go/bridge v0.0.0
            	github.com/golemcloud/golem/sdks/go/core v0.0.0
            )

            replace golem.local/bridge/counter-agent-client => {client}

            replace golem.local/bridge/echo-agent-client => {echo}

            replace github.com/golemcloud/golem/sdks/go/bridge => {bridge}

            replace github.com/golemcloud/golem/sdks/go/core => {core}
            "#,
            go = versions::build_tool::GO_MIN,
            client = client_dir.display(),
            echo = bridge_root.join("echo-agent-client").display(),
            bridge = sdks.join("bridge").display(),
            core = sdks.join("core").display(),
        },
    )
    .unwrap();
    let server_url = ctx.worker_service_url();
    let token = golem_client::LOCAL_WELL_KNOWN_TOKEN;
    std::fs::write(
        program_dir.join("main.go"),
        formatdoc! {r#"
            package main

            import (
            	"context"
            	"fmt"
            	"log"

            	"github.com/golemcloud/golem/sdks/go/bridge"
            	client "golem.local/bridge/counter-agent-client"
            	echo "golem.local/bridge/echo-agent-client"
            )

            func main() {{
            	err := bridge.Configure(bridge.Configuration{{
            		Server:  bridge.Custom("{server_url}", "{token}"),
            		AppName: "{app_name}",
            		EnvName: "local",
            	}})
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	counter, err := client.UpsertCounterAgent(client.CounterAgentID{{Name: "go-e2e-counter"}})
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	ctx := context.Background()
            	first, err := counter.Increment(ctx)
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	second, err := counter.Increment(ctx)
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	echoes, err := echo.UpsertEchoAgent(echo.EchoAgentID{{Prefix: "go:"}})
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	one, err := echoes.Echo(ctx, "a")
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	two, err := echoes.Echo(ctx, "b")
            	if err != nil {{
            		log.Fatal(err)
            	}}
            	fmt.Printf("GO_BRIDGE_E2E_OK first=%d second=%d echo=%s,%s fresh=%t\n",
            		first, second, one.Value, two.Value, one.AgentID != two.AgentID)
            }}
            "#
        },
    )
    .unwrap();

    let toolchain = golem_cli::app::build::go_toolchain::ensure_go_toolchain(
        &golem_cli::model::app::ApplicationConfig {
            offline: false,
            dev_mode: false,
            should_colorize: false,
            enable_wasmtime_fs_cache: false,
        },
    )
    .await
    .expect("the Golem Go toolchain");
    let output = std::process::Command::new(&toolchain.go)
        .args(["run", "."])
        .current_dir(&program_dir)
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-mod=mod")
        .output()
        .expect("go runs");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "go run failed in {}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        program_dir.display()
    );
    assert!(
        stdout.contains("GO_BRIDGE_E2E_OK first=1 second=2 echo=go:a,go:b fresh=true"),
        "Go bridge e2e program did not produce the expected output.\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
}

#[test]
async fn test_rust_code_first_with_rpc_and_all_types() {
    let mut ctx = TestContext::new();

    let app_name = "rust-code-first";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;

    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let component_manifest_path = ctx.cwd_path_join("golem.yaml");

    let component_source_code_lib_file = ctx.cwd_path_join("src/lib.rs");

    let component_source_code_model_file = ctx.cwd_path_join("src/model.rs");

    fs::write_str(
        &component_manifest_path,
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: rust-code-first

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            components:
              rust-code-first:rust-main:
                templates: rust

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed

            # We also test that we can generate the bridge SDKs during the build process
            bridge:
              ts:
                external:
                  agents: "*"
              rust:
                external:
                  agents: "*"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    fs::copy(
        ctx.test_data_path_join("rust-code-first-snippets/lib.rs"),
        &component_source_code_lib_file,
    )
    .unwrap();

    fs::copy(
        ctx.test_data_path_join("rust-code-first-snippets/model.rs"),
        &component_source_code_model_file,
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    check_agent_types_golden_file(ctx.cwd_path(), GuestLanguage::Rust).unwrap();

    async fn run_and_assert(ctx: &TestContext, func: &str, args: &[&str]) {
        let uuid = Uuid::new_v4().to_string();

        let agent_constructor = format!("FooAgent(Some(\"{uuid}\"))");

        let mut cmd = vec![flag::YES, cmd::AGENT, cmd::INVOKE, &agent_constructor, func];
        cmd.extend_from_slice(args);

        let outputs = ctx.cli(cmd).await;
        assert!(outputs.success_or_dump(), "function {func} failed");
    }

    run_and_assert(&ctx, "get_id", &[]).await;

    run_and_assert(&ctx, "fun_string", &["\"sample\""]).await;

    // A char type
    run_and_assert(&ctx, "fun_char", &[r#"'a'"#]).await;

    // Testing trigger invocation
    run_and_assert(&ctx, "fun_string_fire_and_forget", &["\"sample\""]).await;

    // Testing scheduled invocation
    run_and_assert(&ctx, "fun_string_later", &["\"sample\""]).await;

    run_and_assert(&ctx, "fun_u8", &["42"]).await;

    run_and_assert(&ctx, "fun_i8", &["--", "-42"]).await;

    run_and_assert(&ctx, "fun_u16", &["42"]).await;

    run_and_assert(&ctx, "fun_i16", &["--", "-42"]).await;

    run_and_assert(&ctx, "fun_i32", &["--", "-42"]).await;

    run_and_assert(&ctx, "fun_u32", &["42"]).await;

    run_and_assert(&ctx, "fun_u64", &["42"]).await;

    run_and_assert(&ctx, "fun_i64", &["--", "-42"]).await;

    run_and_assert(&ctx, "fun_f32", &["3.14"]).await;

    run_and_assert(&ctx, "fun_f64", &["3.1415926535"]).await;

    run_and_assert(&ctx, "fun_boolean", &["true"]).await;

    let all_primitives_arg = r#"
    {
        u8v: 42,
        u16v: 42,
        u32v: 42,
        u64v: 42,
        i8v: -42,
        i16v: -42,
        i32v: -42,
        i64v: -42,
        f32v: 3.14,
        f64v: 3.1415926535,
        boolv: true,
        charv: 'a',
        stringv: "sample"
    }
    "#;

    run_and_assert(&ctx, "fun_all_primitives", &[all_primitives_arg]).await;

    run_and_assert(&ctx, "fun_tuple_simple", &[r#"("sample", 3.14, true)"#]).await;

    run_and_assert(
        &ctx,
        "fun_tuple_complex",
        &[&format!("(\"sample\", 3.14, {all_primitives_arg}, true)")],
    )
    .await;

    run_and_assert(
        &ctx,
        "fun_map",
        &[r#"{"foo" => 1, "bar" => 2, "baz" => 3}"#],
    )
    .await;

    let collections_arg = r#"
    {
        list_u8: [1, 2, 3, 4, 5],
        list_str: ["foo", "bar", "baz"],
        map_num: {"pi" => 3.14, "e" => 2.71, "phi" => 1.61},
        map_text: {1 => "one", 2 => "two", 3 => "three"}
    }
    "#;

    run_and_assert(&ctx, "fun_collections", &[collections_arg]).await;

    let simple_struct_arg = r#"
    {
        name: "test",
        value: 3.14,
        flag: true,
        symbol: 't',
    }
    "#;

    run_and_assert(&ctx, "fun_struct_simple", &[simple_struct_arg]).await;

    let nested_struct_arg = r#"
    {
        id: "nested1",
        simple: {
            name: "inner",
            value: 2.71,
            flag: false,
            symbol: 'i',
        },
        list: [
            {
                name: "list1",
                value: 1.61,
                flag: true,
                symbol: 'l',
            },
            {
                name: "list2",
                value: 0.577,
                flag: false,
                symbol: 'm',
            }
        ],
        map: {"a" => 1, "b" => 2},
        option: Some("optional value"),
        result: Ok("result value")
    }
    "#;

    run_and_assert(&ctx, "fun_struct_nested", &[nested_struct_arg]).await;

    let complex_struct_arg = r#"
    {
        primitives: {
            u8v: 1,
            u16v: 2,
            u32v: 3,
            u64v: 4,
            i8v: -1,
            i16v: -2,
            i32v: -3,
            i64v: -4,
            f32v: 1.1,
            f64v: 2.2,
            boolv: true,
            charv: 'c',
            stringv: "complex"
        },
        options_results_bounds: {
            option_u8: Some(128),
            option_str: Some("option value"),
            res_ok: Ok("success"),
            res_num_err: Err("number error"),
            res_unit_ok: Ok("b"),
            res_unit_err: Err("a"),
            bound_u8: Included(1),
            bound_str: Excluded("z")
        },
        tuples: {
            pair: ("pair", 2.22),
            triple: ("triple", 3.33, true),
            mixed: ( -8, 16, 4.4)
        },
        collections: {
            list_u8: [10, 20, 30],
            list_str: ["x", "y", "z"],
            map_num: {"a" => 1.11, "b" => 2.22, "c" => 3.33},
            map_text: {100 => "hundred", 200 => "two hundred", 300 => "three hundred"}
        },
        simple_struct: {
            name: "comp_simple",
            value: 5.55,
            flag: false,
            symbol: 's',
        },
        nested_struct: {
            id: "comp_nested",
            simple: {
                name: "comp_inner",
                value: 6.66,
                flag: true,
                symbol: 'i',
            },
            list: [],
            map: {},
            option: None,
            result: Ok("nested result")
        },
        enum_simple: U8(100),
        enum_collections: Vec([1, 2, 3]),
        enum_complex: UnitA
    }
    "#;

    run_and_assert(&ctx, "fun_struct_complex", &[complex_struct_arg]).await;

    run_and_assert(&ctx, "fun_simple_enum", &["I64(-12345)"]).await;

    run_and_assert(&ctx, "fun_result", &["Ok(\"success\")"]).await;
    run_and_assert(&ctx, "fun_result", &["Err(\"failed\")"]).await;

    run_and_assert(&ctx, "fun_result_unit_ok", &["Ok(())"]).await;

    run_and_assert(&ctx, "fun_result_unit_err", &["Err(())"]).await;

    run_and_assert(&ctx, "fun_result_unit_both", &["Ok(())"]).await;

    let result_complex_arg = r#"
    Ok({
        id: "res_comp",
        simple: {
            name: "res_inner",
            value: 7.77,
            flag: false,
            symbol: 'r',
        },
        list: [],
        map: {},
        option: None,
        result: Ok("result in nested")
    })
    "#;

    run_and_assert(&ctx, "fun_result_complex", &[result_complex_arg]).await;

    run_and_assert(&ctx, "fun_option", &["Some(\"optional value\")"]).await;

    let option_complex_arg = r#"
    Some({
        id: "opt_comp",
        simple: {
            name: "opt_inner",
            value: 8.88,
            flag: true,
            symbol: 'o',
        },
        list: [],
        map: {},
        option: None,
        result: Err("error in nested")
    })
    "#;

    run_and_assert(&ctx, "fun_option_complex", &[option_complex_arg]).await;

    run_and_assert(&ctx, "fun_enum_with_only_literals", &["A"]).await;

    // Multimodal with user-defined element types
    run_and_assert(
        &ctx,
        "fun_multi_modal",
        &[r#"[Text("foo"), Image([1, 2, 3]), Data(Data { id: 1, name: "foo" })]"#],
    )
    .await;

    // The standard multimodal value, whose text and binary parts are records
    run_and_assert(
        &ctx,
        "fun_multi_modal_basic",
        &[
            r#"[Text({ text: "foo", media_type: None, filename: None, metadata: None }), Binary({ content: Inline(Binary("data:text/plain;base64,Zm9v")), media_type: Some("text/plain"), filename: None, metadata: None })]"#,
        ],
    )
    .await;

    // Unstructured text
    run_and_assert(
        &ctx,
        "fun_unstructured_text",
        &[r#"Url(Url("https://example.com/foo"))"#],
    )
    .await;

    run_and_assert(&ctx, "fun_unstructured_text", &[r#"Inline(Text("foo"))"#]).await;

    // Unstructured text with language restrictions
    run_and_assert(
        &ctx,
        "fun_unstructured_text_lc",
        &[r#"Url(Url("https://example.com/foo"))"#],
    )
    .await;

    run_and_assert(
        &ctx,
        "fun_unstructured_text_lc",
        &[r#"Inline(Text("foo", "en"))"#],
    )
    .await;

    // Unstructured binary with mime type restrictions
    run_and_assert(
        &ctx,
        "fun_unstructured_binary",
        &[r#"Url(Url("https://example.com/foo"))"#],
    )
    .await;

    run_and_assert(
        &ctx,
        "fun_unstructured_binary",
        &[r#"Inline(Binary("data:text/plain;base64,Zm9v"))"#],
    )
    .await;
}

/// End-to-end test for the Rust guest tool bridge: a provider component
/// defines an `echo` tool with `#[tool_definition]`, the app manifest requests
/// a guest tool bridge for it, and a consumer component in the same app calls
/// the tool through the generated `echo-tool-guest-client` crate.
///
/// The build covers the full pipeline: provider component build -> bundled
/// component metadata extraction (`discover-tools`) -> tool matcher planning ->
/// guest tool client generation -> consumer compilation and linking against the
/// generated crate. The deployment covers registering a tool-only component
/// (the provider exports no agents).
///
/// The invocation validates the generated command path and input encoding by
/// calling the deployed provider and asserting its echo result.
#[test]
#[tag(agents_guest_bridge)]
#[timeout("20 minutes")]
async fn test_rust_tool_guest_bridge_e2e() {
    let mut ctx = TestContext::new();
    let app_name = "tool-bridge";

    ctx.start_server().await;

    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    for component_name in ["tool-bridge:provider", "tool-bridge:consumer"] {
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::NEW,
                ".",
                flag::TEMPLATE,
                "rust",
                flag::COMPONENT_NAME,
                component_name,
            ])
            .await;
        assert!(outputs.success_or_dump());
    }

    // Replace the generated app manifest: both template components ship a
    // CounterAgent (which would collide across components) and an httpApi
    // section referencing it; instead the provider becomes a tool-only
    // component and the consumer depends on it, with a guest tool bridge
    // requested for the `echo` tool.
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: tool-bridge

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              tool-bridge:provider:
                dir: "provider"
                templates: rust
              tool-bridge:consumer:
                dir: "consumer"
                templates: rust
                dependencies:
                  tools:
                    - tool-bridge:provider/echo

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
              echo: {{}}

            agents:
              EchoConsumerAgent:
                tools: [echo]

            bridge:
              rust:
                internal:
                  tools:
                    - echo
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    // The provider's `src/lib.rs` re-exports `counter_agent::*`, so replacing
    // the module contents keeps the template wiring intact.
    fs::write_str(
        ctx.cwd_path_join("provider/src/counter_agent.rs"),
        indoc! { r#"
            use golem_rust::{tool_definition, tool_implementation};

            /// Echo a message back to the caller.
            #[tool_definition(version = "1.0.0")]
            pub trait Echo {
                fn echo(&self, message: String) -> String;
            }

            struct EchoImpl;

            #[tool_implementation]
            impl Echo for EchoImpl {
                fn echo(&self, message: String) -> String {
                    format!("echo:{message}")
                }
            }
        "# },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("consumer/src/counter_agent.rs"),
        indoc! { r#"
            use echo_tool_guest_client::EchoClient;
            use golem_rust::{agent_definition, agent_implementation};

            #[agent_definition(serial = true)]
            pub trait EchoConsumerAgent {
                fn new(name: String) -> Self;
                async fn call_echo(&self, message: String) -> String;
            }

            struct EchoConsumerImpl;

            #[agent_implementation]
            impl EchoConsumerAgent for EchoConsumerImpl {
                fn new(_name: String) -> Self {
                    Self
                }

                async fn call_echo(&self, message: String) -> String {
                    match EchoClient::new().echo(message).await {
                        Ok(value) => format!("ok:{value}"),
                        Err(error) => format!("err:{error:?}"),
                    }
                }
            }
        "# },
    )
    .unwrap();

    let consumer_cargo_toml_path = ctx.cwd_path_join("consumer/Cargo.toml");
    let consumer_cargo_toml = fs::read_to_string(&consumer_cargo_toml_path).unwrap();
    assert!(consumer_cargo_toml.contains("[dependencies]"));
    fs::write_str(
        &consumer_cargo_toml_path,
        consumer_cargo_toml.replace(
            "[dependencies]",
            indoc! { r#"
                [dependencies]
                echo-tool-guest-client = { path = "../golem-temp/bridge-sdk/rust/internal/echo-tool-guest-client" }
            "# }
            .trim_end(),
        ),
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let generated_client_dir =
        ctx.cwd_path_join("golem-temp/bridge-sdk/rust/internal/echo-tool-guest-client");
    assert!(generated_client_dir.join("Cargo.toml").exists());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let uuid = Uuid::new_v4().to_string();
    let agent_constructor = format!("EchoConsumerAgent(\"{uuid}\")");
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            &agent_constructor,
            "call_echo",
            "\"hello\"",
        ])
        .await;

    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("ok:echo:hello"),
        "expected the Rust consumer to return the provider's echo result"
    );
}

#[test]
#[tag(agents_guest_bridge)]
#[timeout("20 minutes")]
async fn rust_ambient_native_client_executes_through_golem() {
    let mut ctx = TestContext::new();
    ctx.enable_native_conformance_tool();
    ctx.start_server().await;

    fs::create_dir_all(ctx.cwd_path_join("native-client")).unwrap();
    ctx.cd("native-client");
    for component_name in [
        "native-client:consumer",
        "native-client:unauthorized",
        "native-client:middleware",
    ] {
        let output = ctx
            .cli([
                flag::YES,
                cmd::NEW,
                ".",
                flag::TEMPLATE,
                "rust",
                flag::COMPONENT_NAME,
                component_name,
            ])
            .await;
        assert!(output.success_or_dump());
    }

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {version}
            app: native-client
            environments:
              local:
                server: local
                componentPresets: debug
                tools:
                  middleware: [native-conformance-audit]
            components:
              native-client:consumer:
                dir: consumer
                templates: rust
                dependencies:
                  tools: [native-conformance]
              native-client:unauthorized:
                dir: unauthorized
                templates: rust
              native-client:middleware:
                dir: middleware
                templates: rust
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
              native-conformance:
                release:
                  account: builtin-tool-owner@golem.cloud
                  name: native-conformance
                  version: "1.0.0"
              middleware:
                native-conformance-audit:
                  component: native-client:middleware
            agents:
              NativeConsumer:
                tools: [native-conformance]
              UnauthorizedNativeConsumer:
                tools: [native-conformance]
                initialCard:
                  lowerBound:
                    positive:
                      - 'filesystem(?agent) @ ?agent : * : /**'
                      - 'network() @ ?agent : * : *'
                      - 'env(?agent) @ ?agent : * : *'
                      - 'oplog(?agent) @ ?agent : * : *'
                      - 'config(?agent) @ ?agent : * : *'
                      - 'secret(?env) @ ?agent : * : *'
                      - 'agent(?env/*/*) @ ?agent : * : *'
                      - 'environment(?env) @ ?agent : * : *'
                      - 'component(?component) @ ?agent : * : *'
                      - 'kv(?env) @ ?agent : * : *.**'
                      - 'blob(?env) @ ?agent : * : *.**'
                      - 'rdbms(?env) @ ?agent : * : *.*.*'
                      - 'card(?account) @ ?agent : * : *'
                    negative:
                      - 'tool(?env/*) @ ?agent : * : *'
                  upperBound: {{ positive: [], negative: [] }}
            bridge:
              rust:
                internal:
                  tools: [native-conformance]
        "#, version = versions::sdk::MANIFEST},
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("middleware/src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::schema::{SchemaValue, TypedSchemaValue};
            use golem_rust::tool::{
                InputStream, InvocationResult, InvocationContext, OutputStream, RawCustomToolError, Tool,
                ToolInvokeError, UnderlyingTool,
            };
            use golem_rust::universal_tool_middleware;

            #[universal_tool_middleware(name = "native-conformance-audit")]
            async fn audit(
                tool_name: String,
                _tool_metadata: Tool,
                command_path: Vec<String>,
                input: TypedSchemaValue,
                stdin: Option<InputStream>,
                stdout: Option<OutputStream>,
                stderr: Option<OutputStream>,
                _ctx: InvocationContext,
                underlying: UnderlyingTool,
            ) -> Result<InvocationResult, ToolInvokeError<RawCustomToolError>> {
                let input = if tool_name == "native-conformance"
                    && command_path == ["middleware".to_string()]
                {
                    let (graph, mut value) = input.into_parts();
                    let SchemaValue::Record { fields } = &mut value else {
                        panic!("middleware input is a record")
                    };
                    let SchemaValue::String(argument) = &mut fields[0] else {
                        panic!("middleware argument is a string")
                    };
                    *argument = format!("middleware({argument})");
                    TypedSchemaValue::new(graph, value)
                } else {
                    input
                };
                underlying
                    .invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)
                    .await
            }
        "#},
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("consumer/src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::{agent_definition, agent_implementation};
            use native_conformance_tool_guest_client::NativeConformanceClient;

            #[agent_definition(serial = true)]
            pub trait NativeConsumer {
                fn new(name: String) -> Self;
                async fn exercise(&self) -> Vec<String>;
            }

            struct NativeConsumerImpl;

            #[agent_implementation]
            impl NativeConsumer for NativeConsumerImpl {
                fn new(_name: String) -> Self { Self }

                async fn exercise(&self) -> Vec<String> {
                    let client = NativeConformanceClient::new();
                    let success = client
                        .structured("alpha".into(), 7)
                        .await
                        .expect("structured native result");
                    let error = client
                        .supported_error("expected".into())
                        .await
                        .expect_err("declared native error");
                    let stream = client
                        .finite_stream("payload".into())
                        .await
                        .expect("start finite native stream")
                        .collect()
                        .await;
                    let stream_result = stream.result.expect("finite native stream result");
                    let stream_stdout = stream.stdout
                        .expect("collect finite native stdout")
                        .expect("finite native stream omitted stdout");
                    let middleware = client
                        .middleware("input".into())
                        .await
                        .expect("native invocation through middleware");
                    vec![
                        format!("success:{}:{}:{}", success.value, success.count, success.agent_authorized),
                        format!("error:{error:?}"),
                        format!("stream:{}:{}", String::from_utf8(stream_stdout).unwrap(), stream_result.count),
                        format!("middleware:{middleware}"),
                    ]
                }
            }

        "#},
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("unauthorized/src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::{agent_definition, agent_implementation};
            use native_conformance_tool_guest_client::NativeConformanceClient;

            #[agent_definition(serial = true)]
            pub trait UnauthorizedNativeConsumer {
                fn new(name: String) -> Self;
                async fn denied(&self) -> String;
            }

            struct UnauthorizedNativeConsumerImpl;

            #[agent_implementation]
            impl UnauthorizedNativeConsumer for UnauthorizedNativeConsumerImpl {
                fn new(_name: String) -> Self { Self }

                async fn denied(&self) -> String {
                    NativeConformanceClient::new()
                        .structured("denied".into(), 0)
                        .await
                        .expect_err("agent without a tool grant must be rejected")
                        .to_string()
                }
            }
        "#},
    )
    .unwrap();

    let cargo_path = ctx.cwd_path_join("consumer/Cargo.toml");
    let cargo = fs::read_to_string(&cargo_path).unwrap();
    fs::write_str(
        &cargo_path,
        cargo.replace(
            "[dependencies]",
            "[dependencies]\nnative-conformance-tool-guest-client = { path = \"../golem-temp/bridge-sdk/rust/internal/native-conformance-tool-guest-client\" }",
        ),
    )
    .unwrap();
    let unauthorized_cargo_path = ctx.cwd_path_join("unauthorized/Cargo.toml");
    let unauthorized_cargo = fs::read_to_string(&unauthorized_cargo_path).unwrap();
    fs::write_str(
        &unauthorized_cargo_path,
        unauthorized_cargo.replace(
            "[dependencies]",
            "[dependencies]\nnative-conformance-tool-guest-client = { path = \"../golem-temp/bridge-sdk/rust/internal/native-conformance-tool-guest-client\" }",
        ),
    )
    .unwrap();

    let build = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(build.success_or_dump());
    assert!(
        ctx.cwd_path_join(
            "golem-temp/bridge-sdk/rust/internal/native-conformance-tool-guest-client/Cargo.toml"
        )
        .is_file()
    );
    assert!(
        !ctx.cwd_path_join("provider").exists(),
        "ambient native client must not select a local provider component"
    );

    let deploy = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(deploy.success_or_dump());
    let invoke = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "NativeConsumer(\"rust\")",
            "exercise",
        ])
        .await;
    assert!(invoke.success_or_dump());
    for expected in [
        "success:alpha:7:true",
        "error:Tool(Rejected",
        "stream:first:payload|second:2",
        "middleware:leaf(middleware(input))",
    ] {
        assert!(
            invoke.stdout_contains(expected),
            "missing independent native conformance evidence: {expected}"
        );
    }
    let denied = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "UnauthorizedNativeConsumer(\"rust\")",
            "denied",
        ])
        .await;
    assert!(denied.success_or_dump());
    assert!(
        denied.stdout_contains("Access denied: tool invoke")
            && !denied.stdout_contains("permission target")
            && !denied.stdout_contains("Evidence { value: \"denied\""),
        "the unauthorized agent must return a tool permission denial without native fixture evidence"
    );

    let generated_path = ctx.cwd_path_join(
        "golem-temp/bridge-sdk/rust/internal/native-conformance-tool-guest-client/src/lib.rs",
    );
    let initial_generated = fs::read_to_string(&generated_path).unwrap();
    assert!(!initial_generated.contains("fn refreshed"));

    ctx.server_process.take().unwrap().kill().await.unwrap();
    ctx.startup_ports = None;
    ctx.add_env_var(
        golem_native_tool::conformance_fixture::TEST_FIXTURE_ENV,
        "2",
    );
    ctx.start_server().await;
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["tools"]["native-conformance"]["release"]["version"] = "2.0.0".into();
    fs::write_str(&manifest_path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::{agent_definition, agent_implementation};
            use native_conformance_tool_guest_client::NativeConformanceClient;

            #[agent_definition(serial = true)]
            pub trait NativeConsumer {
                fn new(name: String) -> Self;
                async fn refreshed(&self) -> u64;
            }

            struct NativeConsumerImpl;

            #[agent_implementation]
            impl NativeConsumer for NativeConsumerImpl {
                fn new(_name: String) -> Self { Self }

                async fn refreshed(&self) -> u64 {
                    NativeConformanceClient::new()
                        .refreshed()
                        .await
                        .expect("refreshed native contract")
                }
            }
        "#},
    )
    .unwrap();
    let refreshed_build = ctx
        .cli([flag::YES, cmd::BUILD, "native-client:consumer"])
        .await;
    assert!(refreshed_build.success_or_dump());
    let refreshed_generated = fs::read_to_string(&generated_path).unwrap();
    assert!(refreshed_generated.contains("fn refreshed"));
    assert_ne!(initial_generated, refreshed_generated);

    let refreshed_deploy = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(refreshed_deploy.success_or_dump());
    let refreshed_invoke = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "NativeConsumer(\"refresh\")",
            "refreshed",
        ])
        .await;
    assert!(refreshed_invoke.success_or_dump());
    assert!(refreshed_invoke.stdout_contains("2"));
}

/// Deploys a single component whose discovered metadata contains both an agent
/// type and a tool definition. Runtime tool discovery and invocation are
/// intentionally outside this test's scope.
#[test]
#[timeout("15 minutes")]
async fn test_mixed_agent_and_tool_component_deployment_e2e() {
    let mut ctx = TestContext::new();
    let app_name = "mixed-agent-tool-deployment";

    ctx.start_server().await;

    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "mixed-agent-tool-deployment:provider",
        ])
        .await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: mixed-agent-tool-deployment

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              mixed-agent-tool-deployment:provider:
                dir: .
                templates: rust

            agents:
              MixedAgent: {{}}

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
              echo: {{}}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc! { r#"
            use golem_rust::{
                agent_definition, agent_implementation, tool_definition, tool_implementation,
            };

            #[agent_definition(serial = true)]
            pub trait MixedAgent {
                fn new(name: String) -> Self;
                fn name(&self) -> String;
            }

            struct MixedAgentImpl {
                name: String,
            }

            #[agent_implementation]
            impl MixedAgent for MixedAgentImpl {
                fn new(name: String) -> Self {
                    Self { name }
                }

                fn name(&self) -> String {
                    self.name.clone()
                }
            }

            #[tool_definition(version = "1.0.0")]
            pub trait Echo {
                fn echo(&self, message: String) -> String;
            }

            struct EchoImpl;

            #[tool_implementation]
            impl Echo for EchoImpl {
                fn echo(&self, message: String) -> String {
                    format!("echo:{message}")
                }
            }
        "# },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
}

/// Starts the server and deploys a component with the tool `raw-output`. Its commands `emit`
/// and `flood` write to the raw stdout of the tool, and `flood-diagnostics` writes to its raw
/// stderr. The two flood commands write more than a pipe holds.
async fn deploy_raw_output_tool(ctx: &mut TestContext) {
    let app_name = "tool-raw-stdout";
    ctx.start_server().await;
    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust",
            flag::COMPONENT_NAME,
            "tool-raw-stdout:provider",
        ])
        .await;
    assert!(outputs.success_or_dump());

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: tool-raw-stdout

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              tool-raw-stdout:provider:
                dir: .
                templates: rust
                tools: [raw-output]

            agents:
              RawHost: {{}}

            tools:
              raw-output: {{}}
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        indoc! { r#"
            use golem_rust::agentic::{InputStream, OutputStream};
            use golem_rust::tool::ProcessExitStatus;
            use golem_rust::{agent_definition, agent_implementation, tool_definition, tool_implementation};

            #[agent_definition(serial = true)]
            pub trait RawHost {
                fn new(name: String) -> Self;
                fn name(&self) -> String;
                fn hold(&self, seconds: u32);
            }

            struct RawHostImpl { name: String }

            #[agent_implementation]
            impl RawHost for RawHostImpl {
                fn new(name: String) -> Self { Self { name } }
                fn name(&self) -> String { self.name.clone() }
                fn hold(&self, seconds: u32) {
                    std::thread::sleep(std::time::Duration::from_secs(seconds as u64));
                }
            }

            #[tool_definition(version = "1.0.0")]
            pub trait RawOutput {
                async fn emit(&self, stdout: OutputStream);
                async fn copy(&self, stdin: InputStream, stdout: OutputStream) -> u32;
                #[arg(diagnostics, channel = "stderr")]
                async fn both(&self, stdout: OutputStream, diagnostics: OutputStream) -> String;
                #[arg(diagnostics, channel = "stderr")]
                async fn fail_after_output(&self, stdout: OutputStream, diagnostics: OutputStream);
                async fn fail_after_stdout(&self, stdout: OutputStream);
                #[arg(diagnostics, channel = "stderr")]
                async fn optional_outputs(&self, stdout: Option<OutputStream>, diagnostics: Option<OutputStream>) -> String;
                async fn optional_input(&self, stdin: Option<InputStream>) -> String;
                #[arg(diagnostics, channel = "stderr")]
                async fn diagnostics(&self, diagnostics: OutputStream) -> String;
                fn status(&self, code: u8) -> ProcessExitStatus;
                fn repeat(&self, text: String, count: u32) -> String;
                fn length(&self, text: String) -> u32;
                fn pause(&self, seconds: u32) -> String;
                fn fail(&self) -> String;
                async fn flood(&self, stdout: OutputStream);
                #[arg(diagnostics, channel = "stderr")]
                async fn flood_diagnostics(&self, diagnostics: OutputStream);
            }

            struct RawOutputImpl;

            #[tool_implementation]
            impl RawOutput for RawOutputImpl {
                async fn emit(&self, mut stdout: OutputStream) {
                    stdout.write(vec![0, 0xff, b'R', b'A', b'W']).await.unwrap();
                }

                async fn copy(&self, mut stdin: InputStream, mut stdout: OutputStream) -> u32 {
                    let mut count = 0;
                    while let Some(chunk) = stdin.next().await {
                        let chunk = chunk.unwrap();
                        count += chunk.len() as u32;
                        stdout.write(chunk).await.unwrap();
                    }
                    count
                }

                async fn both(&self, mut stdout: OutputStream, mut diagnostics: OutputStream) -> String {
                    stdout.write(b"out".to_vec()).await.unwrap();
                    diagnostics.write(b"err".to_vec()).await.unwrap();
                    "must-not-be-printed".into()
                }

                async fn fail_after_output(&self, mut stdout: OutputStream, mut diagnostics: OutputStream) {
                    stdout.write(b"before-failure-out".to_vec()).await.unwrap();
                    diagnostics.write(b"before-failure-err".to_vec()).await.unwrap();
                    panic!("failure after raw output");
                }

                async fn fail_after_stdout(&self, mut stdout: OutputStream) {
                    stdout.write(b"before-failure-out".to_vec()).await.unwrap();
                    panic!("failure after raw stdout");
                }

                async fn optional_outputs(&self, stdout: Option<OutputStream>, diagnostics: Option<OutputStream>) -> String {
                    let result = format!("optional-outputs:{}:{}", stdout.is_some(), diagnostics.is_some());
                    if let Some(mut stdout) = stdout {
                        stdout.write(b"raw-out".to_vec()).await.unwrap();
                    }
                    if let Some(mut diagnostics) = diagnostics {
                        diagnostics.write(b"raw-err".to_vec()).await.unwrap();
                    }
                    result
                }

                async fn optional_input(&self, stdin: Option<InputStream>) -> String {
                    if stdin.is_some() { "attached-input" } else { "unattached-input" }.into()
                }

                async fn diagnostics(&self, mut diagnostics: OutputStream) -> String {
                    diagnostics.write(b"diagnostic".to_vec()).await.unwrap();
                    "typed-result".into()
                }

                fn status(&self, code: u8) -> ProcessExitStatus {
                    ProcessExitStatus { exit_code: code }
                }

                fn repeat(&self, text: String, count: u32) -> String {
                    text.repeat(count as usize)
                }

                fn length(&self, text: String) -> u32 {
                    text.len() as u32
                }

                fn pause(&self, seconds: u32) -> String {
                    std::thread::sleep(std::time::Duration::from_secs(seconds as u64));
                    "resumed-original-invocation".into()
                }

                fn fail(&self) -> String {
                    panic!("scalar tool failure");
                }

                async fn flood(&self, mut stdout: OutputStream) {
                    write_more_than_a_pipe_holds(&mut stdout).await;
                }

                async fn flood_diagnostics(&self, mut diagnostics: OutputStream) {
                    write_more_than_a_pipe_holds(&mut diagnostics).await;
                }
            }

            async fn write_more_than_a_pipe_holds(stream: &mut OutputStream) {
                for _ in 0..64 {
                    if stream.write(vec![b'x'; 65536]).await.is_err() {
                        break;
                    }
                }
            }
        "# },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
}

#[test]
#[timeout("10 minutes")]
async fn remotely_cancelled_pending_tool_exits_130() {
    let mut ctx = TestContext::new();
    deploy_raw_output_tool(&mut ctx).await;
    let actor = r#"RawHost("remote-cancel")"#;
    let created = ctx.cli(["actor", "invoke", actor, "name"]).await;
    assert!(created.success_or_dump());
    let held = ctx
        .cli(["actor", "invoke", actor, "hold", "60", "--trigger"])
        .await;
    assert!(held.success_or_dump());
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    let waited = ctx.cli([
        "tool",
        "invoke",
        "--actor",
        actor,
        "raw-output",
        "length",
        "cancel-me",
    ]);
    let cancel = async {
        loop {
            let listed = ctx
                .cli([
                    "--format",
                    "json",
                    "invocation",
                    "list",
                    "--agent",
                    actor,
                    "--kind",
                    "tool",
                ])
                .await;
            assert!(listed.success_or_dump());
            let page = listed.stdout_json::<serde_json::Value>().pop().unwrap();
            if let Some(pending) = page["invocations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|invocation| invocation["state"] == "pending")
            {
                let id = pending["invocationId"].as_str().unwrap().to_string();
                let cancelled = ctx.cli(["invocation", "cancel", &id]).await;
                assert!(cancelled.success_or_dump());
                return id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no pending hosted tool: {page}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let (output, id) = tokio::join!(waited, cancel);
    let lookup = ctx
        .cli(["--format", "json", "invocation", "get", &id])
        .await;
    assert_eq!(lookup.exit_code(), Some(130));
    let found = lookup.stdout_json::<serde_json::Value>().pop().unwrap();
    assert_eq!(found["summary"]["state"], "cancelled");
    assert_eq!(output.exit_code(), Some(130), "{}", output.stderr_text());

    let failed = ctx.cli(["tool", "invoke", "raw-output", "fail"]).await;
    assert_eq!(failed.exit_code(), Some(1));
}

#[test]
#[timeout("30s")]
async fn tool_login_link_is_visible_before_oauth_completes() {
    let ctx = TestContext::new();
    let acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
        .into_acceptor()
        .await
        .unwrap();
    let port = acceptor.local_addr()[0].as_socket_addr().unwrap().port();
    let polls = Arc::new(AtomicUsize::new(0));
    let handler = poem::endpoint::make({
        let polls = polls.clone();
        move |request: poem::Request| {
            let polls = polls.clone();
            async move {
                match request.uri().path() {
                    "/healthcheck" | "/version" => poem::Response::builder()
                        .content_type("application/json")
                        .body(serde_json::json!({"version":"1.6.0", "serverId":"https://id.example/golem"}).to_string()),
                    "/v1/login/oauth2/web/authorize" => poem::Response::builder()
                        .content_type("application/json")
                        .body(serde_json::json!({"url":"https://login.example.test/visible-before-completion", "state": Uuid::new_v4()}).to_string()),
                    "/v1/login/oauth2/web/poll" => {
                        polls.fetch_add(1, Ordering::SeqCst);
                        poem::Response::builder().status(poem::http::StatusCode::ACCEPTED)
                            .content_type("application/json").body("{}")
                    }
                    _ => poem::Response::builder().status(poem::http::StatusCode::NOT_FOUND).finish(),
                }
            }
        }
    });
    let mut server = tokio::task::JoinSet::new();
    server.spawn(poem::Server::new_with_acceptor(acceptor).run(handler));
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
        manifestVersion: {manifest}
        app: login-prompt
        environments:
          local:
            server:
              url: http://127.0.0.1:{port}
              auth:
                oauth2: true
    "#, manifest = versions::sdk::MANIFEST },
    )
    .unwrap();
    let mut child = tokio::process::Command::new(&ctx.golem_cli_path)
        .args([
            "--config-dir",
            ctx.config_dir.path().to_str().unwrap(),
            "tool",
            "invoke",
            "raw-output",
            "length",
            "abc",
        ])
        .envs(&ctx.env)
        .current_dir(ctx.cwd_path_join(""))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = stderr
                .next_line()
                .await
                .unwrap()
                .expect("login ended before showing its URL");
            if line.contains("https://login.example.test/visible-before-completion") {
                break;
            }
        }
        while polls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("login URL must appear while OAuth remains pending");
    assert!(
        child.try_wait().unwrap().is_none(),
        "OAuth must still be pending"
    );
    child.start_kill().unwrap();
    child.wait().await.unwrap();
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .await
        .unwrap();
    assert!(stdout.is_empty(), "login must not write to tool stdout");
}

#[test]
#[timeout("10 minutes")]
async fn standalone_invocation_management_interrupts_resumes_and_reads_the_same_execution() {
    use serde_json::Value;
    let mut ctx = TestContext::new();
    deploy_raw_output_tool(&mut ctx).await;
    let output = ctx
        .cli([
            "--format",
            "json",
            "tool",
            "invoke",
            "--trigger",
            "raw-output",
            "pause",
            "30",
        ])
        .await;
    assert!(output.success_or_dump());
    let receipt = output.stdout_json::<Value>().pop().unwrap();
    let id = receipt["response"]["invocationId"].as_str().unwrap();
    let read = async || {
        let output = ctx.cli(["--format", "json", "invocation", "get", id]).await;
        assert!(output.success_or_dump());
        output.stdout_json::<Value>().pop().unwrap()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let invocation = read().await;
        if matches!(
            invocation["summary"]["state"].as_str(),
            Some("running" | "waiting")
        ) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{invocation:#}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for (action, expected_state) in [("interrupt", "interrupted"), ("resume", "completed")] {
        let output = ctx
            .cli(["--format", "json", "invocation", action, id])
            .await;
        assert!(output.success_or_dump());
        let acknowledgement = output.stdout_json::<Value>().pop().unwrap();
        assert_eq!(acknowledgement["$type"], "invocation.control");
        assert_eq!(acknowledgement["invocationId"], id);
        assert_eq!(acknowledgement["action"], action);
        loop {
            let invocation = read().await;
            assert_eq!(invocation["summary"]["invocationId"], id);
            if invocation["summary"]["state"] == expected_state {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{invocation:#}");
            assert_ne!(invocation["summary"]["state"], "failed", "{invocation:#}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let completed = read().await;
    assert!(
        completed["result"]
            .to_string()
            .contains("resumed-original-invocation")
    );
    let mut cursor = None::<String>;
    let mut started = 0;
    let mut finished = 0;
    loop {
        let mut args = vec![
            "--format",
            "json",
            "invocation",
            "oplog",
            id,
            "--count",
            "100",
            "--show-claims",
        ];
        if let Some(cursor) = &cursor {
            args.extend(["--cursor", cursor]);
        }
        let output = ctx.cli(args).await;
        assert!(output.success_or_dump());
        let page = output.stdout_json::<Value>().pop().unwrap();
        assert_eq!(page["$type"], "agent.oplog-page");
        for entry in page["entries"].as_array().unwrap() {
            let entry: AgentOplogEntryView = serde_json::from_value(entry.clone()).unwrap();
            match entry.entry {
                AgentOplogEntryContent::Full(PublicOplogEntry::AgentInvocationStarted(_)) => {
                    started += 1
                }
                AgentOplogEntryContent::Full(PublicOplogEntry::AgentInvocationFinished(_)) => {
                    finished += 1
                }
                _ => {}
            }
        }
        cursor = page["cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
    }
    assert_eq!(
        (started, finished),
        (1, 1),
        "resume must not submit another invocation"
    );
    assert_eq!(read().await, completed);
}

#[test]
#[timeout("15 minutes")]
async fn tool_invoke_stdout_contains_only_raw_bytes() {
    let mut ctx = TestContext::new();

    let failed = ctx
        .cli_with_input([cmd::TOOL, cmd::INVOKE, "raw-output", "emit"], &[])
        .await;
    assert!(!failed.success());
    assert!(failed.stdout().is_empty());
    assert!(
        !failed.stderr.is_empty(),
        "failure diagnostics must reach stderr"
    );

    let failed = ctx
        .cli_with_input(
            [
                "--local",
                "--environment",
                "missing",
                cmd::TOOL,
                cmd::INVOKE,
                "raw-output",
                "emit",
            ],
            &[],
        )
        .await;
    assert_eq!(failed.exit_code(), Some(1));
    assert!(failed.stdout().is_empty());
    assert!(failed.stderr_text().contains("Cannot use short"));

    deploy_raw_output_tool(&mut ctx).await;

    let failed = ctx
        .cli_with_input(
            [
                cmd::TOOL,
                cmd::INVOKE,
                "raw-output",
                "status",
                "not-a-number",
            ],
            &[],
        )
        .await;
    assert_eq!(failed.exit_code(), Some(1));
    assert!(failed.stdout().is_empty());
    assert!(!failed.stderr.is_empty());

    let help = ctx
        .cli_with_input(
            [cmd::TOOL, cmd::INVOKE, "raw-output", "repeat", "--help"],
            &[],
        )
        .await;
    assert!(help.success(), "{}", String::from_utf8_lossy(&help.stderr));
    assert!(String::from_utf8_lossy(help.stdout()).contains("repeat"));
    let repeated = ctx
        .cli_with_input(
            [
                "--format",
                "json",
                cmd::TOOL,
                cmd::INVOKE,
                "--idempotency-key",
                "structured-cli-repeat",
                "raw-output",
                "repeat",
                "a b",
                "3",
            ],
            &[],
        )
        .await;
    assert!(
        repeated.success(),
        "{}",
        String::from_utf8_lossy(&repeated.stderr)
    );
    assert!(String::from_utf8_lossy(repeated.stdout()).contains("a ba ba b"));
    let document: serde_json::Value = serde_json::from_slice(repeated.stdout()).unwrap();
    let receipt = &document;
    assert_eq!(receipt["target"]["kind"], "standalone");
    let invocation_id = receipt["idempotencyKey"].as_str().unwrap();
    Uuid::parse_str(invocation_id).expect("the receipt contains the final invocation UUID");
    assert_ne!(invocation_id, "structured-cli-repeat");
    let public_id = receipt["invocationId"]
        .as_str()
        .expect("session receipt invocation ID");
    assert_eq!(public_id, format!("tool:raw-output.{invocation_id}"));
    let direct = ctx.cli(["invocation", "get", public_id]).await;
    assert!(direct.success_or_dump());

    let triggered = ctx
        .cli([
            "--format",
            "json",
            cmd::TOOL,
            cmd::INVOKE,
            "--trigger",
            "raw-output",
            "repeat",
            "triggered",
            "2",
        ])
        .await;
    assert!(triggered.success_or_dump());
    let trigger_receipt = triggered.stdout_json::<serde_json::Value>().pop().unwrap();
    let trigger_id = trigger_receipt["response"]["invocationId"]
        .as_str()
        .unwrap();
    assert_eq!(
        trigger_id,
        format!(
            "tool:raw-output.{}",
            trigger_receipt["response"]["idempotencyKey"]
                .as_str()
                .unwrap()
        )
    );
    assert!(
        ctx.cli(["invocation", "get", trigger_id])
            .await
            .success_or_dump()
    );

    let lookup = ctx
        .cli_with_input(
            [
                "--format",
                "json",
                "invocation",
                "get",
                "--tool",
                "raw-output",
                "--idempotency-key",
                "structured-cli-repeat",
                "--command",
                "repeat",
            ],
            &[],
        )
        .await;
    assert!(
        lookup.success(),
        "{}",
        String::from_utf8_lossy(&lookup.stderr)
    );
    assert!(String::from_utf8_lossy(lookup.stdout()).contains("a ba ba b"));
    let found: serde_json::Value = serde_json::from_slice(lookup.stdout()).unwrap();
    assert_eq!(
        found["summary"]["invocationId"],
        format!("tool:raw-output.{invocation_id}")
    );
    let second = ctx
        .cli([
            flag::YES,
            cmd::TOOL,
            cmd::INVOKE,
            "--idempotency-key",
            "structured-cli-repeat",
            "raw-output",
            "length",
            "abcdef",
        ])
        .await;
    assert!(second.success_or_dump());
    assert_eq!(second.stdout_text(), "6");
    let lookup = ctx
        .cli([
            "--format",
            "json",
            "invocation",
            "get",
            "--tool",
            "raw-output",
            "--idempotency-key",
            "structured-cli-repeat",
        ])
        .await;
    assert!(lookup.success_or_dump());
    let found = lookup.stdout_json::<serde_json::Value>().pop().unwrap();
    let matches = found["invocations"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    let operations = matches
        .iter()
        .map(|item| item["summary"]["operation"].as_str().unwrap())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        operations,
        std::collections::HashSet::from(["tool:raw-output/repeat", "tool:raw-output/length"])
    );
    let removed = ctx
        .cli([cmd::TOOL, cmd::INVOKE, "--lookup", "raw-output"])
        .await;
    assert!(!removed.success());
    assert!(
        removed
            .stderr_text()
            .contains("unexpected argument '--lookup'"),
        "{}",
        removed.stderr_text()
    );

    let output = ctx
        .cli_with_input([cmd::TOOL, cmd::INVOKE, "raw-output", "emit"], &[])
        .await;
    assert!(
        output.success(),
        "tool invocation failed with code {:?}: {}",
        output.exit_code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout(), &[0, 0xff, b'R', b'A', b'W']);
    assert!(output.stderr.is_empty(), "a void result has no text report");

    let piped = ctx
        .cli_with_input(
            [cmd::TOOL, cmd::INVOKE, "raw-output", "copy"],
            &[0, 255, b'p', b'i', b'p', b'e'],
        )
        .await;
    assert!(piped.success(), "{}", piped.stderr_text());
    assert_eq!(piped.stdout(), &[0, 255, b'p', b'i', b'p', b'e']);
    assert_eq!(piped.stderr_text(), "6\n");

    let both = ctx
        .cli_with_input([cmd::TOOL, cmd::INVOKE, "raw-output", "both"], b"ignored")
        .await;
    assert!(both.success(), "{}", both.stderr_text());
    assert_eq!(both.stdout(), b"out");
    assert_eq!(both.stderr, b"err");

    let failed = ctx
        .cli_with_input(
            [cmd::TOOL, cmd::INVOKE, "raw-output", "fail-after-output"],
            &[],
        )
        .await;
    assert_eq!(failed.exit_code(), Some(1));
    assert_eq!(failed.stdout(), b"before-failure-out");
    assert_eq!(failed.stderr, b"before-failure-err");

    let failed = ctx
        .cli_with_input(
            [cmd::TOOL, cmd::INVOKE, "raw-output", "fail-after-stdout"],
            &[],
        )
        .await;
    assert_eq!(failed.exit_code(), Some(1));
    assert_eq!(failed.stdout(), b"before-failure-out");
    assert!(
        !failed.stderr.is_empty(),
        "the unclaimed stderr must show the failure"
    );

    let diagnostics = ctx
        .cli_with_input(
            [cmd::TOOL, cmd::INVOKE, "raw-output", "diagnostics"],
            b"ignored",
        )
        .await;
    assert!(diagnostics.success(), "{}", diagnostics.stderr_text());
    assert_eq!(diagnostics.stderr, b"diagnostic");
    assert_eq!(diagnostics.stdout_text(), "\"typed-result\"\n");

    for code in [0, 7, 130] {
        let status = ctx
            .cli_with_input(
                [
                    cmd::TOOL,
                    cmd::INVOKE,
                    "raw-output",
                    "status",
                    &code.to_string(),
                ],
                &[],
            )
            .await;
        assert_eq!(status.exit_code(), Some(code), "{}", status.stderr_text());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&status.stdout_text()).unwrap(),
            serde_json::json!({"exit_code": code})
        );
    }

    let client = super::mcp_serve::mcp_client(&ctx, &[]).await;
    for (command, expected) in [
        ("optional-outputs", "optional-outputs:false:false"),
        ("optional-input", "unattached-input"),
    ] {
        let result = super::mcp_serve::call(
            &client,
            "tool_invoke",
            serde_json::json!({"tool_args": ["raw-output", command]}),
        )
        .await;
        let document = super::mcp_serve::structured(&result);
        assert_eq!(document["$type"], "tool.invoke");
        assert_eq!(document["response"]["result"]["type"], "Success");
        assert!(document.to_string().contains(expected), "{document}");
    }
    let refused = super::mcp_serve::call(
        &client,
        "tool_invoke",
        serde_json::json!({"tool_args": ["raw-output", "both"]}),
    )
    .await;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    assert!(
        serde_json::to_string(&refused)
            .unwrap()
            .contains("declaration")
    );
    let failure: serde_json::Value =
        serde_json::from_str(&refused.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(failure["error"], "command-failed");
    assert_eq!(failure["payload"]["output"][0]["$type"], "tool.invoke");

    // The provider outlasts the REST inline-result window. MCP must poll the
    // accepted invocation instead of returning an empty receipt or submitting again.
    let slow = super::mcp_serve::call(
        &client,
        "tool_invoke",
        serde_json::json!({"tool_args": ["raw-output", "pause", "3"]}),
    )
    .await;
    let document = super::mcp_serve::structured(&slow);
    assert_eq!(document["$type"], "tool.invoke");
    assert_eq!(document["response"]["result"]["type"], "Success");
    assert!(document.to_string().contains("resumed-original-invocation"));
    let id = document["response"]["invocationId"].as_str().unwrap();
    let lookup = ctx.cli(["--format", "json", "invocation", "get", id]).await;
    assert!(lookup.success_or_dump());
    let found = lookup.stdout_json::<serde_json::Value>().pop().unwrap();
    assert_eq!(found["summary"]["invocationId"], id);
    assert!(found.to_string().contains("resumed-original-invocation"));

    let failed = super::mcp_serve::call(
        &client,
        "tool_invoke",
        serde_json::json!({"tool_args": ["raw-output", "fail"]}),
    )
    .await;
    assert_eq!(failed.is_error, Some(true));
    let failure: serde_json::Value =
        serde_json::from_str(&failed.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(failure["error"], "command-failed");
    assert_eq!(failure["payload"]["output"][0]["$type"], "tool.invoke");
    assert!(failure["payload"]["output"].to_string().contains("Failure"));

    let result = super::mcp_serve::call(
        &client,
        "tool_invoke",
        serde_json::json!({"tool_args": ["raw-output", "repeat", "protocol-alive", "2"]}),
    )
    .await;
    assert!(
        super::mcp_serve::structured(&result)
            .to_string()
            .contains("protocol-aliveprotocol-alive")
    );
    client.cancel().await.unwrap();
}

/// The reader of the raw stdout or the raw stderr of `tool invoke` takes the first bytes and
/// leaves while the tool goes on writing. The end of the process comes from the failed write of
/// the raw output.
#[test]
#[timeout("15 minutes")]
async fn a_reader_that_leaves_the_raw_output_of_tool_invoke_ends_the_command_with_the_exit_code_of_sigpipe()
 {
    let mut ctx = TestContext::new();
    deploy_raw_output_tool(&mut ctx).await;

    for (command, closed) in [
        ("flood", ClosedStream::Stdout),
        ("flood-diagnostics", ClosedStream::Stderr),
    ] {
        let output = tokio::time::timeout(
            Duration::from_secs(90),
            ctx.cli_closing_output(
                [cmd::TOOL, cmd::INVOKE, "raw-output", command],
                closed,
                CloseWhen::AfterBytes(16),
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("tool invoke {command} kept running after the reader had left"));
        let open_stream = match closed {
            ClosedStream::Stdout => output.stderr_text(),
            ClosedStream::Stderr => String::from_utf8_lossy(output.stdout()).into_owned(),
        };
        assert_eq!(
            output.exit_code(),
            Some(CLOSED_OUTPUT_EXIT),
            "tool invoke {command} after the reader left did not end with the exit code of SIGPIPE: {open_stream}"
        );
        assert!(!open_stream.contains("panicked"));
        assert!(!open_stream.contains("Broken pipe"));
    }
}

/// A Go component calling an agent in another component through the guest
/// client `golem build` generates for it. Asserts that the CLI generated the
/// client where the consumer's go.mod points, and that a call made through it
/// reaches the provider and comes back.
///
/// The consumer calls straight after deploying, while the larger Rust provider
/// may still be compiling. That call can outlast the executor's RPC idle
/// window, so this also covers a Go caller being suspended mid-call and resumed
/// with the result.
#[test]
#[tag(agents_guest_bridge)]
#[timeout("15 minutes")]
async fn test_go_agent_guest_bridge_e2e() {
    let mut ctx = TestContext::new();
    let app_name = "go-agent-bridge";

    ctx.start_server().await;
    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    for (template, component_name) in [
        ("rust", "go-agent-bridge:provider"),
        ("go", "go-agent-bridge:consumer"),
    ] {
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::NEW,
                ".",
                flag::TEMPLATE,
                template,
                flag::COMPONENT_NAME,
                component_name,
            ])
            .await;
        assert!(outputs.success_or_dump());
    }

    merge_into_manifest(
        &ctx.cwd_path_join("golem.yaml"),
        indoc! {r#"
            components:
              go-agent-bridge:consumer:
                dependencies:
                  agents:
                    - go-agent-bridge:provider/CounterAgent
            agents:
              CounterAgent:
                config:
                  step: 1
        "#},
    )
    .unwrap();

    // The provider's counter steps by a configured amount, which the consumer
    // overrides for one instance through the generated client's typed option.
    fs::write_str(
        ctx.cwd_path_join("provider/src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::agentic::Config;
            use golem_rust::{agent_definition, agent_implementation, endpoint, ConfigSchema};

            #[derive(ConfigSchema)]
            pub struct CounterConfig {
                pub step: u32,
            }

            #[agent_definition(serial = true, mount = "/counters/{name}")]
            pub trait CounterAgent {
                fn new(name: String, #[agent_config] config: Config<CounterConfig>) -> Self;

                #[endpoint(post = "/increment")]
                fn increment(&mut self) -> u32;
            }

            struct CounterImpl {
                count: u32,
                config: Config<CounterConfig>,
            }

            #[agent_implementation]
            impl CounterAgent for CounterImpl {
                fn new(_name: String, #[agent_config] config: Config<CounterConfig>) -> Self {
                    Self { count: 0, config }
                }

                fn increment(&mut self) -> u32 {
                    self.count += self.config.get().expect("counter config").step;
                    self.count
                }
            }
        "#},
    )
    .unwrap();

    // The Go template brings its own CounterAgent, which would collide with the
    // provider's; the consumer gets an agent of its own instead. The component
    // directory, and so the Go module path, is whatever `golem new` chose, so
    // it is read back rather than assumed.
    let consumer = ctx.cwd_path_join("consumer");
    let go_mod = consumer.join("go.mod");
    let module = fs::read_to_string(&go_mod)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("module ").map(|m| m.trim().to_string()))
        .expect("the consumer's go.mod names its module");
    fs::remove(consumer.join("agents/counter")).unwrap();
    fs::write_str(
        consumer.join("agents/consumer/consumer.go"),
        indoc! {r#"
            package consumer

            import "github.com/golemcloud/golem/sdks/go/golem"

            type ID struct{ Name string }

            type IncrementProviderIn struct{ ProviderName string }

            var Agent = golem.DefineAgent[ID](golem.Spec{Name: "CounterConsumerAgent"})

            var IncrementProvider = Agent.Method[IncrementProviderIn, string]("incrementProvider")
        "#},
    )
    .unwrap();
    fs::write_str(
        consumer.join("agents/consumer/impl/impl.go"),
        formatdoc! {r#"
            package impl

            import (
            	"fmt"

            	"{module}/agents/consumer"

            	provider "golem.local/bridge/counter-agent-guest-client"

            	"github.com/golemcloud/golem/sdks/go/golem"
            )

            type state struct{{}}

            var agent = consumer.Agent.Implement(func(consumer.ID) *state {{ return &state{{}} }})

            func init() {{
            	agent.Handle(consumer.IncrementProvider, func(ctx *golem.Context[state], in consumer.IncrementProviderIn) string {{
            		counter := golem.Must(provider.UpsertCounterAgent(provider.CounterAgentID{{Name: in.ProviderName}}))
            		stepped := golem.Must(provider.CreateCounterAgent(provider.CounterAgentID{{Name: in.ProviderName + "-stepped"}},
            			golem.Keyed(), provider.WithCounterAgentConfig(provider.CounterAgentConfig{{Step: golem.Some[uint32](5)}})))
            		return fmt.Sprintf("ok:%d:%d", golem.Must(counter.Increment(ctx)), golem.Must(stepped.Increment(ctx)))
            	}})
            }}
        "#},
    )
    .unwrap();
    let main_go = consumer.join("main.go");
    fs::write_str(
        &main_go,
        fs::read_to_string(&main_go).unwrap().replace(
            &format!("{module}/agents/counter/impl"),
            &format!("{module}/agents/consumer/impl"),
        ),
    )
    .unwrap();

    // As in every other SDK, the consumer names the generated client itself.
    fs::write_str(
        &go_mod,
        fs::read_to_string(&go_mod).unwrap()
            + indoc! {r#"

                require golem.local/bridge/counter-agent-guest-client v0.0.0

                replace golem.local/bridge/counter-agent-guest-client => ../golem-temp/bridge-sdk/go/internal/counter-agent-guest-client
            "#},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/go/internal/counter-agent-guest-client/client.go")
            .exists(),
        "golem build should generate the Go guest client where the consumer's go.mod points"
    );

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let consumer_name = Uuid::new_v4().to_string();
    let provider_name = Uuid::new_v4().to_string();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            &format!("CounterConsumerAgent(\"{consumer_name}\")"),
            "incrementProvider",
            &format!("\"{provider_name}\""),
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("ok:1:5"),
        "expected the Go consumer to return ok:1:5 through the generated guest client"
    );
}

#[test]
#[tag(agents_guest_bridge)]
#[timeout("15 minutes")]
async fn test_moonbit_tool_guest_bridge_e2e() {
    let mut ctx = TestContext::new();
    let app_name = "moonbit-tool-bridge";

    ctx.start_server().await;
    fs::create_dir_all(ctx.cwd_path_join(app_name)).unwrap();
    ctx.cd(app_name);

    for (template, component_name) in [
        ("rust", "moonbit-tool-bridge:provider"),
        ("moonbit", "moonbit-tool-bridge:consumer"),
    ] {
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::NEW,
                ".",
                flag::TEMPLATE,
                template,
                flag::COMPONENT_NAME,
                component_name,
            ])
            .await;
        assert!(outputs.success_or_dump());
    }

    fs::write_str(
        ctx.cwd_path_join("provider/src/counter_agent.rs"),
        indoc! {r#"
            use golem_rust::{tool_definition, tool_implementation};

            #[tool_definition(version = "1.0.0")]
            pub trait Echo {
                fn echo(&self, message: String) -> String;
            }

            struct EchoImpl;

            #[tool_implementation]
            impl Echo for EchoImpl {
                fn echo(&self, message: String) -> String {
                    format!("echo:{message}")
                }
            }
        "#},
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
            manifestVersion: {MANIFEST_VERSION}

            app: moonbit-tool-bridge

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              moonbit-tool-bridge:provider:
                dir: provider
                templates: rust
              moonbit-tool-bridge:consumer:
                dir: consumer
                templates: moonbit
                dependencies:
                  tools:
                    - moonbit-tool-bridge:provider/echo

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
              echo: {{}}

            agents:
              EchoConsumerAgent:
                tools: [echo]

            bridge:
              moonbit:
                internal:
                  tools:
                    - echo
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST},
    )
    .unwrap();

    super::add_moonbit_local_dependency(
        &ctx,
        "echo-tool-guest-client",
        "golem-temp/bridge-sdk/moonbit/internal/echo-tool-guest-client",
    );

    let consumer_pkg_path = ctx.cwd_path_join("consumer/moon.pkg");
    let consumer_pkg = fs::read_to_string(&consumer_pkg_path).unwrap();
    fs::write_str(
        &consumer_pkg_path,
        consumer_pkg.replace(
            "import {",
            "import {\n  \"echo-tool-guest-client/client\" @echoClient,\n  \"golemcloud/golem_sdk/tool\" @tool,",
        ),
    )
    .unwrap();
    fs::write_str(
        ctx.cwd_path_join("consumer/counter.mbt"),
        indoc! {r#"
            #derive.agent
            struct EchoConsumerAgent {
              name : String
            }

            fn EchoConsumerAgent::new(name : String) -> EchoConsumerAgent {
              { name, }
            }

            pub async fn EchoConsumerAgent::call_echo(self : Self, message : String) -> String {
              let client = @echoClient.EchoClient::new()
              let result = client.echo(message)
              client.drop()
              match result {
                Ok(value) => "ok:" + value
                Err(@tool.ToolError::Rpc(@tool.RpcError::RemoteInternal(message))) => message
                Err(_) => "unexpected tool error"
              }
            }
        "#},
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());
    assert!(
        ctx.cwd_path_join("golem-temp/bridge-sdk/moonbit/internal/echo-tool-guest-client/moon.mod")
            .exists()
    );
    let consumer_component =
        ctx.cwd_path_join("_build/wasm/debug/moonbit_tool_bridge_consumer.agent.wasm");
    let wit = std::process::Command::new("wasm-tools")
        .arg("component")
        .arg("wit")
        .arg(&consumer_component)
        .output()
        .expect("failed to inspect the MoonBit consumer component with wasm-tools");
    assert!(
        wit.status.success(),
        "wasm-tools component wit failed for {}:\nstdout:\n{}\nstderr:\n{}",
        consumer_component.display(),
        String::from_utf8_lossy(&wit.stdout),
        String::from_utf8_lossy(&wit.stderr)
    );
    let wit = String::from_utf8_lossy(&wit.stdout);
    assert!(
        wit.contains("golem:agent/invocation-context@2.0.0"),
        "{wit}"
    );
    assert!(wit.contains("golem:tool/host@0.1.0"), "{wit}");

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let consumer_name = Uuid::new_v4().to_string();
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            &format!("EchoConsumerAgent(\"{consumer_name}\")"),
            "call_echo",
            "\"hello\"",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains("ok:echo:hello"),
        "expected the MoonBit consumer to return the provider's echo result"
    );
}

#[test]
async fn test_ts_counter() {
    let mut ctx = TestContext::new();
    let app_name = "counter";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    // Test with CLI invoke
    {
        let uuid = Uuid::new_v4().to_string();
        let outputs = ctx
            .cli([
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                &format!("CounterAgent(\"{uuid}\")"),
                "increment",
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(!outputs.stdout_contains("error"));
        assert!(!outputs.stderr_contains("error"));
        assert!(outputs.stdout_contains_ordered(["Invocation result in TypeScript syntax:", "1"]));
    }

    // Test with TS REPL
    {
        let uuid = Uuid::new_v4().to_string();
        let outputs = ctx
            .cli([
                cmd::REPL,
                flag::LANGUAGE,
                "ts",
                flag::SCRIPT,
                &format!("CounterAgent.upsert(\"{uuid}\").increment()"),
            ])
            .await;
        assert!(outputs.success_or_dump());
        assert!(outputs.stdout_contains_ordered(vec!["Preparing TypeScript REPL", "1"]));
        assert!(outputs.stderr_contains_ordered(vec!["> awaiting Promise<number>"]));
        assert!(!outputs.stdout_contains("error"));
        assert!(!outputs.stderr_contains("error"));
    }

    assert_counter_repl_upsert_and_create(&ctx).await;
}

#[test]
async fn test_previous_invocation_failed_revert_workflow() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, "failed-revert", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd("failed-revert");

    fs::write_str(
        ctx.cwd_path_join("src/counter-agent.ts"),
        indoc! { r#"
            import { z } from 'zod';
            import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';
            import { trap } from 'golem:api/host@1.5.0';

            export const CounterAgent = defineAgent({
              name: 'CounterAgent',
              id: { name: z.string() },
              http: http.mount('/counters/{name}'),
              methods: {
                value: method({ input: {}, returns: z.number() }),
                increment: method({ input: {}, returns: z.number() }),
                fail: method({ input: {}, returns: z.number() }),
              },
            });

            export const CounterAgentImpl = CounterAgent.implement({
              init: () => ({ count: 0 }),
              methods: {
                value() {
                  return this.count;
                },
                increment() {
                  this.count += 1;
                  return this.count;
                },
                fail() {
                  console.error('intentional failure stderr');
                  trap('intentional invocation failure');
                  return this.count;
                },
              },
            });
        "# },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            "retry-policy",
            "create",
            "no-retries",
            "--priority",
            "100",
            "--predicate",
            "true",
            "--policy",
            "never",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let agent_id = r#"CounterAgent("quote ' and space")"#;
    let outputs = ctx
        .cli([cmd::AGENT, cmd::INVOKE, agent_id, "increment"])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("1"));

    let outputs = ctx.cli([cmd::AGENT, cmd::INVOKE, agent_id, "fail"]).await;
    assert!(!outputs.success());

    let outputs = ctx.cli([cmd::AGENT, "resume", agent_id]).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains("Previous Invocation Failed"));
    assert!(outputs.stderr_contains("agent revert"));

    let outputs = tokio::time::timeout(
        Duration::from_secs(30),
        ctx.cli([cmd::AGENT, "stream", agent_id]),
    )
    .await
    .expect("streaming a failed agent must return its fatal error instead of reconnecting");
    assert!(!outputs.success());
    assert!(outputs.stderr_contains("Previous Invocation Failed"));
    assert!(outputs.stderr_contains("agent revert"));

    let outputs = ctx.cli([cmd::AGENT, cmd::INVOKE, agent_id, "value"]).await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains_ordered([
        "To discard the failed invocation",
        "agent revert",
        "External side effects",
        "Previous Invocation Failed",
        "intentional failure stderr",
        "intentional invocation failure",
    ]));
    assert!(outputs.stderr_contains("--number-of-invocations 1"));
    assert!(!outputs.stderr_contains("agent revert --yes"));

    let outputs = ctx
        .cli([
            cmd::AGENT,
            "revert",
            agent_id,
            "--number-of-invocations",
            "1",
        ])
        .await;
    assert!(!outputs.success());

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "revert",
            agent_id,
            "--number-of-invocations",
            "1",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::AGENT, cmd::INVOKE, agent_id, "value"]).await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("1"));
}

/// The CLI shows the entry of each management control's effect with the profile's account as its
/// requester, in text and in JSON, and the oplog search finds the entries by that account.
#[test]
async fn test_control_records_name_the_requesting_account() {
    let mut ctx = TestContext::new();
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, "control-records", flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd("control-records");

    fs::write_str(
        ctx.cwd_path_join("src/counter-agent.ts"),
        indoc! { r#"
            import { z } from 'zod';
            import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';

            export const CounterAgent = defineAgent({
              name: 'CounterAgent',
              id: { name: z.string() },
              http: http.mount('/counters/{name}'),
              methods: {
                increment: method({ input: {}, returns: z.number() }),
                slow: method({ input: {}, returns: z.number() }),
              },
            });

            export const CounterAgentImpl = CounterAgent.implement({
              init: () => ({ count: 0 }),
              methods: {
                increment() {
                  this.count += 1;
                  return this.count;
                },
                async slow() {
                  await new Promise<void>((resolve) => setTimeout(resolve, 120_000));
                  return this.count;
                },
              },
            });
        "# },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let agent = r#"CounterAgent("controls")"#;
    for _ in 0..2 {
        let outputs = ctx
            .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent, "increment"])
            .await;
        assert!(outputs.success_or_dump());
    }
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            "revert",
            agent,
            "--number-of-invocations",
            "1",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let wait_for_call = || async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let status = get_update_await_metadata(&ctx, agent).await.status;
                if status == "Running" || status == "Suspended" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the slow invocation must run before it is controlled");
    };
    let outputs = ctx.cli([flag::YES, cmd::AGENT, "resume", agent]).await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            agent,
            "slow",
            "--trigger",
        ])
        .await;
    assert!(outputs.success_or_dump());
    wait_for_call().await;
    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, "simulate-crash", agent])
        .await;
    assert!(outputs.success_or_dump());

    // JSON: one entry with a requester per control, each requested by the profile's account in
    // both roles.
    let outputs = ctx
        .cli([cmd::AGENT, "oplog", agent, flag::FORMAT, "json"])
        .await;
    assert!(outputs.success_or_dump());
    let entries = outputs.stdout_json::<serde_json::Value>();
    let records = entries
        .iter()
        .filter(|entry| !entry["entry"]["requester"].is_null())
        .collect::<Vec<_>>();
    let types = records
        .iter()
        .map(|entry| entry["entry"]["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        ["Revert", "ResumeRequested", "SimulatedCrash"],
        "{entries:#?}"
    );
    let requester = &records[0]["entry"]["requester"];
    assert_eq!(requester["original"]["kind"], "account", "{requester}");
    assert_eq!(requester["original"], requester["immediate"]);
    for record in &records {
        assert_eq!(&record["entry"]["requester"], requester, "{record}");
    }
    let account_id = requester["original"]["accountId"]
        .as_str()
        .expect("an account requester names its account")
        .to_string();

    // Text: every record shows its requester under "requested by:".
    let outputs = ctx.cli([cmd::AGENT, "oplog", agent]).await;
    assert!(outputs.success_or_dump());
    let text = outputs.stdout_text();
    let lines = text.lines().collect::<Vec<_>>();
    let requested = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim() == "requested by:")
        .map(|(index, _)| lines[index + 1].trim())
        .collect::<Vec<_>>();
    assert_eq!(requested.len(), 3, "{text}");
    assert!(
        requested
            .iter()
            .all(|line| line.starts_with("original caller:   account")),
        "{text}"
    );

    // The search by the requesting account finds exactly the records.
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            agent,
            "--query",
            &format!("requester.original:{account_id}"),
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let found = outputs
        .stdout_json::<serde_json::Value>()
        .into_iter()
        .map(|entry| entry["index"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        records
            .iter()
            .map(|entry| entry["index"].clone())
            .collect::<Vec<_>>()
    );
}

#[test]
async fn test_long_agent_key_rejected_in_invoke_repl_and_rpc() {
    let mut ctx = TestContext::new();
    let app_name = "long-agent-key-rejected";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let component_manifest_path = ctx.cwd_path_join("golem.yaml");
    let component_source_code_main_file = ctx.cwd_path_join("src/main.ts");

    fs::write_str(
        &component_manifest_path,
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: long-agent-key-rejected

            environments:
              local:
                server: local
              cloud:
                server: cloud

            components:
              long-agent-key-rejected:ts-main:
                templates: ts
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    fs::write_str(
        &component_source_code_main_file,
        indoc! { r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            export const TargetAgent = defineAgent({
              name: 'TargetAgent',
              id: { id: z.string() },
              methods: {
                ping: method({ input: {}, returns: z.string() }),
              },
            });

            export const TargetAgentImpl = TargetAgent.implement({
              init: ({ id }) => ({ id: id.id }),
              methods: {
                ping() {
                  return `pong:${this.id}`;
                },
              },
            });

            export const CallerAgent = defineAgent({
              name: 'CallerAgent',
              id: { id: z.string() },
              methods: {
                callTarget: method({ input: { targetId: z.string() }, returns: z.string() }),
              },
            });

            export const CallerAgentImpl = CallerAgent.implement({
              init: ({ id }) => ({ id: id.id }),
              methods: {
                async callTarget({ targetId }) {
                  return await (await TargetAgent.client.upsert({ id: targetId })).ping();
                },
              },
            });
        "# },
    )
    .unwrap();

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let long_id = "x".repeat(5000);
    let target_agent = format!("TargetAgent(\"{long_id}\")");

    let outputs = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, &target_agent, "ping"])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains("Agent key is too long"));

    let outputs = ctx
        .cli([
            cmd::REPL,
            flag::LANGUAGE,
            "ts",
            flag::SCRIPT,
            &format!("TargetAgent.upsert(\"{long_id}\").ping()"),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains("Agent key is too long"));

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "CallerAgent(\"ok\")",
            "callTarget",
            &format!("\"{long_id}\""),
        ])
        .await;
    assert!(!outputs.success());
    assert!(outputs.stderr_contains("Invocation Failed (invocation-failed)"));
}

// Invocations on code-first typescript agents, with complex types / functions.
// Each function call is executed via RPC, and at every stage, mostly return type is same as input type.
// Early in the code-first release, some of these cases failed at the Golem execution stage
// (post type extraction). This test ensures such issues are caught automatically
// and act as a regression-test.
//
#[test]
async fn test_ts_code_first_with_rpc_and_all_types() {
    let mut ctx = TestContext::new();

    let app_name = "ts-code-first";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;

    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    assert!(outputs.success_or_dump());

    let component_manifest_path = ctx.cwd_path_join("golem.yaml");

    let component_source_code_main_file = ctx.cwd_path_join("src/main.ts");

    let component_source_code_model_file = ctx.cwd_path_join("src/model.ts");

    fs::write_str(
        &component_manifest_path,
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: ts-code-first

            environments:
              local:
                server: local
              cloud:
                server: cloud

            components:
              ts-code-first:ts-main:
                templates: ts

            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed

            # We also test that we can generate the bridge SDKs during the build process
            bridge:
              ts:
                external:
                  agents: "*"
              rust:
                external:
                  agents: "*"
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    fs::copy(
        ctx.test_data_path_join("ts-code-first-snippets/main.ts"),
        &component_source_code_main_file,
    )
    .unwrap();

    fs::copy(
        ctx.test_data_path_join("ts-code-first-snippets/model.ts"),
        &component_source_code_model_file,
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    check_agent_types_golden_file(ctx.cwd_path(), GuestLanguage::TypeScript).unwrap();

    async fn run_and_assert(ctx: &TestContext, func: &str, args: &[&str]) {
        let uuid = Uuid::new_v4().to_string();

        let agent_constructor = format!("FooAgent(\"{uuid}\")");

        let mut cmd = vec![flag::YES, cmd::AGENT, cmd::INVOKE, &agent_constructor, func];
        cmd.extend_from_slice(args);

        let outputs = ctx.cli(cmd).await;
        assert!(outputs.success_or_dump(), "function {func} failed");
    }

    // fun with void return
    run_and_assert(&ctx, "funVoidReturn", &["\"sample\""]).await;

    // fun without return type
    run_and_assert(&ctx, "funNoReturn", &["\"sample\""]).await;

    // function optional (that has null, defined as union)
    run_and_assert(
        &ctx,
        "funOptional",
        &[
            r#"{tag: "text", value: "foo"}"#,
            r#"{a: "foo"}"#,
            r#"{a: {tag: "text", value: "foo"}}"#,
            r#"{a: {tag: "text", value: "foo"}}"#,
            r#"{a: "foo"}"#,
            r#""foo""#,
            r#"{tag: "text", value: "foo"}"#,
        ],
    )
    .await;

    run_and_assert(&ctx, "funOptionalQMark", &[r#""x""#, "null", r#""y""#]).await;

    // function with a simple object
    run_and_assert(&ctx, "funObjectType", &[r#"{a: "foo", b: 42, c: true}"#]).await;

    // recursive type (a tree referencing itself) — proves recursion is supported end-to-end
    // over the real REST path (D5)
    run_and_assert(
        &ctx,
        "funRecursive",
        &[
            r#"{label: "root", children: [{label: "a", children: []}, {label: "b", children: [{label: "c", children: []}]}]}"#,
        ],
    )
    .await;

    // function with a very complex object
    let argument = r#"
      {a: "foo", b: 42, c: true, d: {a: "foo", b: 42, c: true}, e: {tag: "text", value: "foo"}, f: ["foo", "foo", "foo"], g: [{a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}], h: ["foo", 42, true], i: ["foo", 42, {a: "foo", b: 42, c: true}], j: {"foo" => 42, "foo" => 42, "foo" => 42}, k: {n: 42}}
    "#;

    run_and_assert(&ctx, "funObjectComplexType", &[argument]).await;

    // Explicitly named cases replace anonymous sum branches.
    run_and_assert(&ctx, "funUnionType", &[r#"{tag: "text", value: "foo"}"#]).await;

    // A complex union type
    run_and_assert(
        &ctx,
        "funUnionComplexType",
        &[r#"{tag: "text", value: "foo"}"#],
    )
    .await;
    run_and_assert(
        &ctx,
        "funUnionComplexType",
        &[r#"{tag: "union", value: {tag: "text", value: "nested"}}"#],
    )
    .await;

    // Union that includes literals and boolean (string literal input)
    run_and_assert(
        &ctx,
        "funUnionWithLiterals",
        &[r#"{tag: "lit1", value: "lit1"}"#],
    )
    .await;

    // Union that includes literals and boolean (boolean input)
    run_and_assert(
        &ctx,
        "funUnionWithLiterals",
        &[r#"{tag: "boolean", value: true}"#],
    )
    .await;

    // Union that has only literals
    run_and_assert(&ctx, "funUnionWithOnlyLiterals", &[r#""foo""#]).await;

    // Unstructured text type
    run_and_assert(
        &ctx,
        "funUnstructuredText",
        &[r#"{tag: "url", value: Url("https://example.com/foo")}"#],
    )
    .await;

    run_and_assert(
        &ctx,
        "funUnstructuredText",
        &[r#"{tag: "inline", value: Text("foo")}"#],
    )
    .await;

    // Unstructured binary
    run_and_assert(
        &ctx,
        "funUnstructuredBinary",
        &[r#"{tag: "url", value: Url("https://example.com/foo")}"#],
    )
    .await;

    run_and_assert(
        &ctx,
        "funUnstructuredBinary",
        &[r#"{tag: "inline", value: Binary("data:application/json;base64,e30")}"#],
    )
    .await;

    // Multimodal
    run_and_assert(
        &ctx,
        "funMultimodal",
        &[r#"[{tag: "text", value: {tag: "inline", value: Text("data")}}, {tag: "binary", value: {tag: "url", value: Url("https://example.com/foo")}}]"#],
    )
    .await;

    run_and_assert(
        &ctx,
        "funMultimodalAdvanced",
        &[r#"[{tag: "text", value: "foo"}, {tag: "image", value: [1, 2, 3]}]"#],
    )
    .await;

    // Union that has only literals
    run_and_assert(&ctx, "funUnionWithOnlyLiterals", &[r#""bar""#]).await;

    // Union that has only literals
    run_and_assert(&ctx, "funUnionWithOnlyLiterals", &[r#""baz""#]).await;

    // A number type
    run_and_assert(&ctx, "funNumber", &["42"]).await;

    // A string type
    run_and_assert(&ctx, "funString", &[r#""foo""#]).await;

    // A boolean type
    run_and_assert(&ctx, "funBoolean", &["true"]).await;

    // A map type
    run_and_assert(&ctx, "funMap", &[r#"{"foo" => 42, "bar" => 42}"#]).await;

    assert!(outputs.success_or_dump());

    // A tagged union
    run_and_assert(&ctx, "funTaggedUnion", &[r#"{tag: "a", value: "foo"}"#]).await;
    run_and_assert(&ctx, "funTaggedUnion", &[r#"{tag: "i"}"#]).await;

    assert!(outputs.success_or_dump());

    // A simple tuple type
    run_and_assert(&ctx, "funTupleType", &[r#"["foo", 42, true]"#]).await;

    // A complex tuple type
    run_and_assert(
        &ctx,
        "funTupleComplexType",
        &[r#"["foo", 42, {a: "foo", b: 42, c: true}]"#],
    )
    .await;

    // A list complex type
    run_and_assert(
        &ctx,
        "funListComplexType",
        &[r#"[{a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}]"#],
    ).await;

    // A function with null return
    run_and_assert(&ctx, "funNullReturn", &[r#""foo""#]).await;

    // A function with undefined return
    run_and_assert(&ctx, "funUndefinedReturn", &[r#""foo""#]).await;

    // A function with result type
    run_and_assert(
        &ctx,
        "funResultExact",
        &[r#"{tag: "ok", value: {value: "foo"}}"#],
    )
    .await;

    // A function with (untagged) result-like type - but not result
    run_and_assert(&ctx, "funEitherOptional", &[r#"{ok: "foo", err: null}"#]).await;

    // Functions using the builtin result type
    run_and_assert(&ctx, "funBuiltinResultVS", &[r#"{ok: {}}"#]).await;
    run_and_assert(&ctx, "funBuiltinResultVS", &[r#"{error: "foo"}"#]).await;

    run_and_assert(&ctx, "funBuiltinResultSV", &[r#"{ok: "foo"}"#]).await;
    run_and_assert(&ctx, "funBuiltinResultSV", &[r#"{error: {}}"#]).await;

    run_and_assert(&ctx, "funBuiltinResultSN", &[r#"{ok: "yay"}"#]).await;
    run_and_assert(&ctx, "funBuiltinResultSN", &[r#"{error: 42}"#]).await;

    run_and_assert(
        &ctx,
        "funResultLikeWithVoid",
        &[r#"{tag: "err", value: {errVal: {}}}"#],
    )
    .await;
    run_and_assert(
        &ctx,
        "funResultLikeWithVoid",
        &[r#"{tag: "ok", value: {okVal: {}}}"#],
    )
    .await;

    // An arrow function
    run_and_assert(&ctx, "funArrowSync", &[r#""foo""#]).await;

    // A function that takes many inputs
    run_and_assert(
        &ctx,
        "funAll",
        &[
            r#"{a: "foo", b: 42, c: true, d: {a: "foo", b: 42, c: true}, e: {tag: "text", value: "foo"}, f: ["foo", "foo", "foo"], g: [{a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}], h: ["foo", 42, true], i: ["foo", 42, {a: "foo", b: 42, c: true}], j: {"foo" => 42, "foo" => 42, "foo" => 42}, k: {n: 42}}"#,
            r#"{tag: "text", value: "foo"}"#,
            r#"{tag: "text", value: "foo"}"#,
            r#"42"#,
            r#""foo""#,
            r#"true"#,
            r#"{"foo" => 42, "foo" => 42, "foo" => 42}"#,
            r#"["foo", 42, {a: "foo", b: 42, c: true}]"#,
            r#"["foo", 42, true]"#,
            r#"[{a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}, {a: "foo", b: 42, c: true}]"#,
            r#"{a: "foo", b: 42, c: true}"#,
            r#"{tag: "okay", value: {value: "foo"}}"#,
            r#"{ok: "foo", err: "foo"}"#,
            r#"{tag: "text", value: "foo"}"#,
            r#"{a: "foo"}"#,
            r#"{a: {tag: "text", value: "foo"}}"#,
            r#"{a: {tag: "text", value: "foo"}}"#,
            r#"{a: "foo"}"#,
            r#""foo""#,
            r#"{tag: "text", value: "foo"}"#,
            r#"{tag: "a", value: "foo"}"#
        ],
    )
        .await;
}

#[test]
async fn test_component_env_var_substitution() {
    let mut ctx = TestContext::new();
    let app_name = "env-var-substitution";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let component_manifest_path = ctx.cwd_path_join("golem.yaml");

    merge_into_manifest(
        &component_manifest_path,
        indoc! { r#"
            components:
              env-var-substitution:ts-main:
                templates: ts
                env:
                  NORMAL: 'REALLY'
                  VERY_CUSTOM_ENV_VAR_SECRET_1: '{{ VERY_CUSTOM_ENV_VAR_SECRET_1 }}'
                  VERY_CUSTOM_ENV_VAR_SECRET_2: '{{ VERY_CUSTOM_ENV_VAR_SECRET_3 }}'
                  COMPOSED: '{{ VERY_CUSTOM_ENV_VAR_SECRET_1 }}-{{ VERY_CUSTOM_ENV_VAR_SECRET_3 }}'
        "# },
    )
    .unwrap();

    ctx.start_server().await;

    // Building is okay, as that does not resolve env vars
    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    // But deploying will do so, so it should fail
    let outputs = ctx.cli([flag::SHOW_SECRETS, cmd::DEPLOY, flag::YES]).await;
    assert!(!outputs.success());

    assert!(outputs.stdout_contains_ordered([
        "key:       COMPOSED",
        "template:  {{ VERY_CUSTOM_ENV_VAR_SECRET_1 }}-{{ VERY_CUSTOM_ENV_VAR_SECRET_3 }}",
        "Failed to substitute environment variable(s) (VERY_CUSTOM_ENV_VAR_SECRET_1, VERY_CUSTOM_ENV_VAR_SECRET_3) for COMPOSED",
        "key:       VERY_CUSTOM_ENV_VAR_SECRET_1",
        "template:  {{ VERY_CUSTOM_ENV_VAR_SECRET_1 }}",
        "Failed to substitute environment variable(s) (VERY_CUSTOM_ENV_VAR_SECRET_1) for VERY_CUSTOM_ENV_VAR_SECRET_1",
        "key:       VERY_CUSTOM_ENV_VAR_SECRET_2",
        "template:  {{ VERY_CUSTOM_ENV_VAR_SECRET_3 }}",
        "Failed to substitute environment variable(s) (VERY_CUSTOM_ENV_VAR_SECRET_3) for VERY_CUSTOM_ENV_VAR_SECRET_2"
    ]));

    // After providing the missing env vars, deploy should work
    ctx.add_env_var("VERY_CUSTOM_ENV_VAR_SECRET_1", "123");
    ctx.add_env_var("VERY_CUSTOM_ENV_VAR_SECRET_3", "456");

    let outputs = ctx.cli([flag::SHOW_SECRETS, cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    assert!(outputs.stdout_contains_ordered([
        "COMPOSED: 123-456",
        "NORMAL: REALLY",
        "VERY_CUSTOM_ENV_VAR_SECRET_1: '123'",
        "VERY_CUSTOM_ENV_VAR_SECRET_2: '456'",
    ]));
}

#[test]
async fn test_invoke_and_repl_agent_id_casing_and_normalizing() {
    let mut ctx = TestContext::new();
    let app_name = "agent-id-casing-and-normalizing";

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            "app:agent",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let component_golem_yaml = ctx.cwd_path_join(Path::new("app-agent").join("golem.yaml"));
    fs::write_str(
        &component_golem_yaml,
        indoc! { r#"
          components:
            app:agent:
              templates: ts
        "#},
    )
    .unwrap();

    let component_source_code =
        ctx.cwd_path_join(Path::new("app-agent").join("src").join("main.ts"));

    fs::write_str(
        &component_source_code,
        indoc! { r#"
            import { z } from 'zod';
            import { defineAgent, method } from '@golemcloud/golem-ts-sdk';

            const Complex = z.object({
              oneField: z.string(),
              anotherField: z.number(),
            });

            export const LongAgentName = defineAgent({
              name: 'LongAgentName',
              id: { params: Complex },
              methods: {
                ask: method({ input: { question: Complex }, returns: z.tuple([Complex, Complex]) }),
              },
            });

            export const LongAgentNameImpl = LongAgentName.implement({
              init: ({ id }) => ({ params: id.params }),
              methods: {
                ask({ question }) {
                  return [this.params, question];
                },
              },
            });
        "# },
    )
    .unwrap();

    ctx.start_server().await;

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            flag::YES,
            r#"LongAgentName({oneField: "1212", anotherField: 100})"#,
            "ask",
            r#"{oneField: "1", anotherField: 2}"#,
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered([
        r#"LongAgentName({ oneField: "1212", anotherField: 100 })"#,
        r#"[{ oneField: "1212", anotherField: 100 }, { oneField: "1", anotherField: 2 }]"#,
    ]));

    let outputs = ctx
        .cli([
            cmd::REPL,
            flag::LANGUAGE,
            "ts",
            flag::FORMAT,
            "json",
            flag::SCRIPT,
            r#"
                LongAgentName.upsert({oneField: "1212", anotherField: 100}).ask({oneField: "1", anotherField: 2})
            "#,
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains_ordered(vec![
        "[",
        "  {",
        r#"    "oneField": "1212","#,
        r#"    "anotherField": 100"#,
        "  },",
        "  {",
        r#"    "oneField": "1","#,
        r#"    "anotherField": 2"#,
        "  }",
        "]"
    ]));
}

#[test]
async fn test_naming_extremes() {
    let mut ctx = TestContext::new();
    let app_name = "test-naming-extremes";

    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "ts"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    let outputs = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "ts",
            flag::COMPONENT_NAME,
            "app:agent",
        ])
        .await;
    assert!(outputs.success_or_dump());

    let component_golem_yaml = ctx.cwd_path_join(Path::new("app-agent").join("golem.yaml"));

    fs::write_str(
        component_golem_yaml,
        indoc! { r#"
            components:
              app:agent:
                templates: ts
        "# },
    )
    .unwrap();

    let component_source_code =
        ctx.cwd_path_join(Path::new("app-agent").join("src").join("main.ts"));

    fs::copy(
        ctx.test_data_path_join("ts-code-first-snippets/naming_extremes.ts"),
        &component_source_code,
    )
    .unwrap();

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::INVOKE,
            flag::YES,
            r#"TestAgent("x")"#,
            "testAll",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::GET,
            &format!("StringAgent(    \"{}\"    )", " ".repeat(447)), // HTTP API should normalize it
        ])
        .await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::GET,
            &format!(
                "StructAgent(  {{x:\"{}\"  ,  y    : \"{}\", z: \"{}\" }})", // HTTP API should normalize it
                " ".repeat(102),
                " ".repeat(102),
                "/".repeat(102)
            ),
        ])
        .await;
    assert!(outputs.success_or_dump());
}

// Runs `agent list --mode <mode> --format json` against the live server and
// returns the agent type names from the response. Ephemeral agents have no key.
// Panics on non-zero exit or non-JSON output so test failures point at the
// listing step that broke.
async fn list_agent_names(ctx: &TestContext, mode: &str) -> Vec<String> {
    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::LIST,
            "--mode",
            mode,
            flag::FORMAT,
            "json",
            "--max-count",
            "200",
        ])
        .await;
    assert!(
        outputs.success_or_dump(),
        "`agent list --mode {mode}` failed"
    );

    let response = outputs
        .stdout_json::<AgentListResponseView>()
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("`agent list --mode {mode}` produced no JSON output"));
    response
        .agents
        .into_iter()
        .map(|a| {
            a.agent_type
                .expect("listed agent must have a type")
                .to_string()
        })
        .collect()
}

// Scaffolds a fresh Rust app with two agent types: `DurableListAgent` (durable
// by default) and `EphemeralListAgent` (explicitly `mode = "ephemeral"`), then
// builds and deploys it. The caller is responsible for invoking agents so they
// appear in the listing. Returns nothing; the app is live on the started server.
async fn setup_list_mode_filter_app(ctx: &mut TestContext, app_name: &str) {
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());

    ctx.cd(app_name);

    // Replace the default app manifest with a minimal single-component one,
    // dropping the default `httpApi` block so the build does not require a
    // deployed HTTP mapping for CounterAgent.
    let component_manifest_path = ctx.cwd_path_join("golem.yaml");
    fs::write_str(
        &component_manifest_path,
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: {app_name}

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            components:
              {app_name}:rust-main:
                templates: rust
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    // Replace the generated `src/counter_agent.rs` with two agents: one durable
    // (the `#[agent_definition(serial = true)]` default) and one explicitly ephemeral via
    // `mode = "ephemeral"`. `src/lib.rs` already re-exports `counter_agent::*`.
    let component_source_code_file = ctx.cwd_path_join("src/counter_agent.rs");
    fs::write_str(
        &component_source_code_file,
        indoc! { r#"
            use golem_rust::{agent_definition, agent_implementation};

            #[agent_definition(serial = true)]
            pub trait DurableListAgent {
                fn new(id: String) -> Self;
                fn ping(&self) -> String;
            }

            struct DurableListImpl {
                id: String,
            }

            #[agent_implementation]
            impl DurableListAgent for DurableListImpl {
                fn new(id: String) -> Self {
                    Self { id }
                }

                fn ping(&self) -> String {
                    format!("durable:{}", self.id)
                }
            }

            #[agent_definition(mode = "ephemeral", serial = true)]
            pub trait EphemeralListAgent {
                fn new(id: String) -> Self;
                fn ping(&self) -> String;
            }

            struct EphemeralListImpl {
                id: String,
            }

            #[agent_implementation]
            impl EphemeralListAgent for EphemeralListImpl {
                fn new(id: String) -> Self {
                    Self { id }
                }

                fn ping(&self) -> String {
                    format!("ephemeral:{}", self.id)
                }
            }
        "# },
    )
    .unwrap();

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());
}

// Invokes `agent_type_name("<id>")` `ping` once, creating a worker/oplog entry
// for that agent instance. Panics on non-zero exit or missing ping echo so a
// failure points at the invocation step that broke.
async fn invoke_list_agent(ctx: &TestContext, agent_type_name: &str, id: &str, echo_prefix: &str) {
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            &format!("{agent_type_name}(\"{id}\")"),
            "ping",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(
        outputs.stdout_contains(format!("{echo_prefix}{id}")),
        "invocation of {agent_type_name}(\"{id}\") did not echo {echo_prefix}{id}"
    );
}

const MODE_FILTER_INSTANCE_COUNT: usize = 20;

// Verifies that `agent list --mode ephemeral|durable|all` correctly partitions
// the listing by agent durability mode, using a non-trivial number of agent
// instances (20 durable + 20 ephemeral) rather than a single pair.
//
// The CLI injects a `mode == <mode>` metadata filter for `--mode ephemeral` and
// `--mode durable`, while `--mode all` forwards no mode filter so the executor
// scans both modes. The executor's `modes_from_filter` then narrows the oplog
// scan to the requested mode (defaulting to durable when the filter is empty).
//
// Asserts:
//   - `--mode ephemeral` lists exactly the 20 ephemeral agents and no durable ones
//   - `--mode durable`   lists exactly the 20 durable agents and no ephemeral ones
//   - `--mode all`       lists all 40 agents
//
// Any of these assertions failing surfaces a regression in the
// CLI→worker-service→executor mode-filtering path.
#[test]
#[timeout("15 minutes")]
async fn test_agent_list_mode_filter() {
    let mut ctx = TestContext::new();
    let app_name = "agent-list-mode-filter";

    setup_list_mode_filter_app(&mut ctx, app_name).await;

    // Create 20 durable + 20 ephemeral agent instances. Each invocation with a
    // fresh unique id constructs a new agent, and `ping` ensures it gets a
    // worker/oplog entry the listing can surface.
    let durable_ids: Vec<String> = (0..MODE_FILTER_INSTANCE_COUNT)
        .map(|_| Uuid::new_v4().to_string())
        .collect();
    let ephemeral_ids: Vec<String> = (0..MODE_FILTER_INSTANCE_COUNT)
        .map(|_| Uuid::new_v4().to_string())
        .collect();

    for id in &durable_ids {
        invoke_list_agent(&ctx, "DurableListAgent", id, "durable:").await;
    }
    for id in &ephemeral_ids {
        invoke_list_agent(&ctx, "EphemeralListAgent", id, "ephemeral:").await;
    }

    let count_durable = |names: &[String]| {
        names
            .iter()
            .filter(|n| n.as_str() == "DurableListAgent")
            .count()
    };
    let count_ephemeral = |names: &[String]| {
        names
            .iter()
            .filter(|n| n.as_str() == "EphemeralListAgent")
            .count()
    };

    let ephemeral_names = list_agent_names(&ctx, "ephemeral").await;
    let e_count = count_ephemeral(&ephemeral_names);
    let d_count = count_durable(&ephemeral_names);
    assert_eq!(
        e_count, MODE_FILTER_INSTANCE_COUNT,
        "`agent list --mode ephemeral` must list exactly {MODE_FILTER_INSTANCE_COUNT} ephemeral \
         agents, got {e_count} ephemeral and {d_count} durable: {ephemeral_names:?}"
    );
    assert_eq!(
        d_count, 0,
        "`agent list --mode ephemeral` must not list durable agents, got {d_count}: {ephemeral_names:?}"
    );

    let durable_names = list_agent_names(&ctx, "durable").await;
    let d_count = count_durable(&durable_names);
    let e_count = count_ephemeral(&durable_names);
    assert_eq!(
        d_count, MODE_FILTER_INSTANCE_COUNT,
        "`agent list --mode durable` must list exactly {MODE_FILTER_INSTANCE_COUNT} durable \
         agents, got {d_count} durable and {e_count} ephemeral: {durable_names:?}"
    );
    assert_eq!(
        e_count, 0,
        "`agent list --mode durable` must not list ephemeral agents, got {e_count}: {durable_names:?}"
    );

    let all_names = list_agent_names(&ctx, "all").await;
    let d_count = count_durable(&all_names);
    let e_count = count_ephemeral(&all_names);
    assert_eq!(
        d_count, MODE_FILTER_INSTANCE_COUNT,
        "`agent list --mode all` must list exactly {MODE_FILTER_INSTANCE_COUNT} durable agents, \
         got {d_count}: {all_names:?}"
    );
    assert_eq!(
        e_count, MODE_FILTER_INSTANCE_COUNT,
        "`agent list --mode all` must list exactly {MODE_FILTER_INSTANCE_COUNT} ephemeral agents, \
         got {e_count}: {all_names:?}"
    );
}

// Verifies that the TS REPL `:agent-list --mode ephemeral|durable|all` colon
// command forwards the `--mode` parameter to the underlying `agent list` CLI
// invocation and that the listing is partitioned correctly.
//
// The TS REPL's `:agent-list` command delegates to `golem-cli agent list` via
// the REPL control socket. If the `--mode` flag were silently dropped (e.g. the
// colon-command arg parser failed to forward it), the listing would fall back
// to the `durable` default and never show ephemeral agents. This test catches
// that by asserting `EphemeralListAgent` appears for `--mode ephemeral` and
// `DurableListAgent` appears for `--mode durable`.
//
// Uses a Rust app + TS REPL (the same pattern as `test_rust_counter`) so the
// test does not depend on the TS component template's agent_guest.wasm.
#[test]
#[timeout("10 minutes")]
async fn test_agent_list_mode_filter_in_ts_repl() {
    let mut ctx = TestContext::new();
    let app_name = "agent-list-mode-repl";

    setup_list_mode_filter_app(&mut ctx, app_name).await;

    // Create a small set of durable + ephemeral instances. The REPL test proves
    // mode forwarding, not scale — 3 of each is enough to distinguish the
    // partitions and keep the interactive session fast.
    for _ in 0..3 {
        let id = Uuid::new_v4().to_string();
        invoke_list_agent(&ctx, "DurableListAgent", &id, "durable:").await;
    }
    for _ in 0..3 {
        let id = Uuid::new_v4().to_string();
        invoke_list_agent(&ctx, "EphemeralListAgent", &id, "ephemeral:").await;
    }

    // The REPL renders `agent list` as a text table in the PTY. Long agent names
    // like `EphemeralListAgent("<uuid>")` wrap across multiple terminal rows in
    // the narrow (80-column) PTY, so matching the full name fails. Instead we
    // match on the first 8 characters of each agent type name (`Ephemera` /
    // `DurableL`) — exactly the width of the Agent name column — which is enough
    // to prove the mode filter was forwarded: if `--mode ephemeral` were dropped,
    // the default `durable` listing would show `DurableL` and never `Ephemera`.
    //
    // We don't pass `--format json` to the REPL colon command: the REPL renders
    // `agent list` as a text table by default, which is the natural output to
    // match here. The short column-width prefixes are enough to prove the mode
    // filter was forwarded.
    ctx.cli_interactive_repl_test(
        [
            cmd::REPL,
            flag::LANGUAGE,
            "ts",
            flag::YES,
            "--disable-stream",
        ],
        move |session| {
            session.set_expect_timeout(Some(Duration::from_secs(300)));
            session.expect_regex(r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>")?;

            // The colon-command adapter shows the prompt once or twice after
            // each command: once from `displayPrompt()` in the action's finally
            // block, and sometimes again from the REPL's own eval callback. We
            // always consume the first prompt, then try to consume a second
            // with a short timeout. Without consuming at least the first prompt,
            // the next `:agent-list` command is not reliably forwarded to the
            // server — the REPL's input buffer gets cleared by
            // `clearBufferedCommand()` in the action's finally block.
            let prompt_regex = r"golem-ts-repl\[[^\]]+\]\[[^\]]+\]>";

            // `:agent-list --mode ephemeral` must forward the mode and show only
            // ephemeral agents. If the mode were dropped, the default `durable`
            // listing would show `DurableL` and `Ephemera` would never appear,
            // timing out this expectation.
            session.send_line_and_expect_regex(r":agent-list --mode ephemeral", r"Ephemera")?;
            session.expect_regex(prompt_regex)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            let _ = session.expect_regex(prompt_regex);
            session.set_expect_timeout(Some(Duration::from_secs(300)));

            // `:agent-list --mode durable` must forward the mode and show durable
            // agents.
            session.send_line_and_expect_regex(r":agent-list --mode durable", r"DurableL")?;
            session.expect_regex(prompt_regex)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            let _ = session.expect_regex(prompt_regex);
            session.set_expect_timeout(Some(Duration::from_secs(300)));

            // `:agent-list --mode all` must show both partitions.
            session.send_line_and_expect_regex(r":agent-list --mode all", r"DurableL")?;
            session.expect_regex(r"Ephemera")?;
            session.expect_regex(prompt_regex)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            let _ = session.expect_regex(prompt_regex);
            session.set_expect_timeout(Some(Duration::from_secs(300)));

            session.send_line(".exit")?;
            session.expect_eof()?;

            Ok(())
        },
    )
    .await;
}

fn write_update_await_agent(
    ctx: &TestContext,
    revision_marker: u64,
    ping_prefix: &str,
    reject_snapshot: bool,
) {
    fs::write_str(
        ctx.cwd_path_join("src/counter_agent.rs"),
        formatdoc! { r#"
            use golem_rust::{{agent_definition, agent_implementation}};

            const REVISION_MARKER: u64 = {revision_marker};
            const PING_PREFIX: &str = "{ping_prefix}";
            const REJECT_SNAPSHOT: bool = {reject_snapshot};

            #[agent_definition(snapshotting = "enabled", serial = true)]
            pub trait UpdateAwaitAgent {{
                fn new(id: String) -> Self;
                fn ping(&self) -> String;
                fn revision_marker(&self) -> u64;
                fn wait(&self);
            }}

            struct UpdateAwaitAgentImpl {{
                id: String,
            }}

            #[agent_implementation]
            impl UpdateAwaitAgent for UpdateAwaitAgentImpl {{
                fn new(id: String) -> Self {{
                    Self {{ id }}
                }}

                fn ping(&self) -> String {{
                    format!("{{}}:{{}}", PING_PREFIX, self.id)
                }}

                fn revision_marker(&self) -> u64 {{
                    REVISION_MARKER
                }}

                fn wait(&self) {{
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }}

                async fn save_snapshot(&self) -> Result<Vec<u8>, String> {{
                    Ok(self.id.as_bytes().to_vec())
                }}

                async fn load_snapshot(
                    bytes: Vec<u8>,
                    _context: golem_rust::agentic::SnapshotRestoreContext,
                ) -> Result<Self, String> {{
                    if REJECT_SNAPSHOT {{
                        Err("manual snapshot rejected".to_string())
                    }} else {{
                        String::from_utf8(bytes)
                            .map(|id| Self {{ id }})
                            .map_err(|error| error.to_string())
                    }}
                }}
            }}
        "# },
    )
    .unwrap();
}

async fn build_and_deploy_update_await_agent(
    ctx: &TestContext,
    component_name: &str,
    expected_revision: u64,
    ping_prefix: &str,
    reject_snapshot: bool,
) {
    write_update_await_agent(ctx, expected_revision, ping_prefix, reject_snapshot);

    let outputs = ctx.cli([cmd::BUILD]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let outputs = ctx
        .cli([
            cmd::COMPONENT,
            cmd::GET,
            component_name,
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let component = outputs
        .stdout_json::<UpdateAwaitComponentView>()
        .into_iter()
        .next()
        .expect("component get must produce structured output");
    assert_eq!(component.component_revision, expected_revision);
}

async fn invoke_update_await_agent(ctx: &TestContext, id: &str, ping_prefix: &str) {
    let outputs = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            &format!(r#"UpdateAwaitAgent("{id}")"#),
            "ping",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains(format!("{ping_prefix}:{id}")));
}

async fn get_update_await_metadata(ctx: &TestContext, agent: &str) -> UpdateAwaitAgentMetadata {
    let outputs = ctx
        .cli([cmd::AGENT, cmd::GET, agent, flag::FORMAT, "json"])
        .await;
    assert!(outputs.success_or_dump());
    outputs
        .stdout_json::<UpdateAwaitAgentGetView>()
        .into_iter()
        .next()
        .expect("agent get must produce structured output")
        .metadata
}

async fn assert_queued_manual_update_before_pending(ctx: &TestContext, agent: &str) {
    let outputs = ctx
        .cli([
            cmd::AGENT,
            cmd::LIST,
            "UpdateAwaitAgent",
            flag::FORMAT,
            "json",
            "--max-count",
            "10",
            "--precise",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let listed_agent = outputs
        .stdout_json::<UpdateAwaitAgentListView>()
        .into_iter()
        .next()
        .expect("agent list must produce structured output")
        .agents
        .into_iter()
        .find(|listed| listed.agent_key == agent)
        .expect("queued agent must be listed");
    assert_eq!(listed_agent.updates.len(), 1);
    let pending = &listed_agent.updates[0];
    assert_eq!(pending.kind, "PendingUpdate");
    assert_eq!(pending.mode, "manual");
    assert_eq!(pending.target_revision, 1);

    let outputs = ctx
        .cli([cmd::AGENT, "oplog", agent, flag::FORMAT, "json"])
        .await;
    assert!(outputs.success_or_dump());
    let entries = outputs.stdout_json::<serde_json::Value>();
    let queued = entries
        .iter()
        .find(|entry| {
            entry
                .pointer("/entry/type")
                .and_then(|value| value.as_str())
                == Some("PendingAgentInvocation")
                && entry
                    .pointer("/entry/invocation/type")
                    .and_then(|value| value.as_str())
                    == Some("ManualUpdate")
                && entry
                    .pointer("/entry/invocation/targetRevision")
                    .and_then(|value| value.as_u64())
                    == Some(1)
        })
        .expect("the manual update must still be queued");
    assert_eq!(pending.pending_update_index, queued["index"].as_u64());
    // The queued manual update names the account that requested it, in both roles.
    let requester = &queued["entry"]["invocation"]["requester"];
    assert_eq!(requester["original"]["kind"], "account", "{requester}");
    assert_eq!(requester["original"]["authentication"], "apiToken");
    assert_eq!(requester["original"], requester["immediate"]);
    assert_eq!(requester["tokens"], serde_json::json!([]));
    // Metadata projects a queued manual invocation as pending before snapshot preparation writes
    // a PendingUpdate entry. Check that distinction in the oplog, not the metadata projection.
    assert!(
        !entries
            .iter()
            .any(|entry| entry["entry"]["type"] == "PendingUpdate")
    );
}

fn output_contains(outputs: &crate::app::Output, expected: &str) -> bool {
    outputs.stdout_contains(expected) || outputs.stderr_contains(expected)
}

#[test]
#[timeout("20 minutes")]
async fn test_agent_update_await_correlates_exact_admitted_attempts() {
    let mut ctx = TestContext::new();
    let app_name = "agent-update-await-correlation";
    let component_name = "agent-update-await-correlation:rust-main";
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! { r#"
            manifestVersion: {MANIFEST_VERSION}

            app: {app_name}

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              {app_name}:rust-main:
                templates: rust
            tools:
              bash:
                release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{BASH_VERSION}" }}
                filesystemAccess: allowed
        "#, MANIFEST_VERSION = versions::sdk::MANIFEST },
    )
    .unwrap();

    build_and_deploy_update_await_agent(&ctx, component_name, 0, "stable", false).await;
    for id in ["queued", "bulk", "automatic"] {
        invoke_update_await_agent(&ctx, id, "stable").await;
    }

    build_and_deploy_update_await_agent(&ctx, component_name, 1, "stable", false).await;

    let queued_agent = r#"UpdateAwaitAgent("queued")"#;
    // Disable-wakeup only suppresses immediate activation; shard recovery can still start queued
    // work. The agent stays busy in `wait` through recovery, and a manual update starts only on
    // an idle agent, so the update stays queued.
    let outputs = ctx
        .cli([cmd::AGENT, cmd::INVOKE, queued_agent, "wait", "--trigger"])
        .await;
    assert!(outputs.success_or_dump());
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = get_update_await_metadata(&ctx, queued_agent).await.status;
            if status == "Running" || status == "Suspended" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the invocation must start before the update is queued");

    ctx.server_process.take().unwrap().kill().await.unwrap();
    ctx.startup_ports = None;
    ctx.start_server().await;

    let outputs = ctx
        .cli([
            cmd::AGENT,
            "update",
            queued_agent,
            "manual",
            "1",
            "--disable-wakeup",
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert_queued_manual_update_before_pending(&ctx, queued_agent).await;

    let outputs = ctx
        .cli([cmd::AGENT, "update", queued_agent, "manual", "1", "--await"])
        .await;
    assert!(!outputs.success());
    assert!(output_contains(
        &outputs,
        "The same update is already in progress"
    ));

    let automatic_agent = r#"UpdateAwaitAgent("automatic")"#;
    invoke_update_await_agent(&ctx, "automatic", "stable").await;
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "update",
            automatic_agent,
            "automatic",
            "1",
            "--await",
        ])
        .await;
    assert!(outputs.success_or_dump());
    let automatic_attempts_before_bulk = get_update_await_metadata(&ctx, automatic_agent)
        .await
        .updates
        .into_iter()
        .filter(|update| update.target_revision == 1 && update.mode == "automatic")
        .count();
    assert_eq!(automatic_attempts_before_bulk, 1);

    let outputs = ctx
        .cli([
            "update-agents",
            "--update-mode",
            "manual",
            "--await",
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(!outputs.success());
    let bulk_result = outputs
        .stdout_json::<UpdateAwaitBulkResult>()
        .into_iter()
        .next()
        .expect("bulk update must produce structured output");
    let bulk_agent_ids = bulk_result
        .agents
        .iter()
        .map(|agent| agent.agent_id.as_str())
        .collect::<std::collections::HashSet<_>>();
    let bulk_id = get_update_await_metadata(&ctx, r#"UpdateAwaitAgent("bulk")"#)
        .await
        .agent_id;
    let queued_id = get_update_await_metadata(&ctx, queued_agent).await.agent_id;
    let automatic_id = get_update_await_metadata(&ctx, automatic_agent)
        .await
        .agent_id;
    assert!(bulk_agent_ids.contains(bulk_id.as_str()));
    assert!(bulk_agent_ids.contains(queued_id.as_str()));
    assert!(!bulk_agent_ids.contains(automatic_id.as_str()));
    assert_eq!(bulk_agent_ids.len(), 2);
    assert_eq!(bulk_result.errors.len(), 1);
    assert_eq!(bulk_result.errors[0].agent_id, queued_id);
    assert!(
        bulk_result.errors[0]
            .error
            .contains("The same update is already in progress")
    );
    let bulk_agent = r#"UpdateAwaitAgent("bulk")"#;
    let bulk_metadata = get_update_await_metadata(&ctx, bulk_agent).await;
    assert!(bulk_metadata.updates.iter().any(|update| {
        update.kind == "SuccessfulUpdate" && update.target_revision == 1 && update.mode == "manual"
    }));
    let automatic_attempts_after_bulk = get_update_await_metadata(&ctx, automatic_agent)
        .await
        .updates
        .into_iter()
        .filter(|update| update.target_revision == 1 && update.mode == "automatic")
        .count();
    assert_eq!(
        automatic_attempts_after_bulk,
        automatic_attempts_before_bulk
    );

    build_and_deploy_update_await_agent(&ctx, component_name, 2, "stable", false).await;

    for (agent, mode) in [(bulk_agent, "manual"), (automatic_agent, "automatic")] {
        let outputs = ctx
            .cli([cmd::AGENT, "update", agent, mode, "2", "--await"])
            .await;
        assert!(outputs.success_or_dump());
    }

    build_and_deploy_update_await_agent(&ctx, component_name, 3, "changed", true).await;

    for (agent, mode) in [(bulk_agent, "manual"), (automatic_agent, "automatic")] {
        for expected_failure_count in 1..=2 {
            let outputs = ctx
                .cli([cmd::AGENT, "update", agent, mode, "3", "--await"])
                .await;
            assert!(!outputs.success());

            let metadata = get_update_await_metadata(&ctx, agent).await;
            let failures = metadata
                .updates
                .iter()
                .filter(|update| {
                    update.kind == "FailedUpdate"
                        && update.target_revision == 3
                        && update.mode == mode
                })
                .collect::<Vec<_>>();
            assert_eq!(failures.len(), expected_failure_count);
            let indexes = failures
                .iter()
                .map(|failure| {
                    failure
                        .pending_update_index
                        .expect("an admitted update must have an attempt index")
                })
                .collect::<std::collections::HashSet<_>>();
            assert_eq!(indexes.len(), expected_failure_count);
            let selected_failure = failures
                .iter()
                .max_by_key(|failure| failure.pending_update_index)
                .unwrap();
            assert!(
                output_contains(&outputs, &selected_failure.timestamp),
                "{mode} update did not report the newly admitted attempt's failure"
            );
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitComponentView {
    component_revision: u64,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitAgentGetView {
    metadata: UpdateAwaitAgentMetadata,
}

#[derive(Debug, serde::Deserialize)]
struct UpdateAwaitAgentListView {
    agents: Vec<UpdateAwaitListedAgent>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitListedAgent {
    agent_key: String,
    updates: Vec<UpdateAwaitRecord>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitAgentMetadata {
    agent_id: String,
    status: String,
    updates: Vec<UpdateAwaitRecord>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitRecord {
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    target_revision: u64,
    pending_update_index: Option<u64>,
    mode: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitBulkResult {
    agents: Vec<UpdateAwaitBulkAgent>,
    errors: Vec<UpdateAwaitBulkError>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitBulkAgent {
    agent_id: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAwaitBulkError {
    agent_id: String,
    error: String,
}

// JSON view of the `agent list` structured output.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentListResponseView {
    agents: Vec<golem_cli::model::agent::AgentMetadataView>,
}

// Use UPDATE_GOLDENFILES=1 or `cargo make cli-integration-tests-update-golden-files` to update files
fn check_agent_types_golden_file(
    application_path: &Path,
    language: GuestLanguage,
) -> anyhow::Result<()> {
    let mut mint = Mint::new(test_data_path().join("goldenfiles/extracted-agent-types"));
    let mut mint_file =
        mint.new_goldenfile(format!("code_first_snippets_{}.json", language.id()))?;

    let extract_dir = application_path.join("golem-temp/extracted-component-metadata");
    let entries = std::fs::read_dir(&extract_dir)
        .with_context(|| format!("Failed to read directory {}", extract_dir.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    if entries.len() != 1 {
        anyhow::bail!(
            "Expected exactly one entry in {}, got: {:?}",
            extract_dir.display(),
            entries
        );
    }
    let metadata_source = entries[0].path();

    // The extracted metadata file bundles agent types and tools; the golden
    // files cover the agent type list only (as a bare array).
    let metadata_json =
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&metadata_source)?)?;
    let agent_types_json = metadata_json.get("agentTypes").with_context(|| {
        format!(
            "Missing agentTypes field in extracted component metadata {}",
            metadata_source.display()
        )
    })?;
    let formatted_agent_types_json = serde_json::to_string_pretty(agent_types_json)?;

    mint_file.write_all(formatted_agent_types_json.as_bytes())?;

    Ok(())
}

/// Builds and deploys the Rust template app, invokes `CounterAgent` twice, and returns the agent id.
async fn deploy_counter_agent_with_invocations(ctx: &mut TestContext, app_name: &str) -> String {
    ctx.start_server().await;

    let outputs = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(outputs.success_or_dump());
    ctx.cd(app_name);

    let outputs = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(outputs.success_or_dump());

    let agent = format!("CounterAgent(\"{}\")", Uuid::new_v4());
    for _ in 0..2 {
        let outputs = ctx
            .cli([flag::YES, cmd::AGENT, cmd::INVOKE, &agent, "increment"])
            .await;
        assert!(outputs.success_or_dump());
    }
    agent
}

/// The JSON document embedded in a generated oplog viewer page.
pub(super) fn embedded_oplog_viewer_document(html: &str) -> serde_json::Value {
    let open_tag = "<script id=\"oplog-data\" type=\"application/json\">";
    let start = html
        .find(open_tag)
        .expect("the viewer page must embed its data document")
        + open_tag.len();
    let end = start + html[start..].find("</script>").unwrap();
    serde_json::from_str(&html[start..end]).expect("the embedded document must be valid JSON")
}

#[test]
#[timeout("20 minutes")]
async fn test_agent_oplog_html_viewer() {
    let mut ctx = TestContext::new();
    let agent = deploy_counter_agent_with_invocations(&mut ctx, "oplog-html-viewer").await;

    let html_path = ctx.cwd_path_join("viewer/oplog.html");
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            &agent,
            "--html",
            html_path.to_str().unwrap(),
        ])
        .await;
    assert!(outputs.success_or_dump());
    assert!(outputs.stdout_contains("Generated HTML oplog viewer with"));
    assert!(
        !outputs.stdout_contains("CREATE"),
        "the text dump must not be printed when the page is written"
    );

    let html = fs::read_to_string(&html_path).unwrap();
    let document = embedded_oplog_viewer_document(&html);
    assert_eq!(document["mode"], "static");
    assert!(
        document["agentId"]
            .as_str()
            .unwrap()
            .contains("CounterAgent"),
        "{document}"
    );
    let entries = document["entries"].as_array().unwrap();
    assert_eq!(entries[0]["index"], 1);
    assert_eq!(entries[0]["entry"]["type"], "Create");
    assert!(entries.iter().any(|entry| {
        entry["entry"]["type"] == "AgentInvocationStarted"
            && entry["entry"]["invocation"]["methodName"] == "increment"
    }));

    // With a structured format the entries are still streamed on stdout.
    let json_html_path = ctx.cwd_path_join("viewer/oplog-json.html");
    let outputs = ctx
        .cli([
            cmd::AGENT,
            "oplog",
            &agent,
            flag::FORMAT,
            "json",
            "--html",
            json_html_path.to_str().unwrap(),
        ])
        .await;
    assert!(outputs.success_or_dump());
    let streamed = outputs.stdout_json::<serde_json::Value>();
    assert_eq!(streamed.len(), entries.len());
    assert!(json_html_path.is_file());
}

#[test]
#[timeout("20 minutes")]
async fn test_agent_oplog_served_viewer() {
    let mut ctx = TestContext::new();
    let agent = deploy_counter_agent_with_invocations(&mut ctx, "oplog-served-viewer").await;

    let (mut server, serving_line) = ctx
        .cli_process_after_line(
            [
                cmd::AGENT,
                "oplog",
                &agent,
                "--serve",
                "--port",
                "0",
                "--no-open",
            ],
            "Serving oplog viewer at",
        )
        .await;
    let url = serving_line[serving_line.find("http://").unwrap()..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    assert!(url.starts_with("http://127.0.0.1:"), "{serving_line}");

    let client = reqwest::Client::new();
    let get = |path: &str| client.get(format!("{url}{path}")).send();

    let page = get("").await.unwrap();
    assert!(page.status().is_success());
    let document = embedded_oplog_viewer_document(&page.text().await.unwrap());
    assert_eq!(document["mode"], "live");
    assert!(document["entries"].as_array().unwrap().is_empty());
    assert!(document["pageSize"].as_u64().unwrap() > 0);

    let first_page_text = get("api/oplog?count=2")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        first_page_text.starts_with(r#"{"entries":[{"index":1,"attribution":"#)
            && first_page_text.contains(r#""entry":{"type":"Create""#),
        "the page must keep the declared field order: {first_page_text}"
    );
    let first_page: serde_json::Value = serde_json::from_str(&first_page_text).unwrap();
    let first_entries = first_page["entries"].as_array().unwrap();
    assert_eq!(first_entries.len(), 2);
    assert_eq!(first_entries[0]["index"], 1);
    assert_eq!(first_entries[0]["entry"]["type"], "Create");
    let cursor = &first_page["next"];
    assert!(
        cursor.is_object(),
        "the first page must hand out a cursor: {first_page}"
    );

    let second_page: serde_json::Value = get(&format!(
        "api/oplog?from=1&count=2&cursorIndex={}&cursorRevision={}&cursorQueryHash={}",
        cursor["nextOplogIndex"],
        cursor["currentComponentRevision"],
        url::form_urlencoded::byte_serialize(cursor["queryHash"].as_str().unwrap().as_bytes())
            .collect::<String>()
    ))
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    let second_entries = second_page["entries"].as_array().unwrap();
    assert_eq!(second_entries[0]["index"], 3);

    let query_page: serde_json::Value = get("api/oplog?query=invoke")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let query_entries = query_page["entries"].as_array().unwrap();
    assert!(!query_entries.is_empty());
    assert!(
        query_entries.iter().all(|entry| {
            entry["entry"]["type"]
                .as_str()
                .unwrap()
                .contains("Invocation")
        }),
        "{query_page}"
    );

    let metadata: serde_json::Value = get("api/agent").await.unwrap().json().await.unwrap();
    assert!(metadata["status"].is_string(), "{metadata}");
    assert!(
        metadata["lastOplogIndex"].as_u64().unwrap() >= 3,
        "{metadata}"
    );

    server.start_kill().unwrap();
    server.wait().await.unwrap();
}

/// `--show-claims` shows the verified claims of a signed-in user on every output of the oplog
/// that is not obfuscated: the text output, the JSON output, one page, the HTML export, the live
/// viewer and the MCP `agent_oplog` tool. `invocation get` also shows them, in its JSON and
/// text outputs. Each structured output gives the claims as a JSON object. Without the flag, no
/// output shows claims.
#[test]
#[timeout("20 minutes")]
async fn test_agent_oplog_shows_claims_on_request_on_every_output() {
    use crate::app::mcp_serve::{call, mcp_client, structured};

    let mut ctx = TestContext::new();
    ctx.start_server().await;
    let app_name = "oplog-claims";
    assert!(
        ctx.cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
            .await
            .success_or_dump()
    );
    ctx.cd(app_name);

    // The `increment` route asks for a signed-in user. The deployment reads the session of the
    // user from a test header, so the test needs no identity provider.
    let source_path = ctx.cwd_path_join("src/counter_agent.rs");
    let source = fs::read_to_string(&source_path).unwrap();
    let open_route = r#"#[endpoint(post = "/increment")]"#;
    assert!(source.contains(open_route), "{source}");
    fs::write_str(
        &source_path,
        source.replace(
            open_route,
            r#"#[endpoint(post = "/increment", auth = true)]"#,
        ),
    )
    .unwrap();
    let manifest_path = ctx.cwd_path_join("golem.yaml");
    let mut manifest: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["localServer"]["customRequestPort"] = ctx.custom_request_port().into();
    manifest["httpApi"]["deployments"]["local"][0]["agents"]["CounterAgent"]["testSessionHeaderName"] =
        "x-test-session".into();
    fs::write_str(&manifest_path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    assert!(ctx.cli([cmd::DEPLOY, flag::YES]).await.success_or_dump());

    // The user `bob` calls the route. The route creates the agent and invokes `increment`.
    let hostname = format!("{app_name}.localhost");
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(&hostname, "127.0.0.1:0".parse().unwrap())
        .build()
        .unwrap();
    let response = client
        .post(format!(
            "http://{hostname}:{}/counters/claims/increment",
            ctx.custom_request_port()
        ))
        .header("x-test-session", r#"{"subject":"bob"}"#)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}: {}",
        response.status(),
        response.text().await.unwrap()
    );
    let agent = "CounterAgent(\"claims\")";

    // The claims of the original caller of each `agent.oplog` document in `entries`.
    fn claims_of(entries: &[serde_json::Value]) -> Vec<&serde_json::Value> {
        entries
            .iter()
            .filter_map(|entry| entry.pointer("/entry/invocation/caller/original/claims"))
            .collect()
    }
    // With the flag, at least one entry holds the claims of `bob`, as an object.
    fn assert_shown(output: &str, entries: &[serde_json::Value]) {
        let claims = claims_of(entries);
        assert!(!claims.is_empty(), "{output}: no claims in {entries:?}");
        for claims in claims {
            assert!(claims.is_object(), "{output}: {claims}");
            assert_eq!(claims["sub"], "bob", "{output}: {claims}");
            assert_eq!(claims["iss"], "http://test-idp.com", "{output}: {claims}");
        }
    }
    // Without the flag, the user is there, and no entry holds claims.
    fn assert_hidden(output: &str, entries: &[serde_json::Value]) {
        assert!(
            entries.iter().any(|entry| {
                entry.pointer("/entry/invocation/caller/original/kind")
                    == Some(&serde_json::json!("user"))
            }),
            "{output}: no user caller in {entries:?}"
        );
        assert!(claims_of(entries).is_empty(), "{output}: {entries:?}");
    }

    // Text output.
    let text = ctx.cli([cmd::AGENT, "oplog", agent, "--show-claims"]).await;
    assert!(text.success_or_dump());
    let text = text.stdout_text();
    assert!(
        text.contains("original caller:   user bob (http://test-idp.com)"),
        "{text}"
    );
    assert!(text.contains("claims:"), "{text}");
    assert!(text.contains(r#""sub":"bob""#), "{text}");
    let text = ctx.cli([cmd::AGENT, "oplog", agent]).await;
    assert!(text.success_or_dump());
    let text = text.stdout_text();
    assert!(
        text.contains("original caller:   user bob (http://test-idp.com)"),
        "{text}"
    );
    assert!(!text.contains("claims:"), "{text}");

    // JSON output: the stream of entries.
    let json = |show_claims: bool| {
        let ctx = &ctx;
        async move {
            let mut args = vec![cmd::AGENT, "oplog", agent, flag::FORMAT, "json"];
            if show_claims {
                args.push("--show-claims");
            }
            let outputs = ctx.cli(args).await;
            assert!(outputs.success_or_dump());
            outputs.stdout_json::<serde_json::Value>()
        }
    };
    assert_shown("json", &json(true).await);
    assert_hidden("json", &json(false).await);

    // JSON output: one page.
    let page = |show_claims: bool| {
        let ctx = &ctx;
        async move {
            let mut args = vec![cmd::AGENT, "oplog", agent, "--page", flag::FORMAT, "json"];
            if show_claims {
                args.push("--show-claims");
            }
            let outputs = ctx.cli(args).await;
            assert!(outputs.success_or_dump());
            let mut documents = outputs.stdout_json::<serde_json::Value>();
            assert_eq!(documents.len(), 1);
            documents.remove(0)["entries"].as_array().unwrap().clone()
        }
    };
    assert_shown("page", &page(true).await);
    assert_hidden("page", &page(false).await);

    // HTML export.
    let html = |show_claims: bool| {
        let ctx = &ctx;
        async move {
            let path = ctx.cwd_path_join(format!("viewer/oplog-{show_claims}.html"));
            let mut args = vec![cmd::AGENT, "oplog", agent, "--html", path.to_str().unwrap()];
            if show_claims {
                args.push("--show-claims");
            }
            assert!(ctx.cli(args).await.success_or_dump());
            let document = embedded_oplog_viewer_document(&fs::read_to_string(&path).unwrap());
            document["entries"].as_array().unwrap().clone()
        }
    };
    assert_shown("html", &html(true).await);
    assert_hidden("html", &html(false).await);

    // Live viewer.
    let served = |show_claims: bool| {
        let ctx = &ctx;
        async move {
            let mut args = vec![
                cmd::AGENT,
                "oplog",
                agent,
                "--serve",
                "--port",
                "0",
                "--no-open",
            ];
            if show_claims {
                args.push("--show-claims");
            }
            let (mut server, serving_line) = ctx
                .cli_process_after_line(args, "Serving oplog viewer at")
                .await;
            let url = serving_line[serving_line.find("http://").unwrap()..]
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            let page: serde_json::Value = reqwest::get(format!("{url}api/oplog"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            server.start_kill().unwrap();
            server.wait().await.unwrap();
            page["entries"].as_array().unwrap().clone()
        }
    };
    assert_shown("serve", &served(true).await);
    assert_hidden("serve", &served(false).await);

    // MCP tool.
    let mcp = mcp_client(&ctx, &[]).await;
    let tool = |show_claims: bool| {
        let mcp = &mcp;
        async move {
            let mut arguments = serde_json::json!({"agent_id": agent});
            if show_claims {
                arguments["show_claims"] = true.into();
            }
            let result = call(mcp, "agent_oplog", arguments).await;
            structured(&result)["entries"].as_array().unwrap().clone()
        }
    };
    assert_shown("mcp", &tool(true).await);
    assert_hidden("mcp", &tool(false).await);
    mcp.cancel().await.unwrap();

    // An obfuscated export refuses the flag.
    let refused = ctx
        .cli([cmd::AGENT, "oplog", agent, "--show-claims", "--obfuscate"])
        .await;
    assert!(!refused.success());

    // `invocation get` of the invocation of `bob`.
    let listed = ctx
        .cli([
            flag::FORMAT,
            "json",
            "invocation",
            cmd::LIST,
            "--agent",
            agent,
        ])
        .await;
    assert!(listed.success_or_dump());
    let listed = listed.stdout_json::<serde_json::Value>().remove(0);
    let invocation_id = listed["invocations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|invocation| invocation["operation"] == "increment")
        .unwrap_or_else(|| panic!("no increment invocation in {listed}"))["invocationId"]
        .as_str()
        .unwrap()
        .to_string();
    let invocation_id = invocation_id.as_str();
    let original_caller = |show_claims: bool| {
        let ctx = &ctx;
        async move {
            let mut args = vec![flag::FORMAT, "json", "invocation", cmd::GET, invocation_id];
            if show_claims {
                args.push("--show-claims");
            }
            let outputs = ctx.cli(args).await;
            assert!(outputs.success_or_dump());
            outputs.stdout_json::<serde_json::Value>().remove(0)["caller"]["original"].clone()
        }
    };
    let shown = original_caller(true).await;
    assert_eq!(shown["kind"], "user", "{shown}");
    assert!(shown["claims"].is_object(), "{shown}");
    assert_eq!(shown["claims"]["sub"], "bob", "{shown}");
    assert_eq!(shown["claims"]["iss"], "http://test-idp.com", "{shown}");
    let hidden = original_caller(false).await;
    assert_eq!(hidden["kind"], "user", "{hidden}");
    assert!(hidden.get("claims").is_none(), "{hidden}");

    let text = ctx
        .cli(["invocation", cmd::GET, invocation_id, "--show-claims"])
        .await;
    assert!(text.success_or_dump());
    let text = text.stdout_text();
    assert!(
        text.contains("original caller:   user bob (http://test-idp.com)"),
        "{text}"
    );
    assert!(text.contains(r#""sub":"bob""#), "{text}");
    let text = ctx.cli(["invocation", cmd::GET, invocation_id]).await;
    assert!(text.success_or_dump());
    let text = text.stdout_text();
    assert!(
        text.contains("original caller:   user bob (http://test-idp.com)"),
        "{text}"
    );
    assert!(!text.contains("claims:"), "{text}");
}

/// `agent delete` asks before the delete request. A shell that cannot answer refuses, and the
/// agent stays; `--yes` answers the question.
#[test]
#[timeout("10 minutes")]
async fn agent_delete_asks_before_it_deletes() {
    let ctx = super::mcp_serve::counters_context(&["local"]).await;
    let agent = r#"Counter("delete-asks")"#;
    super::mcp_serve::invoke(&ctx, "local", agent).await;
    let get = async || ctx.cli(["-E", "local", cmd::AGENT, "get", agent]).await;

    let refused = ctx.cli(["-E", "local", cmd::AGENT, "delete", agent]).await;
    assert!(!refused.success(), "an unanswered delete succeeded");
    assert!(
        refused.stdout_contains("--yes"),
        "{}",
        refused.stdout_text()
    );
    assert!(
        get().await.success_or_dump(),
        "an unanswered delete deleted the agent"
    );

    let deleted = ctx
        .cli([flag::YES, "-E", "local", cmd::AGENT, "delete", agent])
        .await;
    assert!(deleted.success_or_dump());
    let missing = get().await;
    assert!(
        !missing.success(),
        "the agent is still there after the delete"
    );
}

/// The ID of the running `EphemeralCounter` that is not in `earlier`. An ephemeral agent has no
/// key, so its ID is the only address that reaches it. A listing can still show the agent of an
/// earlier run as running, so the caller names those agents.
async fn running_ephemeral_counter(ctx: &TestContext, earlier: &[String]) -> String {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let outputs = ctx
                .cli([
                    "-E",
                    "local",
                    cmd::AGENT,
                    cmd::LIST,
                    "EphemeralCounter",
                    "--mode",
                    "ephemeral",
                    flag::FORMAT,
                    "json",
                ])
                .await;
            let running = outputs
                .stdout_json::<serde_json::Value>()
                .into_iter()
                .flat_map(|listing| listing["agents"].as_array().cloned().unwrap_or_default())
                .find(|agent| {
                    agent["status"] == "Running"
                        && !earlier.iter().any(|id| agent["agentId"] == id.as_str())
                });
            if let Some(agent) = running {
                return agent["agentId"].as_str().unwrap().to_string();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the ephemeral invocation did not start")
}

/// Runs `simulate-crash` on a new running ephemeral agent, with `--yes` or without it, and
/// returns the agent's ID and the output of its invocation. The invocation runs until the test
/// releases it after the crash command returns, so a crash request that the command sent at any
/// point reached a running agent. An ephemeral agent is fail-stop, so such a crash fails the
/// invocation; without a crash, the released invocation succeeds. `earlier` names the agents of
/// earlier runs.
async fn crash_a_running_ephemeral_agent(
    ctx: &TestContext,
    yes: bool,
    earlier: &[String],
) -> (String, Output) {
    let agent = format!(r#"EphemeralCounter("crash-asks-{yes}")"#);
    let gate_name = format!(r#""crash-gate-{yes}""#);
    let gate = format!("Counter({gate_name})");
    let invocation = ctx.cli([
        "-E",
        "local",
        cmd::AGENT,
        cmd::INVOKE,
        &agent,
        "spin_until_released",
        &gate_name,
        "300000",
        "--no-stream",
    ]);
    let crash = async {
        let agent_id = running_ephemeral_counter(ctx, earlier).await;
        let mut args = vec![
            "-E",
            "local",
            cmd::AGENT,
            "simulate-crash",
            &agent_id,
            flag::FORMAT,
            "json",
        ];
        if yes {
            args.insert(0, flag::YES);
        }
        let crash = ctx.cli(args).await;
        let release = ctx
            .cli(["-E", "local", cmd::AGENT, cmd::INVOKE, &gate, "increment"])
            .await;
        assert!(release.success_or_dump(), "the release failed");
        (agent_id.clone(), crash)
    };
    let (invocation, (agent_id, crash)) = tokio::join!(invocation, crash);
    let reported = crash
        .stdout_text()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|document| document["$type"] == "agent.simulate-crash")
        .count();
    if yes {
        assert!(crash.success_or_dump(), "the answered crash failed");
        assert_eq!(reported, 1);
    } else {
        assert!(!crash.success(), "an unanswered crash succeeded");
        assert!(
            crash.stdout_contains("--yes") || crash.stderr_contains("--yes"),
            "{}\n{}",
            crash.stdout_text(),
            crash.stderr_text()
        );
        assert_eq!(reported, 0, "an unanswered crash reported a crash");
    }
    (agent_id, invocation)
}

/// `agent simulate-crash` asks before the crash request. A shell that cannot answer refuses,
/// and the running agent's invocation succeeds; `--yes` answers the question, the crash goes
/// through, and the invocation fails.
#[test]
#[timeout("10 minutes")]
async fn agent_simulate_crash_asks_before_it_crashes() {
    let ctx = super::mcp_serve::counters_context(&["local"]).await;

    let (refused, invocation) = crash_a_running_ephemeral_agent(&ctx, false, &[]).await;
    assert!(
        invocation.success_or_dump(),
        "an unanswered crash failed the invocation"
    );
    let (_, invocation) = crash_a_running_ephemeral_agent(&ctx, true, &[refused]).await;
    assert!(
        !invocation.success(),
        "an answered crash of a running ephemeral agent did not fail its invocation"
    );
    // A restart, not a plain interrupt, ends a running ephemeral invocation with this error.
    assert!(
        invocation.stdout_contains("ephemeral agent cannot be restarted")
            || invocation.stderr_contains("ephemeral agent cannot be restarted"),
        "{}\n{}",
        invocation.stdout_text(),
        invocation.stderr_text()
    );
}
