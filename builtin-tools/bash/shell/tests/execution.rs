#![cfg(not(target_arch = "wasm32"))]

use bash_shell::{
    commands::{
        CommandDescriptor, CommandFuture, CommandInvoker, CommandOutput, OutputWriter,
        PreparedCommand,
    },
    session::{AgentIdentity, Session, SessionInput, SessionOutput},
};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

// The embedded uutils temporarily bind the process descriptors and working directory.
static SHELL: Mutex<()> = Mutex::new(());
fn run(future: impl std::future::Future<Output = ()>) {
    let _guard = SHELL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future);
}

#[test]
fn a_session_starts_in_a_checked_directory_as_if_launched_there() {
    run(async {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().display().to_string();
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();
        let file = file.display().to_string();
        let missing = directory.path().join("missing").display().to_string();
        let mut shell = Session::new().await.unwrap();
        for (bad, reason) in [
            ("relative", "cwd relative: not an absolute path".to_owned()),
            ("/tmp\0x", "cwd must not contain NUL bytes".to_owned()),
            (
                &missing,
                format!("cwd {missing}: No such file or directory"),
            ),
            (&file, format!("cwd {file}: Not a directory")),
        ] {
            assert_eq!(shell.set_working_dir(bad), Err(reason));
        }
        // No `cd` happened, so OLDPWD is whatever a new shell has, not the old directory.
        let fresh = shell.run("printf '%s|' \"${OLDPWD-unset}\"").await.stdout;
        let mut started = Session::new().await.unwrap();
        started.set_working_dir(&dir).unwrap();
        let result = started
            .run("printf '%s|' \"${OLDPWD-unset}\"; printf '%s|%s' \"$PWD\" \"$(pwd)\"")
            .await;
        let expected_tail = format!("{dir}|{dir}");
        assert_eq!(&result.stdout[..fresh.len()], fresh.as_slice());
        assert_eq!(&result.stdout[fresh.len()..], expected_tail.as_bytes());
        assert_eq!(result.cwd, dir);
    });
}

#[test]
fn local_mutations_and_pipelines_need_no_confirmation() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let mut shell = Session::new().await.unwrap();
        let result = shell.run(&format!("cd '{}'; mkdir nested; echo hello > nested/a; cp nested/a nested/b; mv nested/b nested/c; rm nested/a; cat nested/c | tr a-z A-Z", dir.path().display())).await;
        assert_eq!(
            result.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(result.stdout, b"HELLO\n");
        assert!(!dir.path().join("nested/a").exists());
        assert_eq!(result.cwd, dir.path().display().to_string());
        let help = shell.run("curl --help; wget --help").await;
        assert_eq!(help.exit_code, 0);
        assert!(help.stdout.starts_with(b"curl URL"));
        assert!(String::from_utf8_lossy(&help.stdout).contains("wget URL"));
    });
}

#[test]
fn finite_profile_rejects_coprocesses_and_refused_commands_wherever_they_appear() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        for script in [
            "coproc echo child",
            "eval 'coproc echo child'",
            "f() { coproc echo child; }; f",
            "echo before; cat <(umask)",
            "echo before; echo child > >(umask)",
            "echo before; cat <<EOF\n$(cat <(umask))\nEOF",
            "f() { :; } > >(umask); f",
        ] {
            let result = shell.run(script).await;
            assert_eq!(result.exit_code, 2, "{script}: {result:?}");
        }
        assert_eq!(
            shell.run("cat <<EOF\ncan't stop\nEOF").await.stdout,
            b"can't stop\n"
        );
    });
}

struct Invoker(Arc<AtomicUsize>);
struct Prepared {
    count: Arc<AtomicUsize>,
    input: bool,
    args: Vec<String>,
}
impl CommandInvoker for Invoker {
    fn prepare(
        &self,
        _: &str,
        argv: &[String],
        _: &HashMap<String, String>,
    ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
        if argv.first().is_some_and(|a| a == "--help") {
            return Err(CommandOutput {
                stdout: b"probe help\n".to_vec(),
                ..Default::default()
            });
        }
        Ok(Box::new(Prepared {
            count: self.0.clone(),
            input: argv.first().is_some_and(|a| a == "--stdin"),
            args: argv.to_vec(),
        }))
    }
}
impl PreparedCommand for Prepared {
    fn takes_stdin(&self) -> bool {
        self.input
    }
    fn invoke<'a>(
        &'a self,
        stdin: Option<Vec<u8>>,
        _: OutputWriter<'a>,
        _: OutputWriter<'a>,
    ) -> CommandFuture<'a> {
        Box::pin(async move {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(CommandOutput {
                stdout: stdin.unwrap_or_else(|| self.args.join("|").into_bytes()),
                ..Default::default()
            })
        })
    }
}

#[test]
fn bound_commands_use_expanded_arguments_and_only_declared_input() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let shadowed = shell
            .register_commands(
                vec![
                    CommandDescriptor {
                        name: "probe".into(),
                        help: "probe help".into(),
                    },
                    CommandDescriptor {
                        name: "cd".into(),
                        help: String::new(),
                    },
                ],
                Arc::new(Invoker(calls.clone())),
            )
            .unwrap();
        assert_eq!(shadowed, ["cd"]);
        assert_eq!(
            shell
                .run("name='two words'; probe \"$name\" third")
                .await
                .stdout,
            b"two words|third"
        );
        assert_eq!(
            shell.run("echo payload | probe --stdin").await.stdout,
            b"payload\n"
        );
        assert_eq!(
            shell.run("echo ignored | probe --help").await.stdout,
            b"probe help\n"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            shell.run("f() { probe nested; }; f").await.stdout,
            b"nested"
        );
    });
}

