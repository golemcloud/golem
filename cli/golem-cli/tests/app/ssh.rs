// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use super::builtin_bash::{self, OWNER, invoke};
use super::{CLOSED_OUTPUT_EXIT, InteractiveSession, Output, RawOutput, TestContext};
use golem_cli::fs;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use test_r::{test, timeout};

const BASH_ONLY: &str = r#"BashOnlyOwner("isolated")"#;

const DENIED_FILES: &str = r#"DeniedFilesOwner("denied")"#;
const MARKER: &str = "\u{276f}";

// Runs `golem ssh` with piped input: the commands are read from it and stdout carries only the
// scripts' output.
// The sessions here are a person's, whatever runs the tests: in an AI agent's environment every
// session would otherwise be a plain one.
async fn context() -> TestContext {
    let mut ctx = builtin_bash::context().await;
    ctx.add_env_var("GOLEM_CLI_AGENT_HINTS", "0");
    ctx
}

async fn ssh(ctx: &TestContext, args: &[&str], input: &str) -> RawOutput {
    let mut command = vec!["ssh"];
    command.extend(args);
    tokio::time::timeout(
        Duration::from_secs(180),
        ctx.cli_with_input(command, input.as_bytes()),
    )
    .await
    .expect("golem ssh did not finish")
}

fn status(output: &RawOutput) -> i32 {
    output
        .exit_code()
        .expect("golem ssh was killed by a signal")
}

fn assert_output(output: &RawOutput, status_code: i32, stdout: &str, stderr: &str) {
    assert_eq!(
        (status(output), output.stdout_text(), output.stderr_text()),
        (status_code, stdout.to_string(), stderr.to_string())
    );
}

fn assert_not_run(output: &RawOutput, diagnostic: &str) {
    assert_eq!(status(output), 255, "{}", output.stderr_text());
    assert_eq!(output.stdout_text(), "");
    assert!(
        output.stderr_text().contains(diagnostic),
        "{}",
        output.stderr_text()
    );
}

// A terminal answers the line editor's cursor-position query before each prompt; the PTY does
// not, so the test answers it.
fn answer_cursor_query(session: &mut dyn InteractiveSession) -> anyhow::Result<()> {
    session.expect_str("\x1b[6n")?;
    session.send("\x1b[1;1R")
}

// Types a line and presses Enter.
fn enter(session: &mut dyn InteractiveSession, line: &str) -> anyhow::Result<()> {
    session.send(&format!("{line}\r"))
}

// Runs the CLI synchronously with the test context's configuration, for use while an
// interactive session holds the test thread.
struct BlockingCli {
    path: PathBuf,
    config_dir: PathBuf,
    working_dir: PathBuf,
    env: HashMap<String, String>,
}

impl BlockingCli {
    fn new(ctx: &TestContext) -> Self {
        Self {
            path: ctx.golem_cli_path.clone(),
            config_dir: ctx.config_dir.path().to_path_buf(),
            working_dir: fs::absolute_lexical_path(&ctx.working_dir).unwrap(),
            env: ctx.env.clone(),
        }
    }

