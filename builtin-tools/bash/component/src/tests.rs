use super::*;

#[test]
fn reflected_bash_commands_describe_their_purpose_and_constraints() {
    let tool = <BashImpl as Bash>::__tool_descriptor()
        .try_to_tool()
        .expect("bash metadata is valid");
    let root = &tool.commands.nodes[0];
    assert_eq!(root.name, "bash");
    assert!(root.doc.summary.contains("Run Bash scripts"));
    assert!(root.doc.description.contains("fresh shell"));
    assert!(
        root.doc
            .description
            .contains("Filesystem changes do persist")
    );

    let run = tool
        .commands
        .nodes
        .iter()
        .find(|command| command.name == "run")
        .expect("bash has a run command");
    assert!(run.doc.summary.contains("stream its stdout and stderr"));
    for constraint in [
        "absolute",
        "do not persist between calls",
        "between 1 and 3600 seconds",
        "exit code 124",
        "empty input",
        "as the script writes it",
    ] {
        assert!(run.doc.description.contains(constraint), "{constraint}");
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// What a call returned, with the output it wrote.
#[derive(Debug)]
struct Collected {
    exit_code: u8,
    cwd: String,
    stdout: String,
    stderr: String,
}

async fn collect(cwd: &str, script: &str, timeout: u32) -> Result<Collected, BashError> {
    let mut output = bash_shell::session::LineResult::default();
    let result = run_script(cwd, script, timeout, &mut output).await?;
    Ok(Collected {
        exit_code: result.exit_code,
        cwd: result.cwd,
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    })
}

#[test]
fn bad_cwds_are_rejected_before_the_script_runs() {
    let base = std::env::temp_dir().join(format!("bash-tool-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let file = base.join("file");
    std::fs::write(&file, "").unwrap();
    let marker = base.join("ran");
    let missing = base.join("missing");
    let script = format!("touch '{}'", marker.display());
    for (cwd, reason) in [
        (
            "relative/dir".to_owned(),
            "cwd relative/dir: not an absolute path".to_owned(),
        ),
        (
            "/tmp\0x".to_owned(),
            "cwd must not contain NUL bytes".to_owned(),
        ),
        (
            missing.display().to_string(),
            format!("cwd {}: No such file or directory", missing.display()),
        ),
        (
            file.display().to_string(),
            format!("cwd {}: Not a directory", file.display()),
        ),
    ] {
        match block_on(collect(&cwd, &script, DEFAULT_TIMEOUT)) {
            Err(BashError::InvalidCwd { reason: got }) => assert_eq!(got, reason),
            other => panic!("{cwd:?}: {other:?}"),
        }
        assert!(!marker.exists(), "{cwd:?} ran the script");
    }
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn a_time_limit_outside_one_second_to_an_hour_is_rejected_before_the_script_runs() {
    let marker = std::env::temp_dir().join(format!("bash-tool-timeout-{}", std::process::id()));
    let script = format!("touch '{}'", marker.display());
    for timeout in [0, MAX_TIMEOUT + 1] {
        match block_on(collect("", &script, timeout)) {
            Err(BashError::InvalidTimeout { reason }) => assert_eq!(
                reason,
                format!("timeout {timeout}: must be between 1 and 3600 seconds")
            ),
            other => panic!("{timeout}: {other:?}"),
        }
        assert!(!marker.exists(), "{timeout} ran the script");
    }
    assert_eq!(
        block_on(collect("", "exit 3", MAX_TIMEOUT))
            .unwrap()
            .exit_code,
        3
    );
}

#[test]
fn every_call_is_a_fresh_shell_that_starts_in_the_given_cwd() {
    block_on(async {
        let first = collect(
            "",
            "cd /tmp; x=kept; f() { echo function; }; alias ll='echo alias'; set -o pipefail; \
             trap 'echo caught' ERR; set -- a b; pushd / >/dev/null; (exit 7)",
            DEFAULT_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(first.exit_code, 7, "{}", first.stderr);
        assert_eq!(first.cwd, "/");
        assert!(first.stderr.is_empty(), "{}", first.stderr);

        let second = collect(
            "/tmp",
            "printf '[%s]' \"$?\" \"${x-unset}\" \"$#\" \"$PWD\" \"$(dirs)\"; \
             type f ll 2>/dev/null || printf '[none]'; [[ -o pipefail ]] || printf '[no-pipefail]'; \
             false",
            DEFAULT_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            second.stdout, "[0][unset][0][/tmp][/tmp][none][no-pipefail]",
            "{}",
            second.stderr
        );
        assert_eq!(second.cwd, "/tmp");
        // `false` fails without printing `caught`: the first call's ERR trap is gone.
        assert_eq!(second.exit_code, 1);
        // The ERR trap runs within its own call. (`$$` is only seeded on WASM; natively Brush
        // reports the host's process id, so its per-call freshness is tested in Golem.)
        assert_eq!(first.stdout, "caught\n");

        for script in [
            "coproc echo hidden",
            "eval 'coproc echo hidden'",
            "f() { coproc echo hidden; }; f",
            "echo \"$(umask)\"",
            "trap 'coproc echo hidden' PIPE",
        ] {
            let refused = collect("", script, DEFAULT_TIMEOUT).await.unwrap();
            assert_eq!(refused.exit_code, 2, "{script}: {}", refused.stderr);
            assert!(refused.stdout.is_empty(), "{script}: {}", refused.stdout);
        }
    });
}

#[test]
fn new_shell_pids_cover_the_documented_range() {
    assert_eq!(new_shell_pid(0), 1_000);
    assert_eq!(new_shell_pid(4_194_303 - 1_000), 4_194_303);
    assert_eq!(new_shell_pid(4_194_303 - 1_000 + 1), 1_000);
}

#[test]
fn a_stdin_failure_behind_a_full_input_hangs_it_up() {
    use futures::{FutureExt as _, StreamExt as _};
    use std::io::Read as _;
    // The first chunk fills the input, so the second waits for room that the shell, which reads
    // nothing here, never makes; the failure right behind it must still hang the input up.
    let stdin = futures::stream::iter([
        Ok(vec![b'x'; 64 << 10]),
        Ok(b"echo next\n".to_vec()),
        Err("stdin failed"),
    ])
    .chain(futures::stream::pending());
    let input = SessionInput::default();
    assert!(pump(stdin, input.clone()).now_or_never().is_some());
    // A hang-up drops what the shell has not read; a clean end would keep it.
    assert_eq!(input.clone().read(&mut [0; 16]).unwrap(), 0);

    // With one more chunk in front of the failure, the pump queues that chunk and reads no further
    // until the shell makes room: the failure stays unseen, and the queued bytes stay readable.
    let stdin = futures::stream::iter([
        Ok(vec![b'x'; 64 << 10]),
        Ok(b"echo next\n".to_vec()),
        Ok(b"echo last\n".to_vec()),
        Err("stdin failed"),
    ])
    .chain(futures::stream::pending());
    let input = SessionInput::default();
    let mut pumped = std::pin::pin!(pump(stdin, input.clone()));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(pumped.poll_unpin(&mut cx).is_pending());
    let mut queued = vec![0; 64 << 10];
    assert_eq!(input.clone().read(&mut queued).unwrap(), 64 << 10);
    assert!(queued.iter().all(|byte| *byte == b'x'));
    // The room the shell made lets the pump reach the failure, which hangs the input up: the two
    // lines behind the first chunk are dropped.
    assert!(pumped.poll_unpin(&mut cx).is_ready());
    assert_eq!(input.clone().read(&mut [0; 16]).unwrap(), 0);
}

/// A session's `stdin` whose first chunk fills the input, so the pump has read a second chunk that
/// waits for room when the test goes on.
fn stdin_that_waits_for_room(
    second: &[u8],
) -> (
    futures::channel::mpsc::UnboundedSender<Result<Vec<u8>, &'static str>>,
    SessionInput,
    impl std::future::Future<Output = ()> + Unpin,
) {
    use futures::FutureExt as _;
    let (stdin, items) = futures::channel::mpsc::unbounded();
    stdin.unbounded_send(Ok(vec![b'x'; 64 << 10])).unwrap();
    stdin.unbounded_send(Ok(second.to_vec())).unwrap();
    let input = SessionInput::default();
    let mut pumped = Box::pin(pump(items, input.clone()));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(pumped.poll_unpin(&mut cx).is_pending());
    (stdin, input, pumped)
}

#[test]
fn an_end_of_input_comes_after_the_stdin_that_waits_for_room() {
    use std::io::Read as _;
    let (_stdin, input, _pumped) = stdin_that_waits_for_room(b"tail\n");
    input.control(bash_shell::session::ControlItem::EndOfInput);
    let mut read = vec![0; 128 << 10];
    let count = input.clone().read(&mut read).unwrap();
    assert_eq!(count, (64 << 10) + 5);
    assert_eq!(&read[count - 5..count], b"tail\n");
    assert_eq!(input.clone().read(&mut read).unwrap(), 0);
}

#[test]
fn a_cancel_drops_the_stdin_that_waits_for_room_and_keeps_what_follows() {
    use futures::FutureExt as _;
    use std::io::Read as _;
    let (stdin, input, mut pumped) = stdin_that_waits_for_room(b"typed ahead\n");
    // The cancel comes while a line runs that reads none of the stdin.
    input.start_line();
    input.control(bash_shell::session::ControlItem::Cancel);
    stdin.unbounded_send(Ok(b"after\n".to_vec())).unwrap();
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(pumped.poll_unpin(&mut cx).is_pending());
    let mut read = [0; 64];
    let count = input.clone().read(&mut read).unwrap();
    assert_eq!(&read[..count], b"after\n");
}

#[test]
fn native_utilities_that_print_from_their_own_threads_finish() {
    // `du` prints its sizes and `dd` its statistics from threads of their own, while the shell
    // points fd 1 and 2 at its capture. Nothing the calling thread holds may block those writes.
    let dir = std::env::temp_dir().join(format!("bash-tool-threads-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a"), "abc").unwrap();
    let script = format!("cd '{}'; du -s .; dd if=a of=b; cat b", dir.display());
    let got = block_on(collect("", &script, DEFAULT_TIMEOUT)).unwrap();
    assert_eq!(got.exit_code, 0, "{}", got.stderr);
    let (size, rest) = got
        .stdout
        .split_once('\t')
        .expect("du prints a size and a path");
    assert!(size.parse::<u64>().is_ok(), "{}", got.stdout);
    assert_eq!(rest, ".\nabc");
    assert!(
        got.stderr.starts_with("0+1 records in\n0+1 records out\n"),
        "{}",
        got.stderr
    );
}