#[test]
fn oversized_bound_command_input_never_invokes_the_adapter() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        shell
            .register_commands(
                vec![CommandDescriptor {
                    name: "probe".into(),
                    help: String::new(),
                }],
                Arc::new(Invoker(calls.clone())),
            )
            .unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file()
            .set_len((bash_shell::commands::MAX_STDIN_BYTES + 1) as u64)
            .unwrap();
        let result = shell
            .run(&format!("probe --stdin < '{}'", file.path().display()))
            .await;
        assert_eq!(result.exit_code, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn preflight_allows_jobs_but_refuses_coprocesses_and_unsupported_job_control() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        assert_eq!(shell.run("true & wait; echo ok").await.stdout, b"ok\n");
        let coproc = shell.run("coproc cat").await;
        assert_eq!(coproc.exit_code, 2);
        assert_eq!(
            coproc.stderr,
            b"bash: background coprocesses are unsupported in bash-tool\n"
        );
        let disown = shell.run("disown").await;
        assert_eq!(disown.exit_code, 1);
        assert_eq!(
            String::from_utf8_lossy(&disown.stderr),
            "bash: line 1: disown: current: no such job\n"
        );
        for script in [
            "fg",
            "bg",
            "umask",
            "wait -p v",
            "wait -f",
            "echo before; suspend -f",
        ] {
            let refused = shell.run(script).await;
            assert_eq!(refused.exit_code, 2, "{script}");
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("unsupported in bash-tool"),
                "{script}"
            );
            assert!(refused.stdout.is_empty(), "{script}");
        }
    });
}

#[test]
fn find_exec_runs_isolated_child_commands() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let mut shell = Session::new().await.unwrap();
        // An empty PATH leaves only the shell's own programs, so `cd` is missing as it is on Linux
        // and in the tool (macOS has a /usr/bin/cd, which a native run would otherwise find).
        let result = shell
            .run(&format!(
                "PATH=/nonexistent; cd '{}'; mkdir -p a/b; printf 'main\\n' > a/x.rs; : > a/b/y.rs; \
                 find . -name '*.rs' -exec echo hit {{}} \\; | sort; \
                 find . -name '*.rs' -exec echo {{}} + | tr ' ' '\\n' | sort; \
                 find . -type f -exec grep -q main {{}} \\; -print; \
                 find . -name y.rs -execdir pwd \\; | sed 's|.*/||'; \
                 find . -maxdepth 0 -exec cd / \\; ; pwd | sed 's|.*/||'; \
                 find . -maxdepth 0 -exec nosuchcmd {{}} \\; ; echo status=$?",
                dir.path().display()
            ))
            .await;
        let base = dir.path().file_name().unwrap().to_string_lossy();
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            format!(
                "hit ./a/b/y.rs\nhit ./a/x.rs\n./a/b/y.rs\n./a/x.rs\n./a/x.rs\nb\n{base}\nstatus=0\n"
            )
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stderr),
            "find: \u{2018}cd\u{2019}: No such file or directory\n\
             find: \u{2018}nosuchcmd\u{2019}: No such file or directory\n"
        );
    });
}

#[cfg(unix)]
mod unix {
    use super::{Session, run};
    use std::os::unix::fs::symlink;

    #[test]
    fn find_follows_symlinks_only_when_asked_and_detects_loops() {
        run(async {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("L");
            std::fs::create_dir_all(root.join("a")).unwrap();
            std::fs::write(root.join("a/f"), "x").unwrap();
            symlink("..", root.join("a/loop")).unwrap();
            symlink("../nonexist", root.join("broken")).unwrap();
            symlink("a", root.join("tolink")).unwrap();
            let mut shell = Session::new().await.unwrap();
            let cd = format!("cd '{}'", dir.path().display());
            let physical = shell.run(&format!("{cd}; find L -type l | sort")).await;
            assert_eq!(physical.stdout, b"L/a/loop\nL/broken\nL/tolink\n");
            let xtype = shell.run(&format!("{cd}; find L -xtype l")).await;
            assert_eq!(xtype.stdout, b"L/broken\n");
            let kinds = shell
                .run(&format!(
                    "{cd}; find L -mindepth 1 -maxdepth 1 -printf '%p %y %Y %l\\n' | sort"
                ))
                .await;
            assert_eq!(
                String::from_utf8_lossy(&kinds.stdout),
                "L/a d d \nL/broken l N ../nonexist\nL/tolink l d a\n"
            );
            let logical = shell.run(&format!("{cd}; find -L L | sort")).await;
            let status = shell
                .run(&format!("{cd}; find -L L >/dev/null 2>&1; echo $?"))
                .await;
            assert_eq!(status.stdout, b"1\n");
            assert_eq!(
                String::from_utf8_lossy(&logical.stdout),
                "L\nL/a\nL/a/f\nL/broken\nL/tolink\nL/tolink/f\n"
            );
            assert_eq!(
                String::from_utf8_lossy(&logical.stderr),
                "find: File system loop detected; \u{2018}L/a/loop\u{2019} is part of the same file \
             system loop as \u{2018}L\u{2019}.\nfind: File system loop detected; \
             \u{2018}L/tolink/loop\u{2019} is part of the same file system loop as \
             \u{2018}L\u{2019}.\n"
            );
            let command_line = shell.run(&format!("{cd}; find -H L/tolink | sort")).await;
            assert_eq!(
                command_line.stdout,
                b"L/tolink\nL/tolink/f\nL/tolink/loop\n"
            );
        });
    }
}

#[test]
fn xargs_builds_command_lines_and_reports_gnu_statuses() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        // An empty PATH leaves only the shell's own programs, so `cd` is missing as it is on Linux
        // and in the tool (macOS has a /usr/bin/cd, which a native run would otherwise find).
        let result = shell
            .run(
                "PATH=/nonexistent; printf 'a b\\nc\\n' | xargs -n 2 echo; \
                 printf 'x\\0y z\\0' | xargs -0 -I{} echo '[{}]'; \
                 printf '' | xargs echo empty; \
                 printf '' | xargs -r echo never; \
                 printf 'a\\n' | xargs false; echo status=$?; \
                 printf 'a\\n' | xargs nosuchcmd; echo status=$?; \
                 printf '/\\n' | xargs cd; pwd >/dev/null; echo done",
            )
            .await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "a b\nc\n[x]\n[y z]\nempty\nstatus=123\nstatus=127\ndone\n"
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stderr),
            "xargs: nosuchcmd: No such file or directory\nxargs: cd: No such file or directory\n"
        );
    });
}