    fn run(&self, args: &[&str]) -> anyhow::Result<String> {
        let output = std::process::Command::new(&self.path)
            .arg("--config-dir")
            .arg(&self.config_dir)
            .args(args)
            .env_remove("GOLEM_BUILTIN_LOCAL_URL")
            .envs(&self.env)
            .current_dir(&self.working_dir)
            .stdin(Stdio::null())
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[cfg(unix)]
mod unix_process {
    use super::*;

    impl BlockingCli {
        // Runs the CLI with `input` on stdin and a stdout that takes nothing more: a socket that is
        // full and does not wait. Gives the exit status and what was written to stderr.
        pub(super) fn run_with_full_stdout(
            &self,
            args: &[&str],
            input: &str,
        ) -> anyhow::Result<(i32, String)> {
            use std::io::Write;
            use std::os::fd::OwnedFd;
            use std::os::unix::net::UnixStream;

            // The other end stays open and unread until the CLI has exited.
            let (mut full, _unread) = UnixStream::pair()?;
            full.set_nonblocking(true)?;
            for size in [4096, 1] {
                while full.write(&vec![0u8; size]).is_ok() {}
            }
            let mut child = std::process::Command::new(&self.path)
                .arg("--config-dir")
                .arg(&self.config_dir)
                .args(args)
                .env_remove("GOLEM_BUILTIN_LOCAL_URL")
                .envs(&self.env)
                .current_dir(&self.working_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(OwnedFd::from(full)))
                .stderr(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .expect("stdin is piped")
                .write_all(input.as_bytes())?;
            let output = child.wait_with_output()?;
            Ok((
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }

        // Runs the CLI, sends it an interrupt after `wait`, and gives its exit status and stdout.
        pub(super) fn run_and_interrupt(
            &self,
            args: &[&str],
            wait: Duration,
        ) -> anyhow::Result<(i32, String)> {
            let child = std::process::Command::new(&self.path)
                .arg("--config-dir")
                .arg(&self.config_dir)
                .args(args)
                .env_remove("GOLEM_BUILTIN_LOCAL_URL")
                .envs(&self.env)
                .current_dir(&self.working_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            std::thread::sleep(wait);
            let sent = std::process::Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()?;
            anyhow::ensure!(sent.success(), "the interrupt was not sent");
            let output = child.wait_with_output()?;
            Ok((
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ))
        }

        // Runs the CLI with `input` on stdin, or with nothing to read, and a stdout that takes
        // nothing and waits: a full socket that nobody reads. Sends an interrupt after `wait`.
        // Gives the exit status, or none when the CLI has not exited `limit` after the interrupt;
        // it is then killed. Also gives what the CLI wrote to stderr.
        pub(super) fn interrupt_with_unread_stdout(
            &self,
            args: &[&str],
            input: Option<&str>,
            wait: Duration,
            limit: Duration,
        ) -> anyhow::Result<(Option<i32>, String)> {
            use std::io::{Read, Seek, Write};
            use std::os::fd::OwnedFd;
            use std::os::unix::net::UnixStream;

            // The other end stays open and unread until the CLI has exited.
            let (mut full, _unread) = UnixStream::pair()?;
            full.set_nonblocking(true)?;
            for size in [4096, 1] {
                while full.write(&vec![0u8; size]).is_ok() {}
            }
            full.set_nonblocking(false)?;
            let mut stderr = tempfile::tempfile()?;
            let mut child = std::process::Command::new(&self.path)
                .arg("--config-dir")
                .arg(&self.config_dir)
                .args(args)
                .env_remove("GOLEM_BUILTIN_LOCAL_URL")
                .envs(&self.env)
                .current_dir(&self.working_dir)
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::from(OwnedFd::from(full)))
                .stderr(stderr.try_clone()?)
                .spawn()?;
            if let Some(input) = input {
                child
                    .stdin
                    .take()
                    .expect("stdin is piped")
                    .write_all(input.as_bytes())?;
            }
            std::thread::sleep(wait);
            let sent = std::process::Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()?;
            anyhow::ensure!(sent.success(), "the interrupt was not sent");
            let deadline = std::time::Instant::now() + limit;
            let code = loop {
                if let Some(status) = child.try_wait()? {
                    break Some(status.code().unwrap_or(-1));
                }
                if std::time::Instant::now() >= deadline {
                    child.kill()?;
                    child.wait()?;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            let mut written = String::new();
            stderr.rewind()?;
            stderr.read_to_string(&mut written)?;
            Ok((code, written))
        }

        // Runs the CLI in a terminal, as `cli_interactive` does, but with its stdout sent to the
        // file at `stdout` when one is given. Gives the exit status once `session_fn` has seen the
        // session end. A session that `session_fn` gives up on is killed.
        pub(super) fn ssh_in_terminal(
            &self,
            args: &[&str],
            stdout: Option<&std::path::Path>,
            session_fn: impl FnOnce(&mut dyn InteractiveSession) -> anyhow::Result<()>,
        ) -> anyhow::Result<i32> {
            use expectrl::process::unix::{Signal, WaitStatus};

            let mut command = match stdout {
                Some(path) => {
                    let mut command = std::process::Command::new("sh");
                    command
                        .args(["-c", r#"out=$1; shift; exec "$@" >"$out""#, "sh"])
                        .arg(path)
                        .arg(&self.path);
                    command
                }
                None => std::process::Command::new(&self.path),
            };
            command
                .arg("--config-dir")
                .arg(&self.config_dir)
                .args(args)
                .env_remove("GOLEM_BUILTIN_LOCAL_URL")
                .envs(&self.env)
                .env("TERM", "xterm-256color")
                .current_dir(&self.working_dir);
            let session = expectrl::Session::spawn(command)?;
            let mut session = expectrl::session::log(session, std::io::stdout())?;
            if let Err(error) = session_fn(&mut session as &mut dyn InteractiveSession) {
                let _ = session.get_process_mut().signal(Signal::SIGKILL);
                let _ = session.get_process().wait();
                return Err(error);
            }
            match session.get_process().wait()? {
                WaitStatus::Exited(_, code) => Ok(code),
                status => anyhow::bail!("golem ssh did not exit: {status:?}"),
            }
        }
    }
}

/// The reader of the output of `golem ssh -c` takes the first bytes and leaves while the command
/// goes on printing. The end of the process comes from the failed write of that output.
#[test]
#[timeout("20 minutes")]
async fn a_reader_that_leaves_the_output_of_ssh_ends_the_command_with_the_exit_code_of_sigpipe() {
    let ctx = context().await;

    let output = tokio::time::timeout(
        Duration::from_secs(90),
        ctx.cli_closing_stdout_after_bytes(
            [
                "ssh",
                OWNER,
                "-c",
                "i=0; while [ $i -lt 20000 ]; do echo output-line-for-the-reader-that-leaves-$i; i=$((i+1)); done",
            ],
            16,
        ),
    )
    .await
    .expect("golem ssh kept running after the reader had left");
    assert_eq!(
        output.exit_code(),
        Some(CLOSED_OUTPUT_EXIT),
        "golem ssh after the reader left did not end with the exit code of SIGPIPE: {}",
        output.stderr_text()
    );
    assert!(!output.stderr_text().contains("panicked"));
    assert!(!output.stderr_text().contains("Broken pipe"));
}

#[test]
#[timeout("20 minutes")]
async fn ssh_validates_the_tool_before_running() {
    let ctx = context().await;

    // The default `bash` binding of an existing agent connects and runs.
    let connected = ssh(&ctx, &[OWNER, "-c", "printf ok"], "").await;
    assert_output(&connected, 0, "ok", "");

    // A missing agent is reported, not created: a second attempt fails the same way.
    for _ in 0..2 {
        let missing = ssh(&ctx, &[r#"BashOwner("missing")"#, "-c", "true"], "").await;
        assert_not_run(&missing, "not found");
    }

    // A tool that the environment does not declare is refused as such.
    let absent = ssh(&ctx, &[BASH_ONLY, "--tool", "absent", "-c", "true"], "").await;
    assert_not_run(&absent, "`absent` is not bound to");

    // An operator can select a declaration the guest cannot reach. Its contract still has to
    // provide bash's run command.
    let unreachable = ssh(&ctx, &[BASH_ONLY, "--tool", "fixture", "-c", "true"], "").await;
    assert_not_run(&unreachable, "is not a compatible bash tool");

    // A bound tool that does not offer bash's `run` is refused before anything is submitted.
    let incompatible = ssh(
        &ctx,
        &[
            OWNER,
            "--tool",
            "fixture",
            "-c",
            "mkdir -p /tmp/ssh && printf ran >/tmp/ssh/marker",
        ],
        "",
    )
    .await;
    assert_not_run(&incompatible, "is not a compatible bash tool");
    let marker = invoke(&ctx, OWNER, "", "test ! -e /tmp/ssh/marker").await;
    assert_eq!(marker.exit_code, 0, "{marker:?}");
}

#[test]
#[timeout("20 minutes")]
async fn ssh_requires_a_bash_declaration_unless_default_tools_are_off() {
    let mut ctx =
        builtin_bash::context_without_bash_in_the_manifest("tools:\n      defaults: []").await;
    ctx.add_env_var("GOLEM_CLI_AGENT_HINTS", "0");

    // With the default tools off there is no bash to connect to.
    let off = ssh(&ctx, &[OWNER, "-c", "printf ok"], "").await;
    assert_not_run(&off, "`bash` is not bound to");

    let says =
        |output: &Output, text: &str| output.stdout_contains(text) || output.stderr_contains(text);

    builtin_bash::write_manifest_without_bash(&ctx, "", "");
    let missing = ctx.cli(["deploy", "--plan"]).await;
    assert!(!missing.success());
    assert!(says(&missing, "bash"));
    assert!(says(&missing, "declaration"));

    let bash = format!(
        "bash:\n    release:\n      account: {}\n      name: bash\n      version: {:?}\n    filesystemAccess: allowed",
        golem_common::model::tool::BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL,
        golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION,
    );
    builtin_bash::write_manifest_without_bash(&ctx, &bash, "");
    let planned = ctx.cli(["deploy", "--plan"]).await;
    assert!(planned.success_or_dump());
    assert!(says(&planned, "environment tool grant reconciliation"));
    assert!(says(&planned, "Planning stopped"));

    // The explicit declaration supplies the tool selected by both existing owners.
    let deployed = builtin_bash::deploy(&ctx).await;
    assert!(says(&deployed, "environment tool grant reconciliation"));
    assert!(says(&deployed, "environment tool grant setup"));
    assert!(deployed.stdout_contains("filesystemAccess: allowed"));
    for owner in [OWNER, BASH_ONLY] {
        let on = ssh(&ctx, &[owner, "-c", "printf ok"], "").await;
        assert_output(&on, 0, "ok", "");
    }

    // The tool has the agent's files: it reads what the sibling tool wrote for the same owner.
    let shared = ssh(
        &ctx,
        &[
            OWNER,
            "-c",
            "mkdir -p /tmp/default && fixture write /tmp/default/one via-sibling >/dev/null && cat /tmp/default/one",
        ],
        "",
    )
    .await;
    assert_output(&shared, 0, "via-sibling", "");

    // The grant is made once: a later deployment has nothing to say about the tool.
    let again = builtin_bash::deploy(&ctx).await;
    assert!(!again.stdout_contains("default tool"));

    let declaration_revision = async || {
        let output = ctx.cli(["--format", "json", "tool", "get", "bash"]).await;
        assert!(output.success_or_dump());
        output.stdout_json::<serde_json::Value>().pop().unwrap()["tool"]["declarationRevision"]
            .clone()
    };
    let unrestricted_revision = declaration_revision().await;

    // Declaration scopes apply to every caller, including the owner that inherits defaults.
    let limited_bash = format!("{bash}\n    secretKeysReadable: []\n    secretKeysRevealable: []");
    builtin_bash::write_manifest_without_bash(
        &ctx,
        &limited_bash,
        "tools:\n      defaults: [bash]",
    );
    let limited = builtin_bash::deploy(&ctx).await;
    assert!(limited.stdout_contains("kind: keys"));
    assert!(!limited.stdout_contains("default tool"));
    let limited_revision = declaration_revision().await;
    assert_ne!(limited_revision, unrestricted_revision);
    for owner in [OWNER, BASH_ONLY] {
        let on = ssh(&ctx, &[owner, "-c", "printf ok"], "").await;
        assert_output(&on, 0, "ok", "");
    }

    // A declaration preset cannot broaden the empty base scope.
    let narrowed_bash = format!(
        "{limited_bash}\n    presets:\n      app-env:local:\n        secretKeysReadable: [credentials.github.token]"
    );
    builtin_bash::write_manifest_without_bash(&ctx, &narrowed_bash, "");
    builtin_bash::deploy(&ctx).await;
    assert_eq!(declaration_revision().await, limited_revision);
    for owner in [OWNER, BASH_ONLY] {
        let on = ssh(&ctx, &[owner, "-c", "printf ok"], "").await;
        assert_output(&on, 0, "ok", "");
    }
}

#[test]
#[timeout("20 minutes")]
async fn ssh_runs_commands_in_order_and_idles_without_holding_the_owner() {
    let ctx = context().await;
    let other = BlockingCli::new(&ctx);

    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        session.expect_str("Connected to")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;

        enter(
            session,
            "mkdir -p /tmp/ssh-order && cd /tmp/ssh-order && echo first",
        )?;
        session.expect_str("first")?;
        answer_cursor_query(session)?;
        // The prompt shows the directory the command ended in.
        session.expect_str("/tmp/ssh-order")?;
        enter(session, "echo second; exit 7")?;
        session.expect_str("second")?;
        answer_cursor_query(session)?;
        // `$?` cannot reach the next command, so the prompt shows the status.
        session.expect_str("[7]")?;

        // Waiting at the prompt holds nothing open on the agent: other calls on it complete.
        let name = other.run(&["agent", "invoke", OWNER, "name"])?;
        anyhow::ensure!(name.contains("acceptance"), "{name}");
        let direct = other.run(&[
            "--format",
            "json",
            "tool",
            "invoke",
            "--agent",
            OWNER,
            "--stdout",
            "--stderr",
            "bash",
            "--",
            "run",
            "--",
            "printf idle",
        ])?;
        anyhow::ensure!(direct.contains("idle"), "{direct}");

        // Ctrl+C clears the line being typed; nothing is submitted.
        session.send("echo discarded")?;
        session.send("\u{3}")?;
        answer_cursor_query(session)?;
        enter(session, "pwd")?;
        session.expect_regex("\r\n/tmp/ssh-order\r\n")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // A terminal that does not answer the cursor-position query in time still gets plain line
    // input, and its late answer does not reach the next command.
    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(60)));
        session.expect_str(MARKER)?;
        session.send("\x1b[1;1R")?;
        enter(session, "pwd")?;
        session.expect_str("/\r\n")?;
        session.expect_str(&format!("/ {MARKER}"))?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;
}

#[test]
#[timeout("20 minutes")]
async fn ssh_is_plain_for_an_ai_agent() {
    let mut ctx = context().await;
    // Colours are on, as for a person at this terminal, and an AI agent is driving it.
    ctx.env_mut().remove("NO_COLOR");
    ctx.add_env_var("GOLEM_CLI_AGENT_HINTS", "1");
    let (address, mut arrived, stop, server) = builtin_bash::checkpoint_server().await;
    let other = BlockingCli::new(&ctx);
    let runtime = tokio::runtime::Handle::current();

    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(60)));
        // The line before it is the CLI's own, coloured as for any command. From the session's
        // first line on there is no escape sequence: no colour, and no question to the terminal,
        // which this one never answers.
        session.expect_str("Connected to")?;
        session.expect_regex(&format!("^[^\x1b]*{MARKER} "))?;
        // Slow enough for the running line, which is not drawn: the command's output and the
        // next prompt follow what was typed, with at most the terminal's own echo before them.
        enter(session, "sleep 2; echo plain")?;
        session.expect_regex(&format!(
            "^(sleep 2; echo plain\r\n)?plain\r\n[^\x1b\r]*{MARKER} "
        ))?;
        enter(session, "cd /nowhere")?;
        session.expect_regex(&format!("^[^\x1b]*\\[1\\] {MARKER} "))?;

        // `tools` asks bash for its command names. While another call waits at its checkpoint,
        // the agent is busy and that question gets no answer in time. Once that call has ended,
        // the next `tools` asks again, with no command run in between.
        let mut busy = runtime.spawn_blocking(move || {
            let script = format!("fixture checkpoint /ssh-plain-tools {address}");
            other.run(&[
                "--yes", "tool", "invoke", "--agent", OWNER, "--stdout", "--stderr", "bash", "--",
                "run", "--", &script,
            ])
        });
        let checkpoint = runtime.block_on(async {
            tokio::select! {
                arrival = builtin_bash::next_arrival(&mut arrived) => Ok(arrival),
                result = &mut busy => {
                    let output = result??;
                    anyhow::bail!("the competing call finished before reaching its checkpoint: {output}")
                }
            }
        })?;
        enter(session, "tools")?;
        session.expect_str("the agent did not list its commands")?;
        checkpoint
            .release
            .send(())
            .expect("the competing call's checkpoint request was abandoned");
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(120), busy)
                .await
                .expect("the competing call did not finish after its checkpoint was released")
        })??;
        enter(session, "tools")?;
        session.expect_regex(r"  bash[^\r\n]*\r\n")?;
        session.expect_str("Run `NAME --help`")?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;
    stop.send(()).unwrap();
    server.await.unwrap();
}

#[test]
#[timeout("20 minutes")]
async fn ssh_carries_only_the_directory() {
    let ctx = context().await;

    let output = ssh(
        &ctx,
        &[OWNER],
        concat!(
            "mkdir -p /tmp/ssh-carry && cd /tmp/ssh-carry\n",
            "pwd\n",
            "X=kept; f() { echo fn; }; alias a='echo alias'; set -o noglob\n",
            "echo \"[${X-unset}]\"; type f >/dev/null 2>&1 || echo no-function; ",
            "alias a >/dev/null 2>&1 || echo no-alias; ",
            "case $- in *f*) echo noglob ;; *) echo globbing ;; esac\n",
        ),
    )
    .await;
    assert_output(
        &output,
        0,
        "/tmp/ssh-carry\n[unset]\nno-function\nno-alias\nglobbing\n",
        "",
    );
}

#[test]
#[timeout("20 minutes")]
async fn ssh_piped_input_stops_when_its_directory_is_refused() {
    let ctx = context().await;

    // The remembered directory is removed: the next command is refused before it runs. Piped
    // commands were written for that directory, so none of them runs anywhere else.
    let output = ssh(
        &ctx,
        &[OWNER],
        "mkdir -p /tmp/gone && cd /tmp/gone\nrmdir /tmp/gone\npwd\ntouch ran-elsewhere\npwd\n",
    )
    .await;
    assert_not_run(&output, "`invalid-cwd`");
    assert!(
        output
            .stderr_text()
            .contains("The directory cannot be used, so the commands after this one were not run."),
        "{}",
        output.stderr_text()
    );

    // The same when the directory asked for with `--cwd` is not there.
    let output = ssh(
        &ctx,
        &[OWNER, "--cwd", "/tmp/nowhere"],
        "pwd\ntouch ran-elsewhere\n",
    )
    .await;
    assert_not_run(&output, "`invalid-cwd`");
    let left = invoke(&ctx, OWNER, "/", "ls ran-elsewhere 2>/dev/null; echo done").await;
    assert_eq!(left.stdout, "done\n", "{left:?}");
}

#[cfg(unix)]
mod full_stdout_tests {
    use super::*;
    use test_r::test;

    #[test]
    #[timeout("20 minutes")]
    async fn ssh_piped_input_does_not_report_success_after_losing_output() {
        let ctx = context().await;
        let cli = BlockingCli::new(&ctx);

        // The first command's output cannot be written. The second writes nothing and succeeds,
        // and the session still does not end with success, and says why on stderr.
        let (status, stderr) = tokio::task::spawn_blocking(move || {
            cli.run_with_full_stdout(&["ssh", OWNER], "echo first\ntrue\n")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(status, 1, "{stderr}");
        assert!(
            stderr.contains("the command's output could not be written"),
            "{stderr}"
        );
    }
}

#[test]
#[timeout("20 minutes")]
async fn ssh_piped_lines_run_as_whole_commands() {
    let ctx = context().await;

    // The lines of an `if`, a loop and a here-document are one command each, as bash reads
    // them. A comment line is not a command, and only a line that is `exit` ends the session.
    let output = ssh(
        &ctx,
        &[OWNER],
        concat!(
            "mkdir -p /tmp/ssh-whole && cd /tmp/ssh-whole && : > keep\n",
            "if false; then\n",
            "  rm -v keep\n",
            "fi\n",
            "cat > notes.txt <<EOF\n",
            "rm -v keep\n",
            "EOF\n",
            "for name in a b; do\n",
            "  echo \"item $name\"\n",
            "done\n",
            "ls\n",
            "cat notes.txt\n",
            "false\n",
            "# the status of the line before stands\n",
        ),
    )
    .await;
    assert_output(
        &output,
        1,
        "item a\nitem b\nkeep\nnotes.txt\nrm -v keep\n",
        "",
    );

    let output = ssh(&ctx, &[OWNER], "echo one\nexit 3 # stop here\necho two\n").await;
    assert_output(&output, 3, "one\n", "");
}

#[test]
#[timeout("20 minutes")]
async fn ssh_command_mode_passes_output_and_status_through() {
    let ctx = context().await;

    // Exactly the script's bytes and status; no CLI text on either stream.
    let output = ssh(
        &ctx,
        &[OWNER, "-c", "printf out; printf err >&2; exit 7"],
        "",
    )
    .await;
    assert_output(&output, 7, "out", "err");
    let output = ssh(&ctx, &[OWNER, "-c", "true"], "").await;
    assert_output(&output, 0, "", "");

    // A named tool error means nothing ran: status 255 and a diagnostic naming it.
    let output = ssh(&ctx, &[OWNER, "--cwd", "tmp", "-c", "pwd"], "").await;
    assert_not_run(&output, "`invalid-cwd`");

    // `--timeout` reaches the tool, which stops the script and returns 124.
    let output = ssh(
        &ctx,
        &[
            OWNER,
            "--timeout",
            "1",
            "-c",
            "echo start; while :; do x=1; done",
        ],
        "",
    )
    .await;
    assert_output(
        &output,
        124,
        "start\n",
        "bash: the call exceeded its 1 s time limit\n",
    );
}

#[test]
#[timeout("20 minutes")]
async fn ssh_scripts_reach_sibling_tools_and_shared_files() {
    let ctx = context().await;

    // The same output and status as a direct external invocation of the same script.
    for (owner, script) in [
        (OWNER, "fixture transfer --help"),
        (
            OWNER,
            "printf 'sibling-stream' | fixture transfer 'prefix:' | cat",
        ),
        (
            OWNER,
            "printf '%s' \"$(printf sub | fixture transfer prefix:)\"",
        ),
        (OWNER, "fixture fail"),
        (BASH_ONLY, "fixture fail"),
    ] {
        let through_ssh = ssh(&ctx, &[owner, "-c", script], "").await;
        let direct = invoke(&ctx, owner, "", script).await;
        assert_output(
            &through_ssh,
            i32::from(direct.exit_code),
            &direct.stdout,
            &direct.stderr,
        );
    }

    // Bash and the sibling see the same owner files, whichever way they are reached.
    let written = ssh(
        &ctx,
        &[
            OWNER,
            "-c",
            "mkdir -p /tmp/ssh-shared && fixture write /tmp/ssh-shared/one via-sibling >/dev/null",
        ],
        "",
    )
    .await;
    assert_output(&written, 0, "", "");
    let read = invoke(&ctx, OWNER, "", "cat /tmp/ssh-shared/one").await;
    assert_eq!(read.stdout, "via-sibling", "{read:?}");
    let written = invoke(&ctx, OWNER, "", "printf via-bash >/tmp/ssh-shared/two").await;
    assert_eq!(written.exit_code, 0, "{written:?}");
    let read = ssh(&ctx, &[OWNER, "-c", "fixture read /tmp/ssh-shared/two"], "").await;
    assert_eq!(status(&read), 0, "{}", read.stderr_text());
    assert!(
        read.stdout_text().contains("via-bash"),
        "{}",
        read.stdout_text()
    );
}

// A bound tool is not a child process of the shell, so it gets the shell's directory only
// through an option that declares the `PWD` variable. Git has one.
#[test]
#[timeout("20 minutes")]
async fn ssh_tools_start_in_the_directory_of_the_script() {
    let ctx = context().await;
    let run = |args: Vec<&'static str>| {
        let ctx = &ctx;
        async move { ssh(ctx, &args, "").await }
    };

    // After `cd`, git needs no `-C`; `init`, `add` and `commit` take relative paths from there.
    let committed = run(vec![
        OWNER,
        "-c",
        "mkdir -p /tmp/ssh-cwd/repo && cd /tmp/ssh-cwd/repo && git init -b main . >/dev/null \
         && git config user.name Ada >/dev/null && git config user.email ada@example.com >/dev/null \
         && echo one > a.txt && git add a.txt >/dev/null && git commit -m first >/dev/null \
         && echo two > b.txt && git status --short",
    ])
    .await;
    assert_eq!(status(&committed), 0, "{}", committed.stderr_text());
    assert!(
        committed.stdout_text().contains("?? b.txt") && !committed.stdout_text().contains("a.txt"),
        "{}",
        committed.stdout_text()
    );

    // The same answer with the directory given by the session, by `-C`, and by a relative `-C`.
    let by_path = run(vec![OWNER, "-c", "git -C /tmp/ssh-cwd/repo status --short"]).await;
    assert_eq!(status(&by_path), 0, "{}", by_path.stderr_text());
    assert_eq!(by_path.stdout_text(), committed.stdout_text());
    for args in [
        vec![
            OWNER,
            "--cwd",
            "/tmp/ssh-cwd/repo",
            "-c",
            "git status --short",
        ],
        vec![
            OWNER,
            "--cwd",
            "/tmp/ssh-cwd",
            "-c",
            "git -C repo status --short",
        ],
    ] {
        let output = run(args.clone()).await;
        assert_output(&output, 0, &by_path.stdout_text(), "");
    }

    // Git gets the directory even when it is gone, and says which one it was.
    let gone = run(vec![
        OWNER,
        "-c",
        "mkdir -p /tmp/ssh-cwd/gone && cd /tmp/ssh-cwd/gone && rmdir /tmp/ssh-cwd/gone && git status",
    ])
    .await;
    assert_eq!(status(&gone), 1, "{}", gone.stdout_text());
    assert!(
        gone.stderr_text()
            .contains("working directory does not exist: /tmp/ssh-cwd/gone"),
        "{}",
        gone.stderr_text()
    );

    // A direct invocation has no shell, so it starts at the root and never sees a local path.
    let direct = ctx
        .cli_with_input(
            [
                "--yes",
                "tool",
                "invoke",
                "--agent",
                OWNER,
                "git",
                "--",
                "init",
                "ssh-cwd-direct",
            ],
            &[],
        )
        .await;
    assert!(
        direct.stdout_text().contains("in /ssh-cwd-direct/.git"),
        "{}{}",
        direct.stdout_text(),
        direct.stderr_text()
    );
}

#[test]
#[timeout("20 minutes")]
async fn ssh_reports_denied_operations() {
    let ctx = context().await;
    let script = concat!(
        "mkdir -p /tmp/guarded && printf owner-data >/tmp/guarded/file && ",
        "fixture-denied write /tmp/guarded/file forbidden",
    );

    // With `-c`, the denial is reported with a nonzero status and the process exits.
    let output = ssh(&ctx, &[DENIED_FILES, "-c", script], "").await;
    assert_eq!(status(&output), 23, "{}", output.stderr_text());
    assert!(
        output.stderr_text().starts_with("tool error: file:"),
        "{}",
        output.stderr_text()
    );
    let kept = invoke(&ctx, DENIED_FILES, "", "cat /tmp/guarded/file").await;
    assert_eq!(kept.stdout, "owner-data", "{kept:?}");

    // Interactively, the denial is reported and the session goes on to the next line.
    let output = ssh(&ctx, &[DENIED_FILES], &format!("{script}\necho next\n")).await;
    assert_eq!(status(&output), 0, "{}", output.stderr_text());
    assert_eq!(output.stdout_text(), "next\n");
    assert!(
        output.stderr_text().contains("tool error: file:"),
        "{}",
        output.stderr_text()
    );
}

// A failing sibling's whole stderr reaches the session ahead of the declared error, and the
// session goes on to the next command.
#[test]
#[timeout("20 minutes")]
async fn ssh_presents_a_siblings_stderr() {
    let ctx = context().await;
    let output = ssh(&ctx, &[OWNER], "fixture interleave fail\necho next\n").await;
    assert_output(
        &output,
        0,
        "out-1\nout-2\nnext\n",
        "err-1\nerr-2\ntool error: selected: \"interleave failure\"\n",
    );
}

// The prompt edits like a shell: unfinished input continues on a new line, Tab completes from
// the agent, and a later session recalls what an earlier one ran.
#[test]
#[timeout("20 minutes")]
async fn ssh_prompt_feels_like_a_shell() {
    let ctx = context().await;

    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        session.expect_str("Connected to")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;

        // An open here-document continues on a new line and runs as one command.
        enter(
            session,
            "mkdir -p /tmp/ssh-edit && cd /tmp/ssh-edit && cat > alpha.txt <<EOF",
        )?;
        session.expect_str("\u{b7} ")?;
        enter(session, "first line")?;
        enter(session, "EOF")?;
        answer_cursor_query(session)?;
        session.expect_str("/tmp/ssh-edit")?;

        // Tab completes a path on the agent, from the directory the session is in.
        session.send("cat al\t")?;
        session.expect_str("alpha.txt")?;
        enter(session, "")?;
        session.expect_str("first line")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;

        // Tab completes command names: the shell's own, and the tools bound to the agent.
        session.send("hostn\t")?;
        session.expect_str("hostname")?;
        session.send("\u{3}")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        session.send("fixtu\t")?;
        session.expect_str("fixture")?;
        session.send("\u{3}")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;

        enter(session, "echo recall-$((4800+21))")?;
        session.expect_str("recall-4821")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // A later session on the same agent recalls the last command with Up.
    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        session.send("\x1b[A")?;
        session.expect_str("4800+21")?;
        enter(session, "")?;
        session.expect_str("recall-4821")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // At a prompt, a directory removed from under the session sends it back to where it
    // started, and says so before the next command is typed.
    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "mkdir -p /tmp/ssh-gone && cd /tmp/ssh-gone")?;
        answer_cursor_query(session)?;
        session.expect_str("/tmp/ssh-gone")?;
        enter(session, "rmdir /tmp/ssh-gone")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "printf 'ran-%s\\n' here")?;
        session.expect_str("`invalid-cwd`")?;
        session.expect_str(
            "Continuing from the agent's starting directory; the command was not run.",
        )?;
        answer_cursor_query(session)?;
        session.expect_str("[255]")?;
        enter(session, "printf 'ran-%s\\n' \"$PWD\"")?;
        session.expect_str("ran-/\r\n")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // Two bash calls that sleep on one agent can fail that agent, an executor defect this test
    // must not depend on. So each agent below runs one sleeping command at most, and a quick
    // command first settles the session's own fetch of the command names.

    // A slow command shows the indicator, which is erased before the output is written.
    ctx.cli_interactive(["ssh", DENIED_FILES], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "true")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;

        enter(session, "sleep 2; printf 'sle%s\\n' pt")?;
        session.expect_str("Ctrl+C to stop\x1b[K")?;
        session.expect_str("\x1b[2K")?;
        session.expect_str("slept")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // Ctrl+C stops a running command without ending the session.
    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "true")?;
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;

        enter(session, "sleep 6")?;
        session.expect_str("Ctrl+C to stop\x1b[K")?;
        session.send("\u{3}")?;
        answer_cursor_query(session)?;
        session.expect_str("[130]")?;

        // The session goes on, and the next command does not wait behind the stopped one.
        enter(session, "printf 'aft%s\\n' er")?;
        session.expect_str("after")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // `help` and `tools` are answered by the session itself.
    ctx.cli_interactive(["ssh", OWNER], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "help")?;
        session.expect_str("How this session works")?;
        session.expect_str("exit [N]")?;
        answer_cursor_query(session)?;
        enter(session, "tools")?;
        session.expect_regex(r"  bash[^\r\n]*\r\n  fixture")?;
        session.expect_str("Run `NAME --help`")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // An agent with only bash bound lists only bash.
    ctx.cli_interactive(["ssh", BASH_ONLY], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "tools")?;
        session.expect_regex(r"  bash[^\r\n]*\r\nRun `NAME --help`")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;

    // A declaration that names a tool with another root command is listed by the declaration
    // name, which is the command bash runs.
    ctx.cli_interactive(["ssh", DENIED_FILES], move |session| {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        answer_cursor_query(session)?;
        session.expect_str(MARKER)?;
        enter(session, "tools")?;
        session.expect_regex(r"  bash[^\r\n]*\r\n  fixture-denied[^\r\n]*\r\nRun `NAME --help`")?;
        answer_cursor_query(session)?;
        enter(session, "exit")?;
        session.expect_eof()
    })
    .await;
}

// A stopped command is rebuilt as it ran. Each case stops a command on its own agent, and the
// server is then restarted, so the next command on each agent first rebuilds the agent from its
// oplog, the stopped call included. Each agent then answers, and the files that its stopped script
// wrote are as the first run left them.
#[cfg(unix)]
mod interruption_tests {
    use super::*;
    use test_r::test;

    #[test]
    #[timeout("20 minutes")]
    async fn ssh_stopped_commands_survive_a_rebuild() {
        const SLEEPING: &str = r#"BashOwner("rebuild-sleeping")"#;
        const TWO_SLEEPS: &str = r#"BashOwner("rebuild-two-sleeps")"#;
        const COMPUTING: &str = r#"BashOwner("rebuild-computing")"#;
        const COUNTING: &str = r#"BashOwner("rebuild-counting")"#;
        const PIPELINE: &str = r#"BashOwner("rebuild-pipeline")"#;
        const JOB: &str = r#"BashOwner("rebuild-job")"#;
        const SUBSTITUTION: &str = r#"BashOwner("rebuild-substitution")"#;
        const STATE: &str = "cat /tmp/rebuild/*";

        let mut ctx = context().await;
        let agents = [
            SLEEPING,
            TWO_SLEEPS,
            COMPUTING,
            COUNTING,
            PIPELINE,
            JOB,
            SUBSTITUTION,
        ];
        for agent in agents {
            let made = ctx.cli(["--yes", "agent", "invoke", agent, "name"]).await;
            assert!(made.success_or_dump());
        }

        // A command that waits.
        stop_a_command(
            &ctx,
            SLEEPING,
            "mkdir -p /tmp/rebuild && echo before >/tmp/rebuild/state && sleep 300; \
         echo after >/tmp/rebuild/state",
            None,
            STATE,
            "before\r\n",
        )
        .await;
        // Waits that end, output, and a wait that the stop ends.
        stop_a_command(
            &ctx,
            TWO_SLEEPS,
            "mkdir -p /tmp/rebuild; sleep 0.5; echo first; sleep 0.5; \
         echo second >/tmp/rebuild/state; sleep 300; echo after >/tmp/rebuild/state",
            Some("first\r\n"),
            STATE,
            "second\r\n",
        )
        .await;
        // A command that computes and never waits.
        stop_a_command(
            &ctx,
            COMPUTING,
            "mkdir -p /tmp/rebuild && echo started >/tmp/rebuild/state && while :; do :; done",
            None,
            STATE,
            "started\r\n",
        )
        .await;
        // A command that computes and writes where it is: what it wrote last depends on where the
        // stop met it.
        stop_a_command(
            &ctx,
            COUNTING,
            "mkdir -p /tmp/rebuild; n=0; while :; do n=$((n+1)); \
         if [ $((n % 500)) -eq 0 ]; then echo $n >/tmp/rebuild/state; fi; done",
            None,
            "true",
            "",
        )
        .await;
        // A pipeline whose stages compute.
        stop_a_command(
            &ctx,
            PIPELINE,
            "mkdir -p /tmp/rebuild; n=0; while :; do n=$((n+1)); echo $n; done | \
         while read -r x; do if [ $((x % 200)) -eq 0 ]; then echo $x >/tmp/rebuild/state; fi; done",
            None,
            "true",
            "",
        )
        .await;
        // A job in the background that ends before the stop, next to a command that waits.
        stop_a_command(
            &ctx,
            JOB,
            "mkdir -p /tmp/rebuild; (sleep 1; echo job >/tmp/rebuild/state) & \
         echo front >/tmp/rebuild/front; sleep 300",
            None,
            STATE,
            "front\r\njob\r\n",
        )
        .await;
        // A command substitution that waits, then a wait that the stop ends.
        stop_a_command(
        &ctx,
        SUBSTITUTION,
        "mkdir -p /tmp/rebuild; x=$(sleep 0.5; echo sub); echo $x >/tmp/rebuild/state; sleep 300",
        None,
        STATE,
        "sub\r\n",
    )
    .await;

        // What each stopped script left, before the rebuild.
        let mut before = HashMap::new();
        for agent in agents {
            let state = ssh(&ctx, &[agent, "-c", STATE], "").await;
            assert_eq!(status(&state), 0, "{agent}: {}", state.stderr_text());
            assert!(!state.stdout_text().is_empty(), "{agent} wrote nothing");
            before.insert(agent, state.stdout_text());
        }

        ctx.stop_server().await;
        ctx.start_server().await;

        // The first command on each agent rebuilds it, the stopped call included.
        for agent in agents {
            let state = ssh(&ctx, &[agent, "-c", STATE], "").await;
            assert_eq!(status(&state), 0, "{agent}: {}", state.stderr_text());
            assert_eq!(
                state.stdout_text(),
                before[agent],
                "{agent}: the files after the rebuild"
            );
        }
    }

    // Starts an interactive session, runs `script`, and presses Ctrl+C when the command runs. The
    // command must stop: the session prints `printed`, the prompt shows status 130, and `next` runs
    // at once and prints `expected`. The command itself would run for minutes. All of the output
    // was on the screen when Ctrl+C came, so none of it is lost, and the session exits with 0.
    async fn stop_a_command(
        ctx: &TestContext,
        agent: &'static str,
        script: &'static str,
        printed: Option<&'static str>,
        next: &'static str,
        expected: &'static str,
    ) {
        let cli = BlockingCli::new(ctx);
        let code = tokio::task::spawn_blocking(move || {
            cli.ssh_in_terminal(&["ssh", agent], None, |session| {
                stop_in_session(session, script, printed, next, expected)
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(code, 0, "{agent}: a session that lost output exits with 1");
    }

    fn stop_in_session(
        session: &mut dyn InteractiveSession,
        script: &str,
        printed: Option<&str>,
        next: &str,
        expected: &str,
    ) -> anyhow::Result<()> {
        session.set_expect_timeout(Some(Duration::from_secs(120)));
        // Leave the cursor query unanswered to select plain input. Cancellation and rebuilds
        // do not need the editor, and a late terminal reply must not change these assertions.
        session.expect_str(MARKER)?;
        // A quick command first settles the session's own fetch of the command names.
        enter(session, "true")?;
        session.expect_str(MARKER)?;

        enter(session, script)?;
        // Output appears as the command writes it, before the stop, and the running line
        // gives way to it. Without output, the whole running line shows: "Ctrl+C to stop
        // waiting" is the line of a command that cannot be stopped.
        session.expect_str(printed.unwrap_or("Ctrl+C to stop\x1b[K"))?;
        // The command has started when the stop arrives: a command that is stopped before it
        // starts prints nothing.
        std::thread::sleep(Duration::from_secs(3));
        session.send("\u{3}")?;
        // A stopped command returns within a second. The command itself would run for minutes,
        // so this limit is far from both.
        session.set_expect_timeout(Some(Duration::from_secs(30)));
        session.expect_str("[130]")?;
        session.expect_str(MARKER)?;

        // The next command does not wait behind the stopped one.
        enter(session, next)?;
        session.expect_str(expected)?;
        session.expect_str(MARKER)?;
        enter(session, "exit")?;
        session.expect_eof()
    }

    /// A Ctrl+C during a command whose output waits for a screen or a pipe that does not read
    /// ends `golem ssh` without one more Ctrl+C. With `-c` and with piped input, the first one
    /// ends it. At a prompt the first one stops the command, and the second one ends the session.
    #[test]
    #[timeout("20 minutes")]
    async fn ssh_ctrl_c_ends_a_command_whose_output_is_not_read() {
        const COMMAND_MODE: &str = r#"BashOwner("unread-command-mode")"#;
        const PIPED: &str = r#"BashOwner("unread-piped")"#;
        const PROMPT: &str = r#"BashOwner("unread-prompt")"#;
        // More output than waits for the screen, from a command that then runs on.
        const SCRIPT: &str = "yes | head -c 1048576; sleep 300";
        // A stopped command whose output cannot be shown is given up five seconds after the stop.
        // This limit is far from that, and from the five minutes that the command would run.
        const LIMIT: Duration = Duration::from_secs(60);

        let ctx = context().await;
        for agent in [COMMAND_MODE, PIPED, PROMPT] {
            let made = ctx.cli(["--yes", "agent", "invoke", agent, "name"]).await;
            assert!(made.success_or_dump());
            // A first command loads the agent, so the next one starts well before the interrupt.
            let made = ssh(&ctx, &[agent, "-c", "true"], "").await;
            assert_output(&made, 0, "", "");
        }

        for (args, input) in [
            (vec!["ssh", COMMAND_MODE, "-c", SCRIPT], None),
            (vec!["ssh", PIPED], Some(format!("{SCRIPT}\necho after\n"))),
        ] {
            let cli = BlockingCli::new(&ctx);
            let (code, stderr) = tokio::task::spawn_blocking(move || {
                cli.interrupt_with_unread_stdout(
                    &args,
                    input.as_deref(),
                    Duration::from_secs(10),
                    LIMIT,
                )
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(code, Some(130), "{stderr}");
        }

        // At a prompt, the screen that does not read is the command's stdout: a pipe that nobody
        // reads. The prompt still reaches the terminal.
        let dir = tempfile::tempdir().unwrap();
        let screen = dir.path().join("screen");
        let made = std::process::Command::new("mkfifo")
            .arg(&screen)
            .status()
            .unwrap();
        assert!(made.success());
        // Opened to read and to write, the pipe opens at once, and it stays open unread.
        let _unread = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&screen)
            .unwrap();
        let cli = BlockingCli::new(&ctx);
        let code = tokio::task::spawn_blocking(move || {
            cli.ssh_in_terminal(&["ssh", PROMPT], Some(&screen), |session| {
                session.set_expect_timeout(Some(Duration::from_secs(120)));
                session.expect_str(MARKER)?;
                enter(session, "true")?;
                session.expect_str(MARKER)?;
                enter(session, SCRIPT)?;
                // The output fills the pipe, and the command runs on.
                std::thread::sleep(Duration::from_secs(10));
                // The first Ctrl+C stops the command; the second stops the wait for it.
                session.send("\u{3}")?;
                std::thread::sleep(Duration::from_secs(1));
                session.send("\u{3}")?;
                session.set_expect_timeout(Some(LIMIT));
                session.expect_eof()
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(code, 130);
    }

    #[test]
    #[timeout("20 minutes")]
    async fn ssh_ctrl_c_stops_the_command() {
        const WAITING: &str = r#"BashOwner("stop-waiting")"#;
        const COMPUTING: &str = r#"BashOwner("stop-computing")"#;
        const DIRECTORY: &str = r#"BashOwner("stop-directory")"#;
        const COMMAND_MODE: &str = r#"BashOwner("stop-command-mode")"#;
        const INPUT_END: &str = r#"BashOwner("input-end")"#;
        const QUEUED: &str = r#"BashOwner("stop-queued")"#;

        let ctx = context().await;

        // Each case has its own agent.
        for agent in [
            WAITING,
            COMPUTING,
            DIRECTORY,
            COMMAND_MODE,
            INPUT_END,
            QUEUED,
        ] {
            let made = ctx.cli(["--yes", "agent", "invoke", agent, "name"]).await;
            assert!(made.success_or_dump());
        }

        // A command that waits: the output before the stop is printed, and the rest of the script
        // does not run.
        stop_a_command(
            &ctx,
            WAITING,
            "printf 'sta%s\\n' rt; sleep 300; echo end",
            Some("start\r\n"),
            "printf 'aft%s\\n' er",
            "after\r\n",
        )
        .await;

        // A command that computes and never waits.
        stop_a_command(
            &ctx,
            COMPUTING,
            "while :; do :; done",
            None,
            "printf 'aft%s\\n' er",
            "after\r\n",
        )
        .await;

        // A stopped command still gives its directory to the session.
        stop_a_command(
            &ctx,
            DIRECTORY,
            "mkdir -p /tmp/ssh-stop && cd /tmp/ssh-stop && sleep 300",
            None,
            "printf 'in-%s\\n' \"$PWD\"",
            "in-/tmp/ssh-stop\r\n",
        )
        .await;

        // `-c` passes the output of the stopped command through and exits with its status. A first
        // run has loaded the agent, so the second one reaches its command well inside the wait.
        let made = ssh(&ctx, &[COMMAND_MODE, "-c", "true"], "").await;
        assert_output(&made, 0, "", "");
        let cli = BlockingCli::new(&ctx);
        let (code, stdout) = tokio::task::spawn_blocking(move || {
            cli.run_and_interrupt(
                &["ssh", COMMAND_MODE, "-c", "printf 'sta%s\\n' rt; sleep 300"],
                Duration::from_secs(8),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!((code, stdout.as_str()), (130, "start\n"));

        // A command that waits behind another call of the agent has not started, so the stop cannot
        // reach it. Ctrl+C cancels it at once, well inside the five seconds that the session gives
        // a started command.
        let made = ssh(&ctx, &[QUEUED, "-c", "true"], "").await;
        assert_output(&made, 0, "", "");
        let (address, mut arrived, stop, server) = builtin_bash::checkpoint_server().await;
        let cli = BlockingCli::new(&ctx);
        let runtime = tokio::runtime::Handle::current();
        ctx.cli_interactive(["ssh", QUEUED], move |session| {
            session.set_expect_timeout(Some(Duration::from_secs(120)));
            answer_cursor_query(session)?;
            session.expect_str(MARKER)?;
            // Settle the session's fetch of command names before holding the agent busy.
            enter(session, "true")?;
            answer_cursor_query(session)?;
            session.expect_str(MARKER)?;
            let mut busy = runtime.spawn_blocking(move || {
                let script = format!("fixture checkpoint /ssh-stop-queued {address}");
                cli.run(&[
                    "--yes", "tool", "invoke", "--agent", QUEUED, "--stdout", "--stderr", "bash",
                    "--", "run", "--", &script,
                ])
            });
            let checkpoint = runtime.block_on(async {
                tokio::select! {
                    arrival = builtin_bash::next_arrival(&mut arrived) => Ok(arrival),
                    result = &mut busy => {
                        let output = result??;
                        anyhow::bail!("the competing call finished before reaching its checkpoint: {output}")
                    }
                }
            })?;
            enter(session, "printf 'ne%s\\n' ver")?;
            session.expect_str("Ctrl+C to stop\x1b[K")?;
            session.send("\u{3}")?;
            session.set_expect_timeout(Some(Duration::from_secs(3)));
            session.expect_str("Cancelled before it started.")?;
            checkpoint
                .release
                .send(())
                .expect("the competing call's checkpoint request was abandoned");
            session.set_expect_timeout(Some(Duration::from_secs(120)));
            answer_cursor_query(session)?;
            session.expect_str("[130]")?;
            enter(session, "exit")?;
            session.expect_eof()?;
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(120), busy).await
                    .expect("the competing call did not finish after its checkpoint was released")
            })??;
            Ok(())
        })
        .await;
        stop.send(()).unwrap();
        server.await.unwrap();

        // The end of the input does not stop a command: only a cancelled input does.
        let output = tokio::time::timeout(
            Duration::from_secs(90),
            ctx.cli([
                "--yes",
                "--format",
                "json",
                "tool",
                "invoke",
                "--stdin",
                "/dev/null",
                "--stdout",
                "--stderr",
                "--agent",
                INPUT_END,
                "bash",
                "--",
                "run",
                "--",
                "sleep 2; printf 'do%s\\n' ne",
            ]),
        )
        .await
        .expect("the tool call did not finish");
        assert!(output.success_or_dump());
        assert_eq!(output.stdout_text(), "done");
    }
}