// -- curl/wget stream their response body through the shell's real stdout instead of
// buffering it first. These run the actual `execute_http` path end to end (through `Session`,
// native only — wasmtime 46 cannot execute HTTP at all right now, a pre-existing, unrelated
// limitation), against a hermetic localhost server.
//
// What these do NOT cover, and why: the end-to-end proof of "chunks are forwarded before EOF" is
// an endless body piped through `head -c N`. It cannot run here: natively, `head` and the other
// commands are uutils' finite versions, which read their whole input first (the record-at-a-time
// drivers are WASM-only), so even `while :; do echo x; done | head -n 1` never ends through a
// native `Session`. That proof runs against the real component instead, in
// `cli/golem-cli/tests/app/builtin_bash.rs` (`/trickle`).
// The exact property that matters here — a closed sink ends the transfer immediately, without
// reading to the server's declared EOF — IS proven, deterministically and without depending on
// brush's own pipe plumbing, at the `wcurl`/`waget` unit level: see
// `streaming_propagates_a_sink_write_error_instead_of_swallowing_it` in both crates, which uses a
// sink that fails on demand instead of relying on a real OS pipe. What's left to prove here is
// end-to-end CORRECTNESS through the real `execute_http` path: `head -c N` truncation, `-o`/`-O`
// incremental file writes, `wget -O -`, and `wget -c`.

use std::io::{Read, Write};
use std::net::TcpListener;

/// A one-shot server that serves a whole (finite) body, `Connection: close`d after — a body large
/// enough that a naive implementation reading everything before forwarding anything would still
/// be observably slower, without the hang risk of a server that never finishes.
fn body_server(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });
    format!("http://{addr}")
}

async fn with_timeout(seconds: u64, future: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(std::time::Duration::from_secs(seconds), future)
        .await
        .expect("timed out");
}

#[test]
fn curl_truncated_by_head_completes_through_the_real_shell_pipeline() {
    run(async {
        with_timeout(10, async {
            let mut shell = Session::new().await.unwrap();
            let body: Vec<u8> = (0..500_000).map(|i| b'a' + (i % 26) as u8).collect();
            let body: &'static [u8] = Box::leak(body.into_boxed_slice());
            let url = body_server(body);
            let result = shell
                .run(&format!("curl -s {url} | head -c 5 | wc -c"))
                .await;
            assert_eq!(
                result.exit_code,
                0,
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "5");
        })
        .await;
    });
}

#[test]
fn wget_dash_o_dash_streams_to_stdout_through_the_real_shell_pipeline() {
    run(async {
        with_timeout(10, async {
            let mut shell = Session::new().await.unwrap();
            let url = body_server(b"streamed-to-stdout");
            let result = shell.run(&format!("wget -q -O - {url}")).await;
            assert_eq!(
                result.exit_code,
                0,
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(result.stdout, b"streamed-to-stdout");
        })
        .await;
    });
}

#[test]
fn curl_output_flag_writes_a_large_body_incrementally_and_correctly() {
    run(async {
        with_timeout(10, async {
            let dir = tempfile::tempdir().unwrap();
            let mut shell = Session::new().await.unwrap();
            let body: Vec<u8> = (0..2_000_000).map(|i| (i % 251) as u8).collect();
            let body: &'static [u8] = Box::leak(body.into_boxed_slice());
            let url = body_server(body);
            let result = shell
                .run(&format!(
                    "cd '{}'; curl -s -o out.bin {url}; wc -c < out.bin",
                    dir.path().display()
                ))
                .await;
            assert_eq!(
                result.exit_code,
                0,
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "2000000");
            assert_eq!(std::fs::read(dir.path().join("out.bin")).unwrap(), body);
        })
        .await;
    });
}

#[test]
fn wget_continue_appends_through_the_full_shell_pipeline() {
    run(async {
        with_timeout(10, async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("partial.bin"), b"first-half-").unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    assert!(
                        request.contains("range: bytes=11-"),
                        "expected a Range request:\n{request}"
                    );
                    let body = b"second-half";
                    let head = format!(
                        "HTTP/1.1 206 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                    let _ = stream.flush();
                }
            });
            let mut shell = Session::new().await.unwrap();
            let result = shell
                .run(&format!(
                    "cd '{}'; wget -q -c -O partial.bin http://{addr}/",
                    dir.path().display()
                ))
                .await;
            assert_eq!(
                result.exit_code,
                0,
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("partial.bin")).unwrap(),
                "first-half-second-half"
            );
        })
        .await;
    });
}

#[test]
fn exec_redirections_reach_later_commands() {
    run(async {
        let mut shell = Session::new().await.unwrap();

        // `exec 2>&1` duplicates stderr onto stdout for the rest of the script, for Brush's own
        // builtins and for the embedded commands alike.
        let merged = shell
            .run("exec 2>&1; echo builtin >&2; ls /definitely-missing; echo after")
            .await;
        let stdout = String::from_utf8_lossy(&merged.stdout);
        assert!(stdout.starts_with("builtin\n"), "{stdout:?}");
        assert!(stdout.contains("ls: cannot access"), "{stdout:?}");
        assert!(stdout.ends_with("after\n"), "{stdout:?}");
        assert_eq!(
            merged.stderr,
            b"",
            "{:?}",
            String::from_utf8_lossy(&merged.stderr)
        );

        // The other direction, in a fresh run of the same session.
        let swapped = shell.run("exec 1>&2; echo moved").await;
        assert_eq!(swapped.stdout, b"");
        assert_eq!(swapped.stderr, b"moved\n");

        // A later run starts from the invocation's own streams again.
        let fresh = shell.run("echo out; echo err >&2").await;
        assert_eq!(fresh.stdout, b"out\n");
        assert_eq!(fresh.stderr, b"err\n");
    });
}

#[test]
fn sh_c_runs_scripts_as_isolated_children() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let result = shell
            .run(
                "cd /tmp; sh -c 'echo \"$1-$2\" $#; cd /; x=1; exit 3' _ a 'b c'; \
                 echo status=$? pwd=$PWD x=${x-unset}",
            )
            .await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "a-b c 2\nstatus=3 pwd=/tmp x=unset\n"
        );

        // stdin reaches the script, set options apply, and a script can come from stdin.
        let result = shell
            .run(
                "echo piped | bash -c 'cat'; bash -ec 'false; echo not-reached'; echo e=$?; \
                 echo 'echo from-stdin \"$1\"' | sh -s arg",
            )
            .await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "piped\ne=1\nfrom-stdin arg\n"
        );

        // The script passes the same checks as a top-level script, before any of it runs.
        let refused = shell.run("sh -c 'echo ran; umask'; echo status=$?").await;
        assert_eq!(refused.stdout, b"status=2\n");
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            "sh: umask is unsupported in bash-tool\n"
        );

        // The forms that motivate it.
        let directory = tempfile::tempdir().unwrap();
        let result = shell
            .run(&format!(
                "cd '{}'; touch 'a b' c; find . -type f -exec sh -c 'echo \"<$1>\"' _ {{}} \\; | sort; \
                 printf '1\\n2\\n' | xargs -n 1 bash -c 'echo $(( $1 * 10 ))' _",
                directory.path().display()
            ))
            .await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "<./a b>\n<./c>\n10\n20\n"
        );
    });
}

#[test]
fn bash_run_reaches_the_bound_bash_tool_without_shadowing_it() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let shadowed = shell
            .register_commands(
                vec![CommandDescriptor {
                    name: "bash".into(),
                    help: String::new(),
                }],
                Arc::new(Invoker(calls.clone())),
            )
            .unwrap();
        assert!(shadowed.is_empty(), "{shadowed:?}");
        let result = shell
            .run("bash run --cwd / 'printf nested'; bash -c 'echo local'")
            .await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "run|--cwd|/|printf nestedlocal\n"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn exit_traps_run_when_the_script_ends_and_children_start_without_traps() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let ended = shell.run("trap 'echo bye' EXIT; echo hi").await;
        assert_eq!(ended.stdout, b"hi\nbye\n");

        let exited = shell.run("trap 'echo bye $?' EXIT; exit 3").await;
        assert_eq!(exited.stdout, b"bye 3\n");
        assert_eq!(exited.exit_code, 3);

        // A child is a new process: it does not run the caller's EXIT or ERR traps, but runs its
        // own EXIT trap when it ends.
        let children = shell
            .run(
                "trap 'echo parent-exit' EXIT; trap 'echo parent-err' ERR; \
                 find /tmp -maxdepth 0 -exec false \\; ; \
                 sh -c 'trap \"echo child-exit\" EXIT; echo in-child'; echo done",
            )
            .await;
        assert_eq!(
            String::from_utf8_lossy(&children.stdout),
            "in-child\nchild-exit\ndone\nparent-exit\n"
        );
    });
}

#[test]
fn uutils_run_in_process_with_their_own_names_statuses_and_cwd() {
    run(async {
        let directory = tempfile::tempdir().unwrap();
        let mut shell = Session::new().await.unwrap();

        // Named after the utility, translated, with the usage hint: not the host program's name
        // or a raw message key.
        let named = shell.run("dirname; ls /definitely-missing").await;
        assert_eq!(
            String::from_utf8_lossy(&named.stderr),
            "dirname: missing operand\nTry 'dirname --help' for more information.\n\
             ls: cannot access '/definitely-missing': No such file or directory\n"
        );

        // A failure does not leak into the next command's status, relative operands resolve
        // against the shell's cwd, and a usage error returns instead of ending the process.
        let result = shell
            .run(&format!(
                "ls /definitely-missing 2>/dev/null; cd '{}'; touch made; echo status=$?; ls; \
                 mv made 2>/dev/null; echo mv=$?; mktemp --bogus 2>/dev/null; echo mktemp=$?",
                directory.path().display()
            ))
            .await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "status=0\nmade\nmv=1\nmktemp=1\n"
        );
    });
}

/// A bound tool that prints, one per line, each variable its arguments name as the shell gave it.
struct Variables;
struct Printed(Vec<u8>);
impl CommandInvoker for Variables {
    fn prepare(
        &self,
        _: &str,
        argv: &[String],
        variables: &HashMap<String, String>,
    ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
        let lines = argv
            .iter()
            .map(|name| match variables.get(name) {
                Some(value) => format!("{name}={value}\n"),
                None => format!("{name} is not given\n"),
            })
            .collect::<String>();
        Ok(Box::new(Printed(lines.into_bytes())))
    }
}
impl PreparedCommand for Printed {
    fn takes_stdin(&self) -> bool {
        false
    }
    fn invoke<'a>(
        &'a self,
        _: Option<Vec<u8>>,
        _: OutputWriter<'a>,
        _: OutputWriter<'a>,
    ) -> CommandFuture<'a> {
        Box::pin(async move {
            Ok(CommandOutput {
                stdout: self.0.clone(),
                ..Default::default()
            })
        })
    }
}

#[test]
fn bound_commands_get_the_exported_variables_and_the_real_directory() {
    run(async {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().canonicalize().unwrap().join("dir with space");
        std::fs::create_dir(&directory).unwrap();
        let directory = directory.display().to_string();
        let mut shell = Session::new().await.unwrap();
        shell
            .register_commands(
                vec![CommandDescriptor {
                    name: "variables".into(),
                    help: String::new(),
                }],
                Arc::new(Variables),
            )
            .unwrap();
        // The shell's own commands see an exported function; a bound command does not.
        assert_eq!(
            shell
                .run("f() { :; }; export -f f; env | grep -c '^BASH_FUNC_f%%='")
                .await
                .stdout,
            b"1\n"
        );
        let script = format!(
            "export SHOWN=one; HIDDEN=two; f() {{ :; }}; export -f f; cd '{directory}'; \
             PWD=/wrong; variables SHOWN HIDDEN 'BASH_FUNC_f%%' PWD"
        );
        let result = shell.run(&script).await;
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            format!(
                "SHOWN=one\nHIDDEN is not given\nBASH_FUNC_f%% is not given\nPWD={directory}\n"
            ),
            "{result:?}"
        );
    });
}

/// A bound tool whose behaviour follows its first argument: `fail` exits 7 with a message,
/// `usage` is rejected before any call, `slow` yields before answering; anything else echoes.
struct Scripted(Arc<AtomicUsize>);
struct ScriptedCall {
    calls: Arc<AtomicUsize>,
    args: Vec<String>,
}
impl CommandInvoker for Scripted {
    fn prepare(
        &self,
        _: &str,
        argv: &[String],
        _: &HashMap<String, String>,
    ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
        if argv.first().is_some_and(|a| a == "usage") {
            return Err(CommandOutput {
                stderr: b"scripted: unknown subcommand\n".to_vec(),
                exit_code: 2,
                ..Default::default()
            });
        }
        Ok(Box::new(ScriptedCall {
            calls: self.0.clone(),
            args: argv.to_vec(),
        }))
    }
}
impl PreparedCommand for ScriptedCall {
    fn takes_stdin(&self) -> bool {
        false
    }
    fn invoke<'a>(
        &'a self,
        _: Option<Vec<u8>>,
        _: OutputWriter<'a>,
        _: OutputWriter<'a>,
    ) -> CommandFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(match self.args.first().map(String::as_str) {
                Some("fail") => CommandOutput {
                    stderr: b"tool error: boom\n".to_vec(),
                    exit_code: 7,
                    ..Default::default()
                },
                Some("slow") => {
                    for _ in 0..10 {
                        tokio::task::yield_now().await;
                    }
                    CommandOutput {
                        stdout: format!("{}\n", self.args.join(" ")).into_bytes(),
                        ..Default::default()
                    }
                }
                _ => CommandOutput {
                    stdout: format!("{}\n", self.args.join(" ")).into_bytes(),
                    ..Default::default()
                },
            })
        })
    }
}

#[test]
fn bound_command_failures_reach_the_script() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        shell
            .register_commands(
                vec![CommandDescriptor {
                    name: "scripted".into(),
                    help: String::new(),
                }],
                Arc::new(Scripted(calls.clone())),
            )
            .unwrap();

        // A failed call sets the status and writes stderr; the script carries on.
        let failed = shell
            .run("scripted fail; echo status=$?; scripted fail 2>/dev/null || echo handled")
            .await;
        assert_eq!(failed.stdout, b"status=7\nhandled\n");
        assert_eq!(failed.stderr, b"tool error: boom\n");

        // Rejected arguments never reach the tool.
        let before = calls.load(Ordering::SeqCst);
        let rejected = shell.run("scripted usage; echo status=$?").await;
        assert_eq!(rejected.stdout, b"status=2\n");
        assert_eq!(rejected.stderr, b"scripted: unknown subcommand\n");
        assert_eq!(calls.load(Ordering::SeqCst), before);

        // In a pipeline the failure is the stage's status, and pipefail sees it.
        let piped = shell
            .run("set -o pipefail; scripted fail 2>/dev/null | cat; echo status=$? stages=${PIPESTATUS[*]}")
            .await;
        assert_eq!(piped.stdout, b"status=7 stages=7 0\n");
    });
}

#[test]
fn bound_commands_run_concurrently_in_background_jobs() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        shell
            .register_commands(
                vec![CommandDescriptor {
                    name: "scripted".into(),
                    help: String::new(),
                }],
                Arc::new(Scripted(calls.clone())),
            )
            .unwrap();
        let result = shell
            .run(
                "scripted slow one > /tmp/bound-one & scripted slow two > /tmp/bound-two & \
                 scripted fail 2>/dev/null & wait; cat /tmp/bound-one /tmp/bound-two",
            )
            .await;
        // Job statuses come from the WASM process model, so the matrix checks them there.
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "slow one\nslow two\n"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    });
}

/// What an interactive session wrote, each stream in order.
#[derive(Default)]
struct Transcript {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl SessionOutput for Transcript {
    async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.stdout.extend(bytes);
        Ok(())
    }
    async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.stderr.extend(bytes);
        Ok(())
    }
}

/// A transcript the session writes to while the test reads it.
#[derive(Clone, Default)]
struct Shared(std::rc::Rc<std::cell::RefCell<Transcript>>);

impl Shared {
    fn stdout(&self) -> String {
        String::from_utf8(self.0.borrow().stdout.clone()).unwrap()
    }
    fn stderr(&self) -> String {
        String::from_utf8(self.0.borrow().stderr.clone()).unwrap()
    }
}

impl SessionOutput for Shared {
    async fn stdout(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.0.borrow_mut().stdout.extend(bytes);
        Ok(())
    }
    async fn stderr(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        self.0.borrow_mut().stderr.extend(bytes);
        Ok(())
    }
}

fn keyed(key: &str) -> AgentIdentity {
    AgentIdentity {
        key: Some(key.to_owned()),
        agent_type: Some("Report".to_owned()),
        id: Some("00000002-0000-8000-8000-00001ab1c5c7".to_owned()),
    }
}

/// Runs an interactive session in `dir` on `input`, which then ends; returns what it wrote, as
/// text, and its status.
async fn interact(identity: &AgentIdentity, dir: &str, input: &str) -> (String, String, u8) {
    let mut shell = Session::new_interactive().await.unwrap();
    shell.set_working_dir(dir).unwrap();
    let session_input = SessionInput::default();
    session_input.push(input.as_bytes());
    session_input.end();
    let mut transcript = Transcript::default();
    let status = shell
        .interact(session_input, identity, &mut transcript)
        .await;
    (
        String::from_utf8(transcript.stdout).unwrap(),
        String::from_utf8(transcript.stderr).unwrap(),
        status,
    )
}

#[test]
fn a_session_keeps_its_state_and_writes_its_prompt_with_the_directory() {
    run(async {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("data")).unwrap();
        let dir = directory.path().display().to_string();
        let (stdout, stderr, status) = interact(
            &keyed(r#"Report("q3")"#),
            &dir,
            "cd data\nexport N=5\nf() { echo \"f$N\"; }\nalias g='echo g'\nshopt -s nullglob\n\
             f; g; pwd; shopt -q nullglob && echo on; env | grep '^N='\n",
        )
        .await;
        let at = |dir: &str| format!(r#"Report("q3"):{dir}$ "#);
        let data = format!("{dir}/data");
        let expected = format!(
            "{}{}f5\ng\n{data}\non\nN=5\n{}",
            at(&dir),
            at(&data).repeat(5),
            at(&data),
        );
        assert_eq!(stdout, expected);
        assert_eq!(
            stderr, "exit\n",
            "the end of the input ends the shell, as in bash -i"
        );
        assert_eq!(status, 0);
    });
}

#[test]
fn an_agent_without_a_key_is_named_by_its_type_and_the_end_of_its_id() {
    run(async {
        let identity = AgentIdentity {
            key: None,
            ..keyed("")
        };
        let (stdout, _, _) = interact(&identity, "/", "true\n").await;
        assert_eq!(stdout, "Report[1ab1c5c7]:/$ ".repeat(2));
    });
}

#[test]
fn an_odd_key_is_shown_as_text_and_runs_nothing() {
    run(async {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().display().to_string();
        let marker = directory.path().join("ran");
        let mut key = format!("K(\"it's\\\n$(touch {m})`touch {m}`", m = marker.display());
        while key.chars().count() < 200 {
            key.push('x');
        }
        let (stdout, _, _) = interact(&keyed(&key), &dir, "").await;
        let shown: String = key.chars().take(63).collect::<String>().replace('\n', "^J");
        assert_eq!(stdout, format!("{shown}…:{dir}$ "));
        assert!(!marker.exists(), "the key's substitutions must not run");
    });
}

#[test]
fn ps1_replaces_the_default_prompt_and_ps2_continues_a_command() {
    run(async {
        let (stdout, _, _) = interact(
            &keyed("k"),
            "/",
            "PS1='[\\w]# '\nfor i in 1 2; do\necho $i\ndone\n",
        )
        .await;
        assert_eq!(stdout, "k:/$ [/]# > > 1\n2\n[/]# ");
    });
}

#[test]
fn exit_ends_the_session_with_its_status_and_a_subshell_or_child_exit_does_not() {
    run(async {
        let (stdout, stderr, status) = interact(
            &keyed("k"),
            "/",
            "trap 'echo bye' EXIT\n(exit 4); echo \"sub $?\"\nbash -c 'exit 5'; echo \"child $?\"\n\
             exit 3\necho never\n",
        )
        .await;
        assert_eq!(stdout, "k:/$ k:/$ sub 4\nk:/$ child 5\nk:/$ bye\n");
        assert_eq!(
            stderr, "exit\n",
            "only the session shell itself writes `exit`"
        );
        assert_eq!(status, 3);
    });
}

#[test]
fn an_error_ends_its_command_but_set_e_ends_the_session() {
    run(async {
        let (stdout, stderr, status) =
            interact(&keyed("k"), "/", "echo ${x:?unset}\necho after\n").await;
        assert_eq!(stdout, "k:/$ k:/$ after\nk:/$ ");
        assert_eq!(stderr, "bash: x: unset\nexit\n");
        assert_eq!(status, 0);
        let (stdout, stderr, status) =
            interact(&keyed("k"), "/", "set -e\nfalse\necho never\n").await;
        assert_eq!(stdout, "k:/$ k:/$ ");
        assert_eq!(stderr, "", "errexit ends bash -i without `exit`");
        assert_eq!(status, 1);
    });
}

#[test]
fn exec_redirections_stay_from_one_line_to_the_next() {
    run(async {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().display().to_string();
        let (stdout, stderr, status) = interact(
            &keyed("k"),
            &dir,
            "exec 3>log\necho hi >&3\ncat log\nexec 4>&1 >/dev/null\necho hidden\nexec 1>&4 4>&-\n\
             echo back\n",
        )
        .await;
        let prompt = format!("k:{dir}$ ");
        assert_eq!(
            stdout,
            format!("{}hi\n{}back\n{prompt}", prompt.repeat(3), prompt.repeat(4))
        );
        assert_eq!(stderr, "exit\n");
        assert_eq!(status, 0);
    });
}

#[test]
fn a_failed_input_ends_the_session_as_a_hang_up() {
    run(async {
        let mut shell = Session::new_interactive().await.unwrap();
        shell.set_working_dir("/").unwrap();
        let input = SessionInput::default();
        let transcript = Shared::default();
        let caller = async {
            input.push(b"trap 'echo bye $?' EXIT\n(exit 7)\n");
            while transcript.stdout().matches("k:/$ ").count() < 3 {
                tokio::task::yield_now().await;
            }
            // Input the shell has not read yet is lost with the connection, as a terminal's is.
            input.push(b"echo never\n");
            input.hang_up();
        };
        let mut output = transcript.clone();
        let identity = keyed("k");
        let (status, ()) = futures::join!(
            shell.interact(input.clone(), &identity, &mut output),
            caller
        );
        assert_eq!(
            transcript.stdout(),
            "k:/$ k:/$ k:/$ bye 7\n",
            "the EXIT trap runs once, with the last status"
        );
        assert_eq!(
            transcript.stderr(),
            "",
            "bash writes no `exit` on a hang-up"
        );
        assert_eq!(status, 129);
    });
}

#[test]
fn a_session_reads_no_startup_file_and_no_saved_history() {
    run(async {
        let home = tempfile::tempdir().unwrap();
        for (name, text) in [
            (".bashrc", "echo from-rc; alias zz='echo zz'\n"),
            (".bash_profile", "echo from-profile\n"),
            (".profile", "echo from-profile\n"),
            (".brush_history", "echo saved\n"),
        ] {
            std::fs::write(home.path().join(name), text).unwrap();
        }
        let saved = std::env::var_os("HOME");
        // SAFETY: `run` holds the lock every test that starts a shell takes.
        unsafe { std::env::set_var("HOME", home.path()) };
        let (stdout, stderr, status) =
            interact(&keyed("k"), "/", "history\ntype -t zz || echo none\n").await;
        match saved {
            // SAFETY: as above.
            Some(saved) => unsafe { std::env::set_var("HOME", saved) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        assert_eq!(stdout, "k:/$     1  history\nk:/$ none\nk:/$ ");
        assert_eq!(stderr, "exit\n");
        assert_eq!(status, 0);
    });
}

#[test]
fn exit_ends_the_session_when_it_cannot_write_its_diagnostic() {
    run(async {
        let (stdout, _, status) =
            interact(&keyed("k"), "/", "exec 2>&-\nexit 7\necho after\n").await;
        assert_eq!(stdout, "k:/$ k:/$ ");
        assert_eq!(status, 7);
    });
}

#[test]
fn a_here_document_past_the_input_limit_is_refused_and_the_session_goes_on() {
    run(async {
        // Dropped from the command, the body's lines must not run as commands either.
        let input = format!(
            "cat <<EOF | wc -l\n{}EOF\necho \"after $?\"\ncat <<-'END'\n\tsmall\n\tEND\n",
            "echo never\n".repeat(100_000)
        );
        let (stdout, stderr, status) = interact(&keyed("k"), "/", &input).await;
        assert!(!stdout.contains("never") && !stdout.contains("100000"));
        assert!(
            !stdout.contains("$ 0\n"),
            "the start of the refused command must not run"
        );
        assert!(
            stdout.contains("after 2\n"),
            "{}",
            &stdout[stdout.len() - 200..]
        );
        assert!(
            stdout.ends_with("small\nk:/$ "),
            "{:?}",
            &stdout[stdout.len() - 200..]
        );
        assert_eq!(
            stderr,
            "bash: a command exceeds the 1 MiB input limit of bash-tool\nexit\n"
        );
        assert_eq!(status, 0);
    });
}

#[test]
fn other_text_past_the_input_limit_ends_the_session() {
    run(async {
        // Without a delimiter to look for, the end of the refused text is unknown.
        for text in [
            format!(
                "x='{}\n{}'\necho never\n",
                "a".repeat(600_000),
                "a".repeat(600_000)
            ),
            format!("echo {}\necho never\n", "a".repeat(1 << 20)),
        ] {
            let (stdout, stderr, status) =
                interact(&keyed("k"), "/", &format!("trap 'echo bye' EXIT\n{text}")).await;
            assert!(!stdout.contains("never"));
            assert!(stdout.ends_with("bye\n"), "the EXIT trap runs");
            assert_eq!(
                stderr,
                "bash: a command exceeds the 1 MiB input limit of bash-tool\n"
            );
            assert_eq!(status, 2);
        }
    });
}

#[test]
fn the_input_limit_counts_a_here_documents_delimiter() {
    run(async {
        let head = "cat <<END | wc -c\n";
        let limit = 1 << 20;
        // A backslash-newline may split the delimiter of an unquoted document across lines.
        for delimiter in ["END\n", "EN\\\nD\n"] {
            // Exactly the limit; one byte over at the delimiter; over within the body.
            for over in [0, 1, 6] {
                let body_len = limit - head.len() - delimiter.len() + over;
                let mut body = format!("{}\n", "x".repeat(999)).repeat(body_len / 1000);
                if !body_len.is_multiple_of(1000) {
                    body.push_str(&format!("{}\n", "y".repeat(body_len % 1000 - 1)));
                }
                let input = format!("{head}{body}{delimiter}echo \"next $?\"\n");
                let (stdout, stderr, status) = interact(&keyed("k"), "/", &input).await;
                // Each line of the body brings the continuation prompt.
                let stdout = stdout.replace("> ", "");
                if over == 0 {
                    // A command of exactly 1 MiB, its delimiter included, runs.
                    assert_eq!(
                        stdout,
                        format!("k:/$ {body_len}\nk:/$ next 0\nk:/$ "),
                        "{delimiter:?}"
                    );
                    assert_eq!(stderr, "exit\n");
                } else {
                    // More is refused, and the reader goes on after the delimiter.
                    assert_eq!(stdout, "k:/$ k:/$ next 2\nk:/$ ", "{delimiter:?} {over}");
                    assert_eq!(
                        stderr,
                        "bash: a command exceeds the 1 MiB input limit of bash-tool\nexit\n"
                    );
                }
                assert_eq!(status, 0);
            }
        }
    });
}

#[test]
fn a_cut_line_that_a_backslash_continues_stays_in_the_refused_here_document() {
    run(async {
        let mut shell = Session::new_interactive().await.unwrap();
        shell.set_working_dir("/").unwrap();
        let input = SessionInput::default();
        let transcript = Shared::default();
        // The long line comes in parts, so the reader cuts it. Its last backslash joins the first
        // `E` to it, so the body goes on to the second `E`.
        let text = format!(
            "cat <<E\n{}\\\nE\necho inner\nE\necho \"after $?\"\n",
            "a".repeat(1 << 20)
        );
        let caller = async {
            input.send(text.as_bytes()).await;
            input.end();
        };
        let mut output = transcript.clone();
        let identity = keyed("k");
        let (status, ()) = futures::join!(
            shell.interact(input.clone(), &identity, &mut output),
            caller
        );
        let stdout = transcript.stdout();
        assert!(!stdout.contains("inner"), "{stdout}");
        assert!(stdout.contains("after 2\n"), "{stdout}");
        assert_eq!(
            transcript.stderr(),
            "bash: a command exceeds the 1 MiB input limit of bash-tool\nexit\n"
        );
        assert_eq!(status, 0);
    });
}

#[test]
fn a_sender_waits_while_the_input_is_full() {
    use std::io::Read;
    let input = SessionInput::default();
    let mut reader = input.clone();
    let bytes = vec![b'x'; 100 << 10];
    let mut send = std::pin::pin!(input.send(&bytes));
    let read = |input: &mut SessionInput| {
        let mut buffer = vec![0; 200 << 10];
        let mut count = 0;
        while let Ok(n) = input.read(&mut buffer[count..]) {
            if n == 0 {
                break;
            }
            count += n;
        }
        count
    };
    futures::executor::block_on(async {
        assert!(futures::poll!(send.as_mut()).is_pending());
    });
    // The bytes are queued at once; the sender waits while more than 64 KiB is left unread.
    assert_eq!(reader.read(&mut vec![0; 35 << 10]).unwrap(), 35 << 10);
    futures::executor::block_on(async {
        assert!(futures::poll!(send.as_mut()).is_pending());
    });
    assert_eq!(reader.read(&mut vec![0; 1 << 10]).unwrap(), 1 << 10);
    futures::executor::block_on(async {
        assert!(futures::poll!(send.as_mut()).is_ready());
    });
    assert_eq!(read(&mut reader), 64 << 10);
}

#[test]
fn a_session_reads_a_line_longer_than_its_input_holds() {
    run(async {
        let mut shell = Session::new_interactive().await.unwrap();
        shell.set_working_dir("/").unwrap();
        let input = SessionInput::default();
        let transcript = Shared::default();
        let long = format!("echo {} | wc -c\necho done\n", "a".repeat(200_000));
        let caller = async {
            input.send(long.as_bytes()).await;
            input.end();
        };
        let mut output = transcript.clone();
        let identity = keyed("k");
        let (status, ()) = futures::join!(
            shell.interact(input.clone(), &identity, &mut output),
            caller
        );
        assert_eq!(transcript.stdout(), "k:/$ 200001\nk:/$ done\nk:/$ ");
        assert_eq!(status, 0);
    });
}

#[test]
fn a_command_reads_the_input_that_follows_it() {
    run(async {
        let (stdout, stderr, _) =
            interact(&keyed("k"), "/", "read name\nalice\necho \"hi $name\"\n").await;
        assert_eq!(stdout, "k:/$ k:/$ hi alice\nk:/$ ");
        assert_eq!(stderr, "exit\n", "`alice` is read, not run");
    });
}

#[test]
fn a_session_has_no_terminal() {
    run(async {
        let (stdout, _, _) =
            interact(&keyed("k"), "/", "[ -t 0 ]; echo $?; [ -t 1 ]; echo $?\n").await;
        assert_eq!(stdout, "k:/$ 1\n1\nk:/$ ");
    });
}

#[test]
fn history_stays_in_the_session() {
    run(async {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().display().to_string();
        let (stdout, _, _) = interact(
            &keyed("k"),
            &dir,
            &format!("HOME={dir}\necho one\necho \"${{HISTFILE-unset}}\"; history\n"),
        )
        .await;
        assert!(stdout.contains("unset\n"), "{stdout}");
        assert!(stdout.contains("echo one\n"), "{stdout}");
        assert_eq!(
            std::fs::read_dir(home.path()).unwrap().count(),
            0,
            "no history file is written"
        );
    });
}

#[test]
fn history_follows_the_history_option_and_histsize() {
    run(async {
        // As in bash, `set +o history` is recorded and the lines after it are not.
        let (stdout, _, _) = interact(
            &keyed("k"),
            "/",
            "set +o history\necho hidden\nset -o history\nhistory\n",
        )
        .await;
        assert_eq!(
            stdout,
            "k:/$ k:/$ hidden\nk:/$ k:/$     1  set +o history\n    2  history\nk:/$ "
        );
        // `HISTSIZE` applies to the entries already there while recording is off.
        let (stdout, _, _) = interact(
            &keyed("k"),
            "/",
            "echo alpha\nset +o history\nHISTSIZE=0\nhistory\n",
        )
        .await;
        assert_eq!(stdout, "k:/$ alpha\nk:/$ k:/$ k:/$ k:/$ ");
        // `HISTSIZE` keeps the last commands, numbered from 1 again; `HISTSIZE=0` keeps nothing,
        // and a negative `HISTSIZE` keeps everything.
        let (stdout, _, _) = interact(
            &keyed("k"),
            "/",
            "echo a\nHISTSIZE=2\necho b\nhistory\nHISTSIZE=0\nhistory\nHISTSIZE=-1\necho c\nhistory\n",
        )
        .await;
        assert_eq!(
            stdout,
            "k:/$ a\nk:/$ k:/$ b\nk:/$     1  echo b\n    2  history\nk:/$ k:/$ k:/$ k:/$ c\nk:/$     1  echo c\n    2  history\nk:/$ "
        );
    });
}

#[test]
fn a_script_cannot_start_a_session() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        let result = shell.run("bash session; echo $?").await;
        assert_eq!(result.stdout, b"2\n");
        assert_eq!(
            result.stderr,
            b"bash: session: an interactive session is unsupported in bash-tool\n"
        );
    });
}

/// A bound tool that writes its output in chunks as it runs, then leaves a diagnostic for the
/// shell to write after it ends.
struct Chunked;
struct ChunkedCall;
impl CommandInvoker for Chunked {
    fn prepare(
        &self,
        _: &str,
        _: &[String],
        _: &HashMap<String, String>,
    ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
        Ok(Box::new(ChunkedCall))
    }
}
impl PreparedCommand for ChunkedCall {
    fn takes_stdin(&self) -> bool {
        false
    }
    fn invoke<'a>(
        &'a self,
        _: Option<Vec<u8>>,
        stdout: OutputWriter<'a>,
        stderr: OutputWriter<'a>,
    ) -> CommandFuture<'a> {
        Box::pin(async move {
            use futures::io::AsyncWriteExt;
            // A colour escape split across chunks, and a byte that is not UTF-8.
            stdout.write_all(b"\x1b[3").await?;
            stderr.write_all(b"warn \xff\n").await?;
            stdout.write_all(b"1mred\x1b[0m \xfe\n").await?;
            Ok(CommandOutput {
                stderr: b"chunked: note\n".to_vec(),
                exit_code: 4,
                ..Default::default()
            })
        })
    }
}

#[test]
fn a_bound_commands_streamed_output_reaches_the_script_byte_for_byte() {
    run(async {
        let mut shell = Session::new().await.unwrap();
        shell
            .register_commands(
                vec![CommandDescriptor {
                    name: "chunked".into(),
                    help: String::new(),
                }],
                Arc::new(Chunked),
            )
            .unwrap();
        let result = shell.run("chunked; echo \"status=$?\"").await;
        assert_eq!(result.stdout, b"\x1b[31mred\x1b[0m \xfe\nstatus=4\n");
        // The tool's own stderr comes first, then what the shell writes after the call.
        assert_eq!(result.stderr, b"warn \xff\nchunked: note\n");
        // Merged into one pipe, the chunks keep the order the tool wrote them in.
        let result = shell.run("chunked 2>&1 | od -An -tx1 | tr -d ' \\n'").await;
        let expected: &[&[u8]] = &[
            b"\x1b[3",
            b"warn \xff\n",
            b"1mred\x1b[0m \xfe\n",
            b"chunked: note\n",
        ];
        let hex = expected
            .concat()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(String::from_utf8_lossy(&result.stdout), hex);
    });
}
